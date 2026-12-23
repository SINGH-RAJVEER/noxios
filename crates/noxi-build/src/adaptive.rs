//! Adaptive local build scheduling, a noxi extension that the environment
//! variable `NOXI_ADAPTIVE_JOBS` enables. `max-jobs` stays the limit. While
//! memory pressure, the memory left or the load say that the machine is
//! busy, no further build starts next to the running ones. Each build is
//! measured, and its peak memory is kept in the store's state directory, so
//! that later runs know what a derivation needs before it starts.
//!
//! The sources are the pressure stall information of the system
//! (`/proc/pressure/memory`) and of this process's cgroup v2
//! (`memory.pressure`, `memory.max` and `memory.current`), `MemAvailable`
//! of `/proc/meminfo` and the load average. A source that cannot be read
//! is left out, with a warning; without any, the static limits apply.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use nix_compat::log::VerbosityLevel;
use nix_compat::log::logger;
use nix_compat::store_path::StorePath;
use serde_json::{Map, Value, json};

/// The environment variable that enables the policy.
pub const VARIABLE: &str = "NOXI_ADAPTIVE_JOBS";

const MIB: u64 = 1024 * 1024;

/// Which cgroup's readings count besides the system's.
#[derive(Clone, Debug, PartialEq)]
pub enum Cgroup {
	/// The cgroup v2 this process is in.
	Auto,
	None,
	Path(PathBuf),
}

/// When another build may start.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
	/// Hold while some task stalled on memory for more than this percentage
	/// of the time since the last reading.
	pub memory_pressure: f64,
	/// Hold while the one-minute load average is more than this many times
	/// the number of CPUs; `None` ignores the load.
	pub load: Option<f64>,
	/// The memory to keep available, in bytes; `None` is a tenth of the
	/// total, at most 1 GiB.
	pub reserve: Option<u64>,
	pub psi: PathBuf,
	pub meminfo: PathBuf,
	pub loadavg: PathBuf,
	pub cgroup: Cgroup,
}

impl Default for Policy {
	fn default() -> Self {
		Self {
			memory_pressure: 10.0,
			load: Some(1.5),
			reserve: None,
			psi: PathBuf::from("/proc/pressure/memory"),
			meminfo: PathBuf::from("/proc/meminfo"),
			loadavg: PathBuf::from("/proc/loadavg"),
			cgroup: Cgroup::Auto,
		}
	}
}

fn bytes(value: &str) -> Option<u64> {
	let (number, unit) = match value.find(|c: char| !c.is_ascii_digit()) {
		Some(at) => value.split_at(at),
		None => (value, ""),
	};
	let factor = match unit {
		"" => 1,
		"K" | "k" => 1024,
		"M" | "m" => MIB,
		"G" | "g" => 1024 * MIB,
		_ => return None,
	};
	number.parse::<u64>().ok()?.checked_mul(factor)
}

/// Parse the value of [`VARIABLE`]: empty, `0` or `off` for none, `1` or
/// `on` for the defaults, or comma-separated `key=value` words.
pub fn parse(value: &str) -> Result<Option<Policy>, String> {
	let value = value.trim();
	match value {
		"" | "0" | "off" | "false" => return Ok(None),
		"1" | "on" | "true" => return Ok(Some(Policy::default())),
		_ => {}
	}
	let mut policy = Policy::default();
	for word in value.split(',').map(str::trim).filter(|w| !w.is_empty()) {
		let (key, setting) = word
			.split_once('=')
			.ok_or_else(|| format!("'{word}' is not KEY=VALUE"))?;
		let number = || {
			setting
				.parse::<f64>()
				.ok()
				.filter(|n| n.is_finite() && *n >= 0.0)
				.ok_or_else(|| format!("'{setting}' is not a number for '{key}'"))
		};
		match key {
			"memory-pressure" => policy.memory_pressure = number()?,
			"load" if setting == "off" => policy.load = None,
			"load" => policy.load = Some(number()?),
			"reserve" => {
				policy.reserve = Some(
					bytes(setting)
						.ok_or_else(|| format!("'{setting}' is not a size for 'reserve'"))?,
				)
			}
			"psi" => policy.psi = PathBuf::from(setting),
			"meminfo" => policy.meminfo = PathBuf::from(setting),
			"loadavg" => policy.loadavg = PathBuf::from(setting),
			"cgroup" => {
				policy.cgroup = match setting {
					"auto" => Cgroup::Auto,
					"none" => Cgroup::None,
					path => Cgroup::Path(PathBuf::from(path)),
				}
			}
			_ => return Err(format!("unknown key '{key}'")),
		}
	}
	Ok(Some(policy))
}

