//! noxi's pool of remote builders, an extension of the build hook. The
//! machines stay those of the `builders` setting, in CppNix's format; the
//! pool adds what is known about them in the store's state directory:
//!
//! - `noxi/builders.json`: the policy, drained machines, which get no new
//!   builds while the ones they run finish, the memory builds may use on a
//!   machine, and the result of each connection, so that under the `cost`
//!   policy a machine that could not be reached is tried last for a while;
//! - `noxi/builder-history.json`: the time each derivation took on each
//!   machine, from which the `cost` policy estimates where a build ends
//!   soonest;
//! - `noxi/builder-slots/`: what the builds that hold the slots of
//!   `current-load` are, and `noxi/builder-waits.json`: since when builds
//!   wait for a machine that is expected to finish them sooner.
//!
//! Without the first file, which the `noxi builders` commands create, the
//! hook behaves as CppNix's: nothing is recorded and machines are chosen by
//! load relative to speed.
//!
//! The locks are always taken in one order: `current-load/main-lock`, which
//! CppNix's and noxi's hooks hold while they read the pool and look for a
//! free slot, then the slots, without waiting, or the lock of a state file.
//! So a machine that is drained under `main-lock` either has a hook's lock
//! on one of its slots by then or is not chosen any more, and a slot that is
//! tried under it is never taken for a busy one by a hook.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use noxi_build::state_file::{self, Damaged, LOCK_WAIT, lock_within, noxi_dir, plain_text};
use noxi_store::lock::{LockType, lock_file, open_lock_file};
use serde_json::{Map, Value, json};

/// How builders are chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
	/// CppNix's choice: the lowest load relative to speed.
	Static,
	/// The lowest estimated time to finish the build.
	Cost,
}

impl Policy {
	pub fn name(self) -> &'static str {
		match self {
			Policy::Static => "static",
			Policy::Cost => "cost",
		}
	}

	pub fn parse(name: &str) -> Option<Self> {
		match name {
			"static" => Some(Policy::Static),
			"cost" => Some(Policy::Cost),
			_ => None,
		}
	}
}

/// How many durations of a derivation are kept per machine.
const KEPT: usize = 5;
/// How many derivations the history keeps, over all machines, dropping the
/// oldest.
const MAX_ENTRIES: usize = 4096;
/// The longest wait before an unreachable machine is tried again.
const MAX_BACKOFF: u64 = 30 * 60;

pub fn now() -> u64 {
	SystemTime::now()
		.duration_since(SystemTime::UNIX_EPOCH)
		.map_or(0, |time| time.as_secs())
}

/// What the pool knows about one machine.
#[derive(Clone, Debug, Default)]
pub struct MachineState {
	pub drained: bool,
	pub drained_at: Option<u64>,
	/// The memory the builds sent to the machine may need together.
	pub memory: Option<u64>,
	/// Whether the last connection worked; `None` if none was made.
	pub available: Option<bool>,
	pub checked_at: Option<u64>,
	/// Connections that failed since the last that worked.
	pub failures: u64,
	pub error: Option<String>,
	pub latency_ms: Option<u64>,
}

impl MachineState {
	fn from_json(value: &Value) -> Self {
		let number = |key: &str| value.get(key).and_then(Value::as_u64);
		Self {
			drained: value
				.get("drained")
				.and_then(Value::as_bool)
				.unwrap_or(false),
			drained_at: number("drainedAt"),
			memory: number("memoryBytes"),
			available: value.get("available").and_then(Value::as_bool),
			checked_at: number("checkedAt"),
			failures: number("failures").unwrap_or(0),
			error: value.get("error").and_then(Value::as_str).map(plain_text),
			latency_ms: number("latencyMs"),
		}
	}

