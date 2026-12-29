//! Running commands in the sandbox of a build that failed.
//!
//! A build that keeps its directory on failure also leaves a [`Record`] of
//! its sandbox in `STATE_DIR/noxi-replay`, with the outputs it had begun. The
//! kept directory `nix-PID-N` holds only what CppNix leaves there. A builder
//! can write to its build directory, so nothing in that is taken for a
//! record, and the record is written once the builder's processes are gone.
//!
//! [`prepare`] sets the same sandbox up again over copies, so replaying does
//! not change what was kept. What the sandbox can reach, its mounts, network,
//! user and privileges, follows from the derivation and the settings as they
//! are now. The record only says how that differs from the build, and what ran
//! inside.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use nix_compat::store_path::{StorePath, store_dir};
use noxi_store::Store;
use serde_json::{Map, Value, json};

use crate::error::{BuildError, Result};
use crate::interrupt::interrupted;
use crate::local::{build_options, closure, sandbox_binds};
use crate::sandbox::{self, Bind, ExitStatus, SandboxSpec};
use crate::settings::BuildSettings;

/// The directory of the records in the state directory.
const RECORDS: &str = "noxi-replay";
const RECORD: &str = "record.json";
/// What earlier versions wrote into the kept directory itself.
const OLD_RECORD: &str = "noxi-replay.json";
const OUTPUTS: &str = "outputs";
const VARIABLES: &str = "env-vars";
/// The files that noxi gave the builder in its build directory.
const START: &str = "start";
const ATTRIBUTES: &str = ".attrs.sh";
const ATTRIBUTES_JSON: &str = ".attrs.json";
const VERSION: u64 = 3;
/// The records that can still be read. Version 2 had the device number of the
/// kept directory in its identity, which is not used, and not the names of
/// the derivations that a resolved one comes from.
const READABLE: std::ops::RangeInclusive<u64> = 2..=VERSION;
/// What the names of the directories for replays start with, how many letters
/// and digits follow, and the file that is locked in them while they are used.
/// It also says which directory it was made for.
const REPLAY_PREFIX: &str = "noxi-replay-";
const REPLAY_RANDOM: usize = 6;
const LOCK: &str = "lock";
/// Why failed builds of this process have no record, by the derivations.
static NOT_KEPT: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

/// A byte string as JSON: text, or its bytes when it is not UTF-8.
fn bytes_to_json(bytes: &[u8]) -> Value {
	match std::str::from_utf8(bytes) {
		Ok(text) => text.into(),
		Err(_) => bytes.to_vec().into(),
	}
}

fn bytes_from_json(value: &Value) -> Option<Vec<u8>> {
	match value {
		Value::String(text) => Some(text.clone().into_bytes()),
		Value::Array(bytes) => bytes
			.iter()
			.map(|byte| u8::try_from(byte.as_u64()?).ok())
			.collect(),
		_ => None,
	}
}

fn now() -> u64 {
	UNIX_EPOCH.elapsed().map_or(0, |time| time.as_secs())
}

/// The phase a builder says it is in: stdenv's `@nix` message, or the line
/// it prints without one.
pub(crate) fn phase_of_line(line: &[u8]) -> Option<String> {
	if let Some(message) = line.strip_prefix(b"@nix ") {
		let message: Value = serde_json::from_slice(message).ok()?;
		return (message["action"] == "setPhase")
			.then(|| message["phase"].as_str().map(str::to_owned))?;
	}
	let phase = std::str::from_utf8(line)
		.ok()?
		.strip_prefix("Running phase: ")?;
	(!phase.is_empty() && !phase.contains(char::is_whitespace)).then(|| phase.to_owned())
}

/// Whether there is something to mount. A store path may be a dangling link.
fn present(bind: &Bind) -> bool {
	if bind.target.starts_with(store_dir()) {
		fs::symlink_metadata(&bind.source).is_ok()
	} else {
		bind.source.exists()
	}
}

/// The part of a [`Record`] known before the builder starts. The values of
/// impure environment variables may be secrets, so they are left out.
pub(crate) fn describe(
	spec: &SandboxSpec<'_>,
	impure: &std::collections::BTreeSet<String>,
	unsupported: Option<&str>,
) -> Map<String, Value> {
	let variables: Vec<Value> = spec
		.env
		.iter()
		.filter(|entry| {
			let name = entry.split(|b| *b == b'=').next().unwrap_or_default();
			spec.sandboxed || !impure.iter().any(|impure| impure.as_bytes() == name)
		})
		.map(|entry| bytes_to_json(entry))
		.collect();
	let value = json!({
		"version": VERSION,
		"drvPath": spec.drv_path,
		"unsupported": unsupported,
		"sandboxed": spec.chroot,
		"network": !spec.sandboxed,
		"buildUser": spec.build_user,
		"uid": spec.build_user.map_or_else(
			// SAFETY: getuid cannot fail.
			|| unsafe { libc::getuid() },
			|(uid, _)| uid,
		),
		"kvm": spec.kvm && Path::new("/dev/kvm").exists(),
		"shmSize": spec.shm_size,
		"allowNewPrivileges": spec.allow_new_privileges,
		"filterSyscalls": spec.filter_syscalls,
		"buildDirInSandbox": spec.build_dir_in_sandbox,
		"builder": bytes_to_json(&spec.builder),
		"args": spec.args.iter().map(|arg| bytes_to_json(arg)).collect::<Vec<_>>(),
		"env": variables,
		"binds": spec.binds.iter()
			.filter(|bind| bind.target != spec.build_dir_in_sandbox)
			.map(|bind| json!({
				"target": bind.target,
				"source": bind.source,
				"present": present(bind),
			}))
			.collect::<Vec<_>>(),
	});
	let Value::Object(mut map) = value else {
		unreachable!("built as an object");
	};
	map.insert(START.into(), start_files(spec).into());
	map
}

/// The files noxi made for the builder in its build directory, which has
/// nothing else before the builder starts.
fn start_files(spec: &SandboxSpec<'_>) -> Map<String, Value> {
	let directory = spec
		.binds
		.iter()
		.find(|bind| bind.target == spec.build_dir_in_sandbox)
		.and_then(|bind| fs::read_dir(&bind.source).ok());
	directory
		.into_iter()
		.flatten()
		.flatten()
		.filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			Some((name, bytes_to_json(&fs::read(entry.path()).ok()?)))
		})
		.collect()
}

/// Note in `record` how the builder ended.
pub(crate) fn ended(record: &mut Map<String, Value>, status: &Result<ExitStatus>) {
	let text = match status {
		Ok(status) => status.describe(),
		Err(error) => error.to_string().lines().next().unwrap_or_default().into(),
	};
	record.insert(
		"ended".into(),
		json!({
			"text": text,
			// Whether that is the builder's own status, not why it was stopped.
			"finished": status.is_ok(),
			"success": status.as_ref().is_ok_and(ExitStatus::success),
		}),
	);
}

/// When a file was created, in nanoseconds since 1970, if its file system
/// says so.
fn created(metadata: &fs::Metadata) -> Option<u64> {
	let time = metadata.created().ok()?;
	Some(time.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64)
}

/// What tells a kept directory from a later one with the same name, and from
/// one that has its inode after it was deleted. The device number is left
/// out: some file systems have another one each time they are mounted.
fn identity(metadata: &fs::Metadata) -> Value {
	json!({"inode": metadata.ino(), "created": created(metadata)})
}

/// Whether `metadata` is of the directory that had the recorded `identity`.
/// `None` if only the inode says so, as nothing tells when it was created.
fn is_directory_of(metadata: &fs::Metadata, identity: &Value) -> Option<bool> {
	if !metadata.is_dir() || identity["inode"] != metadata.ino() {
		return Some(false);
	}
	Some(identity["created"].as_u64()? == created(metadata)?)
}

/// Whether `parent` is the directory that the kept directory of `json` was in.
/// Without it, such as while its file system is not mounted, nothing is known
/// about what it has.
fn is_parent_of(parent: Option<&Path>, json: &Value) -> bool {
	parent
		.filter(|_| json["parent"].is_object())
		.and_then(|parent| fs::metadata(parent).ok())
		.is_some_and(|metadata| is_directory_of(&metadata, &json["parent"]).unwrap_or(true))
}

/// What the lock file in the directory for a replay, which has `metadata`,
/// says. A copy of the directory is another one, and does not match.
fn replay_marker(metadata: &fs::Metadata) -> String {
	format!(
		"noxi build-replay, directory {} of {}\n",
		metadata.ino(),
		created(metadata).map_or_else(|| "an unknown time".into(), |time| time.to_string())
	)
}

/// The lock file of `entry` if that is a directory which [`prepare`] made.
/// Anyone may give a directory such a name.
fn replay_lock(entry: &fs::DirEntry) -> Option<File> {
	let name = entry.file_name();
	let random = name.as_bytes().strip_prefix(REPLAY_PREFIX.as_bytes())?;
	let metadata = entry.metadata().ok()?;
	// SAFETY: geteuid cannot fail.
	let user = unsafe { libc::geteuid() };
	if random.len() != REPLAY_RANDOM
		|| !random.iter().all(u8::is_ascii_alphanumeric)
		|| !metadata.is_dir()
		|| metadata.uid() != user
		|| metadata.mode() & 0o7777 != 0o700
	{
		return None;
	}
	let mut lock = fs::OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
		.open(entry.path().join(LOCK))
		.ok()?;
	let marker = replay_marker(&metadata);
	let mut contents = Vec::new();
	if !lock.metadata().ok()?.is_file() {
		return None;
	}
	lock.by_ref()
		.take(marker.len() as u64 + 1)
		.read_to_end(&mut contents)
		.ok()?;
	(contents == marker.as_bytes()).then_some(lock)
}

/// Whether `files` has a name and only entries that [`write_record`] makes.
fn is_record_directory(files: &Path) -> bool {
	let named = files
		.file_name()
		.and_then(|name| name.to_str()?.split_once('-'))
		.is_some_and(|(inode, number)| {
			u64::from_str_radix(inode, 16).is_ok() && number.parse::<u64>().is_ok()
		});
	let unfinished = format!("{RECORD}.new");
	named
		&& fs::read_dir(files).is_ok_and(|entries| {
			entries.flatten().all(|entry| {
				let name = entry.file_name();
				[RECORD, &unfinished, OUTPUTS, VARIABLES, START]
					.iter()
					.any(|known| name == *known)
			})
		})
}