/// The policy [`VARIABLE`] selects for this process.
pub fn config() -> &'static Result<Option<Policy>, String> {
	static CONFIG: OnceLock<Result<Option<Policy>, String>> = OnceLock::new();
	CONFIG.get_or_init(|| parse(&std::env::var(VARIABLE).unwrap_or_default()))
}

fn enabled() -> bool {
	matches!(config(), Ok(Some(_)))
}

fn read(path: &Path) -> Result<String, String> {
	fs::read_to_string(path).map_err(|e| format!("cannot read '{}': {e}", path.display()))
}

/// The `some` line of a pressure file: its ten-second average and its
/// total stall time in microseconds.
fn read_psi(path: &Path) -> Result<(f64, u64), String> {
	let text = read(path)?;
	let line = text
		.lines()
		.find(|line| line.starts_with("some "))
		.ok_or_else(|| format!("'{}' has no 'some' line", path.display()))?;
	let field = |name: &str| {
		line.split_whitespace()
			.find_map(|word| word.strip_prefix(name)?.strip_prefix('='))
			.ok_or_else(|| format!("'{}' has no '{name}'", path.display()))
	};
	let avg10 = field("avg10")?
		.parse()
		.map_err(|_| format!("'{}' has an unreadable 'avg10'", path.display()))?;
	let total = field("total")?
		.parse()
		.map_err(|_| format!("'{}' has an unreadable 'total'", path.display()))?;
	Ok((avg10, total))
}

/// The share of time spent stalled on memory, from the growth of a
/// pressure file's total between readings.
struct Stall {
	path: PathBuf,
	last: Option<(Instant, u64)>,
	share: f64,
}

impl Stall {
	fn new(path: PathBuf) -> Self {
		Self {
			path,
			last: None,
			share: 0.0,
		}
	}

	fn sample(&mut self) -> Result<f64, String> {
		let (avg10, total) = read_psi(&self.path)?;
		let now = Instant::now();
		match self.last {
			Some((at, before)) if now.duration_since(at) >= Duration::from_millis(200) => {
				let elapsed = now.duration_since(at).as_micros().max(1) as f64;
				self.share = (total.saturating_sub(before) as f64 / elapsed * 100.0).min(100.0);
				self.last = Some((now, total));
			}
			Some(_) => {}
			// The first reading has nothing to compare with.
			None => {
				self.share = avg10;
				self.last = Some((now, total));
			}
		}
		Ok(self.share)
	}
}

fn meminfo(path: &Path) -> Result<(u64, u64), String> {
	let text = read(path)?;
	let field = |name: &str| -> Result<u64, String> {
		text.lines()
			.find_map(|line| line.strip_prefix(name)?.trim().strip_suffix("kB"))
			.and_then(|kb| kb.trim().parse::<u64>().ok())
			.map(|kb| kb * 1024)
			.ok_or_else(|| format!("'{}' has no '{name}'", path.display()))
	};
	Ok((field("MemAvailable:")?, field("MemTotal:")?))
}

fn loadavg(path: &Path) -> Result<f64, String> {
	read(path)?
		.split_whitespace()
		.next()
		.and_then(|load| load.parse().ok())
		.ok_or_else(|| format!("'{}' has no load average", path.display()))
}

/// The cgroup v2 directory of this process.
fn own_cgroup() -> Result<PathBuf, String> {
	let text = read(Path::new("/proc/self/cgroup"))?;
	let path = text
		.lines()
		.find_map(|line| line.strip_prefix("0::"))
		.ok_or_else(|| "this process is in no cgroup v2 hierarchy".to_owned())?;
	let dir = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
	if !dir.join("memory.current").exists() {
		return Err(format!(
			"'{}' has no memory controller files",
			dir.display()
		));
	}
	Ok(dir)
}

