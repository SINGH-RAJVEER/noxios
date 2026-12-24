//! The builds that wait for a machine of the builder pool, in the store's
//! `noxi/builder-waits.json`: for room below the machine's memory limit, or,
//! under the `cost` policy, for a busy machine that is expected to finish
//! them sooner than a free one.
//!
//! A hook answers a request that has to wait and is asked again some seconds
//! later, so the wait itself has no process that sleeps. Each hook that noted
//! a wait keeps a file in `noxi/builder-waiters` locked, and a wait counts
//! only while its hook lives: one that was interrupted or killed is gone at
//! once. The hook that is asked accepts a build at some time and ends with
//! it, while the waits it noted go on with the worker's next hook, so it
//! leaves them for the time until that one is asked.
//!
//! Everything here happens while `current-load/main-lock` is held, which is
//! the only lock the files need.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use noxi_build::state_file::{self, noxi_dir};
use noxi_store::lock::{LockType, lock_file, open_lock_file};
use serde_json::{Map, Value, json};

/// One waiting build.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Wait {
	/// Its place among the waiting builds.
	order: u64,
	/// The machine it waits for. `None` in a file of an older version.
	pub machine: Option<String>,
	/// Seconds since 1970 since when it waits for a machine that is faster
	/// than a free one.
	pub since: Option<u64>,
	/// Since when it waits for room below the machine's memory limit.
	pub room_since: Option<u64>,
	/// The machine keeps room for it, and a message said so.
	pub announced: bool,
	/// The seconds it is expected to take there, if that is known, and the
	/// memory it is counted with.
	pub seconds: Option<f64>,
	pub memory: u64,
	/// When it was last offered, and for how many seconds without another
	/// offer it still counts.
	last: u64,
	gap: u64,
	/// The file of the hook that noted it.
	owner: Option<String>,
}

impl Wait {
	fn from_json(value: &Value, gap: u64) -> Option<Self> {
		let number = |key: &str| value.get(key).and_then(Value::as_u64);
		let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
		Some(Self {
			order: number("order").unwrap_or(0),
			machine: text("machine"),
			since: number("since"),
			room_since: number("roomSince"),
			announced: value.get("announced").and_then(Value::as_bool) == Some(true),
			seconds: value.get("seconds").and_then(Value::as_f64),
			memory: number("memoryBytes").unwrap_or(0),
			last: number("last")?,
			gap: number("gap").unwrap_or(gap),
			owner: text("owner"),
		})
	}

	fn to_json(&self) -> Value {
		let mut value = json!({
			"order": self.order,
			"machine": self.machine,
			"announced": self.announced,
			"seconds": self.seconds,
			"memoryBytes": self.memory,
			"last": self.last,
			"gap": self.gap,
			"owner": self.owner,
		});
		// Older versions take a missing `since` for a wait that begins.
		for (key, since) in [("since", self.since), ("roomSince", self.room_since)] {
			if let Some(since) = since {
				value[key] = since.into();
			}
		}
		value
	}
}

fn owners(state_dir: &Path) -> PathBuf {
	noxi_dir(state_dir).join("builder-waiters")
}

/// The mark of a hook that lives, for the waits it noted.
#[derive(Debug)]
pub struct Owner {
	name: String,
	path: PathBuf,
	file: File,
	handed_over: bool,
}

impl Owner {
	fn new(state_dir: &Path) -> Option<Self> {
		let directory = owners(state_dir);
		state_file::create_dir(&directory).ok()?;
		// A process of another PID namespace may have the same number.
		for number in 0..64 {
			let name = format!("{}-{number}", std::process::id());
			let path = directory.join(&name);
			let file = open_lock_file(&path, true).ok()??;
			if lock_file(&file, LockType::Write, false).ok()? {
				file.set_len(0).ok()?;
				return Some(Self {
					name,
					path,
					file,
					handed_over: false,
				});
			}
		}
		None
	}

	/// This hook ends because its build did. The waits it noted go on for
	/// `seconds` without it.
	pub fn hand_over(mut self, seconds: u64) {
		let until = crate::builder_pool::now().saturating_add(seconds);
		self.handed_over = self.file.write_all(until.to_string().as_bytes()).is_ok();
	}
}

impl Drop for Owner {
	fn drop(&mut self) {
		if !self.handed_over {
			let _ = fs::remove_file(&self.path);
		}
	}
}