/// Create `path` with exactly `mode`, whatever the umask is.
fn create_directory(path: &Path, mode: u32) -> io::Result<()> {
	fs::DirBuilder::new().mode(mode).create(path)?;
	fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// The space the files below `path` take.
fn space(path: &Path) -> u64 {
	let Ok(metadata) = fs::symlink_metadata(path) else {
		return 0;
	};
	let below = if metadata.is_dir() {
		fs::read_dir(path)
			.into_iter()
			.flatten()
			.flatten()
			.map(|entry| space(&entry.path()))
			.sum()
	} else {
		0
	};
	metadata.blocks() * 512 + below
}

/// What [`prune`] deleted.
#[derive(Debug, Default)]
pub struct Pruned {
	pub records: usize,
	pub replays: usize,
	pub bytes: u64,
	/// What it could not delete, and why.
	pub failed: Vec<String>,
	/// The records of directories that are not in their place, but may only be
	/// out of reach.
	pub undecided: Vec<String>,
}

impl Pruned {
	fn delete(&mut self, path: &Path) -> bool {
		let bytes = space(path);
		match noxi_store::delete_path(path) {
			Ok(()) => {
				self.bytes += bytes;
				true
			}
			Err(error) => {
				self.failed.push(error.to_string());
				false
			}
		}
	}

	/// Delete the records in `records` that nothing can use any more, with
	/// their outputs.
	fn records(&mut self, records: &Path) -> io::Result<()> {
		for entry in scan(records)? {
			let Err(skipped) = entry else {
				continue;
			};
			if !skipped.stale {
				if skipped.displaced {
					self.undecided.push(skipped.reason);
				}
			} else if is_record_directory(&skipped.files) && self.delete(&skipped.files) {
				self.records += 1;
			}
		}
		Ok(())
	}

	/// Delete the copies in `directory` that replays which were killed left.
	fn replays(&mut self, directory: &Path) {
		for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
			// A replay that runs holds the lock. One that has none yet was only
			// just started, or is not of this version.
			if let Some(lock) = replay_lock(&entry)
				&& lock.try_lock().is_ok()
				&& self.delete(&entry.path())
			{
				self.replays += 1;
			}
		}
	}
}

/// Delete what is left in `state_dir` of failed builds whose kept directory is
/// gone, and in `temporary` of replays that were killed.
pub fn prune(state_dir: &Path, temporary: &[PathBuf]) -> Result<Pruned> {
	let mut pruned = Pruned::default();
	let records = state_dir.join(RECORDS);
	if fs::symlink_metadata(&records).is_ok() {
		open_trusted(&records)?;
		pruned.records(&records)?;
	}
	for directory in temporary {
		pruned.replays(directory);
	}
	Ok(pruned)
}

/// Why the last build of `drv_path` in this process, which failed, has no
/// record, if one could not be written.
pub fn not_kept(drv_path: &str) -> Option<String> {
	NOT_KEPT
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(drv_path)
		.cloned()
}

/// Leave the record of a failed build, whose temporary directory `top` is
/// kept, in `state_dir`, and move the outputs in `outputs` beside it. No
/// process of the builder may run any more. A build says nothing about a
/// record that cannot be written, as CppNix has none; [`not_kept`] has the
/// reason.
pub(crate) fn keep(
	state_dir: &Path,
	top: &Path,
	record: Map<String, Value>,
	resolved_from: &BTreeSet<StorePath>,
	outputs: &[(String, PathBuf)],
	phase: Option<&str>,
	build_uid: Option<u32>,
) {
	let mut names: BTreeSet<String> = resolved_from
		.iter()
		.map(StorePath::to_absolute_path)
		.collect();
	names.extend(record["drvPath"].as_str().map(str::to_owned));
	let result = write_record(
		state_dir,
		top,
		record,
		resolved_from,
		outputs,
		phase,
		build_uid,
	);
	if let Err(error) = &result {
		tracing::debug!("recording the failed build's sandbox: {error}");
	}
	let mut not_kept = NOT_KEPT.lock().unwrap_or_else(|e| e.into_inner());
	for name in names {
		match &result {
			Ok(()) => not_kept.remove(&name),
			Err(error) => not_kept.insert(name, error.to_string()),
		};
	}
}

fn write_record(
	state_dir: &Path,
	top: &Path,
	mut record: Map<String, Value>,
	resolved_from: &BTreeSet<StorePath>,
	outputs: &[(String, PathBuf)],
	phase: Option<&str>,
	build_uid: Option<u32>,
) -> io::Result<()> {
	let metadata = fs::symlink_metadata(top)?;
	let directory = top
		.to_str()
		.ok_or_else(|| io::Error::other("the build directory's name is not UTF-8"))?;
	let records = state_dir.join(RECORDS);
	match create_directory(&records, 0o755) {
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
		result => result?,
	}
	// SAFETY: geteuid cannot fail.
	let user = unsafe { libc::geteuid() };
	let existing = fs::symlink_metadata(&records)?;
	if let Some(reason) = untrusted("the directory", existing.uid(), existing.mode(), user) {
		return Err(io::Error::other(format!(
			"'{}': {reason}",
			records.display()
		)));
	}
	// What cannot be deleted does not keep this record from being written.
	let _ = Pruned::default().records(&records);
	// The names say nothing: `record.json` has the directory.
	let mut number = 0;
	let files = loop {
		let files = records.join(format!("{:x}-{number}", metadata.ino()));
		match create_directory(&files, 0o755) {
			Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
			result => {
				result?;
				break files;
			}
		}
	};
	let (mut kept, mut expected) = (Map::new(), Map::new());
	for (name, path) in outputs {
		if let Some(file) = path.file_name().and_then(|file| file.to_str()) {
			expected.insert(name.clone(), file.into());
		}
		if fs::symlink_metadata(path).is_err() {
			continue;
		}
		let file = path.file_name().expect("a store path").to_owned();
		// CppNix discards what a failed build wrote to its outputs, which may
		// hold what a fetcher was given. They stay readable only by the user
		// who built, and a daemon, which builds for other users, keeps none.
		let moved = user != 0 && {
			let directory = files.join(OUTPUTS);
			if !directory.is_dir() {
				create_directory(&directory, 0o700)?;
			}
			// A rename only: copying a large output would delay the failure.
			crate::local::move_path(path, &directory.join(&file)).is_ok()
		};
		kept.insert(
			name.clone(),
			json!({"name": file.to_string_lossy(), "kept": moved}),
		);
	}
	record.insert("directory".into(), directory.into());
	record.insert("identity".into(), identity(&metadata));
	if let Some(parent) = top.parent() {
		record.insert("parent".into(), identity(&fs::metadata(parent)?));
	}
	record.insert("outputs".into(), kept.into());
	record.insert("expected".into(), expected.into());
	let start = record.remove(START);
	record.insert("phase".into(), phase.into());
	record.insert(
		"resolvedFrom".into(),
		resolved_from
			.iter()
			.map(StorePath::to_absolute_path)
			.collect::<Vec<_>>()
			.into(),
	);
	record.insert("time".into(), now().into());
	let write = |name: &str, contents: &[u8]| {
		let path = files.join(name);
		fs::write(&path, contents)?;
		fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
	};
	// stdenv writes its variables where only the build user can read them. A
	// sandboxed build has nothing in them that its derivation does not say.
	if let Some(uid) = build_uid
		&& record["network"] == false
		&& let Some(variables) = read_regular(&top.join("build").join(VARIABLES), uid)
	{
		write(VARIABLES, &variables)?;
	}
	create_directory(&files.join(START), 0o755)?;
	for (name, contents) in start.iter().filter_map(Value::as_object).flatten() {
		write(
			&format!("{START}/{name}"),
			&bytes_from_json(contents).unwrap_or_default(),
		)?;
	}
	// Last, as the other files belong to a record once there is one.
	let unfinished = format!("{RECORD}.new");
	write(
		&unfinished,
		&serde_json::to_vec(&Value::Object(record)).expect("serialisable"),
	)?;
	fs::rename(files.join(unfinished), files.join(RECORD))
}

/// The contents of a regular file of `uid`, which the builder may have
/// replaced with something else, such as a link to a file of the caller.
fn read_regular(path: &Path, uid: u32) -> Option<Vec<u8>> {
	let file = fs::OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
		.open(path)
		.ok()?;
	let metadata = file.metadata().ok()?;
	if !metadata.is_file() || metadata.uid() != uid {
		return None;
	}
	let mut contents = Vec::new();
	file.take(16 << 20).read_to_end(&mut contents).ok()?;
	Some(contents)
}

/// Why a file of `owner` with `mode` is not to be trusted by `caller`, if it
/// is not. The process that ran the build writes the record: the user in a
/// store of their own, root for a daemon. The build user never does, and
/// trusting a build user the record names would let the record vouch for
/// itself.
pub(crate) fn untrusted(what: &str, owner: u32, mode: u32, caller: u32) -> Option<String> {
	if owner != caller && owner != 0 {
		Some(format!(
			"{what} belongs to uid {owner}, which is neither this user nor root"
		))
	} else if mode & 0o022 != 0 {
		Some(format!("others can write to {what}"))
	} else {
		None
	}
}

/// Open the directory at `path` if only the caller or root can have filled it.
fn open_trusted(path: &Path) -> Result<File> {
	let directory = fs::OpenOptions::new()
		.read(true)
		.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
		.open(path)
		.map_err(|e| BuildError::Other(format!("opening '{}': {e}", path.display())))?;
	trust(path, &directory.metadata()?)?;
	Ok(directory)
}

fn trust(path: &Path, metadata: &fs::Metadata) -> Result<()> {
	// SAFETY: getuid cannot fail.
	let caller = unsafe { libc::getuid() };
	match untrusted("it", metadata.uid(), metadata.mode(), caller) {
		Some(reason) => Err(BuildError::Other(format!(
			"'{}' cannot be used: {reason}",
			path.display()
		))),
		None => Ok(()),
	}
}

/// The sandbox of a failed build and what the build left.
#[derive(Debug)]
pub struct Record {
	/// The kept directory `nix-PID-N`.
	pub directory: PathBuf,
	/// The directory in the state directory that holds the record.
	files: PathBuf,
	json: Value,
}

/// A record that is not used.
#[derive(Debug)]
pub struct Skipped {
	/// The directory in the state directory that holds it.
	pub files: PathBuf,
	/// The record, if it can be believed.
	record: Option<Box<Record>>,
	pub reason: String,
	/// Whether nothing will ever use it again.
	stale: bool,
	/// Whether the kept directory is not in its place.
	displaced: bool,
}

impl Skipped {
	/// The kept directory it is about, if that is known.
	pub fn directory(&self) -> Option<&Path> {
		Some(&self.record.as_ref()?.directory)
	}

	/// When the build failed, if that is known.
	pub fn time(&self) -> Option<u64> {
		Some(self.record.as_ref()?.time())
	}
}

