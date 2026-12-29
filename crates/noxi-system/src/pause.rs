//! Stopping units while the data they use is worked on, and starting them
//! again.
//!
//! Two rules hold wherever this is used:
//!
//! - Data is copied or exchanged only while every unit that uses it is known
//!   to be stopped. A name is worth nothing until the service manager has
//!   said which unit it stands for ([`resolve`]), and a unit it says nothing
//!   about is not one that is stopped ([`Stopped::check`]). The sockets,
//!   timers and paths that would start one meanwhile are stopped with it.
//! - What was stopped, directly or along with a unit it depends on, is
//!   started again or named. The names are in [`Paused`], on disk, before
//!   the first unit stops, and a name leaves it only when its unit runs, did
//!   its work, or is not in the system any more. That covers a failure, a
//!   signal ([`Guard`]), a noxi that was killed, and a disk without space.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{self, Read as _};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, ExitCode, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::recovery::{self, Unit, Units};

/// How long a unit that was started is given to fail. `Type=simple` counts
/// as started before its program ran, and systemd waits 100 ms by default
/// before it starts one that failed again.
const LOOK_AGAIN: Duration = Duration::from_millis(300);
/// How long one that failed once has to run then.
const LOOK_LONGER: Duration = Duration::from_secs(1);

// Signals.

/// The signal that arrived while a guard was held, or 0.
static RECEIVED: AtomicI32 = AtomicI32::new(0);
/// One that ended a command, which is raised once the command has said what
/// it did.
static ENDS: AtomicI32 = AtomicI32::new(0);
static HELD: Mutex<Held> = Mutex::new(Held {
	depth: 0,
	before: Vec::new(),
});

struct Held {
	depth: usize,
	/// The actions that are put back.
	before: Vec<(libc::c_int, libc::sigaction)>,
}

extern "C" fn note(signal: libc::c_int) {
	RECEIVED.store(signal, Ordering::Relaxed);
}

/// While this is held, SIGINT, SIGTERM and SIGHUP do not end noxi but the
/// work it is doing, so that the units it stopped are started again.
#[derive(Debug)]
pub(crate) struct Guard(());

impl Guard {
	pub fn hold() -> Self {
		let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
		held.depth += 1;
		if held.depth == 1 {
			for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
				// SAFETY: the structures are valid for the calls, and the
				// handler only stores to an atomic.
				unsafe {
					let mut before: libc::sigaction = std::mem::zeroed();
					if libc::sigaction(signal, std::ptr::null(), &mut before) != 0
						|| before.sa_sigaction == libc::SIG_IGN
					{
						continue;
					}
					let mut action: libc::sigaction = std::mem::zeroed();
					action.sa_sigaction = note as extern "C" fn(libc::c_int) as usize;
					libc::sigemptyset(&mut action.sa_mask);
					if libc::sigaction(signal, &action, std::ptr::null_mut()) == 0 {
						held.before.push((signal, before));
					}
				}
			}
		}
		Guard(())
	}
}

impl Drop for Guard {
	fn drop(&mut self) {
		let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
		held.depth -= 1;
		if held.depth > 0 {
			return;
		}
		for (signal, before) in held.before.drain(..) {
			// SAFETY: this is the action `sigaction` returned.
			unsafe { libc::sigaction(signal, &before, std::ptr::null_mut()) };
		}
		let signal = RECEIVED.swap(0, Ordering::Relaxed);
		if signal != 0 {
			ENDS.store(signal, Ordering::Relaxed);
		}
	}
}

/// While this is held, a signal waits: it is for what cleans up after one.
pub(crate) struct Shield(());

static SHIELDS: AtomicI32 = AtomicI32::new(0);

impl Shield {
	pub fn hold() -> Self {
		SHIELDS.fetch_add(1, Ordering::Relaxed);
		Shield(())
	}
}

impl Drop for Shield {
	fn drop(&mut self) {
		SHIELDS.fetch_sub(1, Ordering::Relaxed);
	}
}

/// Whether the work has to end because of a signal.
pub(crate) fn interrupted() -> Result<(), String> {
	if SHIELDS.load(Ordering::Relaxed) > 0 {
		return Ok(());
	}
	let signal = match RECEIVED.load(Ordering::Relaxed) {
		0 => ENDS.load(Ordering::Relaxed),
		signal => signal,
	};
	let name = match signal {
		0 => return Ok(()),
		libc::SIGINT => "SIGINT",
		libc::SIGHUP => "SIGHUP",
		_ => "SIGTERM",
	};
	Err(format!("interrupted by {name}"))
}

