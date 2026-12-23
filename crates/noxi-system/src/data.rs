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
//! stopped, the paths copied, the copy compared with the original, and the
//! units started again. A rollback can put that back: the current data
//! changes places with the copy and stays next to it. Data that is not
//! declared is read at most for its times, and never changed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::process::CommandExt;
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
use crate::rebuild::{self, RebuildOptions};
use crate::recovery;
use crate::snapshot::{self, SnapshotStore};
use crate::units::{self, Tree, UnitFile};

pub const USAGE: &str = "usage: noxi system data check [--to GENERATION] [--json]
       noxi system data backup [SERVICE...] [--json]
       noxi system data list [--json]
       noxi system data restore BACKUP [SERVICE...] [--dry-run] [--json]
       noxi system data undo [--json]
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
const PARTIAL: &str = ".partial-";
const VERSION: u32 = 1;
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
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

fn declarations(system: &Path, tree: &Tree) -> Result<Declarations, String> {
	let dir = system.join(DECLARATIONS);
	let mut found = Declarations::new();
	for file in tree
		.names(&dir)
		.map_err(|e| format!("cannot read {}: {e}", dir.display()))?
	{
		let Some(name) = file.strip_suffix(".json") else {
			continue;
		};
		let path = dir.join(&file);
		let declaration: Declaration = tree
			.read(&path)
			.map_err(|e| e.to_string())
			.and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
			.map_err(|e| format!("the declaration {} is not usable: {e}", path.display()))?;
		if declaration.version != VERSION {
			return Err(format!(
				"the declaration {} has version {}, and this noxi knows version {VERSION}",
				path.display(),
				declaration.version
			));
		}
		found.insert(name.to_owned(), declaration);
	}
	Ok(found)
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
	/// declaration must not move a directory of the system.
	fn check(&self, paths: &[PathBuf]) -> Result<(), String> {
		const WHOLE: [&str; 11] = [
			"/etc", "/nix", "/boot", "/efi", "/proc", "/sys", "/dev", "/run", "/bin", "/usr",
			"/sbin",
		];
		const SHARED: [&str; 14] = [
			"/",
			"/var",
			"/var/lib",
			"/var/log",
			"/var/cache",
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
		let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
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
			let physical = self.physical(path);
			if physical.starts_with(&self.backups) || self.backups.starts_with(&physical) {
				return refuse("has the backups in it, or is in them");
			}
			if physical.is_symlink() {
				return refuse("is a link; declare what it leads to");
			}
			if paths
				.iter()
				.any(|other| other != path && other.starts_with(path))
			{
				return refuse("has another declared path in it");
			}
			let mounted = mounts.lines().any(|line| {
				line.split(' ')
					.nth(4)
					.is_some_and(|at| Path::new(&at.replace("\\040", " ")).starts_with(&physical))
			});
			if mounted {
				return refuse(
					"is a mount point or has one in it, so it cannot be replaced as a whole",
				);
			}
		}
		Ok(())
	}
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

/// A digest of everything at `path`, with names, modes, owners and links,
/// and the bytes the files have.
fn digest(path: &Path) -> io::Result<(String, u64)> {
	fn add(path: &Path, name: &Path, hasher: &mut Sha256, bytes: &mut u64) -> io::Result<()> {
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
		if kind.is_dir() {
			let mut names = fs::read_dir(path)?
				.map(|entry| Ok(entry?.file_name()))
				.collect::<io::Result<Vec<OsString>>>()?;
			names.sort();
			for child in names {
				add(&path.join(&child), &name.join(&child), hasher, bytes)?;
			}
		} else if kind.is_file() {
			let mut content = Sha256::new();
			let mut file = fs::File::open(path)?;
			let mut buffer = vec![0; 256 * 1024];
			loop {
				match file.read(&mut buffer)? {
					0 => break,
					n => {
						content.update(&buffer[..n]);
						*bytes += n as u64;
					}
				}
			}
			hasher.update(content.finalize());
		} else if kind.is_socket() || kind.is_fifo() {
			hasher.update(b"special");
		}
		Ok(())
	}
	let (mut hasher, mut bytes) = (Sha256::new(), 0);
	add(path, Path::new(""), &mut hasher, &mut bytes)?;
	let digest = hasher
		.finalize()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect();
	Ok((digest, bytes))
}

/// The bytes of the files at `path`.
fn size(path: &Path) -> io::Result<u64> {
	let metadata = path.symlink_metadata()?;
	if !metadata.is_dir() {
		return Ok(metadata.len());
	}
	let mut sum = 0;
	for entry in fs::read_dir(path)? {
		sum += size(&entry?.path())?;
	}
	Ok(sum)
}

/// Copy `from` to `to` with everything a file has, and compare the two.
fn copy(from: &Path, to: &Path, expected: Option<&str>) -> Result<(String, u64), String> {
	let wrong = |e: io::Error| format!("cannot read {}: {e}", from.display());
	let needed = size(from).map_err(wrong)?;
	let parent = to.parent().unwrap_or(Path::new("/"));
	let free = boot_space::free(parent)
		.map_err(|e| format!("cannot tell the free space of {}: {e}", parent.display()))?;
	// Without the space, only a copy that shares the blocks can do.
	let reflink = if free < needed.saturating_add(needed / 20) {
		"--reflink=always"
	} else {
		"--reflink=auto"
	};
	let mut command = Command::new("cp");
	command
		.args(["-a", "-T", reflink, "--"])
		.arg(from)
		.arg(to)
		.env("LC_ALL", "C");
	// It must not go on writing after noxi was killed and the service runs
	// again.
	// SAFETY: `prctl` is async-signal-safe, and nothing else is called.
	unsafe {
		command.pre_exec(|| {
			if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 {
				Ok(())
			} else {
				Err(io::Error::last_os_error())
			}
		});
	}
	let output = command
		.output()
		.map_err(|e| format!("cannot run cp: {e}"))?;
	if !output.status.success() {
		return Err(if reflink == "--reflink=always" {
			format!(
				"{} has {} and {} has {} free",
				from.display(),
				format_bytes(needed),
				parent.display(),
				format_bytes(free)
			)
		} else {
			format!(
				"cannot copy {}: {}",
				from.display(),
				String::from_utf8_lossy(&output.stderr).trim()
			)
		});
	}
	let copied = digest(to).map_err(|e| format!("cannot read {}: {e}", to.display()))?;
	let original = match expected {
		Some(expected) => expected.to_owned(),
		None => digest(from).map_err(wrong)?.0,
	};
	if copied.0 != original {
		return Err(format!(
			"the copy of {} is not the same as the original",
			from.display()
		));
	}
	if let Ok(dir) = fs::File::open(parent) {
		// SAFETY: the descriptor is open for the duration of the call.
		unsafe {
			libc::syncfs(std::os::fd::AsRawFd::as_raw_fd(&dir));
		}
	}
	Ok(copied)
}

// Units.

/// The units noxi stopped, and the backup it was making. This is on disk
/// before they stop, so they are started again even when noxi is killed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Paused {
	version: u32,
	units: BTreeSet<String>,
	/// The incomplete copy, in the directory of the backups.
	partial: Option<String>,
}