	/// The seconds left before the `cost` policy tries an unreachable
	/// machine again as readily as the others.
	pub fn backoff(&self, now: u64) -> Option<u64> {
		if self.available != Some(false) || self.failures == 0 {
			return None;
		}
		let wait = (30u64 << (self.failures - 1).min(10)).min(MAX_BACKOFF);
		let left = self
			.checked_at
			.unwrap_or(0)
			.saturating_add(wait)
			.saturating_sub(now);
		// The clock may have been set back since.
		(left > 0).then_some(left.min(wait))
	}
}

/// The builds of one derivation on one machine.
#[derive(Clone, Debug, Default)]
pub struct Builds {
	pub succeeded: u64,
	pub failed: u64,
	/// The durations of the latest successful builds, in seconds.
	pub seconds: Vec<f64>,
}

impl Builds {
	pub fn mean(&self) -> Option<f64> {
		(!self.seconds.is_empty())
			.then(|| self.seconds.iter().sum::<f64>() / self.seconds.len() as f64)
	}
}

/// The pool's state, as read at one moment.
#[derive(Clone, Debug)]
pub struct Pool {
	pub policy: Policy,
	pub machines: BTreeMap<String, MachineState>,
}

pub fn path(state_dir: &Path) -> PathBuf {
	noxi_dir(state_dir).join("builders.json")
}

impl Pool {
	/// The pool of the store whose state directory is `state_dir`, `None`
	/// if no `noxi builders` command set one up, or why its file cannot be
	/// used.
	pub fn load(state_dir: &Path) -> Result<Option<Self>, String> {
		let path = path(state_dir);
		let Some(value) = state_file::read(&path)? else {
			return Ok(None);
		};
		let damaged = |what: &str| format!("'{}' is damaged: {what}", path.display());
		let policy = value
			.get("policy")
			.and_then(Value::as_str)
			.and_then(Policy::parse)
			.ok_or_else(|| damaged("no known policy"))?;
		let machines = value
			.get("machines")
			.and_then(Value::as_object)
			.ok_or_else(|| damaged("no list of machines"))?;
		Ok(Some(Self {
			policy,
			machines: machines
				.iter()
				.map(|(uri, state)| (uri.clone(), MachineState::from_json(state)))
				.collect(),
		}))
	}

	pub fn machine(&self, uri: &str) -> MachineState {
		self.machines.get(uri).cloned().unwrap_or_default()
	}
}

/// The builds the machines ran, by machine, then derivation name.
#[derive(Clone, Debug, Default)]
pub struct History(pub BTreeMap<String, BTreeMap<String, Builds>>);

impl History {
	pub fn path(state_dir: &Path) -> PathBuf {
		noxi_dir(state_dir).join("builder-history.json")
	}

	/// The history, empty if there is none or its file cannot be used: it
	/// holds only measurements.
	pub fn load(state_dir: &Path) -> Self {
		let value = state_file::read(&Self::path(state_dir)).ok().flatten();
		let machines = value
			.as_ref()
			.and_then(|value| value.get("machines"))
			.and_then(Value::as_object);
		let builds = |entry: &Value| {
			let count = |key: &str| entry.get(key).and_then(Value::as_u64).unwrap_or(0);
			Builds {
				succeeded: count("succeeded"),
				failed: count("failed"),
				seconds: entry
					.get("seconds")
					.and_then(Value::as_array)
					.into_iter()
					.flatten()
					.filter_map(Value::as_f64)
					.collect(),
			}
		};
		Self(
			machines
				.into_iter()
				.flatten()
				.map(|(uri, names)| {
					let names = names.as_object().into_iter().flatten();
					(
						uri.clone(),
						names.map(|(name, e)| (name.clone(), builds(e))).collect(),
					)
				})
				.collect(),
		)
	}

	/// The mean duration of `name` on `uri`, if it was built there.
	pub fn mean(&self, uri: &str, name: &str) -> Option<f64> {
		self.0.get(uri)?.get(name)?.mean()
	}

