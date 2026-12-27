//! What a rollback does not undo: the data of services.
//!
//! A generation has programs and configuration. The database that the newer
//! program converted stays converted, and the older program may refuse it,
//! or worse, not refuse it. noxi cannot know what a service's data needs.
//! It keeps apart what was declared and what it merely found:
//!
//! - A system declares the data of a service in `/etc/noxi/data.d/NAME.json`
//!   ([`Declaration`]): the units, the paths, the version of the data and
//!   the versions it reads. Only such a statement makes data compatible or
//!   incompatible, and only incompatible data stops a rollback.
//! - For the rest there is evidence: other versions of the programs, a
//!   `PG_VERSION` the older PostgreSQL does not read, files written since.
//!   It is reported as not known.
//!
//! A declaration can also ask for a backup before a switch. The units are
//! stopped, the paths copied and the original read, and the units started
//! again; then the copy is compared with what was read. A rollback can put
//! that back: the current data changes places with the copy and stays next
//! to it. Data that is not declared is read at most for its times, and never
//! changed. [`pause`](crate::pause) has the rules for the units.
//!
//! Data is called compatible only with positive evidence: a version that is
//! known, and that the target declares to read, in the place where the
//! target looks. What is missing, unreadable or was changed behind the back
//! of the declarations is unknown, and says so for that service only.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use noxi_commands::user_env::DrvName;
use noxi_events::{Diagnostic, Styling, codes, format_bytes};
use noxi_store::lock::{LockType, lock_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::boot_space;
use crate::candidate;
use crate::pause::{self, Guard, Keep, Paused, Stopped};
use crate::rebuild::{self, RebuildOptions};
use crate::recovery;
use crate::snapshot::{self, SnapshotStore};
use crate::units::{self, Tree, UnitFile};

pub const USAGE: &str = "usage: noxi system data check [--to GENERATION] [--json]
       noxi system data backup [SERVICE...] [--json]
       noxi system data list [--json]
       noxi system data restore BACKUP [SERVICE...] [--any-version] [--dry-run] [--json]
       noxi system data undo [--any-version] [--json]
       noxi system data delete BACKUP
       (each with [--profile-name NAME | --profile PATH])";

/// Environment variable naming the directory backups are kept in.
pub const DIR_ENV: &str = "NOXI_BACKUP_DIR";
const BACKUPS: &str = "/var/lib/noxi/backups";
/// Environment variable naming a directory that stands for `/` in the paths
/// of declarations and state directories.
pub const ROOT_ENV: &str = "NOXI_DATA_ROOT";
const DECLARATIONS: &str = "etc/noxi/data.d";
const STATE_VERSION: &str = "etc/noxi/state-version";
const MANIFEST: &str = "backup.json";
const JOURNAL: &str = "restore.json";
const PAUSED: &str = "stopped.json";
const KEPT: &str = "versions.json";
const PARTIAL: &str = ".partial-";
const VERSION: u32 = 1;
/// How [`digest`] reads files: 1 without extended attributes, 2 with them.
const DIGEST: u32 = 2;
/// How many files are looked at for the time they were written.
const LOOK_AT: usize = 20_000;

// Declarations.

/// A version of data, which is only compared for equality.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Schema {
	Number(i64),
	Text(String),
}

impl std::fmt::Display for Schema {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Schema::Number(number) => write!(f, "{number}"),
			Schema::Text(text) => f.write_str(text),
		}
	}
}

/// When the data is backed up before a switch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum When {
	#[default]
	Never,
	SchemaChange,
	Always,
}

/// What a system says about the data of one service, in
/// `/etc/noxi/data.d/NAME.json`.
///
/// A misspelt key is an error: `bakcup` would otherwise mean that nothing is
/// backed up, and nothing would say so.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Declaration {
	version: u32,
	/// The units that use the data, all of them.
	units: Vec<String>,
	/// Directories and files.
	paths: Vec<PathBuf>,
	/// The version of the data this system writes.
	#[serde(default)]
	schema: Option<Schema>,
	/// The versions it can read; only `schema` when it does not say.
	#[serde(default)]
	reads: Option<Vec<Schema>>,
	/// A file whose content is the version the data really has.
	#[serde(default)]
	schema_file: Option<PathBuf>,
	#[serde(default)]
	backup: When,
}

type Declarations = BTreeMap<String, Declaration>;

impl Declaration {
	/// The versions the system declares to read.
	fn readable(&self) -> Vec<&Schema> {
		match &self.reads {
			Some(reads) => reads.iter().collect(),
			None => self.schema.iter().collect(),
		}
	}

	fn reads(&self, schema: &Schema) -> bool {
		self.readable().iter().any(|reads| same(reads, schema))
	}

	/// The data is where `other` looks for it.
	fn same_places<'a>(&self, other: impl IntoIterator<Item = &'a PathBuf>) -> bool {
		let places: BTreeSet<&PathBuf> = other.into_iter().collect();
		self.paths.iter().collect::<BTreeSet<_>>() == places
	}
}

/// What a system declares, and why some of its files are not usable, by the
/// name of the service. One mistake does not hide the other declarations.
fn declared_by(
	system: &Path,
	tree: &Tree,
) -> Result<(Declarations, BTreeMap<String, String>), String> {
	let dir = system.join(DECLARATIONS);
	let (mut found, mut broken) = (Declarations::new(), BTreeMap::new());
	for file in tree
		.names(&dir)
		.map_err(|e| format!("cannot read {}: {e}", dir.display()))?
	{
		let Some(name) = file.strip_suffix(".json") else {
			continue;
		};
		let path = dir.join(&file);
		let read = tree
			.read(&path)
			.map_err(|e| e.to_string())
			.and_then(|text| serde_json::from_str::<Declaration>(&text).map_err(|e| e.to_string()))
			.map_err(|e| format!("the declaration {} is not usable: {e}", path.display()));
		match read {
			Ok(declaration) if declaration.version == VERSION => {
				found.insert(name.to_owned(), declaration);
			}
			Ok(declaration) => {
				broken.insert(
					name.to_owned(),
					format!(
						"the declaration {} has version {}, and this noxi knows version {VERSION}",
						path.display(),
						declaration.version
					),
				);
			}
			Err(reason) => {
				broken.insert(name.to_owned(), reason);
			}
		}
	}
	Ok((found, broken))
}

/// All declarations of a system, for work that must not leave one out.
fn declarations(system: &Path, tree: &Tree) -> Result<Declarations, String> {
	let (found, broken) = declared_by(system, tree)?;
	if let Some(reason) = broken.into_values().next() {
		return Err(reason);
	}
	// Another system or a backup may name units for the same data. They do
	// not say what this system uses it with. The versions that are declared
	// hold all the same, so this is not for a verdict.
	match found.iter().find(|(_, it)| it.units.is_empty()) {
		None => Ok(found),
		Some((name, _)) => Err(format!(
			"the declaration of {name} in {} names no unit, so it is not known what uses the data",
			system.display()
		)),
	}
}

/// The declared units of every service with data at one of `paths`, or in
/// or around it: all of them use what is there.
fn users(declarations: &Declarations, paths: &[PathBuf]) -> BTreeMap<String, Vec<String>> {
	declarations
		.iter()
		.filter(|(_, declaration)| {
			declaration.paths.iter().any(|theirs| {
				paths
					.iter()
					.any(|path| theirs.starts_with(path) || path.starts_with(theirs))
			})
		})
		.map(|(name, declaration)| (name.clone(), declaration.units.clone()))
		.collect()
}

/// [`users`] of the system `running`. A declaration that is not usable is an
/// error, also one of another service: it could be about the same paths, and
/// name units that nobody would stop.
fn users_of(
	running: &Path,
	tree: &Tree,
	paths: &[PathBuf],
) -> Result<BTreeMap<String, Vec<String>>, String> {
	Ok(users(&declarations(running, tree)?, paths))
}

/// Whether a system has a unit, by a name or as an instance.
fn defines(system: &Path, tree: &Tree, unit: &str) -> bool {
	let dir = system.join(units::SYSTEM_UNITS);
	tree.exists(&dir.join(unit))
		|| units::template(unit).is_some_and(|name| tree.exists(&dir.join(name)))
}

// Places.

/// Where data and backups are.
#[derive(Clone, Debug)]
struct Places {
	root: PathBuf,
	backups: PathBuf,
}

impl Places {
	fn detect() -> Self {
		let from = |name: &str, default: &str| {
			std::env::var_os(name)
				.filter(|value| !value.is_empty())
				.map_or_else(|| default.into(), PathBuf::from)
		};
		Places {
			root: from(ROOT_ENV, "/"),
			backups: from(DIR_ENV, BACKUPS),
		}
	}

	/// Keep other processes from working on data meanwhile. It is given up
	/// with the file, also when noxi is killed.
	fn lock(&self) -> Result<fs::File, String> {
		create_private(&self.backups)?;
		let wrong = |e: String| format!("cannot lock {}: {e}", self.backups.display());
		let dir = fs::File::open(&self.backups).map_err(|e| wrong(e.to_string()))?;
		if lock_file(&dir, LockType::Write, false).map_err(|e| wrong(e.to_string()))? {
			Ok(dir)
		} else {
			Err("another noxi is working on the data of services; wait until it is done".to_owned())
		}
	}

	fn physical(&self, path: &Path) -> PathBuf {
		self.root.join(path.strip_prefix("/").unwrap_or(path))
	}

	/// Whether these can be the paths of a service's data. A mistake in a
	/// declaration must not move a directory of the system. No part of a path
	/// may be a link: the lists here and the mounts are compared by name, and
	/// a service that owns the directory above could plant one.
	fn check(&self, paths: &[PathBuf]) -> Result<(), String> {
		const WHOLE: [&str; 16] = [
			"/etc",
			"/nix",
			"/boot",
			"/efi",
			"/proc",
			"/sys",
			"/dev",
			"/run",
			"/bin",
			"/usr",
			"/sbin",
			"/lib",
			"/lib64",
			"/var/run",
			"/var/lock",
			"/var/empty",
		];
		const SHARED: [&str; 18] = [
			"/",
			"/var",
			"/var/lib",
			"/var/log",
			"/var/log/journal",
			"/var/cache",
			"/var/spool",
			"/var/tmp",
			"/var/db",
			"/var/lib/private",
			"/var/lib/nixos",
			"/var/lib/systemd",
			"/home",
			"/root",
			"/srv",
			"/opt",
			"/mnt",
			"/tmp",
		];
		if paths.is_empty() {
			return Err("the declaration names no path, so there is nothing to work on".to_owned());
		}
		let mounts = fs::read_to_string("/proc/self/mountinfo")
			.map_err(|e| format!("cannot read what is mounted: {e}"))?;
		let mounts: Vec<PathBuf> = mounts
			.lines()
			.filter_map(|line| line.split(' ').nth(4))
			.map(unescape)
			.collect();
		let root = self.root.canonicalize().unwrap_or(self.root.clone());
		for path in paths {
			let refuse = |why: &str| Err(format!("{} {why}", path.display()));
			if !path.is_absolute()
				|| path
					.components()
					.any(|part| matches!(part, Component::ParentDir | Component::CurDir))
			{
				return refuse("is not an absolute path without '..'");
			}
			if SHARED.iter().any(|shared| path == Path::new(shared))
				|| WHOLE.iter().any(|whole| path.starts_with(whole))
			{
				return refuse("belongs to the system, not to one service");
			}
			if path.parent() == Some(Path::new("/home")) {
				return refuse("is a whole home directory, not the data of one service");
			}
			let physical = self.physical(path);
			if physical.starts_with(&self.backups) || self.backups.starts_with(&physical) {
				return refuse("has the backups in it, or is in them");
			}
			let mut real = root.clone();
			for part in path.strip_prefix("/").unwrap_or(path) {
				real.push(part);
				if real.is_symlink() {
					return refuse(
						&if real == root.join(path.strip_prefix("/").unwrap_or(path)) {
							"is a link; declare what it leads to".to_owned()
						} else {
							format!(
								"leads through the link {}; declare where the data really is",
								real.display()
							)
						},
					);
				}
			}
			if paths
				.iter()
				.any(|other| other != path && other.starts_with(path))
			{
				return refuse("has another declared path in it");
			}
			if mounts.iter().any(|at| at.starts_with(&real)) {
				return refuse(
					"is a mount point or has one in it, so it cannot be replaced as a whole",
				);
			}
		}
		Ok(())
	}
}

/// A path of `mountinfo`, where a space is `\040`.
fn unescape(text: &str) -> PathBuf {
	let mut bytes = Vec::new();
	let mut rest = text.as_bytes();
	while let Some((first, more)) = rest.split_first() {
		let octal = more
			.get(..3)
			.filter(|_| *first == b'\\')
			.and_then(|digits| std::str::from_utf8(digits).ok())
			.and_then(|digits| u8::from_str_radix(digits, 8).ok());
		match octal {
			Some(byte) => {
				bytes.push(byte);
				rest = &more[3..];
			}
			None => {
				bytes.push(*first);
				rest = more;
			}
		}
	}
	OsString::from_vec(bytes).into()
}

impl Keep for Places {
	fn save(&self, paused: &Paused) -> Result<(), String> {
		let path = self.backups.join(PAUSED);
		if paused.is_empty() {
			remove(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))
		} else {
			write_json(&path, paused)
		}
	}
}

/// The units that were stopped for the data and do not run again yet.
fn paused(places: &Places) -> Result<Paused, String> {
	let mut paused: Paused = read_json(&places.backups.join(PAUSED))?.unwrap_or_default();
	paused.version = VERSION;
	Ok(paused)
}