/// What there is about failed builds.
#[derive(Debug, Default)]
pub struct Found {
	/// The records, the newest first.
	pub records: Vec<Record>,
	/// The ones that are not used but are, or may be, what was looked for.
	pub skipped: Vec<Skipped>,
}

/// The records in the directory `records`, or why each is not used.
fn scan(records: &Path) -> io::Result<Vec<std::result::Result<Record, Skipped>>> {
	match fs::read_dir(records) {
		Ok(entries) => entries
			.map(|entry| Ok(Record::load(entry?.path())))
			.collect(),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
		Err(error) => Err(error),
	}
}

impl Record {
	/// Look for the record noxi left in `state_dir` of the kept directory
	/// `directory`, which may also be the `build` directory in it that the
	/// failure message names. It may have been moved since.
	pub fn of(state_dir: &Path, directory: &Path) -> Result<Found> {
		let entries = Self::all(state_dir)?;
		let mut found = Found::default();
		let candidates: Vec<(PathBuf, fs::Metadata)> = [Some(directory), directory.parent()]
			.into_iter()
			.flatten()
			.filter_map(|directory| {
				let directory = fs::canonicalize(directory).ok()?;
				let metadata = fs::symlink_metadata(&directory).ok()?;
				Some((directory, metadata))
			})
			.collect();
		for entry in entries {
			let record = match &entry {
				Ok(record) => record,
				Err(skipped) => match &skipped.record {
					Some(record) => record,
					None => {
						found.skipped.extend(entry.err());
						continue;
					}
				},
			};
			let named = fs::canonicalize(&record.directory).ok();
			let is_named = |path: &Path| named.as_deref() == Some(path);
			let here = candidates.iter().find(|(path, metadata)| {
				is_directory_of(metadata, &record.json["identity"])
					.unwrap_or_else(|| is_named(path))
			});
			match (entry, here) {
				(Ok(record), Some(_)) => found.records.push(record),
				// The directory of the build under another name.
				(
					Err(Skipped {
						record: Some(record),
						files,
						displaced: true,
						..
					}),
					Some((path, metadata)),
				) => match trust(path, metadata) {
					Ok(()) => found.records.push(Self {
						directory: path.clone(),
						..*record
					}),
					Err(error) => found.skipped.push(Skipped {
						files,
						reason: error.to_string(),
						record: Some(record),
						stale: false,
						displaced: false,
					}),
				},
				(Err(skipped), Some(_)) => found.skipped.push(skipped),
				_ => {}
			}
		}
		Ok(found.sorted())
	}

	fn all(state_dir: &Path) -> Result<Vec<std::result::Result<Self, Skipped>>> {
		let records = state_dir.join(RECORDS);
		if fs::symlink_metadata(&records).is_err() {
			return Ok(Vec::new());
		}
		open_trusted(&records)?;
		scan(&records)
			.map_err(|e| BuildError::Other(format!("reading '{}': {e}", records.display())))
	}

	/// Read the record in `files`, a directory in the one of the records.
	fn load(files: PathBuf) -> std::result::Result<Self, Skipped> {
		let skipped = |reason: String, stale: bool| Skipped {
			files: files.clone(),
			record: None,
			reason,
			stale,
			displaced: false,
		};
		let contents = match Self::read(&files) {
			Ok(Some(contents)) => contents,
			// Another build may be writing it now, or died doing so.
			Ok(None) => {
				let old = fs::symlink_metadata(&files)
					.is_ok_and(|metadata| (metadata.mtime() as u64) + 86400 < now());
				return Err(skipped(
					format!("'{}' has no finished record", files.display()),
					old,
				));
			}
			Err(error) => return Err(skipped(error.to_string(), false)),
		};
		let file = files.join(RECORD);
		// It is put in place once it is whole, so one that is not will not be.
		let json: Value = match serde_json::from_slice(&contents) {
			Ok(json) => json,
			Err(error) => {
				return Err(skipped(
					format!("'{}' is damaged: {error}", file.display()),
					true,
				));
			}
		};
		let version = json["version"].as_u64().unwrap_or(0);
		if !READABLE.contains(&version) {
			return Err(skipped(
				format!(
					"'{}' was written by another version of noxi; build again with '--keep-failed'",
					file.display()
				),
				version < *READABLE.start(),
			));
		}
		let record = Self {
			directory: PathBuf::from(json["directory"].as_str().unwrap_or_default()),
			files: files.clone(),
			json,
		};
		// Names of kept directories are used again.
		let there = is_parent_of(record.directory.parent(), &record.json);
		let unknown = |reason: String| {
			format!(
				"{reason}, and that it was deleted is not known, as the directory it was in is not the one of then or was not recorded. '{}' has what the build left; delete that if the kept directory will not come back",
				files.display()
			)
		};
		let (reason, displaced) = match fs::symlink_metadata(&record.directory) {
			// Without a time, the same name with the same inode has to do.
			Ok(metadata)
				if is_directory_of(&metadata, &record.json["identity"]).unwrap_or(true) =>
			{
				match trust(&record.directory, &metadata) {
					Ok(()) => return Ok(record),
					Err(error) => (error.to_string(), false),
				}
			}
			Ok(_) => (
				format!(
					"'{}' is another directory now than the one the failed build left",
					record.directory.display()
				),
				true,
			),
			// Its parent may be gone with its file system, too.
			Err(error)
				if matches!(
					error.kind(),
					io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
				) =>
			{
				(
					format!(
						"the kept directory '{}' is not in its place",
						record.directory.display()
					),
					true,
				)
			}
			Err(error) => (
				format!("reading '{}': {error}", record.directory.display()),
				false,
			),
		};
		Err(Skipped {
			record: Some(Box::new(record)),
			displaced,
			..if displaced && !there {
				skipped(unknown(reason), false)
			} else {
				skipped(reason, displaced)
			}
		})
	}

	/// The contents of the record in `files`, if there is one.
	fn read(files: &Path) -> Result<Option<Vec<u8>>> {
		let opened = open_trusted(files)?;
		let file = files.join(RECORD);
		// The directory and the record are checked and read through the same
		// descriptors, so neither can be swapped in between.
		let name = CString::new(RECORD).expect("no NUL");
		// SAFETY: both are valid, and the descriptor returned is owned below.
		let fd = unsafe {
			libc::openat(
				opened.as_raw_fd(),
				name.as_ptr(),
				libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
			)
		};
		if fd < 0 {
			let error = io::Error::last_os_error();
			if error.kind() == io::ErrorKind::NotFound {
				return Ok(None);
			}
			return Err(BuildError::Other(format!(
				"opening '{}': {error}",
				file.display()
			)));
		}
		// SAFETY: openat returned a new descriptor.
		let mut opened = unsafe { File::from_raw_fd(fd) };
		let metadata = opened.metadata()?;
		trust(&file, &metadata)?;
		let mut contents = Vec::new();
		opened.by_ref().take(16 << 20).read_to_end(&mut contents)?;
		Ok(Some(contents))
	}

	/// Why there is no record for `directory`, if it is one a build left. The
	/// builder may have written anything into such a directory, a flake too.
	/// A copy is known only by a name like `nix-PID-N` and by having nothing
	/// but the `build` directory.
	pub fn absent(directory: &Path, build_dirs: &[PathBuf]) -> Option<String> {
		let numbered = |name: &std::ffi::OsStr| {
			name.to_str()
				.and_then(|name| name.strip_prefix("nix-")?.split_once('-'))
				.is_some_and(|(pid, number)| {
					[pid, number].iter().all(|part| {
						!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
					})
				})
		};
		let old = [Some(directory), directory.parent()]
			.into_iter()
			.flatten()
			.map(|directory| directory.join(OLD_RECORD))
			.find(|file| fs::symlink_metadata(file).is_ok());
		if let Some(old) = old {
			return Some(format!(
				"not using '{}': it is in the kept directory, where the builder could have written it. Earlier versions of noxi left their records there; build again with '--keep-failed' to get one in the state directory",
				old.display()
			));
		}
		let directory = fs::canonicalize(directory).ok()?;
		build_dirs
			.iter()
			.filter_map(|build_dir| fs::canonicalize(build_dir).ok())
			// `nix-PID-N`; the build directory may be one for other things too.
			.any(|build_dir| {
				directory
					.strip_prefix(build_dir)
					.ok()
					.and_then(|rest| rest.iter().next())
					.is_some_and(|name| name.as_bytes().starts_with(b"nix-"))
			})
			.then_some(())
			.or_else(|| {
				directory
					.ancestors()
					.any(|directory| {
						directory.file_name().is_some_and(numbered)
							&& directory.join("build").is_dir()
							&& fs::read_dir(directory).is_ok_and(|entries| entries.count() == 1)
					})
					.then_some(())
			})
			.map(|()| {
				format!(
					"noxi has no record of the sandbox of '{0}'; only builds noxi ran with '--keep-failed' leave one. The directory looks like one that a build left, so a flake in it is not evaluated; if it is yours, name it 'path:{0}'",
					directory.display()
				)
			})
	}

	/// How many directories in `build_dir` hold a record of an earlier version,
	/// which is not used.
	pub fn outdated(build_dir: &Path) -> usize {
		fs::read_dir(build_dir)
			.into_iter()
			.flatten()
			.flatten()
			.filter(|entry| entry.path().join(OLD_RECORD).exists())
			.count()
	}

	/// The records in `state_dir` of failed builds of `drv_path`, or of what
	/// it was resolved to. The skipped ones have those that do not say of
	/// which derivation they are.
	pub fn find(state_dir: &Path, drv_path: &str) -> Result<Found> {
		let mut found = Found::default();
		for entry in Self::all(state_dir)? {
			match entry {
				Ok(record) if record.is_of(drv_path) => found.records.push(record),
				Ok(_) => {}
				Err(skipped) => {
					if skipped
						.record
						.as_ref()
						.is_none_or(|record| record.is_of(drv_path))
					{
						found.skipped.push(skipped);
					}
				}
			}
		}
		Ok(found.sorted())
	}

	/// The derivations whose builds have failed since `time`, by the records
	/// in `state_dir`.
	pub fn since(state_dir: &Path, time: u64) -> Result<BTreeSet<String>> {
		Ok(Self::all(state_dir)?
			.into_iter()
			.flatten()
			.filter(|record| record.time() >= time)
			.map(|record| record.drv_path().to_owned())
			.collect())
	}

	/// Whether a build of `drv_path` left this, by its own name or by the one
	/// of the derivation it was resolved to.
	fn is_of(&self, drv_path: &str) -> bool {
		self.drv_path() == drv_path || self.resolved_from().any(|from| from == drv_path)
	}

