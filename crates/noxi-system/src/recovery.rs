//! What an activation left behind, and how to complete or undo it.
//!
//! Activation is not atomic. The program can fail half-way, be killed with
//! the terminal it ran on, or succeed and still leave a service running its
//! old version. Before anything changes, [`Watch::begin`] writes to the
//! snapshot journal's directory what is about to happen: both systems, the
//! previous generation, the state of every unit and what
//! [`units::compare`] says activation does to it. [`Watch::finish`] then
//! compares the units with that. When it never runs, the record is what
//! `noxi system recover` starts from.
//!
//! Running the activation program again is not enough to recover. It
//! compares `/etc/systemd/system` with the new system, and once `/etc` is
//! the new system's it finds nothing to do, although a unit it did not get
//! to is still in its old state. A retry therefore also starts, restarts or
//! stops the units that are still wrong afterwards.
//!
//! Two rules hold for every way through this module:
//!
//! - Only one activation goes on at a time, from the backup before it to the
//!   last look at the units ([`alone`]). A second one is refused before it
//!   touches anything, also when only the program of the first still runs.
//! - "Complete", and exit status 0, mean that the wanted system is the active
//!   one and selected in the profile, that its units were looked at now and
//!   are right, and that no work on data is open ([`judge`]). What is not
//!   known is not complete, and neither is what looks as it did when the
//!   program failed.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant, SystemTime};

use noxi_events::{Diagnostic, Tone, codes};
use noxi_store::lock::{LockType, lock_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::activation;
use crate::boot_space;
use crate::data;
use crate::data_restore::{Leftover, Restoration, unwritten};
use crate::pause;
use crate::progress::{Console, Format};
use crate::rebuild::{self, RebuildOptions, RollbackRequest};
use crate::snapshot::{Action, CURRENT_SYSTEM, Observed, Outcome, Phase, SnapshotStore, Status};
use crate::units::{self, ActiveUnit, ActiveUnits, FRAGMENTS, Tree};

pub const USAGE: &str = "usage: noxi system recover [--retry | --previous] [--dry-run] [--keep-data | --restore-data] [--profile-name NAME | --profile PATH] [--json] [--events]";

const RECORD: &str = "activation.json";
const VERSION: u32 = 1;
const LOCK: &str = "activation.lock";
/// How long units may take to settle after the activation program is done.
const SETTLE: Duration = Duration::from_secs(5);
/// How long a unit that systemd had to start again has to run before it
/// counts as running.
const STEADY: Duration = Duration::from_millis(1500);
/// How long another noxi may still be about to finish.
const PATIENCE: Duration = Duration::from_secs(1);

// Units.

/// The state of a unit, as `systemctl show` has it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Unit {
	/// `active`, `inactive`, `failed`, `activating` and so on.
	pub state: String,
	/// `running`, `exited`, `auto-restart` and so on.
	pub sub: String,
	pub result: String,
	/// `Type=` of a service.
	pub kind: String,
	pub fragment: String,
	/// Different each time the unit is started.
	pub invocation: String,
	/// The unit file exists.
	pub loaded: bool,
	/// A condition kept it from starting.
	pub skipped: bool,
	/// A socket, timer or path starts it when it is needed.
	pub triggered: bool,
	/// Another unit, such as a target, wants it to run.
	pub wanted: bool,
	/// How often systemd started it again by itself, since it was started.
	pub restarts: u64,
	/// How its main process ended, as a number that is 0 for a success.
	/// `reset-failed` clears the result, and not this.
	pub status: u64,
	pub masked: bool,
	/// Every name it has, its own among them.
	#[serde(skip)]
	pub names: Vec<String>,
	/// The units that are stopped along with it.
	#[serde(skip)]
	pub dependents: Vec<String>,
	/// The sockets, timers and paths that start it.
	#[serde(skip)]
	pub triggers: Vec<String>,
	/// When it was started last.
	#[serde(skip)]
	pub began: Option<SystemTime>,
}

impl Unit {
	pub(crate) fn is_active(&self) -> bool {
		!matches!(self.state.as_str(), "" | "inactive" | "failed")
	}

	/// It failed, or it did and has not been started again yet: such a unit
	/// is `activating`, and does not run.
	pub(crate) fn is_failed(&self) -> bool {
		self.state == "failed"
			|| self.is_waiting() && (self.result != "success" || self.status != 0)
	}

	/// It ended, and systemd starts it again after `RestartSec=`.
	fn is_waiting(&self) -> bool {
		self.sub.starts_with("auto-restart")
	}

	fn is_changing(&self) -> bool {
		matches!(
			self.state.as_str(),
			"activating" | "deactivating" | "reloading" | "refreshing"
		) && !self.is_waiting()
	}
}

pub(crate) type Units = BTreeMap<String, Unit>;

/// What systemd lists the units under that it stops along with one.
const DEPENDENTS: [&str; 5] = [
	"RequiredBy",
	"RequisiteOf",
	"BoundBy",
	"ConsistsOf",
	"PropagatesStopTo",
];

const PROPERTIES: &str = "Id,Names,LoadState,ActiveState,SubState,Result,Type,FragmentPath,Following,InvocationID,NRestarts,ExecMainStatus,ConditionResult,ConditionTimestampMonotonic,TriggeredBy,WantedBy,RequiredBy,UpheldBy,RequisiteOf,BoundBy,ConsistsOf,PropagatesStopTo,InactiveExitTimestamp";

/// Ask `program` for every loaded unit, and for `names`, which need not be.
/// The answer has each unit by its own name, which need not be the one it was
/// asked for; [`crate::pause::resolve`] finds that out.
pub(crate) fn show(program: &OsString, names: &[&String]) -> Result<Units, String> {
	let output = Command::new(program)
		.args([
			"show",
			"--no-pager",
			"--timestamp=us+utc",
			"-p",
			PROPERTIES,
			"--",
			"*",
		])
		.args(names)
		.env("LC_ALL", "C")
		.output()
		.map_err(|e| format!("cannot run {}: {e}", program.display()))?;
	if !output.status.success() {
		return Err(format!(
			"{} {}: {}",
			program.display(),
			output.status,
			String::from_utf8_lossy(&output.stderr).trim()
		));
	}
	Ok(parse_show(&String::from_utf8_lossy(&output.stdout)))
}

/// A time as `--timestamp=us+utc` has it: `Mon 2026-12-28 10:00:15.123456 UTC`.
fn moment(text: &str) -> Option<SystemTime> {
	let mut words = text.split(' ').skip(1);
	let (day, time) = (words.next()?, words.next()?);
	let (seconds, micros) = time.split_once('.')?;
	crate::snapshot::parse_rfc3339(&format!("{day}T{seconds}Z"))?
		.checked_add(Duration::from_micros(micros.parse().ok()?))
}

fn parse_show(text: &str) -> Units {
	let mut found = Units::new();
	for block in text.split("\n\n") {
		let get = |key: &str| {
			block
				.lines()
				.find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
				.unwrap_or_default()
				.to_owned()
		};
		let id = get("Id");
		if id.is_empty() || !get("Following").is_empty() {
			continue;
		}
		let words =
			|key: &str| -> Vec<String> { get(key).split_whitespace().map(str::to_owned).collect() };
		found.insert(
			id,
			Unit {
				state: get("ActiveState"),
				sub: get("SubState"),
				result: get("Result"),
				kind: get("Type"),
				fragment: get("FragmentPath"),
				invocation: get("InvocationID"),
				loaded: get("LoadState") != "not-found",
				masked: get("LoadState") == "masked",
				restarts: get("NRestarts").parse().unwrap_or(0),
				status: get("ExecMainStatus").parse().unwrap_or(0),
				names: words("Names"),
				dependents: DEPENDENTS.iter().flat_map(|key| words(key)).collect(),
				skipped: get("ConditionResult") == "no"
					&& !matches!(get("ConditionTimestampMonotonic").as_str(), "" | "0"),
				triggered: !get("TriggeredBy").is_empty(),
				triggers: words("TriggeredBy"),
				began: moment(&get("InactiveExitTimestamp")),
				wanted: ["WantedBy", "RequiredBy", "UpheldBy"]
					.iter()
					.any(|key| !get(key).is_empty()),
			},
		);
	}
	found
}

/// How a unit differs from what the system wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fault {
	/// It failed since the activation began.
	Failed,
	/// It changed and was not restarted.
	Old,
	/// It should have been stopped.
	Running,
	/// It should run.
	Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
	pub unit: String,
	pub fault: Fault,
	/// What systemd says, such as `failed (exit-code)`.
	pub state: String,
}