/// The hooks that live or handed their waits over a moment ago. The files of
/// others are removed.
fn living(state_dir: &Path, now: u64) -> BTreeSet<String> {
	let mut living = BTreeSet::new();
	for entry in fs::read_dir(owners(state_dir))
		.into_iter()
		.flatten()
		.flatten()
	{
		let Ok(name) = entry.file_name().into_string() else {
			continue;
		};
		let Ok(Some(mut file)) = open_lock_file(&entry.path(), false) else {
			continue;
		};
		let mut until = String::new();
		let alive = match lock_file(&file, LockType::Write, false) {
			Ok(free) => {
				!free
					|| file.read_to_string(&mut until).is_ok()
						&& until.parse().is_ok_and(|until: u64| now <= until)
			}
			Err(_) => false,
		};
		if alive {
			living.insert(name);
		} else {
			let _ = fs::remove_file(entry.path());
		}
	}
	living
}

/// The builds that wait now.
#[derive(Debug)]
pub struct Waits {
	path: PathBuf,
	state_dir: PathBuf,
	now: u64,
	gap: u64,
	builds: BTreeMap<String, Wait>,
	/// As they are in the file.
	stored: BTreeMap<String, Wait>,
}

impl Waits {
	/// Read the waits. `gap` is how long one that is noted here counts
	/// without being offered again.
	pub fn load(state_dir: &Path, now: u64, gap: u64) -> Self {
		let path = noxi_dir(state_dir).join("builder-waits.json");
		// A damaged file holds no wait: they are noted again.
		let stored: BTreeMap<String, Wait> = state_file::read(&path)
			.ok()
			.flatten()
			.as_ref()
			.and_then(Value::as_object)
			.into_iter()
			.flatten()
			.filter_map(|(drv, wait)| Some((drv.clone(), Wait::from_json(wait, gap)?)))
			.collect();
		let living = living(state_dir, now);
		let mut builds = stored.clone();
		builds.retain(|_, wait| {
			// The clock may have been set back since.
			wait.last <= now
				&& now - wait.last <= wait.gap
				&& wait
					.owner
					.as_ref()
					.is_none_or(|owner| living.contains(owner))
		});
		Self {
			path,
			state_dir: state_dir.to_owned(),
			now,
			gap,
			builds,
			stored,
		}
	}

	/// Take the wait of `drv` out: it is asked for now.
	pub fn take(&mut self, drv: &str) -> Option<Wait> {
		self.builds.remove(drv)
	}

	/// Note that `drv` waits, in the place it had if it waited before.
	/// `owner` is this hook's mark, made when it is first needed.
	pub fn note(&mut self, drv: &str, mut wait: Wait, owner: &mut Option<Owner>) -> bool {
		if owner.is_none() {
			*owner = Owner::new(&self.state_dir);
		}
		let Some(owner) = owner else {
			return false;
		};
		if wait.order == 0 {
			let last = self.builds.values().map(|wait| wait.order).max();
			wait.order = last.unwrap_or(0).saturating_add(1);
		}
		wait.owner = Some(owner.name.clone());
		wait.last = self.now;
		wait.gap = self.gap;
		self.builds.insert(drv.to_owned(), wait);
		self.save()
	}

	/// Write what changed. `false` if that failed.
	pub fn save(&self) -> bool {
		if self.builds == self.stored {
			return true;
		}
		let waits: Map<String, Value> = self
			.builds
			.iter()
			.map(|(drv, wait)| (drv.clone(), wait.to_json()))
			.collect();
		state_file::create_dir(&noxi_dir(&self.state_dir)).is_ok()
			&& state_file::replace(&self.path, &Value::Object(waits), false).is_ok()
	}

	/// The build for which the machine `uri` keeps room: the one that has
	/// waited longest for room there, for `pass_for` seconds at least.
	pub fn kept_for(&self, uri: &str, pass_for: u64) -> Option<&str> {
		self.longest(uri, pass_for).map(|(.., drv)| drv)
	}

	fn longest(&self, uri: &str, pass_for: u64) -> Option<(u64, u64, &str)> {
		self.builds
			.iter()
			.filter(|(_, wait)| wait.machine.as_deref() == Some(uri))
			.filter_map(|(drv, wait)| Some((wait.room_since?, wait.order, drv.as_str())))
			.filter(|(since, ..)| self.now.saturating_sub(*since) >= pass_for)
			.min()
	}