	/// The derivations that were resolved to the one that was built.
	fn resolved_from(&self) -> impl Iterator<Item = &str> {
		self.json["resolvedFrom"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(Value::as_str)
	}

	fn text(&self, name: &str) -> &str {
		self.json[name].as_str().unwrap_or_default()
	}

	pub fn drv_path(&self) -> &str {
		self.text("drvPath")
	}

	/// When the build failed, in seconds since 1970.
	pub fn time(&self) -> u64 {
		self.json["time"].as_u64().unwrap_or(0)
	}

	/// The phase the builder said it was in last.
	pub fn phase(&self) -> Option<&str> {
		self.json["phase"].as_str()
	}

	/// What each output is called and where the failed build's version of it
	/// is, if it was kept.
	pub fn outputs(&self) -> BTreeMap<String, Option<PathBuf>> {
		self.json["outputs"]
			.as_object()
			.into_iter()
			.flatten()
			.map(|(name, output)| {
				let kept = output["kept"] == true;
				(
					name.clone(),
					output["name"]
						.as_str()
						.filter(|file| kept && StorePath::from_bytes(file.as_bytes()).is_ok())
						.map(|file| self.files.join(OUTPUTS).join(file)),
				)
			})
			.collect()
	}

	/// How the builder of the failed build ended, if that was recorded.
	pub fn ended(&self) -> Option<&str> {
		self.json["ended"]["text"].as_str()
	}

	/// The names of the outputs, and of their files in the store, that the
	/// builder had to make.
	fn expected(&self) -> impl Iterator<Item = (&str, &str)> {
		self.json["expected"]
			.as_object()
			.into_iter()
			.flatten()
			.filter_map(|(name, file)| Some((name.as_str(), file.as_str()?)))
	}

	/// The files that noxi gave the builder, and whether they are as they were
	/// then: versions before this one did not keep a copy, so they are taken
	/// from the kept directory of the build of `uid`.
	fn start(&self, uid: u32) -> (BTreeMap<String, Vec<u8>>, bool) {
		if let Ok(entries) = fs::read_dir(self.files.join(START)) {
			let files = entries
				.flatten()
				.filter_map(|entry| {
					let name = entry.file_name().into_string().ok()?;
					Some((name, fs::read(entry.path()).ok()?))
				})
				.collect();
			return (files, true);
		}
		let kept = self.directory.join("build");
		let files = fs::read_dir(&kept)
			.into_iter()
			.flatten()
			.flatten()
			.filter_map(|entry| entry.file_name().into_string().ok())
			.filter(|name| {
				name == ATTRIBUTES || name == ATTRIBUTES_JSON || name.starts_with(".attr-")
			})
			.filter_map(|name| Some((read_regular(&kept.join(&name), uid)?, name)))
			.map(|(contents, name)| (name, contents))
			.collect();
		(files, false)
	}

	/// Delete the kept directory with everything in it, and the record.
	pub fn remove(self) -> Result<()> {
		noxi_store::delete_path(&self.files)?;
		noxi_store::delete_path(&self.directory)?;
		Ok(())
	}
}

impl Found {
	fn sorted(mut self) -> Self {
		self.records
			.sort_by_key(|record| std::cmp::Reverse((record.time(), record.directory.clone())));
		self.skipped
			.sort_by_key(|skipped| std::cmp::Reverse((skipped.time(), skipped.files.clone())));
		self
	}
}

/// What to run in the sandbox of a failed build, as asked for.
pub enum Choice {
	Shell,
	Command(Vec<String>),
	Phase(String),
	/// What failed: the phase, or the whole builder.
	Failed,
	Builder,
}

/// What to run in the sandbox again.
pub enum Program {
	/// A shell on the terminal.
	Shell,
	/// A command and its arguments.
	Command(Vec<String>),
	/// The phase, with the shell functions of the inputs' stdenv.
	Phase(String),
	/// The derivation's own builder.
	Builder,
}

/// How a replay ended.
pub struct Outcome {
	pub status: ExitStatus,
	/// The outputs that the builder did not make although it succeeded, for
	/// which the build of a derivation fails.
	pub missing: Vec<String>,
	/// Whether stdenv left the phase out.
	pub skipped: bool,
	/// Whether the failure of the build was seen again. Nothing if that is not
	/// known, as the same exit status may have another reason.
	pub reproduced: Option<bool>,
	/// All that in words.
	pub says: String,
}

impl Outcome {
	/// The exit status for the command.
	pub fn code(&self) -> u8 {
		if self.skipped || !self.missing.is_empty() {
			1
		} else {
			self.status.code().unwrap_or(1)
		}
	}
}

/// A sandbox ready to run a [`Program`] of a failed build.
pub struct Replay {
	/// Removed with the replay, or by a later one if this is killed.
	top: PathBuf,
	_lock: File,
	chroot: PathBuf,
	record: Record,
	access: Access,
	/// The environment the builder started with.
	start: BTreeMap<Vec<u8>, Vec<u8>>,
	/// The environment commands get: the one of the failed phase, if known.
	env: BTreeMap<Vec<u8>, Vec<u8>>,
	/// Exported arrays among it, as bash declares them.
	arrays: Vec<u8>,
	/// The files noxi gave the builder.
	start_files: BTreeMap<String, Vec<u8>>,
	program: Program,
	/// The directory the program starts in: for the builder the build
	/// directory, and else the one below it that the failed phase began in.
	directory: PathBuf,
	binds: Vec<Bind>,
	shell: Option<Shell>,
	/// The impure variables, and where the start environment has them from.
	impure: Vec<(String, String)>,
	/// Whether `env` is what the builder dumped, or why it is not.
	dumped: std::result::Result<(), String>,
	/// What is not as it was during the build, whatever is run.
	differences: Vec<String>,
}

/// A shell the sandbox has.
struct Shell {
	path: String,
	bash: bool,
}

impl Drop for Replay {
	fn drop(&mut self) {
		let _ = noxi_store::delete_path(&self.top);
	}
}

fn plural(count: usize, one: &str, many: &str) -> String {
	format!("{count} {}", if count == 1 { one } else { many })
}

/// What a sandbox lets its processes do, from the derivation and the settings.
struct Access {
	/// Only fixed-output and impure derivations have the network.
	network: bool,
	kvm: bool,
	shm_size: String,
	allow_new_privileges: bool,
	filter_syscalls: bool,
}

/// The store paths `drv` is built from with their closures, or an error that
/// names the ones that are gone.
fn inputs(
	store: &dyn Store,
	drv: &noxi_store::build_derivation::BuildDerivation,
	missing: &mut Vec<String>,
) -> Result<BTreeSet<StorePath>> {
	let mut direct: Vec<StorePath> = drv.basic.input_sources().iter().cloned().collect();
	for (input, names) in drv.basic.input_derivations() {
		let outputs = if store.is_valid_path(input)? {
			store.query_partial_derivation_output_map(input)?
		} else {
			BTreeMap::new()
		};
		for name in names {
			match outputs.get(&name.to_string()).cloned().flatten() {
				Some(path) => direct.push(path),
				None => missing.push(format!("{}^{name}", input.to_absolute_path())),
			}
		}
	}
	let mut inputs = BTreeSet::new();
	for path in direct {
		if store.is_valid_path(&path)? {
			closure(store, &path, &mut inputs)?;
		} else {
			missing.push(path.to_absolute_path());
		}
	}
	Ok(inputs)
}

/// Set up the sandbox `settings` give the derivation of `record` for `choice`,
/// below `temporary`: over copies of what the build left, or for the whole
/// builder as it was before that started.
pub fn prepare(
	record: Record,
	temporary: &Path,
	store: &dyn Store,
	settings: &BuildSettings,
	choice: Choice,
) -> Result<Replay> {
	let refuse = |message: String| Err(BuildError::Other(message));
	// The sandbox's user would be root outside it, and everything root owns
	// would be writable.
	// SAFETY: geteuid cannot fail.
	if unsafe { libc::geteuid() } == 0 {
		return refuse(
			"replaying a build as root would give it root's files; run this as an ordinary user"
				.into(),
		);
	}
	if let Some(reason) = record.json["unsupported"].as_str() {
		return refuse(format!(
			"the sandbox of '{}' cannot be set up again: {reason}",
			record.drv_path()
		));
	}
	if record.json["sandboxed"] != true {
		return refuse(format!(
			"'{}' was built without a sandbox; its directory is '{}'",
			record.drv_path(),
			record.directory.join("build").display()
		));
	}
	let invalid = || {
		BuildError::Other(format!(
			"'{}' is damaged",
			record.files.join(RECORD).display()
		))
	};
	let drv_path =
		StorePath::from_absolute_path(record.drv_path().as_bytes()).map_err(|_| invalid())?;
	if !store.is_valid_path(&drv_path)? {
		return refuse(format!(
			"'{}' is not in the store any more, and the sandbox follows from it; {} it again",
			record.drv_path(),
			// Only a build writes a resolved derivation.
			if record.resolved_from().next().is_some() {
				"build"
			} else {
				"evaluate"
			}
		));
	}
	let drv = store.read_build_derivation(&drv_path)?;
	let build_top = record.text("buildDirInSandbox");
	if build_top != settings.sandbox_build_dir {
		return refuse(format!(
			"the build ran in '{build_top}', and 'sandbox-build-dir' is '{}' now; add '--option sandbox-build-dir {build_top}' if it is to be there again",
			settings.sandbox_build_dir
		));
	}
	let access = Access {
		network: drv.is_fixed() || drv.is_impure(),
		kvm: settings.system_features.contains("kvm"),
		shm_size: settings.sandbox_shm_size.clone(),
		allow_new_privileges: settings.allow_new_privileges,
		filter_syscalls: settings.filter_syscalls,
	};
	let mut differences = Vec::new();
	if record.json["identity"]["created"].is_null() {
		differences.push(format!(
			"the file system of '{}' does not say when it was created; that it is the directory the build left is only known by its name and inode",
			record.directory.display()
		));
	}
	if record.json["network"] != access.network {
		differences.push(format!(
			"the sandbox {} the network, as its derivation says, and the record says otherwise",
			if access.network { "has" } else { "is without" }
		));
	}
	for (what, now, then) in [
		(
			"/dev/kvm in the sandbox",
			json!(access.kvm && Path::new("/dev/kvm").exists()),
			"kvm",
		),
		("sandbox-dev-shm-size", json!(access.shm_size), "shmSize"),
		(
			"allow-new-privileges",
			json!(access.allow_new_privileges),
			"allowNewPrivileges",
		),
		(
			"filter-syscalls",
			json!(access.filter_syscalls),
			"filterSyscalls",
		),
	] {
		let then = &record.json[then];
		if now != *then {
			differences.push(format!("{what}: {now} now, and was {then}"));
		}
	}

	let mut missing = Vec::new();
	let inputs = inputs(store, &drv, &mut missing)?;
	let mut outputs: Vec<StorePath> = store
		.query_partial_derivation_output_map(&drv_path)?
		.into_values()
		.flatten()
		.collect();
	outputs.extend(
		record.json["outputs"]
			.as_object()
			.into_iter()
			.flatten()
			.filter_map(|(_, output)| {
				StorePath::from_bytes(output["name"].as_str()?.as_bytes()).ok()
			}),
	);
	Pruned::default().replays(temporary);
	let top = tempfile::Builder::new()
		.prefix(REPLAY_PREFIX)
		.rand_bytes(REPLAY_RANDOM)
		.permissions(fs::Permissions::from_mode(0o700))
		.tempdir_in(temporary)?;
	// Another replay sees the file only once it is locked.
	let unlocked = top.path().join("unlocked");
	let mut lock = File::create_new(&unlocked)?;
	lock.lock()?;
	let marker = replay_marker(&fs::symlink_metadata(top.path())?);
	io::Write::write_all(&mut lock, marker.as_bytes())?;
	fs::rename(&unlocked, top.path().join(LOCK))?;
	let binds = sandbox_binds(
		store,
		settings,
		&inputs,
		&outputs,
		access.network,
		Bind {
			target: PathBuf::from(build_top),
			source: top.path().join("build"),
			optional: false,
		},
	)?;
	let mut recorded = BTreeMap::new();
	for bind in record.json["binds"].as_array().ok_or_else(invalid)? {
		let path = |name: &str| bind[name].as_str().map(PathBuf::from).ok_or_else(invalid);
		recorded.insert(path("target")?, (path("source")?, bind["present"] == true));
	}
	let (mut host, mut added) = (Vec::new(), Vec::new());
	for bind in &binds {
		if bind.target == Path::new(build_top) {
			continue;
		}
		let present = present(bind);
		let target = bind.target.display();
		if !present && !bind.optional {
			missing.push(bind.source.display().to_string());
			continue;
		}
		match recorded.remove(&bind.target) {
			Some((_, before)) if before != present => differences.push(format!(
				"'{target}' {} the sandbox now",
				if present {
					"was missing and is in"
				} else {
					"was in and is missing from"
				}
			)),
			Some((source, _)) if source != bind.source => differences.push(format!(
				"'{target}' is '{}' now, and was '{}'",
				bind.source.display(),
				source.display()
			)),
			Some(_) => {}
			None => added.push(target.to_string()),
		}
		if !bind.target.starts_with(store_dir()) {
			host.push(target.to_string());
		}
	}
	if !missing.is_empty() {
		return refuse(format!(
			"{} of the sandbox of '{}' {} gone, perhaps to a garbage collection; build the derivation's inputs again:\n  {}",
			plural(missing.len(), "input", "inputs"),
			record.drv_path(),
			if missing.len() == 1 { "is" } else { "are" },
			missing.join("\n  ")
		));
	}
	let removed: Vec<String> = recorded
		.into_iter()
		.filter(|(_, (_, present))| *present)
		.map(|(target, _)| target.display().to_string())
		.collect();
	for (targets, says) in [
		(
			removed,
			"these were in the sandbox and are not, as neither the derivation nor the settings give them to it now",
		),
		(added, "these are in the sandbox and were not"),
		(host, "these come from the host as it is now"),
	] {
		if !targets.is_empty() {
			differences.push(format!("{says}: {}", targets.join(", ")));
		}
	}

	let mut env = BTreeMap::new();
	for entry in record.json["env"].as_array().ok_or_else(invalid)? {
		let entry = bytes_from_json(entry).ok_or_else(invalid)?;
		let split = entry.iter().position(|b| *b == b'=').ok_or_else(invalid)?;
		env.insert(entry[..split].to_vec(), entry[split + 1..].to_vec());
	}
	let impure = if access.network {
		build_options(&drv, &mut Vec::new())?.2.impure_env_vars
	} else {
		BTreeSet::new()
	};
	let mut impure_from = Vec::new();
	for name in &impure {
		let setting = settings.impure_env.iter().find(|(key, _)| key == name);
		let value = match setting {
			Some((_, value)) => Some(value.clone().into_bytes()),
			None => std::env::var_os(name).map(|value| value.as_bytes().to_vec()),
		};
		impure_from.push((
			name.clone(),
			match (&value, setting) {
				(Some(_), Some(_)) => "has its value from the impure-env setting",
				(Some(_), None) => "has its value from this environment",
				(None, _) => "is empty, as it is not set here",
			}
			.to_owned(),
		));
		env.insert(name.clone().into(), value.unwrap_or_default());
	}

	let mut replay = Replay {
		chroot: PathBuf::new(),
		access,
		start: env.clone(),
		env,
		arrays: Vec::new(),
		start_files: BTreeMap::new(),
		program: Program::Builder,
		directory: PathBuf::from(build_top),
		binds,
		shell: None,
		impure: impure_from,
		dumped: Ok(()),
		differences,
		top: top.keep(),
		_lock: lock,
		record,
	};
	replay.load(choice);
	replay.fill()?;
	Ok(replay)
}

/// The phases of stdenv that change the files they begin with, so that they
/// cannot begin again where they failed. All that comes before them is quick.
const EARLY: &[&str] = &[
	"unpackPhase",
	"patchPhase",
	"updateAutotoolsGnuConfigScriptsPhase",
	"autoreconfPhase",
	"configurePhase",
];

/// A shell function that sets `foundMakefile` as the phases before `$1` did.
/// `buildPhase` and `installPhase` of stdenv do not export it, and the default
/// `checkPhase` and `installCheckPhase` do nothing without it.
const FOUND_MAKEFILE: &[u8] = br#"noxiFoundMakefile() {
	local -; set -f
	local current=$1 phase word body phases="${phases[*]:-}"
	[ -n "${makeFlags-}${makefile:-}" ] || [ -e Makefile ] || [ -e makefile ] || [ -e GNUmakefile ] || return 0
	if [ "$(type -t definePhases)" = function ]; then definePhases; fi
	for phase in ${phases:-buildPhase checkPhase installPhase installCheckPhase}; do
		if [ "$phase" = "$current" ]; then return 0; fi
		case $phase in
			buildPhase) if [ -n "${dontBuild:-}" ]; then continue; fi ;;
			installPhase) if [ -n "${dontInstall:-}" ]; then continue; fi ;;
			*) continue ;;
		esac
		for word in ${!phase:-$phase}; do
			body=$(declare -f -- "${word%%;*}" 2>/dev/null)
			case $word$body in *foundMakefile=1*) foundMakefile=1; return 0 ;; esac
		done
	done
}
"#;

