//! The configuration a generation was built from, and putting it back.
//!
//! A rollback selects an earlier system and leaves the configuration as it
//! is, so the next rebuild would build the later system again. A snapshot
//! names the commit a system was built from, which is not the source when
//! the tree had uncommitted changes. An operation that activates a system
//! therefore also keeps the files of its configuration, in the journal's
//! directory: a manifest for each snapshot, and every file once by the
//! digest of its content. Only root can read them.
//!
//! [`restore`] puts them back through a [candidate](crate::candidate). It
//! has the lock, the journal and the checks a publish has, and every file
//! that is replaced is put aside first. The checkout stays at its commit:
//! the files are changed as an editor would change them.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use noxi_events::status::plural;
use noxi_events::{Diagnostic, Styling, codes, format_bytes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::candidate::{self, Candidate, Candidates, Change, Kept, Manifest, Origin};
use crate::rebuild::{self, RebuildOptions, SourceChoice};
use crate::snapshot::{Snapshot, SnapshotStore, SourceKind};

pub const USAGE: &str = "usage: noxi system source show [GENERATION | --snapshot ID] [--profile-name NAME | --profile PATH] [--json]
       noxi system source restore [GENERATION | --snapshot ID] [--exact] [--dry-run] [--profile-name NAME | --profile PATH] [--json]";

/// Below the journal's directory.
const SOURCES: &str = "sources";
const FILES: &str = "files";
const VERSION: u32 = 1;
/// A larger configuration is not kept.
const LIMIT: u64 = 64 * 1024 * 1024;
const LIMIT_FILES: usize = 20_000;

/// The files a system was built from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
	version: u32,
	#[serde(flatten)]
	origin: Origin,
	files: Manifest,
	/// The modes of files others may not read, or that are unusual in
	/// another way.
	#[serde(default)]
	modes: BTreeMap<String, u32>,
	/// Files that were different after the build.
	#[serde(default)]
	edited: Vec<String>,
}

fn dir(journal: &SnapshotStore) -> PathBuf {
	journal.dir().join(SOURCES)
}

fn record_path(journal: &SnapshotStore, id: &str) -> PathBuf {
	dir(journal).join(format!("{id}.json"))
}

fn hex(bytes: &[u8]) -> String {
	Sha256::digest(bytes)
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect()
}

fn create_private(dir: &Path) -> Result<(), String> {
	fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(dir)
		.map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

/// Write a file only its owner can read, all of it or nothing.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
	let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
	let write = || -> io::Result<()> {
		let mut file = fs::OpenOptions::new()
			.write(true)
			.create(true)
			.truncate(true)
			.mode(0o600)
			.open(&temporary)?;
		file.write_all(bytes)?;
		file.sync_all()?;
		fs::rename(&temporary, path)?;
		fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()
	};
	write().map_err(|e| {
		let _ = fs::remove_file(&temporary);
		format!("cannot write {}: {e}", path.display())
	})
}

// Keeping.

/// The source of a run whose snapshot has the id `id`.
pub(crate) struct Capture {
	path: PathBuf,
	record: Record,
	candidate: Candidate,
}

fn nixos_config(include: &[String]) -> Option<PathBuf> {
	include
		.iter()
		.find_map(|entry| entry.strip_prefix("nixos-config="))
		.map(PathBuf::from)
}