/// The units after an activation, compared with what it was to do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Services {
	/// Why nothing is known about them.
	#[serde(default)]
	pub unknown: Option<String>,
	#[serde(default)]
	pub problems: Vec<Problem>,
	/// Units that had already failed.
	#[serde(default)]
	pub failed_before: Vec<String>,
	/// Units that were still changing.
	#[serde(default)]
	pub changing: Vec<String>,
	/// Units that were to be reloaded, which leaves no trace.
	#[serde(default)]
	pub unconfirmed: Vec<String>,
	/// Units that are still starting or stopping and decide whether the
	/// activation is complete. Only `noxi system recover` looks for them.
	#[serde(skip)]
	pub pending: Vec<String>,
}

impl Services {
	fn unknown(reason: impl Into<String>) -> Self {
		Services {
			unknown: Some(reason.into()),
			..Default::default()
		}
	}

	pub fn json(&self) -> Value {
		json!({
			"status": if self.unknown.is_some() {
				"unknown"
			} else if self.problems.is_empty() {
				"as-wanted"
			} else {
				"differ"
			},
			"reason": self.unknown,
			"problems": self.problems,
			"failed_before": self.failed_before,
			"changing": self.changing,
			"reload_unconfirmed": self.unconfirmed,
		})
	}

	/// What is wrong, one line for each unit; none when nothing is.
	pub fn lines(&self) -> Vec<String> {
		let mut lines: Vec<String> = self
			.problems
			.iter()
			.map(|problem| {
				let text = match problem.fault {
					Fault::Failed => "failed since the activation began",
					Fault::Old => "changed, but still runs as it did before",
					Fault::Running => "still runs, although the system does not want it",
					Fault::Stopped => "does not run, although the system wants it",
				};
				format!("{}: {text}, {}", problem.unit, problem.state)
			})
			.collect();
		if !self.failed_before.is_empty() {
			lines.push(format!(
				"failed before the activation already: {}",
				self.failed_before.join(", ")
			));
		}
		if !self.changing.is_empty() {
			lines.push(format!("still changing: {}", self.changing.join(", ")));
		}
		lines
	}
}

pub(crate) fn describe(unit: &Unit) -> String {
	match (unit.sub.as_str(), unit.result.as_str()) {
		("", _) => unit.state.clone(),
		(sub, "" | "success") if sub == unit.state => unit.state.clone(),
		(sub, "" | "success") => format!("{} ({sub})", unit.state),
		(_, result) => format!("{} ({result})", unit.state),
	}
}

/// What an activation was to do to the units, and how they were before.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Baseline {
	/// Why the units are not known.
	#[serde(default)]
	unknown: Option<String>,
	/// The system whose units these are.
	#[serde(default)]
	from: Option<PathBuf>,
	/// The units that are still those of an earlier system, because an
	/// activation since then did not get to them.
	#[serde(default)]
	older: BTreeMap<String, PathBuf>,
	#[serde(default)]
	before: Units,
	/// What happens to each unit, in the words of [`units::Action`].
	#[serde(default)]
	expected: BTreeMap<String, String>,
	/// This is about the units of a later boot.
	#[serde(skip)]
	booted: bool,
}

impl Baseline {
	/// Compare the units with what was to become of them.
	fn assess(&self, now: &Units, ended: &Ended<'_>, looping: &BTreeSet<String>) -> Services {
		let complete = ended.complete;
		// A unit the program named has failed now, whatever it did before.
		let named = |unit: &String| ended.named.contains(unit);
		let mut services = Services::default();
		let mut problem = |unit: &String, fault: Fault, is: &Unit| {
			let mut state = describe(is);
			if looping.contains(unit) {
				state.push_str(", started again and again");
			}
			services.problems.push(Problem {
				unit: unit.clone(),
				fault,
				state,
			});
		};
		let nothing = Unit::default();
		for (name, is) in now {
			let was = self.before.get(name).unwrap_or(&nothing);
			let same = !is.invocation.is_empty() && is.invocation == was.invocation;
			// It may be right for a unit not to run: it did its work, a
			// condition was not met, or something starts it when needed.
			let ran =
				!same && !is.invocation.is_empty() || complete && is.kind == "oneshot" && !same;
			let excused = is.skipped || is.triggered || ran && is.result == "success";
			if is.is_failed() || looping.contains(name) {
				if !was.is_failed() || named(name) {
					problem(name, Fault::Failed, is);
				}
				continue;
			}
			if is.is_active() && !is.loaded && !was.is_active() {
				// It was started for a system that is not wanted any more.
				problem(name, Fault::Running, is);
				continue;
			}
			match self.expected.get(name).map(String::as_str) {
				Some("stop") if is.is_active() && same => problem(name, Fault::Running, is),
				Some("restart") if is.is_active() && same => problem(name, Fault::Old, is),
				Some("restart" | "start" | "reload") if !is.is_active() && !excused => {
					problem(name, Fault::Stopped, is);
				}
				// The program stopped it, and did not get to starting it.
				None if !complete
					&& was.state == "active"
					&& was.wanted
					&& is.loaded
					&& !is.is_active()
					&& !excused =>
				{
					problem(name, Fault::Stopped, is);
				}
				_ => {}
			}
		}
		for (name, is) in now {
			// A unit that something starts when it is needed is not waited
			// for: it can be at its work.
			if ended.recovers
				&& is.is_changing()
				&& (named(name)
					|| !is.triggered
						&& (self.expected.contains_key(name) || self.booted && is.wanted))
			{
				services.pending.push(name.clone());
			}
			if self.before.get(name).is_some_and(Unit::is_failed)
				&& (is.is_failed() || looping.contains(name))
				&& !named(name)
			{
				services.failed_before.push(name.clone());
			}
			if let Some(action) = self.expected.get(name) {
				if is.is_changing() {
					services.changing.push(name.clone());
				}
				if action == "reload" && is.is_active() {
					services.unconfirmed.push(name.clone());
				}
			}
		}
		services
	}

	/// The units that ran before and have been stopped since, and not
	/// started again.
	fn stopped(&self, now: &Units) -> Vec<String> {
		self.before
			.iter()
			.filter(|(name, was)| {
				was.state == "active"
					&& was.wanted
					&& now
						.get(*name)
						.is_some_and(|is| !is.is_active() && is.invocation == was.invocation)
			})
			.map(|(name, _)| name.clone())
			.collect()
	}

	/// Read the units until those that matter have settled. A unit that
	/// systemd started again by itself is watched a little longer: one that
	/// fails over and over runs most of the times it is looked at.
	fn read(&self, current_system: &Path, ended: &Ended<'_>, wait: bool) -> Services {
		if let Some(reason) = &self.unknown {
			return Services::unknown(reason.clone());
		}
		let program = match units::service_manager(current_system) {
			Ok(program) => program,
			Err(reason) => return Services::unknown(reason),
		};
		let names: Vec<&String> = self.expected.keys().chain(ended.named).collect();
		let deadline = Instant::now() + SETTLE;
		let mut watched: BTreeMap<String, (u64, Instant)> = BTreeMap::new();
		let mut looping = BTreeSet::new();
		loop {
			let now = match show(&program, &names) {
				Ok(now) => now,
				Err(reason) => return Services::unknown(reason),
			};
			for (name, is) in &now {
				let before = self.before.get(name);
				if is.restarts == 0
					|| before.is_some_and(|was| {
						was.invocation == is.invocation && was.restarts == is.restarts
					}) {
					continue;
				}
				let (restarts, since) = watched
					.entry(name.clone())
					.or_insert_with(|| (is.restarts, Instant::now()));
				if is.restarts > *restarts {
					looping.insert(name.clone());
					(*restarts, *since) = (is.restarts, Instant::now());
				}
			}
			let steady = watched
				.iter()
				.all(|(name, (_, since))| looping.contains(name) || since.elapsed() >= STEADY);
			let services = self.assess(&now, ended, &looping);
			// Its failure was forgotten, and it can be about to run.
			let returning = now
				.values()
				.any(|is| is.is_failed() && is.is_waiting() && is.result == "success");
			let settled = (services.changing.is_empty() && services.pending.is_empty() || !wait)
				&& !returning;
			if settled && steady || Instant::now() >= deadline {
				return services;
			}
			std::thread::sleep(Duration::from_millis(250));
		}
	}

	/// The units after the machine was started again. What was to happen to
	/// each of them is over then; one that fails now and did not before is
	/// still wrong.
	fn after_boot(&self, current_system: &Path) -> Services {
		let fresh = Baseline {
			before: self
				.before
				.iter()
				.filter(|(_, unit)| unit.is_failed())
				.map(|(name, unit)| (name.clone(), unit.clone()))
				.collect(),
			booted: true,
			..Default::default()
		};
		fresh.read(
			current_system,
			&Ended {
				complete: true,
				named: &[],
				recovers: true,
			},
			true,
		)
	}
}

/// How the activation program ended.
struct Ended<'a> {
	/// It got through all of its steps.
	complete: bool,
	/// The units it said had failed.
	named: &'a [String],
	/// It was over before, and the question is how things are now.
	recovers: bool,
}

