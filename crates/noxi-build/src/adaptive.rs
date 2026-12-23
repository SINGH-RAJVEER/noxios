//! Adaptive local build scheduling, a noxi extension that the environment
//! variable `NOXI_ADAPTIVE_JOBS` enables. `max-jobs` stays the limit. While
//! memory pressure, the memory left or the load say that the machine is
//! busy, no further build starts next to the running ones, whichever
//! process of the store runs them. Each build is measured, and its peak
//! memory is kept in the store's state directory, so that later runs know
//! what a derivation needs before it starts.
//!
//! The sources are the pressure stall information of the system
//! (`/proc/pressure/memory`) and of this process's cgroup v2
//! (`memory.pressure` and the limits of it and its parents), `MemAvailable`
//! of `/proc/meminfo` and the load average. A source that cannot be read
//! is left out, with a warning; without any, the static limits apply.
//!
//! [`Gate`] decides at the point where a build would take a local slot: its
//! outputs are known to be missing, its inputs are there and no machine took
//! it. Builds held back hold no lock and no slot.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use nix_compat::log::VerbosityLevel;
use nix_compat::log::logger;
use nix_compat::store_path::StorePath;
use serde_json::{Map, Value, json};

use crate::error::{BuildError, Result as BuildResult};
use crate::running::{self, Build, Entry, Registry};
use crate::state_file::{self, Damaged, noxi_dir};

/// The environment variable that enables the policy.
pub const VARIABLE: &str = "NOXI_ADAPTIVE_JOBS";

const MIB: u64 = 1024 * 1024;

/// The memory a build that was never measured is assumed to need by
/// default.
pub const UNMEASURED: u64 = 1024 * MIB;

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
	/// The memory a build that was never measured is counted with.
	pub unmeasured: u64,
	/// Whether builds that start next to others get fewer cores than
	/// `cores` allows.
	pub cores: bool,
	/// How long later builds that fit may pass one that is held back.
	pub pass_for: Duration,
	/// How long a command that runs no build itself waits for those of
	/// other commands on the store.
	pub others_wait: Duration,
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
			unmeasured: UNMEASURED,
			cores: true,
			pass_for: Duration::from_secs(60),
			others_wait: Duration::from_secs(300),
		}
	}
}