	/// The seconds a build of `name` is expected to take on each machine,
	/// given as its URI and speed factor. A machine's own durations come
	/// first; without them, those of other machines are scaled by their
	/// speeds. `None` when no machine has built `name`.
	pub fn estimates(&self, machines: &[(String, f32)], name: &str) -> Option<Vec<f64>> {
		let speed = |speed: f32| f64::from(if speed > 0.0 { speed } else { 1.0 });
		let work: Vec<f64> = machines
			.iter()
			.filter_map(|(uri, factor)| Some(self.mean(uri, name)? * speed(*factor)))
			.collect();
		if work.is_empty() {
			return None;
		}
		let work = work.iter().sum::<f64>() / work.len() as f64;
		Some(
			machines
				.iter()
				.map(|(uri, factor)| self.mean(uri, name).unwrap_or(work / speed(*factor)))
				.collect(),
		)
	}
}

/// Change the pool's file, creating it with the static policy. A file that
/// cannot be used is left as it is.
fn change(state_dir: &Path, edit: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
	// The object may lack what `load` needs; that is damage too.
	Pool::load(state_dir)?;
	state_file::update(&path(state_dir), Damaged::Refuse, |value| {
		let mut value =
			value.unwrap_or_else(|| json!({ "version": 1, "policy": "static", "machines": {} }));
		if let Some(pool) = value.as_object_mut() {
			edit(pool);
		}
		value
	})
}

fn entry<'a>(object: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
	let value = object
		.entry(key.to_owned())
		.or_insert_with(|| Value::Object(Map::new()));
	if !value.is_object() {
		*value = Value::Object(Map::new());
	}
	value.as_object_mut().unwrap()
}

/// Set up the pool, if needed, and select how builders are chosen.
pub fn set_policy(state_dir: &Path, policy: Policy) -> Result<(), String> {
	change(state_dir, |pool| {
		pool.insert("policy".into(), policy.name().into());
	})
}

/// Set the memory builds may use on the machine `uri`, or no limit.
pub fn set_memory(state_dir: &Path, uri: &str, memory: Option<u64>) -> Result<(), String> {
	change(state_dir, |pool| {
		let machine = entry(entry(pool, "machines"), uri);
		match memory {
			Some(bytes) => machine.insert("memoryBytes".into(), bytes.into()),
			None => machine.remove("memoryBytes"),
		};
	})
}

/// Forget what is known about machines, except for their history.
pub fn forget(state_dir: &Path, uris: &[String]) -> Result<(), String> {
	change(state_dir, |pool| {
		let machines = entry(pool, "machines");
		for uri in uris {
			machines.remove(uri);
		}
	})
}

/// Drain the machines `uris`, or put them back to work, and count the
/// builds they run at that moment. `main-lock` is held for both, so every
/// hook that has chosen one of the machines before holds its slot, and
/// every other one knows of the change.
pub fn set_drained(
	state_dir: &Path,
	uris: &[String],
	drained: bool,
) -> Result<Result<Vec<Running>, String>, String> {
	let directory = current_load(state_dir);
	std::fs::create_dir_all(&directory)
		.map_err(|e| format!("cannot create '{}': {e}", directory.display()))?;
	let lock_path = directory.join("main-lock");
	let lock = open_lock_file(&lock_path, true)
		.map_err(|e| e.to_string())?
		.ok_or_else(|| format!("cannot open '{}'", lock_path.display()))?;
	hold(&lock, &lock_path)?;
	change(state_dir, |pool| {
		for uri in uris {
			let machine = entry(entry(pool, "machines"), uri);
			machine.insert("drained".into(), drained.into());
			if drained {
				machine.insert("drainedAt".into(), now().into());
			} else {
				machine.remove("drainedAt");
			}
		}
	})?;
	Ok(count(state_dir, uris))
}