// The record.

/// Which process ran the activation. A process id is only that of the same
/// process while its start time and the boot are the same.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Process {
	pid: u32,
	started: Option<u64>,
	boot: Option<String>,
}

pub(crate) fn boot_id() -> Option<String> {
	fs::read_to_string("/proc/sys/kernel/random/boot_id")
		.ok()
		.map(|id| id.trim().to_owned())
}

/// When a process started, in clock ticks since the boot.
fn start_time(pid: u32) -> Option<u64> {
	let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
	// The name, in parentheses, can have spaces.
	stat.rsplit_once(')')?
		.1
		.split_whitespace()
		.nth(19)?
		.parse()
		.ok()
}

impl Process {
	fn current() -> Self {
		let pid = std::process::id();
		Process {
			pid,
			started: start_time(pid),
			boot: boot_id(),
		}
	}

	fn is_running(&self) -> bool {
		self.boot == boot_id() && self.started.is_some() && start_time(self.pid) == self.started
	}
}

/// The process that runs `program`, which outlives the one that started it.
fn runs(program: &Path) -> Option<u32> {
	let program = program.as_os_str().as_encoded_bytes();
	fs::read_dir("/proc")
		.into_iter()
		.flatten()
		.flatten()
		.find_map(|entry| {
			let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
			let arguments = fs::read(entry.path().join("cmdline")).ok()?;
			let arguments: Vec<&[u8]> = arguments.split(|byte| *byte == 0).collect();
			arguments
				.windows(2)
				.any(|pair| pair[0] == program && matches!(pair[1], b"switch" | b"test" | b"boot"))
				.then_some(pid)
		})
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
	Started,
	Succeeded,
	Failed,
}

/// The last activation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
	version: u32,
	profile: PathBuf,
	current_system: PathBuf,
	action: Action,
	program: PathBuf,
	#[serde(default)]
	install_bootloader: bool,
	/// The systems that ran before and that was activated.
	from: Option<PathBuf>,
	to: PathBuf,
	generation_before: Option<u64>,
	boot_before: Option<PathBuf>,
	started_at: String,
	process: Process,
	state: State,
	/// The code of a failure.
	#[serde(default)]
	code: Option<String>,
	/// The units the program said had failed.
	#[serde(default)]
	failed_units: Vec<String>,
	/// What is being done to the configuration, for a rollback that puts it
	/// back too.
	#[serde(default)]
	source: Option<String>,
	units: Baseline,
	#[serde(default)]
	services: Option<Services>,
}

fn load(journal: &SnapshotStore) -> Result<Option<Record>, String> {
	let path = journal.dir().join(RECORD);
	match fs::read(&path) {
		Ok(bytes) => serde_json::from_slice(&bytes)
			.map(Some)
			.map_err(|e| format!("{} is not valid: {e}", path.display())),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(e) => Err(format!("cannot read {}: {e}", path.display())),
	}
}

fn save(journal: &SnapshotStore, record: &Record) -> Result<(), String> {
	journal
		.locked(|| journal.write_json(RECORD, record))
		.and_then(|written| written)
		.map_err(|e| e.to_string())
}

impl Record {
	/// The units still are what the record is about.
	fn same_boot(&self) -> bool {
		self.process.boot == boot_id()
	}

	/// It did not run to its end, or left something wrong.
	fn is_open(&self) -> bool {
		self.state != State::Succeeded
			|| self
				.services
				.as_ref()
				.is_some_and(|services| !services.problems.is_empty())
	}
}

// One activation at a time.

/// Held for as long as an activation goes on.
pub(crate) struct Alone(#[allow(dead_code)] Option<fs::File>);

/// Make sure that no other activation goes on, and keep others from starting
/// while the result is held. It is given up with the file, also when noxi is
/// killed. The program noxi started goes on then, which the record tells.
pub(crate) fn alone(journal: Option<&SnapshotStore>) -> Result<Alone, String> {
	let default;
	let store = match journal {
		Some(journal) => journal,
		None => match SnapshotStore::default_location() {
			Ok(store) => {
				default = store;
				&default
			}
			Err(_) => return Ok(Alone(None)),
		},
	};
	let path = store.dir().join(LOCK);
	let opened = fs::create_dir_all(store.dir()).and_then(|()| {
		fs::OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(false)
			.open(&path)
	});
	let mut file = match opened {
		Ok(file) => file,
		// Without a journal nothing is to be written.
		Err(_) if journal.is_none() => return Ok(Alone(None)),
		Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
	};
	let deadline = Instant::now() + PATIENCE;
	while !lock_file(&file, LockType::Write, false)
		.map_err(|e| format!("cannot lock {}: {e}", path.display()))?
	{
		if Instant::now() >= deadline {
			return Err(format!(
				"another activation is going on{}",
				holder(&path).map_or_else(String::new, |pid| format!(", in process {pid}"))
			));
		}
		std::thread::sleep(Duration::from_millis(50));
	}
	if let Ok(Some(record)) = load(store)
		&& let Some(pid) = record.runs()
	{
		return Err(format!(
			"the activation of {} at {} is still running, as process {pid}",
			record.to.display(),
			record.started_at
		));
	}
	// Only for the message above.
	let _ = file
		.set_len(0)
		.and_then(|()| write!(file, "{}", std::process::id()));
	Ok(Alone(Some(file)))
}

/// The process that holds the lock, by its own account.
fn holder(path: &Path) -> Option<u32> {
	fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether an activation goes on that need not be the recorded one: another
/// noxi can be at the backup before it.
fn going_on(journal: &SnapshotStore) -> Option<u32> {
	let path = journal.dir().join(LOCK);
	let file = fs::File::open(&path).ok()?;
	match lock_file(&file, LockType::Read, false) {
		Ok(false) => Some(holder(&path).unwrap_or(0)),
		_ => None,
	}
}

impl Record {
	/// The process of the activation, while it has not ended.
	fn runs(&self) -> Option<u32> {
		(self.state == State::Started)
			.then(|| {
				(self.process.is_running() && self.process.pid != std::process::id())
					.then_some(self.process.pid)
					.or_else(|| runs(&self.program))
			})
			.flatten()
	}
}

// Watching an activation.

/// What is about to be activated.
pub(crate) struct Planned<'a> {
	pub profile: &'a Path,
	pub current_system: &'a Path,
	pub action: Action,
	pub to: &'a Path,
	pub program: &'a Path,
	pub install_bootloader: bool,
	pub tree: &'a Tree,
}

/// An activation that is recorded while it runs.
pub(crate) struct Watch<'a> {
	journal: Option<&'a SnapshotStore>,
	record: Record,
	/// The record this one replaced.
	replaced: Option<Record>,
	/// What the profile had before.
	selected: Option<PathBuf>,
}

impl<'a> Watch<'a> {
	/// Look at everything before anything changes: also before services are
	/// stopped for a backup, or what that stops would count as not running.
	/// The second value is what there is to say about an earlier activation.
	/// Nothing is written until [`Watch::begin`].
	pub fn prepare(
		journal: Option<&'a SnapshotStore>,
		planned: &Planned<'_>,
	) -> (Self, Option<String>) {
		let from = fs::read_link(planned.current_system).ok();
		// An unreadable record of an earlier activation stops nothing.
		let earlier = journal.and_then(|journal| load(journal).ok().flatten());
		let open = earlier.as_ref().filter(|record| {
			record.is_open()
				&& record.same_boot()
				&& record.profile == planned.profile
				&& record.current_system == planned.current_system
		});
		let units = baseline(planned, from.as_deref(), open.map(|record| &record.units));
		let notice = open.map(|record| {
			format!(
				"the activation of {} at {} {}; the units it left are checked after this one",
				record.to.display(),
				record.started_at,
				if record.state == State::Started {
					"was interrupted"
				} else {
					"was not completed"
				}
			)
		});
		let mut record = Record {
			version: VERSION,
			profile: planned.profile.to_owned(),
			current_system: planned.current_system.to_owned(),
			action: planned.action,
			program: planned.program.to_owned(),
			install_bootloader: planned.install_bootloader,
			from,
			to: planned.to.to_owned(),
			generation_before: noxi_store::profiles::find_generations(planned.profile)
				.ok()
				.and_then(|(_, current)| current),
			boot_before: rebuild::profile_target(planned.profile),
			started_at: crate::snapshot::rfc3339(SystemTime::now()),
			process: Process::current(),
			state: State::Started,
			code: None,
			failed_units: Vec::new(),
			source: None,
			units,
			services: None,
		};
		if let Some(open) = open.filter(|open| open.to == record.to) {
			// Another attempt: the way back is to before the first one.
			record.from.clone_from(&open.from);
			record.generation_before = open.generation_before;
			record.boot_before.clone_from(&open.boot_before);
		}
		let selected = rebuild::profile_target(planned.profile);
		(
			Watch {
				journal,
				record,
				replaced: earlier,
				selected,
			},
			notice,
		)
	}

