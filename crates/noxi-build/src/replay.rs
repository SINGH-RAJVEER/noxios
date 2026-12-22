//! Running commands in the sandbox of a build that failed.
//!
//! A build that keeps its directory on failure also leaves a [`Record`] of
//! its sandbox beside it, as `nix-PID-N/noxi-replay.json` next to
//! `nix-PID-N/build`, and the outputs it had begun as `nix-PID-N/outputs`.
//! Neither is visible to the builder. [`prepare`] sets the same sandbox up
//! again over copies, so replaying does not change what was kept, and lists
//! what cannot be the same.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use nix_compat::store_path::store_dir;
use serde_json::{Map, Value, json};

use crate::error::{BuildError, Result};
use crate::sandbox::{self, Bind, ExitStatus, SandboxSpec};

const RECORD: &str = "noxi-replay.json";
const OUTPUTS: &str = "outputs";
const VARIABLES: &str = "env-vars";
const VERSION: u64 = 1;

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

/// The part of a [`Record`] known before the builder starts. The values of
/// impure environment variables may be secrets, so only their names are kept.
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
		"impureEnv": if spec.sandboxed { Vec::new() } else { impure.iter().collect() },
		"binds": spec.binds.iter()
			.filter(|bind| bind.target != spec.build_dir_in_sandbox)
			.map(|bind| json!({
				"target": bind.target,
				"source": bind.source,
				"optional": bind.optional,
				"present": bind.source.exists(),
			}))
			.collect::<Vec<_>>(),
	});
	match value {
		Value::Object(map) => map,
		_ => unreachable!("built as an object"),
	}
}

/// Leave the record of a failed build in its temporary directory `top`, with
/// the outputs in `outputs` moved beside it.
pub(crate) fn keep(
	top: &Path,
	mut record: Map<String, Value>,
	outputs: &[(String, PathBuf)],
	phase: Option<&str>,
	failure: Option<&str>,
	build_uid: Option<u32>,
) -> io::Result<()> {
	let mut kept = Map::new();
	// SAFETY: geteuid cannot fail.
	let root = unsafe { libc::geteuid() } == 0;
	for (name, path) in outputs {
		if fs::symlink_metadata(path).is_err() {
			continue;
		}
		// CppNix discards what a failed build wrote to its outputs, which may
		// hold what a fetcher was given. They stay readable only by the user
		// who built, and a daemon, which builds for other users, keeps none.
		if root {
			kept.insert(
				name.clone(),
				json!({"name": path.file_name().map(|name| name.to_string_lossy()), "kept": false}),
			);
			continue;
		}
		let directory = top.join(OUTPUTS);
		if !directory.is_dir() {
			fs::DirBuilder::new().mode(0o700).create(&directory)?;
			fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
		}
		let file = path.file_name().expect("a store path").to_owned();
		// A rename only: copying a large output would delay the failure.
		let result = crate::local::move_path(path, &directory.join(&file));
		kept.insert(
			name.clone(),
			json!({
				"name": file.to_string_lossy(),
				"kept": result.is_ok(),
			}),
		);
	}
	record.insert("outputs".into(), kept.into());
	record.insert("phase".into(), phase.into());
	record.insert("failure".into(), failure.into());
	record.insert("time".into(), now().into());
	// stdenv writes its variables where only the build user can read them. A
	// sandboxed build has nothing in them that its derivation does not say.
	if let Some(uid) = build_uid
		&& record["network"] == false
		&& let Some(variables) = read_own(&top.join("build").join(VARIABLES), uid)
	{
		fs::write(top.join(VARIABLES), variables)?;
	}
	fs::write(
		top.join(RECORD),
		serde_json::to_vec(&Value::Object(record)).expect("serialisable"),
	)?;
	fs::set_permissions(top.join(RECORD), fs::Permissions::from_mode(0o644))
}