fn create_private(dir: &Path) -> Result<(), String> {
	fs::DirBuilder::new()
		.recursive(true)
		.mode(0o700)
		.create(dir)
		.map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, String> {
	match fs::read(path) {
		Ok(bytes) => serde_json::from_slice(&bytes)
			.map(Some)
			.map_err(|e| format!("{} is not valid: {e}", path.display())),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(e) => Err(format!("cannot read {}: {e}", path.display())),
	}
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
	let json = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
	snapshot::write_atomic(path, &json).map_err(|e| e.to_string())
}

fn sync_dir(dir: &Path) {
	if let Ok(dir) = fs::File::open(dir) {
		let _ = dir.sync_all();
	}
}

/// The part of a file that is not a hole, from `at` on: where the next data
/// starts, and where it ends.
fn next_data(file: &fs::File, at: u64) -> io::Result<Option<(u64, u64)>> {
	let seek = |at: u64, whence: libc::c_int| {
		let at = libc::off_t::try_from(at).map_err(io::Error::other)?;
		// SAFETY: the descriptor is open, and `lseek` has no other effect.
		let found = unsafe { libc::lseek(std::os::fd::AsRawFd::as_raw_fd(file), at, whence) };
		u64::try_from(found).map_err(|_| io::Error::last_os_error())
	};
	let start = match seek(at, libc::SEEK_DATA) {
		Ok(start) => start,
		Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Ok(None),
		// The file system does not tell.
		Err(_) => return Ok(Some((at, u64::MAX))),
	};
	Ok(Some((
		start,
		seek(start, libc::SEEK_HOLE).unwrap_or(u64::MAX),
	)))
}

/// The extended attributes that belong to the data, ACLs among them. The
/// others are the file system's, such as `btrfs.compression`, or are set by
/// policy, such as `security.selinux`, and do not come along with a copy.
fn attributes(path: &Path) -> io::Result<BTreeMap<Vec<u8>, Vec<u8>>> {
	let raw = std::ffi::CString::new(path.as_os_str().as_bytes())?;
	let supported = |result: isize| match usize::try_from(result) {
		Ok(length) => Ok(Some(length)),
		Err(_) => match io::Error::last_os_error() {
			e if e.raw_os_error() == Some(libc::ENOTSUP) => Ok(None),
			e => Err(e),
		},
	};
	// SAFETY: `raw` is NUL-terminated; a null buffer of size 0 asks for the
	// length.
	let length = unsafe { libc::llistxattr(raw.as_ptr(), std::ptr::null_mut(), 0) };
	let Some(length) = supported(length)?.filter(|length| *length > 0) else {
		return Ok(BTreeMap::new());
	};
	let mut names = vec![0u8; length];
	// SAFETY: the buffer has the length that is passed.
	let length = unsafe { libc::llistxattr(raw.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
	names.truncate(supported(length)?.unwrap_or(0));
	let mut found = BTreeMap::new();
	for name in names.split(|byte| *byte == 0) {
		let ours = name.starts_with(b"user.")
			|| name.starts_with(b"trusted.")
			|| name.starts_with(b"system.posix_acl_")
			|| name == b"security.capability";
		if !ours {
			continue;
		}
		let key = std::ffi::CString::new(name)?;
		// SAFETY: as above.
		let length =
			unsafe { libc::lgetxattr(raw.as_ptr(), key.as_ptr(), std::ptr::null_mut(), 0) };
		let mut value = vec![0u8; supported(length)?.unwrap_or(0)];
		// SAFETY: as above.
		let length = unsafe {
			libc::lgetxattr(
				raw.as_ptr(),
				key.as_ptr(),
				value.as_mut_ptr().cast(),
				value.len(),
			)
		};
		value.truncate(supported(length)?.unwrap_or(0));
		found.insert(name.to_vec(), value);
	}
	Ok(found)
}

/// A digest of everything at `path`, with names, modes, owners and links,
/// and the bytes the files have. `format` is [`DIGEST`], or what an earlier
/// noxi used for the backup at hand.
///
/// Holes are not read: a block of zeros counts the same as a hole, because
/// a copy can turn one into the other.
fn digest(path: &Path, format: u32) -> io::Result<(String, u64)> {
	const BLOCK: usize = 64 * 1024;
	fn whole(mut file: fs::File, content: &mut Sha256) -> io::Result<()> {
		let mut buffer = vec![0; 256 * 1024];
		loop {
			pause::interrupted().map_err(io::Error::other)?;
			match file.read(&mut buffer)? {
				0 => return Ok(()),
				n => content.update(&buffer[..n]),
			}
		}
	}
	fn data(file: &fs::File, length: u64, content: &mut Sha256) -> io::Result<()> {
		use std::os::unix::fs::FileExt;

		let (mut buffer, zeros) = (vec![0; BLOCK], vec![0; BLOCK]);
		let (mut at, mut end) = (0, 0);
		while at < length {
			pause::interrupted().map_err(io::Error::other)?;
			if at >= end {
				let Some((start, hole)) = next_data(file, at)? else {
					break;
				};
				at = at.max(start - start % BLOCK as u64);
				end = hole;
			}
			let mut filled = 0;
			while filled < BLOCK {
				match file.read_at(&mut buffer[filled..], at + filled as u64)? {
					0 => break,
					n => filled += n,
				}
			}
			if buffer[..filled] != zeros[..filled] {
				content.update(at.to_le_bytes());
				content.update(&buffer[..filled]);
			}
			at += BLOCK as u64;
		}
		content.update(length.to_le_bytes());
		Ok(())
	}
	fn add(
		path: &Path,
		name: &Path,
		format: u32,
		hasher: &mut Sha256,
		bytes: &mut u64,
	) -> io::Result<()> {
		let metadata = path.symlink_metadata()?;
		let kind = metadata.file_type();
		hasher.update(name.as_os_str().as_bytes());
		hasher.update([0]);
		if kind.is_symlink() {
			hasher.update(b"link");
			hasher.update(path.read_link()?.as_os_str().as_bytes());
			hasher.update([0]);
			return Ok(());
		}
		let owner = [metadata.mode(), metadata.uid(), metadata.gid()];
		for number in owner {
			hasher.update(number.to_le_bytes());
		}
		if format > 1 {
			for (key, value) in attributes(path)? {
				for part in [&key, &value] {
					hasher.update((part.len() as u64).to_le_bytes());
					hasher.update(part);
				}
			}
		}
		if kind.is_dir() {
			let mut names = fs::read_dir(path)?
				.map(|entry| Ok(entry?.file_name()))
				.collect::<io::Result<Vec<OsString>>>()?;
			names.sort();
			for child in names {
				add(
					&path.join(&child),
					&name.join(&child),
					format,
					hasher,
					bytes,
				)?;
			}
		} else if kind.is_file() {
			let mut content = Sha256::new();
			let file = fs::File::open(path)?;
			if format > 1 {
				data(&file, metadata.len(), &mut content)?;
			} else {
				whole(file, &mut content)?;
			}
			*bytes += metadata.len();
			hasher.update(content.finalize());
		} else if kind.is_socket() || kind.is_fifo() {
			hasher.update(b"special");
		}
		Ok(())
	}
	let (mut hasher, mut bytes) = (Sha256::new(), 0);
	add(path, Path::new(""), format, &mut hasher, &mut bytes)?;
	let digest = hasher
		.finalize()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect();
	Ok((digest, bytes))
}

/// The space a copy of `path` takes: the blocks with data, and one for each
/// file and directory. A file with several names counts once, and its holes
/// do not count.
fn size(path: &Path) -> io::Result<u64> {
	const BLOCK: u64 = 4096;
	fn add(path: &Path, seen: &mut BTreeSet<(u64, u64)>) -> io::Result<u64> {
		let metadata = path.symlink_metadata()?;
		let mut sum = BLOCK;
		if metadata.is_dir() {
			for entry in fs::read_dir(path)? {
				sum += add(&entry?.path(), seen)?;
			}
			// The names in it.
			sum += metadata.len().div_ceil(BLOCK).saturating_sub(1) * BLOCK;
		} else if metadata.is_file() {
			if metadata.nlink() > 1 && !seen.insert((metadata.dev(), metadata.ino())) {
				return Ok(0);
			}
			let file = fs::File::open(path)?;
			let mut at = 0;
			while at < metadata.len() {
				let Some((start, end)) = next_data(&file, at)? else {
					break;
				};
				let end = end.min(metadata.len());
				sum += (end.div_ceil(BLOCK) - start / BLOCK) * BLOCK;
				at = end.max(start + 1);
			}
		}
		Ok(sum)
	}
	add(path, &mut BTreeSet::new())
}

/// Copy `from` to `to` with everything a file has. What was copied before a
/// failure stays at `to`; [`verify`] tells whether the copy is good.
fn copy(from: &Path, to: &Path) -> Result<(), String> {
	let needed = size(from).map_err(|e| format!("cannot read {}: {e}", from.display()))?;
	let parent = to.parent().unwrap_or(Path::new("/"));
	let free = boot_space::free(parent)
		.map_err(|e| format!("cannot tell the free space of {}: {e}", parent.display()))?;
	// Without the space, only a copy that shares the blocks can do.
	let reflink = if free < needed.saturating_add(needed / 20) {
		"--reflink=always"
	} else {
		"--reflink=auto"
	};
	let output = pause::run(
		Command::new("cp")
			.args(["-a", "-T", reflink, "--"])
			.arg(from)
			.arg(to),
	)
	.map_err(|e| format!("cannot run cp: {e}"))?;
	pause::interrupted()?;
	if output.status.success() {
		return Ok(());
	}
	Err(if reflink == "--reflink=always" {
		format!(
			"a copy of {} can need {}, and {} are free in {}",
			from.display(),
			format_bytes(needed),
			format_bytes(free),
			parent.display()
		)
	} else {
		format!(
			"cannot copy {}: {}",
			from.display(),
			String::from_utf8_lossy(&output.stderr).trim()
		)
	})
}

/// Compare a copy of `from` with the digest of the original.
fn verify(from: &Path, copy: &Path, expected: &str, format: u32) -> Result<(), String> {
	let (found, _) =
		digest(copy, format).map_err(|e| format!("cannot read {}: {e}", copy.display()))?;
	if found == expected {
		return Ok(());
	}
	Err(format!(
		"the copy of {} is not the same as the original; {} has to be on a file system that keeps owners, ACLs and extended attributes",
		from.display(),
		copy.parent().unwrap_or(Path::new("/")).display()
	))
}

/// Write everything to the disk that `path` is on. This waits for whatever
/// else is written there too, so no service may be stopped for it.
fn sync(path: &Path) {
	if let Ok(file) = fs::File::open(path) {
		// SAFETY: the descriptor is open for the duration of the call.
		unsafe {
			libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&file));
		}
	}
}

/// Start what an interrupted noxi left stopped, and remove the copy it did
/// not complete. The lock is held, and no restoration is open. A unit that
/// does not start stays in what is returned, and is no reason to stop: the
/// system that is about to be activated may be the one that repairs it.
fn resume(places: &Places, program: &OsString) -> Result<Paused, String> {
	let mut paused = paused(places)?;
	paused.start(program)?;
	paused.partial = None;
	// Also what is left of a backup that was being deleted.
	for entry in fs::read_dir(&places.backups)
		.into_iter()
		.flatten()
		.flatten()
	{
		if entry.file_name().as_bytes().starts_with(PARTIAL.as_bytes()) {
			let path = entry.path();
			remove(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
		}
	}
	places.save(&paused)?;
	Ok(paused)
}

// Backups.

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Copied {
	path: PathBuf,
	/// Below the backup; `None` when there was nothing at `path`.
	copy: Option<PathBuf>,
	digest: String,
	/// How the digest was made.
	#[serde(default = "first")]
	format: u32,
	bytes: u64,
}

/// The first version of a format, which did not write down its number.
fn first() -> u32 {
	1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Service {
	units: Vec<String>,
	/// The units have the names systemd gives them, and were known to it.
	#[serde(default)]
	resolved: bool,
	schema: Option<Schema>,
	/// Why `schema` is not known, although versions are declared.
	#[serde(default)]
	uncertain: Option<String>,
	paths: Vec<Copied>,
}

/// A backup, in a directory of its name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Backup {
	version: u32,
	pub id: String,
	created_at: String,
	/// The system that wrote the data.
	closure: PathBuf,
	services: BTreeMap<String, Service>,
}

impl Backup {
	fn bytes(&self) -> u64 {
		self.services
			.values()
			.flat_map(|service| &service.paths)
			.map(|path| path.bytes)
			.sum()
	}

	pub fn json(&self) -> Value {
		json!({
			"id": self.id,
			"created_at": self.created_at,
			"closure": self.closure,
			"bytes": self.bytes(),
			"services": self.services.iter().map(|(name, service)| json!({
				"service": name,
				"units": service.units,
				"schema": service.schema,
				"paths": service.paths.iter().map(|path| json!({
					"path": path.path,
					"existed": path.copy.is_some(),
					"bytes": path.bytes,
				})).collect::<Vec<_>>(),
			})).collect::<Vec<_>>(),
		})
	}

	/// Whether the data of a service is something that `target` reads, which
	/// has the declaration `then` for it. Only what is known for certain
	/// counts: a recorded version that `target` declares to read, or that
	/// `target` wrote the data itself where no versions are declared.
	fn fits(&self, service: &str, then: Option<&Declaration>, target: &Path) -> bool {
		let Some(service) = self.services.get(service) else {
			return false;
		};
		let own = self.closure == target && service.uncertain.is_none();
		let Some(then) = then else {
			return own;
		};
		if !then.same_places(service.paths.iter().map(|path| &path.path)) {
			return false;
		}
		match &service.schema {
			Some(schema) if !then.readable().is_empty() => {
				service.uncertain.is_none() && then.reads(schema)
			}
			_ => own && then.readable().is_empty(),
		}
	}

	pub fn line(&self) -> String {
		format!(
			"{}: {} of {}, {}",
			self.id,
			self.services
				.keys()
				.map(String::as_str)
				.collect::<Vec<_>>()
				.join(", "),
			self.closure.display(),
			format_bytes(self.bytes())
		)
	}
}

fn load(dir: &Path) -> Result<Backup, String> {
	let path = dir.join(MANIFEST);
	let bytes = fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
	serde_json::from_slice(&bytes).map_err(|e| format!("{} is not valid: {e}", path.display()))
}

/// The complete backups, oldest first, and what else is in their directory,
/// with the reason why it is none. One that is broken takes nothing from
/// the others.
type Listed = (Vec<Backup>, Vec<(String, String)>);

fn list(places: &Places) -> Result<Listed, String> {
	let entries = match fs::read_dir(&places.backups) {
		Ok(entries) => entries,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Listed::default()),
		Err(e) => return Err(format!("cannot read {}: {e}", places.backups.display())),
	};
	let (mut found, mut unusable) = Listed::default();
	for entry in entries {
		let entry = entry.map_err(|e| format!("cannot read {}: {e}", places.backups.display()))?;
		let name = entry.file_name();
		if name.as_encoded_bytes().first() == Some(&b'.') || !entry.path().is_dir() {
			continue;
		}
		match load(&entry.path()) {
			Ok(backup) if name.to_str() == Some(&backup.id) => found.push(backup),
			Ok(backup) => unusable.push((
				name.to_string_lossy().into_owned(),
				format!("it says that it is backup {}", backup.id),
			)),
			Err(reason) => unusable.push((name.to_string_lossy().into_owned(), reason)),
		}
	}
	found.sort_by(|a: &Backup, b| a.id.cmp(&b.id));
	unusable.sort();
	Ok((found, unusable))
}

fn get(places: &Places, id: &str) -> Result<Backup, String> {
	let (found, unusable) = list(places)?;
	if let Some((_, reason)) = unusable.iter().find(|(name, _)| name == id) {
		return Err(format!("{id} is not a usable backup: {reason}"));
	}
	found
		.into_iter()
		.find(|backup| backup.id == id)
		.ok_or_else(|| format!("there is no backup {id} in {}", places.backups.display()))
}

/// A name that sorts by time.
fn new_id() -> String {
	let now = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default();
	let time: String = snapshot::rfc3339(SystemTime::now())
		.chars()
		.filter(char::is_ascii_alphanumeric)
		.collect();
	format!("{time}-{:03}", now.subsec_millis())
}

fn same(a: &Schema, b: &Schema) -> bool {
	a.to_string() == b.to_string()
}

/// Data whose version is not the one the running system declares to write,
/// because a rollback went on without putting it back. Without this, the
/// older system's own declaration would pass for the version of the data.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
	version: u32,
	/// The system that ran when this was written.
	system: PathBuf,
	/// The version by service; `None` when it is not known.
	services: BTreeMap<String, Option<Schema>>,
}