	/// The memory of the build `uri` keeps room for, if that has waited longer
	/// than `mine`, which was taken out.
	pub fn kept_for_another(&self, uri: &str, mine: Option<&Wait>, pass_for: u64) -> Option<u64> {
		let mine = mine
			.filter(|mine| mine.machine.as_deref() == Some(uri))
			.and_then(|mine| Some((mine.room_since?, mine.order)));
		self.longest(uri, pass_for)
			.filter(|(since, order, _)| mine.is_none_or(|mine| (*since, *order) < mine))
			.map(|(.., drv)| self.builds[drv].memory)
	}

	/// The seconds and the memory of the builds that wait for `uri` and are
	/// served before `mine`, in their order. A build that takes an unknown
	/// time never ends as far as is known.
	pub fn before(&self, uri: &str, mine: Option<&Wait>, pass_for: u64) -> Vec<(f64, u64)> {
		let kept_for = self.kept_for(uri, pass_for);
		let mut builds: Vec<(bool, u64, &Wait)> = self
			.builds
			.iter()
			.filter(|(_, wait)| wait.machine.as_deref() == Some(uri))
			.map(|(drv, wait)| (kept_for != Some(drv), wait.order, wait))
			.filter(|(later, order, _)| !later || mine.is_none_or(|mine| *order < mine.order))
			.collect();
		builds.sort_by_key(|(later, order, _)| (*later, *order));
		builds
			.into_iter()
			.map(|(.., wait)| (wait.seconds.unwrap_or(f64::INFINITY), wait.memory))
			.collect()
	}
}

/// When a build that needs `need` can start on a machine with `slots`, whose
/// builds together may need `limit`: the seconds from now, if the `running`
/// builds and those `before` it in the queue, given as the seconds each still
/// takes and its memory, end as expected. `None` if that cannot be told.
pub fn start(
	slots: usize,
	limit: Option<u64>,
	running: &[(f64, u64)],
	before: &[(f64, u64)],
	need: u64,
) -> Option<f64> {
	if slots == 0 {
		return None;
	}
	let mut running = running.to_vec();
	let mut now = 0.0;
	for (seconds, memory) in before.iter().copied().chain([(0.0, need)]) {
		loop {
			let used = running
				.iter()
				.fold(memory, |sum, (_, memory)| sum.saturating_add(*memory));
			// A build that needs more than the limit gets the idle machine.
			if running.is_empty()
				|| running.len() < slots && limit.is_none_or(|limit| used <= limit)
			{
				break;
			}
			let next = running
				.iter()
				.enumerate()
				.min_by(|(_, a), (_, b)| a.0.total_cmp(&b.0))
				.map(|(at, _)| at)?;
			let (end, _) = running.swap_remove(next);
			if !end.is_finite() {
				return None;
			}
			now = f64::max(now, end);
		}
		running.push((now + seconds, memory));
	}
	Some(now)
}

#[cfg(test)]
mod tests {
	use super::*;

	const A: &str = "ssh://a";

	fn wait(since: Option<u64>, room_since: Option<u64>) -> Wait {
		Wait {
			machine: Some(A.to_owned()),
			since,
			room_since,
			seconds: Some(4.0),
			memory: 100,
			..Wait::default()
		}
	}