/// Run a command to its end. A signal that ended its work then ends noxi as
/// it does any other program, which a shell that started it can see.
pub fn interruptible(command: impl FnOnce() -> ExitCode) -> ExitCode {
	let code = command();
	let signal = ENDS.swap(0, Ordering::Relaxed);
	if signal != 0 {
		// SAFETY: raising a signal in this process, with its default action.
		unsafe {
			libc::signal(signal, libc::SIG_DFL);
			libc::raise(signal);
		}
	}
	code
}

/// Run a program until it ends or a signal arrives. It is in a process group
/// of its own, so Ctrl-C reaches noxi only, and it does not outlive noxi: it
/// must not go on writing when the service runs again.
pub(crate) fn run(command: &mut Command) -> io::Result<Output> {
	command
		.env("LC_ALL", "C")
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::piped())
		.process_group(0);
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
	let mut child = command.spawn()?;
	let mut pipe = child.stderr.take();
	let reader = std::thread::spawn(move || {
		let mut text = Vec::new();
		if let Some(pipe) = &mut pipe {
			let _ = pipe.read_to_end(&mut text);
		}
		text
	});
	let status = loop {
		if let Some(status) = child.try_wait()? {
			break status;
		}
		if interrupted().is_err() {
			child.kill()?;
			break child.wait()?;
		}
		std::thread::sleep(Duration::from_millis(5));
	};
	Ok(Output {
		status,
		stdout: Vec::new(),
		stderr: reader.join().unwrap_or_default(),
	})
}

// Names.

/// The kinds of units that have a name of their own in a unit file.
const KINDS: [&str; 11] = [
	"service",
	"socket",
	"timer",
	"path",
	"target",
	"mount",
	"automount",
	"swap",
	"slice",
	"scope",
	"device",
];

/// The name with its kind, as `systemctl` completes it.
fn complete(name: &str) -> Result<String, &'static str> {
	if name.is_empty() {
		return Err("is not the name of a unit");
	}
	if !name
		.chars()
		.all(|c| c.is_ascii_alphanumeric() || ":_.\\@-".contains(c))
		|| name.starts_with('-')
	{
		return Err("is not the name of a unit");
	}
	let name = match name.rsplit_once('.') {
		Some((_, kind)) if KINDS.contains(&kind) => name.to_owned(),
		_ => format!("{name}.service"),
	};
	if name.contains("@.") {
		return Err("is a template; name the units made from it");
	}
	Ok(name)
}

/// Whether `systemctl` can be asked for it.
pub(crate) fn is_name(name: &str) -> bool {
	complete(name).is_ok_and(|complete| complete == name)
}

/// The units that declared names stand for, by the service they are of.
/// `defined` says whether a unit that the service manager does not know is
/// one of another system all the same, where it was or will be.
///
/// systemd answers with the unit's own name, whichever of its names it was
/// asked for, and says `not-found` of a name that means nothing.
pub(crate) fn resolve(
	program: &OsString,
	declared: &BTreeMap<String, Vec<String>>,
	defined: &dyn Fn(&str) -> bool,
) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
	let mut names = BTreeMap::new();
	for (service, units) in declared {
		if units.is_empty() {
			return Err(format!(
				"the declaration of {service} names no unit, so it is not known what uses the data"
			));
		}
		for unit in units {
			let name = complete(unit).map_err(|why| {
				format!("the declaration of {service} names the unit '{unit}', which {why}")
			})?;
			names.insert(unit, name);
		}
	}
	let asked: Vec<&String> = names.values().collect();
	let states = recovery::show(program, &asked)?;
	let mut found = BTreeMap::new();
	for (service, units) in declared {
		let mut ids = BTreeSet::new();
		for unit in units {
			let name = &names[unit];
			let known = states
				.iter()
				.find(|(id, state)| *id == name || state.names.contains(name));
			ids.insert(match known {
				Some((id, state)) if state.loaded || state.is_active() => id.clone(),
				Some(_) if defined(name) => name.clone(),
				Some(_) => {
					return Err(format!(
						"the declaration of {service} names the unit {name}, which systemd does not know"
					));
				}
				None => return Err(format!("systemd does not say which unit {name} is")),
			});
		}
		found.insert(service.clone(), ids);
	}
	Ok(found)
}