impl Replay {
	/// Decide what to run, with the variables that its environment comes from.
	fn load(&mut self, choice: Choice) {
		// SAFETY: getuid cannot fail.
		let uid = unsafe { libc::getuid() };
		let kept = self.record.directory.join("build");
		let recorded;
		(self.start_files, recorded) = self.record.start(uid);

		// The variables as stdenv dumped them when the phase began.
		let build_top = PathBuf::from(self.record.text("buildDirInSandbox"));
		let variables = read_regular(&kept.join(VARIABLES), uid)
			.or_else(|| fs::read(self.record.files.join(VARIABLES)).ok());
		match variables.map(|text| parse_exports(&text)) {
			Some(Some(exports)) => {
				self.arrays = exports.arrays;
				let recorded = std::mem::replace(&mut self.env, exports.variables);
				// The dump does not have what the shell itself unset.
				for (name, value) in recorded {
					if name == b"NIX_LOG_FD" || name == b"TERM" {
						self.env.insert(name, value);
					}
				}
				if let Some(directory) = self.env.get(b"PWD".as_slice()) {
					let directory = PathBuf::from(std::ffi::OsStr::from_bytes(directory));
					// Only below the build directory is what the phase saw.
					if let Ok(relative) = directory.strip_prefix(&build_top)
						&& kept.join(relative).is_dir()
					{
						self.directory = directory;
					}
				}
			}
			Some(None) => {
				self.dumped = Err(format!(
					"'{VARIABLES}' in the build directory cannot be read as exported variables, so the environment is the one the builder started with"
				));
			}
			None => {
				self.dumped = Err(format!(
					"no '{VARIABLES}' of the build user is in the build directory, so the environment is the one the builder started with"
				));
			}
		}
		self.shell = self.find_shell();
		self.program = match choice {
			Choice::Shell => Program::Shell,
			Choice::Command(command) => Program::Command(command),
			Choice::Phase(phase) => Program::Phase(phase),
			Choice::Failed => self.failed(),
			Choice::Builder => Program::Builder,
		};
		if matches!(self.program, Program::Builder) {
			self.directory = build_top;
			if !recorded {
				self.differences.push(
					"files that noxi gives the builder, such as those of 'passAsFile', were not recorded by the version that ran the build, so the ones it can tell from others are as the build left them"
						.into(),
				);
			}
		}
	}

	/// The program that runs what failed again: the phase with stdenv, or else
	/// the whole builder.
	fn failed(&self) -> Program {
		match self.record.phase() {
			Some(phase)
				if self.stdenv()
					&& self.shell.as_ref().is_some_and(|shell| shell.bash)
					&& self.record.json["ended"]["success"] != true
					&& !self.is_early(phase) =>
			{
				Program::Phase(phase.to_owned())
			}
			_ => Program::Builder,
		}
	}

	/// Whether `phase` of stdenv comes before `buildPhase` and may have
	/// changed the files it would begin with.
	fn is_early(&self, phase: &str) -> bool {
		EARLY.contains(&phase)
			|| ["prePhases", "preConfigurePhases"].iter().any(|list| {
				self.env.get(list.as_bytes()).is_some_and(|phases| {
					phases
						.split(u8::is_ascii_whitespace)
						.any(|listed| listed == phase.as_bytes())
				})
			})
	}

