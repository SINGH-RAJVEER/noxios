//! `noxi system candidate`: edit, evaluate and build a configuration in a
//! staged copy, and replace the original only once the result is built.
//!
//! A candidate is a directory with a copy of the configuration and a record
//! of the content digest of every file it was copied from. The copy is what
//! is edited and built, so a configuration that does not build never
//! reaches the original. Publishing first reads the original again: any
//! difference from the recorded digests refuses it. The files are then
//! replaced under a lock, with a journal that restores them when that is
//! interrupted, and the saved configuration is evaluated once more. Only
//! when that gives the derivation that was built is the candidate
//! published; otherwise the original files are put back.
//!
//! A flake in a Git repository is evaluated with what Git says about it:
//! the tracked files, the commit and whether the tree is dirty. The staged
//! copy is therefore a repository of its own, at the same commit with the
//! same index, borrowing the original's objects.
//!
//! # The rule for replacing and removing files
//!
//! Someone can save a file at any moment, in the configuration and in the
//! copy. So everything that replaces or removes one does this:
//!
//! 1. It looks at what is really there, right before. What the operation did
//!    not expect stays, and is reported.
//! 2. It moves the file in one step to a name that nobody edits, and looks
//!    again. Whatever was there at that moment is now at that name.
//! 3. It deletes it there only if that is a version that is recorded and is
//!    also somewhere else, or that nobody needs. Anything else is kept and
//!    named, also when the process is killed before it can say so.
//!
//! "Nobody needs" is only: the version of the copy that a publish wrote and
//! now undoes, and a version of the copy that the original had as well and
//! has replaced. A file that cannot be read is never one of these.
//!
//! | Direction | Where | How |
//! | --- | --- | --- |
//! | publish | [`put`], [`take`] | exchanged with the swap file or renamed to it, looked at there, and given back if it is an edit. The original is in `backup/` |
//! | publish | [`Candidate::changes`] | a file counts as removed when it is not there, not when Git ignores it or it cannot be read |
//! | publish | [`Candidate::begin`] | `backup/` is emptied after [`Candidate::keep_backup`]; files that the original has and that were not copied are refused |
//! | undo, recovery | [`Publish::restore`] | by [`put`] and [`take`]; an edit stays, and the original goes to `kept` |
//! | undo, recovery | [`Publish::settle_one`] | the swap file is deleted when it is spare, and otherwise goes back or beside the file |
//! | undo, recovery | [`Publish::end`] | `backup/` goes after the journal, which goes when all files are back or kept |
//! | refresh | [`Candidate::carry_over`] | exchanged with the new version in `kept`, or renamed to there, and looked at there |
//! | restore a source | [`Candidate::overwrite`] | as a publish, and every version it replaces is copied to `kept` before |
//! | restore a source | [`Candidate::sweep`] | the copy of a restoration that was killed goes, after its `backup/` was looked at as below; one that is at work is locked |
//! | build | [`Candidate::copy_vcs`] | `.git` and `.jj` of the copy are renamed to `kept` if there are commits of their own in them, or something else in the index |
//! | refresh | [`borrow_repository`] | moves the branch and the index of the copy to those of the original and deletes nothing: commits stay in the reflog, and other branches and stashes where they are |
//! | resume | [`Candidate::keep_backup`] | originals in `backup/` without a journal are renamed to `kept` |
//! | discard | [`Candidate::discard`] | the copy is what the user gives up; `backup/` is looked at as above. All of it under the lock |
//!
//! Directories are only removed with `rmdir`, which leaves them if anything
//! is in them.
//!
//! A directory above a file can be a link by now, or become one at any
//! moment, and what is behind it is not the operation's to change. So nothing
//! below the configuration or the copy is created, written, renamed or
//! removed by its path alone: [`Spot`] opens the directories above it one
//! after the other, none through a link, and the change is made in the one it
//! found.
//!
//! | What | Where |
//! | --- | --- |
//! | the original's files and swap files | [`Publish::at`] gives [`take`], and [`replace`] by way of [`Publish::replace`], paths that lead through the open directory |
//! | the original's directories | [`Publish::create_dir`], [`Publish::remove_dir`] |
//! | the copy's files, links and directories | [`Candidate::spot`], [`Candidate::clear_copy`] |
//! | `.git` and `.jj` of the copy | [`Candidate::check_copy`] refuses a copy, and a repository of a Git flake, that is a link; [`borrow_repository`] writes by [`Spot`] |
//! | an earlier source | [`Candidate::substitute`] puts it in the copy by the same functions, and a dry run has a copy in a temporary directory |
//!
//! What the rule cannot cover is a program that keeps a file open
//! and writes to it after it was looked at in step 2, and step 2 itself on a
//! file system without `renameat2`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use noxi_events::{Diagnostic, Styling, Tone, codes};
use noxi_store::lock::{LockType, lock_file, open_lock_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use self::access::Access;
use self::aside::{Aside, move_out, trade};
use self::inside::Spot;
pub(crate) use self::inside::rename_with;
use crate::engine::{self, Overrides};
use crate::rebuild::{self, BuildRequest, Display, SourceChoice};
use crate::snapshot::{SourceKind, Status};

mod access;
mod aside;
mod inside;
mod scope;

pub const USAGE: &str = "usage: noxi system candidate new [--flake PATH[#HOST] | --file PATH [--attr ATTR] [--nixos-config PATH]] [--json]
       noxi system candidate build CANDIDATE [--attr ATTR] [--json] [--events] [--print-build-logs]
       noxi system candidate publish CANDIDATE [--json] [--events]
       noxi system candidate refresh CANDIDATE [--keep-staged | --keep-original] [--json] [FILE...]
       noxi system candidate show|discard CANDIDATE [--json]
       noxi system candidate list [--json]";

/// Environment variable naming the directory candidates are kept in.
pub const DIR_ENV: &str = "NOXI_CANDIDATE_DIR";
const RECORD: &str = "candidate.json";
const JOURNAL: &str = "publish.json";
const SOURCE: &str = "source";
const BACKUP: &str = "backup";
/// In the copy of a restoration: locked while that runs.
const ALIVE: &str = "restoring";
/// Next to the candidates: versions of files that were put aside.
const KEPT: &str = "kept";
const VERSION: u32 = 1;
const JOURNAL_VERSION: u32 = 2;

// Errors.

/// A version of a file that was put aside before it was replaced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
	/// Its name in the configuration.
	pub path: String,
	/// Where the version is now.
	pub file: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
	pub code: &'static str,
	pub message: String,
	/// Files the message is about.
	pub files: Vec<String>,
	/// Where versions of files are that are no longer in their place.
	pub kept: Vec<Kept>,
	/// What else has to be said about files that were written before it.
	pub notes: Box<[String]>,
	pub help: Option<Box<str>>,
}

impl Error {
	fn new(code: &'static str, message: impl Into<String>) -> Self {
		Error {
			code,
			message: message.into(),
			files: Vec::new(),
			kept: Vec::new(),
			notes: Box::default(),
			help: None,
		}
	}

	fn unusable(message: impl Into<String>) -> Self {
		Self::new(codes::CANDIDATE, message)
	}

	fn files(mut self, files: Vec<String>) -> Self {
		self.files = files;
		self
	}

	fn help(mut self, help: impl Into<String>) -> Self {
		self.help = Some(help.into().into());
		self
	}

	/// Take over what was said about files before the error.
	fn note(&mut self, notes: &mut Vec<String>) {
		if !notes.is_empty() {
			let mut all = std::mem::take(&mut self.notes).into_vec();
			all.append(notes);
			self.notes = all.into();
		}
	}

	/// Name `kept` as well.
	fn name(&mut self, kept: Vec<Kept>) {
		for kept in kept {
			if !self.kept.iter().any(|named| named.file == kept.file) {
				self.kept.push(kept);
			}
		}
	}
}

type Result<T> = std::result::Result<T, Error>;

/// Attach what was being done to an I/O error.
fn during<'a>(what: &'a str, path: &'a Path) -> impl FnOnce(io::Error) -> Error + 'a {
	move |e| Error::unusable(format!("cannot {what} {}: {e}", path.display()))
}

// Manifests.

/// The files of a configuration by relative path, each with its content:
/// `f:` or, when executable, `x:` and the SHA-256 digest, `l:` and the
/// target of a link, or `d` for a directory.
pub type Manifest = BTreeMap<String, String>;

fn digest(path: &Path) -> io::Result<String> {
	let mut file = File::open(path)?;
	let mut hasher = Sha256::new();
	let mut buffer = vec![0; 64 * 1024];
	loop {
		match file.read(&mut buffer)? {
			0 => break,
			n => hasher.update(&buffer[..n]),
		}
	}
	Ok(hasher
		.finalize()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect())
}

fn is_missing(e: &io::Error) -> bool {
	matches!(
		e.kind(),
		io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
	)
}

/// What the file `path` leads to is.
fn content(path: &Path, metadata: &fs::Metadata) -> io::Result<Option<String>> {
	if metadata.is_dir() {
		return Ok(Some("d".to_owned()));
	}
	if !metadata.is_file() {
		// Sockets and pipes are not part of a configuration.
		return Ok(None);
	}
	let kind = if metadata.permissions().mode() & 0o111 == 0 {
		"f"
	} else {
		"x"
	};
	Ok(Some(format!("{kind}:{}", digest(path)?)))
}

/// What is at `path` itself, a link not being followed; `None` for nothing.
fn raw(path: &Path) -> io::Result<Option<String>> {
	match path.symlink_metadata() {
		Ok(metadata) if metadata.is_symlink() => {
			let target = path.read_link()?;
			Ok(Some(format!("l:{}", target.to_string_lossy())))
		}
		Ok(metadata) => content(path, &metadata),
		Err(e) if is_missing(&e) => Ok(None),
		Err(e) => Err(e),
	}
}

/// What the entry of a file begins with that nobody may read.
const UNREADABLE: &str = "unreadable";
/// The entry of what is no file, link or directory.
const SPECIAL: &str = "special";

/// Whether an entry of the copy can be written to the original.
fn is_readable(entry: &str) -> bool {
	!entry.starts_with(UNREADABLE) && entry != SPECIAL
}

/// [`raw`], for telling versions of a file apart: one that nobody may read,
/// or that is no file, is a version too, and not one that was recorded.
fn version(path: &Path) -> io::Result<Option<String>> {
	match raw(path) {
		Ok(None) if path.symlink_metadata().is_ok() => Ok(Some(SPECIAL.to_owned())),
		Err(e) if e.kind() == io::ErrorKind::PermissionDenied => match path.symlink_metadata() {
			Ok(metadata) => Ok(Some(format!(
				"{UNREADABLE}:{}:{:?}",
				metadata.ino(),
				Stamp::of(&metadata)
			))),
			Err(_) => Err(e),
		},
		version => version,
	}
}

/// What can be told of a file without reading it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
	size: u64,
	modified: (i64, i64),
}

impl Stamp {
	fn of(metadata: &fs::Metadata) -> Self {
		Stamp {
			size: metadata.len(),
			modified: (metadata.mtime(), metadata.mtime_nsec()),
		}
	}
}

/// What is at `relative` below `root`; `None` for nothing. Links in
/// `follow` count as the file they lead to, while they lead to one.
fn entry(
	root: &Path,
	relative: &str,
	follow: &BTreeMap<String, PathBuf>,
) -> io::Result<Option<String>> {
	let path = root.join(relative);
	if follow.contains_key(relative)
		&& path.is_symlink()
		&& let Ok(metadata) = path.metadata()
	{
		return content(&path, &metadata);
	}
	raw(&path)
}

/// Whether `name` is in the directory `dir`, at any depth.
fn is_below(name: &str, dir: &str) -> bool {
	name.strip_prefix(dir)
		.is_some_and(|rest| rest.starts_with('/'))
}

/// Whether an entry is a file with content, not a link or a directory.
fn is_regular(entry: &str) -> bool {
	entry.starts_with("f:") || entry.starts_with("x:")
}

/// Whether version control keeps its own state there.
fn is_vcs(name: &OsStr) -> bool {
	name == ".git" || name == ".jj"
}

/// The outermost link among the directories above `name` below `root`.
fn link_above(root: &Path, name: &str) -> Option<String> {
	let mut above: Vec<&str> = Path::new(name)
		.ancestors()
		.skip(1)
		.filter_map(Path::to_str)
		.filter(|dir| !dir.is_empty())
		.collect();
	above.reverse();
	above
		.into_iter()
		.find(|dir| root.join(dir).is_symlink())
		.map(str::to_owned)
}

/// Every path below `root` except version-control directories.
fn walk(root: &Path) -> io::Result<Vec<String>> {
	let mut found = Vec::new();
	let mut queue = vec![PathBuf::new()];
	while let Some(dir) = queue.pop() {
		let entries = match fs::read_dir(root.join(&dir)) {
			Ok(entries) => entries,
			// Reported when the copy reads it.
			Err(e) if e.kind() == io::ErrorKind::PermissionDenied && dir != Path::new("") => {
				continue;
			}
			Err(e) => return Err(e),
		};
		for entry in entries {
			let entry = entry?;
			if is_vcs(&entry.file_name()) {
				continue;
			}
			let path = dir.join(entry.file_name());
			let Some(name) = path.to_str() else {
				return Err(io::Error::other(format!(
					"the name of {} is not UTF-8",
					root.join(&path).display()
				)));
			};
			found.push(name.to_owned());
			if entry.file_type()?.is_dir() {
				queue.push(path);
			}
		}
	}
	Ok(found)
}

/// What a Git hook, or a command that Git runs, has in its environment. It
/// names a repository, an index or a directory for objects, and Git would use
/// that instead of the one of the directory it is run for.
pub(crate) const GIT_PLACES: [&str; 8] = [
	"GIT_DIR",
	"GIT_COMMON_DIR",
	"GIT_WORK_TREE",
	"GIT_INDEX_FILE",
	"GIT_OBJECT_DIRECTORY",
	"GIT_ALTERNATE_OBJECT_DIRECTORIES",
	"GIT_NAMESPACE",
	"GIT_PREFIX",
];

fn git(dir: &Path) -> Command {
	let mut command = Command::new("git");
	for name in GIT_PLACES {
		command.env_remove(name);
	}
	command
		.arg("-C")
		.arg(dir)
		// The repository is in `dir`, or there is none.
		.env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap_or(dir))
		.env("GIT_OPTIONAL_LOCKS", "0")
		.env("LC_ALL", "C")
		.stdin(Stdio::null());
	command
}

fn run(command: &mut Command) -> std::result::Result<Vec<u8>, String> {
	let output = command
		.output()
		.map_err(|e| format!("cannot run {}: {e}", command.get_program().display()))?;
	if output.status.success() {
		Ok(output.stdout)
	} else {
		Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
	}
}

fn run_with(command: &mut Command, input: &[u8]) -> std::result::Result<Vec<u8>, String> {
	let mut child = command
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()
		.map_err(|e| e.to_string())?;
	let mut stdin = child.stdin.take();
	let input = input.to_owned();
	let writer = std::thread::spawn(move || {
		if let Some(stdin) = &mut stdin {
			let _ = stdin.write_all(&input);
		}
	});
	let output = child.wait_with_output().map_err(|e| e.to_string())?;
	let _ = writer.join();
	if output.status.success() {
		Ok(output.stdout)
	} else {
		Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
	}
}

fn names(output: &[u8]) -> Vec<String> {
	output
		.split(|byte| *byte == 0)
		.filter(|name| !name.is_empty())
		.map(|name| String::from_utf8_lossy(name).into_owned())
		.collect()
}

// Records.

/// How the source is read, which decides what the staged copy has to
/// reproduce.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Layout {
	/// A flake in a Git repository: the files Git knows, and its commit.
	GitFlake,
	/// Everything in the directory.
	Directory,
}

/// A successful build.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Built {
	/// The flake output, when it is not the system.
	attribute: Option<String>,
	/// The digest of the staged manifest it was built from.
	source: String,
	derivation: String,
	closure: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
	version: u32,
	id: String,
	created_at: u64,
	/// The directory that was copied.
	root: PathBuf,
	layout: Layout,
	kind: String,
	/// The flake reference without its fragment, or the file, as given.
	reference: String,
	/// The host of a flake, or the `--attr` of a file.
	attribute: Option<String>,
	/// Where the flake or the file is below `root`; `None` when the file is
	/// elsewhere, such as `<nixpkgs/nixos>`.
	entry: Option<String>,
	/// The NixOS configuration `<nixos-config>` stands for, below `root`.
	nixos_config: Option<String>,
	/// `--nixos-config`, as given.
	given_config: Option<PathBuf>,
	/// The directory that was named, when that is a link to the
	/// configuration's.
	#[serde(default)]
	given: Option<PathBuf>,
	/// The configuration's own directory below `root`, when that is a
	/// repository with other things in it. See [`scope`].
	#[serde(default)]
	own: Option<String>,
	/// Files of `root` that count as the configuration's as well, because an
	/// earlier source has them.
	#[serde(default)]
	also: BTreeSet<String>,
	/// The original's files when they were copied.
	base: Manifest,
	/// Links out of the configuration that were copied as files, with the
	/// files they lead to.
	followed: BTreeMap<String, PathBuf>,
	/// What could not be read.
	unreadable: Vec<String>,
	/// Links to somewhere in the configuration by its absolute path, which
	/// lead to the same place in the copy instead.
	#[serde(default)]
	relinked: BTreeMap<String, Relinked>,
	/// Files that both sides changed, as they were when that was reported.
	#[serde(default)]
	conflicts: BTreeMap<String, Conflict>,
	/// The commits that the version-control directories of the copy had when
	/// they were copied.
	#[serde(default)]
	commits: BTreeMap<String, String>,
	/// The last builds, all of one source.
	built: Vec<Built>,
	published: bool,
	/// It is the copy with which an earlier source is restored, and goes when
	/// that is done.
	#[serde(default)]
	restoring: bool,
}

/// A link that leads into the copy, and in the original to the same place.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Relinked {
	/// Where it leads, below the copy and below the original.
	below: PathBuf,
	/// The link in the original.
	original: String,
}

/// The two versions of a file that both sides changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Conflict {
	staged: Option<String>,
	original: Option<String>,
}

/// One file that a publish replaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Replacement {
	path: String,
	/// What is at `target` before and after.
	before: Option<String>,
	after: Option<String>,
	/// Its number among the kept originals.
	backup: usize,
	/// The file that is written: `path` below the configuration, or what a
	/// link there leads to. Journals of version 1 do not have it.
	#[serde(default)]
	target: Option<PathBuf>,
	/// The original's permissions. Journals before `access` have only the mode.
	#[serde(default)]
	mode: Option<u32>,
	#[serde(default)]
	access: Option<Access>,
	/// Of the published file, to know it when it cannot be read.
	#[serde(default)]
	written: Option<Stamp>,
}

/// A publish in progress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
	/// Version 1 journals do not say.
	#[serde(default)]
	version: Option<u32>,
	/// The configuration, which version 1 has only in the record.
	#[serde(default)]
	root: Option<PathBuf>,
	files: Vec<Replacement>,
	/// Directories that did not exist, outermost first.
	directories: Vec<String>,
	/// Directories that are removed, outermost first, with their mode.
	#[serde(default)]
	removed: Vec<(String, u32)>,
	/// Files that Git is told about.
	tracked: Vec<String>,
	/// Entries of Git's index that give way to those, as `git ls-files
	/// --stage -z` has them.
	#[serde(default)]
	untracked: String,
	/// Edits that an earlier publish of the candidate left beside the files,
	/// and has reported.
	#[serde(default)]
	edits: Vec<PathBuf>,
}

/// How the staged copy differs from what it was copied from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
	pub path: String,
	pub kind: &'static str,
}

fn changes(before: &Manifest, after: &Manifest) -> Vec<Change> {
	let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
	names
		.into_iter()
		.filter_map(|name| {
			let kind = match (before.get(name), after.get(name)) {
				(None, Some(_)) => "added",
				(Some(_), None) => "removed",
				(Some(a), Some(b)) if a != b => "modified",
				_ => return None,
			};
			Some(Change {
				path: name.clone(),
				kind,
			})
		})
		.collect()
}

/// `changes` without directories, which come and go with their files.
pub(crate) fn file_changes(before: &Manifest, after: &Manifest) -> Vec<Change> {
	let files = |manifest: &Manifest| -> Manifest {
		manifest
			.iter()
			.filter(|(_, entry)| *entry != "d")
			.map(|(name, entry)| (name.clone(), entry.clone()))
			.collect()
	};
	changes(&files(before), &files(after))
}

/// The file `name` of `manifest`; `None` for a directory.
fn file(manifest: &Manifest, name: &str) -> Option<String> {
	manifest.get(name).filter(|entry| *entry != "d").cloned()
}

/// A build's result link, which building in the configuration's directory
/// leaves behind and which says nothing about the configuration.
pub(crate) fn is_result(manifest: &Manifest, name: &str) -> bool {
	(name == "result" || name.starts_with("result-"))
		&& manifest
			.get(name)
			.is_some_and(|entry| entry.starts_with("l:/nix/store/"))
}

fn manifest_digest(manifest: &Manifest) -> String {
	let mut hasher = Sha256::new();
	for (name, entry) in manifest.iter().filter(|(_, entry)| *entry != "d") {
		hasher.update(name.as_bytes());
		hasher.update([0]);
		hasher.update(entry.as_bytes());
		hasher.update([0]);
	}
	hasher
		.finalize()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect()
}

fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
	let dir = path.parent().unwrap_or(Path::new("."));
	let mut file = tempfile::NamedTempFile::new_in(dir)?;
	serde_json::to_writer_pretty(&mut file, value)?;
	file.write_all(b"\n")?;
	file.as_file().sync_all()?;
	file.persist(path).map_err(|e| e.error)?;
	sync_dir(dir);
	Ok(())
}

fn sync_dir(dir: &Path) {
	if let Ok(dir) = File::open(dir) {
		let _ = dir.sync_all();
	}
}

/// Copy the file or link at `from` to `to`, where nothing is, and make sure
/// it is on the disk.
fn copy_entry(from: &Path, to: &Path) -> io::Result<()> {
	if from.symlink_metadata()?.is_symlink() {
		symlink(from.read_link()?, to)?;
	} else {
		copy_file(from, to)?;
		File::open(to)?.sync_all()?;
	}
	sync_dir(to.parent().unwrap_or(Path::new(".")));
	Ok(())
}

/// Put the finished file `swap` at `to`, unless `to` is not `before` then:
/// `false`. What is replaced is looked at once more when nobody can edit it
/// there any longer. `swap` is only deleted when it was found to be `before`
/// or `after`; an edit goes back, or stays there if yet another one was made
/// meanwhile.
fn put(swap: &Path, to: &Path, before: Option<&str>, after: &str) -> io::Result<bool> {
	if version(to)?.as_deref() != before {
		fs::remove_file(swap)?;
		return Ok(false);
	}
	racing(to);
	let flags = match before {
		Some(_) => libc::RENAME_EXCHANGE,
		None => libc::RENAME_NOREPLACE,
	};
	match rename_with(swap, to, flags) {
		Ok(Some(())) => {}
		Ok(None) => return fs::rename(swap, to).map(|()| true),
		Err(e) if is_missing(&e) || e.kind() == io::ErrorKind::AlreadyExists => {
			fs::remove_file(swap)?;
			return Ok(false);
		}
		Err(e) => return Err(e),
	}
	step()?;
	racing(to);
	if before.is_none() {
		return Ok(true);
	}
	if version(swap)?.as_deref() == before {
		return fs::remove_file(swap).map(|()| true);
	}
	give_back(swap, to, after)?;
	if version(swap)?.as_deref() == Some(after) {
		fs::remove_file(swap)?;
	}
	Ok(false)
}

/// Exchange the edit at `swap` for `ours`, which took its place at `to`. If
/// someone saved another one there meanwhile, that is the one that stays, and
/// the earlier is at `swap` again.
fn give_back(swap: &Path, to: &Path, ours: &str) -> io::Result<()> {
	for _ in 0..2 {
		match rename_with(swap, to, libc::RENAME_EXCHANGE) {
			// Someone removed it: that is an edit as well.
			Err(e) if is_missing(&e) => return Ok(()),
			exchanged => exchanged?,
		};
		step()?;
		racing(to);
		if version(swap)?.as_deref() == Some(ours) {
			break;
		}
	}
	Ok(())
}

/// Remove `path`, unless it is not `expected` then: `false`. As with
/// [`put`], it is looked at once more under the name `swap`.
fn take(path: &Path, expected: Option<&str>, swap: &Path) -> io::Result<bool> {
	if version(path)?.as_deref() != expected {
		return Ok(false);
	}
	racing(path);
	match rename_with(path, swap, libc::RENAME_NOREPLACE) {
		Ok(Some(())) => {}
		Ok(None) => return fs::remove_file(path).map(|()| true),
		Err(e) if is_missing(&e) => return Ok(false),
		Err(e) => return Err(e),
	}
	step()?;
	racing(path);
	if version(swap)?.as_deref() == expected {
		return fs::remove_file(swap).map(|()| true);
	}
	match rename_with(swap, path, libc::RENAME_NOREPLACE) {
		Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
		_ => Ok(false),
	}
}

/// Put the file or link at `from`, whose entry is `after`, at `to` in one
/// step, unless `to` is not `before` when it is replaced: then `false`. The
/// owner stays that of the file it replaces, or of the directory. It is an
/// error if `from` is not what was recorded any more. `prefix` names the file
/// while it is written, and `swap` is its name once it is complete. `once` is
/// for a file that has to get the owner, mode, group and access list it once
/// had; others get those of the file they replace. The text returned says what
/// became of the file when not all of that could be kept, or when it had
/// another hard link.
fn replace(
	from: &Path,
	to: &Path,
	before: Option<&str>,
	after: &str,
	prefix: &str,
	swap: &Path,
	once: Option<Access>,
) -> io::Result<(bool, Option<String>)> {
	let dir = to
		.parent()
		.ok_or_else(|| io::Error::other("a file has no directory"))?;
	let owner = to
		.symlink_metadata()
		.or_else(|_| dir.metadata())
		.map(|metadata| (metadata.uid(), metadata.gid()))?;
	let own = |path: &Path| -> io::Result<()> {
		// Only root can give files away.
		// SAFETY: `geteuid` has no preconditions.
		if unsafe { libc::geteuid() } == 0 {
			std::os::unix::fs::lchown(path, Some(owner.0), Some(owner.1))?;
		}
		Ok(())
	};
	let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", from.display()));
	let metadata = from.symlink_metadata().map_err(named)?;
	let mut changed = Vec::new();
	if to
		.symlink_metadata()
		.is_ok_and(|to| to.is_file() && to.nlink() > 1)
	{
		changed.push(
			"had another hard link, which keeps the earlier version and is separated from it now"
				.to_owned(),
		);
	}
	if metadata.is_symlink() {
		let mut link = from.read_link()?;
		// A link into the copy stands for one into the original.
		if let Some(wanted) = after.strip_prefix("l:")
			&& link.to_string_lossy() != wanted
		{
			link = PathBuf::from(wanted);
		}
		let temporary = tempfile::Builder::new()
			.prefix(prefix)
			.make_in(dir, |path| symlink(&link, path))?;
		own(temporary.path())?;
		temporary
			.into_temp_path()
			.persist_noclobber(swap)
			.map_err(|e| e.error)?;
	} else {
		let mut temporary = tempfile::Builder::new().prefix(prefix).tempfile_in(dir)?;
		io::copy(&mut File::open(from).map_err(named)?, &mut temporary)?;
		own(temporary.path())?;
		// A file that is replaced keeps its mode but for what the content
		// says about it: whether it can be executed.
		let new = metadata.permissions().mode();
		let access = match once {
			Some(once) => Some(once),
			None => Access::of(to)?.map(|access| {
				let old = access.mode;
				let mode = match (new & 0o111 != 0, old & 0o111 != 0) {
					(true, false) => old | (old & 0o444) >> 2 | 0o100,
					(false, true) => old & !0o111,
					_ => old,
				};
				Access { mode, ..access }
			}),
		};
		match access {
			Some(access) => changed.extend(access.give(temporary.as_file())?),
			None => temporary
				.as_file()
				.set_permissions(fs::Permissions::from_mode(new & 0o7777))?,
		}
		if let Ok(modified) = metadata.modified() {
			temporary.as_file().set_modified(modified)?;
		}
		temporary.as_file().sync_all()?;
		if raw(temporary.path())?.as_deref() != Some(after) {
			return Err(io::Error::other(format!(
				"{} was changed or damaged since it was recorded",
				from.display()
			)));
		}
		temporary.persist_noclobber(swap).map_err(|e| e.error)?;
	}
	let done = put(swap, to, before, after)?;
	sync_dir(dir);
	Ok((
		done,
		(done && !changed.is_empty()).then(|| changed.join("; it ")),
	))
}

