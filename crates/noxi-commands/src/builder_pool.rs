//! noxi's pool of remote builders, an extension of the build hook. The
//! machines stay those of the `builders` setting, in CppNix's format; the
//! pool adds what is known about them in the store's state directory
//! (`noxi/builders.json`):
//!
//! - drained machines, which get no new builds while the ones they run
//!   finish;
//! - the result of each connection, so that under the `cost` policy a
//!   machine that could not be reached is skipped for a while instead of
//!   being tried again by every build;
//! - the time each derivation took on each machine, from which the `cost`
//!   policy estimates where a build ends soonest.
//!
//! Without the file, which the `noxi builders` commands create, the hook
//! behaves as CppNix's: nothing is recorded and machines are chosen by load
//! relative to speed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use noxi_build::adaptive::{noxi_dir, read_json, update_json};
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
		Self {
			drained: value
				.get("drained")
				.and_then(Value::as_bool)
				.unwrap_or(false),
			drained_at: value.get("drainedAt").and_then(Value::as_u64),
			available: value.get("available").and_then(Value::as_bool),
			checked_at: value.get("checkedAt").and_then(Value::as_u64),
			failures: value.get("failures").and_then(Value::as_u64).unwrap_or(0),
			error: value
				.get("error")
				.and_then(Value::as_str)
				.map(str::to_owned),
			latency_ms: value.get("latencyMs").and_then(Value::as_u64),
		}
	}

	/// The seconds left before an unreachable machine is tried again.
	pub fn backoff(&self, now: u64) -> Option<u64> {
		if self.available != Some(false) || self.failures == 0 {
			return None;
		}
		let wait = (30u64 << (self.failures - 1).min(10)).min(MAX_BACKOFF);
		let until = self.checked_at.unwrap_or(0) + wait;
		(until > now).then(|| until - now)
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
	/// By machine, then derivation name.
	pub history: BTreeMap<String, BTreeMap<String, Builds>>,
}

pub fn path(state_dir: &Path) -> PathBuf {
	noxi_dir(state_dir).join("builders.json")
}

impl Pool {
	/// The pool of the store whose state directory is `state_dir`, or
	/// `None` if no `noxi builders` command set one up.
	pub fn load(state_dir: &Path) -> Option<Self> {
		let value = read_json(&path(state_dir));
		value.is_object().then(|| Self::from_json(&value))
	}

	fn from_json(value: &Value) -> Self {
		let object = |key: &str| {
			value
				.get(key)
				.and_then(Value::as_object)
				.cloned()
				.unwrap_or_default()
		};
		Self {
			policy: value
				.get("policy")
				.and_then(Value::as_str)
				.and_then(Policy::parse)
				.unwrap_or(Policy::Static),
			machines: object("machines")
				.iter()
				.map(|(uri, state)| (uri.clone(), MachineState::from_json(state)))
				.collect(),
			history: object("history")
				.iter()
				.map(|(uri, names)| {
					let names = names
						.as_object()
						.into_iter()
						.flatten()
						.map(|(name, entry)| {
							let count =
								|key: &str| entry.get(key).and_then(Value::as_u64).unwrap_or(0);
							(
								name.clone(),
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
								},
							)
						})
						.collect();
					(uri.clone(), names)
				})
				.collect(),
		}
	}

	pub fn machine(&self, uri: &str) -> MachineState {
		self.machines.get(uri).cloned().unwrap_or_default()
	}

	/// The time a build of `name` is expected to take on each machine,
	/// given as its URI and speed factor. A machine's own durations come
	/// first; without them, those of other machines are scaled by their
	/// speeds. When no machine has built `name`, the estimate is the
	/// inverse of the speed, as for CppNix's choice. The second value says
	/// whether the estimates are in seconds.
	pub fn estimates(&self, machines: &[(String, f32)], name: &str) -> (Vec<f64>, bool) {
		let speed = |speed: f32| f64::from(if speed > 0.0 { speed } else { 1.0 });
		let work: Vec<f64> = machines
			.iter()
			.filter_map(|(uri, factor)| {
				let mean = self.history.get(uri)?.get(name)?.mean()?;
				Some(mean * speed(*factor))
			})
			.collect();
		if work.is_empty() {
			return (
				machines
					.iter()
					.map(|(_, factor)| 1.0 / speed(*factor))
					.collect(),
				false,
			);
		}
		let work = work.iter().sum::<f64>() / work.len() as f64;
		let estimates = machines
			.iter()
			.map(|(uri, factor)| {
				self.history
					.get(uri)
					.and_then(|names| names.get(name))
					.and_then(Builds::mean)
					.unwrap_or(work / speed(*factor))
			})
			.collect();
		(estimates, true)
	}
}