/// What the sources say at one moment.
#[derive(Clone, Debug)]
pub struct Readings {
	/// Each pressure file and the stall share it gave.
	pub stalls: Vec<(PathBuf, Result<f64, String>)>,
	/// `MemAvailable` and `MemTotal`, in bytes.
	pub memory: Result<(u64, u64), String>,
	/// The cgroup counted besides the system, or why there is none.
	pub cgroup: Option<Result<PathBuf, String>>,
	/// The memory the cgroup may still take below its `memory.max`, if it
	/// has a limit.
	pub cgroup_headroom: Option<Result<u64, String>>,
	pub load: Option<Result<f64, String>>,
	pub cpus: usize,
}

impl Readings {
	/// The highest stall share any source gave.
	pub fn stall(&self) -> Option<f64> {
		self.stalls
			.iter()
			.filter_map(|(_, share)| share.as_ref().ok().copied())
			.reduce(f64::max)
	}

	/// The memory a new build can use: what the system has available, or
	/// less when the cgroup's limit is closer.
	pub fn available(&self) -> Option<u64> {
		let system = self.memory.as_ref().ok().map(|(available, _)| *available);
		let cgroup = self
			.cgroup_headroom
			.as_ref()
			.and_then(|headroom| headroom.as_ref().ok().copied());
		match (system, cgroup) {
			(Some(a), Some(b)) => Some(a.min(b)),
			(a, b) => a.or(b),
		}
	}

	/// Every source that could not be read, as a sentence each.
	pub fn unreadable(&self) -> Vec<String> {
		let mut out = Vec::new();
		for (path, share) in &self.stalls {
			if let Err(error) = share {
				out.push(format!("memory pressure ({}): {error}", path.display()));
			}
		}
		if let Err(error) = &self.memory {
			out.push(format!("available memory: {error}"));
		}
		if let Some(Err(error)) = &self.cgroup {
			out.push(format!(
				"cgroup v2 is not available, only the system's readings count: {error}"
			));
		}
		if let Some(Err(error)) = &self.cgroup_headroom {
			out.push(format!("cgroup memory limit: {error}"));
		}
		if let Some(Err(error)) = &self.load {
			out.push(format!("load average: {error}"));
		}
		out
	}

	/// Whether no source at all could be read.
	pub fn nothing_readable(&self) -> bool {
		self.stall().is_none() && self.available().is_none() && !matches!(self.load, Some(Ok(_)))
	}
}

/// Reads the sources of a policy.
pub struct Monitor {
	pub policy: Policy,
	system: Stall,
	cgroup: Option<Result<(PathBuf, Stall), String>>,
}

impl Monitor {
	pub fn new(policy: Policy) -> Self {
		let cgroup = match &policy.cgroup {
			Cgroup::None => None,
			Cgroup::Auto => Some(own_cgroup()),
			Cgroup::Path(path) => Some(Ok(path.clone())),
		}
		.map(|dir| dir.map(|dir| (dir.clone(), Stall::new(dir.join("memory.pressure")))));
		Self {
			system: Stall::new(policy.psi.clone()),
			policy,
			cgroup,
		}
	}

	pub fn read(&mut self) -> Readings {
		let mut stalls = vec![(self.system.path.clone(), self.system.sample())];
		let mut cgroup_headroom = None;
		let cgroup = match &mut self.cgroup {
			None => None,
			Some(Err(error)) => Some(Err(error.clone())),
			Some(Ok((dir, stall))) => {
				stalls.push((stall.path.clone(), stall.sample()));
				let limit = read(&dir.join("memory.max"));
				let current = read(&dir.join("memory.current"));
				cgroup_headroom = match (limit, current) {
					(Ok(limit), _) if limit.trim() == "max" => None,
					(Ok(limit), Ok(current)) => {
						match (limit.trim().parse::<u64>(), current.trim().parse::<u64>()) {
							(Ok(limit), Ok(current)) => Some(Ok(limit.saturating_sub(current))),
							_ => Some(Err(format!(
								"'{}' has an unreadable limit or usage",
								dir.display()
							))),
						}
					}
					(Err(error), _) | (_, Err(error)) => Some(Err(error)),
				};
				Some(Ok(dir.clone()))
			}
		};
		Readings {
			stalls,
			memory: meminfo(&self.policy.meminfo),
			cgroup,
			cgroup_headroom,
			load: self.policy.load.map(|_| loadavg(&self.policy.loadavg)),
			cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
		}
	}