// Stopping and starting.

/// Whether the unit is known not to run.
fn is_stopped(unit: &Unit) -> bool {
	matches!(unit.state.as_str(), "inactive" | "failed")
}

/// The units noxi stopped, and the backup it was making. This is on disk
/// before they stop, so they are started again even when noxi is killed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Paused {
	pub version: u32,
	pub units: BTreeSet<String>,
	/// The incomplete copy, in the directory of the backups.
	pub partial: Option<String>,
	/// Those that were asked to start and do not run, with what is wrong.
	#[serde(default)]
	pub broken: BTreeMap<String, String>,
}

impl Paused {
	pub fn is_empty(&self) -> bool {
		self.units.is_empty() && self.partial.is_none()
	}

	/// Start the units, except those that run and those the system does not
	/// have any more. Those that do not run afterwards stay, in
	/// [`Paused::broken`] too.
	pub fn start(&mut self, program: &OsString) -> Result<(), String> {
		self.broken = start(program, &self.units)?;
		self.units = self.broken.keys().cloned().collect();
		Ok(())
	}

	/// Leave out what needs nothing any more.
	pub fn settle(&mut self, program: &OsString) -> Result<(), String> {
		if self.units.is_empty() {
			return Ok(());
		}
		let names: Vec<&String> = self.units.iter().collect();
		let states = recovery::show(program, &names)?;
		self.units
			.retain(|unit| states.get(unit).is_none_or(is_due));
		self.broken.retain(|unit, _| self.units.contains(unit));
		Ok(())
	}
}

/// Say which units do not run, and why.
pub(crate) fn describe(broken: &BTreeMap<String, String>) -> String {
	broken
		.iter()
		.map(|(unit, why)| format!("{unit} does not run again: {why}"))
		.collect::<Vec<_>>()
		.join("; ")
}

/// Whether a unit that was stopped still has to be started. One that is
/// masked or gone is not the system's any more.
fn is_due(unit: &Unit) -> bool {
	unit.loaded
		&& !unit.masked
		&& (!unit.is_active() || unit.is_failed() || unit.state == "deactivating")
}

/// Start `units` and return those that do not run afterwards.
fn start(program: &OsString, units: &BTreeSet<String>) -> Result<BTreeMap<String, String>, String> {
	if units.is_empty() {
		return Ok(BTreeMap::new());
	}
	let names: Vec<&String> = units.iter().collect();
	let states = match recovery::show(program, &names) {
		Ok(states) => states,
		Err(e) => {
			// It may still take orders. Nothing is known of the result.
			let all: Vec<String> = units.iter().cloned().collect();
			let _ = systemctl(program, "start", &all);
			return Err(format!(
				"it is not known whether {} run again: {e}",
				all.join(", ")
			));
		}
	};
	// A socket is refused once its service runs, so what triggers a service
	// comes before it.
	let is_service = |unit: &String| unit.ends_with(".service");
	let mut due: Vec<String> = units
		.iter()
		.filter(|unit| states.get(*unit).is_none_or(is_due))
		.cloned()
		.collect();
	due.sort_by_key(is_service);
	if due.is_empty() {
		return Ok(BTreeMap::new());
	}
	let names: Vec<&String> = due.iter().collect();
	let mut started = systemctl(program, "start", &due);
	if started.is_err() {
		// systemd counts what noxi starts, too, and refuses a unit that is
		// started often, until that is forgotten.
		let states = recovery::show(program, &names)?;
		let refused: Vec<String> = due
			.iter()
			.filter(|unit| {
				states
					.get(*unit)
					.is_some_and(|state| state.result == "start-limit-hit")
			})
			.cloned()
			.collect();
		if !refused.is_empty() {
			systemctl(program, "reset-failed", &refused)?;
			started = systemctl(program, "start", &due);
		}
	}
	std::thread::sleep(LOOK_AGAIN);
	let mut states = recovery::show(program, &names)?;
	// Counted from when they were started just now.
	let restarts: BTreeMap<&String, u64> = due
		.iter()
		.filter_map(|unit| Some((unit, states.get(unit)?.restarts)))
		.filter(|(_, restarts)| *restarts > 0)
		.collect();
	if !restarts.is_empty() {
		std::thread::sleep(LOOK_LONGER);
		states = recovery::show(program, &names)?;
	}
	// A socket is refused while its service runs, which something else can
	// have started. The service is given its socket then.
	let without: BTreeSet<&String> = names
		.iter()
		.copied()
		.filter(|unit| unit.ends_with(".socket") && states.get(*unit).is_some_and(is_due))
		.collect();
	let running: Vec<String> = states
		.iter()
		.filter(|(_, state)| {
			state.state == "active" && state.triggers.iter().any(|unit| without.contains(unit))
		})
		.map(|(name, _)| name.clone())
		.collect();
	if started.is_err() && !running.is_empty() {
		systemctl(program, "stop", &running)?;
		let mut all: Vec<String> = due.iter().chain(&running).cloned().collect();
		all.sort_by_key(is_service);
		all.dedup();
		started = systemctl(program, "start", &all);
		std::thread::sleep(LOOK_AGAIN);
		states = recovery::show(program, &names)?;
	}
	let complaint = started.as_ref().err().cloned().unwrap_or_default();
	Ok(due
		.iter()
		.filter_map(|unit| {
			let why = match states.get(unit) {
				None => "systemd says nothing about it".to_owned(),
				Some(state) if !state.loaded || state.masked => return None,
				Some(state)
					if restarts
						.get(unit)
						.is_some_and(|before| state.restarts > *before) =>
				{
					format!("{}, started again and again", recovery::describe(state))
				}
				Some(state) if state.is_failed() => recovery::describe(state),
				// It did its work and ended, or a condition was not met,
				// unless `systemctl` complained about it.
				Some(state) if is_stopped(state) && complaint.contains(unit.as_str()) => {
					complaint.clone()
				}
				Some(_) => return None,
			};
			Some((unit.clone(), why))
		})
		.collect())
}