// Versions that are put aside.

impl Kept {
	fn text(&self) -> String {
		format!("{} is kept in {}", self.path, self.file.display())
	}
}

// Undoing a publish.

/// Called before every change of the original, so that a test can stop the
/// work there.
#[cfg(not(test))]
fn step() -> io::Result<()> {
	Ok(())
}

/// Called when a file was found to be as expected and is about to be
/// replaced or removed, so that a test can edit it then.
#[cfg(not(test))]
fn racing(_file: &Path) {}

#[cfg(test)]
use tests::{racing, step};

/// The files of a publish in progress.
struct Publish {
	/// The candidate's directory.
	dir: PathBuf,
	/// The configuration.
	root: PathBuf,
	journal: Journal,
	/// Files that could not keep their owner or group, or that had another
	/// hard link.
	notes: RefCell<Vec<String>>,
}

/// What became of the original files.
#[derive(Debug, Default)]
struct Undone {
	/// Something had been written, and was undone.
	restored: bool,
	/// Files that someone else edited since, which are left as they are.
	edited: Vec<String>,
	/// Files that could not be put back, and why.
	failed: Vec<(String, String)>,
	/// Where the versions of these are that are not in their place.
	kept: Vec<Kept>,
	/// The journal, which is still there when something failed.
	journal: PathBuf,
}

impl Undone {
	fn is_clean(&self) -> bool {
		self.edited.is_empty() && self.failed.is_empty()
	}

	/// Say in `error` what became of the original files.
	fn tell(self, mut error: Error) -> Error {
		let what = if !self.failed.is_empty() {
			error.code = codes::PUBLISH;
			error.help = Some(format!(
				"once the cause is removed, any `noxi system candidate` command for this configuration restores them; to leave everything as it is now instead, first copy the versions named here to where you want them, then remove {}",
				self.journal.display()
			).into());
			format!(
				"some of the original files could not be restored: {}",
				self.failed
					.iter()
					.map(|(name, reason)| format!("{name} ({reason})"))
					.collect::<Vec<_>>()
					.join(", ")
			)
		} else if !self.edited.is_empty() {
			let edited = "edits that were made meanwhile were kept";
			if self.restored {
				format!("{edited}, and the other original files were restored")
			} else {
				edited.to_owned()
			}
		} else if self.restored {
			"the original files were restored".to_owned()
		} else {
			"nothing was changed".to_owned()
		};
		error.message = format!("{}; {what}", error.message);
		if !self.is_clean() {
			error.files = self
				.failed
				.into_iter()
				.map(|(name, _)| name)
				.chain(self.edited)
				.collect();
		}
		error.kept.extend(self.kept);
		error
	}
}

impl Publish {
	/// End the journal: every file is in its place or kept. The backups are
	/// spare then.
	fn end(&self) -> io::Result<()> {
		step()?;
		fs::remove_file(self.dir.join(JOURNAL))?;
		// For tests; there is nothing left that can fail.
		let _ = step();
		let _ = fs::remove_dir_all(self.dir.join(BACKUP));
		Ok(())
	}

	/// The interrupted publish of the candidate in `dir`, if it has one and
	/// it is not known to be of another configuration than `root`. The
	/// record is only read as far as it is needed.
	fn load(dir: &Path, root: &Path) -> Result<Option<Self>> {
		let path = dir.join(JOURNAL);
		let bytes = match fs::read(&path) {
			Ok(bytes) => bytes,
			Err(e) if is_missing(&e) => return Ok(None),
			Err(e) => return Err(during("read", &path)(e)),
		};
		let record: Value = fs::read(dir.join(RECORD))
			.ok()
			.and_then(|bytes| serde_json::from_slice(&bytes).ok())
			.unwrap_or_default();
		let journal = serde_json::from_slice::<Journal>(&bytes);
		let of = match &journal {
			Ok(Journal { root: Some(of), .. }) => Some(of.clone()),
			_ => record["root"].as_str().map(PathBuf::from),
		};
		if of.as_ref().is_some_and(|of| of != root) {
			return Ok(None);
		}
		let refused = |reason: String| {
			Error::new(
				codes::PUBLISH,
				format!(
					"the interrupted publish in {} cannot be undone: {reason}",
					dir.display()
				),
			)
			.help(format!(
				"the files it replaced are numbered in {}; put them back, then remove {}",
				dir.join(BACKUP).display(),
				path.display()
			))
		};
		let mut journal = journal.map_err(|e| refused(format!("its journal is damaged: {e}")))?;
		if journal.version.unwrap_or(1) > JOURNAL_VERSION {
			return Err(refused(
				"it was written by a newer version of noxi".to_owned(),
			));
		}
		if of.is_none() {
			return Err(refused(
				"it does not say which configuration it is of".to_owned(),
			));
		}
		for file in &mut journal.files {
			if file.target.is_none() {
				file.target = Some(
					record["followed"][&file.path]
						.as_str()
						.map_or_else(|| root.join(&file.path), PathBuf::from),
				);
			}
		}
		Ok(Some(Publish {
			dir: dir.to_owned(),
			root: root.to_owned(),
			journal,
			notes: RefCell::default(),
		}))
	}

	/// Put the version `after` of `file`, which is at `from`, in its place,
	/// unless `before` is not there: `false`.
	fn replace(
		&self,
		file: &Replacement,
		from: &Path,
		before: Option<&str>,
		after: &str,
		once: Option<Access>,
	) -> io::Result<bool> {
		self.at(file, |path, swap| {
			let (done, note) = replace(from, path, before, after, &self.prefix(), swap, once)?;
			// Its path only means something while the directory is open.
			let note = note.map(|note| format!("{} {note}", self.target(file).display()));
			let mut notes = self.notes.borrow_mut();
			if let Some(note) = note
				&& !notes.contains(&note)
			{
				notes.push(note);
			}
			Ok(done)
		})
	}

	fn target(&self, file: &Replacement) -> PathBuf {
		file.target
			.clone()
			.unwrap_or_else(|| self.root.join(&file.path))
	}

	fn backup(&self, file: &Replacement) -> PathBuf {
		self.dir.join(BACKUP).join(file.backup.to_string())
	}

	/// Whether a link took the place of a directory above `file`, so that
	/// whatever is at its path now is not what the publish is about.
	fn is_linked(&self, file: &Replacement) -> bool {
		let target = self.target(file);
		if target.starts_with(&self.root) {
			return link_above(&self.root, &file.path).is_some();
		}
		// It had no links in it when it was found.
		let parent = target.parent().unwrap_or(&target);
		fs::canonicalize(parent).is_ok_and(|real| real != parent)
	}

	/// Do `work` with the paths of `file` and of its swap file. They lead to the
	/// directory that was found, also when a link takes its place meanwhile.
	/// `false` if one did before.
	fn at(
		&self,
		file: &Replacement,
		work: impl FnOnce(&Path, &Path) -> io::Result<bool>,
	) -> io::Result<bool> {
		let target = self.target(file);
		let spot = match target.strip_prefix(&self.root) {
			Ok(name) => Spot::at(&self.root, name),
			// It had no links in it when it was found.
			Err(_) => Spot::at(Path::new("/"), target.strip_prefix("/").unwrap_or(&target)),
		};
		match spot {
			Err(_) if self.is_linked(file) => Ok(false),
			Err(e) => Err(e),
			Ok(spot) => {
				let path = spot.path()?;
				let swap = self.swap(file);
				work(
					&path,
					&path.with_file_name(swap.file_name().unwrap_or_default()),
				)
			}
		}
	}

	/// The name of `file` while it is exchanged with its new version.
	fn swap(&self, file: &Replacement) -> PathBuf {
		self.target(file)
			.with_file_name(format!("{}swap-{}", self.prefix(), file.backup))
	}

	/// What the names of temporary files start with.
	fn prefix(&self) -> String {
		format!(
			".noxi-{}-",
			self.dir.file_name().unwrap_or_default().to_string_lossy()
		)
	}

	/// Create `name` for the owner of the directory it is in.
	fn create_dir(&self, name: &str, mode: Option<u32>) -> io::Result<()> {
		let spot = Spot::at(&self.root, name)?;
		spot.create_new_dir()?;
		let dir = spot.open_dir()?;
		let parent = self.root.join(name);
		if let Some(parent) = parent.parent().and_then(|parent| parent.metadata().ok()) {
			// SAFETY: `geteuid` has no preconditions.
			if unsafe { libc::geteuid() } == 0 {
				fchown(&dir, Some(parent.uid()), Some(parent.gid()))?;
			}
		}
		if let Some(mode) = mode {
			dir.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
		}
		Ok(())
	}

	/// Remove `name` if it is an empty directory.
	fn remove_dir(&self, name: &str) -> io::Result<()> {
		Spot::at(&self.root, name)?.remove_dir()
	}

	/// Write the files of the copy at `source`. Whoever calls this ends the
	/// journal or undoes it.
	fn apply(&self, source: &Path) -> Result<()> {
		let failed = |what: &str, path: &Path, e: io::Error| {
			Error::new(
				codes::PUBLISH,
				format!("cannot {what} {}: {e}", path.display()),
			)
		};
		// An edit since the conflict check is not overwritten.
		let edited = |name: &str| {
			Error::new(
				codes::SOURCE_CHANGED,
				"the configuration was edited while it was published",
			)
			.files(vec![name.to_owned()])
		};
		for file in self
			.journal
			.files
			.iter()
			.filter(|file| file.after.is_none())
		{
			let target = self.target(file);
			step().map_err(|e| failed("remove", &target, e))?;
			let taken = self.at(file, |path, swap| take(path, file.before.as_deref(), swap));
			let taken = match taken {
				Err(e) if is_missing(&e) => false,
				taken => taken.map_err(|e| failed("remove", &target, e))?,
			};
			if !taken || self.is_linked(file) {
				return Err(edited(&file.path));
			}
		}
		for (name, _) in self.journal.removed.iter().rev() {
			let dir = self.root.join(name);
			let needed = self.journal.files.iter().any(|file| {
				file.after.is_some() && (file.path == *name || is_below(name, &file.path))
			});
			let removed = step().and_then(|()| self.remove_dir(name));
			match removed {
				Err(_) if link_above(&self.root, name).is_some() => return Err(edited(name)),
				// Something the copy does not know about is in it.
				Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty && !needed => {}
				removed => removed.map_err(|e| failed("remove", &dir, e))?,
			}
		}
		for name in &self.journal.directories {
			let created = step().and_then(|()| self.create_dir(name, None));
			if link_above(&self.root, name).is_some() {
				return Err(edited(name));
			}
			created.map_err(|e| failed("create", &self.root.join(name), e))?;
		}
		for file in &self.journal.files {
			let Some(after) = &file.after else { continue };
			let target = self.target(file);
			let written = step().and_then(|()| {
				let from = source.join(&file.path);
				self.replace(file, &from, file.before.as_deref(), after, None)
			});
			let written = written.map_err(|e| failed("replace", &target, e))?;
			// Writing takes a moment.
			if !written || self.is_linked(file) {
				return Err(edited(&file.path));
			}
		}
		if !self.journal.tracked.is_empty() {
			step().map_err(|e| failed("track files in", &self.root, e))?;
			run(git(&self.root)
				.args(["add", "--intent-to-add", "--"])
				.args(&self.journal.tracked))
			.map_err(|e| Error::new(codes::PUBLISH, format!("git add: {e}")))?;
		}
		Ok(())
	}

	/// Undo what was written because of `error`, and say in it what became
	/// of the original files.
	fn undo(&self, error: Error) -> Error {
		self.restore().tell(error)
	}

	/// Put the original files back and end the journal. Whatever goes wrong
	/// with one file, the others are restored; the journal stays until all
	/// are.
	fn restore(&self) -> Undone {
		let mut undone = Undone {
			journal: self.dir.join(JOURNAL),
			..Undone::default()
		};
		let mut aside = Aside::new(&self.dir, &self.root);
		let journal = &self.journal;
		// What cannot be settled yet is tried again, and reported, at the end.
		self.settle(&mut undone);
		// What the publish added goes first, so that a directory or a file
		// can return to its place.
		let (added, replaced): (Vec<_>, Vec<_>) =
			journal.files.iter().partition(|file| file.before.is_none());
		for file in added {
			let mut remove = || -> io::Result<bool> {
				let current = self.current(file)?;
				if current == file.after {
					step()?;
					let taken =
						self.at(file, |path, swap| take(path, file.after.as_deref(), swap))?;
					undone.restored |= taken;
					if taken {
						return Ok(true);
					}
				}
				// A directory in its place is what was there before.
				Ok(matches!(self.current(file)?.as_deref(), None | Some("d")))
			};
			match remove() {
				Ok(true) => {}
				Ok(false) => undone.edited.push(file.path.clone()),
				Err(e) => undone.failed.push((file.path.clone(), e.to_string())),
			}
		}
		for name in journal.directories.iter().rev() {
			// Only when nothing else was put there.
			let dir = self.root.join(name);
			if dir.symlink_metadata().is_ok_and(|dir| dir.is_dir()) {
				match step().and_then(|()| self.remove_dir(name)) {
					// One behind a link is another one.
					Err(_) if link_above(&self.root, name).is_some() => {}
					Err(e) if e.kind() != io::ErrorKind::DirectoryNotEmpty => {
						undone.failed.push((name.clone(), e.to_string()));
					}
					_ => {}
				}
			}
		}
		for (name, mode) in &journal.removed {
			if link_above(&self.root, name).is_some() {
				undone.edited.push(name.clone());
			} else if matches!(raw(&self.root.join(name)), Ok(None)) {
				match step().and_then(|()| self.create_dir(name, Some(*mode))) {
					Ok(()) => undone.restored = true,
					Err(e) => undone.failed.push((name.clone(), e.to_string())),
				}
			}
		}
		for file in replaced {
			let Some(before) = &file.before else { continue };
			let (target, backup) = (self.target(file), self.backup(file));
			let mut put_back = || -> Result<bool> {
				let current = self.current(file).map_err(during("read", &target))?;
				if current.as_ref() == Some(before) {
					return Ok(true);
				}
				let written = current == file.after
					&& !self.is_linked(file)
					&& step()
						.and_then(|()| {
							let once = match (&file.access, file.mode) {
								(None, Some(mode)) => {
									Access::of(&target)?.map(|access| Access { mode, ..access })
								}
								(access, _) => access.clone(),
							};
							self.replace(file, &backup, current.as_deref(), before, once)
						})
						.map_err(during("restore", &target))?;
				if written {
					undone.restored = true;
				} else {
					// It may be the published one that cannot be read by now.
					self.current(file).map_err(during("read", &target))?;
					aside.keep(&file.path, &backup, before)?;
				}
				Ok(written)
			};
			match put_back() {
				Ok(true) => {}
				Ok(false) => undone.edited.push(file.path.clone()),
				Err(e) => {
					undone.failed.push((file.path.clone(), e.message));
					if raw(&backup).is_ok_and(|entry| entry.as_ref() == Some(before)) {
						undone.kept.push(Kept {
							path: file.path.clone(),
							file: backup,
						});
					}
				}
			}
		}
		if let Err(e) = self.restore_index() {
			undone.failed.push(("the index of Git".to_owned(), e));
		}
		for (name, reason) in self.settle(&mut undone) {
			// What became of the file itself was said already.
			if let Some((_, said)) = undone.failed.iter_mut().find(|(path, _)| *path == name) {
				said.push_str(&format!("; {reason}"));
			} else {
				undone.failed.push((name, reason));
			}
		}
		// Also those that a process renamed that was killed before it said so.
		for kept in journal.files.iter().flat_map(|file| self.edits(file)) {
			undone.edited.push(kept.path.clone());
			aside.expect(&kept.path, kept.file, Vec::new());
		}
		// A link whose file was published leads elsewhere by now, or is no
		// link: that is an edit as well, whatever became of the file.
		for file in &journal.files {
			let (link, target) = (self.root.join(&file.path), self.target(file));
			if target == link {
				continue;
			}
			let is_edited = match fs::canonicalize(&link) {
				Ok(leads) => leads != target,
				// It may lead to the file, and that is what is gone.
				Err(e) if is_missing(&e) => {
					!link.is_symlink() || version(&target).is_ok_and(|there| there.is_some())
				}
				Err(_) => false,
			};
			if is_edited {
				undone.edited.push(file.path.clone());
			}
		}
		undone.edited.sort();
		undone.edited.dedup();
		if undone.failed.is_empty() {
			// From here on, nothing but this list says where they are. An undone
			// publish without one is still better than one that is not undone.
			let _ = aside.announce();
			if let Err(e) = self.end() {
				undone.failed.push((JOURNAL.to_owned(), e.to_string()));
			}
		}
		undone.kept.extend(aside.close());
		undone
	}

	/// Make Git forget the files it was told about and that are gone again,
	/// and know those again that gave way to them. Its index is only written
	/// if it was changed.
	fn restore_index(&self) -> std::result::Result<(), String> {
		let journal = &self.journal;
		if journal.tracked.is_empty() && journal.untracked.is_empty() {
			return Ok(());
		}
		let listed = run(git(&self.root).args(["ls-files", "--stage", "-z"]))?;
		let listed: BTreeSet<String> = names(&listed).into_iter().collect();
		let known: BTreeSet<&str> = listed
			.iter()
			.filter_map(|entry| Some(entry.split_once('\t')?.1))
			.collect();
		let forgotten: Vec<&String> = journal
			.tracked
			.iter()
			.filter(|name| known.contains(name.as_str()))
			.filter(|name| raw(&self.root.join(name)).is_ok_and(|entry| entry.is_none()))
			.collect();
		if !forgotten.is_empty() {
			step().map_err(|e| e.to_string())?;
			run(git(&self.root)
				.args(["update-index", "--force-remove", "--"])
				.args(&forgotten))?;
		}
		if names(journal.untracked.as_bytes())
			.iter()
			.any(|entry| !listed.contains(entry))
		{
			run_with(
				git(&self.root).args(["update-index", "-z", "--index-info"]),
				journal.untracked.as_bytes(),
			)?;
		}
		Ok(())
	}

	/// What is in the place of `file` now. Behind a link that took the place
	/// of a directory, there is nothing that was written. It is an error if
	/// that cannot be read and may be the published version.
	fn current(&self, file: &Replacement) -> io::Result<Option<String>> {
		let target = self.target(file);
		if target.starts_with(&self.root) && link_above(&self.root, &file.path).is_some() {
			return Ok(None);
		}
		let current = version(&target)?;
		if current
			.as_ref()
			.is_some_and(|entry| entry.starts_with(UNREADABLE))
		{
			let stamp = Stamp::of(&target.symlink_metadata()?);
			if file.after.as_deref().is_some_and(is_regular)
				&& file.written.is_none_or(|written| written == stamp)
			{
				return Err(io::Error::new(
					io::ErrorKind::PermissionDenied,
					"it cannot be read, and can be the published version",
				));
			}
		}
		Ok(current)
	}

	/// Whether `found`, which is in the swap file of `file`, is not needed
	/// there: it is the published version, or the original, which is in its
	/// place or kept.
	fn is_spare(&self, file: &Replacement, found: &str) -> bool {
		let found = Some(found.to_owned());
		found == file.after
			|| found == file.before
				&& [self.target(file), self.backup(file)]
					.iter()
					.any(|path| version(path).is_ok_and(|there| there == found))
	}

	/// Empty the swap files that an edit, an error or a killed process left,
	/// and remove the temporary files. Returns the files for which that is
	/// not possible, and why.
	fn settle(&self, undone: &mut Undone) -> Vec<(String, String)> {
		let mut failed = Vec::new();
		for file in &self.journal.files {
			if let Err(e) = self.settle_one(file, undone) {
				let swap = self.swap(file);
				let what = match version(&swap) {
					Ok(None) => continue,
					Ok(left) if left == file.before => "the original is also",
					Ok(left) if left == file.after => "the published version is also",
					Ok(Some(left)) if is_readable(&left) => "an edit of it is still",
					_ => "a version of it that cannot be read is still",
				};
				failed.push((
					file.path.clone(),
					format!("{what} in {}: {e}", swap.display()),
				));
			}
		}
		// Those of files that were not complete yet. Nobody edits these.
		let (prefix, swap) = (self.prefix(), format!("{}swap-", self.prefix()));
		let dirs: BTreeSet<PathBuf> = self
			.journal
			.files
			.iter()
			.filter(|file| !self.is_linked(file))
			.filter_map(|file| self.target(file).parent().map(Path::to_owned))
			.collect();
		for entry in dirs
			.iter()
			.filter_map(|dir| fs::read_dir(dir).ok())
			.flatten()
			.flatten()
		{
			let name = entry.file_name();
			let name = name.to_string_lossy();
			if name.starts_with(&prefix) && !name.starts_with(&swap) {
				let _ = fs::remove_file(entry.path());
			}
		}
		failed
	}

	/// Empty the swap file of `file`. It is only deleted when it was found to
	/// be spare. Anything else was in the place of `file` when that was
	/// replaced, and goes back there. If something else is there by now, it
	/// stays where it is, under a name of its own.
	fn settle_one(&self, file: &Replacement, undone: &mut Undone) -> io::Result<()> {
		if version(&self.swap(file))?.is_none() {
			return Ok(());
		}
		if !self.at(file, |path, swap| {
			self.settle_at(file, path, swap, undone).map(|()| true)
		})? {
			// Someone moved the directory with it in it, and put a link there.
			undone.edited.push(file.path.clone());
		}
		Ok(())
	}

	/// The same, where the file is at `target` and its swap file at `swap`.
	fn settle_at(
		&self,
		file: &Replacement,
		target: &Path,
		swap: &Path,
		undone: &mut Undone,
	) -> io::Result<()> {
		let Some(left) = version(swap)? else {
			return Ok(());
		};
		if !self.is_spare(file, &left) {
			let there = version(target)?;
			step()?;
			racing(target);
			match &there {
				None => match rename_with(swap, target, libc::RENAME_NOREPLACE) {
					Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
					_ => {}
				},
				Some(ours) if there == file.after => give_back(swap, target, ours)?,
				Some(_) => {}
			}
			if Some(&left) != file.before.as_ref() {
				undone.edited.push(file.path.clone());
			} else if version(target)? == file.before {
				undone.restored = true;
			}
		}
		// The exchange can have brought another edit here.
		let Some(left) = version(swap)? else {
			return Ok(());
		};
		step()?;
		if self.is_spare(file, &left) {
			return fs::remove_file(swap);
		}
		for number in 1.. {
			let name = target.with_file_name(format!("{}{number}", self.edit_prefix(target)));
			match rename_with(swap, &name, libc::RENAME_NOREPLACE) {
				Ok(Some(())) => break,
				Ok(None) => return Err(io::ErrorKind::Unsupported.into()),
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
				Err(e) => return Err(e),
			}
		}
		sync_dir(target.parent().unwrap_or(Path::new(".")));
		step()
	}

	/// What the names start with that edits of `target` get which cannot go
	/// back to their place. They end in a number, so that nothing which reads
	/// every `.nix` file of a directory takes them for modules.
	fn edit_prefix(&self, target: &Path) -> String {
		format!(
			"{}.noxi-edited-{}-",
			target.file_name().unwrap_or_default().to_string_lossy(),
			self.dir.file_name().unwrap_or_default().to_string_lossy()
		)
	}

	/// The edits of `file` that this publish left beside it.
	fn edits(&self, file: &Replacement) -> Vec<Kept> {
		let mut found = self.edits_beside(&self.target(file));
		found.retain(|path| !self.journal.edits.contains(path));
		let swap = self.swap(file);
		if version(&swap).is_ok_and(|left| {
			left.is_some_and(|left| self.is_linked(file) || !self.is_spare(file, &left))
		}) {
			found.push(swap);
		}
		found
			.into_iter()
			.map(|path| Kept {
				path: file.path.clone(),
				file: path,
			})
			.collect()
	}

	fn edits_beside(&self, target: &Path) -> Vec<PathBuf> {
		let prefix = self.edit_prefix(target);
		let mut found: Vec<PathBuf> = target
			.parent()
			.and_then(|dir| fs::read_dir(dir).ok())
			.into_iter()
			.flatten()
			.flatten()
			.filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
			.map(|entry| entry.path())
			.collect();
		found.sort();
		found
	}
}

// The store of candidates.

/// Where candidates are kept.
#[derive(Clone, Debug)]
pub struct Candidates {
	dir: PathBuf,
}

/// One candidate.
#[derive(Debug)]
pub struct Candidate {
	dir: PathBuf,
	record: Record,
	/// Versions of files that this or an earlier command put aside, and that
	/// have to be named.
	kept: Vec<Kept>,
	/// What else has to be said about the files that were written.
	notes: Vec<String>,
	/// The lock of a restoration on its copy.
	alive: Option<Held>,
}

impl Candidates {
	/// `NOXI_CANDIDATE_DIR`, or `noxi/candidates` in the user's state
	/// directory.
	pub fn open() -> Result<Self> {
		let from = |name: &str| {
			std::env::var_os(name)
				.filter(|value| !value.is_empty())
				.map(PathBuf::from)
		};
		let dir = from(DIR_ENV)
			.or_else(|| from("XDG_STATE_HOME").map(|dir| dir.join("noxi/candidates")))
			.or_else(|| from("HOME").map(|dir| dir.join(".local/state/noxi/candidates")))
			.ok_or_else(|| Error::unusable("neither HOME nor XDG_STATE_HOME is set"))?;
		Ok(Self::at(dir))
	}

	pub fn at(dir: PathBuf) -> Self {
		Candidates { dir }
	}

	/// Those that the candidate `id` is one of, which can be a directory.
	fn of(id: &str) -> Result<Self> {
		match Path::new(id).parent() {
			Some(dir) if id.contains('/') => Ok(Self::at(dir.to_owned())),
			_ => Self::open(),
		}
	}

	/// A candidate by its id or its directory.
	pub fn get(&self, id: &str) -> Result<Candidate> {
		let dir = if id.contains('/') {
			PathBuf::from(id)
		} else {
			self.dir.join(id)
		};
		let bytes = match fs::read(dir.join(RECORD)) {
			Ok(bytes) => bytes,
			Err(e) if e.kind() == io::ErrorKind::NotFound => {
				return Err(Error::unusable(format!("there is no candidate '{id}'"))
					.help("run `noxi system candidate list` to see them"));
			}
			Err(e) => return Err(during("read", &dir.join(RECORD))(e)),
		};
		let help = format!(
			"it is in {}; remove that yourself once nothing in it is needed",
			dir.display()
		);
		let read: Value = serde_json::from_slice(&bytes).map_err(|e| {
			Error::unusable(format!("the record of candidate '{id}' is damaged: {e}"))
				.help(help.clone())
		})?;
		if read["version"] != VERSION {
			return Err(Error::unusable(format!(
				"candidate '{id}' was written by another version of noxi"
			))
			.help(help));
		}
		let record: Record = serde_json::from_value(read).map_err(|e| {
			Error::unusable(format!("the record of candidate '{id}' is damaged: {e}")).help(help)
		})?;

		Ok(Candidate {
			dir,
			record,
			kept: Vec::new(),
			notes: Vec::new(),
			alive: None,
		})
	}

	/// The names of what is in the directory with a file `file` in it, except
	/// for what is left of discarded ones.
	fn having(&self, file: &str) -> Result<Vec<String>> {
		let mut ids: Vec<String> = match fs::read_dir(&self.dir) {
			Ok(entries) => entries
				.filter_map(|entry| entry.ok()?.file_name().into_string().ok())
				.filter(|name| {
					!name.starts_with('.')
						&& self.dir.join(name).join(file).symlink_metadata().is_ok()
				})
				.collect(),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
			Err(e) => return Err(during("read", &self.dir)(e)),
		};
		ids.sort();
		Ok(ids)
	}

	/// Every candidate, or why it cannot be used. The copy of a restoration
	/// is only one when that was killed.
	pub fn list(&self) -> Result<Vec<Result<Candidate>>> {
		Ok(self
			.having(RECORD)?
			.iter()
			.filter(|id| !is_alive(&self.dir.join(id)))
			.map(|id| self.get(id))
			.collect())
	}

