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

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use noxi_events::{Diagnostic, Styling, Tone, codes};
use noxi_store::lock::{LockType, lock_file, open_lock_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::engine::{self, Overrides};
use crate::rebuild::{self, BuildRequest, Display, SourceChoice};
use crate::snapshot::{SourceKind, Status};

pub const USAGE: &str = "usage: noxi system candidate new [--flake PATH[#HOST] | --file PATH [--attr ATTR] [--nixos-config PATH]] [--json]
       noxi system candidate build CANDIDATE [--attr ATTR] [--json] [--events] [--print-build-logs]
       noxi system candidate publish CANDIDATE [--json] [--events]
       noxi system candidate refresh CANDIDATE [--keep-staged | --keep-original] [--json]
       noxi system candidate show|discard CANDIDATE [--json]
       noxi system candidate list [--json]";

/// Environment variable naming the directory candidates are kept in.
pub const DIR_ENV: &str = "NOXI_CANDIDATE_DIR";
const RECORD: &str = "candidate.json";
const JOURNAL: &str = "publish.json";
const SOURCE: &str = "source";
const VERSION: u32 = 1;

// Errors.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
	pub code: &'static str,
	pub message: String,
	/// Files the message is about.
	pub files: Vec<String>,
	pub help: Option<String>,
}