/// The contents of a regular file of `uid`, which the builder may have
/// replaced with something else.
fn read_own(path: &Path, uid: u32) -> Option<Vec<u8>> {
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

/// How far ahead of this machine's clock a record's time may be.
const CLOCK_SKEW: u64 = 300;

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

/// The sandbox of a failed build and what the build left.
pub struct Record {
	/// The kept directory `nix-PID-N`.
	pub directory: PathBuf,
	json: Value,
}

impl Record {
	/// The record in `directory`, which may also be the `build` directory in
	/// it that the failure message names.
	pub fn read(directory: &Path) -> Result<Self> {
		let Some(directory) = Self::kept_in(directory) else {
			return Err(BuildError::Other(format!(
				"'{}' has no record of a sandbox; only builds noxi ran with '--keep-failed' leave one",
				directory.display()
			)));
		};
		let file = directory.join(RECORD);
		let refuse = |reason: String| {
			Err(BuildError::Other(format!(
				"not using '{}': {reason}",
				file.display()
			)))
		};
		// SAFETY: getuid cannot fail.
		let caller = unsafe { libc::getuid() };
		// The directory and the record are checked and read through the same
		// descriptors, so neither can be swapped in between.
		let opened = fs::OpenOptions::new()
			.read(true)
			.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
			.open(&directory)?;
		let metadata = opened.metadata()?;
		if let Some(reason) = untrusted("its directory", metadata.uid(), metadata.mode(), caller) {
			return refuse(reason);
		}
		let name = CString::new(RECORD).expect("no NUL");
		// SAFETY: both are valid, and the descriptor returned is owned below.
		let fd = unsafe {
			libc::openat(
				std::os::fd::AsRawFd::as_raw_fd(&opened),
				name.as_ptr(),
				libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
			)
		};
		if fd < 0 {
			return refuse(io::Error::last_os_error().to_string());
		}
		// SAFETY: openat returned a new descriptor.
		let mut opened = unsafe { File::from_raw_fd(fd) };
		let metadata = opened.metadata()?;
		if !metadata.is_file() {
			return refuse("it is not a regular file".into());
		}
		if let Some(reason) = untrusted("it", metadata.uid(), metadata.mode(), caller) {
			return refuse(reason);
		}
		let mut contents = Vec::new();
		opened.by_ref().take(16 << 20).read_to_end(&mut contents)?;
		let json: Value = serde_json::from_slice(&contents)
			.map_err(|e| BuildError::Other(format!("reading '{}': {e}", file.display())))?;
		if json["version"] != VERSION {
			return Err(BuildError::Other(format!(
				"'{}' was written by another version of noxi",
				file.display()
			)));
		}
		let time = json["time"].as_u64().unwrap_or(0);
		if time > now() + CLOCK_SKEW {
			return refuse(format!(
				"it says the build failed in the future, {time} seconds after 1970"
			));
		}
		Ok(Self { directory, json })
	}

	/// The kept directory `directory` is or is in, which has a record.
	pub fn kept_in(directory: &Path) -> Option<PathBuf> {
		if directory.join(RECORD).exists() {
			return Some(directory.to_owned());
		}
		directory
			.parent()
			.filter(|parent| parent.join(RECORD).exists())
			.map(Path::to_owned)
	}

	/// The records in `build_dir` of failed builds of `drv_path`, the newest
	/// first.
	pub fn find(build_dir: &Path, drv_path: &str) -> Result<Vec<Self>> {
		let mut records: Vec<Self> = match fs::read_dir(build_dir) {
			Ok(entries) => entries
				.flatten()
				.filter_map(|entry| Self::read(&entry.path()).ok())
				.filter(|record| record.drv_path() == drv_path)
				.collect(),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
			Err(error) => {
				return Err(BuildError::Other(format!(
					"reading '{}': {error}",
					build_dir.display()
				)));
			}
		};
		records.sort_by_key(|record| std::cmp::Reverse((record.time(), record.directory.clone())));
		Ok(records)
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

	/// The build's error message.
	pub fn failure(&self) -> Option<&str> {
		self.json["failure"].as_str()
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
						.filter(|_| kept)
						.map(|file| self.directory.join(OUTPUTS).join(file)),
				)
			})
			.collect()
	}

	/// Delete the kept directory with everything in it.
	pub fn remove(self) -> Result<()> {
		noxi_store::delete_path(&self.directory)?;
		Ok(())
	}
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