	/// The candidate with an unfinished publish of `root`, which another
	/// command undoes or is still at. Nothing is changed.
	pub(crate) fn unfinished(&self, root: &Path) -> Result<Option<String>> {
		for id in self.having(JOURNAL)? {
			if Publish::load(&self.dir.join(&id), root)?.is_some() {
				return Ok(Some(id));
			}
		}
		Ok(None)
	}

	/// The configuration `choice` names, as a candidate that is not copied.
	pub(crate) fn draft(
		&self,
		choice: &SourceChoice,
		nixos_config: Option<&Path>,
		hostname: Option<&str>,
	) -> Result<Candidate> {
		let unresolved = |message| Error::new(codes::RESOLVE_SOURCE, message);
		let resolved = rebuild::resolve(choice, hostname).map_err(unresolved)?;
		let suffix = format!(".{}", rebuild::TOPLEVEL);
		let base = resolved.attribute.strip_suffix(&suffix);
		let mut reference = resolved.source.clone();
		// `place` is the directory of the main file.
		let (root, layout, entry, config, attribute, own, place);
		match resolved.kind {
			SourceKind::Flake => {
				let dir = resolved.flake_dir.clone().ok_or_else(|| {
					unresolved(format!(
						"'{}' is not a local flake, so there is nothing to edit",
						resolved.source
					))
				})?;
				// The flake may be a link into the real configuration.
				let dir = fs::canonicalize(dir.join("flake.nix"))
					.ok()
					.and_then(|flake| Some(flake.parent()?.to_owned()))
					.unwrap_or(dir);
				let remote = reference.starts_with("git+file://");
				let plain = reference.starts_with("path:");
				let above = (!plain)
					.then(|| dir.ancestors().find(|dir| dir.join(".git").exists()))
					.flatten();
				(root, layout) = match above {
					Some(root) if scope::is_git(root) => (root.to_owned(), Layout::GitFlake),
					_ => (dir.clone(), Layout::Directory),
				};
				if plain {
					let query = reference.find('?').map_or("", |at| &reference[at..]);
					reference = format!("path:{}{query}", dir.display());
				} else if above.is_some() && layout == Layout::Directory && !remote {
					// What is there is no repository, and a flake reference
					// without a scheme would be taken for one in it.
					reference = format!("path:{}", dir.display());
				} else if !remote {
					reference = dir.to_string_lossy().into_owned();
				}
				place = dir.clone();
				own = None;
				entry = Some(relative(&dir, &root)?);
				config = None;
				attribute = base
					.and_then(|base| base.strip_prefix("nixosConfigurations.\""))
					.and_then(|base| base.strip_suffix('"'))
					.map(str::to_owned);
			}
			SourceKind::File => {
				layout = Layout::Directory;
				attribute = base.map(str::to_owned);
				let lookup = resolved.source.starts_with('<');
				let file = if lookup {
					let config = nixos_config
						.map_or_else(default_nixos_config, |path| Ok(path.to_owned()))?;
					if config.is_dir() {
						config.join("default.nix")
					} else {
						config
					}
				} else {
					PathBuf::from(&resolved.source)
				};
				let real = |path: &Path| fs::canonicalize(path).map_err(during("open", path));
				if !file.exists() {
					return Err(unresolved(format!(
						"configuration file '{}' does not exist",
						file.display()
					)));
				}
				// Paths in the file are relative to where it really is, unless
				// that is the store, where nothing can be edited.
				let file = match real(&file)? {
					stored if stored.starts_with("/nix/store") => file,
					real => real,
				};
				let name = file.file_name().unwrap_or_default().to_owned();
				let dir = real(file.parent().unwrap_or(Path::new("/")))?;
				root = scope::repository(&dir).unwrap_or(&dir).to_owned();
				own = (root != dir).then(|| relative(&dir, &root)).transpose()?;
				place = dir.clone();
				let below = relative(&dir.join(&name), &root)?;
				(entry, config) = if lookup {
					(None, Some(below))
				} else {
					(Some(below), None)
				};
			}
		}
		if root == Path::new("/") || is_home(&root) && layout == Layout::Directory && own.is_none()
		{
			return Err(unresolved(format!(
				"the configuration's directory is {}, which is too much to copy; keep it in a directory of its own",
				root.display()
			)));
		}

		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default();
		let id = id(now.as_millis());
		Ok(Candidate {
			dir: self.dir.join(&id),
			record: Record {
				version: VERSION,
				id,
				created_at: now.as_secs(),
				root,
				layout,
				kind: resolved.kind.as_str().to_owned(),
				reference,
				attribute,
				entry,
				nixos_config: config,
				given_config: nixos_config.map(Path::to_owned),
				given: named(choice, nixos_config).filter(|given| *given != place),
				own,
				also: BTreeSet::new(),
				base: Manifest::new(),
				followed: BTreeMap::new(),
				unreadable: Vec::new(),
				relinked: BTreeMap::new(),
				conflicts: BTreeMap::new(),
				commits: BTreeMap::new(),
				built: Vec::new(),
				published: false,
				restoring: false,
			},
			kept: Vec::new(),
			notes: Vec::new(),
			alive: None,
		})
	}

	/// Copy the configuration `choice` names.
	pub fn stage(
		&self,
		choice: &SourceChoice,
		nixos_config: Option<&Path>,
		hostname: Option<&str>,
	) -> Result<Candidate> {
		self.stage_draft(self.draft(choice, nixos_config, hostname)?)
	}

	/// Copy the configuration of `origin`, to restore an earlier source with.
	/// `files` are that source's.
	pub(crate) fn stage_restoration(&self, origin: &Origin, files: &Manifest) -> Result<Candidate> {
		let mut candidate = self.draft(&origin.choice(), origin.nixos_config.as_deref(), None)?;
		candidate.record.restoring = true;
		candidate.include_files(files);
		self.stage_draft(candidate)
	}

	fn stage_draft(&self, mut candidate: Candidate) -> Result<Candidate> {
		fs::create_dir_all(&self.dir).map_err(during("create", &self.dir))?;
		// Configurations can hold secrets.
		let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
		for next in 1.. {
			match fs::create_dir(&candidate.dir) {
				Ok(()) => break,
				// This process created another one in the same moment.
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
					let now = SystemTime::now()
						.duration_since(UNIX_EPOCH)
						.unwrap_or_default();
					candidate.record.id = id(now.as_millis() + next);
					candidate.dir = self.dir.join(&candidate.record.id);
				}
				Err(e) => return Err(during("create", &candidate.dir)(e)),
			}
		}
		let copied = candidate.with_lock(|candidate| {
			if candidate.record.restoring {
				let path = candidate.dir.join(ALIVE);
				candidate.alive = hold(&path, true).map_err(during("lock", &path))?;
				// Whenever it is killed, the next command knows what this is.
				candidate.save()?;
			}
			candidate.recover()?;
			candidate.copy()?;
			candidate.save()
		});
		if let Err(e) = copied {
			let _ = fs::remove_dir_all(&candidate.dir);
			return Err(e);
		}
		Ok(candidate)
	}
}

/// Lock the file at `path`. A new one is waited for, since `is_alive` can have
/// it for a moment. `None` if it is not there, or another process has it.
fn hold(path: &Path, new: bool) -> io::Result<Option<Held>> {
	let Some(file) = open_lock_file(path, new)? else {
		return Ok(None);
	};
	Ok(lock_file(&file, LockType::Write, new)?.then_some(Held(file)))
}

/// Whether the candidate in `dir` is the copy of a restoration that runs.
fn is_alive(dir: &Path) -> bool {
	let path = dir.join(ALIVE);
	path.symlink_metadata().is_ok() && matches!(hold(&path, false), Ok(None))
}

/// The id of a candidate that this process creates.
fn id(number: u128) -> String {
	format!("{number:x}-{:x}", std::process::id())
}

/// Whether `dir`, which has no links in it, is the home directory.
fn is_home(dir: &Path) -> bool {
	std::env::var_os("HOME")
		.is_some_and(|home| dir == home || fs::canonicalize(home).is_ok_and(|home| dir == home))
}

/// The directory that `choice` names, as the user wrote it, when that is a
/// place in the file system.
fn named(choice: &SourceChoice, nixos_config: Option<&Path>) -> Option<PathBuf> {
	let dir = match choice {
		SourceChoice::Default => PathBuf::from(rebuild::DEFAULT_FLAKE_DIR),
		SourceChoice::Flake(reference) => {
			let reference = reference.split('#').next().unwrap_or_default();
			match rebuild::local_flake_dir(reference)? {
				"" => PathBuf::from("."),
				dir => PathBuf::from(dir),
			}
		}
		SourceChoice::File { path, .. } => {
			let path = if path.starts_with('<') {
				nixos_config?
			} else {
				Path::new(path)
			};
			if path.is_dir() {
				path.to_owned()
			} else {
				std::path::absolute(path).ok()?.parent()?.to_owned()
			}
		}
	};
	std::path::absolute(dir).ok()
}

fn relative(path: &Path, root: &Path) -> Result<String> {
	path.strip_prefix(root)
		.ok()
		.and_then(Path::to_str)
		.map(str::to_owned)
		.ok_or_else(|| {
			Error::unusable(format!(
				"{} is not a path below {}",
				path.display(),
				root.display()
			))
		})
}

/// What `<nixos-config>` stands for.
fn default_nixos_config() -> Result<PathBuf> {
	let settings = rebuild::load_settings(false).map_err(Error::unusable)?;
	let entries = match std::env::var("NIX_PATH") {
		Ok(path) => noxi_eval::parse_nix_path(&path),
		Err(_) => settings
			.get_list("nix-path", &[])
			.into_iter()
			.map(str::to_owned)
			.collect(),
	};
	Ok(entries
		.iter()
		.find_map(|entry| entry.strip_prefix("nixos-config="))
		.map_or_else(|| "/etc/nixos/configuration.nix".into(), PathBuf::from))
}

/// A locked file, which is unlocked when this goes. Closing it is not enough:
/// a process that another thread is just starting has it open as well.
#[derive(Debug)]
struct Held(File);

impl Drop for Held {
	fn drop(&mut self) {
		let _ = lock_file(&self.0, LockType::None, false);
	}
}

impl Candidate {
	pub fn id(&self) -> &str {
		&self.record.id
	}

	/// The directory to edit: the copy of [`Candidate::root`].
	pub fn source(&self) -> PathBuf {
		self.dir.join(SOURCE)
	}

	/// The place of `name` in the copy, to change what is there. The
	/// directories above it are created if they are missing.
	fn spot(&self, name: &str) -> io::Result<Spot> {
		// From the candidate's directory, since `source` can be a link too.
		Spot::making(&self.dir, Path::new(SOURCE).join(name))
	}

	/// Remove whatever is in the place of `name` in the copy, and nothing that
	/// is behind a link.
	fn clear_copy(&self, name: &str) -> Result<()> {
		self.spot(name)
			.and_then(|spot| spot.clear(&self.dir))
			.map_err(during("remove", &self.source().join(name)))
	}

	/// Refuse a copy that is a link, or whose repository is one: changing it
	/// would change something else, such as the original.
	fn check_copy(&self) -> Result<()> {
		let mut paths = vec![self.source()];
		if self.record.layout == Layout::GitFlake {
			paths.push(self.source().join(".git"));
		}
		for path in paths {
			if path.symlink_metadata().is_ok_and(|found| !found.is_dir()) {
				return Err(Error::unusable(format!(
					"{} is not the directory that noxi made, and what it leads to is not changed",
					path.display()
				))
				.help(format!(
					"put the directory back, or run `noxi system candidate discard {}`, which leaves what it leads to alone, and begin again",
					self.id()
				)));
			}
		}
		Ok(())
	}

	/// The directory that was copied.
	pub fn root(&self) -> &Path {
		&self.record.root
	}

	/// [`Candidate::root`] for a message, with the link to it that the user
	/// named.
	fn place(&self) -> String {
		let root = self.record.root.display();
		match &self.record.given {
			Some(given) if fs::canonicalize(given).is_ok_and(|real| real == self.record.root) => {
				format!("{} ({root})", given.display())
			}
			_ => root.to_string(),
		}
	}

	/// The files that were copied from other places of the repository than the
	/// configuration's own directory.
	fn elsewhere(&self) -> Vec<&String> {
		let Some(own) = &self.record.own else {
			return Vec::new();
		};
		let files = self.record.base.iter().filter(|(_, entry)| *entry != "d");
		files
			.map(|(name, _)| name)
			.filter(|name| !is_below(name, own))
			.collect()
	}

	/// What was copied, in words.
	fn copied(&self) -> String {
		let root = self.record.root.display();
		match (&self.record.own, self.record.layout) {
			(Some(own), _) => {
				let own = format!("everything in {}", self.record.root.join(own).display());
				match self.elsewhere().len() {
					0 => {
						format!("{own}; nothing in it names another file of the repository {root}")
					}
					count => format!(
						"{own}, and {} of the repository {root} that it names: {}",
						noxi_events::status::plural(count, "file", "files"),
						some(&self.elsewhere())
					),
				}
			}
			(None, Layout::GitFlake) => {
				format!("the files of the repository {root} that Git does not ignore")
			}
			(None, Layout::Directory) => format!("everything in {root}"),
		}
	}

	/// Count the files of an earlier source as the configuration's too.
	pub(crate) fn include_files(&mut self, files: &Manifest) {
		if self.record.own.is_some() {
			let files = files.iter().filter(|(_, entry)| *entry != "d");
			self.record.also = files.map(|(name, _)| name.clone()).collect();
		}
	}

	fn save(&self) -> Result<()> {
		let path = self.dir.join(RECORD);
		write_json(&path, &self.record).map_err(during("write", &path))
	}