impl Error {
	fn new(code: &'static str, message: impl Into<String>) -> Self {
		Error {
			code,
			message: message.into(),
			files: Vec::new(),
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
		self.help = Some(help.into());
		self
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

/// What is at `path`; `None` for nothing. Links in `follow` count as the
/// file they lead to.
fn entry(
	root: &Path,
	relative: &str,
	follow: &BTreeMap<String, PathBuf>,
) -> io::Result<Option<String>> {
	let path = root.join(relative);
	let mut metadata = match path.symlink_metadata() {
		Ok(metadata) => metadata,
		Err(e)
			if matches!(
				e.kind(),
				io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
			) =>
		{
			return Ok(None);
		}
		Err(e) => return Err(e),
	};
	if metadata.is_symlink() {
		if !follow.contains_key(relative) {
			let target = path.read_link()?;
			return Ok(Some(format!("l:{}", target.to_string_lossy())));
		}
		metadata = path.metadata()?;
	}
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
	Ok(Some(format!("{kind}:{}", digest(&path)?)))
}

/// Whether version control keeps its own state there.
fn is_vcs(name: &OsStr) -> bool {
	name == ".git" || name == ".jj"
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

fn git(dir: &Path) -> Command {
	let mut command = Command::new("git");
	command
		.arg("-C")
		.arg(dir)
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
	/// The original's files when they were copied.
	base: Manifest,
	/// Links out of the configuration that were copied as files, with the
	/// files they lead to.
	followed: BTreeMap<String, PathBuf>,
	/// What could not be read.
	unreadable: Vec<String>,
	/// The last builds, all of one source.
	built: Vec<Built>,
	published: bool,
}

/// One file that a publish replaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Replacement {
	path: String,
	before: Option<String>,
	after: Option<String>,
	/// Its number among the kept originals.
	backup: usize,
}

/// A publish in progress.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
	files: Vec<Replacement>,
	/// Directories that did not exist, outermost first.
	directories: Vec<String>,
	/// Files that Git is told about.
	tracked: Vec<String>,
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
fn file_changes(before: &Manifest, after: &Manifest) -> Vec<Change> {
	let files = |manifest: &Manifest| -> Manifest {
		manifest
			.iter()
			.filter(|(_, entry)| *entry != "d")
			.map(|(name, entry)| (name.clone(), entry.clone()))
			.collect()
	};
	changes(&files(before), &files(after))
}

/// A build's result link, which building in the configuration's directory
/// leaves behind and which says nothing about the configuration.
fn is_result(manifest: &Manifest, name: &str) -> bool {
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

/// Put the file or link at `from` at `to` in one step. The owner stays that
/// of the file it replaces, or of the directory.
fn replace(from: &Path, to: &Path) -> io::Result<()> {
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
	let metadata = from.symlink_metadata()?;
	if metadata.is_symlink() {
		let temporary = tempfile::Builder::new()
			.prefix(".noxi-")
			.make_in(dir, |path| symlink(from.read_link()?, path))?;
		own(temporary.path())?;
		temporary.persist(to).map_err(|e| e.error)?;
	} else {
		let mut temporary = tempfile::Builder::new().prefix(".noxi-").tempfile_in(dir)?;
		io::copy(&mut File::open(from)?, &mut temporary)?;
		own(temporary.path())?;
		// A file that is replaced keeps its mode but for what the content
		// says about it: whether it can be executed.
		let mode = metadata.permissions().mode();
		let mode = match to.symlink_metadata() {
			Ok(old) if old.is_file() => {
				let old = old.permissions().mode();
				match (mode & 0o111 != 0, old & 0o111 != 0) {
					(true, false) => old | (old & 0o444) >> 2,
					(false, true) => old & !0o111,
					_ => old,
				}
			}
			_ => mode,
		};
		temporary
			.as_file()
			.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
		if let Ok(modified) = metadata.modified() {
			temporary.as_file().set_modified(modified)?;
		}
		temporary.as_file().sync_all()?;
		temporary.persist(to).map_err(|e| e.error)?;
	}
	sync_dir(dir);
	Ok(())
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
		let record: Record = serde_json::from_slice(&bytes)
			.map_err(|e| Error::unusable(format!("the record of candidate '{id}': {e}")))?;
		if record.version != VERSION {
			return Err(Error::unusable(format!(
				"candidate '{id}' was written by another version of noxi"
			)));
		}
		Ok(Candidate { dir, record })
	}

	pub fn list(&self) -> Result<Vec<Candidate>> {
		let mut ids: Vec<String> = match fs::read_dir(&self.dir) {
			Ok(entries) => entries
				.filter_map(|entry| entry.ok()?.file_name().into_string().ok())
				.filter(|name| self.dir.join(name).join(RECORD).is_file())
				.collect(),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
			Err(e) => return Err(during("read", &self.dir)(e)),
		};
		ids.sort();
		ids.iter().map(|id| self.get(id)).collect()
	}

	/// Copy the configuration `choice` names.
	pub fn stage(
		&self,
		choice: &SourceChoice,
		nixos_config: Option<&Path>,
		hostname: Option<&str>,
	) -> Result<Candidate> {
		let unresolved = |message| Error::new(codes::RESOLVE_SOURCE, message);
		let resolved = rebuild::resolve(choice, hostname).map_err(unresolved)?;
		let suffix = format!(".{}", rebuild::TOPLEVEL);
		let base = resolved.attribute.strip_suffix(&suffix);
		let (root, layout, entry, config, attribute);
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
				let plain = resolved.source.starts_with("path:");
				let repository = (!plain)
					.then(|| dir.ancestors().find(|dir| dir.join(".git").exists()))
					.flatten();
				(root, layout) = match repository {
					Some(root) => (root.to_owned(), Layout::GitFlake),
					None => (dir.clone(), Layout::Directory),
				};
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
				root = dir
					.ancestors()
					.find(|dir| dir.join(".git").exists() || dir.join(".jj").is_dir())
					.unwrap_or(&dir)
					.to_owned();
				let below = relative(&dir.join(&name), &root)?;
				(entry, config) = if lookup {
					(None, Some(below))
				} else {
					(Some(below), None)
				};
			}
		}
		if root == Path::new("/")
			|| std::env::var_os("HOME").is_some_and(|home| root == home)
				&& layout == Layout::Directory
		{
			return Err(unresolved(format!(
				"the configuration's directory is {}, which is too much to copy; keep it in a directory of its own",
				root.display()
			)));
		}

		fs::create_dir_all(&self.dir).map_err(during("create", &self.dir))?;
		// Configurations can hold secrets.
		let _ = fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700));
		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.unwrap_or_default();
		let id = format!("{:x}-{:x}", now.as_millis(), std::process::id());
		let dir = self.dir.join(&id);
		fs::create_dir(&dir).map_err(during("create", &dir))?;
		let mut candidate = Candidate {
			dir,
			record: Record {
				version: VERSION,
				id,
				created_at: now.as_secs(),
				root,
				layout,
				kind: resolved.kind.as_str().to_owned(),
				reference: resolved.source,
				attribute,
				entry,
				nixos_config: config,
				given_config: nixos_config.map(Path::to_owned),
				base: Manifest::new(),
				followed: BTreeMap::new(),
				unreadable: Vec::new(),
				built: Vec::new(),
				published: false,
			},
		};
		let copied = candidate
			.with_lock(|candidate| {
				candidate.recover()?;
				candidate.copy()
			})
			.and_then(|()| candidate.save());
		if let Err(e) = copied {
			let _ = fs::remove_dir_all(&candidate.dir);
			return Err(e);
		}
		Ok(candidate)
	}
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

impl Candidate {
	pub fn id(&self) -> &str {
		&self.record.id
	}

	/// The directory to edit: the copy of [`Candidate::root`].
	pub fn source(&self) -> PathBuf {
		self.dir.join(SOURCE)
	}

	/// The directory that was copied.
	pub fn root(&self) -> &Path {
		&self.record.root
	}

	fn save(&self) -> Result<()> {
		let path = self.dir.join(RECORD);
		write_json(&path, &self.record).map_err(during("write", &path))
	}