impl Kept {
	/// What holds for the system `running`. One that was started since, and
	/// that declares to read a kept version, has made the data its own.
	fn load(places: &Places, running: &Path, tree: &Tree) -> Result<Self, String> {
		let mut kept: Kept = read_json(&places.backups.join(KEPT))?.unwrap_or_default();
		kept.version = VERSION;
		if kept.system != running {
			if !kept.services.is_empty() {
				let (declared, _) = declared_by(running, tree)?;
				kept.services
					.retain(|name, schema| !takes_over(declared.get(name), schema.as_ref()));
			}
			running.clone_into(&mut kept.system);
		}
		Ok(kept)
	}
}

/// Whether data of the version `schema` becomes data of the version a system
/// declares, once that system runs.
fn takes_over(declaration: Option<&Declaration>, schema: Option<&Schema>) -> bool {
	declaration.is_some_and(|declaration| {
		declaration.schema.is_some() && schema.is_some_and(|schema| declaration.reads(schema))
	})
}

/// Write down which versions the data has now that `running` runs with it.
/// `versions` has the services that were looked at.
fn settle(
	places: &Places,
	running: &Path,
	tree: &Tree,
	versions: &BTreeMap<String, Option<Schema>>,
) -> Result<(), String> {
	let path = places.backups.join(KEPT);
	let before: Option<Kept> = read_json(&path)?;
	let mut kept = Kept::load(places, running, tree)?;
	let (declared, _) = declared_by(running, tree)?;
	for (name, schema) in versions {
		let declaration = declared.get(name);
		if takes_over(declaration, schema.as_ref()) {
			kept.services.remove(name);
		} else if schema.is_some() || declaration.is_some_and(|it| it.schema.is_some()) {
			kept.services.insert(name.clone(), schema.clone());
		}
		// Otherwise nothing would be taken for the version, and what was
		// written down before still holds.
	}
	if before.as_ref() == Some(&kept) || before.is_none() && kept.services.is_empty() {
		return Ok(());
	}
	create_private(&places.backups)?;
	write_json(&path, &kept)
}

/// The system `running` was activated, and no data was looked at.
pub(crate) fn activated(running: &Path, tree: &Tree) -> Result<(), String> {
	settle(&Places::detect(), running, tree, &BTreeMap::new())
}

/// The version the data of a service has: what its own file says, or what
/// was written down when it was kept, or else what the system that writes it
/// declares. `None` when nobody declares one. It is an error, and nothing is
/// put in its place, when a file that is declared to say it does not.
fn version_now(
	places: &Places,
	kept: &Result<Kept, String>,
	name: &str,
	now: Option<&Declaration>,
	then: Option<&Declaration>,
) -> Result<Option<Schema>, String> {
	let files: BTreeSet<&PathBuf> = [now, then]
		.into_iter()
		.flatten()
		.filter_map(|declaration| declaration.schema_file.as_ref())
		.collect();
	let mut found: Option<(Schema, &PathBuf)> = None;
	for file in files {
		let text = fs::read_to_string(places.physical(file)).map_err(|e| {
			format!(
				"{} is to say which version the data has, and cannot be read: {e}",
				file.display()
			)
		})?;
		let schema = Schema::Text(text.trim().to_owned());
		if text.trim().is_empty() {
			return Err(format!(
				"{} is to say which version the data has, and is empty",
				file.display()
			));
		}
		if let Some((other, first)) = &found
			&& !same(other, &schema)
		{
			return Err(format!(
				"{} says that the data has version {other}, and {} that it has {schema}",
				first.display(),
				file.display()
			));
		}
		found = Some((schema, file));
	}
	if let Some((schema, _)) = found {
		return Ok(Some(schema));
	}
	match kept {
		Err(reason) => Err(reason.clone()),
		Ok(kept) => match kept.services.get(name) {
			Some(Some(schema)) => Ok(Some(schema.clone())),
			Some(None) => Err(
				"it was kept over an earlier rollback, and nothing says which version it has"
					.to_owned(),
			),
			None => Ok(now.and_then(|now| now.schema.clone())),
		},
	}
}

/// The version the data had when it was kept, if that is all that is known
/// of it. The system that has used it since writes another one, so it is no
/// evidence that a system can read what is there now.
fn kept_over<'a>(
	kept: &'a Result<Kept, String>,
	name: &str,
	now: Option<&Declaration>,
	then: Option<&Declaration>,
) -> Option<&'a Schema> {
	let has_file = [now, then]
		.into_iter()
		.flatten()
		.any(|declaration| declaration.schema_file.is_some());
	kept.as_ref()
		.ok()
		.filter(|_| !has_file)
		.and_then(|kept| kept.services.get(name)?.as_ref())
}

/// The data of a service that is backed up.
#[derive(Clone, Debug)]
struct Due {
	declaration: Declaration,
	/// What the system that wrote the data declares about it.
	writer: Option<Declaration>,
}

/// What is backed up, and with what.
struct Work<'a> {
	current_system: &'a Path,
	/// The system that runs, and the one that is to run.
	running: &'a Path,
	next: Option<&'a Path>,
	tree: &'a Tree,
	services: &'a BTreeMap<String, Due>,
	/// All units that use the paths, by the service that declares them.
	users: &'a BTreeMap<String, Vec<String>>,
}

/// Copy the data of services with their units stopped meanwhile. They are
/// down for the copy and for reading the original once. The copy is read and
/// the disk waited for after they were started.
fn back_up(places: &Places, work: &Work<'_>) -> Result<Backup, String> {
	let paths: Vec<PathBuf> = work
		.services
		.values()
		.flat_map(|service| service.declaration.paths.clone())
		.collect();
	for service in work.services.values() {
		places.check(&service.declaration.paths)?;
	}
	places.check(&paths)?;
	let _guard = Guard::hold();
	let _lock = places.lock()?;
	if Restoration::is_open(places)? {
		return Err(UNFINISHED.to_owned());
	}
	let program = units::service_manager(work.current_system)?;
	let units = pause::resolve(&program, work.users, &|unit| {
		work.next.is_some_and(|next| defines(next, work.tree, unit))
	})?;
	let kept = Kept::load(places, work.running, work.tree);
	let mut paused = resume(places, &program)?;
	let id = new_id();
	let name = format!("{PARTIAL}{id}");
	let partial = places.backups.join(&name);
	paused.partial = Some(name);
	let all: BTreeSet<String> = units.values().flatten().cloned().collect();
	let mut stopped = Stopped::stop(places, program, &all, paused).map_err(|e| {
		// No copy was begun. Units that do not run again stay on record.
		let cleared = self::paused(places).and_then(|mut paused| {
			paused.partial = None;
			places.save(&paused)
		});
		match cleared {
			Ok(()) => e,
			Err(other) => format!("{e}; {other}"),
		}
	})?;
	let copied: Result<Backup, String> = (|| {
		create_private(&partial)?;
		let mut backup = Backup {
			version: VERSION,
			id: id.clone(),
			created_at: snapshot::rfc3339(SystemTime::now()),
			closure: work.running.to_owned(),
			services: BTreeMap::new(),
		};
		for (at, (name, due)) in work.services.iter().enumerate() {
			let mut paths = Vec::new();
			for (number, path) in due.declaration.paths.iter().enumerate() {
				let from = places.physical(path);
				let mut copied = Copied {
					path: path.clone(),
					copy: None,
					digest: String::new(),
					format: DIGEST,
					bytes: 0,
				};
				if exists(&from) {
					let to = PathBuf::from(format!("{at}-{number}"));
					copy(&from, &partial.join(&to))?;
					(copied.digest, copied.bytes) = digest(&from, DIGEST)
						.map_err(|e| format!("cannot read {}: {e}", from.display()))?;
					copied.copy = Some(to);
				}
				paths.push(copied);
			}
			let version = version_now(
				places,
				&kept,
				name,
				due.writer.as_ref(),
				Some(&due.declaration),
			);
			backup.services.insert(
				name.clone(),
				Service {
					units: units.get(name).into_iter().flatten().cloned().collect(),
					resolved: true,
					schema: version.clone().ok().flatten(),
					uncertain: version.err(),
					paths,
				},
			);
		}
		stopped.check()?;
		Ok(backup)
	})();
	// They run again whatever happened.
	let started = stopped.start(places);
	let finished = copied.and_then(|backup| {
		for path in backup.services.values().flat_map(|service| &service.paths) {
			if let Some(copy) = &path.copy {
				verify(&path.path, &partial.join(copy), &path.digest, path.format)?;
			}
		}
		pause::interrupted()?;
		sync(&partial);
		let json = serde_json::to_vec_pretty(&backup).map_err(|e| e.to_string())?;
		let to = places.backups.join(&id);
		snapshot::write_atomic(&partial.join(MANIFEST), &json).map_err(|e| e.to_string())?;
		fs::rename(&partial, &to).map_err(|e| format!("cannot write {}: {e}", to.display()))?;
		sync_dir(&places.backups);
		Ok(backup)
	});
	if finished.is_err() {
		// Only this incomplete copy is in it.
		let _ = remove(&partial);
	}
	stopped.paused.partial = None;
	let saved = places.save(&stopped.paused);
	match (finished, started) {
		(Ok(backup), Ok(())) => {
			// A signal that came late still means that nothing is to follow.
			pause::interrupted().map_err(|e| format!("{e}; backup {id} is complete and kept"))?;
			saved.map(|()| backup)
		}
		(Ok(_), Err(e)) => Err(format!("{e}; backup {id} is complete and kept")),
		(Err(e), Ok(())) => Err(e),
		(Err(e), Err(other)) => Err(format!("{e}; {other}")),
	}
}

/// What a switch does about the data.
#[derive(Clone, Debug, Default)]
pub(crate) struct BeforeSwitch {
	services: BTreeMap<String, Due>,
	users: BTreeMap<String, Vec<String>>,
	closure: PathBuf,
	next: PathBuf,
	tree: Tree,
}