/// Keep the files of the configuration `options` name, for the snapshot
/// `id`. The error is why they are not kept, which stops nothing.
pub(crate) fn capture(
	options: &RebuildOptions,
	journal: &SnapshotStore,
	id: &str,
) -> Result<Capture, String> {
	let config = nixos_config(&options.include);
	let mut candidate = Candidates::at(dir(journal))
		.draft(
			&options.source,
			config.as_deref(),
			options.hostname.as_deref(),
		)
		.map_err(|e| e.message)?;
	let files = candidate.original_files().map_err(|e| e.message)?;
	let root = candidate.root().to_owned();
	let contents: Vec<(&String, &str)> = files
		.iter()
		.filter_map(|(name, entry)| Some((name, digest_of(entry)?)))
		.collect();
	let size: u64 = contents
		.iter()
		.filter_map(|(name, _)| Some(root.join(name).metadata().ok()?.len()))
		.sum();
	if size > LIMIT || contents.len() > LIMIT_FILES {
		return Err(format!(
			"{} has {} in {}, which is more than is kept",
			root.display(),
			format_bytes(size),
			plural(contents.len(), "file", "files")
		));
	}
	let modes = contents
		.iter()
		.filter_map(|(name, _)| {
			let mode = root.join(name).metadata().ok()?.permissions().mode() & 0o777;
			(!matches!(mode, 0o644 | 0o755)).then(|| ((*name).clone(), mode))
		})
		.collect();
	let store = dir(journal).join(FILES);
	create_private(&dir(journal))?;
	create_private(&store)?;
	for (name, digest) in contents {
		let to = store.join(digest);
		if to.exists() {
			continue;
		}
		let from = root.join(name);
		let bytes = fs::read(&from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
		if hex(&bytes) != digest {
			return Err(format!("{} was edited just now", from.display()));
		}
		write_private(&to, &bytes)?;
	}
	let capture = Capture {
		path: record_path(journal, id),
		record: Record {
			version: VERSION,
			origin: candidate.origin(),
			files,
			modes,
			edited: Vec::new(),
		},
		candidate,
	};
	capture.save()?;
	Ok(capture)
}

/// The digest of a file's content; `None` for links and directories.
fn digest_of(entry: &str) -> Option<&str> {
	entry
		.strip_prefix("f:")
		.or_else(|| entry.strip_prefix("x:"))
}

impl Capture {
	fn save(&self) -> Result<(), String> {
		let json = serde_json::to_vec_pretty(&self.record).map_err(|e| e.to_string())?;
		write_private(&self.path, &json)
	}

	/// Look at the configuration again once it is built. A file that was
	/// edited meanwhile may have been read before or after that.
	pub fn confirm(mut self, lock: Option<&Path>) -> Result<(), String> {
		let now = self.candidate.original_files().map_err(|e| e.message)?;
		// The evaluation completes the lock file, and then builds from that.
		let root = self.candidate.root().to_owned();
		let lock = lock.and_then(|lock| {
			let lock = lock.canonicalize().ok()?;
			Some(lock.strip_prefix(&root).ok()?.to_str()?.to_owned())
		});
		if let Some(lock) = lock
			&& let Some(entry) = now.get(&lock)
			&& self.record.files.get(&lock) != Some(entry)
			&& let Some(digest) = digest_of(entry)
		{
			let bytes = fs::read(root.join(&lock)).map_err(|e| e.to_string())?;
			if hex(&bytes) == digest {
				let store = self.path.with_file_name(FILES);
				write_private(&store.join(digest), &bytes)?;
				self.record.files.insert(lock, entry.clone());
				self.save()?;
			}
		}
		let changed = candidate::file_changes(&self.record.files, &now);
		if changed.is_empty() {
			return Ok(());
		}
		self.record.edited = changed.into_iter().map(|change| change.path).collect();
		self.save()
	}
}

// Finding.

/// Where the files of a source come from.
enum Contents {
	/// The journal's directory.
	Kept(PathBuf),
	/// The blobs of a repository, by the digest of their content.
	Git(PathBuf, BTreeMap<String, String>),
}

impl Contents {
	fn read(&self, digest: &str) -> Result<Vec<u8>, String> {
		let bytes = match self {
			Contents::Kept(dir) => {
				let path = dir.join(digest);
				fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?
			}
			Contents::Git(root, blobs) => {
				let blob = blobs
					.get(digest)
					.ok_or("a file of the commit is missing".to_owned())?;
				git(root, &["cat-file", "blob", blob])?
			}
		};
		if hex(&bytes) != digest {
			return Err("a recorded file is damaged".to_owned());
		}
		Ok(bytes)
	}
}

fn git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
	let mut command = Command::new("git");
	for name in candidate::GIT_PLACES {
		command.env_remove(name);
	}
	let output = command
		.arg("-C")
		.arg(dir)
		.args(args)
		.env("GIT_OPTIONAL_LOCKS", "0")
		.env("LC_ALL", "C")
		.output()
		.map_err(|e| format!("cannot run git: {e}"))?;
	if output.status.success() {
		Ok(output.stdout)
	} else {
		Err(format!(
			"git: {}",
			String::from_utf8_lossy(&output.stderr).trim()
		))
	}
}