	/// Hold the lock of the original configuration, which one candidate at
	/// a time may replace. Everything that changes files of the configuration
	/// or the candidate is done in `work`, but for the building itself, and by
	/// the record as it is then.
	fn with_lock<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
		self.locked(false, work)
	}

	/// [`Candidate::with_lock`]; with `wait`, whoever has it is waited for.
	fn locked<T>(&mut self, wait: bool, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
		let locks = self.dir.with_file_name("locks");
		fs::create_dir_all(&locks).map_err(during("create", &locks))?;
		let mut hasher = Sha256::new();
		hasher.update(self.record.root.as_os_str().as_bytes());
		let name: String = hasher.finalize()[..16]
			.iter()
			.map(|byte| format!("{byte:02x}"))
			.collect();
		let path = locks.join(name);
		let file = open_lock_file(&path, true)
			.map_err(during("open", &path))?
			.ok_or_else(|| Error::unusable("the lock file disappeared"))?;
		if !lock_file(&file, LockType::Write, wait).map_err(during("lock", &path))? {
			return Err(Error::unusable(format!(
				"another candidate of {} is being staged or published",
				self.record.root.display()
			))
			.help("try again when it has finished"));
		}
		let _held = Held(file);
		if !self.dir.is_dir() {
			return Err(Error::unusable(format!(
				"candidate '{}' was discarded meanwhile",
				self.id()
			)));
		}
		// Another command may have changed it since it was read. One that is
		// damaged, or not written yet, does not keep a publish from being
		// undone.
		let path = self.dir.join(RECORD);
		if let Some(record) = fs::read(&path)
			.ok()
			.and_then(|bytes| serde_json::from_slice::<Record>(&bytes).ok())
			.filter(|record| record.root == self.record.root)
		{
			self.record = record;
		}
		work(self).map_err(|mut e| {
			e.name(std::mem::take(&mut self.kept));
			e.note(&mut self.notes);
			e
		})
	}

	/// The names to look at in the original or in the copy. A submodule is one
	/// entry, as a flake sees it. Of the original they are only what belongs to
	/// the configuration, and all that is in the copy does.
	fn names(&self, dir: &Path) -> Result<Vec<String>> {
		if let Some(own) = self.record.own.as_ref().filter(|_| dir == self.record.root) {
			return scope::files(dir, own, &self.record.also).map_err(during("read", dir));
		}
		match self.record.layout {
			Layout::Directory => walk(dir).map_err(during("read", dir)),
			Layout::GitFlake => {
				let list = |args: &[&str]| {
					run(git(dir).args(["ls-files", "-z"]).args(args)).map_err(|e| {
						Error::unusable(format!("git ls-files in {}: {e}", dir.display()))
					})
				};
				let mut names = names(&list(&["--cached"])?);
				let others = ["--others", "--exclude-standard", "--"];
				// A flake does not see what Git does not know, and in a home
				// directory that is everything else.
				let own = self.record.entry.as_deref().filter(|own| {
					!own.is_empty() && dir == self.record.root && is_home(&self.record.root)
				});
				names.extend(self::names(&list(
					&[&others[..], &[own.unwrap_or(".")]].concat(),
				)?));
				names.sort();
				names.dedup();
				Ok(names)
			}
		}
	}

	/// The entries below `dir`, with the links in `follow` followed. A file in
	/// `known` counts also when Git ignores it by now: it is there.
	fn entries(
		&self,
		dir: &Path,
		names: &[String],
		follow: &BTreeMap<String, PathBuf>,
		known: &Manifest,
	) -> Result<Manifest> {
		let mut manifest = Manifest::new();
		for name in names {
			// Git still knows the files of a directory that a link replaced.
			if self.record.layout == Layout::GitFlake && link_above(dir, name).is_some() {
				continue;
			}
			match entry(dir, name, follow) {
				Ok(Some(entry)) => {
					manifest.insert(name.clone(), entry);
				}
				Ok(None) => {}
				Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
				Err(e) => return Err(during("read", &dir.join(name))(e)),
			}
		}
		for name in known.keys() {
			if manifest.contains_key(name) || link_above(dir, name).is_some() {
				continue;
			}
			match entry(dir, name, follow) {
				Ok(Some(entry)) if entry != "d" => {
					manifest.insert(name.clone(), entry);
				}
				Err(e) if e.kind() != io::ErrorKind::PermissionDenied => {
					return Err(during("read", &dir.join(name))(e));
				}
				_ => {}
			}
		}
		Ok(manifest)
	}

	fn manifest(&self, dir: &Path, staged: bool) -> Result<Manifest> {
		if staged {
			self.staged(&Manifest::new())
		} else {
			let names = self.names(dir)?;
			self.entries(dir, &names, &self.record.followed, &self.record.base)
		}
	}

	/// What is in the copy. Files that cannot be read are there too, and so is
	/// whatever is in the place of the files in `original`, whether Git ignores
	/// it or not.
	fn staged(&self, original: &Manifest) -> Result<Manifest> {
		let source = self.source();
		let names = self.names(&source)?;
		let mut manifest = self.entries(&source, &names, &BTreeMap::new(), &self.record.base)?;
		let look = |name: &str| -> Result<Option<String>> {
			let path = source.join(name);
			match version(&path) {
				// Below a directory that cannot be read.
				Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
					Ok(Some(UNREADABLE.to_owned()))
				}
				found => found.map_err(during("read", &path)),
			}
		};
		for name in names.iter().chain(self.record.base.keys()) {
			if manifest.contains_key(name) || link_above(&source, name).is_some() {
				continue;
			}
			if let Some(found) = look(name)?.filter(|found| found != "d")
				// Sockets and pipes are not part of a configuration, unless they
				// are in the place of a file.
				&& (found != SPECIAL || self.record.base.contains_key(name))
			{
				manifest.insert(name.clone(), found);
			}
		}
		for (name, _) in original.iter().filter(|(_, entry)| *entry != "d") {
			// A directory can have files in it that Git ignores.
			if manifest.get(name).is_some_and(|entry| entry != "d") {
				continue;
			}
			let mut paths: Vec<&str> = Path::new(name)
				.ancestors()
				.filter_map(Path::to_str)
				.filter(|path| !path.is_empty())
				.collect();
			paths.reverse();
			for path in paths {
				match look(path)? {
					None => break,
					Some(found) if found != "d" => {
						manifest.entry(path.to_owned()).or_insert(found);
						break;
					}
					Some(_) if path != name => {}
					Some(_) => {
						let dir = source.join(name);
						for below in walk(&dir).map_err(during("read", &dir))? {
							let below = format!("{name}/{below}");
							if let Some(found) = look(&below)?.filter(|found| found != "d") {
								manifest.entry(below).or_insert(found);
							}
						}
					}
				}
			}
		}
		for (name, entry) in &mut manifest {
			*entry = self.original_entry(name, std::mem::take(entry));
		}
		Ok(manifest)
	}

	/// What the entry of `name` in the copy stands for: a link into the copy
	/// for one into the original.
	fn original_entry(&self, name: &str, entry: String) -> String {
		let Some(below) = entry
			.strip_prefix("l:")
			.and_then(|link| Path::new(link).strip_prefix(self.source()).ok())
		else {
			return entry;
		};
		let link = match self.record.relinked.get(name) {
			Some(link) if link.below == below => link.original.clone(),
			_ => self.record.root.join(below).to_string_lossy().into_owned(),
		};
		format!("l:{link}")
	}

	/// The files the copy changes.
	pub fn changes(&self) -> Result<Vec<Change>> {
		let staged = self.manifest(&self.source(), true)?;
		Ok(file_changes(&self.record.base, &staged))
	}

	/// The files of the original that changed since they were copied. A link
	/// that leads to another file than it did has changed, whatever is in
	/// that file.
	pub fn conflicts(&self) -> Result<Vec<Change>> {
		let now = self.manifest(&self.record.root, false)?;
		let mut changed: Vec<Change> = file_changes(&self.record.base, &now)
			.into_iter()
			.filter(|change| {
				!is_result(&now, &change.path) && !is_result(&self.record.base, &change.path)
			})
			.map(|change| {
				if change.kind == "removed" && self.is_denied(&change.path) {
					Change {
						kind: "unreadable",
						..change
					}
				} else {
					change
				}
			})
			.collect();
		for (name, target) in &self.record.followed {
			if self.leads_outside(name).as_ref() != Some(target)
				&& !changed.iter().any(|change| change.path == *name)
			{
				changed.push(Change {
					path: name.clone(),
					kind: "modified",
				});
			}
		}
		changed.sort_by(|a, b| a.path.cmp(&b.path));
		Ok(changed)
	}

	/// Whether the original has a file `name` that cannot be read, or perhaps
	/// has one, in a directory that cannot be looked into.
	fn is_denied(&self, name: &str) -> bool {
		let root = &self.record.root;
		let denied = |e: io::Error| e.kind() == io::ErrorKind::PermissionDenied;
		link_above(root, name).is_none()
			&& (entry(root, name, &self.record.followed).is_err_and(denied)
				|| self.record.followed.contains_key(name)
					&& root.join(name).metadata().is_err_and(denied))
	}

	/// Refuse to go on when files that were copied cannot be read in the
	/// original by now: that they are gone, or changed, would be a guess.
	fn check_original(&self) -> Result<()> {
		let denied: Vec<String> = self
			.record
			.base
			.iter()
			.filter(|(name, entry)| *entry != "d" && self.is_denied(name))
			.map(|(name, _)| name.clone())
			.collect();
		if denied.is_empty() {
			return Ok(());
		}
		Err(Error::unusable(format!(
			"these files of {} were copied and cannot be read any more; nothing was changed",
			self.record.root.display()
		))
		.files(denied)
		.help("make them readable again, or remove them, then run the command again"))
	}

	/// The file outside of the configuration that the link `name` leads to.
	/// Editing the copy must not write through such a link, so the file is
	/// copied in its place and written back by a publish.
	fn leads_outside(&self, name: &str) -> Option<PathBuf> {
		let path = self.record.root.join(name);
		if self.record.kind != "file" || !path.is_symlink() {
			return None;
		}
		fs::canonicalize(&path).ok().filter(|target| {
			target.is_file()
				&& !target.starts_with(&self.record.root)
				&& !target.starts_with("/nix/store")
		})
	}

	/// The links [`Candidate::leads_outside`] is about, as they are now.
	fn outside(&self) -> Result<BTreeMap<String, PathBuf>> {
		if self.record.kind != "file" {
			return Ok(BTreeMap::new());
		}
		Ok(self
			.names(&self.record.root)?
			.into_iter()
			.filter_map(|name| {
				let target = self.leads_outside(&name)?;
				Some((name, target))
			})
			.collect())
	}

	/// Copy the original.
	fn copy(&mut self) -> Result<()> {
		let (root, source) = (self.record.root.clone(), self.source());
		fs::create_dir(&source).map_err(during("create", &source))?;
		if self.record.layout == Layout::GitFlake {
			borrow_repository(&root, &source, self.record.restoring).map_err(|e| {
				Error::unusable(format!(
					"cannot copy the repository {}: {e}",
					root.display()
				))
			})?;
		} else {
			self.copy_vcs()?;
		}
		self.record.followed = self.outside()?;
		for name in self.names(&root)? {
			// Git still lists the files of a directory that a link replaced.
			if link_above(&root, &name).is_none() {
				self.copy_one(&name)?;
			}
		}
		self.record.base = self.manifest(&root, false)?;
		for name in &self.record.unreadable {
			self.record.base.remove(name);
		}
		let staged = self.manifest(&source, true)?;
		let changed = file_changes(&self.record.base, &staged);
		if !changed.is_empty() {
			return Err(Error::new(
				codes::SOURCE_CHANGED,
				format!("{} was edited while it was copied", root.display()),
			)
			.files(changed.into_iter().map(|change| change.path).collect())
			.help("run the command again"));
		}
		Ok(())
	}

	/// Give the copy of a `path:` flake the original's version-control
	/// directories as they are now: they are part of the flake, and decide
	/// its hash. The one that was there is put aside if someone committed or
	/// stashed something in it since it was copied.
	fn copy_vcs(&mut self) -> Result<()> {
		if self.record.layout != Layout::Directory || self.record.kind != "flake" {
			return Ok(());
		}
		self.check_copy()?;
		let mut aside = Aside::new(&self.dir, &self.record.root);
		let copied = (|| {
			for name in [".git", ".jj"] {
				let (from, to) = (self.record.root.join(name), self.source().join(name));
				let spot = self.spot(name).map_err(during("replace", &to))?;
				if to.symlink_metadata().is_ok() {
					let there = commits(&to);
					if there.is_none() || self.record.commits.get(name) != there.as_ref() {
						let room = aside.room(name)?;
						aside.expect(name, room.clone(), Vec::new());
						aside.announce()?;
						move_out(&spot, &room).map(drop)
					} else {
						spot.clear(&self.dir)
					}
					.map_err(during("replace", &to))?;
				}
				if from.symlink_metadata().is_ok() {
					tempfile::tempdir_in(&self.dir)
						.and_then(|dir| {
							let copy = dir.path().join(name);
							copy_tree(&from, &copy)?;
							inside::rename(&copy, &spot)
						})
						.map_err(during("copy", &from))?;
				}
				match commits(&to) {
					Some(copied) => self.record.commits.insert(name.to_owned(), copied),
					None => self.record.commits.remove(name),
				};
			}
			Ok(())
		})();
		self.kept.extend(aside.close());
		copied
	}

	/// Copy one file, link or directory of the original to a new copy. The
	/// links that are followed have been recorded.
	fn copy_one(&mut self, name: &str) -> Result<()> {
		let (from, to) = (self.record.root.join(name), self.source().join(name));
		let Ok(metadata) = from.symlink_metadata() else {
			// Git still knows a file that was deleted.
			return Ok(());
		};
		let spot = self.spot(name).map_err(during("create", &to))?;
		if metadata.is_dir() {
			return spot.create_dir().map_err(during("create", &to));
		}
		if metadata.is_symlink() {
			if !self.record.followed.contains_key(name) {
				let link = from.read_link().map_err(during("copy", &from))?;
				let (link, relinked) = self.link(link).map_err(during("copy", &from))?;
				if let Some(relinked) = relinked {
					self.record.relinked.insert(name.to_owned(), relinked);
				}
				return tempfile::Builder::new()
					.make_in(&self.dir, |path| symlink(&link, path))
					.and_then(|copy| inside::rename(copy.path(), &spot))
					.map_err(during("copy", &from));
			}
		} else if !metadata.is_file() {
			return Ok(());
		}
		let copied = tempfile::NamedTempFile::new_in(&self.dir).and_then(|copy| {
			copy_file(&from, copy.path())?;
			inside::rename(copy.path(), &spot)
		});
		match copied {
			Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
				self.record.unreadable.push(name.to_owned());
				Ok(())
			}
			result => result.map_err(during("copy", &from)),
		}
	}

	/// Where the copy of a link that leads to `link` leads. One that names a
	/// place in the original by its absolute path leads to the same place in
	/// the copy, since editing it would change the original otherwise. In a
	/// flake such a link is part of what is hashed, and cannot be read by a
	/// pure evaluation, so it stays.
	fn link(&self, link: PathBuf) -> io::Result<(PathBuf, Option<Relinked>)> {
		if self.record.kind != "file" || !link.is_absolute() {
			return Ok((link, None));
		}
		let real = match fs::canonicalize(&link) {
			Ok(real) => real,
			Err(e) if is_missing(&e) => link.clone(),
			Err(e) => return Err(e),
		};
		let Ok(below) = real.strip_prefix(&self.record.root) else {
			return Ok((link, None));
		};
		let relinked = Relinked {
			below: below.to_owned(),
			original: link.to_string_lossy().into_owned(),
		};
		Ok((self.source().join(below), Some(relinked)))
	}

	/// Write the version that the original has of `name`, whose entry is
	/// `expected`, to `to`, where nothing is.
	fn write_new(&self, name: &str, to: &Path, expected: &str) -> Result<Option<Relinked>> {
		let from = self.record.root.join(name);
		let edited = || {
			Error::new(
				codes::SOURCE_CHANGED,
				format!(
					"{} was edited while it was copied",
					self.record.root.display()
				),
			)
			.files(vec![name.to_owned()])
			.help("run the command again")
		};
		let mut relinked = None;
		let written = (|| -> io::Result<bool> {
			let is_link = from.symlink_metadata()?.is_symlink();
			if is_link && !self.record.followed.contains_key(name) {
				let link = from.read_link()?;
				if format!("l:{}", link.to_string_lossy()) != expected {
					return Ok(false);
				}
				let link = self.link(link)?;
				relinked = link.1;
				symlink(link.0, to)?;
				return Ok(true);
			}
			copy_file(&from, to)?;
			File::open(to)?.sync_all()?;
			Ok(raw(to)?.as_deref() == Some(expected))
		})();
		match written {
			Ok(true) => Ok(relinked),
			Ok(false) => Err(edited()),
			Err(e) if is_missing(&e) => Err(edited()),
			Err(e) => Err(during("copy", &from)(e)),
		}
	}

	/// The source to build from, in the copy or in the original.
	fn choice(&self, staged: bool) -> SourceChoice {
		let record = &self.record;
		if !staged {
			return if record.kind == "flake" {
				SourceChoice::Flake(format!("{}{}", record.reference, self.fragment()))
			} else {
				SourceChoice::File {
					path: record.reference.clone(),
					attribute: record.attribute.clone(),
				}
			};
		}
		let source = self.source();
		let path = match record.entry.as_deref() {
			None => {
				return SourceChoice::File {
					path: record.reference.clone(),
					attribute: record.attribute.clone(),
				};
			}
			Some("") => source.clone(),
			Some(entry) => source.join(entry),
		};
		if record.kind != "flake" {
			return SourceChoice::File {
				path: path.to_string_lossy().into_owned(),
				attribute: record.attribute.clone(),
			};
		}
		let query = record
			.reference
			.split_once('?')
			.map_or(String::new(), |(_, query)| format!("?{query}"));
		let reference = if record.reference.starts_with("git+file://") {
			format!("git+file://{}{query}", source.display())
		} else if record.layout == Layout::GitFlake {
			path.display().to_string()
		} else {
			format!("path:{}{query}", path.display())
		};
		SourceChoice::Flake(format!("{reference}{}", self.fragment()))
	}

	fn fragment(&self) -> String {
		self.record
			.attribute
			.as_ref()
			.map_or(String::new(), |host| format!("#{host}"))
	}

	/// The `-I` entries that make `<nixos-config>` the copy's.
	fn include(&self) -> Vec<String> {
		self.record
			.nixos_config
			.iter()
			.map(|config| format!("nixos-config={}", self.source().join(config).display()))
			.collect()
	}

	/// Tell the copy's index about files that are new in it, since a flake
	/// only sees those Git knows.
	fn track(&self) -> Result<()> {
		if self.record.layout != Layout::GitFlake {
			return Ok(());
		}
		self.check_copy()?;
		let new: Vec<String> = self
			.changes()?
			.into_iter()
			.filter(|change| change.kind == "added")
			.map(|change| change.path)
			.collect();
		if new.is_empty() {
			return Ok(());
		}
		run(git(&self.source())
			.args(["add", "--intent-to-add", "--"])
			.args(&new))
		.map(|_| ())
		.map_err(|e| Error::unusable(format!("git add in the staged copy: {e}")))
	}

	/// Whether the last build is of the copy as it is now.
	pub fn is_built(&self) -> Result<bool> {
		Ok(match self.record.built.first() {
			Some(built) => manifest_digest(&self.manifest(&self.source(), true)?) == built.source,
			None => false,
		})
	}

	/// The build of the system.
	fn system(&self) -> Option<&Built> {
		self.record
			.built
			.iter()
			.find(|built| built.attribute.is_none())
	}

	/// Carry edits of the original over to the copy. Files that both changed
	/// stay as they are and are reported. `settle` says which side has what
	/// they should become; it is about files as they were when they were
	/// reported, and of those about `only` when that names any. The version
	/// that is given up is put aside. Returns the files that are still to be
	/// settled.
	fn refresh(&mut self, settle: Settle, only: &[String]) -> Result<Vec<String>> {
		self.with_lock(|candidate| {
			candidate.recover()?;
			candidate.check_copy()?;
			candidate.record.followed = candidate.outside()?;
			candidate.check_original()?;
			let root = candidate.record.root.clone();
			let now = candidate.manifest(&root, false)?;
			let mut unreadable = candidate.names(&root)?;
			unreadable.retain(|name| !now.contains_key(name) && candidate.is_denied(name));
			candidate.record.unreadable = unreadable;
			let staged = candidate.staged(&now)?;
			let base = candidate.record.base.clone();
			let settled = |name: &str| {
				let versions = Conflict {
					staged: file(&staged, name),
					original: file(&now, name),
				};
				if !only.is_empty() && !only.iter().any(|other| other == name)
					|| candidate.record.conflicts.get(name) != Some(&versions)
				{
					return Take::Conflict;
				}
				match settle {
					Settle::Report => Take::Conflict,
					Settle::Staged => Take::Staged,
					Settle::Original => Take::Original,
				}
			};
			let mut takes: BTreeMap<String, Take> = file_changes(&base, &now)
				.into_iter()
				.map(|change| {
					let name = change.path;
					let ours = file(&staged, &name);
					let take = if ours == file(&now, &name) {
						Take::Same
					} else if ours == file(&base, &name) {
						Take::Edit
					} else {
						settled(&name)
					};
					(name, take)
				})
				.collect();
			// A file and a directory of the same name exclude each other: the
			// staged files that keep one from being copied.
			let in_the_way = |takes: &BTreeMap<String, Take>, name: &str| -> Vec<String> {
				staged
					.iter()
					.filter(|(other, entry)| {
						*entry != "d" && (is_below(name, other) || is_below(other, name))
					})
					.map(|(other, _)| other.clone())
					.filter(|other| {
						!matches!(takes.get(other), Some(Take::Edit | Take::Original))
							|| file(&now, other).is_some()
					})
					.collect()
			};
			loop {
				let blocked = takes.iter().find_map(|(name, take)| {
					(*take == Take::Edit
						&& file(&now, name).is_some()
						&& !in_the_way(&takes, name).is_empty())
					.then(|| name.clone())
				});
				let Some(name) = blocked else { break };
				let take = settled(&name);
				takes.insert(name, take);
			}

			let mut aside = Aside::new(&candidate.dir, &root);
			let way = |name: &str| in_the_way(&takes, name);
			let conflicts = candidate.carry_over(&now, &staged, &takes, &way, &mut aside);
			// Whatever goes wrong, it says where the versions are that are
			// not in the copy or the configuration any more.
			candidate.kept.extend(aside.close());
			conflicts
		})
	}

	/// The file `name` of the copy: what is there, and what it stands for in
	/// the original. `None` for nothing or a directory.
	fn look(&self, name: &str) -> Result<Option<(String, String)>> {
		let source = self.source();
		if link_above(&source, name).is_some() {
			return Ok(None);
		}
		let path = source.join(name);
		let found = version(&path).map_err(during("read", &path))?;
		Ok(found
			.filter(|found| found != "d")
			.map(|found| (found.clone(), self.original_entry(name, found))))
	}

	/// Do what `takes` says for the files of a refresh, and return those that
	/// are still conflicts. `now` is what the original has, `staged` what the
	/// copy was found to have, and `in_the_way` names the files of the copy
	/// that exclude another one.
	///
	/// The new versions are written to where the old ones are kept. Then the
	/// two trade places, so that at any moment one of them is in the copy and
	/// none is unnamed. A file that is not as it was found becomes a conflict;
	/// one that changes even after that look is kept.
	fn carry_over(
		&mut self,
		now: &Manifest,
		staged: &Manifest,
		takes: &BTreeMap<String, Take>,
		in_the_way: &dyn Fn(&str) -> Vec<String>,
		aside: &mut Aside,
	) -> Result<Vec<String>> {
		let (source, root) = (self.source(), self.record.root.clone());
		let base = self.record.base.clone();
		let mut dropped = BTreeSet::new();
		for (name, take) in takes {
			match take {
				Take::Staged => {
					if let Some(entry) = file(now, name) {
						aside.keep(name, &root.join(name), &entry)?;
					}
				}
				Take::Original => {
					dropped.extend(file(staged, name).map(|_| name.clone()));
					if file(now, name).is_some() {
						dropped.extend(in_the_way(name));
					}
				}
				_ => {}
			}
		}
		let taken = || {
			takes
				.iter()
				.filter(|(_, take)| matches!(take, Take::Edit | Take::Original))
				.map(|(name, _)| name)
		};
		// The files of the copy that are not as they were found.
		let mut edited = BTreeSet::new();
		// Each with its place in `kept`, and what is in the copy.
		let (mut removed, mut replaced) = (Vec::new(), Vec::new());
		let names: BTreeSet<&String> = taken().chain(&dropped).collect();
		for name in names {
			let there = self.look(name)?;
			let (there, stands_for) = there.unzip();
			if stands_for != file(staged, name) {
				edited.insert(name.clone());
				continue;
			}
			// The original had the same version, and has replaced it.
			let mut spare: Vec<String> = match takes.get(name) {
				Some(Take::Edit) => there.iter().cloned().collect(),
				_ => Vec::new(),
			};
			let new = file(now, name)
				.filter(|_| matches!(takes.get(name), Some(Take::Edit | Take::Original)));
			if let Some(new) = new {
				let room = aside.room(name)?;
				// Until it is moved, that is where the new version is.
				let relinked = self.write_new(name, &room, &new)?;
				spare.extend(version(&room).map_err(during("read", &room))?);
				aside.expect(name, room.clone(), spare);
				replaced.push((name, room, there, relinked));
			} else if there.is_some() {
				let room = aside.room(name)?;
				aside.expect(name, room.clone(), spare);
				removed.push((name, room, there));
			}
		}
		aside.announce()?;

		for (name, room, there) in removed {
			let path = source.join(name);
			step().map_err(during("replace", &path))?;
			racing(&path);
			if self.look(name)?.map(|(found, _)| found) != there {
				edited.insert(name.clone());
				continue;
			}
			racing(&path);
			self.spot(name)
				.and_then(|spot| move_out(&spot, &room))
				.map_err(during("replace", &path))?;
		}
		let is_dir =
			|manifest: &Manifest, name: &str| manifest.get(name).is_some_and(|entry| entry == "d");
		for name in base.keys().rev() {
			if is_dir(&base, name) && !is_dir(now, name) {
				// Unless the copy has something else in it, or a link above it.
				let _ = Spot::at(&self.dir, Path::new(SOURCE).join(name))
					.and_then(|spot| spot.remove_dir());
			}
		}
		for name in now.keys() {
			if is_dir(now, name) && !is_dir(&base, name) {
				// A file of the copy in its place is a conflict.
				let _ = self.spot(name).and_then(|spot| spot.create_dir());
			}
		}
		for (name, room, there, relinked) in replaced {
			let path = source.join(name);
			step().map_err(during("replace", &path))?;
			racing(&path);
			inside::remove_empty(&self.dir, &Path::new(SOURCE).join(name));
			// Something can be in the way that was not there before: a file or a
			// link in the place of a directory, or the reverse.
			let blocked = Path::new(name)
				.ancestors()
				.skip(1)
				.filter(|dir| *dir != Path::new(""))
				.any(|dir| {
					let found = source.join(dir).symlink_metadata();
					found.is_ok_and(|found| !found.is_dir())
				});
			let is_dir = path.symlink_metadata().is_ok_and(|found| found.is_dir());
			if is_dir && takes.get(name) == Some(&Take::Original) {
				// The files in it were given up, so this is none of those.
				return Err(Error::unusable(format!(
					"cannot replace the directory {}: there is something in it that is not part of the configuration, or that was just added",
					path.display()
				))
				.files(vec![name.clone()])
				.help("move it away, then run the command again"));
			}
			if blocked || is_dir || self.look(name)?.map(|(found, _)| found) != there {
				edited.insert(name.clone());
				continue;
			}
			racing(&path);
			self.spot(name)
				.and_then(|spot| trade(&room, &spot))
				.map_err(during("replace", &path))?;
			racing(&path);
			self.record.relinked.remove(name);
			if let Some(relinked) = relinked {
				self.record.relinked.insert(name.clone(), relinked);
			}
			self.record.unreadable.retain(|other| other != name);
		}
		if self.record.layout == Layout::GitFlake {
			step().map_err(during("read", &root))?;
			borrow_repository(&root, &source, false).map_err(Error::unusable)?;
		}

		let mut conflicts = BTreeMap::new();
		for name in edited {
			let versions = Conflict {
				staged: self.look(&name)?.map(|(_, stands_for)| stands_for),
				original: file(now, &name),
			};
			conflicts.insert(name, versions);
		}
		self.record.base.retain(|_, entry| entry != "d");
		for (name, take) in takes {
			if conflicts.contains_key(name) {
				continue;
			}
			let original = file(now, name);
			if *take == Take::Conflict {
				let versions = Conflict {
					staged: file(staged, name),
					original,
				};
				conflicts.insert(name.clone(), versions);
				continue;
			}
			match original {
				Some(entry) => self.record.base.insert(name.clone(), entry),
				None => self.record.base.remove(name),
			};
		}
		for (name, entry) in now.iter().filter(|(_, entry)| *entry == "d") {
			self.record
				.base
				.entry(name.clone())
				.or_insert_with(|| entry.clone());
		}
		self.record.conflicts = conflicts;
		self.record.published = false;
		step().map_err(during("write", &self.dir))?;
		self.save()?;
		Ok(self.record.conflicts.keys().cloned().collect())
	}

	/// Name `kept` as well.
	fn name(&mut self, kept: Vec<Kept>) {
		for kept in kept {
			if !self.kept.iter().any(|named| named.file == kept.file) {
				self.kept.push(kept);
			}
		}
	}

	/// Remove the copies of restorations of the same configuration that were
	/// killed. Nobody edited them, and what is left of files of the
	/// configuration in them is put aside. One that cannot be removed stays.
	fn sweep(&mut self, all: &Candidates) -> Result<()> {
		for id in all.having(ALIVE)? {
			let dir = all.dir.join(&id);
			if dir == self.dir || is_alive(&dir) {
				continue;
			}
			let Ok(mut left) = all.get(&id) else {
				continue;
			};
			if !left.record.restoring || left.record.root != self.record.root {
				continue;
			}
			left.kept.clone_from(&self.kept);
			let settled = left.keep_backup();
			self.name(left.kept);
			if settled.is_ok() {
				let _ = remove_whole(&dir);
			}
		}
		Ok(())
	}

	/// Undo a publish that was interrupted, for any candidate of the same
	/// configuration. A candidate that cannot be read for another reason is
	/// not in the way of that.
	fn recover(&mut self) -> Result<()> {
		let Some(all) = self.dir.parent().map(|dir| Candidates::at(dir.to_owned())) else {
			return Ok(());
		};
		self.name(aside::untold(&all.dir, &self.record.root));
		for id in all.having(JOURNAL)? {
			let Some(publish) = Publish::load(&all.dir.join(id), &self.record.root)? else {
				continue;
			};
			let undone = publish.restore();
			self.notes.append(&mut publish.notes.borrow_mut());
			if !undone.is_clean() {
				let failed = !undone.failed.is_empty();
				let error =
					undone.tell(Error::new(codes::PUBLISH, "a publish had been interrupted"));
				return Err(if failed {
					error
				} else {
					error.help("check these files, then run the command again")
				});
			}
		}
		self.sweep(&all)?;
		self.keep_backup()
	}

	/// Put aside what an earlier publish replaced and left without a journal:
	/// someone removed that, because the publish could not be undone, or the
	/// process was killed when it had just ended it. What is left in `backup/`
	/// after this is spare.
	fn keep_backup(&mut self) -> Result<()> {
		let backup = self.dir.join(BACKUP);
		if self.record.published {
			return Ok(());
		}
		let entries = match fs::read_dir(&backup) {
			Err(e) if is_missing(&e) => return Ok(()),
			entries => entries.map_err(during("read", &backup))?,
		};
		let record = &self.record;
		let mut aside = Aside::new(&self.dir, &record.root);
		let mut kept = Vec::new();
		// Several files can have had the same content.
		let mut found_for = BTreeSet::new();
		for original in entries {
			let original = original.map_err(during("read", &backup))?.path();
			let found = version(&original).map_err(during("read", &original))?;
			// A restoration puts everything aside before it replaces it.
			if self
				.kept
				.iter()
				.any(|kept| version(&kept.file).is_ok_and(|there| there == found))
			{
				continue;
			}
			// Its name is only in the journal. The files that had this content
			// when they were copied are what it can be of.
			let mut names = record
				.base
				.iter()
				.filter(|(_, entry)| Some(*entry) == found.as_ref())
				.map(|(name, _)| name.clone())
				.peekable();
			let name = if names.peek().is_none() {
				let number = original.file_name().unwrap_or_default();
				format!("{BACKUP}/{}", number.to_string_lossy())
			} else {
				let gone = names.find(|name| {
					!found_for.contains(name)
						&& !entry(&record.root, name, &record.followed)
							.is_ok_and(|there| there == found)
				});
				let Some(gone) = gone else { continue };
				found_for.insert(gone.clone());
				gone
			};
			let room = aside.room(&name)?;
			aside.expect(&name, room.clone(), Vec::new());
			kept.push((original, room));
		}
		let moved = aside.announce().and_then(|()| {
			kept.iter().try_for_each(|(original, room)| {
				move_out(original, room)
					.map(drop)
					.map_err(during("keep", original))
			})
		});
		self.kept.extend(aside.close());
		moved?;
		fs::remove_dir_all(&backup).map_err(during("remove", &backup))
	}

	/// Remove the candidate, once nothing in it is needed: the backups are
	/// what is left of files that a publish could not put back. A publish or a
	/// refresh of it cannot begin meanwhile, since the lock is held.
	pub(crate) fn discard(&mut self) -> Result<()> {
		self.with_lock(|candidate| {
			candidate.recover()?;
			racing(&candidate.dir);
			remove_whole(&candidate.dir)
		})
	}

	/// The files of the original that `changed` is about, without those behind
	/// a link in the place of a directory: these are others, and stay as they
	/// are.
	fn targets<'a>(
		&'a self,
		changed: &'a [Change],
	) -> impl Iterator<Item = (&'a Change, PathBuf)> + 'a {
		let record = &self.record;
		let changed = changed
			.iter()
			.filter(|change| link_above(&record.root, &change.path).is_none());
		changed.map(|change| {
			// Of a link that is removed, what it leads to stays.
			let outside = record.followed.get(&change.path);
			let target = outside.filter(|_| change.kind != "removed").cloned();
			let target = target.unwrap_or_else(|| record.root.join(&change.path));
			(change, target)
		})
	}

	/// Which of `changed` cannot be written to the original, by name, and why.
	/// `saving` is stricter than a restoration, which keeps every version that
	/// it replaces: see [`access::objection`].
	fn blocked(&self, changed: &[Change], saving: bool) -> Vec<(String, String)> {
		self.targets(changed)
			.filter_map(|(change, target)| {
				let reason = access::obstacle(&target).or_else(|| {
					(saving && change.kind != "removed")
						.then(|| access::objection(&target))
						.flatten()
				})?;
				Some((
					change.path.clone(),
					format!("{} {reason}", target.display()),
				))
			})
			.collect()
	}

	/// Refuse to replace files of which one cannot be, before anything is
	/// written.
	fn replaceable(&self, changed: &[Change], saving: bool) -> Result<()> {
		let (files, reasons): (Vec<String>, Vec<String>) =
			self.blocked(changed, saving).into_iter().unzip();
		if reasons.is_empty() {
			return Ok(());
		}
		let (code, help) = if self.record.restoring {
			(
				codes::SOURCE_RESTORE,
				"then run the command again".to_owned(),
			)
		} else {
			(
				codes::PUBLISH,
				format!("then run `noxi system candidate publish {}`", self.id()),
			)
		};
		Err(
			Error::new(code, format!("{}; nothing was written", reasons.join("; ")))
				.files(files)
				.help(help),
		)
	}

	/// Refuse changes that cannot be written to the original. Nothing is
	/// changed.
	fn check_changes(&self, changed: &[Change], staged: &Manifest) -> Result<()> {
		let record = &self.record;
		let root = &record.root;
		let removed: BTreeSet<&str> = changed
			.iter()
			.filter(|change| change.kind == "removed")
			.map(|change| change.path.as_str())
			.collect();
		let unreadable: Vec<String> = changed
			.iter()
			.filter(|change| {
				staged
					.get(&change.path)
					.is_some_and(|entry| !is_readable(entry))
			})
			.map(|change| change.path.clone())
			.collect();
		if !unreadable.is_empty() {
			return Err(Error::new(
				codes::PUBLISH,
				"these files of the staged copy cannot be read, or are not files; nothing was written",
			)
			.files(unreadable)
			.help("make them readable, or remove them from the staged copy"));
		}
		// Files the copy adds where the original has one that it was not
		// told about.
		let unknown: Vec<String> = changed
			.iter()
			.filter(|change| change.kind == "added")
			.filter(|change| {
				// The outermost one decides: what is behind a link that goes
				// is not in the way.
				let mut paths: Vec<&Path> = Path::new(&change.path).ancestors().collect();
				paths.reverse();
				paths
					.into_iter()
					.filter(|path| *path != Path::new(""))
					.find(|path| {
						root.join(path)
							.symlink_metadata()
							.is_ok_and(|metadata| !metadata.is_dir())
					})
					.is_some_and(|path| !path.to_str().is_some_and(|path| removed.contains(path)))
			})
			.map(|change| change.path.clone())
			.collect();
		if !unknown.is_empty() && record.restoring {
			return Err(Error::new(
				codes::SOURCE_RESTORE,
				"something is in the place of these recorded files that Git ignores, or that is no file or cannot be read; nothing was written",
			)
			.files(unknown)
			.help("move what is there out of the configuration, then run the command again"));
		}
		if !unknown.is_empty() {
			return Err(Error::new(
				codes::PUBLISH,
				"the staged copy adds files that the configuration already has, but that were not copied, because Git ignores them, they cannot be read, or nothing in the configuration names them; nothing was written",
			)
			.files(unknown)
			.help("rename them in the staged copy, or move them out of the configuration"));
		}
		let mut leading: BTreeMap<&PathBuf, Vec<&String>> = BTreeMap::new();
		for (name, target) in &record.followed {
			if staged.get(name).is_some_and(|entry| is_regular(entry)) {
				leading.entry(target).or_default().push(name);
			}
		}
		if let Some((target, names)) = leading.into_iter().find(|(_, names)| {
			names
				.iter()
				.any(|name| staged.get(*name) != staged.get(names[0]))
		}) {
			return Err(Error::new(
				codes::PUBLISH,
				format!(
					"these files are links to the same file, {}, and differ in the staged copy; nothing was written",
					target.display()
				),
			)
			.files(names.into_iter().cloned().collect())
			.help("give them the same content, or replace one of them with a file in the configuration"));
		}
		Ok(())
	}

	/// Get ready to write the copy's changes over the original: keep the
	/// files that are replaced, and write the journal.
	fn begin(&self, changed: &[Change], staged: &Manifest) -> Result<Publish> {
		self.check_changes(changed, staged)?;
		let record = &self.record;
		let root = &record.root;
		let failed = |e: Error| Error {
			code: codes::PUBLISH,
			..e
		};
		let removed: BTreeSet<&str> = changed
			.iter()
			.filter(|change| change.kind == "removed")
			.map(|change| change.path.as_str())
			.collect();

		// Nothing in it is needed, since `recover` has been here.
		let backup = self.dir.join(BACKUP);
		match fs::remove_dir_all(&backup) {
			Err(e) if e.kind() != io::ErrorKind::NotFound => {
				return Err(failed(during("remove", &backup)(e)));
			}
			_ => {}
		}
		fs::create_dir(&backup).map_err(during("create", &backup))?;
		let edited = |name: &str| {
			Error::new(
				codes::SOURCE_CHANGED,
				"the configuration was edited when it was about to be published; nothing was written",
			)
			.files(vec![name.to_owned()])
		};
		let mut journal = Journal {
			version: Some(JOURNAL_VERSION),
			root: Some(root.clone()),
			..Journal::default()
		};
		let mut directories = BTreeSet::new();
		let mut gone = BTreeSet::new();
		let mut written = BTreeSet::new();
		for change in changed {
			let name = &change.path;
			// A directory in its place is created with what is in it.
			let after = staged.get(name).filter(|entry| *entry != "d").cloned();
			let mut target = root.join(name);
			let mut expected = record.base.get(name).filter(|entry| *entry != "d").cloned();
			if let Some(outside) = record.followed.get(name) {
				if self.leads_outside(name).as_ref() != Some(outside) {
					return Err(edited(name));
				}
				if after.as_deref().is_some_and(is_regular) {
					// It is written where it is.
					target = outside.clone();
					if !written.insert(outside.clone()) {
						continue;
					}
				} else {
					// The copy has no such file any more, so the link goes, and
					// not the file, which is not the configuration's.
					expected = raw(&target).map_err(during("read", &target))?;
				}
			}
			let mut before = match link_above(root, name) {
				// It goes first, and what it leads to is left alone.
				Some(link) if removed.contains(link.as_str()) => None,
				Some(_) => return Err(edited(name)),
				None => raw(&target).map_err(during("read", &target))?,
			};
			if before.as_deref() == Some("d") {
				gone.insert(name.clone());
				let below = walk(&target).map_err(during("read", &target))?;
				gone.extend(below.into_iter().filter_map(|below| {
					let is_dir = target
						.join(&below)
						.symlink_metadata()
						.is_ok_and(|metadata| metadata.is_dir());
					is_dir.then(|| format!("{name}/{below}"))
				}));
				before = None;
			}
			if before != expected {
				return Err(edited(name));
			}
			let written = after
				.as_deref()
				.filter(|entry| is_regular(entry))
				.and_then(|_| self.source().join(name).symlink_metadata().ok())
				.map(|metadata| Stamp::of(&metadata));
			let number = journal.files.len();
			let mut access = None;
			if before.is_some() {
				let kept = backup.join(number.to_string());
				copy_entry(&target, &kept).map_err(during("keep", &target))?;
				if raw(&kept).map_err(during("read", &kept))? != before {
					return Err(edited(name));
				}
				access = Access::of(&target).map_err(during("read", &target))?;
			}
			if after.is_some() {
				let parents = Path::new(name).ancestors().skip(1);
				directories.extend(parents.filter_map(|dir| dir.to_str().map(str::to_owned)));
			}
			journal.files.push(Replacement {
				path: name.clone(),
				before,
				after,
				backup: number,
				target: Some(target),
				mode: access.as_ref().map(|access| access.mode),
				access,
				written,
			});
		}
		if record.layout == Layout::Directory {
			// Directories count there even when they are empty.
			let is_dir = |manifest: &Manifest, name: &str| {
				manifest.get(name).is_some_and(|entry| entry == "d")
			};
			let only = |a: &Manifest, b: &Manifest| -> Vec<String> {
				a.keys()
					.filter(|name| is_dir(a, name) && !is_dir(b, name))
					.cloned()
					.collect()
			};
			directories.extend(only(staged, &record.base));
			gone.extend(only(&record.base, staged));
		}
		let dir_mode = |name: &str| {
			// One behind a link is another one.
			if link_above(root, name).is_some() {
				return None;
			}
			root.join(name)
				.symlink_metadata()
				.ok()
				.filter(|metadata| metadata.is_dir())
				.map(|metadata| metadata.permissions().mode() & 0o7777)
		};
		journal.directories = directories
			.into_iter()
			.filter(|name| !name.is_empty() && dir_mode(name).is_none())
			.collect();
		journal.removed = gone
			.into_iter()
			.filter_map(|name| dir_mode(&name).map(|mode| (name, mode)))
			.collect();
		if record.layout == Layout::GitFlake {
			let known = run(git(root).args(["ls-files", "-z", "--cached"]))
				.map_err(|e| failed(Error::unusable(format!("git ls-files: {e}"))))?;
			let known: BTreeSet<String> = names(&known).into_iter().collect();
			journal.tracked = changed
				.iter()
				.filter(|change| change.kind == "added" && !known.contains(&change.path))
				.map(|change| change.path.clone())
				.collect();
			// Git drops a file from its index for one below it, or the reverse.
			let dropped: Vec<&str> = removed
				.iter()
				.filter(|name| {
					let mut tracked = journal.tracked.iter();
					tracked.any(|other| is_below(name, other) || is_below(other, name))
				})
				.copied()
				.collect();
			if !dropped.is_empty() {
				let entries = run(git(root)
					.args(["ls-files", "--stage", "-z", "--"])
					.args(&dropped))
				.map_err(|e| failed(Error::unusable(format!("git ls-files: {e}"))))?;
				journal.untracked = String::from_utf8_lossy(&entries).into_owned();
			}
		}
		let mut publish = Publish {
			dir: self.dir.clone(),
			root: root.clone(),
			journal,
			notes: RefCell::default(),
		};
		for file in &publish.journal.files {
			// Only if someone removed the journal of an unfinished publish.
			let swap = publish.swap(file);
			if swap.symlink_metadata().is_ok() {
				return Err(Error::new(
					codes::PUBLISH,
					format!(
						"an earlier publish left {}, which can be an edit of {}; nothing was written",
						swap.display(),
						file.path
					),
				)
				.files(vec![file.path.clone()])
				.help("look at it, and move it away"));
			}
		}
		publish.journal.edits = publish
			.journal
			.files
			.iter()
			.flat_map(|file| publish.edits_beside(&publish.target(file)))
			.collect();
		sync_dir(&backup);
		let path = self.dir.join(JOURNAL);
		write_json(&path, &publish.journal).map_err(during("write", &path))?;
		Ok(publish)
	}

	fn json(&self) -> Value {
		let blocked = |changed: Vec<Change>| -> Value {
			let blocked = self.blocked(&changed, true).into_iter();
			blocked
				.map(|(path, reason)| json!({ "path": path, "reason": reason }))
				.collect()
		};
		let list = |changes: Result<Vec<Change>>| {
			changes.ok().map(|changes| {
				changes
					.into_iter()
					.map(|change| json!({ "path": change.path, "kind": change.kind }))
					.collect::<Vec<_>>()
			})
		};
		let record = &self.record;
		let source = self.source();
		json!({
			"id": record.id,
			"directory": self.dir.to_string_lossy(),
			"created_at": record.created_at,
			"kind": record.kind,
			"root": record.root.to_string_lossy(),
			"given": record.given.as_ref().map(|given| given.to_string_lossy()),
			"reference": record.reference,
			"attribute": record.attribute,
			"copied": self.copied(),
			"elsewhere": self.elsewhere(),
			"source": source.to_string_lossy(),
			"entry": record.entry.as_ref().map(|entry| source.join(entry).to_string_lossy().into_owned()),
			"nixos_config": record.nixos_config.as_ref().map(|config| source.join(config).to_string_lossy().into_owned()),
			"changes": list(self.changes()),
			"conflicts": if record.published { Some(Vec::new()) } else { list(self.conflicts()) },
			"blocked": if record.published {
				json!([])
			} else {
				self.changes().map_or(Value::Null, blocked)
			},
			"unreadable": record.unreadable,
			"lookup_path": self.lookup_path(),
			"built": self.is_built().unwrap_or(false),
			"derivation": self.system().map(|built| &built.derivation),
			"closure": self.system().map(|built| built.closure.to_string_lossy()),
			"builds": record.built.iter().map(|built| json!({
				"attribute": built.attribute,
				"derivation": built.derivation,
				"closure": built.closure.to_string_lossy(),
			})).collect::<Vec<_>>(),
			"published": record.published,
			"restoring": record.restoring,
		})
	}

	fn write_text(&self, out: &mut dyn Write) -> io::Result<()> {
		let state = if self.record.restoring {
			"left by a restoration that was interrupted; the next command that changes a candidate of this configuration removes it"
		} else if self.record.published {
			"published"
		} else if self.is_built().unwrap_or(false) {
			"built"
		} else if !self.record.built.is_empty() {
			"edited since it was built"
		} else {
			"not built"
		};
		writeln!(out, "candidate: {}", self.record.id)?;
		writeln!(out, "of: {}", self.place())?;
		writeln!(out, "copied: {}", self.copied())?;
		writeln!(out, "state: {state}")?;
		writeln!(out, "edit: {}", self.source().display())?;
		for built in &self.record.built {
			match &built.attribute {
				None => writeln!(out, "closure: {}", built.closure.display())?,
				Some(attribute) => {
					writeln!(out, "{attribute}: {}", built.closure.display())?;
				}
			}
		}
		for change in self.changes().unwrap_or_default() {
			writeln!(out, "  {} {}", change.kind, change.path)?;
		}
		for name in &self.record.unreadable {
			writeln!(out, "  not readable, and not copied: {name}")?;
		}
		if !self.record.published {
			for change in self.conflicts().unwrap_or_default() {
				writeln!(
					out,
					"  {} in {} since it was copied: {}",
					change.kind,
					self.record.root.display(),
					change.path
				)?;
			}
		}
		Ok(())
	}

	/// The lookup path that a configuration that is not a flake was read
	/// with, for a command that runs as another user: what `<nixpkgs>`
	/// stands for depends on `NIX_PATH`, the settings and the home directory.
	fn lookup_path(&self) -> Option<Vec<String>> {
		if self.record.kind == "flake" {
			return None;
		}
		let mut settings = rebuild::load_settings(false).ok()?;
		if let Ok(path) = std::env::var("NIX_PATH") {
			let entries = noxi_eval::parse_nix_path(&path).join(" ");
			settings.set("nix-path", &entries).ok()?;
		}
		let options = noxi_commands::instantiate::Options {
			settings,
			..Default::default()
		};
		let cwd = std::env::current_dir().unwrap_or_default();
		let given = self.record.given_config.iter();
		Some(
			given
				.map(|config| format!("nixos-config={}", config.display()))
				.chain(noxi_commands::instantiate::search_path(&options))
				.map(|entry| absolute_entry(&cwd, &entry))
				.collect(),
		)
	}

	/// How to activate a published candidate.
	fn switch_command(&self) -> Option<String> {
		let built = self.system()?;
		let source = match self.choice(false) {
			SourceChoice::Flake(reference) => format!("--flake {}", quoted(&reference)),
			SourceChoice::File { path, attribute } => {
				let mut source = format!("--file {}", quoted(&path));
				if let Some(attribute) = attribute {
					source.push_str(&format!(" --attr {}", quoted(&attribute)));
				}
				for entry in self.lookup_path().unwrap_or_default() {
					source.push_str(&format!(" -I {}", quoted(&entry)));
				}
				source
			}
			SourceChoice::Default => return None,
		};
		Some(format!(
			"noxi system switch {source} --store-path {} --expect-derivation {}",
			built.closure.display(),
			built.derivation
		))
	}
}