	/// The memory kept free, in bytes.
	pub fn reserve(&self, readings: &Readings) -> u64 {
		self.policy
			.reserve
			.unwrap_or_else(|| match &readings.memory {
				Ok((_, total)) => (total / 10).min(1024 * MIB),
				Err(_) => 1024 * MIB,
			})
	}

	/// Why a build of `name`, which needs about `estimate` bytes, may not
	/// start next to running builds that will still take `committed` more
	/// bytes; `None` if it may.
	pub fn hold(
		&self,
		readings: &Readings,
		name: &str,
		estimate: Option<u64>,
		committed: u64,
	) -> Option<String> {
		let policy = &self.policy;
		if let Some(stall) = readings.stall()
			&& stall > policy.memory_pressure
		{
			return Some(format!(
				"memory pressure is {stall:.1}%, above {}%",
				policy.memory_pressure
			));
		}
		if let Some(available) = readings.available() {
			let reserve = self.reserve(readings);
			let need = estimate.unwrap_or(0);
			if available < reserve + committed + need {
				let needs = match estimate {
					Some(bytes) => format!("'{name}' needed {} MiB before", bytes / MIB),
					None => format!("'{name}' has not been measured"),
				};
				return Some(format!(
					"{} MiB of memory are available, the running builds are expected to take {} MiB more, {needs}, and {} MiB are kept free",
					available / MIB,
					committed / MIB,
					reserve / MIB
				));
			}
		}
		if let (Some(factor), Some(Ok(load))) = (policy.load, &readings.load) {
			let limit = factor * readings.cpus as f64;
			if *load > limit {
				return Some(format!(
					"the load average is {load:.2}, above {factor} times {} CPUs",
					readings.cpus
				));
			}
		}
		None
	}
}

/// The name a derivation is measured under: its store path name without
/// `.drv`, which stays the same when its inputs change.
pub fn derivation_name(path: &StorePath) -> String {
	let name = path.name();
	name.strip_suffix(".drv").unwrap_or(name).to_owned()
}

/// How many measurements of a derivation are kept.
const KEPT: usize = 5;
/// How many derivations the history keeps, dropping the oldest.
const MAX_ENTRIES: usize = 4096;

/// What earlier builds of a derivation took.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measured {
	pub builds: u64,
	/// The latest peaks of resident memory, in bytes, newest last.
	pub peaks: Vec<u64>,
	/// The latest durations, in seconds, newest last.
	pub seconds: Vec<f64>,
	/// Seconds since 1970 of the latest build.
	pub updated: u64,
	/// What the latest peak was measured with.
	pub source: String,
}

impl Measured {
	/// The memory a build is expected to need: the largest recent peak.
	pub fn peak(&self) -> Option<u64> {
		self.peaks.iter().copied().max()
	}

	pub fn mean_seconds(&self) -> Option<f64> {
		(!self.seconds.is_empty())
			.then(|| self.seconds.iter().sum::<f64>() / self.seconds.len() as f64)
	}

	fn from_json(value: &Value) -> Self {
		let numbers = |key: &str| -> Vec<Value> {
			value
				.get(key)
				.and_then(Value::as_array)
				.cloned()
				.unwrap_or_default()
		};
		Self {
			builds: value.get("builds").and_then(Value::as_u64).unwrap_or(0),
			peaks: numbers("peakBytes")
				.iter()
				.filter_map(Value::as_u64)
				.collect(),
			seconds: numbers("seconds")
				.iter()
				.filter_map(Value::as_f64)
				.collect(),
			updated: value.get("updated").and_then(Value::as_u64).unwrap_or(0),
			source: value
				.get("source")
				.and_then(Value::as_str)
				.unwrap_or_default()
				.to_owned(),
		}
	}