impl Paused {
	fn load(places: &Places) -> Result<Option<Self>, String> {
		read_json(&places.backups.join(PAUSED))
	}

	fn save(&self, places: &Places) -> Result<(), String> {
		write_json(&places.backups.join(PAUSED), self)
	}

	fn clear(places: &Places) -> Result<(), String> {
		let path = places.backups.join(PAUSED);
		remove(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))
	}

	/// Start the units, except those that run and those the system does
	/// not have any more.
	fn start(&self, program: &OsString) -> Result<(), String> {
		if self.units.is_empty() {
			return Ok(());
		}
		let names: Vec<&String> = self.units.iter().collect();
		let states = recovery::show(program, &names)?;
		let units: Vec<String> = self
			.units
			.iter()
			.filter(|unit| {
				states
					.get(*unit)
					.is_none_or(|state| state.loaded && !state.is_active())
			})
			.cloned()
			.collect();
		systemctl(program, "start", &units)
	}
}

/// Start what an interrupted noxi left stopped, and remove the copy it did
/// not complete. The lock is held, and no restoration is open.
fn resume(places: &Places, program: &OsString) -> Result<(), String> {
	let Some(paused) = Paused::load(places)? else {
		return Ok(());
	};
	let started = paused.start(program);
	if let Some(partial) = paused
		.partial
		.filter(|name| name.starts_with(PARTIAL) && !name.contains('/'))
	{
		let path = places.backups.join(partial);
		remove(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
	}
	Paused::clear(places)?;
	started
}

/// The units of services, stopped while their data is copied or replaced.
struct Stopped {
	places: Places,
	program: OsString,
	/// Those that are started again.
	paused: Paused,
}

fn systemctl(program: &OsString, verb: &str, units: &[String]) -> Result<(), String> {
	if units.is_empty() {
		return Ok(());
	}
	let output = Command::new(program)
		.args(["--no-ask-password", verb])
		.args(units)
		.env("LC_ALL", "C")
		.output()
		.map_err(|e| format!("cannot run {}: {e}", program.display()))?;
	if output.status.success() {
		Ok(())
	} else {
		Err(format!(
			"systemctl {verb} {}: {}",
			units.join(" "),
			String::from_utf8_lossy(&output.stderr).trim()
		))
	}
}

impl Stopped {
	/// Stop those of `units` that run, for the copy `partial` if it is for
	/// one. What was stopped before and not started again is started with
	/// them.
	fn stop(
		places: &Places,
		program: OsString,
		units: &BTreeSet<String>,
		partial: Option<String>,
	) -> Result<Self, String> {
		let running = active(&program, units)?;
		let mut paused = Paused::load(places)?.unwrap_or_default();
		paused.version = VERSION;
		paused.units.extend(running.iter().cloned());
		paused.partial = partial.or(paused.partial);
		paused.save(places)?;
		let mut stopped = Stopped {
			places: places.clone(),
			program,
			paused,
		};
		if let Err(e) =
			systemctl(&stopped.program, "stop", &running).and_then(|()| stopped.check(units))
		{
			return Err(match stopped.start() {
				Ok(()) => e,
				Err(other) => format!("{e}; {other}"),
			});
		}
		Ok(stopped)
	}

	/// Whether they all still are.
	fn check(&self, units: &BTreeSet<String>) -> Result<(), String> {
		let running = active(&self.program, units)?;
		if running.is_empty() {
			return Ok(());
		}
		Err(format!(
			"{} started while the data was worked on; declare the socket or timer that starts it, too",
			running.join(", ")
		))
	}

	fn start(&mut self) -> Result<(), String> {
		let started = self.paused.start(&self.program);
		self.paused.units.clear();
		if self.paused.partial.is_some() {
			self.paused.save(&self.places)?;
		} else {
			Paused::clear(&self.places)?;
		}
		started
	}
}

fn active(program: &OsString, units: &BTreeSet<String>) -> Result<Vec<String>, String> {
	let names: Vec<&String> = units.iter().collect();
	let states = recovery::show(program, &names)?;
	Ok(units
		.iter()
		.filter(|unit| states.get(*unit).is_some_and(recovery::Unit::is_active))
		.cloned()
		.collect())
}

// Backups.

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Copied {
	path: PathBuf,
	/// Below the backup; `None` when there was nothing at `path`.
	copy: Option<PathBuf>,
	digest: String,
	bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Service {
	units: Vec<String>,
	schema: Option<Schema>,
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

/// The complete backups, oldest first.
fn list(places: &Places) -> Result<Vec<Backup>, String> {
	let entries = match fs::read_dir(&places.backups) {
		Ok(entries) => entries,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
		Err(e) => return Err(format!("cannot read {}: {e}", places.backups.display())),
	};
	let mut found = Vec::new();
	for entry in entries.flatten() {
		let name = entry.file_name();
		if name.as_encoded_bytes().first() != Some(&b'.') && entry.path().is_dir() {
			found.push(load(&entry.path())?);
		}
	}
	found.sort_by(|a: &Backup, b| a.id.cmp(&b.id));
	Ok(found)
}

fn get(places: &Places, id: &str) -> Result<Backup, String> {
	list(places)?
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

/// The version the data has: what its own file says, or else what the
/// system that writes it declares.
fn schema_now(places: &Places, declared: &[Option<&Declaration>]) -> Option<Schema> {
	declared
		.iter()
		.flatten()
		.filter_map(|declaration| declaration.schema_file.as_ref())
		.find_map(|file| fs::read_to_string(places.physical(file)).ok())
		.map(|text| Schema::Text(text.trim().to_owned()))
		.or_else(|| declared.first().copied().flatten()?.schema.clone())
}

fn same(a: &Schema, b: &Schema) -> bool {
	a.to_string() == b.to_string()
}

/// Copy the data of `services` as `closure` wrote it, with their units
/// stopped meanwhile.
fn back_up(
	places: &Places,
	current_system: &Path,
	closure: &Path,
	services: &Declarations,
) -> Result<Backup, String> {
	let paths: Vec<PathBuf> = services
		.values()
		.flat_map(|service| service.paths.clone())
		.collect();
	places.check(&paths)?;
	let _lock = places.lock()?;
	if Restoration::open(places)?.is_some() {
		return Err(UNFINISHED.to_owned());
	}
	let program = units::service_manager(current_system)?;
	resume(places, &program)?;
	let id = new_id();
	let name = format!("{PARTIAL}{id}");
	let partial = places.backups.join(&name);
	let units: BTreeSet<String> = services
		.values()
		.flat_map(|service| service.units.clone())
		.collect();
	let result = (|| {
		let mut stopped = Stopped::stop(places, program, &units, Some(name))?;
		let copied: Result<Backup, String> = (|| {
			create_private(&partial)?;
			let mut backup = Backup {
				version: VERSION,
				id: id.clone(),
				created_at: snapshot::rfc3339(SystemTime::now()),
				closure: closure.to_owned(),
				services: BTreeMap::new(),
			};
			for (at, (name, declaration)) in services.iter().enumerate() {
				let mut paths = Vec::new();
				for (number, path) in declaration.paths.iter().enumerate() {
					let from = places.physical(path);
					if from.symlink_metadata().is_err() {
						paths.push(Copied {
							path: path.clone(),
							copy: None,
							digest: String::new(),
							bytes: 0,
						});
						continue;
					}
					let to = PathBuf::from(format!("{at}-{number}"));
					let (digest, bytes) = copy(&from, &partial.join(&to), None)?;
					paths.push(Copied {
						path: path.clone(),
						copy: Some(to),
						digest,
						bytes,
					});
				}
				backup.services.insert(
					name.clone(),
					Service {
						units: declaration.units.clone(),
						schema: schema_now(places, &[Some(declaration)]),
						paths,
					},
				);
			}
			stopped.check(&units)?;
			Ok(backup)
		})();
		// They run again whatever happened.
		let started = stopped.start();
		let backup = copied?;
		started?;
		let json = serde_json::to_vec_pretty(&backup).map_err(|e| e.to_string())?;
		let to = places.backups.join(&id);
		snapshot::write_atomic(&partial.join(MANIFEST), &json).map_err(|e| e.to_string())?;
		fs::rename(&partial, &to).map_err(|e| format!("cannot write {}: {e}", to.display()))?;
		sync_dir(&places.backups);
		Ok(backup)
	})();
	if result.is_err() {
		// Only this incomplete copy is in it.
		let _ = remove(&partial);
	}
	// The units had their turn, whether they started or not.
	let _ = Paused::clear(places);
	result
}

/// What a switch does about the data.
#[derive(Clone, Debug, Default)]
pub(crate) struct BeforeSwitch {
	services: Declarations,
	closure: PathBuf,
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
		let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
		let mut services = Declarations::new();
		for name in names {
			let (was, will) = (old.get(name), new.get(name));
			let when = was.max_by_when(will);
			let changes = match (
				schema_now(&places, &[was, will]),
				will.and_then(|will| will.schema.as_ref()),
			) {
				(Some(now), Some(next)) => !same(&now, next),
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
				let mut declaration = declaration.clone();
				if let Some(will) = will {
					for unit in &will.units {
						if !declaration.units.contains(unit) {
							declaration.units.push(unit.clone());
						}
					}
				}
				services.insert(name.clone(), declaration);
			}
		}
		Ok(BeforeSwitch {
			services,
			closure: running.to_owned(),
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
			current_system,
			&self.closure,
			&self.services,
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
}

/// What is known about the data, before a rollback.
#[derive(Clone, Debug, Default)]
pub(crate) struct Check {
	findings: Vec<Finding>,
	/// The backup of the data as the target left it.
	backup: Option<Backup>,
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
pub(crate) fn check(question: &Question<'_>) -> Result<Check, String> {
	let Ok(running) = fs::read_link(question.current_system) else {
		return Ok(Check::default());
	};
	if running == question.target {
		return Ok(Check::default());
	}
	let places = Places::detect();
	let since = since(question);
	let mut findings = Vec::new();
	let mut unreadable = |system: &Path| match declarations(system, question.tree) {
		Ok(declarations) => declarations,
		Err(reason) => {
			findings.push(Finding {
				service: "declarations".to_owned(),
				verdict: Verdict::Unknown,
				declared: false,
				reasons: vec![reason],
			});
			Declarations::new()
		}
	};
	let (now, then) = (unreadable(&running), unreadable(question.target));
	let names: BTreeSet<&String> = now.keys().chain(then.keys()).collect();
	for name in names {
		findings.push(declared(
			&places,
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
		});
	}
	let backup = list(&places)?
		.into_iter()
		.rev()
		.find(|backup| backup.closure == question.target);
	Ok(Check { findings, backup })
}

fn declared(
	places: &Places,
	name: &str,
	now: Option<&Declaration>,
	then: Option<&Declaration>,
	since: Option<SystemTime>,
) -> Finding {
	let mut reasons = Vec::new();
	let verdict = match then {
		None => {
			reasons.push("the target does not declare which data it reads".to_owned());
			Verdict::Unknown
		}
		Some(then) => {
			let reads: Vec<&Schema> = match &then.reads {
				Some(reads) => reads.iter().collect(),
				None => then.schema.iter().collect(),
			};
			// The file the target would read decides, then the running one's.
			let file = [
				then.schema_file.as_ref(),
				now.and_then(|now| now.schema_file.as_ref()),
			];
			let has = file
				.into_iter()
				.flatten()
				.find_map(|file| fs::read_to_string(places.physical(file)).ok())
				.map(|text| Schema::Text(text.trim().to_owned()))
				.or_else(|| now?.schema.clone());
			let text = |schemas: &[&Schema]| {
				schemas
					.iter()
					.map(|schema| schema.to_string())
					.collect::<Vec<_>>()
					.join(", ")
			};
			match has {
				None => {
					reasons.push("nothing says which version the data has".to_owned());
					Verdict::Unknown
				}
				Some(_) if reads.is_empty() => {
					reasons.push("the target does not declare which versions it reads".to_owned());
					Verdict::Unknown
				}
				Some(has) if reads.iter().any(|reads| same(reads, &has)) => {
					reasons.push(format!(
						"the data has version {has}, which the target declares to read"
					));
					Verdict::Compatible
				}
				Some(has) => {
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
		&& now.paths != then.paths
	{
		reasons.push("the two systems keep it in different places, so what was written since is not where the target looks".to_owned());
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
			"backup": self.backup.as_ref().map(Backup::json),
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
	restore: Option<(Backup, Vec<String>)>,
}

pub(crate) fn prepare(question: &Question<'_>, policy: Policy) -> Result<Prepared, Refusal> {
	let refuse = |message: String, help: &str| Refusal {
		message,
		help: help.to_owned(),
	};
	let check = match check(question) {
		Ok(check) => check,
		// Nothing is known, which is no reason to stay on a broken system.
		Err(reason) if !policy.restore => Check {
			findings: vec![Finding {
				service: "backups".to_owned(),
				verdict: Verdict::Unknown,
				declared: false,
				reasons: vec![reason],
			}],
			backup: None,
		},
		Err(reason) => return Err(refuse(reason, "--keep-data goes on without it")),
	};
	let incompatible = check.with(&[Verdict::Incompatible]);
	if !policy.restore {
		if policy.keep || incompatible.is_empty() {
			return Ok(Prepared {
				check,
				restore: None,
			});
		}
		let message = format!(
			"the target declares that it cannot read the data of {} as it is now",
			incompatible.join(", ")
		);
		let covered = |backup: &Backup| {
			incompatible
				.iter()
				.all(|service| backup.services.contains_key(*service))
		};
		let help = match check.backup.as_ref().filter(|backup| covered(backup)) {
			Some(backup) => format!(
				"--restore-data puts back the backup of {} and keeps the current data next to it; --keep-data goes on with the data as it is",
				backup.created_at
			),
			None => "there is no backup from when that system ran; --keep-data goes on with the data as it is".to_owned(),
		};
		return Err(refuse(message, &help));
	}
	let Some(backup) = check.backup.clone() else {
		return Err(refuse(
			"there is no backup of the data from when that system ran".to_owned(),
			"`noxi system data list` shows the backups; --keep-data goes on with the data as it is",
		));
	};
	let missing: Vec<&str> = incompatible
		.iter()
		.copied()
		.filter(|service| !backup.services.contains_key(*service))
		.collect();
	if !missing.is_empty() {
		return Err(refuse(
			format!(
				"backup {} does not have the data of {}",
				backup.id,
				missing.join(", ")
			),
			"--keep-data goes on with the data as it is",
		));
	}
	let compatible = check.with(&[Verdict::Compatible]);
	let services: Vec<String> = backup
		.services
		.keys()
		.filter(|service| !compatible.contains(&service.as_str()))
		.cloned()
		.collect();
	Ok(Prepared {
		check,
		restore: (!services.is_empty()).then_some((backup, services)),
	})
}

impl Prepared {
	pub fn restores(&self) -> Option<String> {
		self.restore
			.as_ref()
			.map(|(backup, services)| format!("{} from backup {}", services.join(", "), backup.id))
	}

	/// Stop the services and put their backup in place for `target`.
	pub fn apply(
		&self,
		current_system: &Path,
		target: &Path,
	) -> Result<Option<Restoration>, String> {
		let Some((backup, services)) = &self.restore else {
			return Ok(None);
		};
		Restoration::begin(
			&Places::detect(),
			current_system,
			backup,
			services,
			Some(target),
		)
		.map(Some)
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
	/// There is something at `path` that is kept.
	exists: bool,
	/// The copy next to `path` is complete.
	staged: bool,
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
	/// It is being reversed, which cannot be turned around.
	undoing: bool,
	done: bool,
}

/// Data that is being replaced by a backup. The journal and what is at the
/// paths tell where it is, so it can go on or go back after an interruption:
///
/// 1. the backup is copied next to the path, as `PATH.noxi-restore-ID`
/// 2. the two change places
/// 3. what was there is renamed to `PATH.noxi-replaced-ID`
#[derive(Debug)]
pub(crate) struct Restoration {
	places: Places,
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

fn is_copy(step: &Step, path: &Path) -> bool {
	digest(path).is_ok_and(|(digest, _)| digest == step.digest)
}

impl Restoration {
	/// The restoration that was not finished.
	fn open(places: &Places) -> Result<Option<Self>, String> {
		Ok(Self::last(places)?.filter(|restoration| !restoration.journal.done))
	}

	fn last(places: &Places) -> Result<Option<Self>, String> {
		Ok(
			read_json(&places.backups.join(JOURNAL))?.map(|journal| Restoration {
				places: places.clone(),
				journal,
				lock: None,
			}),
		)
	}

	fn save(&self) -> Result<(), String> {
		write_json(&self.places.backups.join(JOURNAL), &self.journal)
	}

	/// Take the lock and stop the units, which may run again since.
	fn stop(&mut self, program: OsString) -> Result<Stopped, String> {
		if self.lock.is_none() {
			let lock = self.places.lock()?;
			let now = Self::last(&self.places)?.ok_or("the data was put back meanwhile")?;
			self.journal = now.journal;
			self.lock = Some(lock);
		}
		let stopped = Stopped::stop(&self.places, program, &self.journal.units, None)?;
		self.journal
			.stopped
			.extend(stopped.paused.units.iter().cloned());
		self.save()?;
		Ok(stopped)
	}

	fn begin(
		places: &Places,
		current_system: &Path,
		backup: &Backup,
		services: &[String],
		target: Option<&Path>,
	) -> Result<Self, String> {
		let lock = places.lock()?;
		if Self::open(places)?.is_some() {
			return Err(UNFINISHED.to_owned());
		}
		let chosen: Vec<&Service> = services
			.iter()
			.filter_map(|name| backup.services.get(name))
			.collect();
		let paths: Vec<PathBuf> = chosen
			.iter()
			.flat_map(|service| service.paths.iter().map(|path| path.path.clone()))
			.collect();
		places.check(&paths)?;
		let units: BTreeSet<String> = chosen
			.iter()
			.flat_map(|service| service.units.clone())
			.collect();
		let program = units::service_manager(current_system)?;
		resume(places, &program)?;
		let mut stopped = Stopped::stop(places, program, &units, None)?;
		let mut restoration = Restoration {
			places: places.clone(),
			journal: Journal {
				version: VERSION,
				id: new_id(),
				backup: backup.id.clone(),
				target: target.map(Path::to_owned),
				stopped: stopped.paused.units.clone(),
				units,
				steps: chosen
					.iter()
					.flat_map(|service| &service.paths)
					.map(|path| Step {
						path: path.path.clone(),
						copy: path.copy.clone(),
						digest: path.digest.clone(),
						exists: exists(&places.physical(&path.path)),
						staged: false,
						undone: false,
					})
					.collect(),
				undoing: false,
				done: false,
			},
			lock: Some(lock),
		};
		if let Err(e) = restoration.save() {
			let _ = stopped.start();
			return Err(e);
		}
		match restoration.replace(&stopped) {
			Ok(()) => Ok(restoration),
			Err(e) => Err(match restoration.back(current_system) {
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
		let stopped = self.stop(units::service_manager(current_system)?)?;
		self.replace(&stopped)
	}

	/// Do what is left to do.
	fn replace(&mut self, stopped: &Stopped) -> Result<(), String> {
		let id = self.journal.id.clone();
		// All copies first, which takes the time and can fail.
		for at in 0..self.journal.steps.len() {
			let step = self.journal.steps[at].clone();
			let path = self.places.physical(&step.path);
			let (new, old) = (
				beside(&path, "restore", &id),
				beside(&path, "replaced", &id),
			);
			let Some(copy_in) = step.copy.filter(|_| !step.staged && !exists(&old)) else {
				continue;
			};
			let from = self.places.backups.join(&self.journal.backup).join(copy_in);
			remove(&new).map_err(|e| format!("cannot remove {}: {e}", new.display()))?;
			copy(&from, &new, Some(&step.digest))?;
			self.journal.steps[at].staged = true;
			self.save()?;
		}
		stopped.check(&self.journal.units)?;
		for step in &self.journal.steps {
			let path = self.places.physical(&step.path);
			let (new, old) = (
				beside(&path, "restore", &id),
				beside(&path, "replaced", &id),
			);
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
				}
			} else if exists(&new) {
				if is_copy(step, &new) {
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
			}
			sync_dir(path.parent().unwrap_or(Path::new("/")));
		}
		Ok(())
	}

	/// Put the data back that was there. What was written to the restored
	/// copy meanwhile stays next to it, and its places are returned.
	pub fn back(&mut self, current_system: &Path) -> Result<Vec<PathBuf>, String> {
		self.back_with(units::service_manager(current_system)?)
	}

	fn back_with(&mut self, program: OsString) -> Result<Vec<PathBuf>, String> {
		let mut stopped = self.stop(program)?;
		if !self.journal.undoing {
			self.journal.undoing = true;
			self.journal.done = false;
			self.save()?;
		}
		let id = self.journal.id.clone();
		let undone = |step: &Step| beside(&self.places.physical(&step.path), "undone", &id);
		let places: Vec<PathBuf> = self.journal.steps.iter().map(undone).collect();
		for (at, undone) in places.iter().enumerate() {
			let step = self.journal.steps[at].clone();
			if step.undone {
				continue;
			}
			let path = self.places.physical(&step.path);
			let (new, old) = (
				beside(&path, "restore", &id),
				beside(&path, "replaced", &id),
			);
			let failed = |e: io::Error| format!("cannot put {} back: {e}", step.path.display());
			// Our copy is only removed while it is still that.
			let give_up = |ours: &Path| -> io::Result<()> {
				if ours == new && !step.staged || is_copy(&step, ours) {
					return remove(ours);
				}
				fs::rename(ours, undone)
			};
			if exists(&old) {
				if exists(&path) {
					give_up(&path).map_err(failed)?;
				}
				fs::rename(&old, &path).map_err(failed)?;
				if exists(&new) {
					give_up(&new).map_err(failed)?;
				}
			} else if step.exists && step.staged && exists(&new) && !is_copy(&step, &new) {
				// They changed places, and the last rename is missing.
				if exists(&path) {
					give_up(&path).map_err(failed)?;
				}
				fs::rename(&new, &path).map_err(failed)?;
			} else if exists(&new) {
				give_up(&new).map_err(failed)?;
			} else if !step.exists && step.staged && exists(&path) {
				give_up(&path).map_err(failed)?;
			}
			sync_dir(path.parent().unwrap_or(Path::new("/")));
			self.journal.steps[at].undone = true;
			self.save()?;
		}
		// It cannot be undone twice.
		let path = self.places.backups.join(JOURNAL);
		fs::remove_file(&path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
		self.journal.done = true;
		stopped.paused.units.extend(self.journal.stopped.clone());
		stopped.start()?;
		Ok(places.into_iter().filter(|path| exists(path)).collect())
	}

	/// The backup stays in place. Start the units that ran, except those
	/// the system does not have any more.
	pub fn finish(&mut self, current_system: &Path) -> Result<(), String> {
		self.journal.done = true;
		self.save()?;
		let program = units::service_manager(current_system)?;
		let mut paused = Paused::load(&self.places)?.unwrap_or_default();
		paused.units.extend(self.journal.stopped.iter().cloned());
		let started = paused.start(&program);
		Paused::clear(&self.places)?;
		started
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
	/// The error is also that of a noxi which is still at work.
	pub fn find() -> Result<Option<Self>, String> {
		let places = Places::detect();
		let restoration = Restoration::open(&places)?;
		let paused = Paused::load(&places)?;
		if restoration.is_none() && paused.is_none() {
			return Ok(None);
		}
		places.lock()?;
		Ok(Some(Leftover {
			places,
			restoration,
			paused: paused.unwrap_or_default(),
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
			None => "work on the data was interrupted".to_owned(),
		};
		if !self.paused.units.is_empty() {
			text.push_str(&format!(" with {} stopped", self.units().join(", ")));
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
				let _lock = self.places.lock()?;
				resume(&self.places, &units::service_manager(current_system)?).map(|()| None)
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
	options: Box<RebuildOptions>,
}

fn parse(args: Vec<String>) -> Result<Option<Arguments>, String> {
	let mut args = args.into_iter();
	let command = match args.next() {
		Some(command) if matches!(command.as_str(), "--help" | "-h" | "help") => return Ok(None),
		Some(command) => command,
		None => return Err("missing command".to_owned()),
	};
	let (mut passed, mut operands) = (Vec::new(), Vec::new());
	let (mut to, mut dry_run) = (None, false);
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
		Err(message) => {
			let diagnostic = Diagnostic::error(Some(codes::DATA_BACKUP), message);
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

fn perform(args: &Arguments) -> Result<(Value, Vec<String>, bool), String> {
	let options = &args.options;
	let places = Places::detect();
	let current_system = &options.current_system;
	let tree = options.builder.tree();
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
			})?;
			let mut lines = vec![format!(
				"going back to generation {}, {}:",
				target.number,
				closure.display()
			)];
			lines.extend(check.lines().into_iter().map(|line| format!("  {line}")));
			if check.findings.is_empty() {
				lines.push("  no service declares data, and nothing was found that speaks against it; that is not evidence that it is compatible".to_owned());
			}
			if let Some(backup) = &check.backup {
				lines.push(format!("backup: {}", backup.line()));
			}
			let open = Restoration::open(&places)?.is_some();
			if open {
				lines.push(UNFINISHED.to_owned());
			}
			let mut value = check.json();
			value["generation"] = json!(target.number);
			value["closure"] = json!(closure);
			value["restore_interrupted"] = json!(open);
			let good = check.with(&[Verdict::Incompatible]).is_empty() && !open;
			Ok((value, lines, good))
		}
		"list" => {
			let backups = list(&places)?;
			let mut lines: Vec<String> = backups.iter().map(Backup::line).collect();
			if lines.is_empty() {
				lines.push("no backups".to_owned());
			}
			let value = json!({
				"directory": places.backups,
				"backups": backups.iter().map(Backup::json).collect::<Vec<_>>(),
			});
			Ok((value, lines, true))
		}
		"backup" => {
			permitted(options)?;
			let running = fs::read_link(current_system)
				.map_err(|e| format!("cannot read {}: {e}", current_system.display()))?;
			let mut services = declarations(&running, &tree)?;
			if let Some(unknown) = args
				.operands
				.iter()
				.find(|name| !services.contains_key(*name))
			{
				return Err(format!("the running system declares no data of {unknown}"));
			}
			if !args.operands.is_empty() {
				services.retain(|name, _| args.operands.contains(name));
			}
			if services.is_empty() {
				return Err("the running system declares no data".to_owned());
			}
			let backup = back_up(&places, current_system, &running, &services)?;
			Ok((backup.json(), vec![backup.line()], true))
		}
		"restore" => {
			let backup = get(&places, &args.operands[0])?;
			let mut services: Vec<String> = args.operands[1..].to_vec();
			if let Some(unknown) = services
				.iter()
				.find(|name| !backup.services.contains_key(*name))
			{
				return Err(format!("backup {} has no data of {unknown}", backup.id));
			}
			if services.is_empty() {
				services = backup.services.keys().cloned().collect();
			}
			if args.dry_run {
				let paths: Vec<&PathBuf> = services
					.iter()
					.filter_map(|name| backup.services.get(name))
					.flat_map(|service| service.paths.iter().map(|path| &path.path))
					.collect();
				let lines = paths
					.iter()
					.map(|path| format!("would replace {}", path.display()))
					.collect();
				let value = json!({ "backup": backup.id, "dry_run": true, "paths": paths });
				return Ok((value, lines, true));
			}
			permitted(options)?;
			let mut restoration =
				Restoration::begin(&places, current_system, &backup, &services, None)?;
			restoration.finish(current_system)?;
			Ok((restoration.json(), restoration.lines(), true))
		}
		"undo" => {
			permitted(options)?;
			let mut last = Restoration::last(&places)?.ok_or("no data was restored")?;
			let kept = last.back(current_system)?;
			let mut lines = vec!["the data is as it was before the restoration".to_owned()];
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
			if Restoration::open(&places)?.is_some() {
				return Err(UNFINISHED.to_owned());
			}
			let dir = places.backups.join(&backup.id);
			fs::remove_dir_all(&dir)
				.map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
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
			"/etc/nixos",
			"/nix/store",
			"/home",
			"var/lib/app",
			"/var/lib/app/../other",
		] {
			assert!(check(&[wrong]).is_err(), "{wrong}");
		}
		assert!(check(&["/var/lib/app", "/var/lib/app/db"]).is_err());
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
			for forward in [true, false] {
				if stage == "half undone" && forward {
					continue;
				}
				let fixture = fixture();
				let places = &fixture.places;
				let path = places.physical(Path::new("/var/lib/app"));
				fs::write(path.join("db"), "old").unwrap();
				create_private(&places.backups.join("b")).unwrap();
				let copied = copy(&path, &places.backups.join("b/0"), None).unwrap();
				assert!(is_private(&places.backups));
				fs::write(path.join("db"), "new").unwrap();
				let (new, old) = (
					beside(&path, "restore", "1"),
					beside(&path, "replaced", "1"),
				);
				copy(&places.backups.join("b/0"), &new, None).unwrap();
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
							exists: true,
							staged: true,
							undone: false,
						}],
						undoing: false,
						done: false,
					},
					lock: None,
				};
				restoration.save().unwrap();
				let db = |dir: &Path| fs::read_to_string(dir.join("db")).ok();
				if forward {
					let stopped = restoration.stop(fixture.systemctl.clone()).unwrap();
					restoration.replace(&stopped).unwrap();
					assert_eq!(db(&path).as_deref(), Some("old"), "{stage}");
					assert_eq!(db(&old).as_deref(), Some("new"), "{stage}");
				} else {
					restoration.back_with(fixture.systemctl.clone()).unwrap();
					assert_eq!(db(&path).as_deref(), Some("new"), "{stage}");
					assert!(!exists(&old), "{stage}");
				}
				assert!(!exists(&new), "{stage}");
			}
		}
	}
}