/// A size in bytes, with an optional `K`, `M` or `G` suffix.
pub fn bytes(value: &str) -> Option<u64> {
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
		let size =
			|| bytes(setting).ok_or_else(|| format!("'{setting}' is not a size for '{key}'"));
		let seconds = || {
			setting
				.parse::<u32>()
				.map(|n| Duration::from_secs(n.into()))
				.map_err(|_| format!("'{setting}' is not a number of seconds for '{key}'"))
		};
		match key {
			"memory-pressure" => policy.memory_pressure = number()?,
			"load" if setting == "off" => policy.load = None,
			"load" => policy.load = Some(number()?),
			"reserve" => policy.reserve = Some(size()?),
			"unmeasured" => policy.unmeasured = size()?,
			"cores" => {
				policy.cores = match setting {
					"on" => true,
					"off" => false,
					_ => return Err(format!("'{setting}' is not 'on' or 'off' for 'cores'")),
				}
			}
			"pass-for" => policy.pass_for = seconds()?,
			"others-wait" => policy.others_wait = seconds()?,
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
			.map(|kb| kb.saturating_mul(1024))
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

/// The memory the cgroup `dir` may still take below the closest limit of it
/// and its parents, counting the page cache the kernel can drop as free.
/// `None` without a limit.
fn cgroup_headroom(dir: &Path) -> Option<Result<u64, String>> {
	let number = |path: &Path| -> Result<Option<u64>, String> {
		match read(path)?.trim() {
			"max" => Ok(None),
			text => text
				.parse()
				.map(Some)
				.map_err(|_| format!("'{}' is not a number", path.display())),
		}
	};
	let headroom = |dir: &Path| -> Result<Option<u64>, String> {
		let limit = number(&dir.join("memory.max"))?;
		// Above `memory.high` the kernel slows the cgroup down.
		let high = number(&dir.join("memory.high")).ok().flatten();
		let Some(limit) = limit.into_iter().chain(high).min() else {
			return Ok(None);
		};
		let current = number(&dir.join("memory.current"))?.unwrap_or(0);
		let cache = read(&dir.join("memory.stat"))
			.ok()
			.and_then(|text| {
				let line = text
					.lines()
					.find_map(|l| l.strip_prefix("inactive_file "))?;
				line.trim().parse::<u64>().ok()
			})
			.unwrap_or(0);
		Ok(Some(limit.saturating_sub(current.saturating_sub(cache))))
	};
	let mut closest: Option<u64> = None;
	for (depth, dir) in dir.ancestors().enumerate() {
		// The root of the hierarchy has no limits.
		if depth > 0 && !dir.join("memory.max").exists() {
			break;
		}
		match headroom(dir) {
			Ok(Some(room)) => closest = Some(closest.map_or(room, |closest| closest.min(room))),
			Ok(None) => {}
			Err(error) => return Some(Err(error)),
		}
	}
	closest.map(Ok)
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
	/// The memory the cgroup may still take below the closest limit of it
	/// and its parents, if there is one.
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
				cgroup_headroom = self::cgroup_headroom(dir);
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

	/// Why a build of `name`, which needs about `estimate`, may not
	/// start next to running builds that will still take `committed` more
	/// bytes; `None` if it may.
	pub fn hold(
		&self,
		readings: &Readings,
		name: &str,
		estimate: Estimate,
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
			let need = estimate.bytes();
			if available < reserve.saturating_add(committed).saturating_add(need) {
				let needs = match estimate {
					Estimate::Measured(bytes) => {
						format!("'{name}' needed {} MiB before", bytes / MIB)
					}
					Estimate::AtMost(bytes) => {
						format!("'{name}' needed at most {} MiB before", bytes / MIB)
					}
					Estimate::Assumed(bytes) => format!(
						"'{name}' has not been measured and counts as {} MiB",
						bytes / MIB
					),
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

/// The memory a build is expected to need.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Estimate {
	/// The largest peak of earlier builds.
	Measured(u64),
	/// Earlier builds were too short to be measured, but took no more.
	AtMost(u64),
	/// There is nothing to go by.
	Assumed(u64),
}

impl Estimate {
	pub fn bytes(self) -> u64 {
		match self {
			Estimate::Measured(bytes) | Estimate::AtMost(bytes) | Estimate::Assumed(bytes) => bytes,
		}
	}
}

/// How many measurements of a derivation are kept.
const KEPT: usize = 5;
/// How many derivations the history keeps, dropping the oldest.
const MAX_ENTRIES: usize = 4096;

/// What earlier builds of a derivation took.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measured {
	pub builds: u64,
	/// The latest peaks of memory in use, in bytes, newest last.
	pub peaks: Vec<u64>,
	/// What the latest build that was too short to be measured did not
	/// exceed.
	pub at_most: Option<u64>,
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
			at_most: value.get("atMostBytes").and_then(Value::as_u64),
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
			"atMostBytes": self.at_most,
			"seconds": self.seconds,
			"updated": self.updated,
			"source": self.source,
		})
	}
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
		// Only measurements: a file that cannot be used counts as none.
		let value = state_file::read(&Self::path(state_dir))
			.ok()
			.flatten()
			.unwrap_or(Value::Null);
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

	/// The memory a build of `name` needed before, if that is known.
	pub fn estimate(&self, name: &str) -> Option<u64> {
		let entry = self.derivations.get(name)?;
		entry.peak().or(entry.at_most)
	}

	/// The memory to count a build of `name` with.
	pub fn expect(&self, name: &str, unmeasured: u64) -> Estimate {
		let entry = self.derivations.get(name);
		match (
			entry.and_then(Measured::peak),
			entry.and_then(|entry| entry.at_most),
		) {
			(Some(peak), _) => Estimate::Measured(peak),
			(None, Some(bytes)) => Estimate::AtMost(bytes),
			(None, None) => Estimate::Assumed(unmeasured),
		}
	}

	/// Add a measurement of `name`.
	pub fn record(state_dir: &Path, name: &str, peak: Peak, seconds: f64) -> Result<(), String> {
		state_file::update(&Self::path(state_dir), Damaged::Replace, |value| {
			let mut value = value.unwrap_or_else(|| json!({ "version": 1, "derivations": {} }));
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
			entry.builds = entry.builds.saturating_add(1);
			match peak {
				Peak::Known(bytes, source) => {
					entry.peaks.push(bytes);
					entry.source = source.to_owned();
				}
				Peak::AtMost(bytes) => entry.at_most = Some(bytes),
				Peak::Unknown => {}
			}
			entry.seconds.push((seconds * 1000.0).round() / 1000.0);
			if entry.peaks.len() > KEPT {
				entry.peaks.remove(0);
			}
			if entry.seconds.len() > KEPT {
				entry.seconds.remove(0);
			}
			entry.updated = now();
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
			value
		})
	}
}

/// What is known about the most memory a finished build used at once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Peak {
	/// Its peak in bytes, and what it was measured with.
	Known(u64, &'static str),
	/// It was too short to be sampled, but took no more than this.
	AtMost(u64),
	Unknown,
}

/// A build being measured.
struct Live {
	/// How the build is described to other processes, with the memory the
	/// builder's session used at the last sample.
	build: Mutex<Build>,
	/// The file of that description.
	file: Option<Arc<fs::File>>,
	/// The largest sample; 0 if there was none.
	sampled_peak: AtomicU64,
	/// The largest resident set of one process, from `wait4`.
	process_peak: AtomicU64,
	/// The resident set of this process's image that `wait4` counts too.
	image: AtomicU64,
	seconds: Mutex<f64>,
	stop: AtomicBool,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
	mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Live {
	fn new(build: Build, file: Option<Arc<fs::File>>) -> Self {
		Self {
			build: Mutex::new(build),
			file,
			sampled_peak: AtomicU64::new(0),
			process_peak: AtomicU64::new(0),
			image: AtomicU64::new(u64::MAX),
			seconds: Mutex::new(0.0),
			stop: AtomicBool::new(false),
		}
	}

	/// Tell other processes what the build uses, when that changed enough
	/// to matter.
	fn update(&self, session: i32, used: u64) {
		let mut build = locked(&self.build);
		let told = build.used;
		if build.session == session && told.abs_diff(used) < 4 * MIB {
			return;
		}
		build.session = session;
		build.used = used;
		if let Some(file) = &self.file {
			running::describe(file, &build);
		}
	}

	fn peak(&self) -> Peak {
		let sampled = self.sampled_peak.load(Ordering::Relaxed);
		let process = self.process_peak.load(Ordering::Relaxed);
		// Linux keeps the largest resident set across exec, so `wait4` also
		// counts the noxi process the builder was forked from. Only a value
		// clearly above that is the builder's.
		let image = self.image.load(Ordering::Relaxed);
		let own = process > image.saturating_add(8 * MIB);
		if own && process > sampled {
			Peak::Known(process, "largest resident process, from wait4")
		} else if sampled > 0 {
			Peak::Known(
				sampled,
				"memory of the builder's session, sampled every 250 ms",
			)
		} else if process > 0 {
			Peak::AtMost(process)
		} else {
			Peak::Unknown
		}
	}
}

thread_local! {
	/// The build the sandbox of this thread runs.
	static CURRENT: RefCell<Option<Arc<Live>>> = const { RefCell::new(None) };
}

/// A process in `/proc`.
#[derive(Clone, Copy)]
struct Process {
	pid: libc::pid_t,
	session: i32,
	/// Its resident memory, in bytes.
	rss: u64,
	/// It still runs the image of the process that forked it.
	forked: bool,
}

/// The processes of this machine, as they were at most `age` ago: builds
/// that run at the same time are sampled together.
fn processes(age: Duration) -> Arc<Vec<Process>> {
	type Snapshot = Option<(Instant, Arc<Vec<Process>>)>;
	static LAST: Mutex<Snapshot> = Mutex::new(None);
	let mut last = locked(&LAST);
	if let Some((at, processes)) = &*last
		&& at.elapsed() <= age
	{
		return processes.clone();
	}
	let at = Instant::now();
	// SAFETY: sysconf has no preconditions.
	let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
	let mut found = Vec::new();
	for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
		let name = entry.file_name();
		let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
			continue;
		};
		let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
			continue;
		};
		// The fields after the parenthesised command start with the state,
		// the third; the session is the sixth, the flags the ninth and the
		// resident pages the twenty-fourth.
		let fields: Vec<&str> = stat
			.rsplit_once(')')
			.map_or("", |(_, rest)| rest)
			.split_whitespace()
			.collect();
		let field = |number: usize| fields.get(number - 3).and_then(|f| f.parse::<i64>().ok());
		const PF_FORKNOEXEC: i64 = 0x40;
		found.push(Process {
			pid,
			session: field(6).unwrap_or(0) as i32,
			rss: (field(24).unwrap_or(0).max(0) as u64).saturating_mul(page),
			forked: field(9).unwrap_or(0) & PF_FORKNOEXEC != 0,
		});
	}
	let found = Arc::new(found);
	*last = Some((at, found.clone()));
	found
}