	#[test]
	fn waits_last_as_long_as_their_hook() {
		let dir = tempfile::tempdir().unwrap();
		let load = |now| Waits::load(dir.path(), now, 60);
		let mut owner = None;
		assert!(load(1000).note("x", wait(Some(1000), None), &mut owner));
		assert!(load(1005).note("y", wait(None, Some(1005)), &mut owner));
		// The later one is behind the earlier one, which keeps its place.
		let mut waits = load(1010);
		assert_eq!(waits.before(A, None, 60), [(4.0, 100), (4.0, 100)]);
		let x = waits.take("x").unwrap();
		assert_eq!(x.since, Some(1000));
		assert_eq!(waits.before(A, Some(&x), 60), []);
		assert!(waits.note("x", x, &mut owner));
		let mut waits = load(1010);
		let y = waits.take("y").unwrap();
		assert_eq!(waits.before(A, Some(&y), 60).len(), 1);
		// Not offered for too long.
		assert_eq!(load(1068).before(A, None, 60).len(), 1);
		// A hook that ends with its build leaves its waits for a while.
		let until = crate::builder_pool::now() + 20;
		let shift = |now: u64| {
			let mut waits = load(1010);
			for wait in waits.builds.values_mut() {
				wait.last = now;
			}
			assert!(waits.save());
		};
		shift(until);
		owner.take().unwrap().hand_over(20);
		assert_eq!(load(until - 1).before(A, None, 60).len(), 0);
		assert_eq!(load(until).before(A, None, 60).len(), 2);
		// One that is gone leaves none.
		assert_eq!(load(until + 30).before(A, None, 60).len(), 0);
		assert_eq!(fs::read_dir(owners(dir.path())).unwrap().count(), 0);
		assert!(load(1000).note("x", wait(Some(1000), None), &mut owner));
		drop(owner);
		assert_eq!(load(1001).take("x"), None);
	}

	#[test]
	fn files_of_older_versions_are_read() {
		let dir = tempfile::tempdir().unwrap();
		fs::create_dir_all(noxi_dir(dir.path())).unwrap();
		let path = noxi_dir(dir.path()).join("builder-waits.json");
		fs::write(&path, r#"{"x": {"since": 900, "last": 990}}"#).unwrap();
		assert_eq!(
			Waits::load(dir.path(), 1000, 60).take("x").unwrap().since,
			Some(900)
		);
		assert_eq!(Waits::load(dir.path(), 1100, 60).take("x"), None);
		fs::write(&path, "{").unwrap();
		assert_eq!(Waits::load(dir.path(), 1000, 60).take("x"), None);
	}

	#[test]
	fn a_machine_is_kept_for_the_build_that_waited_longest() {
		let dir = tempfile::tempdir().unwrap();
		let mut owner = None;
		for (drv, since) in [("late", 1010), ("early", 1000)] {
			let mut waits = Waits::load(dir.path(), 1010, 600);
			assert!(waits.note(drv, wait(None, Some(since)), &mut owner));
		}
		let kept = |now, uri: &str| {
			let waits = Waits::load(dir.path(), now, 600);
			waits.kept_for(uri, 60).map(str::to_owned)
		};
		assert_eq!(kept(1059, A), None);
		assert_eq!(kept(1060, A).as_deref(), Some("early"));
		assert_eq!(kept(1080, A).as_deref(), Some("early"));
		let mut waits = Waits::load(dir.path(), 1080, 600);
		assert_eq!(waits.kept_for_another(A, None, 60), Some(100));
		let late = waits.take("late");
		assert_eq!(waits.kept_for_another(A, late.as_ref(), 60), Some(100));
		let early = waits.take("early");
		assert!(waits.note("late", late.unwrap(), &mut owner));
		assert_eq!(waits.kept_for_another(A, early.as_ref(), 60), None);
		assert!(waits.note("early", early.unwrap(), &mut owner));
		assert_eq!(kept(1080, "ssh://b"), None);
		// A killed waiter does not keep it.
		drop(owner);
		assert_eq!(kept(1080, A), None);
	}

	#[test]
	fn waiting_builds_count_in_the_forecast() {
		// One slot, 5 s left, then builds of 4 s one after the other.
		let queue = [(4.0, 0); 3];
		let slot = [(5.0, 0)];
		assert_eq!(start(1, None, &slot, &[], 0), Some(5.0));
		assert_eq!(start(1, None, &slot, &queue, 0), Some(17.0));
		assert_eq!(start(2, None, &slot, &queue, 0), Some(8.0));
		// Nothing is known of when it ends, unless another slot is free.
		let unknown = [(f64::INFINITY, 0)];
		assert_eq!(start(1, None, &unknown, &[], 0), None);
		assert_eq!(start(2, None, &unknown, &[], 0), Some(0.0));
		assert_eq!(start(1, None, &slot, &unknown, 0), None);
		// The memory limit decides, also before the slots do.
		let running = [(3.0, 50), (6.0, 50)];
		assert_eq!(start(4, Some(100), &running, &[], 40), Some(3.0));
		assert_eq!(start(4, Some(100), &running, &[], 60), Some(6.0));
		assert_eq!(start(4, Some(100), &running, &[], 200), Some(6.0));
	}
}