/// The source of a generation, as far as it is known.
pub(crate) struct Found {
	pub snapshot: Snapshot,
	record: Record,
	contents: Contents,
	/// The files are those of a commit, and were not kept themselves.
	from_commit: bool,
}

/// The source a snapshot names, with its files. The error says why there
/// are none.
pub(crate) fn find(journal: &SnapshotStore, snapshot: &Snapshot) -> Result<Found, String> {
	if let Some(found) = kept(journal, snapshot)? {
		return Ok(found);
	}
	// A rollback or a recovery activates a system again without building
	// it. The snapshot that built it has the files.
	let mut others = journal.list().unwrap_or_default();
	others.retain(|other| {
		other.id != snapshot.id
			&& other.closure.is_some()
			&& other.closure == snapshot.closure
			&& same_source(&other.source.path, &snapshot.source.path)
	});
	for other in others.iter().rev() {
		if let Some(found) = kept(journal, other)? {
			return Ok(found);
		}
	}
	committed(snapshot)
}

/// Whether two snapshots name the same source. Earlier ones have the name of a
/// link where later ones have the directory that it leads to.
fn same_source(one: &str, other: &str) -> bool {
	let real = |source: &str| {
		let local = rebuild::local_flake_dir(source)?;
		let query = source.find('?').map_or("", |at| &source[at..]);
		Some((fs::canonicalize(local).ok()?, query.to_owned()))
	};
	one == other || real(one).is_some_and(|one| real(other) == Some(one))
}

/// The files that were kept for this very snapshot.
fn kept(journal: &SnapshotStore, snapshot: &Snapshot) -> Result<Option<Found>, String> {
	let path = record_path(journal, &snapshot.id);
	let bytes = match fs::read(&path) {
		Ok(bytes) => bytes,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
	};
	let record: Record = serde_json::from_slice(&bytes)
		.map_err(|e| format!("{} is not valid: {e}", path.display()))?;
	Ok(Some(Found {
		snapshot: snapshot.clone(),
		record,
		contents: Contents::Kept(dir(journal).join(FILES)),
		from_commit: false,
	}))
}

/// The files of the commit a snapshot names, when that is all there was.
fn committed(snapshot: &Snapshot) -> Result<Found, String> {
	let source = &snapshot.source;
	let Some(revision) = &source.revision else {
		return Err(format!(
			"snapshot {} kept no files of {} and names no commit",
			snapshot.id, source.path
		));
	};
	if source.dirty != Some(false) {
		return Err(format!(
			"snapshot {} kept no files, and {} had changes on top of commit {revision} that are not recorded",
			snapshot.id, source.path
		));
	}
	let attribute = source.attribute.as_deref().map(|attribute| {
		attribute
			.strip_suffix(&format!(".{}", rebuild::TOPLEVEL))
			.unwrap_or(attribute)
	});
	let choice = match source.kind {
		SourceKind::Flake => {
			let host = attribute
				.and_then(|base| base.strip_prefix("nixosConfigurations.\""))
				.and_then(|base| base.strip_suffix('"'));
			SourceChoice::Flake(match host {
				Some(host) => format!("{}#{host}", source.path),
				None => source.path.clone(),
			})
		}
		SourceKind::File => SourceChoice::File {
			path: source.path.clone(),
			attribute: attribute
				.filter(|base| !base.is_empty() && *base != rebuild::TOPLEVEL)
				.map(str::to_owned),
		},
	};
	let candidate = Candidates::at(PathBuf::new())
		.draft(&choice, None, None)
		.map_err(|e| e.message)?;
	let root = candidate.root().to_owned();
	let commit = format!("{revision}^{{commit}}");
	git(&root, &["cat-file", "-e", &commit])
		.map_err(|e| format!("commit {revision} is not in {}: {e}", root.display()))?;
	let list = git(&root, &["ls-tree", "-r", "-z", "--full-tree", revision])?;
	let (mut files, mut blobs) = (Manifest::new(), BTreeMap::new());
	for line in String::from_utf8_lossy(&list).split_terminator('\0') {
		let Some((about, name)) = line.split_once('\t') else {
			continue;
		};
		let mut about = about.split(' ');
		let (Some(mode), Some("blob"), Some(blob)) = (about.next(), about.next(), about.next())
		else {
			continue;
		};
		let bytes = git(&root, &["cat-file", "blob", blob])?;
		let entry = if mode == "120000" {
			format!("l:{}", String::from_utf8_lossy(&bytes))
		} else {
			let digest = hex(&bytes);
			blobs.insert(digest.clone(), blob.to_owned());
			format!("{}:{digest}", if mode == "100755" { "x" } else { "f" })
		};
		files.insert(name.to_owned(), entry);
	}
	Ok(Found {
		snapshot: snapshot.clone(),
		record: Record {
			version: VERSION,
			origin: candidate.origin(),
			files,
			modes: BTreeMap::new(),
			edited: Vec::new(),
		},
		contents: Contents::Git(root, blobs),
		from_commit: true,
	})
}