/// Record a connection to `uri`: its latency, or why it failed. Only an
/// existing pool records anything, and not in a file that cannot be used.
pub fn record_connection(state_dir: &Path, uri: &str, result: Result<Duration, &str>) {
	if !path(state_dir).exists() {
		return;
	}
	let _ = change(state_dir, |pool| {
		let machine = entry(entry(pool, "machines"), uri);
		let failures = machine.get("failures").and_then(Value::as_u64).unwrap_or(0);
		machine.insert("checkedAt".into(), now().into());
		match result {
			Ok(latency) => {
				machine.insert("available".into(), true.into());
				machine.insert("failures".into(), 0.into());
				machine.insert("error".into(), Value::Null);
				machine.insert("latencyMs".into(), (latency.as_millis() as u64).into());
			}
			Err(error) => {
				machine.insert("available".into(), false.into());
				machine.insert("failures".into(), failures.saturating_add(1).into());
				machine.insert("error".into(), plain_text(error).into());
			}
		}
	});
}

/// Whether the command was interrupted, which also ends its `ssh` and so
/// makes a connection fail. The signal reaches the processes of the group
/// one after the other, so it gets a moment to arrive here.
pub fn interrupted_meanwhile() -> bool {
	for _ in 0..10 {
		if noxi_build::interrupt::interrupted() {
			return true;
		}
		std::thread::sleep(Duration::from_millis(10));
	}
	noxi_build::interrupt::interrupted()
}

/// Record a build of the derivation `name` on `uri` that took `seconds`.
pub fn record_build(state_dir: &Path, uri: &str, name: &str, seconds: f64, succeeded: bool) {
	if !matches!(Pool::load(state_dir), Ok(Some(_))) {
		return;
	}
	let _ = state_file::update(&History::path(state_dir), Damaged::Replace, |value| {
		let mut value = value.unwrap_or_else(|| json!({ "version": 1, "machines": {} }));
		let Some(document) = value.as_object_mut() else {
			return value;
		};
		let machines = entry(document, "machines");
		let builds = entry(entry(machines, uri), name);
		let key = if succeeded { "succeeded" } else { "failed" };
		let count = builds.get(key).and_then(Value::as_u64).unwrap_or(0);
		builds.insert(key.into(), count.saturating_add(1).into());
		if succeeded {
			let mut latest: Vec<Value> = builds
				.get("seconds")
				.and_then(Value::as_array)
				.cloned()
				.unwrap_or_default();
			latest.push(((seconds * 1000.0).round() / 1000.0).into());
			latest.drain(..latest.len().saturating_sub(KEPT));
			builds.insert("seconds".into(), latest.into());
		}
		builds.insert("updated".into(), now().into());
		drop_oldest(machines);
		value
	});
}

/// Keep the latest [`MAX_ENTRIES`] derivations of the history.
fn drop_oldest(machines: &mut Map<String, Value>) {
	let mut entries: Vec<(u64, String, String)> = machines
		.iter()
		.flat_map(|(uri, names)| {
			names.as_object().into_iter().flatten().map(|(name, e)| {
				(
					e.get("updated").and_then(Value::as_u64).unwrap_or(0),
					uri.clone(),
					name.clone(),
				)
			})
		})
		.collect();
	if entries.len() <= MAX_ENTRIES {
		return;
	}
	entries.sort();
	for (_, uri, name) in &entries[..entries.len() - MAX_ENTRIES] {
		if let Some(names) = machines.get_mut(uri).and_then(Value::as_object_mut) {
			names.remove(name);
		}
	}
	machines.retain(|_, names| names.as_object().is_some_and(|names| !names.is_empty()));
}

pub fn current_load(state_dir: &Path) -> PathBuf {
	state_dir.join("current-load")
}

/// The name of a slot's lock file, as CppNix's hook builds it.
pub fn slot_name(uri: &str, slot: u32) -> String {
	format!("{}-{slot}", uri.replace('/', "_"))
}