/// The first of `names`, for a line of text.
fn some(names: &[&String]) -> String {
	const SHOWN: usize = 5;
	let mut text = names
		.iter()
		.take(SHOWN)
		.map(|name| name.as_str())
		.collect::<Vec<_>>()
		.join(", ");
	if names.len() > SHOWN {
		text.push_str(&format!(" and {} more", names.len() - SHOWN));
	}
	text
}

/// As one word of a shell command.
fn quoted(word: &str) -> String {
	format!("'{}'", word.replace('\'', "'\\''"))
}

/// A lookup path entry that means the same in any directory.
fn absolute_entry(cwd: &Path, entry: &str) -> String {
	let (name, path) = match entry.split_once('=') {
		Some((name, path)) => (format!("{name}="), path),
		None => (String::new(), entry),
	};
	if path.contains("://") || path.starts_with("flake:") || path.starts_with("channel:") {
		return entry.to_owned();
	}
	format!("{name}{}", cwd.join(path).display())
}

/// Copy a regular file with its mode and modification time.
fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
	fs::copy(from, to)?;
	let metadata = from.metadata()?;
	// The copy has to be editable whatever the original allows; the mode
	// matters only for its executable bit.
	let mode = metadata.permissions().mode() | 0o600;
	fs::set_permissions(to, fs::Permissions::from_mode(mode & 0o777))?;
	if let Ok(modified) = metadata.modified() {
		File::options()
			.write(true)
			.open(to)?
			.set_modified(modified)?;
	}
	Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
	let metadata = from.symlink_metadata()?;
	if metadata.is_symlink() {
		return symlink(from.read_link()?, to);
	}
	if metadata.is_dir() {
		fs::create_dir(to)?;
		for entry in fs::read_dir(from)? {
			let name = entry?.file_name();
			copy_tree(&from.join(&name), &to.join(&name))?;
		}
		return Ok(());
	}
	// Git never changes an object, so a link to it will do.
	let is_object = metadata.permissions().mode() & 0o222 == 0
		&& from.ancestors().any(|dir| dir.ends_with("objects"));
	if metadata.is_file() && !(is_object && fs::hard_link(from, to).is_ok()) {
		fs::copy(from, to)?;
	}
	Ok(())
}

/// The commits that the version-control directory `dir`, `.git` or `.jj`,
/// knows by a name: branches, stashes, and what jj keeps; of `.git` also the
/// index and what `HEAD` was before. `None` when that cannot be read.
fn commits(dir: &Path) -> Option<String> {
	let mut store = dir.to_owned();
	if dir.file_name() == Some(OsStr::new(".jj")) {
		store.push("repo/store/git");
	}
	if !store.is_dir() {
		return Some(String::new());
	}
	let read = |args: &[&str]| run(git(dir).arg("--git-dir").arg(&store).args(args));
	let mut hasher = Sha256::new();
	hasher.update(read(&["for-each-ref"]).ok()?);
	// A new repository has no commit yet.
	hasher.update(read(&["rev-parse", "--verify", "--quiet", "HEAD"]).unwrap_or_default());
	if store == dir {
		// What was only staged, or committed and reset.
		hasher.update(read(&["ls-files", "--stage", "-z"]).ok()?);
		hasher.update(fs::read(store.join("logs/HEAD")).unwrap_or_default());
	}
	let digest = hasher.finalize();
	Some(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Make `to` a repository at the same commit as `from`, using its objects. With
/// `excluding`, it also ignores what only `info/exclude` of `from` names, so
/// that a restoration does not write files which a flake would not see.
fn borrow_repository(from: &Path, to: &Path, excluding: bool) -> std::result::Result<(), String> {
	let text = |args: &[&str]| -> std::result::Result<String, String> {
		run(git(from).args(args)).map(|out| String::from_utf8_lossy(&out).trim().to_owned())
	};
	let format = text(&["rev-parse", "--show-object-format"])?;
	run(git(to).args([
		"init",
		"--quiet",
		"--template=",
		&format!("--object-format={format}"),
		".",
	]))?;
	let objects = text(&[
		"rev-parse",
		"--path-format=absolute",
		"--git-path",
		"objects",
	])?;
	let write = |name: &str, text: &[u8]| {
		Spot::making(to, Path::new(".git").join(name))
			.and_then(|spot| {
				spot.clear(to)?;
				spot.create()?.write_all(text)
			})
			.map_err(|e| e.to_string())
	};
	write("objects/info/alternates", format!("{objects}\n").as_bytes())?;
	if excluding {
		let exclude = text(&[
			"rev-parse",
			"--path-format=absolute",
			"--git-path",
			"info/exclude",
		])?;
		write("info/exclude", &fs::read(exclude).unwrap_or_default())?;
	}
	if let Ok(commit) = text(&["rev-parse", "--verify", "HEAD"]) {
		match text(&["symbolic-ref", "HEAD"]) {
			Ok(branch) => {
				run(git(to).args(["symbolic-ref", "HEAD", &branch]))?;
				run(git(to).args(["update-ref", &branch, &commit]))?;
			}
			Err(_) => {
				run(git(to).args(["update-ref", "--no-deref", "HEAD", &commit]))?;
			}
		}
	}
	borrow_index(from, to)
}

/// Give `to` the index of `from`.
fn borrow_index(from: &Path, to: &Path) -> std::result::Result<(), String> {
	let entries = run(git(from).args(["ls-files", "--stage", "-z"]))?;
	// Files that were only announced with `add --intent-to-add` are entered
	// with the empty blob, which the borrowed objects may lack.
	run_with(git(to).args(["hash-object", "-w", "--stdin"]), b"")?;
	run(git(to).args(["read-tree", "--empty"]))?;
	run_with(
		git(to).args(["update-index", "-z", "--index-info"]),
		&entries,
	)?;
	Ok(())
}

// Building and publishing.

/// What an operation did, for the report.
struct Done {
	candidate: Option<Candidate>,
	/// The rebuild report of a build.
	report: Option<Value>,
	/// What the build would change, as text.
	summary: Vec<String>,
	/// Versions of files that were put aside, by this or an earlier command.
	kept: Vec<Kept>,
	/// What else has to be said about the files that were written.
	notes: Vec<String>,
	outcome: Outcome,
}

enum Outcome {
	Success,
	Failed(Error),
	/// The build failed and has already been reported.
	Reported,
}

/// What a refresh does with a file that the original changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Take {
	/// Both sides already have the same.
	Same,
	/// Only the original changed it: the copy gets the edit.
	Edit,
	/// Both changed it, and nothing is done.
	Conflict,
	/// Both changed it, and the copy's version stays.
	Staged,
	/// Both changed it, and the copy gets the original's version.
	Original,
}

/// Build the copy: the system, or another output of the flake. Returns the
/// report, what it says about the running system, and whether it succeeded.
fn build(
	candidate: &mut Candidate,
	attribute: Option<&str>,
	display: Display,
	err: &mut dyn Write,
) -> Result<(Value, Vec<String>, bool)> {
	if attribute.is_some() && candidate.record.kind != "flake" {
		return Err(Error::unusable(
			"'--attr' names an output of a flake, and this is a file",
		));
	}
	let (before, published, blocked) = candidate.with_lock(|candidate| {
		// The original, which the copy is compared with, is whole again.
		candidate.recover()?;
		candidate.copy_vcs()?;
		candidate.save()?;
		candidate.track()?;
		let before = candidate.manifest(&candidate.source(), true)?;
		let blocked = candidate.blocked(&candidate.changes()?, true);
		Ok((before, candidate.record.published, blocked))
	})?;
	let mut options = rebuild::default_options(candidate.choice(true)).map_err(Error::unusable)?;
	options.out_link = Some(candidate.dir.join(match attribute {
		None => "result".to_owned(),
		Some(attribute) => {
			format!(
				"result-{}",
				&manifest_digest(&Manifest::from([(attribute.to_owned(), String::new())]))[..16]
			)
		}
	}));
	options.attribute = attribute.map(str::to_owned);
	options.include = candidate.include();
	options.display = display;
	let link = options.out_link.clone();
	let console = &mut display.console(err);
	if !blocked.is_empty() {
		// Another user may publish what this one builds, so it is no error.
		let mut warning = Diagnostic::warning(
			Some(codes::PUBLISH),
			"the copy can be built, but as it is now you cannot publish it",
		);
		for (_, reason) in blocked {
			warning = warning.note(reason);
		}
		console.diagnostic(&warning, Some("build"));
	}
	let report = rebuild::perform(&options, console);
	let ok = report.status() == Status::Success;
	report.show(console);
	if candidate.dir.join(RECORD).symlink_metadata().is_err() {
		// It was discarded, and nobody would find the link, which keeps the
		// system from being collected.
		if let Some(link) = link {
			let _ = fs::remove_file(link);
		}
		let _ = fs::remove_dir(&candidate.dir);
	}
	let built = report.derivation().zip(report.closure());
	let built = built.filter(|_| ok);
	// Whoever publishes another candidate meanwhile is waited for, rather than
	// throwing the build away.
	candidate.locked(true, |candidate| {
		candidate.finish_build(attribute, &before, published, built)
	})?;
	Ok((report.json(), report.preview_lines(), ok))
}

impl Candidate {
	/// Record what building the copy gave: the derivation and the closure, or
	/// nothing. `before` is what the copy had when that began, and `published`
	/// whether it was published then.
	fn finish_build(
		&mut self,
		attribute: Option<&str>,
		before: &Manifest,
		published: bool,
		result: Option<(&str, &Path)>,
	) -> Result<()> {
		let built = &mut self.record.built;
		built.retain(|built| built.attribute.as_deref() != attribute);
		let Some((derivation, closure)) = result else {
			return self.save();
		};
		// Evaluation may add missing entries to the lock file; any other
		// difference is an edit, and not in what was built.
		self.track()?;
		let after = self.manifest(&self.source(), true)?;
		let lock = Path::new(self.record.entry.as_deref().unwrap_or_default())
			.join("flake.lock")
			.to_string_lossy()
			.into_owned();
		let edited: Vec<String> = file_changes(before, &after)
			.into_iter()
			.map(|change| change.path)
			.filter(|name| self.record.kind != "flake" || *name != lock)
			.collect();
		if !edited.is_empty() {
			self.save()?;
			return Err(
				Error::unusable("the staged copy was edited while it was built")
					.files(edited)
					.help("build the candidate again"),
			);
		}
		let source = manifest_digest(&after);
		self.record.built.retain(|built| built.source == source);
		self.record.built.push(Built {
			attribute: attribute.map(str::to_owned),
			source,
			derivation: derivation.to_owned(),
			closure: closure.to_owned(),
		});
		// Another command can have published the same meanwhile.
		let meanwhile = self.record.published && !published;
		if !meanwhile || !file_changes(&self.record.base, &after).is_empty() {
			self.record.published = false;
		}
		self.save()
	}
}

/// The derivation the original configuration evaluates to, and where it
/// differs from the one that was built.
fn evaluate_original(
	candidate: &Candidate,
	built: &Built,
	display: Display,
	console: &mut crate::progress::Console<'_>,
) -> Result<(String, String)> {
	let resolved = rebuild::resolve(&candidate.choice(false), None)
		.map_err(|e| Error::new(codes::RESOLVE_SOURCE, e))?;
	let request = BuildRequest {
		kind: resolved.kind,
		source: resolved.source,
		attribute: built.attribute.clone().unwrap_or(resolved.attribute),
		link: PathBuf::new(),
	};
	let overrides = Overrides {
		no_write_lock_file: true,
		include: candidate
			.record
			.given_config
			.iter()
			.map(|config| format!("nixos-config={}", config.display()))
			.collect(),
		..Overrides::default()
	};
	let capture = display.captures_stderr();
	let expected = built.derivation.clone();
	let (result, _) = engine::with_engine(console, capture, move |_, _| {
		engine::evaluate(&request, &overrides).map(|target| {
			let derivation = target.drv.to_absolute_path();
			let differs = if derivation == expected {
				String::new()
			} else {
				engine::differing(&target, &expected)
			};
			(derivation, differs)
		})
	})
	.map_err(|e| Error::new(codes::EVALUATION, e))?;
	result.map_err(|e| Error::new(e.code.unwrap_or(codes::EVALUATION), e.message))
}

/// Replace the original with the copy.
fn publish(candidate: &mut Candidate, display: Display, err: &mut dyn Write) -> Result<()> {
	let console = &mut display.console(err);
	candidate.with_lock(|candidate| {
		if candidate.record.published {
			return Err(Error::unusable("the candidate is already published"));
		}
		let builds = candidate.record.built.clone();
		if builds.is_empty() {
			return Err(
				Error::unusable("the candidate has not been built").help(format!(
					"run `noxi system candidate build {}` first",
					candidate.id()
				)),
			);
		}
		if !candidate.is_built()? {
			return Err(
				Error::unusable("the staged copy was edited after it was built").help(format!(
					"run `noxi system candidate build {}` again",
					candidate.id()
				)),
			);
		}
		candidate.recover()?;
		candidate.check_original()?;
		let conflicts = candidate.conflicts()?;
		if !conflicts.is_empty() {
			return Err(Error::new(
				codes::SOURCE_CHANGED,
				format!(
					"{} was edited after the candidate was staged; nothing was written",
					candidate.place()
				),
			)
			.files(conflicts.into_iter().map(|change| change.path).collect())
			.help(format!(
				"run `noxi system candidate refresh {}` to carry the edits over, then build it again",
				candidate.id()
			)));
		}
		let staged = candidate.manifest(&candidate.source(), true)?;
		let changed = file_changes(&candidate.record.base, &staged);
		candidate.replaceable(&changed, true)?;
		console.begin(
			"publish",
			"Publishing",
			format!(
				"{} to {}",
				noxi_events::status::plural(changed.len(), "file", "files"),
				candidate.place()
			),
		);
		// Links the copy removed or replaced are not followed any more.
		let mut followed = candidate.record.followed.clone();
		followed.retain(|name, _| staged.get(name).is_some_and(|entry| is_regular(entry)));
		let publish = candidate.begin(&changed, &staged)?;
		// Whatever goes wrong from here to the end of the journal is undone.
		let written = (|| {
			publish.apply(&candidate.source())?;
			console.begin("evaluate", "Verifying", "the saved configuration");
			for built in &builds {
				let (derivation, differs) =
					evaluate_original(candidate, built, display, console)
						.map_err(|e| Error {
							message: format!(
								"the saved configuration cannot be confirmed: {}",
								e.message
							),
							..e
						})?;
				if derivation != built.derivation {
					return Err(Error::new(
						codes::DERIVATION_MISMATCH,
						format!(
							"the saved configuration evaluates to {derivation}, but {} was built{differs}",
							built.derivation
						),
					)
					.help("the configuration depends on where it is, or on something outside it that is not the same there"));
				}
			}
			// The evaluation read the files as written, unless someone edited
			// them in between.
			let root = &candidate.record.root;
			let now = candidate.entries(root, &candidate.names(root)?, &followed, &staged)?;
			let edited: Vec<String> = file_changes(&staged, &now)
				.into_iter()
				.filter(|change| {
					!is_result(&now, &change.path) && !is_result(&staged, &change.path)
				})
				.map(|change| change.path)
				.collect();
			if !edited.is_empty() {
				return Err(Error::new(
					codes::SOURCE_CHANGED,
					"the configuration was edited while it was published",
				)
				.files(edited));
			}
			// Without the journal, nothing undoes the publish any more: an
			// interruption before the record is saved leaves a candidate that
			// refuses to publish again, never a reverted configuration.
			let journal = candidate.dir.join(JOURNAL);
			fs::remove_file(&journal).map_err(during("remove", &journal))?;
			Ok(now)
		})();
		let now = written.map_err(|e| publish.undo(e));
		candidate.notes.append(&mut publish.notes.borrow_mut());
		let now = now?;
		candidate.record.published = true;
		candidate.record.base = now;
		candidate.record.followed = followed;
		candidate.record.conflicts.clear();
		candidate.save().map_err(|e| Error {
			message: format!(
				"the files were published, but the candidate does not say so: {}",
				e.message
			),
			..e
		})?;
		// What it replaced is not needed any more. Until the record says that
		// it was published, it is.
		let _ = fs::remove_dir_all(candidate.dir.join(BACKUP));
		console.end(
			"publish",
			"Published",
			format!(
				"{}, which evaluates to {}",
				candidate.place(),
				builds
					.iter()
					.map(|built| built.derivation.as_str())
					.collect::<Vec<_>>()
					.join(" and ")
			),
		);
		Ok(())
	})
}

// Restoring an earlier source.

/// Which configuration a candidate is of, for staging it again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Origin {
	pub root: PathBuf,
	pub kind: String,
	pub reference: String,
	pub attribute: Option<String>,
	pub nixos_config: Option<PathBuf>,
}

impl Origin {
	pub fn choice(&self) -> SourceChoice {
		if self.kind == "flake" {
			let host = self.attribute.as_ref();
			let fragment = host.map_or(String::new(), |host| format!("#{host}"));
			SourceChoice::Flake(format!("{}{fragment}", self.reference))
		} else {
			SourceChoice::File {
				path: self.reference.clone(),
				attribute: self.attribute.clone(),
			}
		}
	}
}

/// What the copy did not get of an earlier source.
pub(crate) struct Substituted {
	/// Files that the source did not have, and that stay.
	pub others: Vec<String>,
	/// Files that Git ignores by now.
	pub ignored: Vec<String>,
}

/// What replacing the original did.
pub(crate) struct Overwritten {
	pub changed: Vec<Change>,
	/// Where every version that was replaced or removed is.
	pub kept: Vec<Kept>,
	/// Files that could not keep their owner or group, or that had another
	/// hard link.
	pub notes: Vec<String>,
}

impl Candidate {
	pub(crate) fn origin(&self) -> Origin {
		Origin {
			root: self.record.root.clone(),
			kind: self.record.kind.clone(),
			reference: self.record.reference.clone(),
			attribute: self.record.attribute.clone(),
			nixos_config: self.record.given_config.clone(),
		}
	}

	/// The files of the original as they are now, without a copy of them.
	pub(crate) fn original_files(&mut self) -> Result<Manifest> {
		self.record.followed = self.outside()?;
		let mut manifest = self.manifest(&self.record.root, false)?;
		let results: Vec<String> = manifest
			.keys()
			.filter(|name| is_result(&manifest, name))
			.cloned()
			.collect();
		for name in results {
			manifest.remove(&name);
		}
		Ok(manifest)
	}

	/// What a restoration cannot put aside, or must not touch, of the files
	/// that `wanted` has and that were not copied: an error for those that
	/// cannot be read, and otherwise the files that Git ignores.
	fn not_copied(&self, wanted: &Manifest) -> Result<BTreeSet<String>> {
		let root = &self.record.root;
		let (mut denied, mut ignored) = (Vec::new(), BTreeSet::new());
		for (name, entry) in wanted {
			if entry == "d" || self.record.base.contains_key(name) {
				continue;
			}
			if self.is_denied(name) {
				denied.push(name.clone());
			} else if self.record.layout == Layout::GitFlake
				&& link_above(root, name).is_none()
				&& root
					.join(name)
					.symlink_metadata()
					.is_ok_and(|there| !there.is_dir())
			{
				ignored.insert(name.clone());
			}
		}
		if denied.is_empty() {
			return Ok(ignored);
		}
		Err(Error::new(
			codes::SOURCE_RESTORE,
			format!(
				"these files of {} cannot be read, so the versions that are there cannot be kept; nothing was changed",
				root.display()
			),
		)
		.files(denied)
		.help("make them readable, then run the command again"))
	}