	fn to_json(&self) -> Value {
		json!({
			"builds": self.builds,
			"peakBytes": self.peaks,
			"seconds": self.seconds,
			"updated": self.updated,
			"source": self.source,
		})
	}
}

/// The directory of noxi's own state in a store's state directory.
pub fn noxi_dir(state_dir: &Path) -> PathBuf {
	state_dir.join("noxi")
}

/// Read a JSON document, `null` if it is missing or unreadable.
pub fn read_json(path: &Path) -> Value {
	fs::read(path)
		.ok()
		.and_then(|bytes| serde_json::from_slice(&bytes).ok())
		.unwrap_or(Value::Null)
}

/// Change the JSON document at `path` under its lock file, replacing it
/// whole, so that concurrent processes see one version or the other.
pub fn update_json<T>(path: &Path, change: impl FnOnce(&mut Value) -> T) -> std::io::Result<T> {
	let dir = path.parent().unwrap_or(Path::new("."));
	fs::create_dir_all(dir)?;
	let lock_path = path.with_extension("lock");
	let lock = noxi_store::lock::open_lock_file(&lock_path, true)?
		.ok_or_else(|| std::io::Error::other("cannot open the lock file"))?;
	noxi_store::lock::lock_file(&lock, noxi_store::lock::LockType::Write, true)?;
	let mut value = read_json(path);
	let result = change(&mut value);
	let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
	{
		let mut file = fs::File::create(&temporary)?;
		file.write_all(serde_json::to_string_pretty(&value)?.as_bytes())?;
		file.write_all(b"\n")?;
	}
	fs::rename(&temporary, path)?;
	Ok(result)
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or(0, |time| time.as_secs())
}

/// Measurements of earlier local builds, by derivation name.
#[derive(Clone, Debug, Default)]
pub struct History {
	pub derivations: BTreeMap<String, Measured>,
}

impl History {
	pub fn path(state_dir: &Path) -> PathBuf {
		noxi_dir(state_dir).join("build-history.json")
	}

	pub fn load(state_dir: &Path) -> Self {
		let value = read_json(&Self::path(state_dir));
		let derivations = value
			.get("derivations")
			.and_then(Value::as_object)
			.map(|entries| {
				entries
					.iter()
					.map(|(name, entry)| (name.clone(), Measured::from_json(entry)))
					.collect()
			})
			.unwrap_or_default();
		Self { derivations }
	}

	pub fn estimate(&self, name: &str) -> Option<u64> {
		self.derivations.get(name).and_then(Measured::peak)
	}

	/// Add a measurement of `name`.
	pub fn record(
		state_dir: &Path,
		name: &str,
		peak: u64,
		seconds: f64,
		source: &str,
	) -> std::io::Result<()> {
		update_json(&Self::path(state_dir), |value| {
			if !value.is_object() {
				*value = json!({ "version": 1, "derivations": {} });
			}
			let entries = value
				.as_object_mut()
				.unwrap()
				.entry("derivations")
				.or_insert_with(|| Value::Object(Map::new()));
			if !entries.is_object() {
				*entries = Value::Object(Map::new());
			}
			let entries = entries.as_object_mut().unwrap();
			let mut entry = entries
				.get(name)
				.map(Measured::from_json)
				.unwrap_or_default();
			entry.builds += 1;
			entry.peaks.push(peak);
			entry.seconds.push((seconds * 1000.0).round() / 1000.0);
			if entry.peaks.len() > KEPT {
				entry.peaks.remove(0);
			}
			if entry.seconds.len() > KEPT {
				entry.seconds.remove(0);
			}
			entry.updated = now();
			entry.source = source.to_owned();
			entries.insert(name.to_owned(), entry.to_json());
			while entries.len() > MAX_ENTRIES {
				let oldest = entries
					.iter()
					.min_by_key(|(_, entry)| entry.get("updated").and_then(Value::as_u64))
					.map(|(name, _)| name.clone());
				match oldest {
					Some(name) => entries.remove(&name),
					None => break,
				};
			}
		})
	}
}