/// How the configuration differs from what a generation was built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Difference {
	/// Files that restoring adds, replaces or, with `exact`, removes.
	pub changes: Vec<Change>,
	/// Files the source did not have.
	pub others: Vec<String>,
}

impl Found {
	pub fn root(&self) -> &Path {
		&self.record.origin.root
	}

	/// Compare the configuration with the recorded files.
	pub fn compare(&self) -> Result<Difference, String> {
		let origin = &self.record.origin;
		let mut candidate = Candidates::at(PathBuf::new())
			.draft(&origin.choice(), origin.nixos_config.as_deref(), None)
			.map_err(|e| e.message)?;
		self.same_place(&candidate)?;
		candidate.include_files(&self.record.files);
		let now = candidate.original_files().map_err(|e| e.message)?;
		let (others, changes) = candidate::file_changes(&now, &self.record.files)
			.into_iter()
			.partition(|change| change.kind == "removed");
		let others: Vec<Change> = others;
		Ok(Difference {
			changes,
			others: others.into_iter().map(|change| change.path).collect(),
		})
	}

	fn same_place(&self, candidate: &Candidate) -> Result<(), String> {
		if candidate.root() == self.root() {
			return Ok(());
		}
		Err(format!(
			"the configuration is in {} now, and was in {}",
			candidate.root().display(),
			self.root().display()
		))
	}

	pub fn json(&self) -> Value {
		let difference = self.compare();
		json!({
			"snapshot": self.snapshot.id,
			"root": self.root(),
			"reference": self.record.origin.reference,
			"attribute": self.record.origin.attribute,
			"revision": self.snapshot.source.revision,
			"dirty": self.snapshot.source.dirty,
			"from_commit": self.from_commit,
			"edited_during_build": self.record.edited,
			"current": difference.as_ref().ok().map(|difference| difference.changes.is_empty()),
			"changes": difference.as_ref().ok().map(|difference| changes_json(&difference.changes)),
			"other_files": difference.as_ref().ok().map(|difference| &difference.others),
			"unknown": difference.as_ref().err(),
		})
	}

	/// What a rollback says about the source, and the command to go with it.
	pub fn advice(&self, generation: u64, profile_flag: &str) -> String {
		let from = format!(
			"generation {generation} was built from {} as snapshot {} recorded it",
			self.root().display(),
			self.snapshot.id
		);
		match self.compare() {
			Ok(difference) if difference.changes.is_empty() => {
				format!("{from}, and the configuration there is still the same")
			}
			Ok(difference) => format!(
				"{from}; {} there {} different now, so the next switch builds another system. `noxi system source restore {generation}{profile_flag}` puts {} back and keeps the current versions",
				plural(difference.changes.len(), "file", "files"),
				if difference.changes.len() == 1 {
					"is"
				} else {
					"are"
				},
				if difference.changes.len() == 1 {
					"it"
				} else {
					"them"
				},
			),
			Err(e) => format!("{from}, which cannot be compared with what is there now: {e}"),
		}
	}
}

fn changes_json(changes: &[Change]) -> Value {
	changes
		.iter()
		.map(|change| json!({ "path": change.path, "change": change.kind }))
		.collect()
}

// Restoring.

/// A restored configuration, or what restoring it would do.
#[derive(Debug)]
pub(crate) struct Restored {
	pub root: PathBuf,
	pub snapshot: String,
	pub changes: Vec<Change>,
	pub others: Vec<String>,
	/// Recorded files that Git ignores by now, which were left out.
	pub ignored: Vec<String>,
	pub kept: Vec<Kept>,
	/// Files that could not keep their owner or group, or that had another hard
	/// link. In a dry run, those that could not.
	pub notes: Vec<String>,
	pub dry_run: bool,
	/// What builds the restored configuration.
	pub check: String,
}

