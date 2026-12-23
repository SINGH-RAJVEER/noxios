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

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::{Duration, Instant, SystemTime};

use noxi_events::{Diagnostic, Tone, codes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::activation;
use crate::boot_space;
use crate::data::{self, Leftover, Restoration};
use crate::progress::{Console, Format};
use crate::rebuild::{self, RebuildOptions, RollbackRequest};
use crate::snapshot::{Action, CURRENT_SYSTEM, Observed, Outcome, Phase, SnapshotStore, Status};
use crate::units::{self, ActiveUnit, ActiveUnits, FRAGMENTS, Tree};

pub const USAGE: &str = "usage: noxi system recover [--retry | --previous] [--dry-run] [--keep-data | --restore-data] [--profile-name NAME | --profile PATH] [--json] [--events]";

const RECORD: &str = "activation.json";
const VERSION: u32 = 1;
/// How long units may take to settle after the activation program is done.
const SETTLE: Duration = Duration::from_secs(5);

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
}

impl Unit {
	pub(crate) fn is_active(&self) -> bool {
		!matches!(self.state.as_str(), "" | "inactive" | "failed")
	}

	fn is_failed(&self) -> bool {
		self.state == "failed" || self.sub == "auto-restart" && self.result != "success"
	}

	fn is_changing(&self) -> bool {
		matches!(
			self.state.as_str(),
			"activating" | "deactivating" | "reloading" | "refreshing"
		) && self.sub != "auto-restart"
	}
}

type Units = BTreeMap<String, Unit>;

const PROPERTIES: &str = "Id,LoadState,ActiveState,SubState,Result,Type,FragmentPath,Following,InvocationID,ConditionResult,ConditionTimestampMonotonic,TriggeredBy,WantedBy,RequiredBy,UpheldBy";