/// A build being measured.
struct Live {
	/// The resident memory of the builder's session at the last sample.
	rss: AtomicU64,
	/// The largest sample.
	sampled_peak: AtomicU64,
	/// The largest resident set of one process, from `wait4`.
	process_peak: AtomicU64,
	stop: AtomicBool,
}

/// The builds this process is measuring, by derivation path.
static RUNNING: Mutex<BTreeMap<String, Arc<Live>>> = Mutex::new(BTreeMap::new());

thread_local! {
	/// The build the sandbox of this thread runs.
	static CURRENT: RefCell<Option<Arc<Live>>> = const { RefCell::new(None) };
}

/// The resident memory still in use by the running build of `drv_path`.
fn live_rss(drv_path: &str) -> Option<u64> {
	let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
	running
		.get(drv_path)
		.map(|live| live.rss.load(Ordering::Relaxed))
}

/// The resident memory of the processes of session `session`, in bytes.
fn session_rss(session: libc::pid_t) -> u64 {
	// SAFETY: sysconf has no preconditions.
	let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
	let Ok(entries) = fs::read_dir("/proc") else {
		return 0;
	};
	let mut total = 0;
	for entry in entries.flatten() {
		let name = entry.file_name();
		if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
			continue;
		}
		let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
			continue;
		};
		// The fields after the parenthesised command start with the state,
		// the third; the session is the sixth and the resident pages the
		// twenty-fourth.
		let fields: Vec<&str> = stat
			.rsplit_once(')')
			.map_or("", |(_, rest)| rest)
			.split_whitespace()
			.collect();
		let field = |number: usize| fields.get(number - 3).and_then(|f| f.parse::<i64>().ok());
		if field(6) == Some(session as i64) {
			total += field(24).unwrap_or(0).max(0) as u64 * page;
		}
	}
	total
}

/// Called by the sandbox once the builder `pid`, which leads its session,
/// runs: sample its memory while it does.
pub(crate) fn builder_started(pid: libc::pid_t) {
	let Some(live) = CURRENT.with(|current| current.borrow().clone()) else {
		return;
	};
	let _ = std::thread::Builder::new()
		.name("noxi-meter".into())
		.spawn(move || {
			while !live.stop.load(Ordering::Relaxed) {
				let rss = session_rss(pid);
				live.rss.store(rss, Ordering::Relaxed);
				live.sampled_peak.fetch_max(rss, Ordering::Relaxed);
				std::thread::sleep(Duration::from_millis(250));
			}
		});
}

/// Called by the sandbox when it has reaped the builder, whose largest
/// process had `max_rss` bytes resident.
pub(crate) fn builder_exited(max_rss: u64) {
	CURRENT.with(|current| {
		if let Some(live) = current.borrow().as_ref() {
			live.stop.store(true, Ordering::Relaxed);
			live.process_peak.fetch_max(max_rss, Ordering::Relaxed);
		}
	});
}

/// Measures one local build, when the policy is enabled.
pub struct Meter {
	key: String,
	name: String,
	state_dir: PathBuf,
	started: Instant,
	live: Arc<Live>,
}

impl Meter {
	pub fn begin(drv_path: &StorePath, state_dir: &Path) -> Option<Self> {
		if !enabled() {
			return None;
		}
		let live = Arc::new(Live {
			rss: AtomicU64::new(0),
			sampled_peak: AtomicU64::new(0),
			process_peak: AtomicU64::new(0),
			stop: AtomicBool::new(false),
		});
		let key = drv_path.to_absolute_path();
		RUNNING
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.insert(key.clone(), live.clone());
		CURRENT.with(|current| *current.borrow_mut() = Some(live.clone()));
		Some(Self {
			key,
			name: derivation_name(drv_path),
			state_dir: state_dir.to_owned(),
			started: Instant::now(),
			live,
		})
	}