impl Found {
	/// What to say when noxi ends while it restores this.
	pub fn interrupted(&self) -> String {
		format!(
			"{} was being restored from snapshot {id}, and perhaps not all of it is; `noxi system source restore --snapshot {id}` does it again, and the versions it replaced are among the kept files of the candidates",
			self.root().display(),
			id = self.snapshot.id,
		)
	}
}

/// Put the files of `found` back. With `exact`, files it did not have are
/// put aside too. A dry run works in a temporary directory of its own, and
/// changes nothing else.
pub(crate) fn restore(
	found: &Found,
	exact: bool,
	dry_run: bool,
) -> Result<Restored, candidate::Error> {
	let origin = &found.record.origin;
	let unusable = |message: String| candidate::Error {
		code: codes::SOURCE_RESTORE,
		message,
		files: Vec::new(),
		kept: Vec::new(),
		notes: Box::default(),
		help: None,
	};
	let mut all = Candidates::open()?;
	let mut scratch = None;
	if dry_run {
		if let Some(id) = all.unfinished(&origin.root)? {
			return Err(candidate::Error {
				code: codes::PUBLISH,
				help: Some(
					format!(
						"`noxi system candidate refresh {id}` undoes it, and so does restoring without a dry run"
					)
					.into(),
				),
				..unusable(format!(
					"a publish of candidate {id} to {} was interrupted, or is still going on; a dry run does not undo it",
					origin.root.display()
				))
			});
		}
		let dir = tempfile::tempdir()
			.map_err(|e| unusable(format!("cannot create a temporary directory: {e}")))?;
		all = Candidates::at(dir.path().join("candidates"));
		scratch = Some(dir);
	}
	let mut candidate = all.stage_restoration(origin, &found.record.files)?;
	let result = (|| {
		found.same_place(&candidate).map_err(unusable)?;
		let content = |digest: &str| found.contents.read(digest);
		let substituted =
			candidate.substitute(&found.record.files, &found.record.modes, &content, exact)?;
		let (changes, kept, notes) = if dry_run {
			{
				let (changes, notes) = candidate.rehearse()?;
				(changes, Vec::new(), notes)
			}
		} else {
			let done = candidate.overwrite()?;
			(done.changed, done.kept, done.notes)
		};
		let source = match origin.choice() {
			SourceChoice::Flake(reference) => format!("--flake {reference}"),
			SourceChoice::File { path, attribute } => format!(
				"--file {path}{}{}",
				attribute.map_or(String::new(), |attribute| format!(" --attr {attribute}")),
				origin
					.nixos_config
					.as_ref()
					.map_or(String::new(), |config| format!(
						" --nixos-config {}",
						config.display()
					)),
			),
			SourceChoice::Default => String::new(),
		};
		Ok(Restored {
			root: origin.root.clone(),
			snapshot: found.snapshot.id.clone(),
			changes,
			others: substituted.others,
			ignored: substituted.ignored,
			kept,
			notes,
			dry_run,
			check: format!("noxi system build {source}"),
		})
	})();
	if scratch.is_none() {
		// One that still has to be undone stays, and the next command does that.
		let _ = candidate.discard();
	}
	result
}

impl Restored {
	pub fn json(&self) -> Value {
		json!({
			"root": self.root,
			"snapshot": self.snapshot,
			"dry_run": self.dry_run,
			"changes": changes_json(&self.changes),
			"other_files": self.others,
			"ignored": self.ignored,
			"kept": self
				.kept
				.iter()
				.map(|kept| json!({ "path": kept.path, "file": kept.file }))
				.collect::<Vec<_>>(),
			"notes": self.notes,
			"check": self.check,
		})
	}

	/// The same as [`Restored::lines`], for the middle of a sentence.
	pub fn sentence(&self) -> String {
		let changes: Vec<String> = self
			.changes
			.iter()
			.map(|change| format!("{} {}", change.kind, change.path))
			.collect();
		let root = self.root.display();
		let mut text = if changes.is_empty() {
			format!(
				"{root} already had the files snapshot {} recorded",
				self.snapshot
			)
		} else {
			format!(
				"{root} was restored from snapshot {} ({})",
				self.snapshot,
				changes.join(", ")
			)
		};
		if let Some(kept) = self.kept_in() {
			text.push_str(&format!(", and {kept}"));
		}
		for note in self.ignored_text().iter().chain(&self.notes) {
			text.push_str(&format!("; {note}"));
		}
		text
	}