impl BeforeSwitch {
	/// The services whose data has to be backed up before `candidate`
	/// replaces `running`.
	pub fn plan(running: Option<&Path>, candidate: &Path, tree: &Tree) -> Result<Self, String> {
		let Some(running) = running.filter(|running| *running != candidate) else {
			return Ok(BeforeSwitch::default());
		};
		let places = Places::detect();
		let (old, new) = (declarations(running, tree)?, declarations(candidate, tree)?);
		let kept = Kept::load(&places, running, tree);
		let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
		let mut services = BTreeMap::new();
		for name in names {
			let (was, will) = (old.get(name), new.get(name));
			let when = was.max_by_when(will);
			let changes = match (
				version_now(&places, &kept, name, was, will),
				will.and_then(|will| will.schema.as_ref()),
			) {
				(Ok(Some(now)), Some(next)) => {
					!same(&now, next) || kept_over(&kept, name, was, will).is_some()
				}
				// The service goes, and its data stays as it is.
				(_, None) if will.is_none() => false,
				_ => true,
			};
			let wanted = match when {
				When::Never => false,
				When::SchemaChange => changes,
				When::Always => true,
			};
			if let Some(declaration) = was.or(will).filter(|_| wanted) {
				services.insert(
					name.clone(),
					Due {
						declaration: declaration.clone(),
						writer: was.cloned(),
					},
				);
			}
		}
		let paths: Vec<PathBuf> = services
			.values()
			.flat_map(|due: &Due| due.declaration.paths.clone())
			.collect();
		// The new system's units can be there already, started by hand.
		let mut using = users(&old, &paths);
		for (name, units) in users(&new, &paths) {
			using.entry(name).or_default().extend(units);
		}
		for (name, due) in &services {
			using
				.entry(name.clone())
				.or_insert_with(|| due.declaration.units.clone());
		}
		Ok(BeforeSwitch {
			services,
			users: using,
			closure: running.to_owned(),
			next: candidate.to_owned(),
			tree: tree.clone(),
		})
	}

	pub fn is_empty(&self) -> bool {
		self.services.is_empty()
	}

	pub fn names(&self) -> String {
		self.services
			.keys()
			.map(String::as_str)
			.collect::<Vec<_>>()
			.join(", ")
	}

	pub fn back_up(&self, current_system: &Path) -> Result<Backup, String> {
		back_up(
			&Places::detect(),
			&Work {
				current_system,
				running: &self.closure,
				next: Some(&self.next),
				tree: &self.tree,
				services: &self.services,
				users: &self.users,
			},
		)
	}
}

const UNFINISHED: &str = "restoring data was interrupted; `noxi system recover` or `noxi system data undo` has to finish that first";

trait Stricter {
	fn max_by_when(self, other: Self) -> When;
}

impl Stricter for Option<&Declaration> {
	/// The more careful of two wishes.
	fn max_by_when(self, other: Self) -> When {
		let when = |declaration: Self| declaration.map_or(When::Never, |it| it.backup);
		when(self).max(when(other))
	}
}

// What a rollback finds.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
	Compatible,
	Incompatible,
	Unknown,
}

impl Verdict {
	fn as_str(self) -> &'static str {
		match self {
			Verdict::Compatible => "compatible",
			Verdict::Incompatible => "incompatible",
			Verdict::Unknown => "unknown",
		}
	}
}

/// What is known about the data of one service.
#[derive(Clone, Debug)]
struct Finding {
	service: String,
	verdict: Verdict,
	/// It follows from a declaration.
	declared: bool,
	reasons: Vec<String>,
	/// The version the data of a declared service has, if it is known.
	version: Option<Option<Schema>>,
}

/// What is known about the data, before a rollback.
#[derive(Clone, Debug, Default)]
pub(crate) struct Check {
	findings: Vec<Finding>,
	/// The newest backup with data that the target reads, and the services
	/// it would be put back for.
	backup: Option<(Backup, Vec<String>)>,
	/// What there is instead when there is none.
	others: Option<String>,
	/// What is wrong with the backups themselves. It says nothing about the
	/// data, and does not change what the findings say.
	trouble: Vec<String>,
	/// All units that use the data the backup would replace, by the service
	/// that declares them, or why that is not known.
	users: Option<Result<BTreeMap<String, Vec<String>>, String>>,
}

/// What a rollback is about.
pub(crate) struct Question<'a> {
	pub target: &'a Path,
	pub current_system: &'a Path,
	pub journal: Option<&'a SnapshotStore>,
	pub tree: &'a Tree,
}

/// When the running system took over from `target`, or at least when it was
/// activated last.
fn since(question: &Question<'_>) -> Option<SystemTime> {
	question
		.journal
		.and_then(|journal| journal.list().ok())
		.into_iter()
		.flatten()
		.rev()
		.find(|record| {
			record.running_before.as_deref() == Some(question.target)
				&& record.running_after.is_some()
				&& record.running_after.as_deref() != Some(question.target)
		})
		.and_then(|record| snapshot::parse_rfc3339(&record.created_at))
		.or_else(|| {
			question
				.current_system
				.symlink_metadata()
				.ok()?
				.modified()
				.ok()
		})
}

/// Whether something at `path` was written after `since`; `None` when that
/// cannot be told.
fn written(path: &Path, since: SystemTime) -> Option<bool> {
	let (mut queue, mut seen, mut complete) = (vec![path.to_owned()], 0, true);
	while let Some(next) = queue.pop() {
		seen += 1;
		if seen > LOOK_AT {
			return None;
		}
		let Ok(metadata) = next.symlink_metadata() else {
			complete = false;
			continue;
		};
		if metadata.modified().is_ok_and(|time| time > since) {
			return Some(true);
		}
		if metadata.is_dir() {
			match fs::read_dir(&next) {
				Ok(entries) => queue.extend(entries.flatten().map(|entry| entry.path())),
				Err(_) => complete = false,
			}
		}
	}
	complete.then_some(false)
}

/// Compare the running system's data with what `question.target` can use.
pub(crate) fn check(question: &Question<'_>) -> Check {
	let Ok(running) = fs::read_link(question.current_system) else {
		return Check::default();
	};
	if running == question.target {
		return Check::default();
	}
	let places = Places::detect();
	let since = since(question);
	let mut findings = Vec::new();
	let mut broken: BTreeMap<String, Vec<String>> = BTreeMap::new();
	let mut read = |system: &Path| match declared_by(system, question.tree) {
		Ok((declarations, unusable)) => {
			for (name, reason) in unusable {
				broken.entry(name).or_default().push(reason);
			}
			declarations
		}
		Err(reason) => {
			findings.push(Finding {
				service: "declarations".to_owned(),
				verdict: Verdict::Unknown,
				declared: false,
				reasons: vec![reason],
				version: None,
			});
			Declarations::new()
		}
	};
	let (now, then) = (read(&running), read(question.target));
	let kept = Kept::load(&places, &running, question.tree);
	let names: BTreeSet<&String> = now.keys().chain(then.keys()).chain(broken.keys()).collect();
	for name in names {
		if let Some(reasons) = broken.get(name) {
			findings.push(Finding {
				service: name.clone(),
				verdict: Verdict::Unknown,
				declared: true,
				reasons: reasons.clone(),
				version: Some(
					version_now(&places, &kept, name, now.get(name), None)
						.ok()
						.flatten()
						.filter(|_| now.contains_key(name)),
				),
			});
			continue;
		}
		findings.push(declared(
			&places,
			&kept,
			name,
			now.get(name),
			then.get(name),
			since,
		));
	}
	let known: BTreeSet<&String> = now
		.values()
		.chain(then.values())
		.flat_map(|declaration| &declaration.units)
		.collect();
	findings.extend(undeclared(&places, question, &running, &known, since));
	let state = |system: &Path| {
		question
			.tree
			.read(&system.join(STATE_VERSION))
			.ok()
			.map(|text| text.trim().to_owned())
	};
	if let (Some(now), Some(then)) = (state(&running), state(question.target))
		&& now != then
	{
		findings.push(Finding {
			service: "system.stateVersion".to_owned(),
			verdict: Verdict::Unknown,
			declared: true,
			reasons: vec![format!(
				"it is {now} now and {then} there, which decides where services keep data and in which form"
			)],
			version: None,
		});
	}
	let mut check = Check {
		findings,
		..Check::default()
	};
	// The verdicts are there. No backup, usable or not, changes them.
	let (backups, unusable) = list(&places).unwrap_or_else(|reason| {
		check.trouble.push(reason);
		Listed::default()
	});
	check
		.trouble
		.extend(unusable.into_iter().map(|(name, reason)| {
			format!("{name} in the directory of the backups is no usable backup: {reason}")
		}));
	check.choose(backups, &then, question.target);
	if let Some((backup, services)) = &check.backup {
		let paths: Vec<PathBuf> = services
			.iter()
			.filter_map(|name| backup.services.get(name))
			.flat_map(|service| service.paths.iter().map(|path| path.path.clone()))
			.collect();
		check.users = Some(users_of(&running, question.tree, &paths));
	}
	check
}

impl Check {
	/// Take the newest backup that has, for every service whose data the
	/// target cannot read, data that it can.
	fn choose(&mut self, backups: Vec<Backup>, then: &Declarations, target: &Path) {
		let incompatible = self.with(&[Verdict::Incompatible]);
		let unknown = self.with(&[Verdict::Unknown]);
		let mut others = Vec::new();
		let mut chosen = None;
		for backup in backups.into_iter().rev() {
			let fits = |service: &&&str| backup.fits(service, then.get(**service), target);
			let services: Vec<String> = incompatible
				.iter()
				.chain(&unknown)
				.filter(fits)
				.map(|service| (*service).to_owned())
				.collect();
			if incompatible.iter().all(|service| fits(&service)) && !services.is_empty() {
				chosen = Some((backup, services));
				break;
			}
			for (name, service) in &backup.services {
				if incompatible.contains(&name.as_str()) {
					others.push(format!(
						"backup {} has version {} of {name}",
						backup.id,
						service
							.schema
							.as_ref()
							.map_or_else(|| "an unknown".to_owned(), Schema::to_string)
					));
				}
			}
		}
		self.backup = chosen;
		self.others = (!others.is_empty()).then(|| others.join(", "));
	}
}

fn declared(
	places: &Places,
	kept: &Result<Kept, String>,
	name: &str,
	now: Option<&Declaration>,
	then: Option<&Declaration>,
	since: Option<SystemTime>,
) -> Finding {
	let mut reasons = Vec::new();
	let version = version_now(places, kept, name, now, then);
	let mut verdict = match then {
		None => {
			reasons.push("the target does not declare which data it reads".to_owned());
			Verdict::Unknown
		}
		Some(then) => {
			let reads = then.readable();
			let text = |schemas: &[&Schema]| {
				schemas
					.iter()
					.map(|schema| schema.to_string())
					.collect::<Vec<_>>()
					.join(", ")
			};
			match &version {
				Err(reason) => {
					reasons.push(reason.clone());
					Verdict::Unknown
				}
				Ok(None) => {
					reasons.push("nothing says which version the data has".to_owned());
					Verdict::Unknown
				}
				Ok(Some(_)) if reads.is_empty() => {
					reasons.push("the target does not declare which versions it reads".to_owned());
					Verdict::Unknown
				}
				Ok(Some(has))
					if then.reads(has) && kept_over(kept, name, now, Some(then)).is_some() =>
				{
					reasons.push(format!(
						"the data had version {has}, which the target declares to read, when an earlier rollback kept it, and a system that does not declare to read that version has used it since"
					));
					Verdict::Unknown
				}
				Ok(Some(has)) if then.reads(has) => {
					reasons.push(format!(
						"the data has version {has}, which the target declares to read"
					));
					Verdict::Compatible
				}
				Ok(Some(has)) => {
					reasons.push(format!(
						"the data has version {has}, and the target declares to read {}",
						text(&reads)
					));
					Verdict::Incompatible
				}
			}
		}
	};
	if let (Some(now), Some(then)) = (now, then)
		&& !now.same_places(&then.paths)
	{
		reasons.push("the two systems keep it in different places, so what was written since is not where the target looks".to_owned());
		// The version is that of data the target does not look at.
		if verdict == Verdict::Compatible {
			verdict = Verdict::Unknown;
		}
	}
	if verdict != Verdict::Compatible
		&& let Some(declaration) = now.or(then)
	{
		reasons.extend(since_text(places, &declaration.paths, since));
	}
	Finding {
		service: name.to_owned(),
		verdict,
		declared: true,
		reasons,
		version: Some(version.ok().flatten()),
	}
}

fn since_text(places: &Places, paths: &[PathBuf], since: Option<SystemTime>) -> Option<String> {
	let since = since?;
	let written: Vec<Option<bool>> = paths
		.iter()
		.map(|path| written(&places.physical(path), since))
		.collect();
	if written.contains(&Some(true)) {
		return Some("it was written to since that system ran".to_owned());
	}
	(!written.is_empty() && !written.contains(&None))
		.then(|| "no file of it was written since that system ran".to_owned())
}

/// The packages a unit runs, by name, with their versions. A script the unit
/// starts counts for what it names.
fn programs(unit: &UnitFile, tree: &Tree) -> BTreeMap<String, BTreeSet<String>> {
	let mut found: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
	let mut add = |text: &str| {
		for part in text.split("/nix/store/").skip(1) {
			let path: String = part
				.chars()
				.take_while(|c| c.is_ascii_alphanumeric() || "+-._?=".contains(*c))
				.collect();
			let Some(name) = path.get(33..).filter(|_| path.as_bytes()[32] == b'-') else {
				continue;
			};
			let name = DrvName::new(name);
			if !name.version.is_empty() {
				found.entry(name.name).or_default().insert(name.version);
			}
		}
	};
	for key in ["ExecStart", "ExecStartPre"] {
		for word in unit.words("Service", key) {
			add(&word);
			let script = Path::new(word.trim_start_matches(['-', '+', '!', '@', ':']));
			if script.starts_with("/nix/store")
				&& let Ok(file) = tree.resolve(script)
				&& file
					.metadata()
					.is_ok_and(|metadata| metadata.len() < 64 * 1024)
				&& let Ok(text) = fs::read(&file)
				&& text.starts_with(b"#!")
			{
				add(&String::from_utf8_lossy(&text));
			}
		}
	}
	found
}