/// Ask `program` for every loaded unit, and for `names`, which need not be.
pub(crate) fn show(program: &OsString, names: &[&String]) -> Result<Units, String> {
	let output = Command::new(program)
		.args(["show", "--no-pager", "-p", PROPERTIES, "*"])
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
				skipped: get("ConditionResult") == "no"
					&& !matches!(get("ConditionTimestampMonotonic").as_str(), "" | "0"),
				triggered: !get("TriggeredBy").is_empty(),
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

fn describe(unit: &Unit) -> String {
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
	#[serde(default)]
	before: Units,
	/// What happens to each unit, in the words of [`units::Action`].
	#[serde(default)]
	expected: BTreeMap<String, String>,
}

impl Baseline {
	/// Compare the units with what was to become of them. `complete` is
	/// whether the activation program got through all of its steps.
	fn assess(&self, now: &Units, complete: bool) -> Services {
		let mut services = Services::default();
		let mut problem = |unit: &str, fault: Fault, is: &Unit| {
			services.problems.push(Problem {
				unit: unit.to_owned(),
				fault,
				state: describe(is),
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
			if is.is_failed() {
				if !was.is_failed() {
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
			if self.before.get(name).is_some_and(Unit::is_failed) && is.is_failed() {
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

	/// Read the units until those that matter have settled.
	fn read(&self, current_system: &Path, complete: bool, wait: bool) -> Services {
		if let Some(reason) = &self.unknown {
			return Services::unknown(reason.clone());
		}
		let program = match units::service_manager(current_system) {
			Ok(program) => program,
			Err(reason) => return Services::unknown(reason),
		};
		let names: Vec<&String> = self.expected.keys().collect();
		let deadline = Instant::now() + SETTLE;
		loop {
			let now = match show(&program, &names) {
				Ok(now) => now,
				Err(reason) => return Services::unknown(reason),
			};
			let services = self.assess(&now, complete);
			if services.changing.is_empty() || !wait || Instant::now() >= deadline {
				return services;
			}
			std::thread::sleep(Duration::from_millis(250));
		}
	}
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

fn boot_id() -> Option<String> {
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
}

impl<'a> Watch<'a> {
	/// Record what is about to happen, before anything changes. The second
	/// value is what there is to say about an earlier activation.
	pub fn begin(
		journal: Option<&'a SnapshotStore>,
		planned: &Planned<'_>,
	) -> Result<(Self, Option<String>), String> {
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
			units,
			services: None,
		};
		if let Some(open) = open.filter(|open| open.to == record.to) {
			// Another attempt: the way back is to before the first one.
			record.from.clone_from(&open.from);
			record.generation_before = open.generation_before;
			record.boot_before.clone_from(&open.boot_before);
		}
		if let Some(journal) = journal {
			save(journal, &record)?;
		}
		Ok((
			Watch {
				journal,
				record,
				replaced: earlier,
			},
			notice,
		))
	}

	/// Nothing was changed after all.
	pub fn cancel(self) {
		let Some(journal) = self.journal else {
			return;
		};
		let _ = match &self.replaced {
			Some(record) => save(journal, record),
			None => fs::remove_file(journal.dir().join(RECORD)).map_err(|e| e.to_string()),
		};
	}

	/// Compare the units with what was to happen, and record it. `code` is
	/// that of a failure.
	pub fn finish(mut self, code: Option<&str>) -> Result<Services, String> {
		let complete = code.is_none();
		let services =
			self.record
				.units
				.read(&self.record.current_system, complete, self.changes_units());
		self.record.state = if complete {
			State::Succeeded
		} else {
			State::Failed
		};
		self.record.code = code.map(str::to_owned);
		self.record.services = Some(services.clone());
		if let Some(journal) = self.journal {
			save(journal, &self.record)?;
		}
		Ok(services)
	}

	fn changes_units(&self) -> bool {
		self.record.action != Action::Boot
	}
}

fn baseline(planned: &Planned<'_>, from: Option<&Path>, open: Option<&Baseline>) -> Baseline {
	let unknown = |reason: String| Baseline {
		unknown: Some(reason),
		..Default::default()
	};
	if planned.action == Action::Boot {
		return unknown("installing the boot loader changes no unit".to_owned());
	}
	let program = match units::service_manager(planned.current_system) {
		Ok(program) => program,
		Err(reason) => return unknown(reason),
	};
	let mut before = match show(&program, &[]) {
		Ok(before) => before,
		Err(reason) => return unknown(reason),
	};
	let mut from = from.map(Path::to_owned);
	let mut due = Vec::new();
	if let Some(open) = open.filter(|open| open.unknown.is_none()) {
		// What the earlier activation did not get to is still due.
		due = open.stopped(&before);
		before.extend(open.before.clone());
		from = open.from.clone().or(from);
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
	let comparison = match units::compare(&from, planned.to, &active, planned.tree) {
		Ok(comparison) => comparison,
		Err(e) => return unknown(format!("the units of the two systems cannot be read: {e}")),
	};
	before.retain(|_, unit| unit.is_failed() || unit.fragment.starts_with(FRAGMENTS));
	let mut expected: BTreeMap<String, String> = comparison
		.effects
		.iter()
		.map(|effect| (effect.unit.clone(), effect.action.as_str().to_owned()))
		.collect();
	for unit in due {
		// It is the same in both systems, so nothing else starts it.
		let action = expected.entry(unit).or_default();
		if matches!(action.as_str(), "" | "keep" | "reload") {
			"start".clone_into(action);
		}
	}
	Baseline {
		unknown: None,
		from: Some(from),
		before,
		expected,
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
	let running = record
		.process
		.is_running()
		.then_some(record.process.pid)
		.or_else(|| runs(&record.program))
		.filter(|_| record.state == State::Started);
	if let Some(pid) = running {
		return Condition::Running(pid);
	}
	let runs_new = fs::read_link(&record.current_system).ok().as_ref() == Some(&record.to);
	if !record.same_boot() {
		// Whatever was left of it ended with the reboot.
		let wanted = record.action == Action::Test || runs_new;
		record.services = None;
		record.units = Baseline {
			unknown: Some("the machine was started again since".to_owned()),
			..Default::default()
		};
		return if record.state == State::Succeeded || wanted {
			Condition::Complete
		} else if record.state == State::Started {
			Condition::Interrupted
		} else {
			Condition::Failed
		};
	}
	let services = record.units.read(
		&record.current_system,
		record.state == State::Succeeded,
		false,
	);
	let clean = services.problems.is_empty() && services.unknown.is_none();
	let differ = !services.problems.is_empty();
	record.services = Some(services);
	match record.state {
		State::Started => Condition::Interrupted,
		// The units it failed for were put right since.
		State::Failed
			if clean && runs_new && record.code.as_deref() == Some(codes::SERVICE_ACTIVATION) =>
		{
			Condition::Complete
		}
		State::Failed => Condition::Failed,
		State::Succeeded if differ => Condition::Incomplete,
		State::Succeeded => Condition::Complete,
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
			.args(["--no-ask-password", verb])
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
	fn look_at_data(&mut self) {
		(self.data, self.data_error) = match Leftover::find() {
			Ok(leftover) => (leftover, None),
			Err(message) => (None, Some(message)),
		};
		if self.condition == Condition::Complete {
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
			"services": record.services.as_ref().map(Services::json),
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
				None if services.problems.is_empty() => {
					writeln!(out, "services: as the system wants them")?;
				}
				None => writeln!(out, "services:")?,
			}
			for line in services.lines() {
				writeln!(out, "  {line}")?;
			}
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
	let record = match load(&journal) {
		Ok(Some(record)) => record,
		Ok(None) => return without_record(&args, console, out),
		Err(message) => return fail(console, &message),
	};
	let started = Instant::now();
	let recovery = recover(&args, &journal, record, console);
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
	let leftover = match Leftover::find() {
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
			if !args.dry_run
				&& let Err(message) = data::permitted(options)
					.and_then(|()| leftover.complete(on, &options.current_system))
			{
				return fail(console, &message);
			}
			if !args.dry_run {
				value["data"] = Value::Null;
			}
			let verb = if args.dry_run { "would run" } else { "ran" };
			lines.push(format!("{verb}: {command}"));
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
	console: &mut Console<'_>,
) -> Recovery {
	let options = &args.options;
	let condition = examine(&mut record);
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
	if !matches!(condition, Condition::Running(_)) {
		recovery.look_at_data();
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
	if let Some(message) = recovery.data_error.clone() {
		return recovery.stop(message, None);
	}
	if let Condition::Running(pid) = condition {
		return recovery.stop(
			format!("the activation is still running, as process {pid}; nothing was changed"),
			Some("wait until it is done"),
		);
	}
	if args.choice == Choice::Retry && condition == Condition::Complete {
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
			let done = leftover.complete(on, current_system);
			recovery.condition = Condition::Complete;
			recovery.look_at_data();
			if let Err(message) = done {
				return recovery.stop(message, None);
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
			(_, Some(generation)) if moved => Plan::Rollback(generation),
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
		match leftover.settle(on, current_system) {
			Ok(replaced) => restoration = replaced,
			Err(message) => {
				recovery.look_at_data();
				return recovery.stop(message, None);
			}
		}
	}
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
			let tree = options.builder.tree();
			let question = data::Question {
				target: to,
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
			for warning in prepared.check.warnings() {
				console.notice(true, &warning);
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
						recovery.look_at_data();
						return recovery.stop(message, None);
					}
				}
			}
		}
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
			let report = rebuild::perform_rollback(&request, console);
			report.show(console);
			recovery.snapshot = report.snapshot_id().map(str::to_owned);
			if report.status() == Status::NotApplied {
				return recovery.stop(
					"the rollback was not carried out; nothing was changed",
					None,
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
			if let Some(mut restoration) = restoration.take() {
				let runs = matches!(activated, Ok((_, true)))
					|| fs::read_link(current_system).ok().as_ref() == Some(to);
				for (warning, note) in restoration.conclude(runs, current_system) {
					console.notice(warning, &note);
				}
			}
			match activated {
				Ok((snapshot, _)) => recovery.snapshot = Some(snapshot),
				Err(message) => {
					recovery.look_at_data();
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
		let complete = record.state == State::Succeeded
			|| record.code.as_deref() == Some(codes::SERVICE_ACTIVATION);
		record.services = Some(record.units.read(&record.current_system, complete, true));
	}
	let clean = record
		.services
		.as_ref()
		.is_none_or(|services| services.problems.is_empty());
	if clean && record.code.as_deref() == Some(codes::SERVICE_ACTIVATION) {
		// Only units were wrong, and they are not any more.
		record.state = State::Succeeded;
		record.code = None;
	}
	recovery.condition = match (record.state, clean) {
		(State::Succeeded, true) => Condition::Complete,
		(State::Succeeded, false) => Condition::Incomplete,
		_ => Condition::Failed,
	};
	recovery.look_at_data();
	let saved = save(journal, &record);
	recovery.record = record;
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
	/// snapshot that records it, and whether the program succeeded.
	fn activate(&self, console: &mut Console<'_>) -> Result<(String, bool), String> {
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
		let (watch, _) = Watch::begin(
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
		)?;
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
		watch.finish(code)?;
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
			.map(|record| (record.id, code.is_none()))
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
		baseline
			.assess(&units(now), complete)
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