/// Change the pool's file, creating it with the static policy.
fn change(state_dir: &Path, edit: impl FnOnce(&mut Map<String, Value>)) -> std::io::Result<()> {
	update_json(&path(state_dir), |value| {
		if !value.is_object() {
			*value = json!({ "version": 1, "policy": "static", "machines": {}, "history": {} });
		}
		edit(value.as_object_mut().unwrap());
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
pub fn set_policy(state_dir: &Path, policy: Policy) -> std::io::Result<()> {
	change(state_dir, |pool| {
		pool.insert("policy".into(), policy.name().into());
	})
}

/// Drain the machine `uri`, or put it back to work.
pub fn set_drained(state_dir: &Path, uri: &str, drained: bool) -> std::io::Result<()> {
	change(state_dir, |pool| {
		let machine = entry(entry(pool, "machines"), uri);
		machine.insert("drained".into(), drained.into());
		if drained {
			machine.insert("drainedAt".into(), now().into());
		} else {
			machine.remove("drainedAt");
		}
	})
}

/// Record a connection to `uri`: its latency, or why it failed. Only an
/// existing pool records anything.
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
				machine.insert("failures".into(), (failures + 1).into());
				machine.insert("error".into(), error.into());
			}
		}
	});
}

/// Record a build of the derivation `name` on `uri` that took `seconds`.
pub fn record_build(state_dir: &Path, uri: &str, name: &str, seconds: f64, succeeded: bool) {
	if !path(state_dir).exists() {
		return;
	}
	let _ = change(state_dir, |pool| {
		let builds = entry(entry(entry(pool, "history"), uri), name);
		let key = if succeeded { "succeeded" } else { "failed" };
		let count = builds.get(key).and_then(Value::as_u64).unwrap_or(0);
		builds.insert(key.into(), (count + 1).into());
		if succeeded {
			let mut seconds_list: Vec<Value> = builds
				.get("seconds")
				.and_then(Value::as_array)
				.cloned()
				.unwrap_or_default();
			seconds_list.push(((seconds * 1000.0).round() / 1000.0).into());
			while seconds_list.len() > KEPT {
				seconds_list.remove(0);
			}
			builds.insert("seconds".into(), seconds_list.into());
		}
		builds.insert("updated".into(), now().into());
	});
}

/// The slots of `uri` whose lock in `current_load` a running build holds.
/// The locks are found in `/proc/locks`, so that looking takes none.
pub fn busy_slots(current_load: &Path, uri: &str, slots: u32) -> Option<u32> {
	use std::os::unix::fs::MetadataExt;
	let locks = std::fs::read_to_string("/proc/locks").ok()?;
	let held: Vec<&str> = locks
		.lines()
		.filter(|line| line.contains("FLOCK"))
		.filter_map(|line| line.split_whitespace().nth(5))
		.collect();
	let escaped = uri.replace('/', "_");
	let mut busy = 0;
	for slot in 0..slots {
		let Ok(meta) = std::fs::metadata(current_load.join(format!("{escaped}-{slot}"))) else {
			continue;
		};
		let dev = meta.dev();
		let id = format!(
			"{:02x}:{:02x}:{}",
			libc::major(dev),
			libc::minor(dev),
			meta.ino()
		);
		if held.contains(&id.as_str()) {
			busy += 1;
		}
	}
	Some(busy)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn estimates_prefer_measured_durations() {
		let dir = tempfile::tempdir().unwrap();
		set_policy(dir.path(), Policy::Cost).unwrap();
		let machines = vec![("a".to_owned(), 1.0), ("b".to_owned(), 2.0)];
		let pool = Pool::load(dir.path()).unwrap();
		// Nothing measured: by speed.
		assert_eq!(pool.estimates(&machines, "x"), (vec![1.0, 0.5], false));
		record_build(dir.path(), "a", "x", 10.0, true);
		record_build(dir.path(), "a", "x", 20.0, false);
		let pool = Pool::load(dir.path()).unwrap();
		assert_eq!(pool.policy, Policy::Cost);
		// `b` is estimated from `a`'s time and the speeds.
		assert_eq!(pool.estimates(&machines, "x"), (vec![10.0, 5.0], true));
		record_build(dir.path(), "b", "x", 8.0, true);
		let pool = Pool::load(dir.path()).unwrap();
		assert_eq!(pool.estimates(&machines, "x"), (vec![10.0, 8.0], true));
		assert_eq!(pool.history["a"]["x"].failed, 1);
	}

	#[test]
	fn unreachable_machines_wait_longer_each_time() {
		let dir = tempfile::tempdir().unwrap();
		// No pool, nothing recorded.
		record_connection(dir.path(), "a", Err("refused"));
		assert!(Pool::load(dir.path()).is_none());
		set_drained(dir.path(), "b", true).unwrap();
		record_connection(dir.path(), "a", Err("refused"));
		let state = Pool::load(dir.path()).unwrap().machine("a");
		let checked = state.checked_at.unwrap();
		assert_eq!(state.backoff(checked), Some(30));
		record_connection(dir.path(), "a", Err("refused"));
		let state = Pool::load(dir.path()).unwrap().machine("a");
		assert_eq!(state.failures, 2);
		assert_eq!(state.backoff(state.checked_at.unwrap()), Some(60));
		record_connection(dir.path(), "a", Ok(Duration::from_millis(5)));
		let pool = Pool::load(dir.path()).unwrap();
		assert_eq!(pool.machine("a").backoff(now()), None);
		assert!(pool.machine("b").drained);
	}
}