/// What can be seen about services nobody declared: those with a directory
/// for state whose programs have other versions in the target.
fn undeclared(
	places: &Places,
	question: &Question<'_>,
	running: &Path,
	known: &BTreeSet<&String>,
	since: Option<SystemTime>,
) -> Vec<Finding> {
	let tree = question.tree;
	let units = |system: &Path| system.join(units::SYSTEM_UNITS);
	let read = |system: &Path, name: &str| {
		let path = units(system).join(name);
		UnitFile::read(tree, &path, &path).ok()
	};
	let mut findings = Vec::new();
	for name in tree.names(&units(running)).unwrap_or_default() {
		if !name.ends_with(".service") || name.contains("@.") || known.contains(&name) {
			continue;
		}
		let Some(now) = read(running, &name) else {
			continue;
		};
		let environment = |unit: &UnitFile| {
			unit.words("Service", "Environment")
				.iter()
				.find_map(|word| {
					word.trim_matches('"')
						.strip_prefix("PGDATA=")
						.map(PathBuf::from)
				})
		};
		let postgres = environment(&now);
		let mut state: Vec<PathBuf> = now
			.words("Service", "StateDirectory")
			.iter()
			.map(|dir| Path::new("/var/lib").join(dir.split(':').next().unwrap_or(dir)))
			.collect();
		state.extend(postgres.clone());
		state.retain(|path| places.physical(path).symlink_metadata().is_ok());
		if state.is_empty() {
			continue;
		}
		let mut reasons = Vec::new();
		let programs_now = programs(&now, tree);
		let Some(then) = read(question.target, &name) else {
			// The target does not run it, so it does not read the data.
			continue;
		};
		let programs_then = programs(&then, tree);
		for (package, versions) in &programs_now {
			if let Some(others) = programs_then.get(package)
				&& others != versions
			{
				let text = |versions: &BTreeSet<String>| {
					versions.iter().cloned().collect::<Vec<_>>().join(", ")
				};
				reasons.push(format!(
					"{package} is {} now and {} there",
					text(versions),
					text(others)
				));
			}
		}
		if let (Some(now_in), Some(then_in)) = (&postgres, &environment(&then)) {
			let cluster =
				fs::read_to_string(places.physical(then_in).join("PG_VERSION")).unwrap_or_default();
			let cluster = cluster.trim();
			let major = programs_then
				.iter()
				.find(|(package, _)| package.starts_with("postgresql"))
				.and_then(|(_, versions)| versions.first())
				.and_then(|version| version.split('.').next().map(str::to_owned));
			if let Some(major) = major.filter(|major| !cluster.is_empty() && major != cluster) {
				reasons.push(format!(
					"{} has the format of PostgreSQL {cluster}, which PostgreSQL {major} does not read",
					then_in.display()
				));
			}
			if now_in != then_in {
				reasons.push(format!(
					"the target uses {}, and what was written to {} since is not there",
					then_in.display(),
					now_in.display()
				));
			}
		}
		if reasons.is_empty() {
			continue;
		}
		reasons.extend(since_text(places, &state, since));
		findings.push(Finding {
			service: name.trim_end_matches(".service").to_owned(),
			verdict: Verdict::Unknown,
			declared: false,
			reasons,
			version: None,
		});
	}
	findings
}

impl Check {
	pub fn json(&self) -> Value {
		json!({
			"services": self.findings.iter().map(|finding| json!({
				"service": finding.service,
				"verdict": finding.verdict.as_str(),
				"declared": finding.declared,
				"reasons": finding.reasons,
			})).collect::<Vec<_>>(),
			"backup": self.backup.as_ref().map(|(backup, _)| backup.json()),
			"backups_unusable": self.trouble,
		})
	}

	/// What there is to say, one line for each service.
	pub fn lines(&self) -> Vec<String> {
		self.findings
			.iter()
			.map(|finding| {
				let verdict = match finding.verdict {
					Verdict::Compatible => "its data is declared to be compatible",
					Verdict::Incompatible => "its data is declared to be incompatible",
					Verdict::Unknown => "not known whether its data is compatible",
				};
				format!(
					"{}: {verdict}; {}",
					finding.service,
					finding.reasons.join("; ")
				)
			})
			.collect()
	}

	/// The lines that are not good news.
	pub fn warnings(&self) -> Vec<String> {
		self.findings
			.iter()
			.zip(self.lines())
			.filter(|(finding, _)| finding.verdict != Verdict::Compatible)
			.map(|(_, line)| line)
			.collect()
	}

	fn with(&self, verdicts: &[Verdict]) -> Vec<&str> {
		self.findings
			.iter()
			.filter(|finding| verdicts.contains(&finding.verdict))
			.map(|finding| finding.service.as_str())
			.collect()
	}
}

/// What to do about data a rollback would leave behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Policy {
	/// `--keep-data`: leave it as it is, whatever is declared.
	pub keep: bool,
	/// `--restore-data`: put the backup back.
	pub restore: bool,
}

impl Policy {
	/// Take a command-line flag, if it is one of these.
	pub fn flag(&mut self, flag: &str) -> Result<bool, String> {
		match flag {
			"--keep-data" => self.keep = true,
			"--restore-data" => self.restore = true,
			_ => return Ok(false),
		}
		if self.keep && self.restore {
			return Err("'--keep-data' and '--restore-data' are mutually exclusive".to_owned());
		}
		Ok(true)
	}
}

/// Why a rollback stops, and how it can go on.
#[derive(Debug)]
pub(crate) struct Refusal {
	pub message: String,
	pub help: String,
}

/// What a rollback does about the data, decided before anything changes.
#[derive(Default)]
pub(crate) struct Prepared {
	pub check: Check,
	/// The backup of the check is put back.
	restores: bool,
	tree: Tree,
}

pub(crate) fn prepare(question: &Question<'_>, policy: Policy) -> Result<Prepared, Refusal> {
	let refuse = |message: String, help: &str| Refusal {
		message,
		help: help.to_owned(),
	};
	let check = check(question);
	let prepared = |check: Check, restores: bool| Prepared {
		check,
		restores,
		tree: question.tree.clone(),
	};
	let incompatible = check.with(&[Verdict::Incompatible]).join(", ");
	// Why no backup will do.
	let nothing = {
		let mut text = String::new();
		if let Some(others) = &check.others {
			text.push_str(&format!(", {others}"));
		}
		for trouble in &check.trouble {
			text.push_str(&format!("; {trouble}"));
		}
		text
	};
	if !policy.restore {
		if policy.keep || incompatible.is_empty() {
			return Ok(prepared(check, false));
		}
		let message = format!(
			"the target declares that it cannot read the data of {incompatible} as it is now"
		);
		let help = match &check.backup {
			Some((backup, _)) => format!(
				"--restore-data puts back the backup of {} and keeps the current data next to it; --keep-data goes on with the data as it is",
				backup.created_at
			),
			None => format!(
				"there is no backup of data that the target reads{nothing}; --keep-data goes on with the data as it is"
			),
		};
		return Err(refuse(message, &help));
	}
	if check.backup.is_none() {
		// Everything is as the target reads it.
		if !check.findings.is_empty()
			&& check.with(&[Verdict::Compatible]).len() == check.findings.len()
		{
			return Ok(prepared(check, false));
		}
		return Err(refuse(
			format!("there is no backup of data that the target reads{nothing}"),
			"`noxi system data list` shows the backups; --keep-data goes on with the data as it is",
		));
	}
	Ok(prepared(check, true))
}

impl Prepared {
	pub fn restores(&self) -> Option<String> {
		self.chosen()
			.map(|(backup, services)| format!("{} from backup {}", services.join(", "), backup.id))
	}

	fn chosen(&self) -> Option<&(Backup, Vec<String>)> {
		self.check.backup.as_ref().filter(|_| self.restores)
	}

	/// Stop the services and put their backup in place for `target`.
	pub fn apply(
		&self,
		current_system: &Path,
		target: &Path,
	) -> Result<Option<Restoration>, String> {
		let Some((backup, services)) = self.chosen() else {
			return Ok(None);
		};
		Restoration::begin(
			&Places::detect(),
			&Wanted {
				current_system,
				tree: &self.tree,
				backup,
				services,
				users: self
					.check
					.users
					.clone()
					.unwrap_or_else(|| Ok(BTreeMap::new()))?,
				target: Some(target),
			},
		)
		.map(Some)
	}

	/// `target` runs now, with the data that was put back or kept. Without
	/// this, what it declares to write would pass for what the data is.
	pub fn settle(&self, target: &Path) -> Result<(), String> {
		let mut versions: BTreeMap<String, Option<Schema>> = self
			.check
			.findings
			.iter()
			.filter_map(|finding| Some((finding.service.clone(), finding.version.clone()?)))
			.collect();
		if let Some((backup, services)) = self.chosen() {
			for name in services {
				if let Some(service) = backup.services.get(name) {
					versions.insert(name.clone(), service.schema.clone());
				}
			}
		}
		settle(&Places::detect(), target, &self.tree, &versions)
	}
}

// Restoring.

/// One path that is replaced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Step {
	path: PathBuf,
	/// The copy in the backup; `None` when there was nothing then.
	copy: Option<PathBuf>,
	digest: String,
	/// How the digest was made.
	#[serde(default = "first")]
	format: u32,
	/// There is something at `path` that is kept.
	exists: bool,
	/// The copy next to `path` is complete.
	staged: bool,
	/// The inode of that copy, by which it is known wherever it is. What is
	/// in it tells nothing: it can be the same as the data it replaces, and
	/// somebody can have changed it.
	#[serde(default)]
	inode: Option<u64>,
	/// The data that was there is back.
	#[serde(default)]
	undone: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
	version: u32,
	id: String,
	backup: String,
	/// The system of the rollback this belongs to; `None` when only data is
	/// restored.
	target: Option<PathBuf>,
	/// What was stopped, and all of the services' units.
	stopped: BTreeSet<String>,
	units: BTreeSet<String>,
	steps: Vec<Step>,
	/// The versions of the data that is put in place, and of the data that
	/// was there, by service; `None` when it is not known.
	#[serde(default)]
	restored: BTreeMap<String, Option<Schema>>,
	#[serde(default)]
	replaced: BTreeMap<String, Option<Schema>>,
	/// It is being reversed, which cannot be turned around.
	undoing: bool,
	done: bool,
}

/// Data that is being replaced by a backup. The journal and what is at the
/// paths tell where it is, so it can go on or go back after an interruption:
///
/// 1. the backup is copied next to the path, as `PATH.noxi-restore-ID`. The
///    services still run: nothing of theirs is read or written.
/// 2. the units are stopped, and the two change places
/// 3. what was there is renamed to `PATH.noxi-replaced-ID`
///
/// Until the second step nothing has happened to the data, and going back
/// means to remove the copies. It is done before anything else is written,
/// because they can be what fills the disk.
#[derive(Debug)]
pub(crate) struct Restoration {
	places: Places,
	tree: Tree,
	journal: Journal,
	/// Held from the first change on.
	lock: Option<fs::File>,
}

fn beside(path: &Path, what: &str, id: &str) -> PathBuf {
	let mut name = path.as_os_str().to_owned();
	name.push(format!(".noxi-{what}-{id}"));
	name.into()
}

fn exists(path: &Path) -> bool {
	path.symlink_metadata().is_ok()
}

fn remove(path: &Path) -> io::Result<()> {
	match path.symlink_metadata() {
		Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
		Ok(_) => fs::remove_file(path),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(e) => Err(e),
	}
}

/// Whether the copy is still what the backup has.
fn is_copy(step: &Step, path: &Path) -> bool {
	digest(path, step.format).is_ok_and(|(digest, _)| digest == step.digest)
}

/// Whether what is at `path` is the copy that was made of the backup.
fn is_ours(step: &Step, path: &Path) -> bool {
	match step.inode {
		Some(inode) => path
			.symlink_metadata()
			.is_ok_and(|metadata| metadata.ino() == inode),
		// From a noxi that did not write it down.
		None => is_copy(step, path),
	}
}

/// What is put in place.
struct Wanted<'a> {
	current_system: &'a Path,
	tree: &'a Tree,
	backup: &'a Backup,
	services: &'a [String],
	/// The declared units of the running system that use the paths.
	users: BTreeMap<String, Vec<String>>,
	target: Option<&'a Path>,
}

/// Where the parts of a step are.
struct Parts {
	/// Where the service has its data.
	path: PathBuf,
	/// The copy of the backup, until it takes the place.
	new: PathBuf,
	/// The data that was there.
	old: PathBuf,
}

impl Restoration {
	/// Whether one was not finished.
	fn is_open(places: &Places) -> Result<bool, String> {
		let journal: Option<Journal> = read_json(&places.backups.join(JOURNAL))?;
		Ok(journal.is_some_and(|journal| !journal.done))
	}

	fn last(places: &Places, tree: &Tree) -> Result<Option<Self>, String> {
		Ok(
			read_json(&places.backups.join(JOURNAL))?.map(|journal| Restoration {
				places: places.clone(),
				tree: tree.clone(),
				journal,
				lock: None,
			}),
		)
	}

	fn save(&self) -> Result<(), String> {
		write_json(&self.places.backups.join(JOURNAL), &self.journal)
	}