	/// Put into the new sandbox what the program is to find there.
	fn fill(&mut self) -> Result<()> {
		let builds = matches!(self.program, Program::Builder);
		let build = self.top.join("build");
		if builds {
			create_directory(&build, 0o700)?;
			for (name, contents) in &self.start_files {
				fs::write(build.join(name), contents)?;
			}
		}
		self.chroot = sandbox::setup_chroot(
			&self.top.join("chroot"),
			Path::new(store_dir()),
			!self.access.network,
			None,
		)?;
		if let Some(attributes) = self.start_files.get(ATTRIBUTES) {
			fs::write(self.chroot.join("etc/noxi-attrs.sh"), attributes)?;
		}
		// SAFETY: getuid cannot fail.
		let uid = unsafe { libc::getuid() };
		if self.record.json["uid"] != uid {
			self.differences.push(format!(
				"the sandbox's user is uid {uid} outside it, and was {}",
				self.record.json["uid"]
			));
		}
		if builds {
			return Ok(());
		}

		let record = &self.record;
		let kept = record.directory.join("build");
		let mut problems = Vec::new();
		if fs::symlink_metadata(&kept).is_ok_and(|metadata| metadata.is_dir()) {
			copy_tree(&kept, &build, &mut problems)?;
			// Keeping the directory made it readable to everyone.
			fs::set_permissions(&build, fs::Permissions::from_mode(0o700))?;
		} else {
			fs::create_dir(&build)?;
			self.differences.push(format!(
				"the build directory '{}' is gone, so it starts empty",
				kept.display()
			));
		}
		let chroot_store = self.chroot.join(store_dir().trim_start_matches('/'));
		for (name, output) in record.outputs() {
			match output.filter(|output| fs::symlink_metadata(output).is_ok()) {
				Some(output) => copy_tree(
					&output,
					&chroot_store.join(output.file_name().expect("a store path")),
					&mut problems,
				)?,
				None => self.differences.push(format!(
					"what the build had written to output '{name}' was not kept or is gone"
				)),
			}
		}
		if !problems.is_empty() {
			let shown = problems.len().min(5);
			self.differences.push(format!(
				"{} could not be copied: {}{}",
				plural(problems.len(), "kept file", "kept files"),
				problems[..shown].join(", "),
				if shown < problems.len() { ", ..." } else { "" }
			));
		}
		self.differences.push(
			"files and outputs are as the failed build left them, not as they were when its last phase began ('--builder' runs the whole builder in an empty directory instead)"
				.into(),
		);
		self.differences.push(if self.stdenv() {
			"processes, and shell functions and unexported variables that the phases set, are gone, but for 'foundMakefile' of stdenv, which is worked out again"
		} else {
			"processes, shell functions and unexported variables of the failed build are gone"
		}
		.into());
		Ok(())
	}

	/// The host path of `path` in the sandbox, through its mounts.
	fn on_host(&self, path: &Path) -> Option<PathBuf> {
		let mut path = path.to_owned();
		for _ in 0..40 {
			let bind = self
				.binds
				.iter()
				.filter(|bind| path.starts_with(&bind.target))
				.max_by_key(|bind| bind.target.components().count())?;
			let rest = path.strip_prefix(&bind.target).ok()?;
			// Follow links as the sandbox would, one component at a time.
			let (mut host, mut inside) = (bind.source.clone(), bind.target.clone());
			let mut components = rest.components();
			let mut link = None;
			while let Some(component) = components.next() {
				host.push(component);
				if let Ok(target) = fs::read_link(&host) {
					link = Some(inside.join(target).join(components.as_path()));
					break;
				}
				inside.push(component);
			}
			match link {
				Some(target) => path = normalised(&target),
				None => return host.exists().then_some(host),
			}
		}
		None
	}

	/// A shell for commands: the builder if it is one, else the first bash
	/// among the inputs, else the sandbox's `/bin/sh`.
	fn find_shell(&self) -> Option<Shell> {
		let builder = self.record.text("builder");
		let name = Path::new(builder).file_name().unwrap_or_default();
		let is_bash = |path: &Path| {
			self.on_host(path).is_some_and(|host| {
				fs::canonicalize(&host)
					.unwrap_or(host)
					.file_name()
					.is_some_and(|name| name.as_bytes().starts_with(b"bash"))
			})
		};
		if name == "bash" || name == "sh" && is_bash(Path::new(builder)) {
			return Some(Shell {
				path: builder.to_owned(),
				bash: true,
			});
		}
		let mut candidates: Vec<PathBuf> = self
			.binds
			.iter()
			.map(|bind| bind.target.join("bin/bash"))
			.collect();
		candidates.sort_by_key(|path| {
			// The plain bash of stdenv, before an interactive one.
			let text = path.to_string_lossy().into_owned();
			(text.contains("interactive"), text)
		});
		if let Some(bash) = candidates
			.into_iter()
			.find(|path| self.on_host(path).is_some_and(|host| host.is_file()))
		{
			return Some(Shell {
				path: bash.to_string_lossy().into_owned(),
				bash: true,
			});
		}
		let path = if name == "sh" || name == "ash" || name == "dash" {
			builder.to_owned()
		} else {
			self.on_host(Path::new("/bin/sh"))?;
			"/bin/sh".to_owned()
		};
		Some(Shell { path, bash: false })
	}

	pub fn record(&self) -> &Record {
		&self.record
	}

	/// What is not as it was during the build when the program runs.
	pub fn differences(&self) -> Vec<String> {
		let mut differences = self.differences.clone();
		// The builder itself starts as it did, without what it left.
		let starts = matches!(self.program, Program::Builder);
		if !starts && let Err(reason) = &self.dumped {
			differences.push(reason.clone());
		}
		for (name, from) in &self.impure {
			differences.push(format!(
				"the impure variable '{name}' was not recorded and {}",
				if starts || self.dumped.is_err() {
					from.as_str()
				} else if self.env.contains_key(name.as_bytes()) {
					"has its value from the 'env-vars' that the build left, not from here"
				} else {
					"is not set, as the 'env-vars' that the build left does not have it"
				}
			));
		}
		differences
	}

	/// The directory the program starts in.
	pub fn directory(&self) -> &Path {
		&self.directory
	}

	/// What runs.
	pub fn what(&self) -> String {
		match &self.program {
			Program::Shell => format!(
				"shell {}",
				self.shell
					.as_ref()
					.map_or("(the sandbox has none)", |shell| shell.path.as_str())
			),
			Program::Command(command) => command.join(" "),
			Program::Phase(phase) => format!("phase {phase}"),
			Program::Builder => "the derivation's builder".into(),
		}
	}

	pub fn is_shell(&self) -> bool {
		matches!(self.program, Program::Shell)
	}

	/// Whether the inputs have a stdenv whose functions a shell can load.
	fn stdenv(&self) -> bool {
		self.setup()
			.is_some_and(|setup| self.on_host(&setup).is_some())
	}

	/// The functions of the stdenv the derivation names, which is no variable
	/// of the environment with structured attributes.
	fn setup(&self) -> Option<PathBuf> {
		let stdenv = match self.env.get(b"stdenv".as_slice()) {
			Some(stdenv) => stdenv.clone(),
			None => {
				let json: Value =
					serde_json::from_slice(self.start_files.get(ATTRIBUTES_JSON)?).ok()?;
				let stdenv = json["stdenv"].as_str().or(json["env"]["stdenv"].as_str())?;
				stdenv.as_bytes().to_vec()
			}
		};
		Some(Path::new(std::ffi::OsStr::from_bytes(&stdenv)).join("setup"))
	}

	/// What `status` of the program says about the failure of the build, whose
	/// builder named the phases in `seen` this time.
	fn outcome(&self, status: ExitStatus, seen: &[String]) -> Outcome {
		let record = &self.record;
		let what = self.what();
		let now = status.describe();
		let store = self.chroot.join(store_dir().trim_start_matches('/'));
		let (failed, builds, skipped) = match &self.program {
			Program::Builder => (true, true, false),
			Program::Phase(phase) => (
				record.phase() == Some(phase),
				false,
				status.success() && self.stdenv() && !seen.contains(phase),
			),
			_ => (false, false, false),
		};
		let missing: Vec<String> = record
			.expected()
			.filter(|(_, file)| {
				builds && status.success() && fs::symlink_metadata(store.join(file)).is_err()
			})
			.map(|(name, _)| name.to_owned())
			.collect();
		let ended = &record.json["ended"];
		let then = match record.ended() {
			None => "how the failed build ended was not recorded".to_owned(),
			Some(text) if ended["finished"] == true => {
				format!("the builder of the failed build {text}")
			}
			Some(text) => format!("the failed build was stopped: {text}"),
		};
		let (reproduced, says) = if skipped {
			(
				failed.then_some(false),
				format!(
					"{what} was not run: stdenv leaves it out by the variables of the derivation, such as doCheck, doInstallCheck, doDist and dontBuild"
				),
			)
		} else if !failed {
			(None, format!("{what} {now}"))
		} else if !missing.is_empty() {
			let left = record.outputs();
			let same = ended["success"] == true
				&& record
					.expected()
					.filter(|(name, _)| !left.contains_key(*name))
					.map(|(name, _)| name)
					.eq(missing.iter().map(String::as_str));
			(
				Some(same),
				format!(
					"{what} {now} without making output {}, so the build fails{}",
					missing
						.iter()
						.map(|name| format!("'{name}'"))
						.collect::<Vec<_>>()
						.join(" and "),
					if same {
						", as it did".to_owned()
					} else {
						format!(". The failure of the build was not reproduced: {then}")
					}
				),
			)
		} else if status.success() && ended["success"] == true {
			(
				Some(false),
				format!(
					"{what} {now}, as it did in the failed build. The failure was not reproduced: it came after the builder, when noxi checked the outputs, which a replay does not do"
				),
			)
		} else if status.success() || record.ended().is_some_and(|text| text != now) {
			(
				Some(false),
				format!("{what} {now}. The failure of the build was not reproduced: {then}"),
			)
		} else if record.ended().is_none() {
			(None, format!("{what} {now}; {then}"))
		} else if builds && seen.last().map(String::as_str) != record.phase() {
			let phase = |phase: Option<&str>| {
				phase.map_or_else(|| "before any phase".into(), |phase| format!("in {phase}"))
			};
			(
				Some(false),
				format!(
					"{what} {now} {}. The failure of the build was not reproduced: that was {}",
					phase(seen.last().map(String::as_str)),
					phase(record.phase())
				),
			)
		} else {
			(
				None,
				format!(
					"{what} {now}. That is the status of the failed build too; whether it has the same reason, only the output tells"
				),
			)
		};
		Outcome {
			status,
			missing,
			skipped,
			reproduced,
			says,
		}
	}