/// A build that holds a slot of a machine.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Occupant {
	/// The derivation's name. `None` if the hook that holds the slot did not
	/// record it, as CppNix's does not.
	pub name: Option<String>,
	/// The memory the derivation needed in earlier local builds.
	pub memory: Option<u64>,
	/// Seconds since 1970 at which it got the slot.
	pub started: u64,
}

fn modified(lock: &File) -> Option<u64> {
	let time = lock.metadata().ok()?.modified().ok()?;
	let time = time.duration_since(SystemTime::UNIX_EPOCH).ok()?;
	u64::try_from(time.as_nanos()).ok()
}

fn occupant_path(state_dir: &Path, slot: &str) -> PathBuf {
	noxi_dir(state_dir).join("builder-slots").join(slot)
}

/// Record what holds the slot `slot`, whose lock file `lock` was just
/// stamped with the current time as each hook does. `main-lock` is held.
pub fn record_occupant(state_dir: &Path, slot: &str, lock: &File, name: &str, memory: Option<u64>) {
	let path = occupant_path(state_dir, slot);
	let written = modified(lock).ok_or(()).and_then(|stamp| {
		let directory = path.parent().ok_or(())?;
		state_file::create_dir(directory).map_err(|_| ())?;
		let text = json!({ "name": name, "memoryBytes": memory, "started": now(), "stamp": stamp });
		std::fs::write(&path, text.to_string()).map_err(|_| ())
	});
	if written.is_err() {
		let _ = std::fs::remove_file(&path);
	}
}

/// What holds the busy slot `slot`. A record is believed only if the lock
/// file still has the time stamp it was made with: every hook that takes a
/// slot sets it, also one that records nothing. `main-lock` is held.
pub fn occupant(state_dir: &Path, slot: &str, lock: &File) -> Occupant {
	let record = state_file::read(&occupant_path(state_dir, slot))
		.ok()
		.flatten()
		.filter(|record| {
			let stamp = record.get("stamp").and_then(Value::as_u64);
			stamp.is_some() && stamp == modified(lock)
		});
	let Some(record) = record else {
		return Occupant::default();
	};
	Occupant {
		name: record
			.get("name")
			.and_then(Value::as_str)
			.map(str::to_owned),
		memory: record.get("memoryBytes").and_then(Value::as_u64),
		started: record.get("started").and_then(Value::as_u64).unwrap_or(0),
	}
}

/// The builds that hold slots of one machine.
pub type Running = Vec<Occupant>;

fn hold(lock: &File, path: &Path) -> Result<(), String> {
	match lock_within(lock, LockType::Write, LOCK_WAIT) {
		Ok(true) => Ok(()),
		Ok(false) if noxi_build::interrupt::interrupted() => {
			Err(noxi_build::interrupt::MESSAGE.to_owned())
		}
		Ok(false) => Err(format!(
			"another process has held '{}' for {} s",
			path.display(),
			LOCK_WAIT.as_secs()
		)),
		Err(error) => Err(format!("cannot lock '{}': {error}", path.display())),
	}
}

/// The builds of this store that run on each of the machines `uris` now, or
/// why that cannot be determined. Nothing is created. With `check`, that is
/// called while no hook can take a slot.
pub fn running<T>(
	state_dir: &Path,
	uris: &[String],
	check: impl FnOnce() -> T,
) -> Result<(Vec<Running>, T), String> {
	let path = current_load(state_dir).join("main-lock");
	// Every hook creates this file before it takes a slot.
	let Some(lock) = open_lock_file(&path, false).map_err(|e| e.to_string())? else {
		return Ok((vec![Running::new(); uris.len()], check()));
	};
	hold(&lock, &path)?;
	Ok((count(state_dir, uris)?, check()))
}