	/// Record what is about to happen.
	pub fn begin(&mut self) -> Result<(), String> {
		self.record.started_at = crate::snapshot::rfc3339(SystemTime::now());
		self.save()
	}

	fn save(&self) -> Result<(), String> {
		self.journal
			.map_or(Ok(()), |journal| save(journal, &self.record))
	}

	/// noxi itself stopped units and started them again. They run what they
	/// ran before, as another invocation: without this, one that the
	/// activation forgets would look as if it had been restarted.
	pub fn restarted(&mut self) {
		let baseline = &mut self.record.units;
		if baseline.unknown.is_some() {
			return;
		}
		let Ok(program) = units::service_manager(&self.record.current_system) else {
			return;
		};
		let Ok(now) = show(&program, &[]) else {
			return;
		};
		for (name, was) in &mut baseline.before {
			if let Some(is) = now.get(name)
				&& was.is_active()
				&& is.is_active()
			{
				was.invocation.clone_from(&is.invocation);
				was.restarts = is.restarts;
			}
		}
	}

	/// Write down what happens to the configuration.
	pub fn source(&mut self, text: String) -> Result<(), String> {
		self.record.source = Some(text);
		self.save()
	}

	/// Nothing was changed after all. Once the profile has moved that is not
	/// so, whatever stopped the activation, and the record says that it
	/// failed.
	pub fn cancel(mut self) {
		if rebuild::profile_target(&self.record.profile) != self.selected {
			self.record.state = State::Failed;
			self.record.code = Some(codes::ACTIVATION_FAILED.to_owned());
			let _ = self.save();
			return;
		}
		let Some(journal) = self.journal else {
			return;
		};
		let _ = match &self.replaced {
			Some(record) => save(journal, record),
			None => fs::remove_file(journal.dir().join(RECORD)).map_err(|e| e.to_string()),
		};
	}

	/// Compare the units with what was to happen, and record it. `code` is
	/// that of a failure, and `failed` has the units the program said had
	/// failed.
	pub fn finish(mut self, code: Option<&str>, failed: &[String]) -> Result<Services, String> {
		let failed: Vec<String> = failed
			.iter()
			.filter(|name| pause::is_name(name))
			.cloned()
			.collect();
		let ended = Ended {
			complete: code.is_none(),
			named: &failed,
			recovers: false,
		};
		let services =
			self.record
				.units
				.read(&self.record.current_system, &ended, self.changes_units());
		self.record.state = if code.is_none() {
			State::Succeeded
		} else {
			State::Failed
		};
		self.record.code = code.map(str::to_owned);
		self.record.failed_units = failed;
		self.record.source = None;
		self.record.services = Some(services.clone());
		self.save()?;
		Ok(services)
	}

	fn changes_units(&self) -> bool {
		self.record.action != Action::Boot
	}
}

/// How the units are, and what is to happen to each. An earlier activation
/// that was left `open` did not get to all of them: a unit that has not been
/// started since is still that of the system before it, or of an even
/// earlier one, whatever system runs now.
fn baseline(planned: &Planned<'_>, from: Option<&Path>, open: Option<&Baseline>) -> Baseline {
	let unknown = |reason: String| Baseline {
		unknown: Some(reason),
		..Default::default()
	};
	let program = match units::service_manager(planned.current_system) {
		Ok(program) => program,
		Err(reason) => return unknown(reason),
	};
	let mut before = match show(&program, &[]) {
		Ok(before) => before,
		Err(reason) => return unknown(reason),
	};
	if planned.action == Action::Boot {
		// After the reboot these tell what had failed already.
		before.retain(|_, unit| unit.is_failed());
		return Baseline {
			before,
			..unknown("installing the boot loader changes no unit".to_owned())
		};
	}
	let Some(from) = from else {
		return unknown("there is no running system to compare with".to_owned());
	};
	let active = ActiveUnits::Known(
		before
			.iter()
			.filter(|(_, unit)| !matches!(unit.state.as_str(), "" | "inactive"))
			.map(|(name, unit)| {
				(
					name.clone(),
					ActiveUnit {
						state: unit.state.clone(),
						fragment: unit.fragment.clone(),
					},
				)
			})
			.collect(),
	);
	let compare = |from: &Path| -> Result<BTreeMap<String, String>, String> {
		units::compare(from, planned.to, &active, planned.tree)
			.map(|comparison| {
				comparison
					.effects
					.iter()
					.map(|effect| (effect.unit.clone(), effect.action.as_str().to_owned()))
					.collect()
			})
			.map_err(|e| format!("the units of the two systems cannot be read: {e}"))
	};
	let mut expected = match compare(from) {
		Ok(expected) => expected,
		Err(reason) => return unknown(reason),
	};
	let mut older: BTreeMap<String, PathBuf> = BTreeMap::new();
	if let Some(open) = open.filter(|open| open.unknown.is_none()) {
		for (name, was) in &open.before {
			let same = !was.invocation.is_empty()
				&& before
					.get(name)
					.is_some_and(|is| is.invocation == was.invocation);
			let of = open.older.get(name).or(open.from.as_ref());
			if let Some(of) = of.filter(|of| same && *of != from) {
				older.insert(name.clone(), of.clone());
			}
		}
		for system in older.values().collect::<BTreeSet<_>>() {
			let theirs = match compare(system) {
				Ok(theirs) => theirs,
				Err(reason) => return unknown(reason),
			};
			for (name, _) in older.iter().filter(|(_, of)| *of == system) {
				match theirs.get(name) {
					Some(action) => expected.insert(name.clone(), action.clone()),
					None => expected.remove(name),
				};
			}
		}
		for unit in open.stopped(&before) {
			// What that activation stopped and did not start is still due.
			// It can be the same in both systems, so nothing else starts it.
			let action = expected.entry(unit).or_default();
			if matches!(action.as_str(), "" | "keep" | "reload") {
				"start".clone_into(action);
			}
		}
		for (name, was) in &open.before {
			// A unit is only down because of that activation when it is down
			// now. Otherwise what it was before is over: one that had failed
			// and was repaired must not be excused when it fails again.
			if was.state == "active"
				&& before.get(name).is_some_and(|is| {
					is.is_failed() || !is.is_active() && is.invocation == was.invocation
				}) {
				before.insert(name.clone(), was.clone());
			}
		}
	}
	before.retain(|_, unit| unit.is_failed() || unit.fragment.starts_with(FRAGMENTS));
	Baseline {
		unknown: None,
		from: Some(from.to_owned()),
		older,
		before,
		expected,
		booted: false,
	}
}

/// Say on the terminal what an activation left wrong, and how to go on.
/// Returns whether anything is.
pub(crate) fn tell(services: &Services, current_system: &Path, console: &mut Console<'_>) -> bool {
	if let Some(reason) = &services.unknown {
		// Another machine's services are not expected to be known.
		if current_system == Path::new(CURRENT_SYSTEM) {
			console.notice(true, &format!("the services were not checked: {reason}"));
		}
		return false;
	}
	for line in services.lines() {
		console.notice(!services.problems.is_empty(), &line);
	}
	!services.problems.is_empty()
}

// Recovering.

/// What `noxi system recover` is asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Choice {
	Report,
	Retry,
	Previous,
}

/// How the last activation is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Condition {
	/// It is still running, as this process.
	Running(u32),
	/// Its process ended before it did.
	Interrupted,
	Failed,
	/// It succeeded, and units are not as they should be.
	Incomplete,
	/// Units that belong to it are still starting or stopping, so how it ends
	/// cannot be told.
	Changing,
	/// It succeeded, and nothing is known about the units.
	Unchecked,
	/// It succeeded, and another system is active or selected by now.
	Elsewhere,
	/// It succeeded, and work on the data of services was interrupted.
	Data,
	/// It succeeded, and whether the data is whole is not known.
	DataUnknown,
	Complete,
}

impl Condition {
	fn as_str(self) -> &'static str {
		match self {
			Condition::Running(_) => "running",
			Condition::Interrupted => "interrupted",
			Condition::Failed => "failed",
			Condition::Incomplete => "incomplete",
			Condition::Changing => "units-changing",
			Condition::Unchecked => "units-unknown",
			Condition::Elsewhere => "superseded",
			Condition::Data => "data-interrupted",
			Condition::DataUnknown => "data-unknown",
			Condition::Complete => "complete",
		}
	}

	fn describe(self) -> String {
		match self {
			Condition::Running(pid) => format!("still running, as process {pid}"),
			Condition::Interrupted => "interrupted before it was done".to_owned(),
			Condition::Failed => "failed".to_owned(),
			Condition::Incomplete => "done, but some units are not as they should be".to_owned(),
			Condition::Changing => {
				"not complete yet: some units are still starting or stopping".to_owned()
			}
			Condition::Unchecked => "done, but its units could not be checked".to_owned(),
			Condition::Elsewhere => {
				"over, and another system is active or selected in the profile now".to_owned()
			}
			Condition::Data => {
				"done, but work on the data of its services was interrupted".to_owned()
			}
			Condition::DataUnknown => {
				"done, but it is not known whether work on the data of its services was interrupted"
					.to_owned()
			}
			Condition::Complete => "complete".to_owned(),
		}
	}
}