	/// Run the program, passing its output to `log`. A shell takes this
	/// process's terminal instead.
	pub fn run(&self, log: &mut dyn FnMut(&[u8])) -> Result<Outcome> {
		let record = &self.record;
		let program = &self.program;
		let shell = || {
			self.shell.as_ref().ok_or_else(|| {
				BuildError::Other(
					"the sandbox has no shell; name a program in it with '--command' by its absolute path"
						.into(),
				)
			})
		};
		let quoted = |text: &[u8]| {
			let mut quoted = b"'".to_vec();
			for byte in text {
				match byte {
					b'\'' => quoted.extend_from_slice(b"'\\''"),
					byte => quoted.push(*byte),
				}
			}
			quoted.push(b'\'');
			quoted
		};
		// Loading stdenv changes the variables, so they are set again after.
		let prelude = |out: &mut Vec<u8>| {
			// The attributes, before stdenv, as its default builder loads them.
			if self.start_files.contains_key(ATTRIBUTES) {
				out.extend_from_slice(b"source /etc/noxi-attrs.sh\n");
			}
			if !self.stdenv() {
				return;
			}
			let setup = self.setup().expect("checked by stdenv");
			out.extend_from_slice(b"source ");
			out.extend_from_slice(&quoted(setup.as_os_str().as_bytes()));
			out.extend_from_slice(b" > /dev/null\ntrap - EXIT ERR\nset +e +u +o pipefail\n");
			for (name, value) in &self.env {
				if is_name(name) && !is_shell_variable(name) {
					out.extend_from_slice(b"export ");
					out.extend_from_slice(name);
					out.push(b'=');
					out.extend_from_slice(&quoted(value));
					out.push(b'\n');
				}
			}
			out.extend_from_slice(&self.arrays);
			out.extend_from_slice(b"cd ");
			out.extend_from_slice(&quoted(self.directory.as_os_str().as_bytes()));
			out.push(b'\n');
			let phase = match program {
				Program::Phase(phase) => phase.as_str(),
				_ => record.phase().unwrap_or_default(),
			};
			out.extend_from_slice(FOUND_MAKEFILE);
			out.extend_from_slice(b"noxiFoundMakefile ");
			out.extend_from_slice(&quoted(phase.as_bytes()));
			out.extend_from_slice(b"\nunset -f noxiFoundMakefile\n");
		};
		let directory = self.directory.clone();
		let mut env = self.env.clone();
		env.insert(b"PWD".to_vec(), directory.as_os_str().as_bytes().to_vec());
		let interactive = matches!(program, Program::Shell);
		let (builder, args): (Vec<u8>, Vec<Vec<u8>>) = match program {
			Program::Shell => {
				let shell = shell()?;
				let mut script = Vec::new();
				if shell.bash {
					prelude(&mut script);
				}
				script.extend_from_slice(b"PS1='[replay] \\w \\$ '\n");
				let file = self.chroot.join("etc/noxi-replay.sh");
				fs::write(&file, script)?;
				if shell.bash {
					(
						shell.path.clone().into(),
						vec![
							b"--noprofile".to_vec(),
							b"--rcfile".to_vec(),
							b"/etc/noxi-replay.sh".to_vec(),
							b"-i".to_vec(),
						],
					)
				} else {
					env.insert(b"ENV".to_vec(), b"/etc/noxi-replay.sh".to_vec());
					(shell.path.clone().into(), vec![b"-i".to_vec()])
				}
			}
			Program::Command(command) if command[0].starts_with('/') && self.shell.is_none() => (
				command[0].clone().into(),
				command[1..].iter().map(|arg| arg.clone().into()).collect(),
			),
			Program::Command(command) => {
				let shell = shell()?;
				let mut script = Vec::new();
				if shell.bash {
					prelude(&mut script);
				}
				script.extend_from_slice(b"\"$@\"");
				let mut args = vec![b"-c".to_vec(), script, b"noxi-replay".to_vec()];
				args.extend(command.iter().map(|arg| arg.clone().into_bytes()));
				(shell.path.clone().into(), args)
			}
			Program::Phase(phase) => {
				let shell = shell()?;
				let mut script = Vec::new();
				prelude(&mut script);
				// As in the builder: stdenv turns off `-u` when it is loaded, and
				// its exit handler runs `failureHook`.
				script.extend_from_slice(b"set -e -o pipefail\nif [ \"$(type -t exitHandler)\" = function ]; then trap exitHandler EXIT; fi\nif [ \"$(type -t runPhase)\" = function ]; then runPhase \"$1\"; else curPhase=$1; eval \"${!curPhase:-$curPhase}\"; fi");
				(
					shell.path.clone().into(),
					vec![
						b"-c".to_vec(),
						script,
						b"noxi-replay".to_vec(),
						phase.clone().into(),
					],
				)
			}
			Program::Builder => {
				let strings = |value: &Value| -> Option<Vec<Vec<u8>>> {
					value.as_array()?.iter().map(bytes_from_json).collect()
				};
				// The environment the builder starts with, not the one it left.
				env = self.start.clone();
				(
					bytes_from_json(&record.json["builder"]).unwrap_or_default(),
					strings(&record.json["args"]).unwrap_or_default(),
				)
			}
		};
		let terminal = interactive.then(Terminal::take).transpose()?;
		let relay = |master: RawFd| {
			if let Some(terminal) = &terminal {
				terminal.relay(master);
			}
		};
		let spec = SandboxSpec {
			chroot_root: self.chroot.clone(),
			chroot: true,
			store_dir: PathBuf::from(store_dir()),
			binds: self.binds.clone(),
			sandboxed: !self.access.network,
			build_user: None,
			build_user_groups: Vec::new(),
			kvm: self.access.kvm,
			shm_size: self.access.shm_size.clone(),
			allow_new_privileges: self.access.allow_new_privileges,
			require_drop_supplementary_groups: false,
			filter_syscalls: self.access.filter_syscalls,
			build_dir_in_sandbox: PathBuf::from(record.text("buildDirInSandbox")),
			working_dir: Some(directory),
			builtin: None,
			external: None,
			drv_path: record.drv_path().to_owned(),
			builder,
			args,
			env: env
				.into_iter()
				.map(|(mut name, value)| {
					name.push(b'=');
					name.extend(value);
					name
				})
				.collect(),
			max_silent_time: 0,
			timeout: 0,
			terminal: interactive.then_some(&relay),
		};
		let (mut line, mut seen) = (Vec::new(), Vec::new());
		let status = sandbox::run_cancellable(
			&spec,
			&mut || {},
			&mut |data: &[u8]| {
				for part in data.split_inclusive(|byte| matches!(byte, b'\n' | b'\r')) {
					line.extend_from_slice(part);
					if part.ends_with(b"\n") || part.ends_with(b"\r") {
						line.pop();
						seen.extend(phase_of_line(&line));
						line.clear();
					}
				}
				log(data);
			},
			&interrupted,
		)?;
		Ok(self.outcome(status, &seen))
	}
}

/// `path` without `.` and `..`, as text: no component is a link here.
fn normalised(path: &Path) -> PathBuf {
	let mut out = PathBuf::new();
	for component in path.components() {
		match component {
			std::path::Component::ParentDir => {
				out.pop();
			}
			std::path::Component::CurDir => {}
			component => out.push(component),
		}
	}
	out
}