	/// Record the build's peak memory and duration if it succeeded.
	pub fn finish(self, succeeded: bool) {
		self.live.stop.store(true, Ordering::Relaxed);
		let sampled = self.live.sampled_peak.load(Ordering::Relaxed);
		let process = self.live.process_peak.load(Ordering::Relaxed);
		if !succeeded || sampled.max(process) == 0 {
			return;
		}
		let source = if sampled >= process {
			"resident memory of the builder's session, sampled every 250 ms"
		} else {
			"largest resident process, from wait4"
		};
		if let Err(error) = History::record(
			&self.state_dir,
			&self.name,
			sampled.max(process),
			self.started.elapsed().as_secs_f64(),
			source,
		) {
			logger::log(
				VerbosityLevel::Debug,
				&format!(
					"noxi: cannot record the measurement of '{}': {error}",
					self.name
				),
			);
		}
	}
}

impl Drop for Meter {
	fn drop(&mut self) {
		self.live.stop.store(true, Ordering::Relaxed);
		RUNNING
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.remove(&self.key);
		CURRENT.with(|current| current.borrow_mut().take());
	}
}

/// Decides, for one scheduler, whether another build may start.
pub struct Gate {
	monitor: Monitor,
	state_dir: PathBuf,
	history: History,
	history_stamp: Option<SystemTime>,
	warned: BTreeSet<String>,
	/// The goal held back, why, and since when.
	held: Option<(StorePath, String, Instant)>,
}

impl Gate {
	/// The gate of the policy [`VARIABLE`] selects, if it enables one.
	pub fn from_env(state_dir: &Path) -> Option<Self> {
		match config() {
			Ok(Some(policy)) => Some(Self::new(policy.clone(), state_dir)),
			Ok(None) => None,
			Err(error) => {
				static WARNED: AtomicBool = AtomicBool::new(false);
				if !WARNED.swap(true, Ordering::Relaxed) {
					logger::warn(&format!(
						"ignoring {VARIABLE}: {error}; using the static max-jobs limit"
					));
				}
				None
			}
		}
	}

	pub fn new(policy: Policy, state_dir: &Path) -> Self {
		Self {
			monitor: Monitor::new(policy),
			state_dir: state_dir.to_owned(),
			history: History::default(),
			history_stamp: None,
			warned: BTreeSet::new(),
			held: None,
		}
	}

	fn refresh_history(&mut self) {
		let stamp = fs::metadata(History::path(&self.state_dir))
			.and_then(|meta| meta.modified())
			.ok();
		if stamp != self.history_stamp {
			self.history = History::load(&self.state_dir);
			self.history_stamp = stamp;
		}
	}

	/// Whether `next` may start next to the builds of `running`. It always
	/// may when none runs. Holding and releasing a goal are logged.
	pub fn admit(&mut self, next: &StorePath, running: &[&StorePath]) -> bool {
		if running.is_empty() {
			self.release(next);
			return true;
		}
		self.refresh_history();
		let readings = self.monitor.read();
		for problem in readings.unreadable() {
			if self.warned.insert(problem.clone()) {
				logger::warn(&format!("adaptive jobs: {problem}"));
			}
		}
		if readings.nothing_readable() {
			if self.warned.insert("nothing".to_owned()) {
				logger::warn(
					"adaptive jobs: no pressure source can be read; using the static max-jobs limit",
				);
			}
			return true;
		}
		let committed = running
			.iter()
			.map(|path| {
				let estimate = self.history.estimate(&derivation_name(path)).unwrap_or(0);
				let used = live_rss(&path.to_absolute_path()).unwrap_or(0);
				estimate.saturating_sub(used)
			})
			.sum();
		let name = derivation_name(next);
		let reason = self
			.monitor
			.hold(&readings, &name, self.history.estimate(&name), committed);
		let shown = next.to_absolute_path();
		match reason {
			Some(reason) => {
				let same = self
					.held
					.as_ref()
					.is_some_and(|(path, why, _)| path == next && kind(why) == kind(&reason));
				if !same {
					logger::log(
						VerbosityLevel::Info,
						&format!("noxi: holding back '{shown}': {reason}"),
					);
					let since = match &self.held {
						Some((path, _, since)) if path == next => *since,
						_ => Instant::now(),
					};
					self.held = Some((next.clone(), reason, since));
				}
				false
			}
			None => {
				self.release(next);
				true
			}
		}
	}