/// A sandbox ready to run [`Program`]s of a failed build.
pub struct Replay {
	/// Removed with the replay.
	top: PathBuf,
	chroot: PathBuf,
	record: Record,
	env: BTreeMap<Vec<u8>, Vec<u8>>,
	/// The directory the failed phase began in, below the build directory.
	directory: PathBuf,
	binds: Vec<Bind>,
	shell: Option<Shell>,
	/// What is not as it was during the build.
	pub differences: Vec<String>,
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

/// What a replay may give its sandbox, from the derivation and the settings
/// as they are now rather than from the record.
pub struct Allowed {
	/// Whether the derivation may use the network: it is fixed-output or
	/// impure.
	pub network: bool,
	/// The host paths that sandboxes get now, as targets and sources:
	/// `sandbox-paths`, and the certificates of builds with the network.
	pub host: Vec<(PathBuf, PathBuf)>,
	/// Where the files of the store are on this machine.
	pub real_store: PathBuf,
}

/// Set up the sandbox of `record` over copies of what the build left, below
/// `temporary`.
pub fn prepare(record: Record, temporary: &Path, allowed: &Allowed) -> Result<Replay> {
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
	if record.json["network"] != false && !allowed.network {
		return refuse(format!(
			"the record gives the sandbox the network, which '{}' does not have, as it is neither fixed-output nor impure; not using '{}'",
			record.drv_path(),
			record.directory.join(RECORD).display()
		));
	}
	let invalid = || {
		BuildError::Other(format!(
			"'{}' is damaged",
			record.directory.join(RECORD).display()
		))
	};
	let mut differences = Vec::new();

	let mut binds = Vec::new();
	let mut missing = Vec::new();
	let mut host = Vec::new();
	for bind in record.json["binds"].as_array().ok_or_else(invalid)? {
		let path = |name: &str| bind[name].as_str().map(PathBuf::from).ok_or_else(invalid);
		let (target, source) = (path("target")?, path("source")?);
		let permitted = match target.strip_prefix(store_dir()) {
			Ok(name) => source == target || source == allowed.real_store.join(name),
			Err(_) => allowed
				.host
				.iter()
				.any(|(to, from)| *to == target && *from == source),
		};
		if !permitted {
			return refuse(format!(
				"the record mounts '{}' at '{}', which neither the store nor the sandbox-paths setting has now; not using '{}'",
				source.display(),
				target.display(),
				record.directory.join(RECORD).display()
			));
		}
		let optional = bind["optional"] == true;
		let present = source.exists();
		if !present && !optional {
			missing.push(source.display().to_string());
			continue;
		}
		if present != (bind["present"] == true) {
			differences.push(format!(
				"'{}' {} the sandbox now",
				target.display(),
				if present {
					"was missing and is in"
				} else {
					"was in and is missing from"
				}
			));
		}
		if !target.starts_with(store_dir()) {
			host.push(target.display().to_string());
		}
		binds.push(Bind {
			target,
			source,
			optional,
		});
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
	if !host.is_empty() {
		differences.push(format!(
			"these come from the host as it is now: {}",
			host.join(", ")
		));
	}

	let mut env = BTreeMap::new();
	for entry in record.json["env"].as_array().ok_or_else(invalid)? {
		let entry = bytes_from_json(entry).ok_or_else(invalid)?;
		let split = entry.iter().position(|b| *b == b'=').ok_or_else(invalid)?;
		env.insert(entry[..split].to_vec(), entry[split + 1..].to_vec());
	}
	for name in record.json["impureEnv"].as_array().into_iter().flatten() {
		let name = name.as_str().ok_or_else(invalid)?;
		let value = std::env::var_os(name);
		differences.push(format!(
			"the impure variable '{name}' was not recorded and {}",
			if value.is_some() {
				"has its value from this environment"
			} else {
				"is empty, as it is not set here"
			}
		));
		env.insert(
			name.into(),
			value
				.map(|value| value.as_bytes().to_vec())
				.unwrap_or_default(),
		);
	}

	let top = tempfile::Builder::new()
		.prefix("noxi-replay-")
		.tempdir_in(temporary)?
		.keep();
	let mut replay = Replay {
		chroot: PathBuf::new(),
		env,
		directory: PathBuf::from(record.text("buildDirInSandbox")),
		binds,
		shell: None,
		differences,
		top,
		record,
	};
	replay.fill()?;
	Ok(replay)
}

impl Replay {
	/// Copy the kept files into the new sandbox.
	fn fill(&mut self) -> Result<()> {
		let record = &self.record;
		let kept = record.directory.join("build");
		let mut problems = Vec::new();
		let build = self.top.join("build");
		if kept.is_dir() {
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
		self.chroot = sandbox::setup_chroot(
			&self.top.join("chroot"),
			Path::new(store_dir()),
			record.json["network"] != true,
			None,
		)?;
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
		// SAFETY: getuid cannot fail.
		let uid = unsafe { libc::getuid() };
		if self.record.json["uid"] != uid {
			self.differences.push(format!(
				"the sandbox's user is uid {uid} outside it, and was {}",
				self.record.json["uid"]
			));
		}

		// The variables as stdenv dumped them when the phase began.
		let build_top = PathBuf::from(self.record.text("buildDirInSandbox"));
		let variables = fs::read(build.join(VARIABLES))
			.or_else(|_| fs::read(self.record.directory.join(VARIABLES)));
		match variables.ok().map(|text| parse_exports(&text)) {
			Some(Some(variables)) => {
				let recorded = std::mem::replace(&mut self.env, variables);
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
						&& build.join(relative).is_dir()
					{
						self.directory = directory;
					}
				}
			}
			Some(None) => self.differences.push(format!(
				"'{VARIABLES}' in the build directory cannot be read as exported variables, so the environment is the one the builder started with"
			)),
			None => self.differences.push(
				"the builder left no dump of its variables, so the environment is the one it started with".into(),
			),
		}
		self.shell = self.find_shell();
		self.differences.push(
			"processes, shell functions and unexported variables of the failed build are gone"
				.into(),
		);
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

	/// The directory commands start in.
	pub fn directory(&self) -> &Path {
		&self.directory
	}

	/// The shell commands run with, if the sandbox has one.
	pub fn shell(&self) -> Option<&str> {
		self.shell.as_ref().map(|shell| shell.path.as_str())
	}

	/// Whether the inputs have a stdenv whose functions a shell can load.
	fn stdenv(&self) -> bool {
		self.setup()
			.is_some_and(|setup| self.on_host(&setup).is_some())
	}

	fn setup(&self) -> Option<PathBuf> {
		let stdenv = self.env.get(b"stdenv".as_slice())?;
		Some(Path::new(std::ffi::OsStr::from_bytes(stdenv)).join("setup"))
	}

	/// The program that runs the failed phase again: the phase with stdenv, or
	/// else the whole builder.
	pub fn failed_phase(&self) -> Program {
		match self.record.phase() {
			Some(phase) if self.stdenv() && self.shell.as_ref().is_some_and(|sh| sh.bash) => {
				Program::Phase(phase.to_owned())
			}
			_ => Program::Builder,
		}
	}

	/// Run `program`, passing its output to `log`. [`Program::Shell`] takes
	/// this process's terminal instead.
	pub fn run(&self, program: &Program, log: &mut dyn FnMut(&[u8])) -> Result<ExitStatus> {
		let record = &self.record;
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
			if !self.stdenv() {
				return;
			}
			let setup = self.setup().expect("checked by stdenv");
			out.extend_from_slice(b"source ");
			out.extend_from_slice(&quoted(setup.as_os_str().as_bytes()));
			out.extend_from_slice(b"\ntrap - EXIT ERR\nset +e +u +o pipefail\n");
			for (name, value) in &self.env {
				if is_name(name) && !is_shell_variable(name) {
					out.extend_from_slice(b"export ");
					out.extend_from_slice(name);
					out.push(b'=');
					out.extend_from_slice(&quoted(value));
					out.push(b'\n');
				}
			}
			out.extend_from_slice(b"cd ");
			out.extend_from_slice(&quoted(self.directory.as_os_str().as_bytes()));
			out.push(b'\n');
		};
		let mut directory = self.directory.clone();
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
				script.extend_from_slice(b"set -e -u -o pipefail\nif [ \"$(type -t runPhase)\" = function ]; then runPhase \"$1\"; else curPhase=$1; eval \"${!curPhase:-$curPhase}\"; fi");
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
				directory = PathBuf::from(record.text("buildDirInSandbox"));
				// The environment the builder starts with, not the one it left.
				env = strings(&record.json["env"])
					.unwrap_or_default()
					.into_iter()
					.filter_map(|entry| {
						let split = entry.iter().position(|b| *b == b'=')?;
						Some((entry[..split].to_vec(), entry[split + 1..].to_vec()))
					})
					.collect();
				for name in record.json["impureEnv"].as_array().into_iter().flatten() {
					let name = name.as_str().unwrap_or_default();
					env.insert(
						name.into(),
						std::env::var_os(name)
							.map(|value| value.as_bytes().to_vec())
							.unwrap_or_default(),
					);
				}
				(
					bytes_from_json(&record.json["builder"]).unwrap_or_default(),
					strings(&record.json["args"]).unwrap_or_default(),
				)
			}
		};
		let mut binds = self.binds.clone();
		binds.push(Bind {
			target: PathBuf::from(record.text("buildDirInSandbox")),
			source: self.top.join("build"),
			optional: false,
		});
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
			binds,
			sandboxed: record.json["network"] != true,
			build_user: None,
			build_user_groups: Vec::new(),
			kvm: record.json["kvm"] == true,
			shm_size: record.text("shmSize").to_owned(),
			allow_new_privileges: record.json["allowNewPrivileges"] == true,
			require_drop_supplementary_groups: false,
			filter_syscalls: record.json["filterSyscalls"] != false,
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
		sandbox::run(&spec, log)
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

/// Parse bash's `export` output, `declare -x NAME="VALUE"` for each variable.
fn parse_exports(text: &[u8]) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
	let mut variables = BTreeMap::new();
	let mut rest = text;
	while !rest.is_empty() {
		if rest[0] == b'\n' {
			rest = &rest[1..];
			continue;
		}
		// Attributes such as `-ix` come with the `x`.
		rest = rest
			.strip_prefix(b"declare -")
			.or_else(|| rest.strip_prefix(b"export "))?;
		if let Some(space) = rest.iter().position(|b| *b == b' ')
			&& rest[..space].iter().all(u8::is_ascii_lowercase)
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
	(!variables.is_empty()).then_some(variables)
}

/// Copy a file tree with its modes and times. What cannot be read, and what
/// is neither a file, a directory nor a link, is named in `problems`.
fn copy_tree(from: &Path, to: &Path, problems: &mut Vec<String>) -> Result<()> {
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
		let Ok(mut source) = File::open(from) else {
			problems.push(from.display().to_string());
			return Ok(());
		};
		let mut target = fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(to)?;
		io::copy(&mut source, &mut target)?;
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

	#[test]
	fn exported_variables_are_read_as_bash_writes_them() {
		let text = br#"declare -x A="plain"
declare -x B="a \"q\" \$x \\ \`c\`
second line"
declare -x C=$'tab\there\n\001 \'q\''
declare -x D
declare -ix E="5"
"#;
		let variables = parse_exports(text).unwrap();
		let get = |name: &str| variables.get(name.as_bytes()).map(Vec::as_slice);
		assert_eq!(get("A"), Some(&b"plain"[..]));
		assert_eq!(get("B"), Some(&b"a \"q\" $x \\ `c`\nsecond line"[..]));
		assert_eq!(get("C"), Some(&b"tab\there\n\x01 'q'"[..]));
		assert_eq!(get("D"), None);
		assert_eq!(get("E"), Some(&b"5"[..]));
		// Anything else is not guessed at.
		assert!(parse_exports(b"rm -rf /\n").is_none());
		assert!(parse_exports(b"declare -x A=\"unfinished").is_none());
	}
}