pub(crate) fn systemctl(program: &OsString, verb: &str, units: &[String]) -> Result<(), String> {
	if units.is_empty() {
		return Ok(());
	}
	// Not killed by a signal to noxi, nor by the terminal: it may be what
	// starts the units again.
	let output = Command::new(program)
		.args(["--no-ask-password", verb, "--"])
		.args(units)
		.env("LC_ALL", "C")
		.stdin(Stdio::null())
		.process_group(0)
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

/// The active units that would start one of `units`: its sockets, timers and
/// paths, also while it does not run itself.
fn triggers(states: &Units, units: &BTreeSet<String>) -> BTreeSet<String> {
	units
		.iter()
		.filter_map(|unit| states.get(unit))
		.flat_map(|unit| &unit.triggers)
		.filter(|unit| states.get(*unit).is_some_and(Unit::is_active))
		.cloned()
		.collect()
}

/// The active units that systemd stops along with `units`.
fn along(states: &Units, units: &BTreeSet<String>) -> BTreeSet<String> {
	let mut found = BTreeSet::new();
	let mut queue: Vec<&String> = units.iter().collect();
	while let Some(unit) = queue.pop() {
		for dependent in states.get(unit).into_iter().flat_map(|it| &it.dependents) {
			if !units.contains(dependent)
				&& states.get(dependent).is_some_and(Unit::is_active)
				&& found.insert(dependent.clone())
			{
				queue.push(dependent);
			}
		}
	}
	found
}

/// Where [`Paused`] is kept.
pub(crate) trait Keep {
	fn save(&self, paused: &Paused) -> Result<(), String>;
}

/// The units of services, stopped while their data is copied or replaced.
pub(crate) struct Stopped {
	program: OsString,
	/// What uses the data.
	units: BTreeSet<String>,
	/// Those that ran, and those that went down with them.
	ran: BTreeSet<String>,
	pub paused: Paused,
	_guard: Guard,
}

impl Stopped {
	/// Stop those of `units` that run, which are the service manager's own
	/// names from [`resolve`]. What was stopped before and not started again
	/// is started with them.
	pub fn stop(
		keep: &dyn Keep,
		program: OsString,
		units: &BTreeSet<String>,
		mut paused: Paused,
	) -> Result<Self, String> {
		let guard = Guard::hold();
		let names: Vec<&String> = units.iter().collect();
		let states = recovery::show(&program, &names)?;
		let mut units = units.clone();
		units.extend(triggers(&states, &units));
		let running: BTreeSet<String> = units
			.iter()
			.filter(|unit| states.get(*unit).is_some_and(Unit::is_active))
			.cloned()
			.collect();
		let mut ran = along(&states, &running);
		ran.extend(running.iter().cloned());
		paused.units.extend(ran.iter().cloned());
		for unit in &ran {
			paused.broken.remove(unit);
		}
		keep.save(&paused)?;
		let stopped = Stopped {
			program,
			units,
			ran,
			paused,
			_guard: guard,
		};
		let running: Vec<String> = running.into_iter().collect();
		let done = systemctl(&stopped.program, "stop", &running).and_then(|()| stopped.check());
		if let Err(e) = done {
			return Err(match stopped.release(keep) {
				Ok(()) => e,
				Err(other) => format!("{e}; {other}"),
			});
		}
		Ok(stopped)
	}

	/// Whether all of them are known to be stopped.
	pub fn check(&self) -> Result<(), String> {
		if self.units.is_empty() {
			return Ok(());
		}
		let names: Vec<&String> = self.units.iter().collect();
		let states = recovery::show(&self.program, &names)?;
		let (mut running, mut unknown) = (Vec::new(), Vec::new());
		for unit in &self.units {
			match states.get(unit) {
				Some(state) if is_stopped(state) => {}
				Some(_) => running.push(unit.as_str()),
				None => unknown.push(unit.as_str()),
			}
		}
		if !running.is_empty() {
			return Err(format!(
				"{} started while the data was worked on, and not by a socket or timer of its own",
				running.join(", ")
			));
		}
		if !unknown.is_empty() {
			return Err(format!(
				"systemd does not say whether {} is stopped",
				unknown.join(", ")
			));
		}
		Ok(())
	}

	/// Stop what was started since by something that noxi does not know.
	/// Returns those units, which used the data while it was replaced.
	pub fn again(&self) -> Result<Vec<String>, String> {
		if self.check().is_ok() {
			return Ok(Vec::new());
		}
		let names: Vec<&String> = self.units.iter().collect();
		let states = recovery::show(&self.program, &names)?;
		let running: Vec<String> = self
			.units
			.iter()
			.filter(|unit| states.get(*unit).is_some_and(Unit::is_active))
			.cloned()
			.collect();
		systemctl(&self.program, "stop", &running)?;
		self.check()?;
		Ok(running)
	}

	/// Nothing was changed: start what ran right before, and no more. What
	/// was down already stays down and written down, because the data can be
	/// half way from an earlier attempt.
	pub fn release(mut self, keep: &dyn Keep) -> Result<(), String> {
		let broken = start(&self.program, &self.ran)?;
		self.paused
			.units
			.retain(|unit| !self.ran.contains(unit) || broken.contains_key(unit));
		self.paused.broken.extend(broken.clone());
		// It names more of them when it cannot be written, never less.
		let _ = keep.save(&self.paused);
		if broken.is_empty() {
			Ok(())
		} else {
			Err(describe(&broken))
		}
	}

	/// Start them again. It is an error when one that ran does not; one that
	/// was down before stays in [`Paused`].
	pub fn start(&mut self, keep: &dyn Keep) -> Result<(), String> {
		self.paused.start(&self.program)?;
		// A disk without space does not keep them from running. What is
		// saved names more units then, never less.
		let saved = keep.save(&self.paused);
		let broken: BTreeMap<String, String> = self
			.paused
			.broken
			.iter()
			.filter(|(unit, _)| self.ran.contains(*unit))
			.map(|(unit, why)| (unit.clone(), why.clone()))
			.collect();
		if broken.is_empty() {
			// The copy that takes the space is removed next.
			return if self.paused.partial.is_some() {
				Ok(())
			} else {
				saved
			};
		}
		Err(describe(&broken))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_are_completed_as_systemctl_does_and_options_are_not_names() {
		assert_eq!(complete("app").as_deref(), Ok("app.service"));
		assert_eq!(complete("app.socket").as_deref(), Ok("app.socket"));
		assert_eq!(complete("app-1.2").as_deref(), Ok("app-1.2.service"));
		assert_eq!(complete("app@one").as_deref(), Ok("app@one.service"));
		assert_eq!(
			complete("dev-disk\\x2dby.mount").as_deref(),
			Ok("dev-disk\\x2dby.mount")
		);
		for wrong in [
			"",
			"--root=/x",
			"app*",
			"a b",
			"/var/lib/app",
			"app@.service",
		] {
			assert!(complete(wrong).is_err(), "{wrong}");
		}
	}
}