/// The memory of a process with shared pages divided among the processes
/// that map them, or its resident memory if that cannot be read.
fn proportional(process: &Process) -> u64 {
	fs::read_to_string(format!("/proc/{}/smaps_rollup", process.pid))
		.ok()
		.and_then(|text| {
			let kb = text.lines().find_map(|line| line.strip_prefix("Pss:"))?;
			kb.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()
		})
		.map_or(process.rss, |kb| kb.saturating_mul(1024))
}

/// Called by the sandbox once the builder `pid`, which leads its session,
/// is about to be executed: sample its memory while it runs. `image` is the
/// largest resident set the process had before, if that is known.
pub(crate) fn builder_started(pid: libc::pid_t, image: Option<u64>) {
	let Some(live) = CURRENT.with(|current| current.borrow().clone()) else {
		return;
	};
	if let Some(image) = image {
		live.image.store(image, Ordering::Relaxed);
	}
	// So that commands the builder calls know that it waits for them.
	live.update(pid, 0);
	let _ = std::thread::Builder::new()
		.name("noxi-meter".into())
		.spawn(move || {
			let mut pause = Duration::from_millis(20);
			// The resident and the proportional memory at the last sample
			// that looked at both.
			let (mut resident, mut used) = (0u64, 0u64);
			loop {
				std::thread::sleep(pause);
				if live.stop.load(Ordering::Relaxed) {
					return;
				}
				let all = processes(pause / 3);
				let session: Vec<&Process> = all.iter().filter(|p| p.session == pid).collect();
				// Until it is executed, and for a builtin builder always, the
				// memory is noxi's.
				if session.iter().any(|p| p.pid == pid && !p.forked) {
					let total = session
						.iter()
						.fold(0, |sum: u64, p| sum.saturating_add(p.rss));
					// The proportional size costs a walk over the page tables.
					if used == 0 || total.abs_diff(resident) > resident / 16 {
						resident = total;
						used = session
							.iter()
							.fold(0, |sum: u64, p| sum.saturating_add(proportional(p)));
					}
					live.sampled_peak.fetch_max(used, Ordering::Relaxed);
					live.update(pid, used);
				}
				pause = (pause * 2).min(Duration::from_millis(250));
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

/// Builds of this process that serve recursive Nix calls. Builds started
/// through them must not wait for the build that waits for them.
static RECURSIVE: AtomicUsize = AtomicUsize::new(0);

/// Marks a build that serves recursive Nix calls while it exists.
pub(crate) struct Recursive;

impl Recursive {
	pub(crate) fn begin() -> Self {
		RECURSIVE.fetch_add(1, Ordering::Relaxed);
		Self
	}
}

impl Drop for Recursive {
	fn drop(&mut self) {
		RECURSIVE.fetch_sub(1, Ordering::Relaxed);
	}
}

/// How often a held build is looked at again.
const INTERVAL: Duration = Duration::from_millis(50);
/// How long a decision waits for another process that makes one.
const REGISTRY_WAIT: Duration = Duration::from_secs(5);

/// A build that wants to start.
struct Waiter {
	path: StorePath,
	name: String,
	/// `NIX_BUILD_CORES` if it ran alone.
	cores: u32,
	/// Since when the policy holds it back, and the reason last reported.
	held: Option<(Instant, Option<String>)>,
	admitted: Option<Admission>,
}

/// A build of this gate that may run.
struct Own {
	live: Arc<Live>,
	/// Its registration for other processes.
	entry: Option<Entry>,
}

struct State {
	monitor: Monitor,
	readings: Option<(Instant, Readings)>,
	history: History,
	history_stamp: Option<SystemTime>,
	warned: BTreeSet<String>,
	next: u64,
	/// In the order in which they came.
	waiting: BTreeMap<u64, Waiter>,
	running: BTreeMap<u64, Own>,
	/// When the waiting builds were last looked at.
	looked: Option<Instant>,
}

/// Decides when the local builds of one request may start.
pub struct Gate {
	state: Mutex<State>,
	changed: Condvar,
	state_dir: PathBuf,
	/// `max-jobs`.
	limit: usize,
	/// The request comes from a build of this process.
	nested: bool,
}

impl std::fmt::Debug for Gate {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Gate").finish_non_exhaustive()
	}
}

/// The `NIX_BUILD_CORES` of a build that starts next to `running` others,
/// which were given `given` cores: those that are left of `cpus`, but at
/// least an equal share, and at most `cores`.
fn share_of_cores(cpus: u32, cores: u32, running: u32, given: u32) -> u32 {
	if running == 0 {
		return cores;
	}
	cpus.saturating_sub(given)
		.max(cpus / running.saturating_add(1))
		.clamp(1, cores.max(1))
}

impl Gate {
	/// The gate of the policy [`VARIABLE`] selects, if it enables one, for
	/// a request that may run `max_jobs` builds at once.
	pub fn from_env(state_dir: &Path, max_jobs: u64) -> Option<Arc<Self>> {
		let policy = match config() {
			Ok(policy) => policy.clone()?,
			Err(error) => {
				static WARNED: AtomicBool = AtomicBool::new(false);
				if !WARNED.swap(true, Ordering::Relaxed) {
					logger::warn(&format!(
						"ignoring {VARIABLE}: {error}; using the static max-jobs limit"
					));
				}
				return None;
			}
		};
		Some(Arc::new(Self {
			state: Mutex::new(State {
				monitor: Monitor::new(policy),
				readings: None,
				history: History::default(),
				history_stamp: None,
				warned: BTreeSet::new(),
				next: 0,
				waiting: BTreeMap::new(),
				running: BTreeMap::new(),
				looked: None,
			}),
			changed: Condvar::new(),
			state_dir: state_dir.to_owned(),
			limit: usize::try_from(max_jobs.max(1)).unwrap_or(usize::MAX),
			nested: RECURSIVE.load(Ordering::Relaxed) > 0,
		}))
	}

	/// Queue the build of `path`, which gets `cores` cores if it runs
	/// alone.
	pub(crate) fn enter(self: &Arc<Self>, path: &StorePath, cores: u32) -> Ticket {
		let mut state = locked(&self.state);
		let number = state.next;
		state.next += 1;
		state.waiting.insert(
			number,
			Waiter {
				path: path.clone(),
				name: derivation_name(path),
				cores,
				held: None,
				admitted: None,
			},
		);
		Ticket {
			gate: self.clone(),
			number,
		}
	}

	/// Look which of the waiting builds may start. The first goes first; one
	/// that does not fit may be passed by later ones that do, for a while.
	/// `Admission`s are made here and nowhere else, with the lock on the
	/// state and on the store's registry held.
	fn look(self: &Arc<Self>, state: &mut State) {
		state.looked = Some(Instant::now());
		if state.running.len() >= self.limit || state.waiting.values().all(|w| w.admitted.is_some())
		{
			return;
		}
		state.refresh(&self.state_dir);
		let registry = match Registry::lock(&self.state_dir, true, REGISTRY_WAIT) {
			Ok(registry) => registry,
			Err(error) => {
				state.warn_others(&error);
				None
			}
		};
		let own: BTreeSet<PathBuf> = state
			.running
			.values()
			.filter_map(|own| Some(own.entry.as_ref()?.path().to_owned()))
			.collect();
		let others = match registry.as_ref().map(|registry| registry.others(&own)) {
			Some(Ok(others)) => others,
			Some(Err(error)) => {
				state.warn_others(&error);
				Vec::new()
			}
			None => Vec::new(),
		};
		// SAFETY: getsid has no preconditions.
		let session = unsafe { libc::getsid(0) };
		// A command that a running build calls must not wait for it.
		// 0 is a session of another PID namespace, or not known yet.
		let nested =
			self.nested || session != 0 && others.iter().any(|build| build.session == session);
		let mut builds = others.clone();
		builds.extend(
			state
				.running
				.values()
				.map(|own| locked(&own.live.build).clone()),
		);
		let readings = state.readings();
		let static_only = readings.nothing_readable();
		let waiting: Vec<u64> = state
			.waiting
			.iter()
			.filter(|(_, waiter)| waiter.admitted.is_none())
			.map(|(number, _)| *number)
			.collect();
		let mut first = true;
		for number in waiting {
			if state.running.len() >= self.limit {
				break;
			}
			let waiter = &state.waiting[&number];
			let policy = &state.monitor.policy;
			let estimate = state.history.expect(&waiter.name, policy.unmeasured);
			let held_for = waiter.held.as_ref().map(|(since, _)| since.elapsed());
			let alone = state.running.is_empty();
			let free = static_only
				|| builds.is_empty()
				|| alone && (nested || held_for.is_some_and(|held| held >= policy.others_wait));
			let committed = builds
				.iter()
				.fold(0, |sum: u64, build| sum.saturating_add(build.outstanding()));
			let reason = (!free)
				.then(|| {
					state
						.monitor
						.hold(&readings, &waiter.name, estimate, committed)
				})
				.flatten();
			if let Some(reason) = reason {
				let starved = held_for.is_some_and(|held| held >= policy.pass_for);
				let waiter = state.waiting.get_mut(&number).expect("not removed");
				let (_, told) = waiter.held.get_or_insert_with(|| (Instant::now(), None));
				// One line for the build that is next, and one if the reason
				// changes, not one for each that waits behind it.
				if first && told.as_deref().map(kind) != Some(kind(&reason)) {
					let others = match others.len() {
						0 => String::new(),
						1 => "; one build of another command runs on this store".to_owned(),
						n => format!("; {n} builds of other commands run on this store"),
					};
					logger::log(
						VerbosityLevel::Info,
						&format!(
							"noxi: holding back '{}': {reason}{others}",
							waiter.path.to_absolute_path()
						),
					);
					*told = Some(reason);
				}
				first = false;
				if starved {
					break;
				}
				continue;
			}
			let cores = if policy.cores {
				let cpus = u32::try_from(readings.cpus).unwrap_or(u32::MAX);
				let given = builds
					.iter()
					.fold(0, |sum: u32, b| sum.saturating_add(b.cores));
				share_of_cores(cpus, waiter.cores, builds.len() as u32, given)
			} else {
				waiter.cores
			};
			let build = Build {
				name: waiter.name.clone(),
				estimate: estimate.bytes(),
				used: 0,
				cores,
				session: 0,
			};
			let entry = match registry.as_ref().map(|registry| registry.add(&build)) {
				Some(Ok(entry)) => Some(entry),
				Some(Err(error)) => {
					state.warn_others(&error);
					None
				}
				None => None,
			};
			builds.push(build.clone());
			let live = Arc::new(Live::new(build, entry.as_ref().map(Entry::file)));
			state.running.insert(
				number,
				Own {
					live: live.clone(),
					entry,
				},
			);
			let waiter = state.waiting.get_mut(&number).expect("not removed");
			waiter.admitted = Some(Admission {
				gate: self.clone(),
				number,
				path: waiter.path.clone(),
				name: waiter.name.clone(),
				cores,
				live,
				// Only a build that was reported held is reported started.
				held: waiter
					.held
					.as_ref()
					.filter(|(_, told)| told.is_some())
					.map(|(since, _)| *since),
			});
			self.changed.notify_all();
		}
	}
}

impl State {
	fn refresh(&mut self, state_dir: &Path) {
		let stamp = fs::metadata(History::path(state_dir))
			.and_then(|meta| meta.modified())
			.ok();
		if stamp != self.history_stamp {
			self.history = History::load(state_dir);
			self.history_stamp = stamp;
		}
	}

	/// What the sources say, read again at most every [`INTERVAL`], with a
	/// warning for each that cannot be read.
	fn readings(&mut self) -> Readings {
		if let Some((at, readings)) = &self.readings
			&& at.elapsed() < INTERVAL
		{
			return readings.clone();
		}
		let readings = self.monitor.read();
		for problem in readings.unreadable() {
			self.warn(problem.clone(), &problem);
		}
		if readings.nothing_readable() {
			self.warn(
				"nothing".to_owned(),
				"no pressure source can be read; using the static max-jobs limit",
			);
		}
		self.readings = Some((Instant::now(), readings.clone()));
		readings
	}

	fn warn(&mut self, key: String, problem: &str) {
		if self.warned.insert(key) {
			logger::warn(&format!("adaptive jobs: {problem}"));
		}
	}

	fn warn_others(&mut self, error: &str) {
		self.warn(
			"others".to_owned(),
			&format!("builds of other commands on this store are not counted: {error}"),
		);
	}
}

/// A build's place in the queue of its gate. Dropping it gives the place
/// up.
pub(crate) struct Ticket {
	gate: Arc<Gate>,
	number: u64,
}

impl Ticket {
	/// Whether the build may start now. The ticket is used up then.
	pub(crate) fn poll(&self) -> Option<Admission> {
		let mut state = locked(&self.gate.state);
		if state.waiting.get(&self.number)?.admitted.is_none() {
			self.gate.look(&mut state);
		}
		self.take(&mut state)
	}

	/// Take the permission, if there is one, and leave the queue, so that
	/// the build is not looked at again as one that waits.
	fn take(&self, state: &mut State) -> Option<Admission> {
		state.waiting.get(&self.number)?.admitted.as_ref()?;
		state.waiting.remove(&self.number)?.admitted
	}

	/// Wait until the build may start, for at most `patience`. The ticket is
	/// used up if this returns the permission.
	pub(crate) fn wait(
		&self,
		patience: Duration,
		cancelled: &dyn Fn() -> bool,
	) -> BuildResult<Option<Admission>> {
		let started = Instant::now();
		loop {
			if cancelled() {
				return Err(BuildError::Cancelled);
			}
			let mut state = locked(&self.gate.state);
			if state
				.looked
				.is_none_or(|looked| looked.elapsed() >= INTERVAL)
			{
				self.gate.look(&mut state);
			}
			if let Some(admission) = self.take(&mut state) {
				return Ok(Some(admission));
			}
			if started.elapsed() >= patience {
				return Ok(None);
			}
			drop(
				self.gate
					.changed
					.wait_timeout(state, INTERVAL)
					.unwrap_or_else(|e| e.into_inner()),
			);
		}
	}
}

impl Drop for Ticket {
	fn drop(&mut self) {
		let waiter = locked(&self.gate.state).waiting.remove(&self.number);
		// An admission that was not taken locks the state when it is dropped.
		drop(waiter);
	}
}

/// The permission to run one local build, which counts as running until
/// this is dropped.
pub(crate) struct Admission {
	gate: Arc<Gate>,
	number: u64,
	path: StorePath,
	name: String,
	cores: u32,
	live: Arc<Live>,
	/// Since when it was held back, if that was reported.
	held: Option<Instant>,
}

impl Admission {
	/// `NIX_BUILD_CORES` of the builder.
	pub(crate) fn cores(&self) -> u32 {
		self.cores
	}

	/// Report that a build that was held back starts.
	pub(crate) fn announce(&mut self) {
		if let Some(since) = self.held.take() {
			logger::log(
				VerbosityLevel::Info,
				&format!(
					"noxi: starting '{}' after holding it back for {:.1} s",
					self.path.to_absolute_path(),
					since.elapsed().as_secs_f64()
				),
			);
		}
	}

	/// Measure the builder that `run` runs on this thread.
	pub(crate) fn measure<T>(&self, run: impl FnOnce() -> T) -> T {
		struct Measuring<'a>(&'a Live, Instant);
		impl Drop for Measuring<'_> {
			fn drop(&mut self) {
				self.0.stop.store(true, Ordering::Relaxed);
				*locked(&self.0.seconds) = self.1.elapsed().as_secs_f64();
				CURRENT.with(|current| current.borrow_mut().take());
			}
		}
		CURRENT.with(|current| *current.borrow_mut() = Some(self.live.clone()));
		let _measuring = Measuring(&self.live, Instant::now());
		run()
	}

	/// Record what the build, which succeeded, took.
	pub(crate) fn record(&self) {
		if let Err(error) = History::record(
			&self.gate.state_dir,
			&self.name,
			self.live.peak(),
			*locked(&self.live.seconds),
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

impl Drop for Admission {
	fn drop(&mut self) {
		self.live.stop.store(true, Ordering::Relaxed);
		let mut state = locked(&self.gate.state);
		state.running.remove(&self.number);
		state.looked = None;
		drop(state);
		self.gate.changed.notify_all();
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
		let policy = parse("unmeasured=2G,cores=off,pass-for=5,others-wait=0")
			.unwrap()
			.unwrap();
		assert_eq!(policy.unmeasured, 2048 * MIB);
		assert!(!policy.cores);
		assert_eq!(policy.pass_for, Duration::from_secs(5));
		assert_eq!(policy.others_wait, Duration::ZERO);
		assert!(parse("cores=2").is_err());
		assert!(parse("pass-for=1.5").is_err());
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
		let hold = |estimate, committed| monitor.hold(&readings, "a", estimate, committed);
		let need = Estimate::Measured(512 * MIB);
		assert_eq!(hold(Estimate::Assumed(1024 * MIB), 0), None);
		assert_eq!(hold(need, 512 * MIB), None);
		let reason = hold(need, 768 * MIB).unwrap();
		assert!(reason.contains("'a' needed 512 MiB before"), "{reason}");
		// Figures of a damaged file do not overflow.
		assert!(hold(Estimate::Measured(u64::MAX), u64::MAX).is_some());
	}

	#[test]
	fn the_page_cache_and_parents_of_a_cgroup_count() {
		let dir = tempfile::tempdir().unwrap();
		let child = dir.path().join("a/b");
		fs::create_dir_all(&child).unwrap();
		let write = |dir: &Path, max: &str, current: u64, cache: u64| {
			fs::write(dir.join("memory.max"), max).unwrap();
			fs::write(dir.join("memory.current"), current.to_string()).unwrap();
			fs::write(
				dir.join("memory.stat"),
				format!("anon 1\nactive_file 5\ninactive_file {cache}\n"),
			)
			.unwrap();
		};
		assert!(cgroup_headroom(&child).unwrap().is_err());
		write(&child, "max\n", 900, 100);
		assert_eq!(cgroup_headroom(&child), None);
		write(&child, "1000\n", 900, 700);
		assert_eq!(cgroup_headroom(&child), Some(Ok(800)));
		write(&dir.path().join("a"), "1000\n", 950, 0);
		assert_eq!(cgroup_headroom(&child), Some(Ok(50)));
		fs::write(child.join("memory.high"), "210\n").unwrap();
		assert_eq!(cgroup_headroom(&child), Some(Ok(10)));
	}

	#[test]
	fn cores_are_shared_with_running_builds() {
		assert_eq!(share_of_cores(8, 8, 0, 0), 8);
		// `cores` stays the upper bound, and applies alone to a single build.
		assert_eq!(share_of_cores(8, 32, 0, 0), 32);
		assert_eq!(share_of_cores(8, 2, 0, 0), 2);
		assert_eq!(share_of_cores(8, 2, 1, 2), 2);
		assert_eq!(share_of_cores(8, 8, 1, 8), 4);
		// Cores the running builds were not given are free.
		assert_eq!(share_of_cores(8, 8, 1, 2), 6);
		assert_eq!(share_of_cores(8, 8, 20, 60), 1);
	}

	#[test]
	fn the_history_keeps_recent_peaks() {
		let dir = tempfile::tempdir().unwrap();
		for peak in 1..=7 {
			History::record(dir.path(), "x", Peak::Known(peak * MIB, "test"), 1.0).unwrap();
		}
		let history = History::load(dir.path());
		let entry = &history.derivations["x"];
		assert_eq!(entry.builds, 7);
		assert_eq!(entry.peaks.len(), KEPT);
		assert_eq!(history.estimate("x"), Some(7 * MIB));
		assert_eq!(history.expect("x", 5), Estimate::Measured(7 * MIB));
		assert_eq!(history.expect("y", 5), Estimate::Assumed(5));
		History::record(dir.path(), "y", Peak::AtMost(3), 0.1).unwrap();
		History::record(dir.path(), "z", Peak::Unknown, 0.1).unwrap();
		let history = History::load(dir.path());
		assert_eq!(history.expect("y", 5), Estimate::AtMost(3));
		assert_eq!(history.expect("z", 5), Estimate::Assumed(5));
		assert_eq!(history.derivations["z"].mean_seconds(), Some(0.1));
	}
}