	/// Which recorded files were left out.
	fn ignored_text(&self) -> Option<String> {
		(!self.ignored.is_empty()).then(|| {
			format!(
				"not restored, because Git ignores them there now: {}",
				self.ignored.join(", ")
			)
		})
	}

	/// Where the versions that were replaced are. Every one is below a
	/// directory, by its name, but for one that was left next to its file.
	fn kept_in(&self) -> Option<String> {
		let mut kept: Vec<String> = self
			.kept
			.iter()
			.map(|kept| {
				let depth = Path::new(&kept.path).components().count();
				let dir = kept.file.ancestors().nth(depth);
				let dir = dir.filter(|_| kept.file.ends_with(&kept.path));
				dir.unwrap_or(&kept.file).display().to_string()
			})
			.collect();
		kept.sort();
		kept.dedup();
		(!kept.is_empty())
			.then(|| format!("the versions that were there are in {}", kept.join(" and ")))
	}

	pub fn lines(&self) -> Vec<String> {
		let root = self.root.display();
		let kept = self.kept_in();
		let ignored = self.ignored_text();
		if self.changes.is_empty() {
			let same = format!(
				"{root} already has the {}files snapshot {} recorded",
				if ignored.is_some() { "other " } else { "" },
				self.snapshot
			);
			return std::iter::once(same).chain(ignored).chain(kept).collect();
		}
		let mut lines = vec![format!(
			"{} {root} from snapshot {}:",
			if self.dry_run {
				"would restore"
			} else {
				"restored"
			},
			self.snapshot
		)];
		lines.extend(
			self.changes
				.iter()
				.map(|change| format!("  {} {}", change.kind, change.path)),
		);
		lines.extend(ignored);
		lines.extend(kept);
		lines.extend(self.notes.iter().cloned());
		if !self.others.is_empty() {
			lines.push(format!(
				"left as they are, since the snapshot does not have them: {}",
				self.others.join(", ")
			));
		}
		lines.push(format!(
			"the files were not evaluated; `{}` shows what they build",
			self.check
		));
		lines
	}
}

// The command line.

struct Arguments {
	restore: bool,
	generation: Option<u64>,
	snapshot: Option<String>,
	exact: bool,
	dry_run: bool,
	options: Box<RebuildOptions>,
}

fn parse(args: Vec<String>) -> Result<Option<Arguments>, String> {
	let mut args = args.into_iter();
	let restore = match args.next().as_deref() {
		Some("show") => false,
		Some("restore") => true,
		Some("--help" | "-h" | "help") => return Ok(None),
		Some(other) => return Err(format!("unknown command '{other}'")),
		None => return Err("missing command".to_owned()),
	};
	let mut passed = Vec::new();
	let (mut generation, mut snapshot) = (None, None);
	let (mut exact, mut dry_run) = (false, false);
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.ok_or_else(|| format!("flag '{arg}' requires an argument"))
		};
		match arg.as_str() {
			"--help" | "-h" => return Ok(None),
			"--json" => passed.push(arg),
			"--snapshot" => snapshot = Some(value()?),
			"--exact" if restore => exact = true,
			"--dry-run" if restore => dry_run = true,
			"--profile" | "--profile-name" | "-p" => {
				let value = value()?;
				passed.extend([arg, value]);
			}
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			number if generation.is_none() => {
				generation = Some(
					number
						.parse()
						.map_err(|_| format!("'{number}' is not a generation number"))?,
				);
			}
			operand => return Err(format!("unexpected argument '{operand}'")),
		}
	}
	if generation.is_some() && snapshot.is_some() {
		return Err("name a generation or a snapshot, not both".to_owned());
	}
	Ok(Some(Arguments {
		restore,
		generation,
		snapshot,
		exact,
		dry_run,
		options: rebuild::machine_options(passed)?,
	}))
}