	/// Make the staged copy have the files of `wanted`, whose content
	/// `content` gives by digest. Files that `wanted` does not have stay,
	/// unless `exact`. `modes` has those of files that are not the usual
	/// ones; a file that is still there keeps its own.
	pub(crate) fn substitute(
		&mut self,
		wanted: &Manifest,
		modes: &BTreeMap<String, u32>,
		content: &dyn Fn(&str) -> std::result::Result<Vec<u8>, String>,
		exact: bool,
	) -> Result<Substituted> {
		self.check_copy()?;
		let source = self.source();
		let staged = self.manifest(&source, true)?;
		let mut ignored = self.not_copied(wanted)?;
		let clear = |name: &str| self.clear_copy(name);
		let mut others: Vec<String> = self
			.record
			.unreadable
			.iter()
			.filter(|name| !wanted.contains_key(*name))
			.cloned()
			.collect();
		for (name, entry) in &staged {
			if entry == "d" {
				continue;
			}
			// A directory in the place of a file, or of a link to another one.
			let is_replaced = wanted.get(name).is_some_and(|wanted| wanted == "d");
			if !is_replaced && (wanted.contains_key(name) || is_result(&staged, name)) {
				continue;
			}
			// What is wanted may need its place.
			let in_the_way = wanted.keys().any(|other| {
				is_below(other, name) || is_below(name, other) && wanted[other] != "d"
			});
			if exact || is_replaced || in_the_way {
				clear(name)?;
			} else {
				others.push(name.clone());
			}
		}
		let mut relinked = Vec::new();
		for (name, entry) in wanted {
			if staged.get(name) == Some(entry) || ignored.contains(name) {
				continue;
			}
			let to = source.join(name);
			if entry == "d" {
				self.spot(name)
					.and_then(|spot| spot.create_dir())
					.map_err(during("create", &to))?;
				continue;
			}
			clear(name)?;
			let spot = self.spot(name).map_err(during("create", &to))?;
			if let Some(target) = entry.strip_prefix("l:") {
				let (_, link) = self
					.link(PathBuf::from(target))
					.and_then(|link| spot.symlink(&link.0).map(|()| link))
					.map_err(during("write", &to))?;
				relinked.extend(link.map(|link| (name.clone(), link)));
				continue;
			}
			let (kind, digest) = entry.split_at(2);
			let bytes = content(digest).map_err(Error::unusable)?;
			let usual = if kind == "x:" { 0o755 } else { 0o644 };
			let mode = modes.get(name).copied().unwrap_or(usual);
			// Nobody else may read a private file while it is written.
			spot.create()
				.and_then(|mut file| {
					file.write_all(&bytes)?;
					file.set_permissions(fs::Permissions::from_mode(mode))
				})
				.map_err(during("write", &to))?;
		}
		self.record.relinked.extend(relinked);
		self.track()?;
		let staged = self.manifest(&source, true)?;
		let clear = |name: &str| self.clear_copy(name);
		for (name, entry) in wanted {
			if entry == "d" || ignored.contains(name) || staged.get(name) == Some(entry) {
				continue;
			}
			// A flake does not see what Git ignores, so it would not be used.
			if self.record.layout == Layout::GitFlake
				&& !staged.contains_key(name)
				&& raw(&source.join(name)).is_ok_and(|there| there.as_ref() == Some(entry))
			{
				clear(name)?;
				ignored.insert(name.clone());
				continue;
			}
			return Err(Error::unusable(format!(
				"the staged copy did not get the recorded version of {name}"
			)));
		}
		// Whoever takes the lock reads the record again.
		self.save()?;
		others.sort();
		Ok(Substituted {
			others,
			ignored: ignored.into_iter().collect(),
		})
	}

	/// The changes that [`Candidate::overwrite`] would make, with what it would
	/// say about the files, or why it would refuse. The original is not changed.
	pub(crate) fn rehearse(&self) -> Result<(Vec<Change>, Vec<String>)> {
		self.check_edits()?;
		let changed = self.changes()?;
		let staged = self.manifest(&self.source(), true)?;
		self.check_changes(&changed, &staged)?;
		self.replaceable(&changed, false)?;
		let mut notes = Vec::new();
		for (change, target) in self.targets(&changed) {
			// What is removed, or gives way to a link, has no access to keep.
			if !staged
				.get(&change.path)
				.is_some_and(|entry| is_regular(entry))
			{
				continue;
			}
			let changes = access::changes(&target).into_iter();
			notes.extend(changes.map(|note| format!("{} {note}", target.display())));
		}
		Ok((changed, notes))
	}

	/// Refuse to restore a source when the original is not what was copied.
	fn check_edits(&self) -> Result<()> {
		self.check_original()?;
		let conflicts = self.conflicts()?;
		if conflicts.is_empty() {
			return Ok(());
		}
		Err(Error::new(
			codes::SOURCE_CHANGED,
			format!(
				"{} was edited just now; nothing was written",
				self.root().display()
			),
		)
		.files(conflicts.into_iter().map(|change| change.path).collect())
		.help("run the command again"))
	}

	/// Replace the original's files with those of the staged copy, without a
	/// build, as a publish does. Every version that is replaced is put aside
	/// first, and stays there.
	pub(crate) fn overwrite(&mut self) -> Result<Overwritten> {
		self.with_lock(|candidate| {
			candidate.recover()?;
			candidate.check_edits()?;
			let staged = candidate.manifest(&candidate.source(), true)?;
			let changed = candidate.changes()?;
			candidate.replaceable(&changed, false)?;
			let root = candidate.record.root.clone();
			let mut aside = Aside::new(&candidate.dir, &root);
			let written = (|| {
				for change in &changed {
					// A directory has no version; the files in it have.
					if let Some(entry) = file(&candidate.record.base, &change.path) {
						aside.keep(&change.path, &root.join(&change.path), &entry)?;
					}
				}
				aside.announce()?;
				let publish = candidate.begin(&changed, &staged)?;
				let written = publish
					.apply(&candidate.source())
					.and_then(|()| {
						let journal = candidate.dir.join(JOURNAL);
						fs::remove_file(&journal).map_err(during("remove", &journal))
					})
					.map_err(|e| publish.undo(e));
				candidate.notes.append(&mut publish.notes.borrow_mut());
				written
			})();
			candidate.kept.extend(aside.close());
			written?;
			// The versions in it are the ones that were put aside.
			let _ = fs::remove_dir_all(candidate.dir.join(BACKUP));
			Ok(Overwritten {
				changed,
				kept: std::mem::take(&mut candidate.kept),
				notes: std::mem::take(&mut candidate.notes),
			})
		})
	}
}

/// Remove the candidate in `dir`.
fn remove_whole(dir: &Path) -> Result<()> {
	// In one step, so that a part of it is never taken for a candidate.
	let name = dir.file_name().unwrap_or_default().to_string_lossy();
	let gone = dir.with_file_name(format!(".discarded-{name}"));
	fs::rename(dir, &gone).map_err(during("remove", dir))?;
	fs::remove_dir_all(&gone).map_err(|e| {
		during("remove", &gone)(e)
			.help("the candidate is discarded; remove what is left of it there yourself")
	})
}

/// Forget that the versions `kept` have to be named, since they were.
pub(crate) fn told(kept: &[Kept]) {
	if let Ok(all) = Candidates::open() {
		aside::told(&all.dir, kept);
	}
}

/// Remove a directory that has only directories in it.
fn remove_empty(dir: &Path) {
	if !dir.symlink_metadata().is_ok_and(|dir| dir.is_dir()) {
		return;
	}
	for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
		remove_empty(&entry.path());
	}
	let _ = fs::remove_dir(dir);
}

// The command line.

struct Arguments {
	command: String,
	id: Option<String>,
	source: SourceChoice,
	/// `build --attr`.
	attribute: Option<String>,
	nixos_config: Option<PathBuf>,
	settle: Settle,
	/// The files to settle; all that were reported when empty.
	files: Vec<String>,
	json: bool,
	display: Display,
}

/// How `refresh` settles a file that both the copy and the original changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settle {
	/// It does not; the file is reported.
	Report,
	/// `--keep-staged`: the copy's version stays.
	Staged,
	/// `--keep-original`: the original's version replaces the copy's.
	Original,
}

fn parse(args: Vec<String>) -> std::result::Result<Arguments, String> {
	let mut args = args.into_iter();
	let command = args.next().ok_or("missing candidate command")?;
	if !matches!(
		command.as_str(),
		"new" | "build" | "publish" | "refresh" | "show" | "list" | "discard"
	) {
		return Err(format!("unknown candidate command '{command}'"));
	}
	let new = command == "new";
	let runs = matches!(command.as_str(), "build" | "publish");
	let (mut id, mut flake, mut file, mut attribute, mut nixos_config) =
		(None, None, None, None, None);
	let (mut json, mut settle) = (false, Settle::Report);
	let mut files = Vec::new();
	let mut display = Display::default();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.ok_or_else(|| format!("flag '{arg}' requires an argument"))
		};
		match arg.as_str() {
			"--json" => json = true,
			"--" if command == "refresh" => {
				files.extend(args.by_ref());
				break;
			}
			"--keep-staged" if command == "refresh" => settle = Settle::Staged,
			"--keep-original" if command == "refresh" => settle = Settle::Original,
			"--events" if runs => display.format = crate::progress::Format::Json,
			"--print-build-logs" | "-L" if command == "build" => display.build_logs = true,
			"--flake" if new => flake = Some(value()?),
			"--file" | "-f" if new => file = Some(value()?),
			"--attr" | "-A" if new || command == "build" => attribute = Some(value()?),
			"--nixos-config" if new => nixos_config = Some(PathBuf::from(value()?)),
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			_ if command == "refresh" && id.is_some() => files.push(arg),
			_ if new || command == "list" || id.is_some() => {
				return Err(format!("unexpected argument '{arg}'"));
			}
			_ => id = Some(arg),
		}
	}
	if !new && command != "list" && id.is_none() {
		return Err(format!("'{command}' needs a candidate"));
	}
	if !files.is_empty() && settle == Settle::Report {
		return Err("files are named with '--keep-staged' or '--keep-original'".to_owned());
	}
	let built = attribute.take_if(|_| !new);
	let source = match (flake, file, attribute) {
		(Some(_), Some(_), _) => {
			return Err("'--flake' and '--file' are mutually exclusive".to_owned());
		}
		(_, None, Some(_)) => return Err("'--attr' requires '--file'".to_owned()),
		(Some(reference), None, None) => SourceChoice::Flake(reference),
		(None, Some(path), attribute) => SourceChoice::File { path, attribute },
		(None, None, None) if nixos_config.is_some() => SourceChoice::File {
			path: rebuild::DEFAULT_FILE.to_owned(),
			attribute: None,
		},
		(None, None, None) => SourceChoice::Default,
	};
	if nixos_config.is_some()
		&& !matches!(&source, SourceChoice::File { path, .. } if path.starts_with('<'))
	{
		return Err("'--nixos-config' is for a '--file' lookup path".to_owned());
	}
	Ok(Arguments {
		command,
		id,
		source,
		attribute: built,
		nixos_config,
		settle,
		files,
		json,
		display,
	})
}

fn perform(args: &Arguments, err: &mut dyn Write) -> Result<Done> {
	let candidates = Candidates::open()?;
	let ended = |mut candidate: Candidate, outcome| Done {
		kept: std::mem::take(&mut candidate.kept),
		notes: std::mem::take(&mut candidate.notes),
		candidate: Some(candidate),
		report: None,
		summary: Vec::new(),
		outcome,
	};
	let done = |candidate| ended(candidate, Outcome::Success);
	if args.command == "new" {
		let host = crate::snapshot::host_name();
		return candidates
			.stage(&args.source, args.nixos_config.as_deref(), host.as_deref())
			.map(done);
	}
	let mut candidate = candidates.get(args.id.as_deref().unwrap_or_default())?;
	match args.command.as_str() {
		"build" => {
			let result = build(&mut candidate, args.attribute.as_deref(), args.display, err);
			let (report, summary, outcome) = match result {
				Ok((report, summary, true)) => (Some(report), summary, Outcome::Success),
				Ok((report, summary, false)) => (Some(report), summary, Outcome::Reported),
				Err(e) => (None, Vec::new(), Outcome::Failed(e)),
			};
			let is_there = candidate.dir.is_dir();
			let done = ended(candidate, outcome);
			Ok(Done {
				report,
				summary,
				candidate: done.candidate.filter(|_| is_there),
				..done
			})
		}
		"publish" => {
			let outcome = match publish(&mut candidate, args.display, err) {
				Ok(()) => Outcome::Success,
				Err(e) => Outcome::Failed(e),
			};
			Ok(ended(candidate, outcome))
		}
		"refresh" => {
			let conflicts = candidate.refresh(args.settle, &args.files)?;
			let id = candidate.id().to_owned();
			let outcome = if conflicts.is_empty() {
				Outcome::Success
			} else {
				let error = Error::new(
					codes::SOURCE_CHANGED,
					"both the staged copy and the configuration changed these files",
				);
				Outcome::Failed(error.files(conflicts).help(format!(
					"`noxi system candidate refresh {id} --keep-original` uses the configuration's version of these files, and with --keep-staged the staged one; the other version is put aside"
				)))
			};
			Ok(ended(candidate, outcome))
		}
		"discard" => {
			candidate.discard()?;
			Ok(Done {
				candidate: None,
				..done(candidate)
			})
		}
		_ => Ok(done(candidate)),
	}
}

fn kept_json(kept: &[Kept]) -> Value {
	kept.iter()
		.map(|kept| json!({ "path": kept.path, "file": kept.file.to_string_lossy() }))
		.collect()
}

fn error_json(error: &Error) -> Value {
	let mut outcome = json!({
		"status": "failed",
		"code": error.code,
		"message": error.message,
		"files": error.files,
		"kept": kept_json(&error.kept),
		"help": error.help,
	});
	if !error.notes.is_empty() {
		outcome["notes"] = json!(error.notes);
	}
	outcome
}