fn is_name(name: &[u8]) -> bool {
	name.first()
		.is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
		&& name
			.iter()
			.all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

/// Variables a shell sets by itself, some of them read-only.
fn is_shell_variable(name: &[u8]) -> bool {
	matches!(
		name,
		b"SHLVL"
			| b"_"
			| b"PWD"
			| b"OLDPWD"
			| b"PPID"
			| b"UID"
			| b"EUID"
			| b"SHELLOPTS"
			| b"BASHOPTS"
			| b"PS1"
	)
}

/// The variables a shell exported.
#[derive(Debug, Default)]
struct Exports {
	variables: BTreeMap<Vec<u8>, Vec<u8>>,
	/// The declarations of exported arrays, which no process inherits.
	arrays: Vec<u8>,
}

/// How long the array `(...)` is that `text` begins with, by the quotes that
/// bash writes around its values.
fn array_length(text: &[u8]) -> Option<usize> {
	let (mut at, mut quote) = (1, None);
	loop {
		match (quote, *text.get(at)?) {
			(Some(_), b'\\') => at += 1,
			(Some(end), byte) if byte == end => quote = None,
			(None, byte @ (b'"' | b'\'')) => quote = Some(byte),
			(None, b')') => return Some(at + 1),
			(None, b'\n') => return None,
			_ => {}
		}
		at += 1;
	}
}

/// Parse bash's `export` output, `declare -x NAME="VALUE"` for each variable.
fn parse_exports(text: &[u8]) -> Option<Exports> {
	let (mut variables, mut arrays) = (BTreeMap::new(), Vec::new());
	let mut rest = text;
	while !rest.is_empty() {
		if rest[0] == b'\n' {
			rest = &rest[1..];
			continue;
		}
		let declaration = rest;
		// Attributes such as `-ix` come with the `x`.
		rest = rest
			.strip_prefix(b"declare -")
			.or_else(|| rest.strip_prefix(b"export "))?;
		if let Some(space) = rest.iter().position(|b| *b == b' ')
			&& rest[..space].iter().all(u8::is_ascii_alphabetic)
			&& rest[..space].contains(&b'x')
		{
			rest = &rest[space + 1..];
		}
		let end = rest.iter().position(|b| matches!(b, b'=' | b'\n'))?;
		let name = rest[..end].to_vec();
		if rest[end] == b'\n' {
			// Exported without a value.
			rest = &rest[end + 1..];
			continue;
		}
		rest = &rest[end + 1..];
		if rest.starts_with(b"(") {
			rest = &rest[array_length(rest)?..];
			let length = declaration.len() - rest.len();
			if is_name(&name) && declaration.starts_with(b"declare -") {
				arrays.extend_from_slice(&declaration[..length]);
				arrays.push(b'\n');
			}
			rest = rest.strip_prefix(b"\n")?;
			continue;
		}
		let mut value = Vec::new();
		if let Some(quoted) = rest.strip_prefix(b"\"") {
			rest = quoted;
			loop {
				match rest {
					[b'"', after @ ..] => {
						rest = after;
						break;
					}
					[b'\\', escaped @ (b'"' | b'\\' | b'$' | b'`'), after @ ..] => {
						value.push(*escaped);
						rest = after;
					}
					[byte, after @ ..] => {
						value.push(*byte);
						rest = after;
					}
					[] => return None,
				}
			}
		} else {
			rest = rest.strip_prefix(b"$'")?;
			loop {
				match rest {
					[b'\'', after @ ..] => {
						rest = after;
						break;
					}
					[b'\\', digits @ ..]
						if digits.first().is_some_and(|b| (b'0'..=b'7').contains(b)) =>
					{
						let count = digits
							.iter()
							.take(3)
							.take_while(|b| (b'0'..=b'7').contains(*b))
							.count();
						value.push(
							digits[..count]
								.iter()
								.fold(0u32, |sum, digit| sum * 8 + u32::from(digit - b'0'))
								as u8,
						);
						rest = &digits[count..];
					}
					[b'\\', escaped, after @ ..] => {
						value.push(match escaped {
							b'a' => 7,
							b'b' => 8,
							b't' => b'\t',
							b'n' => b'\n',
							b'v' => 11,
							b'f' => 12,
							b'r' => b'\r',
							b'E' | b'e' => 27,
							b'\\' | b'\'' | b'"' | b'?' => *escaped,
							_ => return None,
						});
						rest = after;
					}
					[byte, after @ ..] => {
						value.push(*byte);
						rest = after;
					}
					[] => return None,
				}
			}
		}
		variables.insert(name, value);
		rest = rest.strip_prefix(b"\n")?;
	}
	(!variables.is_empty()).then_some(Exports { variables, arrays })
}

/// Copy a file tree with its modes and times. What cannot be read, and what
/// is neither a file, a directory nor a link, is named in `problems`.
fn copy_tree(from: &Path, to: &Path, problems: &mut Vec<String>) -> Result<()> {
	if interrupted() {
		return Err(BuildError::Cancelled);
	}
	let metadata = fs::symlink_metadata(from)?;
	let kind = metadata.file_type();
	if kind.is_symlink() {
		std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
	} else if kind.is_dir() {
		fs::create_dir(to)?;
		match fs::read_dir(from) {
			Ok(entries) => {
				for entry in entries {
					let entry = entry?;
					copy_tree(&entry.path(), &to.join(entry.file_name()), problems)?;
				}
			}
			Err(_) => problems.push(from.display().to_string()),
		}
		fs::set_permissions(to, fs::Permissions::from_mode(metadata.mode() & 0o7777))?;
	} else if kind.is_file() {
		let source = fs::OpenOptions::new()
			.read(true)
			.custom_flags(libc::O_NOFOLLOW)
			.open(from);
		let Ok(mut source) = source else {
			problems.push(from.display().to_string());
			return Ok(());
		};
		let mut target = fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(to)?;
		copy_contents(&mut source, &mut target)?;
		// Without the set-user-ID bits, which the sandbox forbids anyway.
		fs::set_permissions(to, fs::Permissions::from_mode(metadata.mode() & 0o777))?;
	} else {
		problems.push(from.display().to_string());
		return Ok(());
	}
	// Build tools such as make compare these.
	let path = CString::new(to.as_os_str().as_bytes()).expect("read from the file system");
	let times = [
		libc::timespec {
			tv_sec: metadata.atime(),
			tv_nsec: metadata.atime_nsec(),
		},
		libc::timespec {
			tv_sec: metadata.mtime(),
			tv_nsec: metadata.mtime_nsec(),
		},
	];
	// SAFETY: a NUL-terminated path and two timespecs.
	unsafe {
		libc::utimensat(
			libc::AT_FDCWD,
			path.as_ptr(),
			times.as_ptr(),
			libc::AT_SYMLINK_NOFOLLOW,
		);
	}
	Ok(())
}

/// Copy what a file holds, and leave out the holes of a sparse one.
fn copy_contents(source: &mut File, target: &mut File) -> Result<()> {
	let length = source.metadata()?.len();
	let descriptor = source.as_raw_fd();
	let seek = |whence: libc::c_int, from: u64| {
		// SAFETY: a plain call on a descriptor that is open here.
		let found = unsafe { libc::lseek(descriptor, from as libc::off_t, whence) };
		u64::try_from(found).map_err(|_| io::Error::last_os_error())
	};
	let mut at = 0;
	while at < length {
		let data = match seek(libc::SEEK_DATA, at) {
			Ok(data) => data,
			// Only a hole is left.
			Err(error) if error.raw_os_error() == Some(libc::ENXIO) => break,
			// The file system does not tell holes.
			Err(_) => at,
		};
		let end = seek(libc::SEEK_HOLE, data).unwrap_or(length);
		source.seek(SeekFrom::Start(data))?;
		target.seek(SeekFrom::Start(data))?;
		at = data;
		while at < end {
			if interrupted() {
				return Err(BuildError::Cancelled);
			}
			let copied = io::copy(&mut source.by_ref().take((end - at).min(16 << 20)), target)?;
			if copied == 0 {
				break;
			}
			at += copied;
		}
		if at < end {
			break;
		}
	}
	target.set_len(length)?;
	Ok(())
}

/// This process's terminal, handed to a shell in the sandbox and put back
/// afterwards.
struct Terminal {
	before: libc::termios,
	started: AtomicBool,
	size: std::sync::Mutex<Option<(u16, u16)>>,
}

impl Terminal {
	fn take() -> Result<Self> {
		// SAFETY: `before` is filled by tcgetattr.
		let mut before: libc::termios = unsafe { std::mem::zeroed() };
		// SAFETY: `before` is writable.
		if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut before) } != 0 {
			return Err(BuildError::Other(
				"a shell needs a terminal; use '--command' or '--rerun' without one".into(),
			));
		}
		let mut raw = before;
		// SAFETY: `raw` is a valid termios.
		unsafe {
			libc::cfmakeraw(&mut raw);
			libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
		}
		Ok(Self {
			before,
			started: AtomicBool::new(false),
			size: std::sync::Mutex::new(None),
		})
	}

	/// Pass on what is typed, and changes of the window's size. Called again
	/// and again while the shell runs.
	fn relay(&self, master: RawFd) {
		// SAFETY: `size` is written by the ioctl and read by the next one.
		unsafe {
			let mut size: libc::winsize = std::mem::zeroed();
			if libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ, &mut size) == 0 {
				let mut last = self.size.lock().unwrap_or_else(|e| e.into_inner());
				if *last != Some((size.ws_row, size.ws_col)) {
					libc::ioctl(master, libc::TIOCSWINSZ, &size);
					*last = Some((size.ws_row, size.ws_col));
				}
			}
		}
		if self.started.swap(true, Ordering::Relaxed) {
			return;
		}
		// SAFETY: a duplicate this thread owns.
		let copy = unsafe { libc::fcntl(master, libc::F_DUPFD_CLOEXEC, 3) };
		if copy < 0 {
			return;
		}
		// The thread ends with the process: it may be blocked reading.
		std::thread::spawn(move || {
			// SAFETY: duplicated above.
			let mut master = unsafe { File::from_raw_fd(copy) };
			let mut buffer = [0u8; 4096];
			loop {
				// SAFETY: `buffer` is writable.
				let count = unsafe {
					libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len())
				};
				use std::io::Write;
				if count <= 0 || master.write_all(&buffer[..count as usize]).is_err() {
					return;
				}
			}
		});
	}
}

impl Drop for Terminal {
	fn drop(&mut self) {
		// SAFETY: restoring what tcgetattr returned.
		unsafe {
			libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.before);
		}
	}
}

/// Make the terminal the sandboxed process has as its standard error its
/// controlling one and its standard input, with the usual line editing.
pub(crate) fn attach_terminal() -> io::Result<()> {
	// SAFETY: plain calls on this process's descriptors.
	unsafe {
		let mut term: libc::termios = std::mem::zeroed();
		if libc::tcgetattr(libc::STDERR_FILENO, &mut term) != 0 {
			return Err(io::Error::last_os_error());
		}
		term.c_iflag = libc::ICRNL | libc::IXON | libc::IUTF8;
		term.c_oflag = libc::OPOST | libc::ONLCR;
		term.c_cflag = libc::CREAD | libc::CS8 | libc::HUPCL;
		term.c_lflag = libc::ISIG
			| libc::ICANON
			| libc::IEXTEN
			| libc::ECHO
			| libc::ECHOE
			| libc::ECHOK
			| libc::ECHOCTL
			| libc::ECHOKE;
		for (index, value) in [
			(libc::VINTR, 3),
			(libc::VQUIT, 28),
			(libc::VERASE, 127),
			(libc::VKILL, 21),
			(libc::VEOF, 4),
			(libc::VSTART, 17),
			(libc::VSTOP, 19),
			(libc::VSUSP, 26),
			(libc::VMIN, 1),
			(libc::VTIME, 0),
		] {
			term.c_cc[index] = value;
		}
		if libc::tcsetattr(libc::STDERR_FILENO, libc::TCSANOW, &term) != 0
			|| libc::ioctl(libc::STDERR_FILENO, libc::TIOCSCTTY, 0) != 0
			|| libc::dup2(libc::STDERR_FILENO, libc::STDIN_FILENO) < 0
		{
			return Err(io::Error::last_os_error());
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_the_caller_and_root_may_have_written_a_record() {
		assert_eq!(untrusted("it", 1000, 0o100644, 1000), None);
		assert_eq!(untrusted("it", 0, 0o40755, 1000), None);
		// A build user, or anyone else, may not vouch for a record.
		assert!(untrusted("it", 30001, 0o100644, 1000).is_some());
		assert!(untrusted("it", 1001, 0o100600, 1000).is_some());
		for mode in [0o100664, 0o100646, 0o40777] {
			assert!(untrusted("it", 1000, mode, 1000).is_some());
		}
	}

	#[test]
	fn phases_come_from_messages_and_lines() {
		for (line, phase) in [
			(
				&br#"@nix {"action":"setPhase","phase":"buildPhase"}"#[..],
				Some("buildPhase"),
			),
			(br#"@nix {"action":"msg","phase":"x"}"#, None),
			(b"@nix not json", None),
			(b"Running phase: installPhase", Some("installPhase")),
			(b"Running phase: a b", None),
			(b"make: Running phase: x", None),
		] {
			assert_eq!(phase_of_line(line).as_deref(), phase);
		}
	}

	fn text_of(bytes: &[u8]) -> &str {
		std::str::from_utf8(bytes).unwrap()
	}

	#[test]
	fn exported_variables_are_read_as_bash_writes_them() {
		let text = br#"declare -x A="plain"
declare -x B="a \"q\" \$x \\ \`c\`
second line"
declare -x C=$'tab\there\n\001 \'q\''
declare -x D
declare -ix E="5"
declare -ax F=([0]="a) b" [1]=$'c\'\n)')
declare -Ax G=([x]="\")" )
declare -x H="last"
"#;
		let Exports { variables, arrays } = parse_exports(text).unwrap();
		let get = |name: &str| variables.get(name.as_bytes()).map(Vec::as_slice);
		assert_eq!(get("A"), Some(&b"plain"[..]));
		assert_eq!(get("B"), Some(&b"a \"q\" $x \\ `c`\nsecond line"[..]));
		assert_eq!(get("C"), Some(&b"tab\there\n\x01 'q'"[..]));
		assert_eq!(get("D"), None);
		assert_eq!(get("E"), Some(&b"5"[..]));
		assert_eq!((get("F"), get("G")), (None, None));
		assert_eq!(get("H"), Some(&b"last"[..]));
		assert_eq!(
			text_of(&arrays),
			"declare -ax F=([0]=\"a) b\" [1]=$'c\\'\\n)')\ndeclare -Ax G=([x]=\"\\\")\" )\n"
		);
		// Anything else is not guessed at.
		assert!(parse_exports(b"rm -rf /\n").is_none());
		assert!(parse_exports(b"declare -x A=\"unfinished").is_none());
		assert!(parse_exports(b"declare -ax A=([0]=\"x\"\nrm\n").is_none());
	}
}