/// Count the locked slots of each machine, trying each lock without
/// waiting. `main-lock` is held, so no hook takes a tried slot for a busy
/// one. All the files of a URI's slots are looked at, whatever `max-jobs`
/// its lines give now.
fn count(state_dir: &Path, uris: &[String]) -> Result<Vec<Running>, String> {
	let directory = current_load(state_dir);
	let failed = |error: io::Error| format!("cannot read '{}': {error}", directory.display());
	let mut files = Vec::new();
	for file in std::fs::read_dir(&directory).map_err(failed)? {
		if let Ok(name) = file.map_err(failed)?.file_name().into_string() {
			files.push(name);
		}
	}
	uris.iter()
		.map(|uri| {
			let prefix = format!("{}-", uri.replace('/', "_"));
			let mut running = Running::new();
			for name in &files {
				let Some(slot) = name.strip_prefix(&prefix) else {
					continue;
				};
				if slot.is_empty() || !slot.bytes().all(|b| b.is_ascii_digit()) {
					continue;
				}
				let Some(lock) =
					open_lock_file(&directory.join(name), false).map_err(|e| e.to_string())?
				else {
					continue;
				};
				if !lock_file(&lock, LockType::Write, false).map_err(|e| e.to_string())? {
					running.push(occupant(state_dir, name, &lock));
				}
			}
			Ok(running)
		})
		.collect()
}