	/// Hold the lock of the original configuration, which one candidate at
	/// a time may replace.
	fn with_lock<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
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
		if !lock_file(&file, LockType::Write, false).map_err(during("lock", &path))? {
			return Err(Error::unusable(format!(
				"another candidate of {} is being staged or published",
				self.record.root.display()
			))
			.help("try again when it has finished"));
		}
		work(self)
	}

	/// The names to look at in the original or in the copy. A submodule is one
	/// entry, as a flake sees it.
	fn names(&self, dir: &Path) -> Result<Vec<String>> {
		match self.record.layout {
			Layout::Directory => walk(dir).map_err(during("read", dir)),
			Layout::GitFlake => {
				let output = run(git(dir).args([
					"ls-files",
					"-z",
					"--cached",
					"--others",
					"--exclude-standard",
				]))
				.map_err(|e| Error::unusable(format!("git ls-files in {}: {e}", dir.display())))?;
				let mut names = names(&output);
				names.sort();
				names.dedup();
				Ok(names)
			}
		}
	}

	fn manifest(&self, dir: &Path, staged: bool) -> Result<Manifest> {
		let mut manifest = Manifest::new();
		for name in self.names(dir)? {
			let nothing = BTreeMap::new();
			let follow = if staged {
				&nothing
			} else {
				&self.record.followed
			};
			match entry(dir, &name, follow) {
				Ok(Some(entry)) => {
					manifest.insert(name, entry);
				}
				Ok(None) => {}
				Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
				Err(e) => return Err(during("read", &dir.join(&name))(e)),
			}
		}
		Ok(manifest)
	}

	/// The files the copy changes.
	pub fn changes(&self) -> Result<Vec<Change>> {
		let staged = self.manifest(&self.source(), true)?;
		Ok(file_changes(&self.record.base, &staged))
	}

	/// The files of the original that changed since they were copied.
	pub fn conflicts(&self) -> Result<Vec<Change>> {
		let now = self.manifest(&self.record.root, false)?;
		Ok(file_changes(&self.record.base, &now)
			.into_iter()
			.filter(|change| {
				!is_result(&now, &change.path) && !is_result(&self.record.base, &change.path)
			})
			.collect())
	}

	/// Copy the original.
	fn copy(&mut self) -> Result<()> {
		let (root, source) = (self.record.root.clone(), self.source());
		fs::create_dir(&source).map_err(during("create", &source))?;
		if self.record.layout == Layout::GitFlake {
			borrow_repository(&root, &source).map_err(|e| {
				Error::unusable(format!(
					"cannot copy the repository {}: {e}",
					root.display()
				))
			})?;
		} else {
			self.copy_vcs()?;
		}
		for name in self.names(&root)? {
			self.copy_one(&name)?;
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
	/// its hash.
	fn copy_vcs(&self) -> Result<()> {
		if self.record.layout != Layout::Directory || self.record.kind != "flake" {
			return Ok(());
		}
		for name in [".git", ".jj"] {
			let (from, to) = (self.record.root.join(name), self.source().join(name));
			if let Ok(metadata) = to.symlink_metadata() {
				if metadata.is_dir() {
					fs::remove_dir_all(&to)
				} else {
					fs::remove_file(&to)
				}
				.map_err(during("replace", &to))?;
			}
			if from.symlink_metadata().is_ok() {
				copy_tree(&from, &to).map_err(during("copy", &from))?;
			}
		}
		Ok(())
	}

	/// Copy one file, link or directory of the original.
	fn copy_one(&mut self, name: &str) -> Result<()> {
		let (from, to) = (self.record.root.join(name), self.source().join(name));
		let Ok(metadata) = from.symlink_metadata() else {
			// Git still knows a file that was deleted.
			return Ok(());
		};
		if let Some(parent) = to.parent() {
			fs::create_dir_all(parent).map_err(during("create", parent))?;
		}
		if metadata.is_dir() {
			return fs::create_dir_all(&to).map_err(during("create", &to));
		}
		if metadata.is_symlink() {
			// Editing the copy must not write through a link into files
			// outside of it, so those are copied and written back.
			let target = fs::canonicalize(&from).ok().filter(|target| {
				self.record.kind == "file"
					&& target.is_file()
					&& !target.starts_with(&self.record.root)
					&& !target.starts_with("/nix/store")
			});
			let Some(target) = target else {
				return from
					.read_link()
					.and_then(|target| symlink(target, &to))
					.map_err(during("copy", &from));
			};
			self.record.followed.insert(name.to_owned(), target);
		} else if !metadata.is_file() {
			return Ok(());
		}
		match copy_file(&from, &to) {
			Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
				self.record.unreadable.push(name.to_owned());
				Ok(())
			}
			result => result.map_err(during("copy", &from)),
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
	/// stay as they are and are reported, unless `settle` says which side
	/// has what they should become.
	fn refresh(&mut self, settle: Settle) -> Result<Vec<String>> {
		self.with_lock(|candidate| {
			candidate.recover()?;
			let staged = candidate.manifest(&candidate.source(), true)?;
			let now = candidate.manifest(&candidate.record.root, false)?;
			let mut conflicts = Vec::new();
			for change in file_changes(&candidate.record.base, &now) {
				let name = change.path;
				let (base, ours, theirs) = (
					candidate.record.base.get(&name).cloned(),
					staged.get(&name).cloned(),
					now.get(&name).cloned(),
				);
				let both = ours != base && ours != theirs;
				if both && settle == Settle::Report {
					conflicts.push(name);
					continue;
				}
				if ours != theirs && (!both || settle == Settle::Original) {
					let to = candidate.source().join(&name);
					let _ = fs::remove_file(&to);
					candidate.copy_one(&name)?;
				}
				match theirs {
					Some(entry) => candidate.record.base.insert(name, entry),
					None => candidate.record.base.remove(&name),
				};
			}
			if candidate.record.layout == Layout::GitFlake {
				borrow_repository(&candidate.record.root, &candidate.source())
					.map_err(Error::unusable)?;
			}
			candidate.record.published = false;
			candidate.save()?;
			Ok(conflicts)
		})
	}

	/// Undo a publish that was interrupted, for any candidate of the same
	/// configuration.
	fn recover(&mut self) -> Result<()> {
		let Some(all) = self.dir.parent().map(|dir| Candidates::at(dir.to_owned())) else {
			return Ok(());
		};
		for other in all.list().unwrap_or_default() {
			if other.record.root == self.record.root && other.dir.join(JOURNAL).exists() {
				let kept = other.restore()?;
				if !kept.is_empty() {
					return Err(Error::new(
						codes::PUBLISH,
						"an interrupted publish was undone, except for files edited since",
					)
					.files(kept)
					.help("check these files, then run the command again"));
				}
			}
		}
		Ok(())
	}

	fn backup(&self, number: usize) -> PathBuf {
		self.dir.join("backup").join(number.to_string())
	}

	/// Where a file of the original is written.
	fn target(&self, name: &str) -> PathBuf {
		self.record
			.followed
			.get(name)
			.cloned()
			.unwrap_or_else(|| self.record.root.join(name))
	}

	/// Write the copy's changes over the original, journaled.
	fn write(&self, changed: &[Change], staged: &Manifest) -> Result<Journal> {
		let failed = |e: Error| Error {
			code: codes::PUBLISH,
			..e
		};
		let backup = self.dir.join("backup");
		let _ = fs::remove_dir_all(&backup);
		fs::create_dir(&backup).map_err(during("create", &backup))?;
		let mut journal = Journal::default();
		for (number, change) in changed.iter().enumerate() {
			let name = &change.path;
			let before = self.record.base.get(name).cloned();
			let target = self.target(name);
			if before.is_some() {
				let kept = self.backup(number);
				if target.is_symlink() {
					target
						.read_link()
						.and_then(|link| symlink(link, &kept))
						.map_err(during("keep", &target))?;
				} else {
					copy_file(&target, &kept).map_err(during("keep", &target))?;
				}
			} else {
				for dir in Path::new(name).ancestors().skip(1) {
					let dir_name = dir.to_string_lossy().into_owned();
					if !dir_name.is_empty()
						&& !self.record.root.join(dir).exists()
						&& !journal.directories.contains(&dir_name)
					{
						journal.directories.push(dir_name);
					}
				}
			}
			journal.files.push(Replacement {
				path: name.clone(),
				before,
				after: staged.get(name).cloned(),
				backup: number,
			});
		}
		journal.directories.sort();
		if self.record.layout == Layout::GitFlake {
			let known = run(git(&self.record.root).args(["ls-files", "-z", "--cached"]))
				.map_err(|e| failed(Error::unusable(format!("git ls-files: {e}"))))?;
			let known: BTreeSet<String> = names(&known).into_iter().collect();
			journal.tracked = changed
				.iter()
				.filter(|change| change.kind == "added" && !known.contains(&change.path))
				.map(|change| change.path.clone())
				.collect();
		}
		let path = self.dir.join(JOURNAL);
		write_json(&path, &journal).map_err(during("write", &path))?;
		let source = self.source();
		let written = (|| {
			for dir in &journal.directories {
				let dir = self.record.root.join(dir);
				fs::create_dir(&dir).map_err(during("create", &dir))?;
				if let Some(parent) = dir.parent().and_then(|parent| parent.metadata().ok()) {
					// SAFETY: `geteuid` has no preconditions.
					if unsafe { libc::geteuid() } == 0 {
						chown(&dir, Some(parent.uid()), Some(parent.gid()))
							.map_err(during("create", &dir))?;
					}
				}
			}
			for file in &journal.files {
				let target = self.target(&file.path);
				// An edit since the conflict check is not overwritten.
				let current = entry(&self.record.root, &file.path, &self.record.followed)
					.map_err(during("read", &target))?;
				if current != file.before {
					return Err(Error::new(
						codes::SOURCE_CHANGED,
						"the configuration was edited while it was published; the other files were restored",
					)
					.files(vec![file.path.clone()]));
				}
				if file.after.is_some() {
					replace(&source.join(&file.path), &target)
						.map_err(during("replace", &target))?;
				} else {
					fs::remove_file(&target).map_err(during("remove", &target))?;
				}
			}
			if !journal.tracked.is_empty() {
				run(git(&self.record.root)
					.args(["add", "--intent-to-add", "--"])
					.args(&journal.tracked))
				.map_err(|e| Error::unusable(format!("git add: {e}")))?;
			}
			Ok(())
		})();
		match written {
			Ok(()) => Ok(journal),
			Err(e) => {
				let kept = self.restore()?;
				if e.code == codes::SOURCE_CHANGED {
					return Err(e);
				}
				Err(failed(e).files(kept))
			}
		}
	}

	/// Put the original files back and end the journal. Returns the files
	/// that someone else edited meanwhile, which are left alone.
	fn restore(&self) -> Result<Vec<String>> {
		let path = self.dir.join(JOURNAL);
		let bytes = fs::read(&path).map_err(during("read", &path))?;
		let journal: Journal = serde_json::from_slice(&bytes).map_err(|e| {
			Error::new(
				codes::PUBLISH,
				format!("{} is damaged: {e}", path.display()),
			)
		})?;
		let mut kept = Vec::new();
		for file in &journal.files {
			let target = self.target(&file.path);
			let current = entry(&self.record.root, &file.path, &self.record.followed)
				.map_err(during("read", &target))?;
			if current == file.before {
				continue;
			}
			if current != file.after {
				kept.push(file.path.clone());
				continue;
			}
			if file.before.is_some() {
				replace(&self.backup(file.backup), &target).map_err(during("restore", &target))?;
			} else {
				fs::remove_file(&target).map_err(during("remove", &target))?;
			}
		}
		let forgotten: Vec<&String> = journal
			.tracked
			.iter()
			.filter(|name| !kept.contains(name))
			.collect();
		if !forgotten.is_empty() {
			run(git(&self.record.root)
				.args(["update-index", "--force-remove", "--"])
				.args(&forgotten))
			.map_err(|e| Error::new(codes::PUBLISH, format!("git update-index: {e}")))?;
		}
		for dir in journal.directories.iter().rev() {
			// Only when nothing else was put there.
			let _ = fs::remove_dir(self.record.root.join(dir));
		}
		fs::remove_file(&path).map_err(during("remove", &path))?;
		Ok(kept)
	}

	fn json(&self) -> Value {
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
			"reference": record.reference,
			"attribute": record.attribute,
			"source": source.to_string_lossy(),
			"entry": record.entry.as_ref().map(|entry| source.join(entry).to_string_lossy().into_owned()),
			"nixos_config": record.nixos_config.as_ref().map(|config| source.join(config).to_string_lossy().into_owned()),
			"changes": list(self.changes()),
			"conflicts": if record.published { Some(Vec::new()) } else { list(self.conflicts()) },
			"unreadable": record.unreadable,
			"built": self.is_built().unwrap_or(false),
			"derivation": self.system().map(|built| &built.derivation),
			"closure": self.system().map(|built| built.closure.to_string_lossy()),
			"builds": record.built.iter().map(|built| json!({
				"attribute": built.attribute,
				"derivation": built.derivation,
				"closure": built.closure.to_string_lossy(),
			})).collect::<Vec<_>>(),
			"published": record.published,
		})
	}

	fn write_text(&self, out: &mut dyn Write) -> io::Result<()> {
		let state = if self.record.published {
			"published"
		} else if self.is_built().unwrap_or(false) {
			"built"
		} else if !self.record.built.is_empty() {
			"edited since it was built"
		} else {
			"not built"
		};
		writeln!(out, "candidate: {}", self.record.id)?;
		writeln!(out, "of: {}", self.record.root.display())?;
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

	/// How to activate a published candidate.
	fn switch_command(&self) -> Option<String> {
		let built = self.system()?;
		let source = match self.choice(false) {
			SourceChoice::Flake(reference) => format!("--flake '{reference}'"),
			SourceChoice::File { path, attribute } => format!(
				"--file '{path}'{}",
				attribute.map_or(String::new(), |attribute| format!(" --attr '{attribute}'"))
			),
			SourceChoice::Default => return None,
		};
		Some(format!(
			"noxi system switch {source} --store-path {}",
			built.closure.display()
		))
	}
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

/// Make `to` a repository at the same commit as `from`, using its objects.
fn borrow_repository(from: &Path, to: &Path) -> std::result::Result<(), String> {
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
	let info = to.join(".git/objects/info");
	fs::create_dir_all(&info).map_err(|e| e.to_string())?;
	fs::write(info.join("alternates"), format!("{objects}\n")).map_err(|e| e.to_string())?;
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
	outcome: Outcome,
}

enum Outcome {
	Success,
	Failed(Error),
	/// The build failed and has already been reported.
	Reported,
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
	// The original, which the copy is compared with, is whole again.
	candidate.with_lock(Candidate::recover)?;
	candidate.copy_vcs()?;
	candidate.track()?;
	let source = candidate.source();
	let before = candidate.manifest(&source, true)?;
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
	let console = &mut display.console(err);
	let report = rebuild::perform(&options, console);
	let ok = report.status() == Status::Success;
	report.show(console);
	candidate
		.record
		.built
		.retain(|built| built.attribute.as_deref() != attribute);
	if let (true, Some(derivation), Some(closure)) = (ok, report.derivation(), report.closure()) {
		// Evaluation may add missing entries to the lock file; any other
		// difference is an edit, and not in what was built.
		candidate.track()?;
		let after = candidate.manifest(&source, true)?;
		let lock = Path::new(candidate.record.entry.as_deref().unwrap_or_default())
			.join("flake.lock")
			.to_string_lossy()
			.into_owned();
		let edited: Vec<String> = file_changes(&before, &after)
			.into_iter()
			.map(|change| change.path)
			.filter(|name| candidate.record.kind != "flake" || *name != lock)
			.collect();
		if !edited.is_empty() {
			candidate.save()?;
			return Err(
				Error::unusable("the staged copy was edited while it was built")
					.files(edited)
					.help("build the candidate again"),
			);
		}
		let source = manifest_digest(&after);
		candidate
			.record
			.built
			.retain(|built| built.source == source);
		candidate.record.built.push(Built {
			attribute: attribute.map(str::to_owned),
			source,
			derivation: derivation.to_owned(),
			closure: closure.to_owned(),
		});
		candidate.record.published = false;
	}
	candidate.save()?;
	Ok((report.json(), report.preview_lines(), ok))
}

/// The derivation the original configuration evaluates to.
fn evaluate_original(
	candidate: &Candidate,
	attribute: Option<&str>,
	display: Display,
	console: &mut crate::progress::Console<'_>,
) -> Result<String> {
	let resolved = rebuild::resolve(&candidate.choice(false), None)
		.map_err(|e| Error::new(codes::RESOLVE_SOURCE, e))?;
	let request = BuildRequest {
		kind: resolved.kind,
		source: resolved.source,
		attribute: attribute.map_or(resolved.attribute, str::to_owned),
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
	let (result, _) = engine::with_engine(console, capture, move |_, _| {
		engine::evaluate(&request, &overrides).map(|target| target.drv.to_absolute_path())
	})
	.map_err(|e| Error::new(codes::EVALUATION, e))?;
	result.map_err(|e| Error::new(e.code.unwrap_or(codes::EVALUATION), e.message))
}

/// Replace the original with the copy.
fn publish(candidate: &mut Candidate, display: Display, err: &mut dyn Write) -> Result<()> {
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
	let console = &mut display.console(err);
	candidate.with_lock(|candidate| {
		candidate.recover()?;
		let conflicts = candidate.conflicts()?;
		if !conflicts.is_empty() {
			return Err(Error::new(
				codes::SOURCE_CHANGED,
				format!(
					"{} was edited after the candidate was staged; nothing was written",
					candidate.root().display()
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
		console.begin(
			"publish",
			"Publishing",
			format!(
				"{} to {}",
				noxi_events::status::plural(changed.len(), "file", "files"),
				candidate.root().display()
			),
		);
		candidate.write(&changed, &staged)?;
		console.begin("evaluate", "Verifying", "the saved configuration");
		let mismatch = builds.iter().find_map(|built| match evaluate_original(
			candidate,
			built.attribute.as_deref(),
			display,
			console,
		) {
			Ok(derivation) if derivation == built.derivation => None,
			Ok(derivation) => Some(
				Error::new(
					codes::DERIVATION_MISMATCH,
					format!(
						"the saved configuration evaluates to {derivation}, but {} was built",
						built.derivation
					),
				)
				.help("the configuration depends on where it is, or on something outside it; the original files were restored"),
			),
			Err(e) => Some(Error {
				message: format!("the saved configuration cannot be confirmed: {}", e.message),
				..e
			}),
		});
		if let Some(mut error) = mismatch {
			let kept = candidate.restore()?;
			if !kept.is_empty() {
				error.message.push_str("; files edited meanwhile were not restored");
			}
			return Err(error.files(kept));
		}
		// The evaluation read the files as written, unless someone edited
		// them in between.
		let now = candidate.manifest(&candidate.record.root, false)?;
		let edited: Vec<String> = file_changes(&staged, &now)
			.into_iter()
			.filter(|change| {
				!is_result(&now, &change.path) && !is_result(&staged, &change.path)
			})
			.map(|change| change.path)
			.collect();
		let journal = candidate.dir.join(JOURNAL);
		if !edited.is_empty() {
			let kept = candidate.restore()?;
			return Err(Error::new(
				codes::SOURCE_CHANGED,
				"the configuration was edited while it was published; the other files were restored",
			)
			.files(if kept.is_empty() { edited } else { kept }));
		}
		// Without the journal, nothing undoes the publish any more: an
		// interruption before the record is saved leaves a candidate that
		// refuses to publish again, never a reverted configuration.
		fs::remove_file(&journal).map_err(during("remove", &journal))?;
		candidate.record.published = true;
		candidate.record.base = now;
		candidate.save()?;
		console.end(
			"publish",
			"Published",
			format!(
				"{}, which evaluates to {}",
				candidate.root().display(),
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

// The command line.

struct Arguments {
	command: String,
	id: Option<String>,
	source: SourceChoice,
	/// `build --attr`.
	attribute: Option<String>,
	nixos_config: Option<PathBuf>,
	settle: Settle,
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
	let mut display = Display::default();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.ok_or_else(|| format!("flag '{arg}' requires an argument"))
		};
		match arg.as_str() {
			"--json" => json = true,
			"--keep-staged" if command == "refresh" => settle = Settle::Staged,
			"--keep-original" if command == "refresh" => settle = Settle::Original,
			"--events" if runs => display.format = crate::progress::Format::Json,
			"--print-build-logs" | "-L" if command == "build" => display.build_logs = true,
			"--flake" if new => flake = Some(value()?),
			"--file" | "-f" if new => file = Some(value()?),
			"--attr" | "-A" if new || command == "build" => attribute = Some(value()?),
			"--nixos-config" if new => nixos_config = Some(PathBuf::from(value()?)),
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			_ if new || command == "list" || id.is_some() => {
				return Err(format!("unexpected argument '{arg}'"));
			}
			_ => id = Some(arg),
		}
	}
	if !new && command != "list" && id.is_none() {
		return Err(format!("'{command}' needs a candidate"));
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
		json,
		display,
	})
}

fn perform(args: &Arguments, err: &mut dyn Write) -> Result<Done> {
	let candidates = Candidates::open()?;
	let done = |candidate| Done {
		candidate: Some(candidate),
		report: None,
		summary: Vec::new(),
		outcome: Outcome::Success,
	};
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
			Ok(Done {
				candidate: Some(candidate),
				report,
				summary,
				outcome,
			})
		}
		"publish" => {
			let outcome = match publish(&mut candidate, args.display, err) {
				Ok(()) => Outcome::Success,
				Err(e) => Outcome::Failed(e),
			};
			Ok(Done {
				candidate: Some(candidate),
				report: None,
				summary: Vec::new(),
				outcome,
			})
		}
		"refresh" => {
			let conflicts = candidate.refresh(args.settle)?;
			let outcome = if conflicts.is_empty() {
				Outcome::Success
			} else {
				Outcome::Failed(
					Error::new(
						codes::SOURCE_CHANGED,
						"both the staged copy and the configuration changed these files",
					)
					.files(conflicts)
					.help(
						"refresh with --keep-original to use the configuration's version of these files, or with --keep-staged to keep the staged one",
					),
				)
			};
			Ok(Done {
				candidate: Some(candidate),
				report: None,
				summary: Vec::new(),
				outcome,
			})
		}
		"discard" => {
			candidate.with_lock(Candidate::recover)?;
			fs::remove_dir_all(&candidate.dir).map_err(during("remove", &candidate.dir))?;
			Ok(Done {
				candidate: None,
				report: None,
				summary: Vec::new(),
				outcome: Outcome::Success,
			})
		}
		_ => Ok(done(candidate)),
	}
}

fn error_json(error: &Error) -> Value {
	json!({
		"status": "failed",
		"code": error.code,
		"message": error.message,
		"files": error.files,
		"help": error.help,
	})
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
	let done = perform(&args, err).unwrap_or_else(|e| Done {
		candidate: None,
		report: None,
		summary: Vec::new(),
		outcome: Outcome::Failed(e),
	});
	let mut failed = true;
	let outcome = match &done.outcome {
		Outcome::Success => {
			failed = false;
			json!({ "status": "success" })
		}
		Outcome::Reported => done
			.report
			.as_ref()
			.map_or(Value::Null, |report| report["outcome"].clone()),
		Outcome::Failed(error) => {
			report_error(error, &args, err);
			error_json(error)
		}
	};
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
	} else if let Some(candidate) = &done.candidate {
		let summary = |out: &mut dyn Write| {
			done.summary
				.iter()
				.try_for_each(|line| writeln!(out, "{line}"))
		};
		candidate
			.write_text(out)
			.and_then(|()| summary(out))
			.and_then(|()| match candidate.switch_command() {
				Some(command) if candidate.record.published => {
					writeln!(out, "activate: {command}")
				}
				_ => Ok(()),
			})
	} else {
		Ok(())
	};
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
	let listed = Candidates::open().and_then(|candidates| candidates.list());
	let written = match listed {
		Ok(candidates) if args.json => {
			let list: Vec<Value> = candidates.iter().map(Candidate::json).collect();
			writeln!(out, "{}", json!({ "candidates": list }))
		}
		Ok(candidates) => candidates
			.iter()
			.try_for_each(|candidate| candidate.write_text(out)),
		Err(e) => {
			let diagnostic = Diagnostic::error(Some(e.code), e.message);
			let _ = write!(err, "{}", diagnostic.render(&Styling::default()));
			return ExitCode::FAILURE;
		}
	};
	if written.is_ok() {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_interrupted_publish_is_undone_before_anything_else() {
		let dir = tempfile::tempdir().unwrap();
		let root = fs::canonicalize(dir.path()).unwrap().join("etc");
		fs::create_dir(&root).unwrap();
		let read = |name: &str| fs::read_to_string(root.join(name)).ok();
		for name in ["default.nix", "a.nix", "b.nix"] {
			fs::write(root.join(name), "old").unwrap();
		}
		let candidates = Candidates::at(dir.path().join("candidates"));
		let choice = SourceChoice::File {
			path: root.join("default.nix").to_string_lossy().into_owned(),
			attribute: None,
		};
		let interrupted = candidates.stage(&choice, None, None).unwrap();
		let source = interrupted.source();
		for name in ["default.nix", "a.nix"] {
			fs::write(source.join(name), "new").unwrap();
		}
		fs::remove_file(source.join("b.nix")).unwrap();
		fs::create_dir_all(source.join("more/below")).unwrap();
		fs::write(source.join("more/below/c.nix"), "new").unwrap();
		let staged = interrupted.manifest(&source, true).unwrap();
		interrupted
			.write(&interrupted.changes().unwrap(), &staged)
			.unwrap();
		assert_eq!(read("b.nix"), None);
		assert_eq!(read("more/below/c.nix").as_deref(), Some("new"));

		// The process ends here. Someone edits one of the written files, and
		// then the next candidate is staged.
		fs::write(root.join("a.nix"), "edited").unwrap();
		let e = candidates.stage(&choice, None, None).unwrap_err();
		assert_eq!(
			(e.code, e.files),
			(codes::PUBLISH, vec!["a.nix".to_owned()])
		);
		assert_eq!(read("default.nix").as_deref(), Some("old"));
		assert_eq!(read("a.nix").as_deref(), Some("edited"));
		assert_eq!(read("b.nix").as_deref(), Some("old"));
		assert!(!root.join("more").exists());

		// It was reported once; the edit is now the configuration.
		let next = candidates.stage(&choice, None, None).unwrap();
		assert_eq!(
			fs::read_to_string(next.source().join("a.nix")).unwrap(),
			"edited"
		);
	}

	#[test]
	fn an_edit_made_after_the_conflict_check_is_not_overwritten() {
		let dir = tempfile::tempdir().unwrap();
		let root = fs::canonicalize(dir.path()).unwrap().join("etc");
		fs::create_dir(&root).unwrap();
		let read = |name: &str| fs::read_to_string(root.join(name)).unwrap();
		for name in ["default.nix", "a.nix"] {
			fs::write(root.join(name), "old").unwrap();
		}
		let candidates = Candidates::at(dir.path().join("candidates"));
		let choice = SourceChoice::File {
			path: root.join("default.nix").to_string_lossy().into_owned(),
			attribute: None,
		};
		let candidate = candidates.stage(&choice, None, None).unwrap();
		let source = candidate.source();
		for name in ["default.nix", "a.nix"] {
			fs::write(source.join(name), "new").unwrap();
		}
		let staged = candidate.manifest(&source, true).unwrap();
		let changed = candidate.changes().unwrap();
		assert!(candidate.conflicts().unwrap().is_empty());

		// An editor saves the second file after the check: `a.nix` is
		// replaced first, then `default.nix` is found edited.
		fs::write(root.join("default.nix"), "mine").unwrap();
		let e = candidate.write(&changed, &staged).unwrap_err();
		assert_eq!(
			(e.code, e.files),
			(codes::SOURCE_CHANGED, vec!["default.nix".to_owned()])
		);
		assert_eq!(read("default.nix"), "mine");
		assert_eq!(read("a.nix"), "old");
		assert!(!candidate.dir.join(JOURNAL).exists());
	}
}