/// Look at the record and at the machine as it is now.
fn examine(record: &mut Record) -> Condition {
	if let Some(pid) = record.runs() {
		return Condition::Running(pid);
	}
	let same_boot = record.same_boot();
	record.services = Some(if same_boot {
		record.units.read(
			&record.current_system,
			&Ended {
				complete: record.state == State::Succeeded,
				named: &record.failed_units,
				recovers: true,
			},
			true,
		)
	} else {
		record.units.after_boot(&record.current_system)
	});
	judge(record, same_boot)
}

/// How an activation is, from what was just seen of its units. This is the
/// only place that says "complete".
fn judge(record: &Record, same_boot: bool) -> Condition {
	let runs = fs::read_link(&record.current_system).ok().as_ref() == Some(&record.to);
	let selected = rebuild::profile_target(&record.profile).as_ref() == Some(&record.to);
	let there = match record.action {
		Action::Test => runs,
		// It changes what the next boot starts, and no unit.
		Action::Boot => selected,
		_ => runs && selected,
	};
	let nothing = Services::unknown("nothing was read");
	let services = record.services.as_ref().unwrap_or(&nothing);
	let wrong = !services.problems.is_empty();
	let unknown = services.unknown.is_some() && record.action != Action::Boot;
	let changing = !services.pending.is_empty();
	match record.state {
		State::Succeeded if wrong => Condition::Incomplete,
		State::Succeeded if !there => Condition::Elsewhere,
		State::Succeeded if unknown => Condition::Unchecked,
		State::Succeeded if changing => Condition::Changing,
		State::Succeeded => Condition::Complete,
		State::Started if same_boot => Condition::Interrupted,
		state => {
			let repaired = if same_boot {
				// Only units were wrong, and they are not any more. When the
				// program did not say which, any unit that is down can be
				// one of them, also one that had failed before.
				record.code.as_deref() == Some(codes::SERVICE_ACTIVATION)
					&& !(record.failed_units.is_empty() && !services.failed_before.is_empty())
			} else {
				// Whatever was left of it ended with the reboot. That the
				// system runs shows that its boot entry was installed.
				runs
			};
			if there && repaired && !wrong && !unknown {
				if changing {
					Condition::Changing
				} else {
					Condition::Complete
				}
			} else if state == State::Started {
				Condition::Interrupted
			} else {
				Condition::Failed
			}
		}
	}
}

/// Start, restart, reload or stop the units that are not as they should be.
/// Returns the commands that were run, or would be.
fn put_right(
	record: &Record,
	reload: bool,
	dry_run: bool,
	console: &mut Console<'_>,
) -> Vec<String> {
	let Some(services) = &record.services else {
		return Vec::new();
	};
	let Ok(program) = units::service_manager(&record.current_system) else {
		return Vec::new();
	};
	let with = |faults: &[Fault]| -> Vec<&String> {
		services
			.problems
			.iter()
			.filter(|problem| faults.contains(&problem.fault))
			.map(|problem| &problem.unit)
			.collect()
	};
	let jobs = [
		("stop", with(&[Fault::Running])),
		("reset-failed", with(&[Fault::Failed])),
		("restart", with(&[Fault::Old, Fault::Failed])),
		("start", with(&[Fault::Stopped])),
		(
			"reload",
			if reload {
				services.unconfirmed.iter().collect()
			} else {
				Vec::new()
			},
		),
	];
	let mut commands = Vec::new();
	for (verb, names) in jobs {
		if names.is_empty() {
			continue;
		}
		let list: Vec<&str> = names.iter().map(|name| name.as_str()).collect();
		commands.push(format!("systemctl {verb} {}", list.join(" ")));
		if dry_run {
			continue;
		}
		console.begin(
			"activate",
			"Recovering",
			format!("{verb} {}", list.join(", ")),
		);
		let result = Command::new(&program)
			.args(["--no-ask-password", verb, "--"])
			.args(&list)
			.env("LC_ALL", "C")
			.output();
		match result {
			Ok(output) if output.status.success() || verb == "reset-failed" => {}
			Ok(output) => console.notice(
				true,
				&format!(
					"systemctl {verb}: {}",
					String::from_utf8_lossy(&output.stderr).trim()
				),
			),
			Err(e) => console.notice(true, &format!("cannot run {}: {e}", program.display())),
		}
	}
	commands
}

/// The result of `noxi system recover`.
struct Recovery {
	record: Record,
	condition: Condition,
	/// What was found of interrupted work on the data.
	data: Option<Leftover>,
	/// Why that is not known.
	data_error: Option<String>,
	/// What was done, or would be.
	commands: Vec<String>,
	snapshot: Option<String>,
	/// Why it stopped, its code, and what to do.
	error: Option<(String, &'static str, Option<String>)>,
	dry_run: bool,
}

impl Recovery {
	fn succeeded(&self) -> bool {
		self.error.is_none() && (self.dry_run || self.condition == Condition::Complete)
	}

	fn stop(mut self, message: impl Into<String>, help: Option<&str>) -> Self {
		self.error = Some((
			message.into(),
			codes::ACTIVATION_INCOMPLETE,
			help.map(str::to_owned),
		));
		self
	}

	/// Look at the data again, after something was done about it.
	fn look_at_data(&mut self, tree: &Tree) {
		(self.data, self.data_error) = match Leftover::find(&self.record.current_system, tree) {
			Ok(leftover) => (leftover, None),
			Err(message) => (None, Some(message)),
		};
		if matches!(self.condition, Condition::Complete | Condition::Changing) {
			if self.data.is_some() {
				self.condition = Condition::Data;
			} else if self.data_error.is_some() {
				self.condition = Condition::DataUnknown;
			}
		}
	}

	fn json(&self) -> Value {
		let record = &self.record;
		json!({
			"status": self.condition.as_str(),
			"action": record.action.as_str(),
			"started_at": record.started_at,
			"from": record.from,
			"to": record.to,
			"profile": record.profile,
			"generation_before": record.generation_before,
			"running": fs::read_link(&record.current_system).ok(),
			"boot": rebuild::profile_target(&record.profile),
			"code": record.code,
			"services": record.services.as_ref().map(|services| {
				let mut value = services.json();
				if services.problems.is_empty() && !services.pending.is_empty() {
					value["status"] = json!("changing");
					value["changing"] = json!(services.pending);
				}
				value
			}),
			"source": record.source,
			"data": self.data.as_ref().map(Leftover::json),
			"data_error": self.data_error,
			"dry_run": self.dry_run,
			"commands": self.commands,
			"snapshot": self.snapshot,
			"error": self.error.as_ref().map(|(message, code, help)| json!({
				"message": message,
				"code": code,
				"help": help,
			})),
		})
	}

	fn write(&self, out: &mut dyn Write) -> io::Result<()> {
		let record = &self.record;
		let show = |path: Option<PathBuf>| {
			path.map_or_else(|| "none".to_owned(), |path| path.display().to_string())
		};
		writeln!(
			out,
			"activation: {} of {}, {}",
			record.action,
			record.to.display(),
			self.condition.describe()
		)?;
		writeln!(out, "started: {}", record.started_at)?;
		writeln!(
			out,
			"running system: {}",
			show(fs::read_link(&record.current_system).ok())
		)?;
		writeln!(
			out,
			"boot default: {}",
			show(rebuild::profile_target(&record.profile))
		)?;
		if let Some(services) = &record.services {
			match &services.unknown {
				Some(reason) => writeln!(out, "services: not checked, {reason}")?,
				None if services.problems.is_empty() && !services.pending.is_empty() => {
					writeln!(
						out,
						"services: not known yet, still starting or stopping: {}",
						services.pending.join(", ")
					)?;
				}
				None if services.problems.is_empty() => {
					writeln!(out, "services: as the system wants them")?;
				}
				None => writeln!(out, "services:")?,
			}
			for line in services.lines() {
				writeln!(out, "  {line}")?;
			}
		}
		if let Some(source) = &record.source {
			writeln!(out, "configuration: {source}")?;
		}
		if let Some(data) = &self.data {
			writeln!(out, "data: {}", data.describe())?;
		}
		if let Some(reason) = &self.data_error {
			writeln!(out, "data: not known, {reason}")?;
		}
		for command in &self.commands {
			let verb = if self.dry_run { "would run" } else { "ran" };
			writeln!(out, "{verb}: {command}")?;
		}
		if let Some(id) = &self.snapshot {
			writeln!(out, "snapshot: {id}")?;
		}
		Ok(())
	}
}

struct Arguments {
	choice: Choice,
	dry_run: bool,
	data: crate::data::Policy,
	options: Box<RebuildOptions>,
}

fn parse(args: Vec<String>) -> Result<Option<Arguments>, String> {
	let mut passed = Vec::new();
	let (mut choice, mut dry_run) = (Choice::Report, false);
	let mut data = crate::data::Policy::default();
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--help" | "-h" => return Ok(None),
			"--retry" | "--previous" => {
				if choice != Choice::Report {
					return Err("'--retry' and '--previous' are mutually exclusive".to_owned());
				}
				choice = if arg == "--retry" {
					Choice::Retry
				} else {
					Choice::Previous
				};
			}
			"--dry-run" => dry_run = true,
			flag if data.flag(flag)? => {}
			"--json" | "--events" => passed.push(arg),
			"--profile" | "--profile-name" | "-p" => {
				let value = args
					.next()
					.ok_or_else(|| format!("flag '{arg}' requires an argument"))?;
				passed.extend([arg, value]);
			}
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			operand => return Err(format!("unexpected argument '{operand}'")),
		}
	}
	if dry_run && choice == Choice::Report {
		return Err("'--dry-run' needs '--retry' or '--previous'".to_owned());
	}
	if data != data::Policy::default() && choice == Choice::Report {
		return Err("'--keep-data' and '--restore-data' need '--retry' or '--previous'".to_owned());
	}
	Ok(Some(Arguments {
		choice,
		dry_run,
		data,
		options: rebuild::machine_options(passed)?,
	}))
}