	fn forget(&mut self) -> Result<(), String> {
		let path = self.places.backups.join(JOURNAL);
		remove(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
		self.journal.done = true;
		Ok(())
	}

	fn parts(&self, step: &Step) -> Parts {
		let path = self.places.physical(&step.path);
		Parts {
			new: beside(&path, "restore", &self.journal.id),
			old: beside(&path, "replaced", &self.journal.id),
			path,
		}
	}

	/// Whether nothing happened to the data at the path of a step.
	fn is_untouched(&self, step: &Step) -> bool {
		let Parts { path, new, old } = self.parts(step);
		if step.undone || exists(&old) {
			return false;
		}
		if step.copy.is_none() || !step.staged {
			return true;
		}
		if exists(&new) {
			return is_ours(step, &new);
		}
		// The copy is gone: it is in place, or somebody removed it.
		!exists(&path) || step.inode.is_some() && !is_ours(step, &path)
	}

	/// Take the lock, and look again at what another noxi did meanwhile.
	fn take(&mut self) -> Result<(), String> {
		if self.lock.is_none() {
			let lock = self.places.lock()?;
			let now =
				Self::last(&self.places, &self.tree)?.ok_or("the data was put back meanwhile")?;
			self.journal = now.journal;
			self.lock = Some(lock);
		}
		Ok(())
	}

	/// Stop the units, which may run again since, and those that the system
	/// `current_system` leads to has for the same paths.
	fn stop(
		&mut self,
		program: OsString,
		current_system: Option<&Path>,
	) -> Result<Stopped, String> {
		self.take()?;
		if let Some(running) = current_system.and_then(|link| fs::read_link(link).ok()) {
			let paths: Vec<PathBuf> = self
				.journal
				.steps
				.iter()
				.map(|step| step.path.clone())
				.collect();
			let resolve = |using: &BTreeMap<String, Vec<String>>| {
				pause::resolve(&program, using, &|unit| defines(&running, &self.tree, unit))
			};
			let units: Vec<_> = if self.journal.done {
				let using = users_of(&running, &self.tree, &paths)?;
				resolve(&using)?.into_values().collect()
			} else {
				// It is half way, and the units from its beginning are
				// known and can be stopped. A declaration that is not usable
				// now must not keep it there for good.
				let (declared, _) = declared_by(&running, &self.tree)?;
				users(&declared, &paths)
					.into_iter()
					.filter_map(|one| resolve(&BTreeMap::from([one])).ok())
					.flat_map(BTreeMap::into_values)
					.collect()
			};
			self.journal.units.extend(units.into_iter().flatten());
		}
		let stopped = Stopped::stop(
			&self.places,
			program,
			&self.journal.units,
			paused(&self.places)?,
		)?;
		self.journal
			.stopped
			.extend(stopped.paused.units.iter().cloned());
		self.save()?;
		Ok(stopped)
	}

	fn begin(places: &Places, wanted: &Wanted<'_>) -> Result<Self, String> {
		let backup = wanted.backup;
		let chosen: Vec<(&String, &Service)> = wanted
			.services
			.iter()
			.filter_map(|name| Some((name, backup.services.get(name)?)))
			.collect();
		let paths: Vec<PathBuf> = chosen
			.iter()
			.flat_map(|(_, service)| service.paths.iter().map(|path| path.path.clone()))
			.collect();
		places.check(&paths)?;
		let _guard = Guard::hold();
		let lock = places.lock()?;
		if Self::is_open(places)? {
			return Err(UNFINISHED.to_owned());
		}
		let program = units::service_manager(wanted.current_system)?;
		let running = fs::read_link(wanted.current_system)
			.map_err(|e| format!("cannot read {}: {e}", wanted.current_system.display()))?;
		// The backup has the units of the system that made it, and the
		// running system can have others for the same data.
		let mut using = wanted.users.clone();
		let mut resolved = BTreeSet::new();
		for (name, service) in &chosen {
			using
				.entry((*name).clone())
				.or_default()
				.extend(service.units.iter().cloned());
			if service.resolved {
				resolved.extend(service.units.iter().cloned());
			}
		}
		let units = pause::resolve(&program, &using, &|unit| {
			resolved.contains(unit)
				|| [
					Some(running.as_path()),
					wanted.target,
					Some(&backup.closure),
				]
				.into_iter()
				.flatten()
				.any(|system| defines(system, wanted.tree, unit))
		})?;
		let kept = Kept::load(places, &running, wanted.tree);
		let (declared, _) = declared_by(&running, wanted.tree)?;
		resume(places, &program)?;
		let mut restoration = Restoration {
			places: places.clone(),
			tree: wanted.tree.clone(),
			journal: Journal {
				version: VERSION,
				id: new_id(),
				backup: backup.id.clone(),
				target: wanted.target.map(Path::to_owned),
				stopped: BTreeSet::new(),
				units: units.into_values().flatten().collect(),
				steps: chosen
					.iter()
					.flat_map(|(_, service)| &service.paths)
					.map(|path| Step {
						path: path.path.clone(),
						copy: path.copy.clone(),
						digest: path.digest.clone(),
						format: path.format,
						exists: exists(&places.physical(&path.path)),
						staged: false,
						inode: None,
						undone: false,
					})
					.collect(),
				restored: chosen
					.iter()
					.map(|(name, service)| ((*name).clone(), service.schema.clone()))
					.collect(),
				replaced: chosen
					.iter()
					.map(|(name, _)| {
						let version = version_now(places, &kept, name, declared.get(*name), None);
						((*name).clone(), version.ok().flatten())
					})
					.collect(),
				undoing: false,
				done: false,
			},
			lock: Some(lock),
		};
		restoration.save()?;
		let done = restoration.stage().and_then(|()| {
			let stopped = restoration.stop(program.clone(), None)?;
			restoration.exchange(&stopped)
		});
		match done {
			Ok(()) => Ok(restoration),
			Err(e) => Err(match restoration.back_with(program, None) {
				Ok(_) => format!("{e}; the data is as it was"),
				Err(other) => format!(
					"{e}; the data could not be put back: {other}; `noxi system data undo` tries again"
				),
			}),
		}
	}

	/// Go on after an interruption. The units stay stopped until
	/// [`Restoration::finish`].
	fn forward(&mut self, current_system: &Path) -> Result<(), String> {
		let _guard = Guard::hold();
		self.take()?;
		self.stage()?;
		let stopped = self.stop(
			units::service_manager(current_system)?,
			Some(current_system),
		)?;
		self.exchange(&stopped)
	}

	/// Copy the backup next to the data, which takes the time and can fail.
	/// No unit has to be stopped for it.
	fn stage(&mut self) -> Result<(), String> {
		for at in 0..self.journal.steps.len() {
			let step = self.journal.steps[at].clone();
			let Parts { new, .. } = self.parts(&step);
			let Some(copy_in) = step.copy.as_ref().filter(|_| self.is_untouched(&step)) else {
				continue;
			};
			// One that was changed since it was made is not the backup.
			if step.staged && exists(&new) && is_copy(&step, &new) {
				continue;
			}
			let from = self.places.backups.join(&self.journal.backup).join(copy_in);
			remove(&new).map_err(|e| format!("cannot remove {}: {e}", new.display()))?;
			if step.staged {
				self.journal.steps[at].staged = false;
				self.save()?;
			}
			copy(&from, &new)?;
			verify(&from, &new, &step.digest, step.format)?;
			let metadata = new
				.symlink_metadata()
				.map_err(|e| format!("cannot read {}: {e}", new.display()))?;
			sync(new.parent().unwrap_or(Path::new("/")));
			self.journal.steps[at].inode = Some(metadata.ino());
			self.journal.steps[at].staged = true;
			self.save()?;
		}
		pause::interrupted()
	}

	/// Let the copies and the data change places. The units are stopped, and
	/// that is looked at right before.
	fn exchange(&mut self, stopped: &Stopped) -> Result<(), String> {
		let paths: Vec<PathBuf> = self
			.journal
			.steps
			.iter()
			.map(|step| step.path.clone())
			.collect();
		self.places.check(&paths)?;
		stopped.check()?;
		// The services ran until now, and can have made or removed it.
		for at in 0..self.journal.steps.len() {
			if self.is_untouched(&self.journal.steps[at]) {
				let Parts { path, .. } = self.parts(&self.journal.steps[at]);
				self.journal.steps[at].exists = exists(&path);
			}
		}
		self.save()?;
		pause::interrupted()?;
		for step in &self.journal.steps {
			let Parts { path, new, old } = self.parts(step);
			let failed = |e: io::Error| format!("cannot replace {}: {e}", step.path.display());
			if exists(&old) {
				// Between two renames.
				if exists(&new) && !exists(&path) {
					fs::rename(&new, &path).map_err(failed)?;
				}
			} else if step.copy.is_none() {
				if exists(&path) {
					fs::rename(&path, &old).map_err(failed)?;
				}
			} else if !step.exists {
				if exists(&new) {
					fs::rename(&new, &path).map_err(failed)?;
				} else if !exists(&path) {
					return Err(failed(io::Error::other(format!(
						"{} is gone",
						new.display()
					))));
				}
			} else if exists(&new) {
				if is_ours(step, &new) {
					match candidate::rename_with(&new, &path, libc::RENAME_EXCHANGE) {
						Ok(Some(())) => fs::rename(&new, &old).map_err(failed)?,
						Ok(None) => {
							fs::rename(&path, &old).map_err(failed)?;
							fs::rename(&new, &path).map_err(failed)?;
						}
						Err(e) => return Err(failed(e)),
					}
				} else {
					// They changed places already.
					fs::rename(&new, &old).map_err(failed)?;
				}
			} else if self.is_untouched(step) {
				return Err(failed(io::Error::other(format!(
					"{} is gone",
					new.display()
				))));
			}
			sync_dir(path.parent().unwrap_or(Path::new("/")));
		}
		Ok(())
	}

	/// Put the data back that was there. What was written to the restored
	/// copy meanwhile stays next to it, and its places are returned.
	pub fn back(&mut self, current_system: &Path) -> Result<Vec<PathBuf>, String> {
		self.back_with(
			units::service_manager(current_system)?,
			Some(current_system),
		)
	}

	fn back_with(
		&mut self,
		program: OsString,
		current_system: Option<&Path>,
	) -> Result<Vec<PathBuf>, String> {
		let _guard = Guard::hold();
		// This is the cleaning up, also after a signal.
		let _shield = pause::Shield::hold();
		self.take()?;
		// Our copy is only removed while it is still that.
		let id = self.journal.id.clone();
		let undone = |path: &Path| beside(path, "undone", &id);
		let give_up = |step: &Step, ours: &Path, path: &Path| -> io::Result<()> {
			if !step.staged || is_copy(step, ours) {
				return remove(ours);
			}
			fs::rename(ours, undone(path))
		};
		let kept = |restoration: &Self| -> Vec<PathBuf> {
			restoration
				.journal
				.steps
				.iter()
				.map(|step| undone(&restoration.places.physical(&step.path)))
				.filter(|path| exists(path))
				.collect()
		};
		if !self.journal.undoing
			&& self
				.journal
				.steps
				.iter()
				.all(|step| self.is_untouched(step))
		{
			// The data was not touched, so no unit is in the way. The space
			// is free before anything is written.
			for step in &self.journal.steps {
				let Parts { path, new, .. } = self.parts(step);
				if exists(&new) {
					give_up(step, &new, &path)
						.map_err(|e| format!("cannot remove {}: {e}", new.display()))?;
				}
			}
			let started = self.start(&program);
			self.forget()?;
			started?;
			return Ok(kept(self));
		}
		let mut stopped = self.stop(program, current_system)?;
		if !self.journal.undoing {
			self.journal.undoing = true;
			self.journal.done = false;
			self.save()?;
		}
		for at in 0..self.journal.steps.len() {
			let step = self.journal.steps[at].clone();
			if step.undone {
				continue;
			}
			let Parts { path, new, old } = self.parts(&step);
			let failed = |e: io::Error| format!("cannot put {} back: {e}", step.path.display());
			let give_up = |ours: &Path| give_up(&step, ours, &path).map_err(failed);
			if exists(&old) {
				if exists(&path) {
					give_up(&path)?;
				}
				fs::rename(&old, &path).map_err(failed)?;
				if exists(&new) {
					give_up(&new)?;
				}
			} else if step.exists && step.staged && exists(&new) && !is_ours(&step, &new) {
				// They changed places, and the last rename is missing.
				if exists(&path) {
					give_up(&path)?;
				}
				fs::rename(&new, &path).map_err(failed)?;
			} else if exists(&new) {
				give_up(&new)?;
			} else if !step.exists && step.staged && exists(&path) {
				give_up(&path)?;
			}
			sync_dir(path.parent().unwrap_or(Path::new("/")));
			self.journal.steps[at].undone = true;
			self.save()?;
		}
		stopped.also(&self.journal.stopped);
		let started = stopped.start(&self.places);
		// It cannot be undone twice. A unit that does not start is in the
		// other file now.
		self.forget()?;
		started?;
		Ok(kept(self))
	}

	/// Start what was stopped for this. A unit that does not run afterwards
	/// stays written down.
	fn start(&self, program: &OsString) -> Result<(), String> {
		let mut paused = paused(&self.places)?;
		paused.units.extend(self.journal.stopped.iter().cloned());
		paused.start(program)?;
		// They run, whether this can be written or not. What is written
		// already names more of them.
		let saved = self.places.save(&paused);
		if paused.broken.is_empty() {
			saved
		} else {
			Err(pause::describe(&paused.broken))
		}
	}

	/// The backup stays in place. Start the units that ran, except those
	/// the system does not have any more.
	pub fn finish(&mut self, current_system: &Path) -> Result<(), String> {
		self.journal.done = true;
		let saved = self.save();
		let started = self.start(&units::service_manager(current_system)?);
		saved.and(started)
	}

	/// The versions of the services' data now that the backup is in place,
	/// or now that it is `back`.
	fn versions(&self, back: bool) -> &BTreeMap<String, Option<Schema>> {
		if back {
			&self.journal.replaced
		} else {
			&self.journal.restored
		}
	}

	/// The activation of the system it is for is over. When that system
	/// `runs`, the backup stays; without its programs, its data is of no
	/// use and the other data goes back. Returns what to say about it, and
	/// whether it is a warning.
	pub fn conclude(&mut self, runs: bool, current_system: &Path) -> Vec<(bool, String)> {
		if runs {
			let mut notes = Vec::new();
			if let Err(e) = self.finish(current_system) {
				notes.push((true, format!("the restored data is in place, but: {e}")));
			}
			notes.extend(self.lines().into_iter().map(|line| (false, line)));
			return notes;
		}
		let note = match self.back(current_system) {
			Ok(kept) if kept.is_empty() => {
				"the system still runs as before, so its data was put back".to_owned()
			}
			Ok(kept) => format!(
				"the system still runs as before, so its data was put back; what was written meanwhile is in {}",
				kept.iter()
					.map(|path| path.display().to_string())
					.collect::<Vec<_>>()
					.join(", ")
			),
			Err(e) => {
				format!("the data could not be put back: {e}; `noxi system data undo` tries again")
			}
		};
		vec![(true, note)]
	}

	/// Where the data is that was replaced.
	pub fn replaced(&self) -> Vec<PathBuf> {
		self.journal
			.steps
			.iter()
			.map(|step| {
				beside(
					&self.places.physical(&step.path),
					"replaced",
					&self.journal.id,
				)
			})
			.filter(|path| exists(path))
			.collect()
	}

	pub fn json(&self) -> Value {
		json!({
			"backup": self.journal.backup,
			"paths": self.journal.steps.iter().map(|step| &step.path).collect::<Vec<_>>(),
			"replaced": self.replaced(),
		})
	}

	/// What a report says about it.
	pub fn lines(&self) -> Vec<String> {
		let mut lines = vec![format!(
			"the data of backup {} is in place",
			self.journal.backup
		)];
		lines.extend(
			self.replaced()
				.iter()
				.map(|path| format!("the data written since then is in {}", path.display())),
		);
		lines
	}
}

// After an interruption.

/// What a noxi that was killed left of its work on the data.
pub(crate) struct Leftover {
	places: Places,
	restoration: Option<Restoration>,
	/// Units that were stopped and not started again.
	paused: Paused,
}

impl Leftover {
	/// The error is also that of a noxi which is still at work. Units that
	/// run by now are not left over.
	pub fn find(current_system: &Path, tree: &Tree) -> Result<Option<Self>, String> {
		let places = Places::detect();
		let look = || -> Result<Option<(Option<Restoration>, Paused)>, String> {
			let restoration =
				Restoration::last(&places, tree)?.filter(|restoration| !restoration.journal.done);
			let paused = paused(&places)?;
			Ok((restoration.is_some() || !paused.is_empty()).then_some((restoration, paused)))
		};
		if look()?.is_none() {
			return Ok(None);
		}
		let _lock = places.lock()?;
		let Some((restoration, mut paused)) = look()? else {
			return Ok(None);
		};
		if let Ok(program) = units::service_manager(current_system) {
			paused.settle(&program)?;
		}
		if restoration.is_none() && paused.is_empty() {
			// It only repeats what was just seen, so it may fail.
			let _ = places.save(&paused);
			return Ok(None);
		}

		Ok(Some(Leftover {
			places,
			restoration,
			paused,
		}))
	}