/// The snapshot whose source is asked for.
fn select(args: &Arguments, journal: &SnapshotStore) -> Result<Snapshot, String> {
	if let Some(id) = &args.snapshot {
		return journal.get(id).map_err(|e| e.to_string());
	}
	let profile = &args.options.profile;
	let current = || {
		noxi_store::profiles::find_generations(profile)
			.ok()
			.and_then(|(_, current)| current)
	};
	let number = args
		.generation
		.or_else(current)
		.ok_or_else(|| format!("profile {} has no current generation", profile.display()))?;
	let link = rebuild::generation_link(profile, number);
	let closure = fs::read_link(&link).map_err(|_| {
		format!(
			"generation {number} of {} does not exist",
			profile.display()
		)
	})?;
	journal
		.source_of(profile, number, &closure)
		.ok_or_else(|| format!("no snapshot recorded what generation {number} was built from"))
}

/// Run `noxi system source`.
pub fn main(args: Vec<String>, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let args = match parse(args) {
		Ok(Some(args)) => args,
		Ok(None) => {
			let _ = writeln!(out, "{USAGE}");
			return ExitCode::SUCCESS;
		}
		Err(message) => {
			let _ = writeln!(err, "error: {message}\n{USAGE}");
			return ExitCode::from(2);
		}
	};
	let styling = Styling::for_stderr();
	let mut fail = |message: &str| crate::fail(err, &styling, Some(codes::SOURCE_RESTORE), message);
	let journal = match rebuild::open_journal(&args.options.journal) {
		Some(Ok(journal)) => journal,
		Some(Err(e)) => return fail(&e.to_string()),
		None => return fail("there is no snapshot journal"),
	};
	let found = select(&args, &journal).and_then(|snapshot| find(&journal, &snapshot));
	let found = match found {
		Ok(found) => found,
		Err(message) => return fail(&message),
	};
	let mut kept = Vec::new();
	let (value, lines) = if args.restore {
		match restore(&found, args.exact, args.dry_run) {
			Ok(restored) => {
				let shown = (restored.json(), restored.lines());
				kept = restored.kept;
				shown
			}
			Err(error) => {
				if write!(err, "{}", diagnostic(&error).render(&styling)).is_ok() {
					candidate::told(&error.kept);
				}
				return ExitCode::FAILURE;
			}
		}
	} else {
		(found.json(), show(&found))
	};
	let written = if args.options.json {
		writeln!(out, "{value}")
	} else {
		lines.iter().try_for_each(|line| writeln!(out, "{line}"))
	};
	if written.and_then(|()| out.flush()).is_ok() {
		candidate::told(&kept);
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

/// A refused or failed restoration, with where every version is.
pub(crate) fn diagnostic(error: &candidate::Error) -> Diagnostic {
	let mut diagnostic = Diagnostic::error(Some(error.code), error.message.clone());
	if !error.files.is_empty() {
		diagnostic = diagnostic.note(format!("files: {}", error.files.join(", ")));
	}
	for kept in &error.kept {
		diagnostic = diagnostic.note(format!(
			"a version of {} is in {}",
			kept.path,
			kept.file.display()
		));
	}
	for note in &error.notes {
		diagnostic = diagnostic.note(note.clone());
	}
	if let Some(help) = &error.help {
		diagnostic = diagnostic.help(help.clone());
	}
	diagnostic
}

fn show(found: &Found) -> Vec<String> {
	let source = &found.snapshot.source;
	let mut lines = vec![
		format!("source: {}", found.record.origin.reference),
		format!("directory: {}", found.root().display()),
		format!("snapshot: {}", found.snapshot.id),
	];
	if let Some(revision) = &source.revision {
		lines.push(format!(
			"commit: {revision}{}",
			if source.dirty == Some(true) {
				" with uncommitted changes"
			} else {
				""
			}
		));
	}
	lines.push(format!(
		"files: {}{}",
		found
			.record
			.files
			.values()
			.filter(|entry| *entry != "d")
			.count(),
		if found.from_commit {
			", from the commit"
		} else {
			""
		}
	));
	if !found.record.edited.is_empty() {
		lines.push(format!(
			"edited while the system was built, so it may have been built from another version: {}",
			found.record.edited.join(", ")
		));
	}
	match found.compare() {
		Ok(difference) if difference.changes.is_empty() => {
			lines.push("now: the same".to_owned());
		}
		Ok(difference) => {
			lines.push("restoring it would change:".to_owned());
			lines.extend(
				difference
					.changes
					.iter()
					.map(|change| format!("  {} {}", change.kind, change.path)),
			);
		}
		Err(e) => lines.push(format!("now: not known, {e}")),
	}
	lines
}