/// Since when a build of `drv` waits for a machine that is expected to
/// finish it sooner, noting that it still does: the seconds waited so far.
/// `None` if that cannot be recorded, and so not be bounded. A build that was
/// not offered for `gap` seconds no longer waited. `main-lock` is held.
pub fn waited(state_dir: &Path, drv: &str, gap: u64) -> Option<u64> {
	let path = noxi_dir(state_dir).join("builder-waits.json");
	let now = now();
	let mut since = now;
	state_file::update(&path, Damaged::Replace, |value| {
		let mut value = value.unwrap_or_else(|| json!({}));
		if let Some(waits) = value.as_object_mut() {
			let field = |wait: &Value, key: &str| wait.get(key).and_then(Value::as_u64);
			waits.retain(|_, wait| {
				field(wait, "last").is_some_and(|last| last <= now && now - last <= gap)
			});
			since = waits
				.get(drv)
				.and_then(|wait| field(wait, "since"))
				.map_or(now, |since| since.min(now));
			waits.insert(drv.to_owned(), json!({ "since": since, "last": now }));
		}
		value
	})
	.ok()?;
	Some(now - since)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn estimates_prefer_measured_durations() {
		let dir = tempfile::tempdir().unwrap();
		let machines = vec![("a".to_owned(), 1.0), ("b".to_owned(), 2.0)];
		// No pool, nothing recorded.
		record_build(dir.path(), "a", "x", 10.0, true);
		assert!(History::load(dir.path()).0.is_empty());
		set_policy(dir.path(), Policy::Cost).unwrap();
		assert_eq!(History::load(dir.path()).estimates(&machines, "x"), None);
		record_build(dir.path(), "a", "x", 10.0, true);
		record_build(dir.path(), "a", "x", 20.0, false);
		// `b` is estimated from `a`'s time and the speeds.
		let history = History::load(dir.path());
		assert_eq!(history.estimates(&machines, "x"), Some(vec![10.0, 5.0]));
		assert_eq!(history.0["a"]["x"].failed, 1);
		record_build(dir.path(), "b", "x", 8.0, true);
		let history = History::load(dir.path());
		assert_eq!(history.estimates(&machines, "x"), Some(vec![10.0, 8.0]));
	}

	#[test]
	fn the_history_keeps_the_latest_derivations() {
		let entries = |uri: &str, range: std::ops::Range<usize>| {
			let names: Map<String, Value> = range
				.map(|n| (format!("{uri}{n}"), json!({ "updated": n })))
				.collect();
			(uri.to_owned(), Value::Object(names))
		};
		let mut machines: Map<String, Value> = [entries("old", 0..10), entries("new", 10..4100)]
			.into_iter()
			.collect();
		drop_oldest(&mut machines);
		let names = |uri: &str| machines[uri].as_object().unwrap().len();
		assert_eq!((names("old"), names("new")), (6, 4090));
		assert!(machines["old"].get("old3").is_none());
	}

	#[test]
	fn unreachable_machines_wait_longer_each_time() {
		let dir = tempfile::tempdir().unwrap();
		let load = || Pool::load(dir.path()).unwrap();
		// No pool, nothing recorded.
		record_connection(dir.path(), "a", Err("refused"));
		assert!(load().is_none());
		set_policy(dir.path(), Policy::Static).unwrap();
		record_connection(dir.path(), "a", Err("\x1b[31mrefused\x1b[0m\n"));
		let state = load().unwrap().machine("a");
		let checked = state.checked_at.unwrap();
		assert_eq!(state.error.as_deref(), Some("refused"));
		assert_eq!(state.backoff(checked), Some(30));
		assert_eq!(state.backoff(checked + 31), None);
		// A clock that was set back does not extend the wait.
		assert_eq!(state.backoff(checked - 1_000_000), Some(30));
		record_connection(dir.path(), "a", Err("refused"));
		let state = load().unwrap().machine("a");
		assert_eq!(state.failures, 2);
		assert_eq!(state.backoff(state.checked_at.unwrap()), Some(60));
		let state = MachineState {
			checked_at: Some(u64::MAX),
			failures: u64::MAX,
			..state
		};
		assert_eq!(state.backoff(5), Some(MAX_BACKOFF));
		record_connection(dir.path(), "a", Ok(Duration::from_millis(5)));
		assert_eq!(load().unwrap().machine("a").backoff(now()), None);
	}

	#[test]
	fn slots_are_counted_for_the_whole_uri() {
		let dir = tempfile::tempdir().unwrap();
		let uris = ["ssh://a".to_owned(), "ssh://a-1".to_owned()];
		let counts = || -> Vec<usize> {
			let (running, ()) = running(dir.path(), &uris, || ()).unwrap();
			running.iter().map(Vec::len).collect()
		};
		assert_eq!(counts(), [0, 0]);
		assert!(!current_load(dir.path()).exists());
		set_drained(dir.path(), &uris[..1], true).unwrap().unwrap();
		let take = |name: &str| {
			let lock = open_lock_file(&current_load(dir.path()).join(name), true)
				.unwrap()
				.unwrap();
			assert!(lock_file(&lock, LockType::Write, false).unwrap());
			lock
		};
		let first = take(&slot_name(&uris[0], 0));
		let _eleventh = take(&slot_name(&uris[0], 10));
		let _other = take(&slot_name(&uris[1], 0));
		let _upload = take("ssh:__a.upload-lock");
		assert_eq!(counts(), [2, 1]);
		// What holds a slot is known until another hook stamps it.
		let slot = slot_name(&uris[0], 0);
		record_occupant(dir.path(), &slot, &first, "x", Some(5));
		let known = occupant(dir.path(), &slot, &first);
		assert_eq!((known.name.as_deref(), known.memory), (Some("x"), Some(5)));
		first
			.set_modified(SystemTime::now() + Duration::from_secs(5))
			.unwrap();
		assert_eq!(occupant(dir.path(), &slot, &first), Occupant::default());
		drop(first);
		assert_eq!(counts(), [1, 1]);
	}

	#[test]
	fn waits_are_measured_from_their_start() {
		let dir = tempfile::tempdir().unwrap();
		assert_eq!(waited(dir.path(), "x", 60), Some(0));
		let path = noxi_dir(dir.path()).join("builder-waits.json");
		let write = |since: u64, last: u64| {
			std::fs::write(
				&path,
				json!({ "x": { "since": since, "last": last } }).to_string(),
			)
			.unwrap()
		};
		write(now() - 100, now() - 5);
		assert!(waited(dir.path(), "x", 60).unwrap() >= 100);
		// It was given up in the meantime.
		write(now() - 1000, now() - 500);
		assert!(waited(dir.path(), "x", 60).unwrap() <= 1);
	}
}