	/// Whether completing it for the system `to` means to go on, and not
	/// to put the data back.
	pub fn goes_on(&self, to: Option<&Path>) -> bool {
		self.restoration.as_ref().is_none_or(|restoration| {
			let journal = &restoration.journal;
			!journal.undoing
				&& journal
					.target
					.as_deref()
					.is_none_or(|target| Some(target) == to)
		})
	}

	pub fn is_restoration(&self) -> bool {
		self.restoration.is_some()
	}

	pub fn describe(&self) -> String {
		let mut text = match &self.restoration {
			Some(restoration) if restoration.journal.undoing => format!(
				"undoing the restoration of backup {} was interrupted",
				restoration.journal.backup
			),
			Some(restoration) => format!(
				"restoring backup {} was interrupted",
				restoration.journal.backup
			),
			None if self.paused.partial.is_some() => {
				"making a backup of the data was interrupted".to_owned()
			}
			None if !self.paused.broken.is_empty() => {
				return format!(
					"after work on the data, {}",
					pause::describe(&self.paused.broken)
				);
			}
			None => "work on the data was interrupted".to_owned(),
		};
		if !self.paused.units.is_empty() {
			text.push_str(&format!(" with {} stopped", self.units().join(", ")));
		}
		if !self.paused.broken.is_empty() {
			text.push_str(&format!("; {}", pause::describe(&self.paused.broken)));
		}
		text
	}

	fn units(&self) -> Vec<&str> {
		self.paused.units.iter().map(String::as_str).collect()
	}

	/// What [`Leftover::settle`] does, in a few words.
	pub fn command(&self, on: bool) -> String {
		match &self.restoration {
			Some(_) if on => "finish restoring the data".to_owned(),
			Some(_) => "noxi system data undo".to_owned(),
			None if self.paused.units.is_empty() => "remove the incomplete backup".to_owned(),
			None => format!("systemctl start {}", self.units().join(" ")),
		}
	}

	/// Go on, or put the data back. A restoration that goes on is returned:
	/// its units stay stopped until it is finished or put back.
	pub fn settle(self, on: bool, current_system: &Path) -> Result<Option<Restoration>, String> {
		match self.restoration {
			Some(mut restoration) if on => {
				restoration.forward(current_system)?;
				Ok(Some(restoration))
			}
			Some(mut restoration) => restoration.back(current_system).map(|_| None),
			None => {
				let _guard = Guard::hold();
				let _lock = self.places.lock()?;
				let paused = resume(&self.places, &units::service_manager(current_system)?)?;
				if paused.broken.is_empty() {
					Ok(None)
				} else {
					Err(pause::describe(&paused.broken))
				}
			}
		}
	}

	/// [`Leftover::settle`] when no activation follows.
	pub fn complete(self, on: bool, current_system: &Path) -> Result<(), String> {
		match self.settle(on, current_system)? {
			Some(mut restoration) => restoration.finish(current_system),
			None => Ok(()),
		}
	}

	pub fn json(&self) -> Value {
		json!({
			"interrupted": match &self.restoration {
				Some(restoration) if restoration.journal.undoing => "undo",
				Some(_) => "restore",
				None => "backup",
			},
			"broken": self.paused.broken,
			"backup": self.restoration.as_ref().map(|it| &it.journal.backup),
			"paths": self.restoration.as_ref().map(|it| {
				it.journal.steps.iter().map(|step| &step.path).collect::<Vec<_>>()
			}),
			"stopped": self.units(),
		})
	}
}

// The command line.

struct Arguments {
	command: String,
	operands: Vec<String>,
	to: Option<u64>,
	dry_run: bool,
	/// Put data in place that the running system declares it cannot read.
	any_version: bool,
	options: Box<RebuildOptions>,
}

/// Why a command did nothing, or not all.
struct Failure {
	message: String,
	code: &'static str,
	help: Option<String>,
}

impl From<String> for Failure {
	fn from(message: String) -> Self {
		Failure {
			message,
			code: codes::DATA_BACKUP,
			help: None,
		}
	}
}

impl From<&str> for Failure {
	fn from(message: &str) -> Self {
		message.to_owned().into()
	}
}

fn parse(args: Vec<String>) -> Result<Option<Arguments>, String> {
	let mut args = args.into_iter();
	let command = match args.next() {
		Some(command) if matches!(command.as_str(), "--help" | "-h" | "help") => return Ok(None),
		Some(command) => command,
		None => return Err("missing command".to_owned()),
	};
	let (mut passed, mut operands) = (Vec::new(), Vec::new());
	let (mut to, mut dry_run, mut any_version) = (None, false, false);
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.ok_or_else(|| format!("flag '{arg}' requires an argument"))
		};
		match arg.as_str() {
			"--help" | "-h" => return Ok(None),
			"--json" => passed.push(arg),
			"--to" if command == "check" => {
				let number = value()?;
				to = Some(
					number
						.parse()
						.map_err(|_| format!("'{number}' is not a generation number"))?,
				);
			}
			"--dry-run" if command == "restore" => dry_run = true,
			"--any-version" if matches!(command.as_str(), "restore" | "undo") => {
				any_version = true;
			}
			"--profile" | "--profile-name" | "-p" => {
				let value = value()?;
				passed.extend([arg, value]);
			}
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			_ => operands.push(arg),
		}
	}
	let fits = match command.as_str() {
		"check" | "list" | "undo" => operands.is_empty(),
		"backup" => true,
		"restore" => !operands.is_empty(),
		"delete" => operands.len() == 1,
		other => return Err(format!("unknown command '{other}'")),
	};
	if !fits {
		return Err(format!("wrong number of arguments for '{command}'"));
	}
	Ok(Some(Arguments {
		command,
		operands,
		to,
		dry_run,
		any_version,
		options: rebuild::machine_options(passed)?,
	}))
}