	/// Report that `next` starts, if it was held back.
	fn release(&mut self, next: &StorePath) {
		if let Some((path, _, since)) = self.held.take()
			&& &path == next
		{
			logger::log(
				VerbosityLevel::Info,
				&format!(
					"noxi: starting '{}' after holding it back for {:.1} s",
					next.to_absolute_path(),
					since.elapsed().as_secs_f64()
				),
			);
		}
	}
}

/// The kind of a reason to hold, without its numbers.
fn kind(reason: &str) -> &str {
	reason.split_whitespace().take(2).last().unwrap_or(reason)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn values_are_parsed() {
		assert_eq!(parse("").unwrap(), None);
		assert_eq!(parse("off").unwrap(), None);
		assert_eq!(parse("1").unwrap(), Some(Policy::default()));
		let policy = parse("memory-pressure=25, load=off,reserve=512M,cgroup=none")
			.unwrap()
			.unwrap();
		assert_eq!(policy.memory_pressure, 25.0);
		assert_eq!(policy.load, None);
		assert_eq!(policy.reserve, Some(512 * MIB));
		assert_eq!(policy.cgroup, Cgroup::None);
		assert!(parse("load=fast").is_err());
		assert!(parse("speed=1").is_err());
		assert!(parse("reserve=1T").is_err());
	}

	#[test]
	fn pressure_is_the_growth_of_the_stall_total() {
		let dir = tempfile::tempdir().unwrap();
		let psi = dir.path().join("memory");
		let write = |total: u64| {
			fs::write(
				&psi,
				format!("some avg10=50.00 avg60=0.00 avg300=0.00 total={total}\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"),
			)
			.unwrap()
		};
		write(1_000_000);
		let mut stall = Stall::new(psi.clone());
		// The first reading is the ten-second average.
		assert_eq!(stall.sample().unwrap(), 50.0);
		std::thread::sleep(Duration::from_millis(250));
		// No stall since then.
		assert_eq!(stall.sample().unwrap(), 0.0);
		std::thread::sleep(Duration::from_millis(250));
		write(10_000_000);
		assert_eq!(stall.sample().unwrap(), 100.0);
		fs::remove_file(&psi).unwrap();
		assert!(stall.sample().unwrap_err().contains("cannot read"));
	}

	#[test]
	fn builds_are_held_for_memory_they_need() {
		let dir = tempfile::tempdir().unwrap();
		let meminfo = dir.path().join("meminfo");
		fs::write(
			&meminfo,
			"MemTotal:       16000000 kB\nMemAvailable:    2097152 kB\n",
		)
		.unwrap();
		let policy = Policy {
			psi: dir.path().join("missing"),
			meminfo,
			load: None,
			reserve: Some(1024 * MIB),
			cgroup: Cgroup::None,
			..Policy::default()
		};
		let mut monitor = Monitor::new(policy);
		let readings = monitor.read();
		assert_eq!(readings.available(), Some(2048 * MIB));
		assert_eq!(readings.unreadable().len(), 1);
		assert!(!readings.nothing_readable());
		assert_eq!(monitor.hold(&readings, "a", None, 0), None);
		assert_eq!(
			monitor.hold(&readings, "a", Some(512 * MIB), 256 * MIB),
			None
		);
		let reason = monitor
			.hold(&readings, "a", Some(512 * MIB), 768 * MIB)
			.unwrap();
		assert!(reason.contains("'a' needed 512 MiB before"), "{reason}");
	}

	#[test]
	fn the_history_keeps_recent_peaks() {
		let dir = tempfile::tempdir().unwrap();
		for peak in 1..=7 {
			History::record(dir.path(), "x", peak * MIB, 1.0, "test").unwrap();
		}
		let history = History::load(dir.path());
		let entry = &history.derivations["x"];
		assert_eq!(entry.builds, 7);
		assert_eq!(entry.peaks.len(), KEPT);
		assert_eq!(history.estimate("x"), Some(7 * MIB));
		assert_eq!(history.estimate("y"), None);
	}
}