/// Run `noxi system recover`.
pub fn main(
	args: Vec<String>,
	terminal: bool,
	out: &mut dyn Write,
	err: &mut dyn Write,
) -> ExitCode {
	let mut args = match parse(args) {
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
	if terminal {
		args.options.display = args.options.display.detect();
	}
	let (json, format) = (args.options.json, args.options.display.format);
	let console = &mut args.options.display.console(err);
	let journal = match rebuild::open_journal(&args.options.journal) {
		Some(Ok(journal)) => journal,
		Some(Err(e)) => return fail(console, &e.to_string()),
		None => return fail(console, "there is no snapshot journal"),
	};
	// Reading takes no lock: it must not keep an activation from starting.
	let changes = args.choice != Choice::Report && !args.dry_run;
	let held = changes.then(|| alone(Some(&journal)));
	let record = match load(&journal) {
		Ok(Some(record)) => record,
		Ok(None) => {
			if let Some(Err(message)) = held {
				return fail(console, &format!("{message}; nothing was changed"));
			}
			return without_record(&args, console, out);
		}
		Err(message) => return fail(console, &message),
	};
	let started = Instant::now();
	let recovery = recover(&args, &journal, record, held.and_then(Result::err), console);
	let succeeded = recovery.succeeded();
	if let Some((message, code, help)) = &recovery.error {
		let mut diagnostic = Diagnostic::error(Some(code), message.clone());
		if let Some(help) = help {
			diagnostic = diagnostic.help(help.clone());
		}
		console.diagnostic(&diagnostic, None);
	} else if !succeeded {
		let mut diagnostic = Diagnostic::error(
			Some(codes::ACTIVATION_INCOMPLETE),
			format!(
				"the activation of {} {}{}",
				recovery.record.to.display(),
				match recovery.condition {
					Condition::Failed => "",
					Condition::Interrupted => "was ",
					_ => "is ",
				},
				recovery.condition.describe()
			),
		);
		if !matches!(recovery.condition, Condition::Running(_)) {
			for help in advice(&recovery) {
				diagnostic = diagnostic.help(help);
			}
		}
		console.diagnostic(&diagnostic, None);
	}
	if format == Format::Text && args.choice != Choice::Report && !args.dry_run && succeeded {
		console.close(
			"Recovered",
			Tone::Progress,
			"the activation",
			"in",
			started.elapsed(),
		);
	}
	let written = if json {
		writeln!(out, "{}", recovery.json())
	} else {
		recovery.write(out)
	};
	if written.is_ok() && succeeded {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	}
}

fn fail(console: &mut Console<'_>, message: &str) -> ExitCode {
	console.diagnostic(
		&Diagnostic::error(Some(codes::ACTIVATION_INCOMPLETE), message),
		None,
	);
	ExitCode::FAILURE
}

/// Recover on a machine without a recorded activation, where a backup or a
/// restoration of data can have been interrupted all the same.
fn without_record(args: &Arguments, console: &mut Console<'_>, out: &mut dyn Write) -> ExitCode {
	let options = &args.options;
	let leftover = match Leftover::find(&options.current_system, &options.builder.tree()) {
		Ok(leftover) => leftover,
		Err(message) => return fail(console, &message),
	};
	let mut value = json!({
		"status": "none",
		"data": leftover.as_ref().map(Leftover::json),
	});
	let mut lines = vec!["no activation is recorded".to_owned()];
	let mut good = args.choice == Choice::Report;
	if let Some(leftover) = leftover {
		lines.push(format!("data: {}", leftover.describe()));
		let on = args.choice == Choice::Retry && leftover.goes_on(None);
		if args.choice == Choice::Report {
			good = false;
			let diagnostic =
				Diagnostic::error(Some(codes::ACTIVATION_INCOMPLETE), leftover.describe())
					.help("`noxi system recover --retry` completes it");
			console.diagnostic(&diagnostic, None);
		} else {
			let command = leftover.command(on);
			let mut notes = Vec::new();
			if !args.dry_run {
				let known = data::look(
					&options.current_system,
					&options.profile,
					&options.builder.tree(),
				);
				let done = data::permitted(options)
					.and_then(|()| leftover.complete(on, &options.current_system, &known));
				match done {
					Ok(done) => notes = done,
					Err(message) => return fail(console, &message),
				}
			}
			if !args.dry_run {
				value["data"] = Value::Null;
			}
			let verb = if args.dry_run { "would run" } else { "ran" };
			lines.push(format!("{verb}: {command}"));
			lines.extend(notes);
			value["commands"] = json!([command]);
			good = true;
		}
	}
	let written = if options.json {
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

/// The ways on.
fn advice(recovery: &Recovery) -> Vec<String> {
	let record = &recovery.record;
	if recovery.condition == Condition::DataUnknown {
		return recovery.data_error.clone().into_iter().collect();
	}
	if recovery.condition == Condition::Data {
		let mut advice = vec!["`noxi system recover --retry` completes it".to_owned()];
		if recovery.data.as_ref().is_some_and(Leftover::is_restoration) {
			advice.push("`noxi system data undo` puts the data back as it was".to_owned());
		}
		return advice;
	}
	if recovery.condition == Condition::Changing {
		let mut advice = vec!["wait for them, and run `noxi system recover` again".to_owned()];
		if record.from.is_some() {
			advice.push(
				"`noxi system recover --previous` returns to the system before it".to_owned(),
			);
		}
		return advice;
	}
	if recovery.condition == Condition::Unchecked {
		return record
			.services
			.iter()
			.filter_map(|services| services.unknown.clone())
			.collect();
	}
	if record.code.as_deref() == Some(codes::REBOOT_REQUIRED) {
		return vec!["reboot to run the new system".to_owned()];
	}
	let mut advice = vec!["`noxi system recover --retry` completes it".to_owned()];
	if record.from.is_some() {
		advice.push("`noxi system recover --previous` returns to the system before it".to_owned());
	}
	advice
}

fn recover(
	args: &Arguments,
	journal: &SnapshotStore,
	mut record: Record,
	busy: Option<String>,
	console: &mut Console<'_>,
) -> Recovery {
	let options = &args.options;
	let tree = options.builder.tree();
	let mut condition = examine(&mut record);
	// Another noxi can be at work that has not recorded anything yet.
	if (args.choice == Choice::Report || args.dry_run)
		&& !matches!(condition, Condition::Running(_))
		&& let Some(pid) = going_on(journal)
	{
		condition = Condition::Running(pid);
	}
	let mut recovery = Recovery {
		record,
		condition,
		data: None,
		data_error: None,
		commands: Vec::new(),
		snapshot: None,
		error: None,
		dry_run: args.dry_run,
	};
	// What a running one does to the data is part of it.
	if !matches!(condition, Condition::Running(_)) && busy.is_none() {
		recovery.look_at_data(&tree);
	}
	let condition = recovery.condition;
	if recovery.record.profile != options.profile {
		let help = format!("pass --profile {}", recovery.record.profile.display());
		return recovery.stop(
			format!(
				"the last activation was not of the profile {}",
				options.profile.display()
			),
			Some(&help),
		);
	}
	if args.choice == Choice::Report {
		return recovery;
	}
	if let Condition::Running(pid) = condition {
		return recovery.stop(
			format!("the activation is still running, as process {pid}; nothing was changed"),
			Some("wait until it is done"),
		);
	}
	if let Some(message) = busy {
		return recovery.stop(
			format!("{message}; nothing was changed"),
			Some("wait until it is done"),
		);
	}
	if let Some(message) = recovery.data_error.clone() {
		return recovery.stop(message, None);
	}
	// There is nothing to repeat while units are only on their way.
	if args.choice == Choice::Retry
		&& matches!(condition, Condition::Complete | Condition::Changing)
	{
		return recovery;
	}
	let action = recovery.record.action;
	if !args.dry_run
		&& let Some(message) = rebuild::refusal(
			action,
			options.euid,
			options.profile_diverted,
			options.activation_program.is_some(),
		) {
		recovery.error = Some((
			message,
			codes::ACTIVATION_REFUSED,
			Some("run 'noxi system recover' as root".to_owned()),
		));
		return recovery;
	}
	let current_system = &options.current_system;
	// What ran until now cannot be told after an activation.
	let known = data::look(current_system, &options.profile, &tree);
	let going_back = args.choice == Choice::Previous || action == Action::Rollback;
	if !going_back && args.data != data::Policy::default() {
		return recovery.stop(
			"--keep-data and --restore-data are for going back, and this completes a system that is newer; nothing was changed",
			None,
		);
	}
	if args.choice == Choice::Retry
		&& condition == Condition::Data
		&& let Some(leftover) = &recovery.data
	{
		// Only the data is left to do, for the system that runs.
		let running = fs::read_link(current_system).ok();
		let on = leftover.goes_on(running.as_deref());
		recovery.commands.push(leftover.command(on));
		if !args.dry_run
			&& let Some(leftover) = recovery.data.take()
		{
			let done = leftover.complete(on, current_system, &known);
			// Units were stopped and started for it.
			recovery.condition = examine(&mut recovery.record);
			recovery.look_at_data(&tree);
			match done {
				Ok(notes) => {
					for note in notes {
						console.notice(false, &note);
					}
				}
				Err(message) => return recovery.stop(message, None),
			}
		}
		return recovery;
	}
	let record = recovery.record.clone();
	let target = rebuild::profile_target(&record.profile);
	let registers = action != Action::Test;
	if registers && target.as_ref() != Some(&record.to) && target != record.boot_before {
		return recovery.stop(
			format!(
				"the profile was changed since the activation, to {}; nothing was changed",
				target.map_or_else(|| "nothing".to_owned(), |path| path.display().to_string())
			),
			Some("activate the system you want with `noxi system switch`"),
		);
	}
	let moved = registers && target.as_ref() == Some(&record.to) && target != record.boot_before;
	let plan = match args.choice {
		Choice::Previous => match (&record.from, record.generation_before) {
			// The profile goes back, too.
			(_, Some(generation)) if moved => {
				let link = rebuild::generation_link(&record.profile, generation);
				let closure = fs::read_link(&link).ok();
				// Before anything is touched: also data and units.
				if closure.is_none() || closure != record.boot_before {
					return recovery.stop(
						format!(
							"generation {generation}, which was selected before the activation, {}; nothing was changed",
							if closure.is_none() {
								"does not exist any more"
							} else {
								"is another system now"
							}
						),
						Some("`noxi system recover --retry` completes the activation, and `noxi system rollback --to GENERATION` returns to another one"),
					);
				}
				Plan::Rollback(generation)
			}
			(Some(from), _) => Plan::Activate {
				to: from.clone(),
				action: if target.as_ref() == Some(from) {
					Action::Switch
				} else {
					Action::Test
				},
				register: None,
			},
			(None, _) => {
				return recovery.stop("the system that ran before is not known", None);
			}
		},
		_ => Plan::Activate {
			to: record.to.clone(),
			action: if action == Action::Rollback {
				Action::Switch
			} else {
				action
			},
			register: if !registers || target.as_ref() == Some(&record.to) {
				None
			} else if let Some(number) = rebuild::generation_of(&record.profile, &record.to)
				.filter(|_| action == Action::Rollback)
			{
				Some(Register::Select(number))
			} else {
				Some(Register::Add)
			},
		},
	};
	let interrupted = condition == Condition::Interrupted;
	let program = match &plan {
		Plan::Activate { to, .. } => options
			.activation_program
			.clone()
			.unwrap_or_else(|| to.join("bin/switch-to-configuration")),
		Plan::Rollback(_) => PathBuf::new(),
	};
	if matches!(plan, Plan::Activate { .. }) && !args.dry_run && !program.is_file() {
		return recovery.stop(
			format!(
				"activation program \"{}\" does not exist; nothing was changed",
				program.display()
			),
			None,
		);
	}
	// Data that a rollback was replacing goes the way the system goes.
	let mut on = false;
	let mut undone = false;
	if let Some(leftover) = &recovery.data {
		on = args.choice == Choice::Retry && leftover.goes_on(Some(&record.to));
		undone = leftover.is_restoration() && !on;
		on = on && leftover.is_restoration();
		recovery.commands.push(leftover.command(on));
	}
	// Data that is replaced for the system that is activated.
	let mut restoration: Option<Restoration> = None;
	if !args.dry_run
		&& let Some(leftover) = recovery.data.take()
	{
		match leftover.settle(on, current_system, &known) {
			Ok((replaced, notes)) => {
				restoration = replaced;
				for note in notes {
					console.notice(false, &note);
				}
			}
			Err(message) => {
				recovery.look_at_data(&tree);
				return recovery.stop(message, None);
			}
		}
	}
	let mut decided = None;
	if let Plan::Activate { to, .. } = &plan
		&& going_back
		&& !on
	{
		if args.dry_run && undone {
			console.notice(
				true,
				"whether that system can read the data is checked once it is put back",
			);
		} else {
			let question = data::Question {
				target: to,
				profile: &options.profile,
				current_system,
				journal: Some(journal),
				tree: &tree,
			};
			let prepared = match data::prepare(&question, args.data) {
				Ok(prepared) => prepared,
				Err(refusal) => {
					recovery.error = Some((
						format!("{}; no system was activated", refusal.message),
						codes::DATA_INCOMPATIBLE,
						Some(refusal.help),
					));
					return recovery;
				}
			};
			let warnings = prepared.check.warnings();
			for warning in warnings.iter().chain(prepared.passed_over()) {
				console.notice(true, warning);
			}
			if let Some(what) = prepared.restores() {
				recovery
					.commands
					.push(format!("restore the data of {what}"));
			}
			if !args.dry_run {
				match prepared.apply(current_system, to) {
					Ok(replaced) => restoration = replaced,
					Err(message) => {
						recovery.look_at_data(&tree);
						return recovery.stop(message, None);
					}
				}
			}
			decided = Some(prepared);
		}
	}
	if let Some(source) = &record.source {
		// The record of the next activation does not have it any more.
		console.notice(false, &format!("the configuration: {source}"));
	}
	match &plan {
		Plan::Rollback(generation) => {
			recovery.commands.push(format!(
				"noxi system rollback --to {generation} --profile {}",
				record.profile.display()
			));
			if args.dry_run {
				return recovery;
			}
			let request = RollbackRequest {
				to: Some(*generation),
				profile: options.profile.clone(),
				profile_diverted: options.profile_diverted,
				current_system: options.current_system.clone(),
				activation_program: options.activation_program.clone(),
				journal: options.journal.clone(),
				json: false,
				euid: options.euid,
				display: options.display,
				restore_source: false,
				data: args.data,
			};
			// This process has the lock.
			let report = rebuild::perform_rollback(&request, true, console);
			report.show(console);
			recovery.snapshot = report.snapshot_id().map(str::to_owned);
			// Units are put right for the system that was reached. When the
			// rollback stopped earlier, that is still the later one.
			let selected = rebuild::profile_target(&options.profile);
			let runs = fs::read_link(current_system).ok();
			if report.status() != Status::Success
				&& (selected != record.boot_before || runs != record.boot_before)
			{
				recovery.look_at_data(&tree);
				return recovery.stop(
					"the rollback was not carried out; the message above says what was changed",
					Some("`noxi system recover --retry` completes the activation, and `noxi system rollback --to GENERATION` returns to another one"),
				);
			}
		}
		Plan::Activate {
			to,
			action,
			register,
		} => {
			if let Some(register) = register {
				recovery.commands.push(format!(
					"nix-env --profile {} {}",
					record.profile.display(),
					match register {
						Register::Select(number) => format!("--switch-generation {number}"),
						Register::Add => format!("--set {}", to.display()),
					}
				));
			}
			recovery
				.commands
				.push(format!("{} {action}", program.display()));
			if args.dry_run {
				let reload = interrupted && args.choice == Choice::Retry;
				if args.choice == Choice::Retry {
					let units = put_right(&record, reload, true, console);
					recovery.commands.extend(units);
				}
				return recovery;
			}
			if *action != Action::Test
				&& let Some(warning) = boot_space::of_rebuild(options, Some(journal), to).warning()
			{
				console.notice(true, &warning);
			}
			let run = Run {
				options,
				journal,
				program: &program,
				to,
				action: *action,
				register: *register,
				install_bootloader: record.install_bootloader,
			};
			let activated = run.activate(console);
			let runs = fs::read_link(current_system).ok().as_ref() == Some(to);
			if let Some(restoration) = &mut restoration {
				for (warning, note) in restoration.conclude(runs, current_system) {
					console.notice(warning, &note);
				}
				if let Err(e) = pause::interrupted() {
					console.notice(
						true,
						&format!(
							"{e} while the services of the restored data were stopped; noxi went on until they ran again, and ends now"
						),
					);
				}
			}
			if runs {
				let written = match (&decided, &restoration) {
					(Some(prepared), _) => prepared.settle(restoration.as_ref()),
					(None, Some(restoration)) => {
						known.runs(&BTreeMap::new(), restoration.versions(false))
					}
					(None, None) => known.runs(&BTreeMap::new(), &BTreeMap::new()),
				};
				if let Err(e) = written {
					console.notice(true, &unwritten(&e));
				}
			}
			// With it the lock on the data, and that signals wait.
			drop(restoration.take());
			match activated {
				Ok(snapshot) => recovery.snapshot = Some(snapshot),
				Err(message) => {
					recovery.look_at_data(&tree);
					return recovery.stop(message, None);
				}
			}
		}
	}

	// The program had its turn. What it did not see is put right by hand.
	let mut record = match load(journal) {
		Ok(Some(record)) => record,
		Ok(None) => return recovery.stop("the record of the activation is gone", None),
		Err(message) => return recovery.stop(message, None),
	};
	let reload = interrupted && args.choice == Choice::Retry;
	let commands = put_right(&record, reload, false, console);
	if !commands.is_empty() {
		recovery.commands.extend(commands);
	}
	// What counts is how it is now, after the data was concluded, too.
	record.services = Some(record.units.read(
		&record.current_system,
		&Ended {
			complete: record.state == State::Succeeded
				|| record.code.as_deref() == Some(codes::SERVICE_ACTIVATION),
			named: &record.failed_units,
			recovers: true,
		},
		record.action != Action::Boot,
	));
	recovery.condition = judge(&record, true);
	if recovery.condition == Condition::Complete {
		record.state = State::Succeeded;
		record.code = None;
		record.failed_units.clear();
	}
	let saved = save(journal, &record);
	recovery.record = record;
	recovery.look_at_data(&tree);
	match saved {
		Ok(()) => recovery,
		Err(message) => recovery.stop(message, None),
	}
}

enum Plan {
	Rollback(u64),
	Activate {
		to: PathBuf,
		action: Action,
		register: Option<Register>,
	},
}

/// How the profile gets to the system.
#[derive(Clone, Copy)]
enum Register {
	/// As a rollback does it.
	Select(u64),
	/// As a switch does it.
	Add,
}

struct Run<'a> {
	options: &'a RebuildOptions,
	journal: &'a SnapshotStore,
	program: &'a Path,
	to: &'a Path,
	action: Action,
	register: Option<Register>,
	install_bootloader: bool,
}

impl Run<'_> {
	/// Activate a system as a switch does, and return the id of the
	/// snapshot that records it.
	fn activate(&self, console: &mut Console<'_>) -> Result<String, String> {
		let options = self.options;
		let pending = self
			.journal
			.begin_from(
				self.action,
				self.journal
					.source_of(&options.profile, 0, self.to)
					.as_ref(),
				self.to,
				&options.profile,
				&options.current_system,
			)
			.map_err(|e| e.to_string())?;
		let (mut watch, _) = Watch::prepare(
			Some(self.journal),
			&Planned {
				profile: &options.profile,
				current_system: &options.current_system,
				action: self.action,
				to: self.to,
				program: self.program,
				install_bootloader: self.install_bootloader,
				tree: &options.builder.tree(),
			},
		);
		watch.begin()?;
		let registered = match self.register {
			None => Ok(()),
			Some(Register::Add) => rebuild::set_profile(options, self.to),
			Some(Register::Select(number)) => noxi_store::profiles::switch_generation(
				&options.profile,
				Some(number),
				false,
				&mut |_: &str| {},
			)
			.map_err(|e| format!("cannot switch the profile to generation {number}: {e}")),
		};
		if let Err(message) = registered {
			watch.cancel();
			return Err(message);
		}
		console.begin(
			"activate",
			"Activating",
			format!("running {} {}", self.program.display(), self.action),
		);
		let activation =
			activation::run(self.program, self.action, self.install_bootloader, console);
		let code = (!activation.succeeded()).then(|| activation.code());
		watch.finish(code, &activation.observed.failed_units)?;
		let outcome = match code {
			None => Outcome::success(Some("completed by noxi system recover".to_owned())),
			Some(_) => Outcome::failed(
				Phase::Activate,
				format!(
					"\"{} {}\" {}",
					self.program.display(),
					self.action,
					activation
						.status
						.map_or_else(|e| e.to_string(), |status| status.to_string())
				),
			),
		};
		pending
			.finish(
				Observed {
					closure: Some(self.to.to_owned()),
				},
				outcome,
			)
			.map(|record| record.id)
			.map_err(|e| e.to_string())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn unit(state: &str, invocation: &str) -> Unit {
		Unit {
			state: state.to_owned(),
			invocation: invocation.to_owned(),
			result: "success".to_owned(),
			loaded: true,
			wanted: true,
			..Default::default()
		}
	}

	fn faults(
		expected: &[(&str, &str)],
		before: &[(&str, Unit)],
		now: &[(&str, Unit)],
		complete: bool,
	) -> Vec<(String, Fault)> {
		let units = |list: &[(&str, Unit)]| {
			list.iter()
				.map(|(name, unit)| ((*name).to_owned(), unit.clone()))
				.collect()
		};
		let baseline = Baseline {
			before: units(before),
			expected: expected
				.iter()
				.map(|(name, action)| ((*name).to_owned(), (*action).to_owned()))
				.collect(),
			..Default::default()
		};
		let ended = Ended {
			complete,
			named: &[],
			recovers: false,
		};
		baseline
			.assess(&units(now), &ended, &BTreeSet::new())
			.problems
			.into_iter()
			.map(|problem| (problem.unit, problem.fault))
			.collect()
	}

	#[test]
	fn a_unit_is_only_wrong_when_there_is_evidence() {
		let one = |action: &str, was: Unit, is: Unit, complete: bool| {
			faults(&[("a", action)], &[("a", was)], &[("a", is)], complete)
				.pop()
				.map(|(_, fault)| fault)
		};
		let active = || unit("active", "1");
		assert_eq!(one("restart", active(), unit("active", "2"), true), None);
		assert_eq!(one("restart", active(), active(), true), Some(Fault::Old));
		assert_eq!(one("stop", active(), active(), true), Some(Fault::Running));
		assert_eq!(one("keep", active(), active(), true), None);
		assert_eq!(one("reload", active(), active(), true), None);
		// Without an invocation nothing shows that it was not restarted.
		assert_eq!(
			one("restart", unit("active", ""), unit("active", ""), true),
			None
		);
		let stopped = unit("inactive", "1");
		assert_eq!(
			one("restart", active(), stopped.clone(), true),
			Some(Fault::Stopped)
		);
		// It started, did its work and ended.
		assert_eq!(one("restart", active(), unit("inactive", "2"), true), None);
		for excuse in [
			Unit {
				skipped: true,
				..stopped.clone()
			},
			Unit {
				triggered: true,
				..stopped
			},
		] {
			assert_eq!(one("start", Unit::default(), excuse, true), None);
		}
		let failed = Unit {
			result: "exit-code".to_owned(),
			..unit("failed", "2")
		};
		assert_eq!(
			one("keep", active(), failed.clone(), true),
			Some(Fault::Failed)
		);
		// It had failed before.
		assert_eq!(one("keep", failed.clone(), failed, true), None);
	}

	#[test]
	fn what_an_interrupted_activation_stopped_is_missed() {
		// Nothing wants the second one; a user started it.
		let by_hand = |state: &str| Unit {
			wanted: false,
			..unit(state, "2")
		};
		let before = [("a", unit("active", "1")), ("b", by_hand("active"))];
		let now = [("a", unit("inactive", "1")), ("b", by_hand("inactive"))];
		assert_eq!(
			faults(&[], &before, &now, false),
			[("a".to_owned(), Fault::Stopped)]
		);
		// A service that ended by itself is nobody's fault.
		assert_eq!(faults(&[], &before, &now, true), []);
	}
}