/// Run `noxi system data`.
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
	let (value, lines, good) = match perform(&args) {
		Ok(done) => done,
		Err(failure) => {
			let mut diagnostic = Diagnostic::error(Some(failure.code), failure.message);
			if let Some(help) = failure.help {
				diagnostic = diagnostic.help(help);
			}
			let _ = write!(err, "{}", diagnostic.render(&Styling::for_stderr()));
			return ExitCode::FAILURE;
		}
	};
	let written = if args.options.json {
		writeln!(out, "{value}")
	} else {
		lines.iter().try_for_each(|line| writeln!(out, "{line}"))
	};
	if written.is_ok() && good {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

/// Changing data is root's to do, as an activation is.
pub(crate) fn permitted(options: &RebuildOptions) -> Result<(), String> {
	if options.euid == 0 || std::env::var_os(ROOT_ENV).is_some_and(|root| !root.is_empty()) {
		return Ok(());
	}
	Err(
		"the data of services belongs to them, so this must run as root; nothing was changed"
			.to_owned(),
	)
}

/// The same question as before a rollback, for data that is put under the
/// system that runs: what it declares that it cannot read stops here, and
/// what is not known is said.
fn gate(
	running: &Declarations,
	versions: &BTreeMap<String, Option<Schema>>,
	any_version: bool,
) -> Result<Vec<String>, Failure> {
	let (mut wrong, mut notes) = (Vec::new(), Vec::new());
	for (name, version) in versions {
		let Some(declaration) = running.get(name) else {
			notes.push(format!(
				"{name}: not known whether the running system reads this data; it declares none"
			));
			continue;
		};
		match version {
			Some(version) if declaration.reads(version) => {}
			Some(version) if !declaration.readable().is_empty() => wrong.push(format!(
				"the data of {name} would have version {version}, and the running system declares to read {}",
				declaration
					.readable()
					.iter()
					.map(|schema| schema.to_string())
					.collect::<Vec<_>>()
					.join(", ")
			)),
			_ => notes.push(format!(
				"{name}: not known whether the running system reads this data; nothing says which version it has"
			)),
		}
	}
	if wrong.is_empty() {
		return Ok(notes);
	}
	if any_version {
		notes.extend(wrong);
		return Ok(notes);
	}
	Err(Failure {
		message: format!("{}; nothing was changed", wrong.join("; ")),
		code: codes::DATA_INCOMPATIBLE,
		help: Some(
			"`noxi system rollback --restore-data` changes the system and its data together; --any-version goes on"
				.to_owned(),
		),
	})
}

fn perform(args: &Arguments) -> Result<(Value, Vec<String>, bool), Failure> {
	let options = &args.options;
	let places = Places::detect();
	let current_system = &options.current_system;
	let tree = options.builder.tree();
	let running = || {
		fs::read_link(current_system)
			.map_err(|e| format!("cannot read {}: {e}", current_system.display()))
	};
	// An activation stops and starts the same units.
	let alone = || {
		recovery::alone(
			rebuild::open_journal(&options.journal)
				.and_then(Result::ok)
				.as_ref(),
		)
	};
	match args.command.as_str() {
		"check" => {
			let profile = &options.profile;
			let (generations, current) =
				noxi_store::profiles::find_generations(profile).map_err(|e| e.to_string())?;
			let target = match args.to {
				Some(number) => generations.iter().find(|it| it.number == number),
				None => generations
					.iter()
					.rev()
					.find(|it| current.is_some_and(|current| it.number < current)),
			}
			.ok_or_else(|| {
				format!(
					"profile {} has no such generation to go back to",
					profile.display()
				)
			})?;
			let closure = fs::read_link(&target.path).map_err(|e| e.to_string())?;
			let journal = rebuild::open_journal(&options.journal).and_then(Result::ok);
			let check = check(&Question {
				target: &closure,
				current_system,
				journal: journal.as_ref(),
				tree: &tree,
			});
			let mut lines = vec![format!(
				"going back to generation {}, {}:",
				target.number,
				closure.display()
			)];
			lines.extend(check.lines().into_iter().map(|line| format!("  {line}")));
			if check.findings.is_empty() {
				lines.push("  no service declares data, and nothing was found that speaks against it; that is not evidence that it is compatible".to_owned());
			}
			if let Some((backup, _)) = &check.backup {
				lines.push(format!("backup: {}", backup.line()));
			}
			lines.extend(check.trouble.iter().cloned());
			let open = Restoration::is_open(&places);
			match &open {
				Ok(true) => lines.push(UNFINISHED.to_owned()),
				Ok(false) => {}
				Err(reason) => lines.push(format!(
					"not known whether restoring data was interrupted: {reason}"
				)),
			}
			let open = open.ok();
			let mut value = check.json();
			value["generation"] = json!(target.number);
			value["closure"] = json!(closure);
			value["restore_interrupted"] = json!(open);
			let good = check.with(&[Verdict::Incompatible]).is_empty() && open != Some(true);
			Ok((value, lines, good))
		}
		"list" => {
			let (backups, unusable) = list(&places)?;
			let mut lines: Vec<String> = backups.iter().map(Backup::line).collect();
			if lines.is_empty() {
				lines.push("no backups".to_owned());
			}
			lines.extend(
				unusable
					.iter()
					.map(|(name, reason)| format!("{name}: no usable backup, {reason}")),
			);
			let value = json!({
				"directory": places.backups,
				"backups": backups.iter().map(Backup::json).collect::<Vec<_>>(),
				"unusable": unusable
					.iter()
					.map(|(name, reason)| json!({ "name": name, "reason": reason }))
					.collect::<Vec<_>>(),
			});
			Ok((value, lines, true))
		}
		"backup" => {
			permitted(options)?;
			let running = running()?;
			let _alone = alone()?;
			let all = declarations(&running, &tree)?;
			let mut services = all.clone();
			if let Some(unknown) = args
				.operands
				.iter()
				.find(|name| !services.contains_key(*name))
			{
				return Err(format!("the running system declares no data of {unknown}").into());
			}
			if !args.operands.is_empty() {
				services.retain(|name, _| args.operands.contains(name));
			}
			if services.is_empty() {
				return Err("the running system declares no data".into());
			}
			let paths: Vec<PathBuf> = services
				.values()
				.flat_map(|service| service.paths.clone())
				.collect();
			let mut using = users(&all, &paths);
			for (name, declaration) in &services {
				using
					.entry(name.clone())
					.or_insert_with(|| declaration.units.clone());
			}
			let backup = back_up(
				&places,
				&Work {
					current_system,
					running: &running,
					next: None,
					tree: &tree,
					services: &services
						.into_iter()
						.map(|(name, declaration)| {
							let writer = Some(declaration.clone());
							(
								name,
								Due {
									declaration,
									writer,
								},
							)
						})
						.collect(),
					users: &using,
				},
			)?;
			Ok((backup.json(), vec![backup.line()], true))
		}
		"restore" => {
			let backup = get(&places, &args.operands[0])?;
			let mut services: Vec<String> = args.operands[1..].to_vec();
			if let Some(unknown) = services
				.iter()
				.find(|name| !backup.services.contains_key(*name))
			{
				return Err(format!("backup {} has no data of {unknown}", backup.id).into());
			}
			if services.is_empty() {
				services = backup.services.keys().cloned().collect();
			}
			let running = running()?;
			let versions: BTreeMap<String, Option<Schema>> = services
				.iter()
				.filter_map(|name| Some((name.clone(), backup.services.get(name)?)))
				.map(|(name, service)| (name, service.schema.clone()))
				.collect();
			let mut lines = gate(&declarations(&running, &tree)?, &versions, args.any_version)?;
			let paths: Vec<PathBuf> = services
				.iter()
				.filter_map(|name| backup.services.get(name))
				.flat_map(|service| service.paths.iter().map(|path| path.path.clone()))
				.collect();
			if args.dry_run {
				lines.extend(
					paths
						.iter()
						.map(|path| format!("would replace {}", path.display())),
				);
				let value = json!({ "backup": backup.id, "dry_run": true, "paths": paths });
				return Ok((value, lines, true));
			}
			permitted(options)?;
			let _alone = alone()?;
			let mut restoration = Restoration::begin(
				&places,
				&Wanted {
					current_system,
					tree: &tree,
					backup: &backup,
					services: &services,
					users: users_of(&running, &tree, &paths)?,
					target: None,
				},
			)?;
			let finished = restoration.finish(current_system);
			settle(&places, &running, &tree, restoration.versions(false))?;
			finished.map_err(|e| format!("the backup is in place, but: {e}"))?;
			lines.extend(restoration.lines());
			Ok((restoration.json(), lines, true))
		}
		"undo" => {
			permitted(options)?;
			let _alone = alone()?;
			let running = running()?;
			let mut last = Restoration::last(&places, &tree)?.ok_or("no data was restored")?;
			// One that was interrupted can be undone in any case.
			let declared = if last.journal.done {
				declarations(&running, &tree)?
			} else {
				declared_by(&running, &tree)?.0
			};
			let mut lines = gate(&declared, last.versions(true), args.any_version)?;
			let kept = last.back(current_system);
			if last.journal.done {
				settle(&places, &running, &tree, last.versions(true))?;
			}
			let kept = kept?;
			lines.push("the data is as it was before the restoration".to_owned());
			lines.extend(kept.iter().map(|path| {
				format!(
					"the restored data was written to and is in {}",
					path.display()
				)
			}));
			Ok((
				json!({ "undone": last.journal.backup, "kept": kept }),
				lines,
				true,
			))
		}
		_ => {
			permitted(options)?;
			let backup = get(&places, &args.operands[0])?;
			let _lock = places.lock()?;
			if Restoration::is_open(&places)? {
				return Err(UNFINISHED.into());
			}
			let dir = places.backups.join(&backup.id);
			// Without its manifest it would be a broken backup, if noxi is
			// killed. By this name the next one that works here removes it.
			let gone = places.backups.join(format!("{PARTIAL}{}", backup.id));
			remove(&gone).map_err(|e| format!("cannot remove {}: {e}", gone.display()))?;
			fs::rename(&dir, &gone).map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
			sync_dir(&places.backups);
			remove(&gone).map_err(|e| format!("cannot remove {}: {e}", gone.display()))?;
			Ok((
				json!({ "deleted": backup.id }),
				vec![format!("deleted backup {}", backup.id)],
				true,
			))
		}
	}
}

/// Only the owner may read the directory of a backup.
#[cfg(test)]
fn is_private(path: &Path) -> bool {
	path.metadata()
		.is_ok_and(|metadata| metadata.mode() & 0o077 == 0)
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::PermissionsExt;

	use super::*;

	struct Fixture {
		_dir: tempfile::TempDir,
		places: Places,
		systemctl: OsString,
	}

	fn fixture() -> Fixture {
		let dir = tempfile::tempdir().unwrap();
		let places = Places {
			root: dir.path().join("root"),
			backups: dir.path().join("backups"),
		};
		fs::create_dir_all(places.root.join("var/lib/app")).unwrap();
		let systemctl = dir.path().join("systemctl");
		fs::write(&systemctl, "#!/bin/sh\nexit 0\n").unwrap();
		fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o755)).unwrap();
		Fixture {
			_dir: dir,
			places,
			systemctl: systemctl.into(),
		}
	}

	#[test]
	fn a_declaration_cannot_name_a_directory_of_the_system() {
		let fixture = fixture();
		let check = |paths: &[&str]| {
			let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
			fixture.places.check(&paths)
		};
		assert_eq!(check(&["/var/lib/app", "/srv/www"]), Ok(()));
		for wrong in [
			"/",
			"/var/lib",
			"/var/spool",
			"/var/run/app",
			"/etc/nixos",
			"/lib/modules",
			"/nix/store",
			"/home",
			"/home/user",
			"var/lib/app",
			"/var/lib/app/../other",
		] {
			assert!(check(&[wrong]).is_err(), "{wrong}");
		}
		assert!(check(&["/var/lib/app", "/var/lib/app/db"]).is_err());
		assert!(check(&[]).is_err());
		// A link anywhere on the way, not only at the end.
		let link = fixture.places.root.join("var/lib/link");
		std::os::unix::fs::symlink("/etc", &link).unwrap();
		assert!(check(&["/var/lib/link"]).is_err());
		let error = check(&["/var/lib/link/shadow"]).unwrap_err();
		assert!(error.contains("leads through the link"), "{error}");
	}

	#[test]
	fn a_copy_needs_blocks_and_not_lengths() {
		let fixture = fixture();
		let dir = fixture.places.root.join("var/lib/app");
		for name in 0..400 {
			fs::write(dir.join(name.to_string()), "x").unwrap();
		}
		assert!(size(&dir).unwrap() >= 400 * 4096);
		let sparse = fixture.places.root.join("sparse");
		let file = fs::File::create(&sparse).unwrap();
		file.set_len(100 << 30).unwrap();
		std::os::unix::fs::FileExt::write_at(&file, b"data", 50 << 30).unwrap();
		drop(file);
		assert!(size(&sparse).unwrap() < 1 << 20);
		// Its holes are not read, and count as the zeros they stand for.
		let (first, bytes) = digest(&sparse, DIGEST).unwrap();
		assert_eq!(bytes, 100 << 30);
		let file = fs::OpenOptions::new().write(true).open(&sparse).unwrap();
		std::os::unix::fs::FileExt::write_at(&file, &[0; 8192], 1 << 30).unwrap();
		assert_eq!(digest(&sparse, DIGEST).unwrap().0, first);
		std::os::unix::fs::FileExt::write_at(&file, b"x", 1 << 30).unwrap();
		assert_ne!(digest(&sparse, DIGEST).unwrap().0, first);
	}

	#[test]
	fn a_copy_without_the_attributes_is_not_the_same() {
		let fixture = fixture();
		let file = fixture.places.root.join("file");
		fs::write(&file, "x").unwrap();
		let plain = digest(&file, DIGEST).unwrap().0;
		let path = std::ffi::CString::new(file.as_os_str().as_bytes()).unwrap();
		let set = |name: &std::ffi::CStr| {
			// SAFETY: all pointers are valid for the lengths passed.
			unsafe { libc::lsetxattr(path.as_ptr(), name.as_ptr(), b"v".as_ptr().cast(), 1, 0) }
		};
		if set(c"user.noxi") != 0 {
			// The file system of the test has none.
			return;
		}
		assert_ne!(digest(&file, DIGEST).unwrap().0, plain);
		// A backup of an earlier noxi is compared as that one did.
		assert_eq!(digest(&file, 1).unwrap().0, {
			fs::write(fixture.places.root.join("other"), "x").unwrap();
			digest(&fixture.places.root.join("other"), 1).unwrap().0
		});
	}

	/// The states an interruption can leave, each reached by hand.
	#[test]
	fn an_interrupted_restoration_goes_on_or_back_from_anywhere() {
		for stage in [
			"copied",
			"exchanged",
			"renamed",
			"between renames",
			"half undone",
		] {
			for (forward, changed) in [(true, false), (false, false), (true, true), (false, true)] {
				if stage == "half undone" && forward {
					continue;
				}
				let fixture = fixture();
				let places = &fixture.places;
				let path = places.physical(Path::new("/var/lib/app"));
				fs::write(path.join("db"), "old").unwrap();
				create_private(&places.backups.join("b")).unwrap();
				copy(&path, &places.backups.join("b/0")).unwrap();
				let copied = digest(&path, DIGEST).unwrap();
				assert!(is_private(&places.backups));
				fs::write(path.join("db"), "new").unwrap();
				let (new, old) = (
					beside(&path, "restore", "1"),
					beside(&path, "replaced", "1"),
				);
				copy(&places.backups.join("b/0"), &new).unwrap();
				let inode = new.symlink_metadata().unwrap().ino();
				// Somebody touched the copy: that it is one does not depend on
				// what is in it.
				if changed {
					fs::write(new.join("db"), "changed").unwrap();
				}
				match stage {
					"exchanged" => {
						candidate::rename_with(&new, &path, libc::RENAME_EXCHANGE)
							.unwrap()
							.unwrap();
					}
					"renamed" => {
						fs::rename(&path, &old).unwrap();
						fs::rename(&new, &path).unwrap();
					}
					"between renames" => fs::rename(&path, &old).unwrap(),
					// The data is still at the place of the copy.
					"half undone" => {
						fs::remove_dir_all(&new).unwrap();
						fs::rename(&path, &new).unwrap();
					}
					_ => {}
				}
				let mut restoration = Restoration {
					places: places.clone(),
					tree: Tree::default(),
					journal: Journal {
						version: VERSION,
						id: "1".to_owned(),
						backup: "b".to_owned(),
						target: None,
						stopped: BTreeSet::new(),
						units: BTreeSet::new(),
						steps: vec![Step {
							path: "/var/lib/app".into(),
							copy: Some("0".into()),
							digest: copied.0,
							format: DIGEST,
							exists: true,
							staged: true,
							inode: Some(inode),
							undone: false,
						}],
						restored: BTreeMap::new(),
						replaced: BTreeMap::new(),
						undoing: false,
						done: false,
					},
					lock: None,
				};
				restoration.save().unwrap();
				let db = |dir: &Path| fs::read_to_string(dir.join("db")).ok();
				if forward {
					restoration.take().unwrap();
					restoration.stage().unwrap();
					let stopped = restoration.stop(fixture.systemctl.clone(), None).unwrap();
					restoration.exchange(&stopped).unwrap();
					// Before the exchange the copy is made again.
					let expected = if changed && stage != "copied" {
						"changed"
					} else {
						"old"
					};
					assert_eq!(db(&path).as_deref(), Some(expected), "{stage}");
					assert_eq!(db(&old).as_deref(), Some("new"), "{stage}");
				} else {
					restoration
						.back_with(fixture.systemctl.clone(), None)
						.unwrap();
					assert_eq!(db(&path).as_deref(), Some("new"), "{stage}");
					assert!(!exists(&old), "{stage}");
				}
				assert!(!exists(&new), "{stage}");
			}
		}
	}
}