/// Run `noxi system candidate ARGS`.
pub fn run_command(
	args: Vec<String>,
	terminal: bool,
	out: &mut dyn Write,
	err: &mut dyn Write,
) -> ExitCode {
	if matches!(
		args.first().map(String::as_str),
		Some("--help" | "-h" | "help")
	) {
		let _ = writeln!(out, "{USAGE}");
		return ExitCode::SUCCESS;
	}
	let mut args = match parse(args) {
		Ok(args) => args,
		Err(message) => {
			let _ = writeln!(err, "error: {message}\n{USAGE}");
			return ExitCode::from(2);
		}
	};
	if terminal {
		args.display = args.display.detect();
	}
	if args.command == "list" {
		return list(&args, out, err);
	}
	let mut done = perform(&args, err).unwrap_or_else(|e| Done {
		candidate: None,
		report: None,
		summary: Vec::new(),
		kept: Vec::new(),
		notes: Vec::new(),
		outcome: Outcome::Failed(e),
	});
	if let Outcome::Failed(error) = &mut done.outcome {
		error.name(std::mem::take(&mut done.kept));
		error.note(&mut done.notes);
	}
	let mut failed = true;
	let mut outcome = match &done.outcome {
		Outcome::Success => {
			failed = false;
			json!({ "status": "success", "kept": kept_json(&done.kept) })
		}
		Outcome::Reported => {
			let report = done.report.as_ref();
			let mut outcome = report.map_or(Value::Null, |report| report["outcome"].clone());
			if !done.kept.is_empty() {
				outcome["kept"] = kept_json(&done.kept);
			}
			outcome
		}
		Outcome::Failed(error) => {
			report_error(error, &args, err);
			error_json(error)
		}
	};
	if !done.notes.is_empty() {
		outcome["notes"] = json!(done.notes);
	}
	let written = if args.json {
		writeln!(
			out,
			"{}",
			json!({
				"candidate": done.candidate.as_ref().map(Candidate::json),
				"report": done.report,
				"summary": done.summary,
				"outcome": outcome,
			})
		)
	} else {
		let kept = |out: &mut dyn Write| {
			done.kept
				.iter()
				.try_for_each(|kept| writeln!(out, "kept: {}", kept.text()))?;
			done.notes
				.iter()
				.try_for_each(|note| writeln!(out, "note: {note}"))
		};
		let summary = |out: &mut dyn Write| {
			done.summary
				.iter()
				.try_for_each(|line| writeln!(out, "{line}"))
		};
		let candidate = done.candidate.as_ref();
		candidate
			.map_or(Ok(()), |candidate| candidate.write_text(out))
			.and_then(|()| summary(out))
			.and_then(|()| kept(out))
			.and_then(|()| {
				let published = candidate.filter(|candidate| candidate.record.published);
				match published.and_then(Candidate::switch_command) {
					Some(command) => writeln!(out, "activate: {command}"),
					None => Ok(()),
				}
			})
	};
	if written.is_ok() && out.flush().is_ok() {
		// Only now nobody else has to name them.
		let kept = match &done.outcome {
			Outcome::Failed(error) => &error.kept,
			_ => &done.kept,
		};
		if let Ok(all) = args
			.id
			.as_deref()
			.map_or_else(Candidates::open, Candidates::of)
		{
			aside::told(&all.dir, kept);
		}
	}
	if failed || written.is_err() {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

fn report_error(error: &Error, args: &Arguments, err: &mut dyn Write) {
	let mut diagnostic = Diagnostic::error(Some(error.code), error.message.clone());
	for file in &error.files {
		diagnostic = diagnostic.note(file.clone());
	}
	for kept in &error.kept {
		diagnostic = diagnostic.note(kept.text());
	}
	for note in &error.notes {
		diagnostic = diagnostic.note(note.clone());
	}
	if let Some(help) = &error.help {
		diagnostic = diagnostic.help(help.clone());
	}
	let mut console = args.display.console(err);
	console.diagnostic(&diagnostic, Some(&args.command));
	console.close(
		"Failed",
		Tone::Failure,
		&format!("candidate {}", args.command),
		"after",
		std::time::Duration::ZERO,
	);
}

fn list(args: &Arguments, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let show = |diagnostic: Diagnostic, err: &mut dyn Write| {
		let _ = write!(err, "{}", diagnostic.render(&Styling::default()));
	};
	let listed = match Candidates::open().and_then(|candidates| candidates.list()) {
		Ok(listed) => listed,
		Err(e) => {
			show(Diagnostic::error(Some(e.code), e.message), err);
			return ExitCode::FAILURE;
		}
	};
	let (candidates, unusable): (Vec<_>, Vec<_>) = listed.into_iter().partition(Result::is_ok);
	let candidates: Vec<Candidate> = candidates.into_iter().flatten().collect();
	// One that cannot be read does not hide the others.
	for e in unusable.into_iter().filter_map(Result::err) {
		let mut diagnostic = Diagnostic::warning(Some(e.code), e.message);
		if let Some(help) = e.help {
			diagnostic = diagnostic.help(help);
		}
		show(diagnostic, err);
	}
	let written = if args.json {
		let list: Vec<Value> = candidates.iter().map(Candidate::json).collect();
		writeln!(out, "{}", json!({ "candidates": list }))
	} else {
		candidates
			.iter()
			.try_for_each(|candidate| candidate.write_text(out))
	};
	if written.is_ok() {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

#[cfg(test)]
mod tests {
	use std::cell::{Cell, RefCell};
	use std::panic::{AssertUnwindSafe, catch_unwind};

	use super::*;

	mod links;
	mod scope;

	thread_local! {
		/// After how many steps the work stops, and whether it is killed
		/// there or meets an error.
		static STOP: Cell<Option<(usize, bool)>> = const { Cell::new(None) };
	}

	/// What someone else does after that many moments.
	type Meanwhile = (usize, Box<dyn FnOnce()>);

	thread_local! {
		static MEANWHILE: RefCell<Option<Meanwhile>> = const { RefCell::new(None) };
	}

	fn meanwhile() {
		let next = MEANWHILE.take();
		match next {
			Some((0, act)) => act(),
			Some((left, act)) => MEANWHILE.set(Some((left - 1, act))),
			None => {}
		}
	}

	pub(super) fn step() -> io::Result<()> {
		meanwhile();
		match STOP.get() {
			None => Ok(()),
			Some((0, killed)) => {
				STOP.set(None);
				if killed {
					std::panic::panic_any("killed");
				}
				Err(io::Error::other("stopped"))
			}
			Some((left, killed)) => {
				STOP.set(Some((left - 1, killed)));
				Ok(())
			}
		}
	}

	/// An edit that is saved while a file is being replaced.
	#[derive(Clone, Copy, Debug)]
	struct Edit {
		file: &'static str,
		/// How many moments in which it can be saved pass before it is.
		after: usize,
		text: &'static str,
		/// Nobody is allowed to read it.
		private: bool,
	}

	#[derive(Default)]
	struct Race {
		moments: usize,
		edits: Vec<Edit>,
		/// Versions of the file that nobody has replaced on purpose.
		versions: Vec<String>,
		/// Asked at every moment.
		check: Option<fn(&Path)>,
	}

	thread_local! {
		static RACE: RefCell<Race> = RefCell::default();
	}

	pub(super) fn racing(file: &Path) {
		meanwhile();
		// The path can lead through an open directory.
		let real = file.parent().and_then(|dir| fs::canonicalize(dir).ok());
		let real = real.map(|dir| dir.join(file.file_name().unwrap_or_default()));
		let file = real.as_deref().unwrap_or(file);
		if let Some(check) = RACE.with_borrow(|race| race.check) {
			check(file);
		}
		RACE.with_borrow_mut(|race| {
			let Some(next) = race.edits.first().copied() else {
				return;
			};
			if !file.ends_with(next.file) {
				return;
			}
			race.moments += 1;
			if next.after < race.moments {
				race.edits.remove(0);
				// Whoever saves a file has seen what it replaces.
				if let Some(seen) = read_any(file) {
					race.versions.retain(|version| *version != seen);
				}
				let new = file.with_file_name("saved~");
				fs::write(&new, next.text).unwrap();
				if next.private {
					fs::set_permissions(&new, fs::Permissions::from_mode(0o000)).unwrap();
				}
				fs::rename(&new, file).unwrap();
				race.versions.push(next.text.to_owned());
			}
		});
	}

	/// What is in a file, whoever may read it.
	fn read_any(file: &Path) -> Option<String> {
		let mode = file.symlink_metadata().ok()?.permissions().mode();
		fs::set_permissions(file, fs::Permissions::from_mode(mode | 0o600)).unwrap();
		fs::read_to_string(file).ok()
	}

	struct Refreshed {
		conflicts: Vec<String>,
		kept: Vec<Kept>,
	}

	impl Candidate {
		fn refreshed(&mut self, settle: Settle, only: &[String]) -> Result<Refreshed> {
			let conflicts = self.refresh(settle, only)?;
			let kept = std::mem::take(&mut self.kept);
			// As a command does that has printed them.
			aside::told(self.dir.parent().unwrap(), &kept);
			Ok(Refreshed { conflicts, kept })
		}

		/// What a publish does to the original before it is verified.
		fn write(&self, changed: &[Change], staged: &Manifest) -> Result<()> {
			let publish = self.begin(changed, staged)?;
			publish
				.apply(&self.source())
				.map_err(|error| publish.undo(error))
		}

		fn publish_all(&self) -> Result<Publish> {
			let staged = self.manifest(&self.source(), true)?;
			let publish = self.begin(&self.changes()?, &staged)?;
			publish.apply(&self.source())?;
			Ok(publish)
		}
	}

	/// A configuration in `etc`, with links to files in `out`.
	struct Fixture {
		dir: tempfile::TempDir,
		git: bool,
	}

	impl Fixture {
		fn new(git: bool, files: &[(&str, &str)]) -> Self {
			let fixture = Fixture {
				dir: tempfile::tempdir().unwrap(),
				git,
			};
			fixture.write("etc/flake.nix", "old");
			for (name, text) in files {
				fixture.write(name, text);
			}
			if git {
				let etc = fixture.path("etc");
				let git = |args: &[&str]| run(super::git(&etc).args(args)).unwrap();
				git(&["init", "--quiet"]);
				git(&["add", "--all"]);
				let user = ["-c", "user.name=Test", "-c", "user.email=test@localhost"];
				git(&[&user[..], &["commit", "--quiet", "--message", "first"]].concat());
			}
			fixture
		}

		fn path(&self, name: &str) -> PathBuf {
			fs::canonicalize(self.dir.path()).unwrap().join(name)
		}

		fn write(&self, name: &str, text: &str) {
			let path = self.path(name);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, text).unwrap();
		}

		fn read(&self, name: &str) -> Option<String> {
			fs::read_to_string(self.path(name)).ok()
		}

		/// Link `etc/NAME` to `to`, a file of the fixture.
		fn link(&self, name: &str, to: &str) {
			let link = self.path("etc").join(name);
			let _ = fs::remove_file(&link);
			symlink(self.path(to), link).unwrap();
		}

		fn stage(&self) -> Result<Candidate> {
			let choice = if self.git {
				SourceChoice::Flake(self.path("etc").to_string_lossy().into_owned())
			} else {
				SourceChoice::File {
					path: self.path("etc/flake.nix").to_string_lossy().into_owned(),
					attribute: None,
				}
			};
			Candidates::at(self.path("candidates")).stage(&choice, None, None)
		}

		/// Everything in `etc` and `out`, with modes and Git's index.
		fn tree(&self) -> Vec<String> {
			let mut tree = Vec::new();
			for dir in ["etc", "out"] {
				let dir = self.path(dir);
				for name in walk(&dir).unwrap_or_default() {
					let path = dir.join(&name);
					let mode = path.symlink_metadata().unwrap().permissions().mode();
					tree.push(format!(
						"{name} {mode:o} {}",
						raw(&path).unwrap().unwrap_or_default()
					));
				}
			}
			tree.sort();
			if self.git {
				let index = run(super::git(&self.path("etc")).args(["ls-files", "--stage"]));
				tree.push(String::from_utf8(index.unwrap()).unwrap());
			}
			tree
		}
	}

	/// The versions that were put aside, by name.
	fn contents(kept: &[Kept]) -> Vec<(&str, String)> {
		kept.iter()
			.map(|kept| (kept.path.as_str(), fs::read_to_string(&kept.file).unwrap()))
			.collect()
	}

	/// A candidate that changes files in every way there is.
	fn changed_in_every_way(git: bool) -> (Fixture, Candidate) {
		let fixture = Fixture::new(
			git,
			&[
				("etc/a.nix", "old"),
				("etc/gone.nix", "old"),
				("etc/swap", "old"),
				("etc/dir/one.nix", "old"),
				("etc/dir/deep/two.nix", "old"),
				("out/mod.nix", "old"),
				("out/unused.nix", "old"),
			],
		);
		let read_only = fs::Permissions::from_mode(0o440);
		fs::set_permissions(fixture.path("etc/gone.nix"), read_only).unwrap();
		if !git {
			fixture.link("mod.nix", "out/mod.nix");
			fixture.link("unused.nix", "out/unused.nix");
		}
		let candidate = fixture.stage().unwrap();
		let source = candidate.source();
		let write = |name: &str| fs::write(source.join(name), "new").unwrap();
		write("a.nix");
		fs::remove_file(source.join("gone.nix")).unwrap();
		fs::remove_file(source.join("swap")).unwrap();
		fs::create_dir(source.join("swap")).unwrap();
		write("swap/below.nix");
		fs::remove_dir_all(source.join("dir")).unwrap();
		write("dir");
		fs::create_dir_all(source.join("more/below")).unwrap();
		write("more/below/c.nix");
		if !git {
			write("mod.nix");
			fs::remove_file(source.join("unused.nix")).unwrap();
		}
		(fixture, candidate)
	}

	#[test]
	fn a_publish_that_stops_anywhere_is_undone() {
		stopped_at_every_step(false, false, false);
	}

	#[test]
	fn an_undoing_that_stops_anywhere_is_undone() {
		stopped_at_every_step(false, false, true);
	}

	#[test]
	fn a_publish_that_is_killed_anywhere_is_undone() {
		stopped_at_every_step(false, true, false);
	}

	#[test]
	fn an_undoing_that_is_killed_anywhere_is_undone() {
		stopped_at_every_step(false, true, true);
	}

	#[test]
	fn a_publish_that_stops_anywhere_is_undone_with_git() {
		stopped_at_every_step(true, false, false);
	}

	#[test]
	fn an_undoing_that_stops_anywhere_is_undone_with_git() {
		stopped_at_every_step(true, false, true);
	}

	#[test]
	fn a_publish_that_is_killed_anywhere_is_undone_with_git() {
		stopped_at_every_step(true, true, false);
	}

	#[test]
	fn an_undoing_that_is_killed_anywhere_is_undone_with_git() {
		stopped_at_every_step(true, true, true);
	}

	/// Stop with an error, or as if killed, at each step of publishing or, with
	/// `undoing`, of undoing it, and expect every file as it was. A test for each
	/// combination, because together they take minutes.
	fn stopped_at_every_step(git: bool, killed: bool, undoing: bool) {
		for stop in 0.. {
			let (fixture, mut candidate) = changed_in_every_way(git);
			let before = fixture.tree();
			let what = format!("git {git}, killed {killed}, undoing {undoing}, step {stop}");
			let published = undoing.then(|| candidate.publish_all().unwrap());
			STOP.set(Some((stop, killed)));
			let ended = catch_unwind(AssertUnwindSafe(|| match &published {
				Some(publish) => {
					publish.restore();
				}
				None => {
					let staged = candidate.manifest(&candidate.source(), true).unwrap();
					let _ = candidate.write(&candidate.changes().unwrap(), &staged);
				}
			}));
			if STOP.take().is_some() {
				// It ran to its end.
				ended.unwrap();
				assert!(stop > 5, "{what}");
				if undoing {
					assert_eq!(fixture.tree(), before, "{what}");
				} else {
					assert_eq!(fixture.read("etc/swap/below.nix").unwrap(), "new");
					assert_eq!(fixture.read("etc/dir").unwrap(), "new");
					assert_eq!(fixture.read("etc/gone.nix"), None);
					if !git {
						assert!(fixture.path("etc/mod.nix").is_symlink());
						assert_eq!(fixture.read("out/mod.nix").unwrap(), "new");
						assert!(!fixture.path("etc/unused.nix").is_symlink());
						assert_eq!(fixture.read("out/unused.nix").unwrap(), "old");
					}
				}
				break;
			}
			// A process that was killed leaves its temporary file.
			let left = format!("etc/.noxi-{}-xyz", candidate.id());
			if killed {
				fixture.write(&left, "");
			}
			let journal = candidate.dir.join(JOURNAL).exists();
			assert!(journal || !killed || fixture.path(&left).exists(), "{what}");
			candidate.with_lock(Candidate::recover).unwrap();
			let _ = fs::remove_file(fixture.path(&left)).map(|()| {
				assert!(!journal, "{what}: a temporary file is left");
			});
			assert_eq!(fixture.tree(), before, "{what}");
			assert!(!candidate.dir.join(JOURNAL).exists(), "{what}");
		}
	}

	#[test]
	fn an_edit_during_a_publish_is_kept_and_so_is_what_it_replaced() {
		let (fixture, mut interrupted) = changed_in_every_way(false);
		interrupted.publish_all().unwrap();
		// The process ends here. Someone edits two of the written files, and
		// then the next candidate is staged.
		fixture.write("etc/a.nix", "edited");
		fixture.write("out/mod.nix", "edited");
		let e = fixture.stage().unwrap_err();
		assert_eq!(e.code, codes::PUBLISH);
		assert_eq!(e.files, ["a.nix", "mod.nix"]);
		assert!(
			e.message.ends_with(
				"; edits that were made meanwhile were kept, and the other original files were restored"
			),
			"{}",
			e.message
		);
		assert_eq!(
			contents(&e.kept),
			[("a.nix", "old".to_owned()), ("mod.nix", "old".to_owned())]
		);
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "edited");
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "edited");
		assert_eq!(fixture.read("etc/gone.nix").unwrap(), "old");
		assert!(!fixture.path("etc/more").exists());

		// It was reported once; the edit is now the configuration. What was
		// put aside outlives the candidate.
		interrupted.with_lock(Candidate::recover).unwrap();
		fs::remove_dir_all(&interrupted.dir).unwrap();
		assert_eq!(contents(&e.kept).len(), 2);
		let next = fixture.stage().unwrap();
		assert_eq!(
			fs::read_to_string(next.source().join("a.nix")).unwrap(),
			"edited"
		);
	}

	#[test]
	fn a_published_file_keeps_its_access_list_and_attributes() {
		let fixture = Fixture::new(false, &[("etc/a.nix", "old"), ("etc/gone.nix", "old")]);
		let list = access::list(&[
			(1, 6, u32::MAX),
			(2, 4, 12),
			(4, 4, u32::MAX),
			(0x10, 6, u32::MAX),
			(0x20, 0, u32::MAX),
		]);
		let paths = ["etc/a.nix", "etc/gone.nix"].map(|name| fixture.path(name));
		for path in &paths {
			let file = File::options().write(true).open(path).unwrap();
			// Not every file system has them.
			if access::set(&file, access::LIST, &list).is_err()
				|| access::set(&file, c"user.note", b"kept").is_err()
			{
				return;
			}
		}
		// What the directory gives every new file is not for these.
		let etc = File::open(fixture.path("etc")).unwrap();
		access::set(&etc, c"system.posix_acl_default", &list).unwrap();
		let before = paths.each_ref().map(|path| Access::of(path).unwrap());

		let mut candidate = fixture.stage().unwrap();
		let source = candidate.source();
		fs::write(source.join("a.nix"), "new").unwrap();
		fs::write(source.join("flake.nix"), "new").unwrap();
		fs::remove_file(source.join("gone.nix")).unwrap();
		candidate.publish_all().unwrap();
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "new");
		assert_eq!(Access::of(&paths[0]).unwrap(), before[0]);
		let flake = Access::of(&fixture.path("etc/flake.nix")).unwrap().unwrap();
		assert_eq!(
			access::attribute(&fixture.path("etc/flake.nix"), access::LIST).unwrap(),
			None
		);
		assert_eq!(flake.mode & 0o7, 0o4);

		// Undone, also the file that was removed has them again.
		candidate.with_lock(Candidate::recover).unwrap();
		assert_eq!(fixture.read("etc/gone.nix").unwrap(), "old");
		let after = paths.each_ref().map(|path| Access::of(path).unwrap());
		assert_eq!(after, before);
	}

	#[test]
	fn a_publish_refuses_a_file_that_cannot_stay_what_it_is() {
		let fixture = Fixture::new(false, &[("etc/a.nix", "old"), ("etc/b.nix", "old")]);
		let candidate = fixture.stage().unwrap();
		for name in ["a.nix", "b.nix"] {
			fs::write(candidate.source().join(name), "new").unwrap();
		}
		fs::hard_link(fixture.path("etc/a.nix"), fixture.path("twin")).unwrap();
		let sealed = fs::Permissions::from_mode(0o444);
		fs::set_permissions(fixture.path("etc/b.nix"), sealed).unwrap();
		let e = candidate
			.replaceable(&candidate.changes().unwrap(), true)
			.unwrap_err();
		assert!(e.message.contains("another hard link"), "{}", e.message);
		assert!(
			e.message.ends_with("; nothing was written"),
			"{}",
			e.message
		);
		// Root may write to a read-only file.
		let writable = File::options()
			.write(true)
			.open(fixture.path("etc/b.nix"))
			.is_ok();
		assert_eq!(e.files.contains(&"b.nix".to_owned()), !writable);
	}

	#[test]
	fn an_edit_made_after_the_conflict_check_is_not_overwritten() {
		let fixture = Fixture::new(false, &[("etc/a.nix", "old")]);
		let candidate = fixture.stage().unwrap();
		for name in ["flake.nix", "a.nix"] {
			fs::write(candidate.source().join(name), "new").unwrap();
		}
		let staged = candidate.manifest(&candidate.source(), true).unwrap();
		let changed = candidate.changes().unwrap();
		assert!(candidate.conflicts().unwrap().is_empty());

		// An editor saves the second file before anything is written, and
		// once more when the first one has been replaced.
		fixture.write("etc/flake.nix", "mine");
		let e = candidate.write(&changed, &staged).unwrap_err();
		assert_eq!(
			(e.code, e.files.as_slice()),
			(codes::SOURCE_CHANGED, &["flake.nix".to_owned()][..])
		);
		assert!(
			e.message.ends_with("; nothing was written"),
			"{}",
			e.message
		);
		fixture.write("etc/flake.nix", "old");
		let publish = candidate.begin(&changed, &staged).unwrap();
		fixture.write("etc/flake.nix", "mine");
		let e = publish.undo(publish.apply(&candidate.source()).unwrap_err());
		assert_eq!(
			(e.code, e.files.as_slice()),
			(codes::SOURCE_CHANGED, &["flake.nix".to_owned()][..])
		);
		assert_eq!(fixture.read("etc/flake.nix").unwrap(), "mine");
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "old");
		assert!(!candidate.dir.join(JOURNAL).exists());
	}

	/// A candidate that replaces, removes, adds and writes through a link one
	/// file each, where names that an edit could be given are taken.
	fn changed_once_each() -> (Fixture, Candidate) {
		let files = ["etc/a.nix", "etc/gone.nix", "out/mod.nix"];
		let fixture = Fixture::new(false, &files.map(|name| (name, "old")));
		fixture.link("mod.nix", "out/mod.nix");
		let candidate = fixture.stage().unwrap();
		for name in ["a.nix", "mod.nix", "new.nix"] {
			fs::write(candidate.source().join(name), "new").unwrap();
		}
		fs::remove_file(candidate.source().join("gone.nix")).unwrap();
		// Longer ago than the clock of the file system is coarse.
		for name in ["a.nix", "mod.nix", "new.nix"] {
			let file = File::options()
				.write(true)
				.open(candidate.source().join(name));
			file.unwrap().set_modified(UNIX_EPOCH).unwrap();
		}
		for name in taken(&candidate) {
			fixture.write(&name, "taken");
		}
		(fixture, candidate)
	}

	fn taken(candidate: &Candidate) -> Vec<String> {
		["etc", "out"]
			.iter()
			.flat_map(|dir| {
				let numbered = (0..4).map(move |number| format!("{dir}/noxi-swap-{number}.edited"));
				let id = candidate.id().to_owned();
				let named = FILES.iter().map(move |file| {
					let name = file.rsplit('/').next().unwrap();
					format!("{dir}/{name}.noxi-edited-{id}-1")
				});
				numbered.chain(named)
			})
			.collect()
	}

	const FILES: [&str; 4] = ["etc/a.nix", "etc/gone.nix", "etc/new.nix", "out/mod.nix"];

	/// Begin to save `edits` when their moment comes.
	fn race(edits: &[Edit]) {
		RACE.with_borrow_mut(|race| {
			race.moments = 0;
			race.edits = edits.to_vec();
		});
	}

	/// Whether every edit was saved.
	fn raced() -> bool {
		RACE.with_borrow(|race| race.edits.is_empty())
	}

	/// Expect every version of `file` in its place or where the message says,
	/// and no other files than those.
	fn nothing_is_lost(
		fixture: &Fixture,
		candidate: &Candidate,
		file: &str,
		kept: &[Kept],
		what: &str,
	) {
		let named: BTreeSet<&PathBuf> = kept.iter().map(|kept| &kept.file).collect();
		assert_eq!(
			named.len(),
			kept.len(),
			"{what}: two versions in one place: {kept:?}"
		);
		let short = file.rsplit('/').next().unwrap();
		let mut found: Vec<String> = kept
			.iter()
			.filter(|kept| kept.path == short)
			.map(|kept| {
				read_any(&kept.file).unwrap_or_else(|| panic!("{what}: {kept:?} is not there"))
			})
			.collect();
		found.extend(read_any(&fixture.path(file)));
		RACE.with_borrow(|race| {
			for version in &race.versions {
				assert!(
					found.contains(version),
					"{what}: '{version}' is lost, only {found:?} is left; {kept:?}"
				);
			}
		});
		let taken = taken(candidate);
		for name in &taken {
			assert_eq!(
				fixture.read(name).as_deref(),
				Some("taken"),
				"{what}: {name}"
			);
		}
		for dir in ["etc", "out"] {
			for name in walk(&fixture.path(dir)).unwrap() {
				let path = fixture.path(dir).join(&name);
				assert!(
					!name.contains("noxi-")
						|| taken.contains(&format!("{dir}/{name}"))
						|| named.contains(&path),
					"{what}: {name} is left and not named"
				);
			}
		}
	}

	/// Publish a change of `file`, and with `undoing` undo that, while one and
	/// two edits are saved at each moment.
	fn raced_at_every_moment(file: &'static str, undoing: bool, sealed: bool) {
		let edit = |after, text, private| Edit {
			file,
			after,
			text,
			private,
		};
		// Whether the edits were saved, so that later moments are tried.
		let run = |edits: &[Edit]| -> bool {
			let what = format!("undoing {undoing}, {edits:?}");
			let (fixture, mut candidate) = changed_once_each();
			RACE.take();
			let staged = candidate.manifest(&candidate.source(), true).unwrap();
			let publish = candidate
				.begin(&candidate.changes().unwrap(), &staged)
				.unwrap();
			let kept = fixture.path("candidates/kept");
			let seal = |mode| {
				if sealed {
					fs::create_dir_all(&kept).unwrap();
					fs::set_permissions(&kept, fs::Permissions::from_mode(mode)).unwrap();
				}
			};
			seal(0o500);
			if file != "etc/new.nix" {
				RACE.with_borrow_mut(|race| race.versions.push("old".to_owned()));
			}
			if undoing {
				publish.apply(&candidate.source()).unwrap();
			}
			race(edits);
			let ended = if undoing {
				Ok(())
			} else {
				publish.apply(&candidate.source())
			};
			let e = publish.undo(
				ended
					.err()
					.unwrap_or_else(|| Error::new(codes::DERIVATION_MISMATCH, "it differs")),
			);
			if !raced() {
				race(&[]);
				seal(0o700);
				return false;
			}
			let last = edits.last().unwrap().text;
			nothing_is_lost(&fixture, &candidate, file, &e.kept, &what);
			assert_eq!(fixture.read(file).as_deref(), Some(last), "{what}: {e:?}");
			let journal = candidate.dir.join(JOURNAL);
			if journal.exists() {
				assert!(sealed, "{what}: {e:?}");
				assert_eq!(e.code, codes::PUBLISH, "{what}");
				seal(0o700);
				let kept = recovered(&mut candidate);
				nothing_is_lost(&fixture, &candidate, file, &kept, &what);
				assert!(!journal.exists(), "{what}");
			}
			seal(0o700);
			true
		};
		for (first, second) in [(false, false), (true, false), (false, true)] {
			for after in 0.. {
				if !run(&[edit(after, "one", first)]) {
					assert!(after > 1);
					break;
				}
				for later in after + 1.. {
					if !run(&[edit(after, "one", first), edit(later, "two", second)]) {
						break;
					}
				}
			}
		}
	}

	#[test]
	fn an_edit_at_any_moment_of_a_replacement_is_kept() {
		raced_at_every_moment("etc/a.nix", false, false);
	}

	#[test]
	fn an_edit_at_any_moment_of_a_replacement_through_a_link_is_kept() {
		raced_at_every_moment("out/mod.nix", false, false);
	}

	#[test]
	fn an_edit_at_any_moment_of_a_removal_is_kept() {
		raced_at_every_moment("etc/gone.nix", false, false);
	}

	#[test]
	fn an_edit_at_any_moment_of_an_addition_is_kept() {
		raced_at_every_moment("etc/new.nix", false, false);
	}

	#[test]
	fn an_edit_at_any_moment_of_an_undoing_is_kept() {
		for file in FILES {
			raced_at_every_moment(file, true, false);
		}
	}

	#[test]
	fn an_edit_is_kept_when_nothing_can_be_put_aside() {
		for undoing in [false, true] {
			raced_at_every_moment("etc/a.nix", undoing, true);
		}
	}

	/// What the next command names.
	fn recovered(candidate: &mut Candidate) -> Vec<Kept> {
		match candidate.with_lock(Candidate::recover) {
			Ok(()) => std::mem::take(&mut candidate.kept),
			Err(e) => e.kept,
		}
	}

	/// Kill a publish of `file` at every step after an edit was saved, and
	/// recover while another one is saved, or not.
	fn killed_at_every_step(file: &'static str, private: bool) {
		let edit = |after, text| Edit {
			file,
			after,
			text,
			private,
		};
		let mut killed = 0;
		for after in 0..3 {
			for stop in 0.. {
				let mut ended = false;
				// None, then at the first moment, and so on.
				for later in 0.. {
					let what = format!(
						"{file}, private {private}, edit {after}, step {stop}, later {later}"
					);
					let (fixture, mut candidate) = changed_once_each();
					RACE.take();
					if file != "etc/new.nix" {
						RACE.with_borrow_mut(|race| race.versions.push("old".to_owned()));
					}
					race(&[edit(after, "one")]);
					let staged = candidate.manifest(&candidate.source(), true).unwrap();
					let publish = candidate
						.begin(&candidate.changes().unwrap(), &staged)
						.unwrap();
					STOP.set(Some((stop, true)));
					let run = catch_unwind(AssertUnwindSafe(|| {
						publish
							.apply(&candidate.source())
							.map_err(|e| publish.undo(e))
					}));
					if STOP.take().is_some() {
						run.unwrap().ok();
						ended = true;
						break;
					}
					if !raced() {
						// It was killed before the edit.
						break;
					}
					killed += 1;
					if later > 0 {
						race(&[edit(later - 1, "two")]);
					}
					let kept = recovered(&mut candidate);
					let missed = !raced();
					race(&[]);
					nothing_is_lost(&fixture, &candidate, file, &kept, &what);
					assert!(!candidate.dir.join(JOURNAL).exists(), "{what}");
					if missed {
						break;
					}
				}
				if ended {
					break;
				}
			}
		}
		assert!(killed > 3, "{killed}");
	}

	#[test]
	fn an_edit_during_a_killed_replacement_and_its_recovery_is_kept() {
		killed_at_every_step("etc/a.nix", false);
	}

	#[test]
	fn an_unreadable_edit_during_a_killed_replacement_is_kept() {
		killed_at_every_step("etc/a.nix", true);
	}

	#[test]
	fn an_edit_during_a_killed_removal_and_its_recovery_is_kept() {
		killed_at_every_step("etc/gone.nix", false);
	}

	#[test]
	fn an_edit_during_a_killed_addition_and_its_recovery_is_kept() {
		killed_at_every_step("etc/new.nix", false);
	}

	#[test]
	fn an_edit_during_a_killed_replacement_through_a_link_is_kept() {
		killed_at_every_step("out/mod.nix", false);
	}

	#[test]
	fn an_edit_during_a_recovery_that_is_killed_is_kept() {
		for stop in 0.. {
			let (fixture, mut candidate) = changed_once_each();
			RACE.take();
			RACE.with_borrow_mut(|race| race.versions.push("old".to_owned()));
			race(&[Edit {
				file: "etc/a.nix",
				after: 0,
				text: "one",
				private: false,
			}]);
			let staged = candidate.manifest(&candidate.source(), true).unwrap();
			// Until the edit is in the swap file.
			for kill in 0.. {
				let publish = candidate
					.begin(&candidate.changes().unwrap(), &staged)
					.unwrap();
				STOP.set(Some((kill, true)));
				let _ = catch_unwind(AssertUnwindSafe(|| publish.apply(&candidate.source())));
				STOP.set(None);
				let number = publish
					.journal
					.files
					.iter()
					.position(|file| file.path == "a.nix");
				let swap = publish.swap(&publish.journal.files[number.unwrap()]);
				if read_any(&swap).as_deref() == Some("one") {
					break;
				}
				let first = publish.restore();
				assert!(first.is_clean() && !raced(), "{first:?}");
			}
			race(&[Edit {
				file: "etc/a.nix",
				after: 0,
				text: "two",
				private: false,
			}]);
			STOP.set(Some((stop, true)));
			let ran = catch_unwind(AssertUnwindSafe(|| recovered(&mut candidate)));
			let ended = STOP.take().is_some();
			let kept = if ended {
				ran.unwrap()
			} else {
				race(&[]);
				recovered(&mut candidate)
			};
			nothing_is_lost(
				&fixture,
				&candidate,
				"etc/a.nix",
				&kept,
				&format!("step {stop}"),
			);
			if ended {
				assert!(stop > 3);
				break;
			}
		}
	}

	#[test]
	fn versions_of_the_same_name_are_put_aside_apart() {
		let fixture = Fixture::new(false, &[]);
		let mut aside = Aside::new(&fixture.path("candidates/x"), &fixture.path("etc"));
		for (name, text) in [("dir", "one"), ("dir/c.nix", "two"), ("dir", "three")] {
			fixture.write("version", text);
			let version = fixture.path("version");
			let entry = raw(&version).unwrap().unwrap();
			aside.keep(name, &version, &entry).unwrap();
		}
		let texts = ["one", "two", "three"].map(str::to_owned);
		assert_eq!(
			contents(&aside.close())
				.into_iter()
				.map(|(_, text)| text)
				.collect::<Vec<_>>(),
			texts
		);
	}

	#[test]
	fn a_refresh_that_fails_says_where_the_version_it_replaced_is() {
		for git in [false, true] {
			for stop in 0.. {
				let fixture = Fixture::new(git, &[("etc/a.nix", "old"), ("etc/b.nix", "old")]);
				let mut candidate = fixture.stage().unwrap();
				for name in ["a.nix", "b.nix"] {
					fs::write(candidate.source().join(name), "staged").unwrap();
					fixture.write(&format!("etc/{name}"), "mine");
				}
				candidate.refreshed(Settle::Report, &[]).unwrap();
				STOP.set(Some((stop, false)));
				let refreshed = candidate.refreshed(Settle::Original, &[]);
				let ended = STOP.take().is_some();
				let kept = match &refreshed {
					Ok(refreshed) => &refreshed.kept,
					Err(e) => &e.kept,
				};
				assert_eq!(refreshed.is_ok(), ended, "step {stop}");
				let kept = contents(kept);
				// Neither a file that is missing nor a part of one, and no
				// version that is nowhere.
				for name in ["a.nix", "b.nix"] {
					let text =
						fs::read_to_string(candidate.source().join(name)).unwrap_or_default();
					let expected = if kept.contains(&(name, "staged".to_owned())) {
						"mine"
					} else {
						"staged"
					};
					assert_eq!(text, expected, "step {stop}: {name}, {kept:?}");
				}
				assert!(!ended || kept.len() == 2, "step {stop}: {kept:?}");
				if ended {
					assert!(stop > 1);
					break;
				}
				// The same command goes on where it stopped.
				let mut candidate = Candidates::at(fixture.path("candidates"))
					.get(candidate.id())
					.unwrap();
				candidate.refreshed(Settle::Original, &[]).unwrap();
				assert_eq!(
					fs::read_to_string(candidate.source().join("a.nix")).unwrap(),
					"mine"
				);
			}
		}
	}

	#[test]
	fn a_damaged_backup_is_not_restored() {
		let (fixture, mut candidate) = changed_once_each();
		let publish = candidate.publish_all().unwrap();
		let files = &publish.journal.files;
		let backup = publish.backup(files.iter().find(|file| file.path == "a.nix").unwrap());
		let shown = backup.display().to_string();
		fs::write(&backup, "damaged").unwrap();
		let e = publish.undo(Error::new(codes::DERIVATION_MISMATCH, "it differs"));
		assert_eq!(
			(e.code, e.files.as_slice()),
			(codes::PUBLISH, &["a.nix".to_owned()][..])
		);
		assert!(e.message.contains(&shown), "{}", e.message);
		assert!(e.kept.is_empty(), "{:?}", e.kept);
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "new");
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "old");
		fs::write(&backup, "old").unwrap();
		candidate.with_lock(Candidate::recover).unwrap();
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "old");
	}

	#[test]
	fn an_index_that_git_could_not_change_needs_no_restoring() {
		let fixture = Fixture::new(true, &[]);
		let candidate = fixture.stage().unwrap();
		fs::write(candidate.source().join("new.nix"), "new").unwrap();
		let before = fixture.tree();
		fixture.write("etc/.git/index.lock", "");
		let staged = candidate.manifest(&candidate.source(), true).unwrap();
		let e = candidate
			.write(&candidate.changes().unwrap(), &staged)
			.unwrap_err();
		assert!(e.message.starts_with("git add: "), "{}", e.message);
		assert!(
			e.message.ends_with("; the original files were restored"),
			"{}",
			e.message
		);
		assert_eq!(fixture.tree(), before);
	}

	#[test]
	fn a_directory_that_became_a_link_is_replaced_and_not_followed() {
		for git in [false, true] {
			let fixture = Fixture::new(git, &[("etc/dir/c.nix", "old")]);
			let mut candidate = fixture.stage().unwrap();
			fs::write(candidate.source().join("dir/c.nix"), "staged").unwrap();
			fixture.write("elsewhere/c.nix", "old");
			fs::remove_dir_all(fixture.path("etc/dir")).unwrap();
			fixture.link("dir", "elsewhere");
			let reported = candidate.refreshed(Settle::Report, &[]).unwrap().conflicts;
			assert_eq!(reported, ["dir", "dir/c.nix"], "git {git}");
			let settled = candidate.refreshed(Settle::Staged, &[]).unwrap();
			assert!(settled.conflicts.is_empty(), "git {git}");
			let before = fixture.tree();
			let publish = candidate.publish_all().unwrap();
			assert!(!fixture.path("etc/dir").is_symlink());
			assert_eq!(fixture.read("etc/dir/c.nix").unwrap(), "staged");
			assert!(publish.restore().is_clean());
			assert_eq!(fixture.tree(), before, "git {git}");
			assert_eq!(fixture.read("elsewhere/c.nix").unwrap(), "old");
		}
	}

	#[test]
	fn a_file_that_cannot_be_restored_is_named_and_restored_later() {
		let (fixture, mut candidate) = changed_in_every_way(false);
		let before = fixture.tree();
		let publish = candidate.publish_all().unwrap();
		let backup = |name: &str| {
			let mut files = publish.journal.files.iter();
			publish.backup(files.find(|file| file.path == name).unwrap())
		};
		let hidden = fixture.path("hidden");
		fs::rename(backup("a.nix"), &hidden).unwrap();
		let e = publish.undo(Error::new(codes::DERIVATION_MISMATCH, "it differs"));
		assert_eq!(
			(e.code, e.files.as_slice()),
			(codes::PUBLISH, &["a.nix".to_owned()][..])
		);
		assert!(
			e.message.starts_with(
				"it differs; some of the original files could not be restored: a.nix ("
			),
			"{}",
			e.message
		);
		// The message names where the original should be, not that it is there.
		let shown = backup("a.nix").display().to_string();
		assert!(e.message.contains(&shown) && e.kept.is_empty(), "{e:?}");
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "old");
		// Nothing goes on, and nothing is thrown away, until it is restored.
		assert_eq!(fixture.stage().unwrap_err().code, codes::PUBLISH);
		fs::rename(&hidden, backup("a.nix")).unwrap();
		candidate.with_lock(Candidate::recover).unwrap();
		assert_eq!(fixture.tree(), before);
	}

	#[test]
	fn another_unreadable_candidate_does_not_prevent_the_undoing() {
		let (fixture, mut candidate) = changed_in_every_way(false);
		let before = fixture.tree();
		candidate.publish_all().unwrap();
		fixture.write("candidates/a/candidate.json", "{ \"version\": 2 }");
		fixture.write("candidates/b/candidate.json", "{");
		// Even its own record is not needed.
		fixture.write(
			&format!("candidates/{}/candidate.json", candidate.id()),
			"{",
		);
		candidate.with_lock(Candidate::recover).unwrap();
		assert_eq!(fixture.tree(), before);

		let listed = Candidates::at(fixture.path("candidates")).list().unwrap();
		assert_eq!(
			listed.iter().filter(|candidate| candidate.is_err()).count(),
			3
		);

		// A journal that cannot be used stops everything for its
		// configuration, and for any when it does not say which it is of.
		for (record, journal, refused) in [
			("{", "{", true),
			("{ \"root\": \"ETC\" }", "{", true),
			("{ \"root\": \"/other\" }", "{", false),
			(
				"{",
				"{ \"version\": 3, \"root\": \"ETC\", \"files\": [], \"directories\": [], \"tracked\": [] }",
				true,
			),
		] {
			let etc = fixture.path("etc");
			let etc = etc.to_str().unwrap();
			fixture.write("candidates/b/candidate.json", &record.replace("ETC", etc));
			fixture.write("candidates/b/publish.json", &journal.replace("ETC", etc));
			let recovered = candidate.with_lock(Candidate::recover);
			assert_eq!(recovered.is_err(), refused, "{record} {journal}");
			if let Err(e) = recovered {
				let backup = fixture.path("candidates/b/backup");
				assert!(
					e.message.contains("candidates/b cannot be undone"),
					"{}",
					e.message
				);
				assert!(e.help.unwrap().contains(backup.to_str().unwrap()));
			}
		}
	}

	#[test]
	fn a_journal_of_the_first_version_is_undone() {
		let fixture = Fixture::new(false, &[("etc/a.nix", "new"), ("etc/b.nix", "new")]);
		// `mod.nix` was a link to this file, which was removed through it.
		fixture.link("mod.nix", "out/mod.nix");
		fs::create_dir(fixture.path("out")).unwrap();
		let etc = fixture.path("etc");
		let hash = |text: &str| -> String {
			fixture.write("text", text);
			format!("f:{}", digest(&fixture.path("text")).unwrap())
		};
		let file = |path: &str, before: Option<&str>, after: Option<&str>, backup: usize| json!({ "path": path, "before": before.map(hash), "after": after.map(hash), "backup": backup });
		fixture.write(
			"candidates/x/candidate.json",
			&json!({
				"version": 1, "root": etc, "followed": { "mod.nix": fixture.path("out/mod.nix") },
			})
			.to_string(),
		);
		fixture.write(
			"candidates/x/publish.json",
			&json!({
				"files": [
					file("a.nix", Some("old"), Some("new"), 0),
					file("b.nix", None, Some("new"), 1),
					file("mod.nix", Some("precious"), None, 2),
				],
				"directories": [], "tracked": [],
			})
			.to_string(),
		);
		fixture.write("candidates/x/backup/0", "old");
		fixture.write("candidates/x/backup/2", "precious");
		fixture.stage().unwrap();
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "old");
		assert_eq!(fixture.read("etc/b.nix"), None);
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "precious");
	}

	#[test]
	fn links_are_followed_as_they_are_now() {
		let fixture = Fixture::new(false, &[("out/mod.nix", "old"), ("out/other.nix", "old")]);
		fixture.link("mod.nix", "out/mod.nix");
		let mut candidate = fixture.stage().unwrap();
		fs::write(candidate.source().join("mod.nix"), "new").unwrap();
		let named = |candidate: &Candidate| -> Vec<String> {
			let conflicts = candidate.conflicts().unwrap();
			conflicts.into_iter().map(|change| change.path).collect()
		};
		assert!(named(&candidate).is_empty());

		// It leads to another file with the same content: that is where a
		// publish writes, once a refresh has seen it.
		fixture.link("mod.nix", "out/other.nix");
		fixture.write("out/mod.nix", "precious");
		assert_eq!(named(&candidate), ["mod.nix"]);
		assert_eq!(
			candidate.publish_all().err().unwrap().code,
			codes::SOURCE_CHANGED
		);
		assert!(
			candidate
				.refreshed(Settle::Report, &[])
				.unwrap()
				.conflicts
				.is_empty()
		);
		candidate.publish_all().unwrap().restore();
		assert_eq!(fixture.read("out/other.nix").unwrap(), "old");
		candidate.publish_all().unwrap();
		assert_eq!(fixture.read("out/other.nix").unwrap(), "new");
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "precious");
		candidate.with_lock(Candidate::recover).unwrap();

		// It dangles: a file that is gone.
		fs::remove_file(fixture.path("out/other.nix")).unwrap();
		assert_eq!(named(&candidate), ["mod.nix"]);
		assert_eq!(
			candidate.refreshed(Settle::Report, &[]).unwrap().conflicts,
			["mod.nix"]
		);
		candidate.refreshed(Settle::Staged, &[]).unwrap();
		candidate.publish_all().unwrap();
		assert!(!fixture.path("etc/mod.nix").is_symlink());
		assert!(!fixture.path("out/other.nix").exists());

		// Two links to one file cannot become two files.
		let fixture = Fixture::new(false, &[("out/mod.nix", "old")]);
		fixture.link("a.nix", "out/mod.nix");
		fixture.link("b.nix", "out/mod.nix");
		let candidate = fixture.stage().unwrap();
		fs::write(candidate.source().join("a.nix"), "new").unwrap();
		let e = candidate.publish_all().err().unwrap();
		assert_eq!(e.files, ["a.nix", "b.nix"]);
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "old");
		fs::write(candidate.source().join("b.nix"), "new").unwrap();
		candidate.publish_all().unwrap();
		assert_eq!(fixture.read("out/mod.nix").unwrap(), "new");
	}

	#[test]
	fn a_link_inside_of_the_configuration_leads_into_the_copy() {
		let fixture = Fixture::new(false, &[("etc/b.nix", "old")]);
		// The configuration is often reached through a link of its own.
		symlink(fixture.path("etc"), fixture.path("alias")).unwrap();
		fixture.link("a.nix", "etc/b.nix");
		let link = fs::read_link(fixture.path("etc/a.nix")).unwrap();
		symlink(fixture.path("alias/b.nix"), fixture.path("etc/c.nix")).unwrap();
		let candidate = fixture.stage().unwrap();
		assert!(candidate.changes().unwrap().is_empty());
		fs::write(candidate.source().join("a.nix"), "new").unwrap();
		fs::write(candidate.source().join("c.nix"), "newer").unwrap();
		assert_eq!(fixture.read("etc/b.nix").unwrap(), "old");
		let changes = candidate.changes().unwrap();
		assert_eq!(changes.len(), 1);
		assert_eq!(changes[0].path, "b.nix");
		candidate.publish_all().unwrap();
		assert_eq!(fixture.read("etc/b.nix").unwrap(), "newer");
		assert_eq!(fs::read_link(fixture.path("etc/a.nix")).unwrap(), link);
	}

	#[test]
	fn only_what_was_reported_is_settled_and_the_other_version_is_kept() {
		let files = [
			("etc/a.nix", "old"),
			("etc/b.nix", "old"),
			("etc/dir/c.nix", "old"),
		];
		let fixture = Fixture::new(false, &files);
		let mut candidate = fixture.stage().unwrap();
		for name in ["a.nix", "b.nix", "dir/c.nix"] {
			fs::write(candidate.source().join(name), "staged").unwrap();
		}
		let refresh = |candidate: &mut Candidate, settle, only: &[&str]| {
			let only: Vec<String> = only.iter().map(|name| (*name).to_owned()).collect();
			candidate.refreshed(settle, &only).unwrap()
		};
		// Nothing has been reported yet, so nothing is settled.
		fixture.write("etc/a.nix", "mine");
		for settle in [Settle::Staged, Settle::Original] {
			let fresh = &mut fixture.stage().unwrap();
			fs::write(fresh.source().join("a.nix"), "staged").unwrap();
			fixture.write("etc/a.nix", "mine too");
			let refreshed = refresh(fresh, settle, &[]);
			assert_eq!(refreshed.conflicts, ["a.nix"]);
			assert!(refreshed.kept.is_empty());
			fixture.write("etc/a.nix", "mine");
		}
		assert_eq!(
			refresh(&mut candidate, Settle::Report, &[]).conflicts,
			["a.nix"]
		);
		// Another file, and the reported one again.
		fixture.write("etc/b.nix", "mine");
		let refreshed = refresh(&mut candidate, Settle::Staged, &[]);
		assert_eq!(refreshed.conflicts, ["b.nix"]);
		assert_eq!(contents(&refreshed.kept), [("a.nix", "mine".to_owned())]);
		fixture.write("etc/b.nix", "mine again");
		assert_eq!(
			refresh(&mut candidate, Settle::Original, &[]).conflicts,
			["b.nix"]
		);

		// Only the named ones; here a directory has become a file, too.
		fs::remove_dir_all(fixture.path("etc/dir")).unwrap();
		fixture.write("etc/dir", "mine");
		let conflicts = ["b.nix", "dir", "dir/c.nix"];
		assert_eq!(
			refresh(&mut candidate, Settle::Report, &[]).conflicts,
			conflicts
		);
		let refreshed = refresh(&mut candidate, Settle::Original, &["b.nix"]);
		assert_eq!(refreshed.conflicts, ["dir", "dir/c.nix"]);
		assert_eq!(contents(&refreshed.kept), [("b.nix", "staged".to_owned())]);
		let refreshed = refresh(&mut candidate, Settle::Original, &[]);
		assert!(refreshed.conflicts.is_empty());
		assert_eq!(
			contents(&refreshed.kept),
			[("dir/c.nix", "staged".to_owned())]
		);
		let staged = |name: &str| fs::read_to_string(candidate.source().join(name)).unwrap();
		assert_eq!(staged("dir"), "mine");
		assert_eq!(staged("b.nix"), "mine again");
		assert_eq!(staged("a.nix"), "staged");
		candidate.publish_all().unwrap();
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "staged");
		assert_eq!(fixture.read("etc/dir").unwrap(), "mine");
	}

	#[test]
	fn a_file_git_ignores_is_not_replaced() {
		let fixture = Fixture::new(true, &[]);
		fixture.write("etc/.git/info/exclude", "secret.nix\n");
		fixture.write("etc/secret.nix", "mine");
		let candidate = fixture.stage().unwrap();
		fs::write(candidate.source().join("secret.nix"), "staged").unwrap();
		let e = candidate.publish_all().err().unwrap();
		assert_eq!(
			(e.code, e.files.as_slice()),
			(codes::PUBLISH, &["secret.nix".to_owned()][..])
		);
		assert!(e.message.contains("Git ignores them"), "{}", e.message);
		assert_eq!(fixture.read("etc/secret.nix").unwrap(), "mine");
	}

	/// Everything in the copy, and the versions in `kept`, by text.
	fn everywhere(candidate: &Candidate, kept: &[Kept]) -> Vec<String> {
		let source = candidate.source();
		walk(&source)
			.unwrap()
			.into_iter()
			.map(|name| source.join(name))
			.filter(|path| path.symlink_metadata().unwrap().is_file())
			.chain(kept.iter().map(|kept| kept.file.clone()))
			.filter_map(|path| read_any(&path))
			.collect()
	}

	/// Expect that `kept` is all there is in the `kept` directory.
	fn all_are_named(fixture: &Fixture, kept: &[Kept], what: &str) {
		let dir = fixture.path("candidates/kept");
		for name in walk(&dir).unwrap_or_default() {
			let path = dir.join(&name);
			assert!(
				path.is_dir()
					|| name.contains("/untold-")
					|| kept.iter().any(|kept| kept.file == path),
				"{what}: {name} is not named in {kept:?}"
			);
		}
	}

	#[test]
	fn a_file_that_the_copy_ignores_is_not_removed() {
		let fixture = Fixture::new(true, &[]);
		fixture.write("etc/notes.txt", "precious");
		let mut candidate = fixture.stage().unwrap();
		fs::write(candidate.source().join(".gitignore"), "notes.txt\n").unwrap();
		let changes: Vec<String> = candidate
			.changes()
			.unwrap()
			.into_iter()
			.map(|change| change.path)
			.collect();
		assert_eq!(changes, [".gitignore"]);
		let publish = candidate.publish_all().unwrap();
		assert_eq!(fixture.read("etc/notes.txt").unwrap(), "precious");
		// The original ignores it as well now, and is still as it was staged.
		let staged = candidate.manifest(&candidate.source(), true).unwrap();
		let root = fixture.path("etc");
		let names = candidate.names(&root).unwrap();
		assert!(!names.contains(&"notes.txt".to_owned()));
		let now = candidate.entries(&root, &names, &BTreeMap::new(), &staged);
		assert_eq!(file_changes(&staged, &now.unwrap()), []);
		assert!(publish.restore().is_clean());

		// The same in the other direction.
		fixture.write("etc/.gitignore", "notes.txt\n");
		assert!(
			candidate
				.refreshed(Settle::Report, &[])
				.unwrap()
				.conflicts
				.is_empty()
		);
		assert!(candidate.source().join("notes.txt").exists());

		// One that is really gone is removed.
		fs::remove_file(candidate.source().join("notes.txt")).unwrap();
		candidate.publish_all().unwrap();
		assert_eq!(fixture.read("etc/notes.txt"), None);
	}

	#[test]
	fn a_staged_file_that_cannot_be_read_is_not_taken_for_a_removed_one() {
		for name in ["a.nix", "dir/b.nix", "new.nix", "dir"] {
			let fixture = Fixture::new(false, &[("etc/a.nix", "old"), ("etc/dir/b.nix", "old")]);
			let candidate = fixture.stage().unwrap();
			let before = fixture.tree();
			let path = candidate.source().join(name);
			if name == "new.nix" {
				fs::write(&path, "new").unwrap();
			}
			fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
			let e = candidate.publish_all().err().unwrap();
			fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
			let named = if name == "dir" { "dir/b.nix" } else { name };
			assert_eq!(
				(e.code, e.files.as_slice()),
				(codes::PUBLISH, &[named.to_owned()][..])
			);
			assert!(e.message.contains("cannot be read"), "{}", e.message);
			assert_eq!(fixture.tree(), before);
		}
	}

	#[test]
	fn a_refresh_reports_what_is_really_in_the_copy() {
		// A file that Git ignores, a new one and an edit that cannot be read,
		// and ignored files where the original gets a file or a directory.
		for (staged, original, private) in [
			("local.nix", "local.nix", false),
			("new.nix", "new.nix", true),
			("a.nix", "a.nix", true),
			("ignored/c.nix", "ignored", false),
			("ignored", "ignored/c.nix", false),
		] {
			for settle in [Settle::Original, Settle::Staged] {
				let what = format!("{staged}, {original}, {settle:?}");
				let ignored = ("etc/.gitignore", "local.nix\nignored\n");
				let fixture = Fixture::new(true, &[("etc/a.nix", "old"), ignored]);
				let mut candidate = fixture.stage().unwrap();
				let path = candidate.source().join(staged);
				fs::create_dir_all(path.parent().unwrap()).unwrap();
				fs::write(&path, "staged").unwrap();
				if private {
					fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
				}
				fixture.write(&format!("etc/{original}"), "mine");
				run(super::git(&fixture.path("etc")).args(["add", "--force", original])).unwrap();

				let reported = candidate.refreshed(Settle::Report, &[]).unwrap();
				assert_eq!(reported.conflicts, [original], "{what}");
				assert!(reported.kept.is_empty(), "{what}");
				assert_eq!(read_any(&path).as_deref(), Some("staged"), "{what}");
				if private {
					fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
					// That is the only thing which is not as it was reported.
					candidate.refreshed(Settle::Report, &[]).unwrap();
				}

				let settled = candidate.refreshed(settle, &[]).unwrap();
				assert!(
					settled.conflicts.is_empty(),
					"{what}: {:?}",
					settled.conflicts
				);
				let (name, given_up) = if settle == Settle::Original {
					(staged, "staged")
				} else {
					(original, "mine")
				};
				let texts: Vec<_> = settled
					.kept
					.iter()
					.map(|kept| (kept.path.as_str(), read_any(&kept.file).unwrap()))
					.collect();
				assert_eq!(texts, [(name, given_up.to_owned())], "{what}");
				if settle == Settle::Original {
					let there = fs::read_to_string(candidate.source().join(original));
					assert_eq!(there.unwrap(), "mine", "{what}");
				}
				assert_eq!(fixture.read(&format!("etc/{original}")).unwrap(), "mine");
			}
		}
	}

	/// A candidate where the original has replaced, removed and added a file,
	/// and with `both` the copy has changed the first two.
	fn to_be_refreshed(both: bool) -> (Fixture, Candidate) {
		let fixture = Fixture::new(false, &[("etc/a.nix", "old"), ("etc/gone.nix", "old")]);
		let mut candidate = fixture.stage().unwrap();
		if both {
			for name in ["a.nix", "gone.nix"] {
				fs::write(candidate.source().join(name), "staged").unwrap();
			}
		}
		fixture.write("etc/a.nix", "mine");
		fixture.write("etc/new.nix", "mine");
		fs::remove_file(fixture.path("etc/gone.nix")).unwrap();
		if both {
			let reported = candidate.refreshed(Settle::Report, &[]).unwrap();
			assert_eq!(reported.conflicts, ["a.nix", "gone.nix"]);
			fs::remove_file(candidate.source().join("new.nix")).unwrap();
			candidate.record.base.remove("new.nix");
			candidate.save().unwrap();
		}
		(fixture, candidate)
	}

	#[test]
	fn an_edit_of_the_copy_at_any_moment_of_a_refresh_is_kept() {
		for (both, private) in [(false, false), (false, true), (true, false), (true, true)] {
			for file in ["source/a.nix", "source/gone.nix", "source/new.nix"] {
				let mut moments = 0;
				for after in 0.. {
					let what = format!("{file}, both {both}, private {private}, moment {after}");
					let (fixture, mut candidate) = to_be_refreshed(both);
					RACE.take();
					if both && !file.ends_with("new.nix") {
						RACE.with_borrow_mut(|race| race.versions.push("staged".to_owned()));
					}
					race(&[Edit {
						file,
						after,
						text: "one",
						private,
					}]);
					let settle = if both {
						Settle::Original
					} else {
						Settle::Report
					};
					let refreshed = candidate.refreshed(settle, &[]).unwrap();
					if !raced() {
						race(&[]);
						break;
					}
					moments += 1;
					all_are_named(&fixture, &refreshed.kept, &what);
					let found = everywhere(&candidate, &refreshed.kept);
					RACE.with_borrow(|race| {
						for version in &race.versions {
							assert!(
								found.contains(version),
								"{what}: {version} is lost: {found:?}"
							);
						}
					});
					// It is a conflict, was put aside, or was made afterwards.
					let name = file.strip_prefix("source/").unwrap();
					let in_place =
						read_any(&candidate.source().join(name)).as_deref() == Some("one");
					assert!(
						in_place || refreshed.kept.iter().any(|kept| kept.path == name),
						"{what}"
					);
					if after == 0 {
						assert_eq!(refreshed.conflicts, [name], "{what}");
					}
				}
				assert!(moments > 1, "{file}: {moments}");
			}
		}
	}

	#[test]
	fn a_refresh_that_is_killed_is_named_by_the_next_command() {
		for stop in 0.. {
			let (fixture, mut candidate) = to_be_refreshed(true);
			RACE.take();
			// With an edit in the last moment before the replacement.
			race(&[Edit {
				file: "source/a.nix",
				after: 1,
				text: "one",
				private: false,
			}]);
			STOP.set(Some((stop, true)));
			let ran = catch_unwind(AssertUnwindSafe(|| {
				candidate.refreshed(Settle::Original, &[])
			}));
			let ended = STOP.take().is_some();
			let left = if raced() { "one" } else { "staged" };
			race(&[]);
			let what = format!("step {stop}");
			let mut kept = match ran {
				Ok(refreshed) => refreshed.unwrap().kept,
				Err(_) => Vec::new(),
			};
			let mut candidate = Candidates::at(fixture.path("candidates"))
				.get(candidate.id())
				.unwrap();
			candidate.refresh(Settle::Original, &[]).unwrap();
			let again = std::mem::take(&mut candidate.kept);
			kept.extend(again.clone());
			all_are_named(&fixture, &kept, &what);
			let found = everywhere(&candidate, &kept);
			assert!(found.iter().any(|text| text == left), "{what}: {found:?}");
			assert!(!found.iter().any(String::is_empty), "{what}");

			// Once they are named, that is over.
			aside::told(&fixture.path("candidates"), &kept);
			assert!(recovered(&mut candidate).is_empty(), "{what}");
			if ended {
				assert!(stop > 3);
				break;
			}
		}
	}

	#[test]
	fn a_candidate_is_discarded_under_the_lock() {
		let (_fixture, mut candidate) = changed_once_each();
		RACE.take();
		thread_local! {
			static REFUSED: Cell<bool> = const { Cell::new(false) };
		}
		// Whoever publishes it at that moment would lose the backups.
		RACE.with_borrow_mut(|race| {
			race.check = Some(|dir| {
				let candidates = Candidates::at(dir.parent().unwrap().to_owned());
				let id = dir.file_name().unwrap().to_str().unwrap();
				let mut other = candidates.get(id).unwrap();
				let e = other.with_lock(|_| Ok(())).unwrap_err();
				assert!(e.message.contains("another candidate"), "{}", e.message);
				REFUSED.set(true);
			});
		});
		let mut stale = Candidates::at(candidate.dir.parent().unwrap().to_owned())
			.get(candidate.id())
			.unwrap();
		candidate.discard().unwrap();
		RACE.take();
		assert!(REFUSED.get() && !candidate.dir.exists());
		let e = stale.with_lock(Candidate::recover).unwrap_err();
		assert!(e.message.contains("was discarded"), "{}", e.message);
	}

	#[test]
	fn only_an_edit_is_called_one() {
		let (fixture, mut candidate) = changed_once_each();
		let staged = candidate.manifest(&candidate.source(), true).unwrap();
		let publish = candidate
			.begin(&candidate.changes().unwrap(), &staged)
			.unwrap();
		let mut files = publish.journal.files.iter();
		let file = files.find(|file| file.path == "a.nix").unwrap();
		// Killed after the exchange.
		fs::write(publish.swap(file), "new").unwrap();
		rename_with(
			&publish.swap(file),
			&publish.target(file),
			libc::RENAME_EXCHANGE,
		)
		.unwrap()
		.unwrap();
		let etc = fixture.path("etc");
		fs::set_permissions(&etc, fs::Permissions::from_mode(0o500)).unwrap();
		let e = candidate.with_lock(Candidate::recover).unwrap_err();
		fs::set_permissions(&etc, fs::Permissions::from_mode(0o700)).unwrap();
		assert_eq!(e.files, ["a.nix"]);
		assert_eq!(e.message.matches("a.nix (").count(), 1, "{}", e.message);
		assert!(!e.message.contains("an edit"), "{}", e.message);
		assert!(
			e.message.contains("the original is also in"),
			"{}",
			e.message
		);
		candidate.with_lock(Candidate::recover).unwrap();
		assert_eq!(fixture.read("etc/a.nix").unwrap(), "old");
	}

	#[test]
	fn an_original_is_not_deleted_when_its_journal_was_removed() {
		for discard in [true, false] {
			let (fixture, mut candidate) = changed_once_each();
			let publish = candidate.publish_all().unwrap();
			fixture.write("etc/a.nix", "edited");
			let kept = fixture.path("candidates/kept");
			fs::create_dir_all(&kept).unwrap();
			fs::set_permissions(&kept, fs::Permissions::from_mode(0o500)).unwrap();
			let e = publish.undo(Error::new(codes::DERIVATION_MISMATCH, "it differs"));
			assert_eq!(contents(&e.kept), [("a.nix", "old".to_owned())]);
			assert!(e.help.unwrap().contains("first copy the versions"));
			// The user does the last thing the message says, and only that.
			fs::remove_file(candidate.dir.join(JOURNAL)).unwrap();
			let e = candidate.discard().unwrap_err();
			assert!(e.message.contains("candidates/kept"), "{}", e.message);
			assert!(candidate.dir.join(BACKUP).exists());
			fs::set_permissions(&kept, fs::Permissions::from_mode(0o700)).unwrap();
			let named = if discard {
				candidate.discard().unwrap();
				assert!(!candidate.dir.exists());
				std::mem::take(&mut candidate.kept)
			} else {
				let named = recovered(&mut candidate);
				assert!(!candidate.dir.join(BACKUP).exists());
				named
			};
			assert_eq!(contents(&named), [("a.nix", "old".to_owned())]);
		}
	}

	#[test]
	fn a_published_file_that_cannot_be_read_is_restored_later() {
		for name in ["etc/a.nix", "etc/new.nix", "out/mod.nix"] {
			let (fixture, mut candidate) = changed_once_each();
			let publish = candidate.publish_all().unwrap();
			let path = fixture.path(name);
			fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
			let e = publish.undo(Error::new(codes::SOURCE_CHANGED, "it was edited"));
			let short = name.rsplit('/').next().unwrap();
			assert_eq!(
				(e.code, e.files.as_slice()),
				(codes::PUBLISH, &[short.to_owned()][..])
			);
			assert!(e.message.contains("it cannot be read"), "{}", e.message);
			assert!(candidate.dir.join(JOURNAL).exists());
			fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
			candidate.with_lock(Candidate::recover).unwrap();
			let old = (short != "new.nix").then(|| "old".to_owned());
			assert_eq!(fixture.read(name), old);
		}
	}

	#[test]
	fn a_build_that_ends_after_a_publish_does_not_undo_its_record() {
		let fixture = Fixture::new(false, &[("etc/a.nix", "old")]);
		let mut building = fixture.stage().unwrap();
		fs::write(building.source().join("a.nix"), "new").unwrap();
		let mut other = Candidates::at(fixture.path("candidates"))
			.get(building.id())
			.unwrap();
		let before = building.manifest(&building.source(), true).unwrap();
		other.publish_all().unwrap().end().unwrap();
		other.record.base = other.manifest(&fixture.path("etc"), false).unwrap();
		other.record.published = true;
		other.save().unwrap();

		let result = Some(("/nix/store/x.drv", Path::new("/nix/store/x")));
		let finish = |candidate: &mut Candidate, published| {
			candidate
				.locked(true, |candidate| {
					candidate.finish_build(None, &before, published, result)
				})
				.map(|()| candidate.record.published)
		};
		assert!(finish(&mut building, false).unwrap());
		assert!(building.conflicts().unwrap().is_empty());
		assert_eq!(building.record.built.len(), 1);
		// One that began after the publish is for publishing again.
		assert!(!finish(&mut building, true).unwrap());
	}

	#[test]
	fn a_link_that_was_replaced_during_the_publish_of_its_file_is_named() {
		for removed in [false, true] {
			let (fixture, candidate) = changed_once_each();
			let publish = candidate.publish_all().unwrap();
			let link = fixture.path("etc/mod.nix");
			fs::remove_file(&link).unwrap();
			if !removed {
				fixture.write("etc/mod.nix", "mine");
			}
			let e = publish.undo(Error::new(codes::EVALUATION, "it does not evaluate"));
			assert_eq!(e.files, ["mod.nix"]);
			assert!(e.message.contains("edits that were made"), "{}", e.message);
			assert_eq!(fixture.read("out/mod.nix").unwrap(), "old");
			assert_eq!(fixture.read("etc/mod.nix").is_some(), !removed);
		}
	}

	#[test]
	fn commits_in_the_copy_are_kept() {
		let fixture = Fixture::new(true, &[]);
		let flake = format!("path:{}", fixture.path("etc").display());
		let mut candidate = Candidates::at(fixture.path("candidates"))
			.stage(&SourceChoice::Flake(flake), None, None)
			.unwrap();
		candidate.copy_vcs().unwrap();
		assert!(candidate.kept.is_empty());
		// A stash is the only place where this version is.
		let source = candidate.source();
		fs::write(source.join("flake.nix"), "stashed").unwrap();
		let git = |dir: &Path, args: &[&str]| {
			let user = ["-c", "user.name=Test", "-c", "user.email=test@localhost"];
			String::from_utf8(run(super::git(dir).args(user).args(args)).unwrap()).unwrap()
		};
		git(&source, &["stash", "--quiet"]);
		candidate.copy_vcs().unwrap();
		let [kept] = &candidate.kept[..] else {
			panic!("{:?}", candidate.kept);
		};
		assert_eq!(kept.path, ".git");
		let shown = git(
			kept.file.parent().unwrap(),
			&["show", "stash@{0}:flake.nix"],
		);
		assert_eq!(shown, "stashed");
		assert!(source.join(".git").is_dir());

		// So is the index, and the reflog, of others.
		candidate.kept.clear();
		fs::write(source.join("flake.nix"), "indexed").unwrap();
		git(&source, &["add", "flake.nix"]);
		candidate.copy_vcs().unwrap();
		let indexed = candidate.kept.pop().unwrap();
		let shown = git(indexed.file.parent().unwrap(), &["show", ":flake.nix"]);
		assert_eq!(shown, "indexed");
		git(
			&source,
			&["commit", "--quiet", "--all", "--message", "mine"],
		);
		git(&source, &["reset", "--quiet", "--hard", "HEAD~"]);
		candidate.copy_vcs().unwrap();
		let reset = candidate.kept.pop().unwrap();
		let shown = git(
			reset.file.parent().unwrap(),
			&["show", "HEAD@{1}:flake.nix"],
		);
		assert_eq!(shown, "indexed");

		// One that cannot be read can have some as well.
		candidate.kept.clear();
		fs::write(source.join(".git/HEAD"), "damaged").unwrap();
		candidate.copy_vcs().unwrap();
		assert_eq!(candidate.kept.len(), 1);
	}

	#[test]
	fn commits_in_the_copy_of_a_git_flake_stay_in_it() {
		let fixture = Fixture::new(true, &[("etc/a.nix", "old")]);
		let mut candidate = fixture.stage().unwrap();
		let source = candidate.source();
		let git = |args: &[&str]| {
			let user = ["-c", "user.name=Test", "-c", "user.email=test@localhost"];
			String::from_utf8(run(super::git(&source).args(user).args(args)).unwrap()).unwrap()
		};
		fs::write(source.join("a.nix"), "stashed").unwrap();
		git(&["stash", "--quiet"]);
		fs::write(source.join("a.nix"), "committed").unwrap();
		git(&["commit", "--quiet", "--all", "--message", "mine"]);
		let commit = git(&["rev-parse", "HEAD"]);
		fs::write(source.join("a.nix"), "later").unwrap();
		fixture.write("etc/new.nix", "mine");
		let refreshed = candidate.refreshed(Settle::Report, &[]).unwrap();
		assert!(refreshed.conflicts.is_empty() && refreshed.kept.is_empty());
		// The branch is at the original's commit again.
		assert_ne!(git(&["rev-parse", "HEAD"]), commit);
		assert_eq!(git(&["show", "HEAD@{1}:a.nix"]), "committed");
		assert_eq!(git(&["show", "stash@{0}:a.nix"]), "stashed");
		assert_eq!(fs::read_to_string(source.join("a.nix")).unwrap(), "later");
	}
}
