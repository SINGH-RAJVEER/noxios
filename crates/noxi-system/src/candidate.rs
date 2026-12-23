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
       noxi system candidate refresh CANDIDATE [--keep-staged | --keep-original] [--json] [FILE...]
       noxi system candidate show|discard CANDIDATE [--json]
       noxi system candidate list [--json]";

/// Environment variable naming the directory candidates are kept in.
pub const DIR_ENV: &str = "NOXI_CANDIDATE_DIR";
const RECORD: &str = "candidate.json";
const JOURNAL: &str = "publish.json";
const SOURCE: &str = "source";
const BACKUP: &str = "backup";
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
	pub help: Option<String>,
}

impl Error {
	fn new(code: &'static str, message: impl Into<String>) -> Self {
		Error {
			code,
			message: message.into(),
			files: Vec::new(),
			kept: Vec::new(),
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
	/// Links to somewhere in the configuration by its absolute path, which
	/// lead to the same place in the copy instead.
	#[serde(default)]
	relinked: BTreeMap<String, Relinked>,
	/// Files that both sides changed, as they were when that was reported.
	#[serde(default)]
	conflicts: BTreeMap<String, Conflict>,
	/// The last builds, all of one source.
	built: Vec<Built>,
	published: bool,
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
	/// The original's permissions.
	#[serde(default)]
	mode: Option<u32>,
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

/// `renameat2`: with `RENAME_EXCHANGE` both paths trade places, and with
/// `RENAME_NOREPLACE` nothing may be at `to`. `None` when the file system
/// cannot do that.
fn rename_with(from: &Path, to: &Path, flags: libc::c_uint) -> io::Result<Option<()>> {
	let path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
	let (from, to) = (path(from)?, path(to)?);
	// SAFETY: both are NUL-terminated strings that outlive the call.
	let result = unsafe {
		libc::syscall(
			libc::SYS_renameat2,
			libc::AT_FDCWD,
			from.as_ptr(),
			libc::AT_FDCWD,
			to.as_ptr(),
			flags,
		)
	};
	if result == 0 {
		return Ok(Some(()));
	}
	let error = io::Error::last_os_error();
	match error.raw_os_error() {
		Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => Ok(None),
		_ => Err(error),
	}
}

/// Put the finished file `swap` at `to`, unless `to` is not `before` then:
/// `false`. What is replaced is looked at once more when nobody can edit it
/// there any longer. An edit goes back, or stays at `swap` if yet another one
/// was made meanwhile.
fn put(swap: &Path, to: &Path, before: Option<&str>, after: &str) -> io::Result<bool> {
	if raw(to)?.as_deref() != before {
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
	if before.is_none() {
		return Ok(true);
	}
	let same = raw(swap)?.as_deref() == before;
	if !same {
		rename_with(swap, to, libc::RENAME_EXCHANGE)?;
	}
	if same || raw(swap)?.as_deref() == Some(after) {
		fs::remove_file(swap)?;
	}
	Ok(same)
}

/// Remove `path`, unless it is not `expected` then: `false`. As with
/// [`put`], it is looked at once more under the name `swap`.
fn take(path: &Path, expected: Option<&str>, swap: &Path) -> io::Result<bool> {
	if raw(path)?.as_deref() != expected {
		return Ok(false);
	}
	racing(path);
	if rename_with(path, swap, libc::RENAME_NOREPLACE)?.is_none() {
		return fs::remove_file(path).map(|()| true);
	}
	step()?;
	if raw(swap)?.as_deref() == expected {
		return fs::remove_file(swap).map(|()| true);
	}
	match rename_with(swap, path, libc::RENAME_NOREPLACE) {
		Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
		_ => Ok(false),
	}
}

/// Put the file or link at `from`, whose entry is `after`, at `to` in one
/// step, unless `to` is not `before` when it is replaced: then `false`. The
/// owner stays that of the file it replaces, or of the directory. `prefix`
/// names the file while it is written, and `swap` is its name once it is
/// complete. `mode` is for a file that has to get the mode it once had.
fn replace(
	from: &Path,
	to: &Path,
	before: Option<&str>,
	after: &str,
	prefix: &str,
	swap: &Path,
	mode: Option<u32>,
) -> io::Result<bool> {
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
		io::copy(&mut File::open(from)?, &mut temporary)?;
		own(temporary.path())?;
		// A file that is replaced keeps its mode but for what the content
		// says about it: whether it can be executed.
		let new = metadata.permissions().mode();
		let mode = match (mode, to.symlink_metadata()) {
			(Some(mode), _) => mode,
			(None, Ok(old)) if old.is_file() => {
				let old = old.permissions().mode();
				match (new & 0o111 != 0, old & 0o111 != 0) {
					(true, false) => old | (old & 0o444) >> 2,
					(false, true) => old & !0o111,
					_ => old,
				}
			}
			_ => new,
		};
		temporary
			.as_file()
			.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
		if let Ok(modified) = metadata.modified() {
			temporary.as_file().set_modified(modified)?;
		}
		temporary.as_file().sync_all()?;
		temporary.persist_noclobber(swap).map_err(|e| e.error)?;
	}
	let done = put(swap, to, before, after)?;
	sync_dir(dir);
	Ok(done)
}

// Versions that are put aside.

impl Kept {
	fn text(&self) -> String {
		format!("{} is kept in {}", self.path, self.file.display())
	}
}

/// Where one operation puts versions of files that it replaces. It is next
/// to the candidate, so that discarding that does not remove them.
struct Aside {
	base: PathBuf,
	dir: Option<PathBuf>,
	kept: Vec<Kept>,
}

impl Aside {
	/// For the candidate in `dir`.
	fn new(dir: &Path) -> Self {
		Aside {
			base: dir
				.with_file_name(KEPT)
				.join(dir.file_name().unwrap_or_default()),
			dir: None,
			kept: Vec::new(),
		}
	}

	fn dir(&mut self) -> Result<PathBuf> {
		if let Some(dir) = &self.dir {
			return Ok(dir.clone());
		}
		fs::create_dir_all(&self.base).map_err(during("create", &self.base))?;
		for number in 1.. {
			let dir = self.base.join(number.to_string());
			match fs::create_dir(&dir) {
				Ok(()) => {
					self.dir = Some(dir.clone());
					return Ok(dir);
				}
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
				Err(e) => return Err(during("create", &dir)(e)),
			}
		}
		unreachable!("the numbers do not end")
	}

	/// Put a copy of `from`, the file `name` whose entry is `expected`,
	/// aside. A link counts as the file it leads to when that is expected.
	fn keep(&mut self, name: &str, from: &Path, expected: &str) -> Result<()> {
		let to = self.dir()?.join(name);
		let parent = to.parent().unwrap_or(&self.base).to_owned();
		fs::create_dir_all(&parent).map_err(during("create", &parent))?;
		if is_regular(expected) {
			copy_file(from, &to)
				.and_then(|()| File::open(&to)?.sync_all())
				.map_err(during("keep", from))?;
			if raw(&to).map_err(during("read", &to))?.as_deref() != Some(expected) {
				return Err(Error::new(
					codes::SOURCE_CHANGED,
					format!("{} was edited while it was put aside", from.display()),
				)
				.files(vec![name.to_owned()])
				.help("run the command again"));
			}
			sync_dir(&parent);
		} else {
			copy_entry(from, &to).map_err(during("keep", from))?;
		}
		self.kept.push(Kept {
			path: name.to_owned(),
			file: to,
		});
		Ok(())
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
}

/// What became of the original files.
#[derive(Default)]
struct Undone {
	/// Something had been written, and was undone.
	restored: bool,
	/// Files that someone else edited since, which are left as they are.
	edited: Vec<String>,
	/// Files that could not be put back, and why.
	failed: Vec<(String, String)>,
	/// Where the original version of each of these is.
	kept: Vec<Kept>,
}

impl Undone {
	fn is_clean(&self) -> bool {
		self.edited.is_empty() && self.failed.is_empty()
	}

	/// Say in `error` what became of the original files.
	fn tell(self, mut error: Error) -> Error {
		let what = if !self.failed.is_empty() {
			error.code = codes::PUBLISH;
			error.help = Some(
				"once the cause is removed, any `noxi system candidate` command for this configuration restores them"
					.to_owned(),
			);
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
		}))
	}

	fn target(&self, file: &Replacement) -> PathBuf {
		file.target
			.clone()
			.unwrap_or_else(|| self.root.join(&file.path))
	}

	fn backup(&self, file: &Replacement) -> PathBuf {
		self.dir.join(BACKUP).join(file.backup.to_string())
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
		let dir = self.root.join(name);
		fs::create_dir(&dir)?;
		if let Some(parent) = dir.parent().and_then(|parent| parent.metadata().ok()) {
			// SAFETY: `geteuid` has no preconditions.
			if unsafe { libc::geteuid() } == 0 {
				chown(&dir, Some(parent.uid()), Some(parent.gid()))?;
			}
		}
		if let Some(mode) = mode {
			fs::set_permissions(&dir, fs::Permissions::from_mode(mode & 0o7777))?;
		}
		Ok(())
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
		let edited = |file: &Replacement| {
			Error::new(
				codes::SOURCE_CHANGED,
				"the configuration was edited while it was published",
			)
			.files(vec![file.path.clone()])
		};
		for file in self
			.journal
			.files
			.iter()
			.filter(|file| file.after.is_none())
		{
			let target = self.target(file);
			step().map_err(|e| failed("remove", &target, e))?;
			let taken = take(&target, file.before.as_deref(), &self.swap(file));
			if !taken.map_err(|e| failed("remove", &target, e))? {
				return Err(edited(file));
			}
		}
		for (name, _) in self.journal.removed.iter().rev() {
			let dir = self.root.join(name);
			let needed = self.journal.files.iter().any(|file| {
				file.after.is_some() && (file.path == *name || is_below(name, &file.path))
			});
			let removed = step().and_then(|()| fs::remove_dir(&dir));
			match removed {
				// Something the copy does not know about is in it.
				Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty && !needed => {}
				removed => removed.map_err(|e| failed("remove", &dir, e))?,
			}
		}
		for name in &self.journal.directories {
			step()
				.and_then(|()| self.create_dir(name, None))
				.map_err(|e| failed("create", &self.root.join(name), e))?;
		}
		for file in &self.journal.files {
			let Some(after) = &file.after else { continue };
			let target = self.target(file);
			let written = step().and_then(|()| {
				replace(
					&source.join(&file.path),
					&target,
					file.before.as_deref(),
					after,
					&self.prefix(),
					&self.swap(file),
					None,
				)
			});
			if !written.map_err(|e| failed("replace", &target, e))? {
				return Err(edited(file));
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
		let mut undone = Undone::default();
		let mut aside = Aside::new(&self.dir);
		let journal = &self.journal;
		undone.edited.extend(self.clean(&mut aside));
		// What the publish added goes first, so that a directory or a file
		// can return to its place.
		let (added, replaced): (Vec<_>, Vec<_>) =
			journal.files.iter().partition(|file| file.before.is_none());
		for file in added {
			let target = self.target(file);
			let mut remove = || -> io::Result<bool> {
				let current = raw(&target)?;
				if current == file.after {
					step()?;
					let taken = take(&target, file.after.as_deref(), &self.swap(file))?;
					undone.restored |= taken;
					return Ok(taken);
				}
				// A directory in its place is what was there before.
				Ok(matches!(current.as_deref(), None | Some("d")))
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
				match step().and_then(|()| fs::remove_dir(&dir)) {
					Err(e) if e.kind() != io::ErrorKind::DirectoryNotEmpty => {
						undone.failed.push((name.clone(), e.to_string()));
					}
					_ => {}
				}
			}
		}
		for (name, mode) in &journal.removed {
			if matches!(raw(&self.root.join(name)), Ok(None)) {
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
				let current = raw(&target).map_err(during("read", &target))?;
				if current.as_ref() == Some(before) {
					return Ok(true);
				}
				let written = current == file.after
					&& step()
						.and_then(|()| {
							replace(
								&backup,
								&target,
								current.as_deref(),
								before,
								&self.prefix(),
								&self.swap(file),
								file.mode,
							)
						})
						.map_err(during("restore", &target))?;
				if written {
					undone.restored = true;
				} else {
					aside.keep(&file.path, &backup, before)?;
				}
				Ok(written)
			};
			match put_back() {
				Ok(true) => {}
				Ok(false) => undone.edited.push(file.path.clone()),
				Err(e) => {
					undone.failed.push((file.path.clone(), e.message));
					undone.kept.push(Kept {
						path: file.path.clone(),
						file: backup,
					});
				}
			}
		}
		if let Err(e) = self.restore_index() {
			undone.failed.push(("the index of Git".to_owned(), e));
		}
		undone.edited.extend(self.clean(&mut aside));
		undone.edited.sort();
		undone.edited.dedup();
		undone.kept.extend(aside.kept);
		if undone.failed.is_empty() {
			let path = self.dir.join(JOURNAL);
			if let Err(e) = step().and_then(|()| fs::remove_file(&path)) {
				undone.failed.push((JOURNAL.to_owned(), e.to_string()));
			}
		}
		undone
	}

	/// Make Git forget the files it was told about and that are gone again.
	fn restore_index(&self) -> std::result::Result<(), String> {
		let forgotten: Vec<&String> = self
			.journal
			.tracked
			.iter()
			.filter(|name| raw(&self.root.join(name)).is_ok_and(|entry| entry.is_none()))
			.collect();
		if !forgotten.is_empty() {
			step().map_err(|e| e.to_string())?;
			run(git(&self.root)
				.args(["update-index", "--force-remove", "--"])
				.args(&forgotten))?;
		}
		if !self.journal.untracked.is_empty() {
			run_with(
				git(&self.root).args(["update-index", "-z", "--index-info"]),
				self.journal.untracked.as_bytes(),
			)?;
		}
		Ok(())
	}

	/// Remove the temporary files that an error or a killed process left. An
	/// edit that was exchanged for the new version just before goes back to
	/// its place. If something else is there by now, it is put aside, and the
	/// names of such files are returned.
	fn clean(&self, aside: &mut Aside) -> Vec<String> {
		let mut edited = Vec::new();
		for file in &self.journal.files {
			let swap = self.swap(file);
			let Ok(Some(left)) = raw(&swap) else { continue };
			if Some(&left) == file.before.as_ref() || Some(&left) == file.after.as_ref() {
				continue;
			}
			let target = self.target(file);
			let back = match raw(&target) {
				Ok(None) => rename_with(&swap, &target, libc::RENAME_NOREPLACE),
				Ok(current) if current == file.after => {
					rename_with(&swap, &target, libc::RENAME_EXCHANGE)
				}
				_ => Ok(None),
			};
			// The published version may be in its place now, and is removed
			// below.
			if matches!(back, Ok(Some(()))) {
				continue;
			}
			edited.push(file.path.clone());
			if aside.keep(&file.path, &swap, &left).is_err() {
				// It stays where it is, under another name.
				let name = format!("{}.edited", swap.display()).replace(&self.prefix(), "noxi-");
				if rename_with(&swap, Path::new(&name), libc::RENAME_NOREPLACE).is_ok() {
					aside.kept.push(Kept {
						path: file.path.clone(),
						file: name.into(),
					});
				}
			}
		}
		let prefix = self.prefix();
		let dirs: BTreeSet<PathBuf> = self
			.journal
			.files
			.iter()
			.filter_map(|file| self.target(file).parent().map(Path::to_owned))
			.collect();
		for entry in dirs
			.iter()
			.filter_map(|dir| fs::read_dir(dir).ok())
			.flatten()
		{
			if let Ok(entry) = entry
				&& entry.file_name().to_string_lossy().starts_with(&prefix)
			{
				let _ = fs::remove_file(entry.path());
			}
		}
		edited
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

		Ok(Candidate { dir, record })
	}

	/// The names of what is in the directory with a file `file` in it.
	fn having(&self, file: &str) -> Result<Vec<String>> {
		let mut ids: Vec<String> = match fs::read_dir(&self.dir) {
			Ok(entries) => entries
				.filter_map(|entry| entry.ok()?.file_name().into_string().ok())
				.filter(|name| self.dir.join(name).join(file).symlink_metadata().is_ok())
				.collect(),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
			Err(e) => return Err(during("read", &self.dir)(e)),
		};
		ids.sort();
		Ok(ids)
	}

	/// Every candidate, or why it cannot be used.
	pub fn list(&self) -> Result<Vec<Result<Candidate>>> {
		Ok(self.having(RECORD)?.iter().map(|id| self.get(id)).collect())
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
				relinked: BTreeMap::new(),
				conflicts: BTreeMap::new(),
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

	/// The entries below `dir`, with the links in `follow` followed.
	fn entries(&self, dir: &Path, follow: &BTreeMap<String, PathBuf>) -> Result<Manifest> {
		let mut manifest = Manifest::new();
		for name in self.names(dir)? {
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

	fn manifest(&self, dir: &Path, staged: bool) -> Result<Manifest> {
		if !staged {
			return self.entries(dir, &self.record.followed);
		}
		let mut manifest = self.entries(dir, &BTreeMap::new())?;
		// Links into the copy stand for links into the original.
		for (name, entry) in &mut manifest {
			let Some(below) = entry
				.strip_prefix("l:")
				.and_then(|link| Path::new(link).strip_prefix(dir).ok())
			else {
				continue;
			};
			let link = match self.record.relinked.get(name) {
				Some(link) if link.below == below => link.original.clone(),
				_ => self.record.root.join(below).to_string_lossy().into_owned(),
			};
			*entry = format!("l:{link}");
		}
		Ok(manifest)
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
			borrow_repository(&root, &source).map_err(|e| {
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

	/// Copy one file, link or directory of the original. The links that are
	/// followed have been recorded.
	fn copy_one(&mut self, name: &str) -> Result<()> {
		let (from, to) = (self.record.root.join(name), self.source().join(name));
		self.record.relinked.remove(name);
		self.record.unreadable.retain(|other| other != name);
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
			if !self.record.followed.contains_key(name) {
				let link = from.read_link().map_err(during("copy", &from))?;
				return self
					.link(name, link)
					.and_then(|link| symlink(link, &to))
					.map_err(during("copy", &from));
			}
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

	/// Where the copy of the link `name` leads. One that names a place in
	/// the original by its absolute path leads to the same place in the copy,
	/// since editing it would change the original otherwise. In a flake such
	/// a link is part of what is hashed, and cannot be read by a pure
	/// evaluation, so it stays.
	fn link(&mut self, name: &str, link: PathBuf) -> io::Result<PathBuf> {
		if self.record.kind != "file" || !link.is_absolute() {
			return Ok(link);
		}
		let real = match fs::canonicalize(&link) {
			Ok(real) => real,
			Err(e) if is_missing(&e) => link.clone(),
			Err(e) => return Err(e),
		};
		let Ok(below) = real.strip_prefix(&self.record.root) else {
			return Ok(link);
		};
		let copy = self.source().join(below);
		self.record.relinked.insert(
			name.to_owned(),
			Relinked {
				below: below.to_owned(),
				original: link.to_string_lossy().into_owned(),
			},
		);
		Ok(copy)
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
	/// stay as they are and are reported. `settle` says which side has what
	/// they should become; it is about files as they were when they were
	/// reported, and of those about `only` when that names any. The version
	/// that is given up is put aside.
	fn refresh(&mut self, settle: Settle, only: &[String]) -> Result<Refreshed> {
		self.with_lock(|candidate| {
			candidate.recover()?;
			candidate.record.followed = candidate.outside()?;
			let source = candidate.source();
			let root = candidate.record.root.clone();
			let staged = candidate.manifest(&source, true)?;
			let now = candidate.manifest(&root, false)?;
			let base = candidate.record.base.clone();
			let file = |manifest: &Manifest, name: &str| -> Option<String> {
				manifest.get(name).filter(|entry| *entry != "d").cloned()
			};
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

			// First what is given up is put aside, then it is replaced.
			let mut aside = Aside::new(&candidate.dir);
			let mut dropped = BTreeSet::new();
			for (name, take) in &takes {
				match take {
					Take::Staged => {
						if let Some(entry) = file(&now, name) {
							aside.keep(name, &root.join(name), &entry)?;
						}
					}
					Take::Original => {
						dropped.extend(file(&staged, name).map(|_| name.clone()));
						if file(&now, name).is_some() {
							dropped.extend(in_the_way(&takes, name));
						}
					}
					_ => {}
				}
			}
			for name in &dropped {
				if let Some(entry) = file(&staged, name) {
					aside.keep(name, &source.join(name), &entry)?;
				}
			}
			let taken = || {
				takes
					.iter()
					.filter(|(_, take)| matches!(take, Take::Edit | Take::Original))
					.map(|(name, _)| name)
			};
			for name in taken().chain(&dropped) {
				if file(&staged, name).is_some() {
					let path = source.join(name);
					match fs::remove_file(&path) {
						Err(e) if !is_missing(&e) => return Err(during("replace", &path)(e)),
						_ => {}
					}
				}
			}
			let is_dir = |manifest: &Manifest, name: &str| {
				manifest.get(name).is_some_and(|entry| entry == "d")
			};
			for name in base.keys().rev() {
				if is_dir(&base, name) && !is_dir(&now, name) {
					// Unless the copy has something else in it.
					let _ = fs::remove_dir(source.join(name));
				}
			}
			for name in now.keys() {
				if is_dir(&now, name) && !is_dir(&base, name) {
					// A file of the copy in its place is a conflict.
					let _ = fs::create_dir_all(source.join(name));
				}
			}
			for name in taken().filter(|name| file(&now, name).is_some()) {
				remove_empty(&source.join(name));
				candidate.copy_one(name)?;
			}
			if candidate.record.layout == Layout::GitFlake {
				borrow_repository(&root, &source).map_err(Error::unusable)?;
			}
			let copied = candidate.manifest(&source, true)?;
			let edited: Vec<String> = taken()
				.filter(|name| {
					file(&copied, name) != file(&now, name)
						&& !candidate.record.unreadable.contains(name)
				})
				.cloned()
				.collect();
			if !edited.is_empty() {
				return Err(Error::new(
					codes::SOURCE_CHANGED,
					format!("{} was edited while it was copied", root.display()),
				)
				.files(edited)
				.help("run the command again"));
			}

			let record = &mut candidate.record;
			record.base.retain(|_, entry| entry != "d");
			record.conflicts.clear();
			for (name, take) in takes {
				if take == Take::Conflict {
					let versions = Conflict {
						staged: file(&staged, &name),
						original: file(&now, &name),
					};
					record.conflicts.insert(name, versions);
					continue;
				}
				match file(&now, &name) {
					Some(entry) => record.base.insert(name, entry),
					None => record.base.remove(&name),
				};
			}
			for (name, entry) in now.iter().filter(|(_, entry)| *entry == "d") {
				record
					.base
					.entry(name.clone())
					.or_insert_with(|| entry.clone());
			}
			candidate.record.published = false;
			candidate.save()?;
			Ok(Refreshed {
				conflicts: candidate.record.conflicts.keys().cloned().collect(),
				kept: aside.kept,
			})
		})
	}

	/// Undo a publish that was interrupted, for any candidate of the same
	/// configuration. A candidate that cannot be read for another reason is
	/// not in the way of that.
	fn recover(&mut self) -> Result<()> {
		let Some(all) = self.dir.parent().map(|dir| Candidates::at(dir.to_owned())) else {
			return Ok(());
		};
		for id in all.having(JOURNAL)? {
			let Some(publish) = Publish::load(&all.dir.join(id), &self.record.root)? else {
				continue;
			};
			let undone = publish.restore();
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
		Ok(())
	}

	/// Get ready to write the copy's changes over the original: keep the
	/// files that are replaced, and write the journal.
	fn begin(&self, changed: &[Change], staged: &Manifest) -> Result<Publish> {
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
		// Files the copy adds where the original has one that it was not
		// told about.
		let unknown: Vec<String> = changed
			.iter()
			.filter(|change| change.kind == "added")
			.filter(|change| {
				Path::new(&change.path)
					.ancestors()
					.filter(|path| *path != Path::new(""))
					.any(|path| {
						root.join(path)
							.symlink_metadata()
							.is_ok_and(|metadata| !metadata.is_dir())
							&& !path.to_str().is_some_and(|path| removed.contains(path))
					})
			})
			.map(|change| change.path.clone())
			.collect();
		if !unknown.is_empty() {
			return Err(Error::new(
				codes::PUBLISH,
				"the staged copy adds files that the configuration already has, but that were not copied because Git ignores them or they cannot be read; nothing was written",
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
			let mut before = raw(&target).map_err(during("read", &target))?;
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
			let number = journal.files.len();
			let mut mode = None;
			if before.is_some() {
				let kept = backup.join(number.to_string());
				copy_entry(&target, &kept).map_err(during("keep", &target))?;
				if raw(&kept).map_err(during("read", &kept))? != before {
					return Err(edited(name));
				}
				mode = target
					.symlink_metadata()
					.ok()
					.filter(|metadata| metadata.is_file())
					.map(|metadata| metadata.permissions().mode() & 0o7777);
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
				mode,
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
		sync_dir(&backup);
		let path = self.dir.join(JOURNAL);
		write_json(&path, &journal).map_err(during("write", &path))?;
		Ok(Publish {
			dir: self.dir.clone(),
			root: root.clone(),
			journal,
		})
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
	/// Versions of files that were put aside.
	kept: Vec<Kept>,
	outcome: Outcome,
}

enum Outcome {
	Success,
	Failed(Error),
	/// The build failed and has already been reported.
	Reported,
}

/// What a refresh leaves to be settled, and what it put aside.
struct Refreshed {
	conflicts: Vec<String>,
	kept: Vec<Kept>,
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
			let now = candidate.entries(&candidate.record.root, &followed)?;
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
		let now = written.map_err(|e| publish.undo(e))?;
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
	let done = |candidate| Done {
		candidate: Some(candidate),
		report: None,
		summary: Vec::new(),
		kept: Vec::new(),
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
				kept: Vec::new(),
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
				kept: Vec::new(),
				outcome,
			})
		}
		"refresh" => {
			let Refreshed { conflicts, kept } = candidate.refresh(args.settle, &args.files)?;
			let id = candidate.id().to_owned();
			let (kept, outcome) = if conflicts.is_empty() {
				(kept, Outcome::Success)
			} else {
				let error = Error {
					kept,
					..Error::new(
						codes::SOURCE_CHANGED,
						"both the staged copy and the configuration changed these files",
					)
				};
				let error = error.files(conflicts).help(format!(
					"`noxi system candidate refresh {id} --keep-original` uses the configuration's version of these files, and with --keep-staged the staged one; the other version is put aside"
				));
				(Vec::new(), Outcome::Failed(error))
			};
			Ok(Done {
				candidate: Some(candidate),
				report: None,
				summary: Vec::new(),
				kept,
				outcome,
			})
		}
		"discard" => {
			// The backups in it are only spare once nothing is half published.
			candidate.with_lock(Candidate::recover)?;
			fs::remove_dir_all(&candidate.dir).map_err(during("remove", &candidate.dir))?;
			Ok(Done {
				candidate: None,
				report: None,
				summary: Vec::new(),
				kept: Vec::new(),
				outcome: Outcome::Success,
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
	json!({
		"status": "failed",
		"code": error.code,
		"message": error.message,
		"files": error.files,
		"kept": kept_json(&error.kept),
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
		kept: Vec::new(),
		outcome: Outcome::Failed(e),
	});
	let mut failed = true;
	let outcome = match &done.outcome {
		Outcome::Success => {
			failed = false;
			json!({ "status": "success", "kept": kept_json(&done.kept) })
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
			.and_then(|()| {
				done.kept
					.iter()
					.try_for_each(|kept| writeln!(out, "kept: {}", kept.text()))
			})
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
	for kept in &error.kept {
		diagnostic = diagnostic.note(kept.text());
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
	use std::cell::Cell;
	use std::panic::{AssertUnwindSafe, catch_unwind};

	use super::*;

	thread_local! {
		/// After how many steps the work stops, and whether it is killed
		/// there or meets an error.
		static STOP: Cell<Option<(usize, bool)>> = const { Cell::new(None) };
	}

	pub(super) fn step() -> io::Result<()> {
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

	thread_local! {
		/// Edits to make when a file is about to be replaced: its name, how
		/// often that happened before, and the new text.
		static RACE: Cell<Option<(&'static str, usize, &'static str)>> = const { Cell::new(None) };
	}

	pub(super) fn racing(file: &Path) {
		match RACE.get() {
			Some((name, left, text)) if file.ends_with(name) => {
				if left == 0 {
					RACE.set(None);
					fs::write(file, text).unwrap();
				} else {
					RACE.set(Some((name, left - 1, text)));
				}
			}
			_ => {}
		}
	}

	impl Candidate {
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
			assert!(journal || !killed, "{what}");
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

	#[test]
	fn an_edit_between_the_last_check_and_the_replacement_is_not_lost() {
		// Files that are replaced, removed, and written through a link.
		for name in ["etc/a.nix", "etc/gone.nix", "out/mod.nix"] {
			let (fixture, candidate) = changed_in_every_way(false);
			let _ = fs::set_permissions(
				fixture.path("etc/gone.nix"),
				fs::Permissions::from_mode(0o640),
			);
			let short = name.rsplit('/').next().unwrap();
			let staged = candidate.manifest(&candidate.source(), true).unwrap();
			let changed = candidate.changes().unwrap();
			RACE.set(Some((name, 0, "mine")));
			let e = candidate.write(&changed, &staged).unwrap_err();
			assert!(RACE.take().is_none());
			assert_eq!(
				(e.code, e.files.as_slice()),
				(codes::SOURCE_CHANGED, &[short.to_owned()][..]),
				"{e:?}"
			);
			assert_eq!(fixture.read(name).unwrap(), "mine");

			// The same while a publish is undone.
			let (fixture, candidate) = changed_in_every_way(false);
			let publish = candidate.publish_all().unwrap();
			if name == "etc/gone.nix" {
				continue;
			}
			RACE.set(Some((name, 0, "mine")));
			let undone = publish.restore();
			assert!(RACE.take().is_none());
			assert_eq!(undone.edited, [short]);
			assert_eq!(contents(&undone.kept), [(short, "old".to_owned())]);
			assert_eq!(fixture.read(name).unwrap(), "mine");
		}

		// The process ends when the edit was exchanged for the new version.
		for stop in 0.. {
			let (fixture, mut candidate) = changed_in_every_way(false);
			let staged = candidate.manifest(&candidate.source(), true).unwrap();
			let changed = candidate.changes().unwrap();
			RACE.set(Some(("etc/a.nix", 0, "mine")));
			STOP.set(Some((stop, true)));
			let ended = catch_unwind(AssertUnwindSafe(|| candidate.write(&changed, &staged)));
			STOP.set(None);
			let raced = RACE.take().is_none();
			let recovered = candidate.with_lock(Candidate::recover);
			if raced {
				assert!(ended.is_err());
				let e = recovered.unwrap_err();
				assert_eq!(e.files, ["a.nix"]);
				assert_eq!(contents(&e.kept), [("a.nix", "old".to_owned())]);
				assert_eq!(fixture.read("etc/a.nix").unwrap(), "mine");
				break;
			}
			recovered.unwrap();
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
		assert_eq!(e.kept[0].file, backup("a.nix"));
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
				.refresh(Settle::Report, &[])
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
			candidate.refresh(Settle::Report, &[]).unwrap().conflicts,
			["mod.nix"]
		);
		candidate.refresh(Settle::Staged, &[]).unwrap();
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
			candidate.refresh(settle, &only).unwrap()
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
}
