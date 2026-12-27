//! Running a system's `switch-to-configuration` and following its steps.
//!
//! The program is NixOS's own and has no structured output. Its exit status
//! decides whether it succeeded. The step it was in, and the units it acted
//! on, come from the fixed lines it prints ([`Follower::line`] lists them;
//! they are the ones of switch-to-configuration-ng, which kept those of the
//! Perl implementation). A line that is not one of them is passed through,
//! so a program that changes its wording loses the step names and nothing
//! else.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use noxi_events::{ActivityId, ActivityKind, ActivityOutcome, Emitter, Kind, codes};

use crate::progress::Console;
use crate::snapshot::Action;

/// How long output may still arrive once the program has exited. A service
/// it started can hold the pipe open for ever, so end of file is not waited
/// for.
const DRAIN: Duration = Duration::from_millis(300);

/// The exit status for units that could not be started, restarted or
/// reloaded.
const UNITS_FAILED: i32 = 4;
/// The exit status for a failed activation script, unless units failed too.
const SCRIPT_FAILED: i32 = 2;
/// The exit status for an incompatible init.
const REBOOT_REQUIRED: i32 = 100;

/// What an activation did, as far as its program said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Observed {
	/// The last step that began: `bootloader`, `stop-units`,
	/// `activation-script`, `systemd`, `reload-units`, `restart-units`,
	/// `start-units` or `user-units`.
	pub step: Option<&'static str>,
	pub pre_switch_check_failed: bool,
	pub bootloader_failed: bool,
	pub script_failed: bool,
	pub failed_units: Vec<String>,
}

/// The result of running the activation program.
#[derive(Debug)]
pub struct Activation {
	pub status: std::io::Result<ExitStatus>,
	pub observed: Observed,
}

impl Activation {
	pub fn succeeded(&self) -> bool {
		self.status.as_ref().is_ok_and(ExitStatus::success)
	}

	/// The stable code of a failure. The exit status decides first; the
	/// printed lines tell apart what shares status 1.
	pub fn code(&self) -> &'static str {
		let status = self.status.as_ref().ok().and_then(ExitStatus::code);
		let observed = &self.observed;
		match status {
			Some(REBOOT_REQUIRED) => codes::REBOOT_REQUIRED,
			Some(SCRIPT_FAILED) => codes::ACTIVATION_SCRIPT,
			Some(UNITS_FAILED) if observed.script_failed => codes::ACTIVATION_SCRIPT,
			Some(UNITS_FAILED) => codes::SERVICE_ACTIVATION,
			_ if observed.bootloader_failed => codes::BOOTLOADER,
			_ => codes::ACTIVATION_FAILED,
		}
	}
}

/// Follows the program's output.
struct Follower {
	emitter: Arc<Emitter>,
	activity: ActivityId,
	observed: Observed,
}

/// Lines that name units, with the step they begin and the action.
const UNIT_LINES: &[(&str, Option<&str>, &str)] = &[
	("stopping the following units: ", Some("stop-units"), "stop"),
	(
		"reloading the following units: ",
		Some("reload-units"),
		"reload",
	),
	(
		"restarting the following units: ",
		Some("restart-units"),
		"restart",
	),
	(
		"starting the following units: ",
		Some("start-units"),
		"start",
	),
	("NOT restarting the following changed units: ", None, "skip"),
	("the following new units were started: ", None, "started"),
	("warning: the following units failed: ", None, "failed"),
	("would stop the following units: ", None, "would-stop"),
	(
		"would NOT stop the following changed units: ",
		None,
		"would-skip",
	),
	("would reload the following units: ", None, "would-reload"),
	("would restart the following units: ", None, "would-restart"),
	("would start the following units: ", None, "would-start"),
];

impl Follower {
	fn step(&mut self, step: &'static str) {
		if self.observed.step != Some(step) {
			self.observed.step = Some(step);
			self.emitter.info(Kind::ActivityStep {
				activity: self.activity,
				step: step.to_owned(),
			});
		}
	}

	fn failed_unit(&mut self, unit: &str) {
		if !unit.is_empty() && !self.observed.failed_units.iter().any(|seen| seen == unit) {
			self.observed.failed_units.push(unit.to_owned());
		}
	}

	fn line(&mut self, line: &str) {
		for (prefix, step, action) in UNIT_LINES {
			if let Some(units) = line.strip_prefix(prefix) {
				let units: Vec<String> = units.split(", ").map(str::to_owned).collect();
				if let Some(step) = step {
					self.step(step);
				}
				if *action == "failed" {
					for unit in &units {
						self.failed_unit(unit);
					}
				}
				return self.emitter.info(Kind::Units {
					activity: self.activity,
					action: (*action).to_owned(),
					units,
				});
			}
		}
		match line {
			"activating the configuration..." => self.step("activation-script"),
			"restarting systemd..." => self.step("systemd"),
			"Pre-switch checks failed" => self.observed.pre_switch_check_failed = true,
			"Failed to install bootloader" => self.observed.bootloader_failed = true,
			"Failed to run activate script" => self.observed.script_failed = true,
			_ => {
				if line.starts_with("reloading user units for ") {
					self.step("user-units");
				} else if let Some(unit) = ["start", "restart", "reload", "stop"]
					.iter()
					.find_map(|job| line.strip_prefix(&format!("Failed to {job} ")))
					.map(|rest| rest.split(':').next().unwrap_or(rest))
					// Only unit names, not "Failed to stop swapping to ...".
					.filter(|unit| unit.contains('.') && !unit.contains(' '))
				{
					self.failed_unit(unit);
				}
			}
		}
	}
}

/// Run `program switch` with its output going where that of noxi goes.
/// Which units failed is then not known; the status tells that some did.
pub(crate) fn run_quietly(program: &Path) -> Activation {
	Activation {
		status: Command::new(program).arg("switch").status(),
		observed: Observed::default(),
	}
}

/// Run `program ACTION`, sending its output to `console` line by line as it
/// arrives.
pub fn run(
	program: &Path,
	action: Action,
	install_bootloader: bool,
	console: &mut Console<'_>,
) -> Activation {
	let emitter = console.emitter();
	let activity = emitter.activity();
	emitter.info(Kind::ActivityStarted {
		activity,
		parent: None,
		activity_kind: ActivityKind::Activation,
		name: program
			.file_name()
			.unwrap_or(program.as_os_str())
			.to_string_lossy()
			.into_owned(),
		artifact: Some(program.to_string_lossy().into_owned()),
		host: None,
	});
	let mut follower = Follower {
		emitter: emitter.clone(),
		activity,
		observed: Observed::default(),
	};
	if matches!(action, Action::Switch | Action::Boot | Action::Rollback) {
		follower.step("bootloader");
	}
	let verb = if action == Action::Rollback {
		Action::Switch
	} else {
		action
	};
	let status = (|| {
		// One pipe for both streams keeps their lines in order.
		let (reader, writer) = std::io::pipe()?;
		let mut command = Command::new(program);
		command
			.arg(verb.as_str())
			.env(
				"NIXOS_INSTALL_BOOTLOADER",
				if install_bootloader { "1" } else { "0" },
			)
			.stdout(Stdio::from(writer.try_clone()?))
			.stderr(Stdio::from(writer));
		let mut child = command.spawn()?;
		// The command holds the write end.
		drop(command);
		let (sender, lines) = channel::<String>();
		std::thread::spawn(move || {
			let mut reader = BufReader::new(reader);
			let mut line = Vec::new();
			while let Ok(1..) = reader.by_ref().read_until(b'\n', &mut line) {
				let text = String::from_utf8_lossy(&line);
				if sender.send(text.trim_end_matches('\n').to_owned()).is_err() {
					break;
				}
				line.clear();
			}
		});
		let mut exited = None;
		let mut deadline = None;
		loop {
			if exited.is_none() {
				exited = child.try_wait()?;
				deadline = exited.map(|_| std::time::Instant::now() + 10 * DRAIN);
			}
			if deadline.is_some_and(|deadline| std::time::Instant::now() > deadline) {
				break;
			}
			match lines.recv_timeout(DRAIN) {
				Ok(line) => {
					emitter.info(Kind::Output {
						activity,
						line: line.clone(),
					});
					follower.line(&line);
					console.drain();
				}
				Err(RecvTimeoutError::Disconnected) => break,
				// Quiet since the exit.
				Err(RecvTimeoutError::Timeout) if exited.is_some() => break,
				Err(RecvTimeoutError::Timeout) => {}
			}
		}
		match exited {
			Some(status) => Ok(status),
			None => child.wait(),
		}
	})();
	let activation = Activation {
		status,
		observed: follower.observed,
	};
	emitter.info(Kind::ActivityFinished {
		activity,
		outcome: if activation.succeeded() {
			ActivityOutcome::Succeeded
		} else {
			ActivityOutcome::Failed
		},
		log: None,
	});
	console.drain();
	activation
}

#[cfg(test)]
mod tests {
	use std::os::unix::process::ExitStatusExt;

	use super::*;

	fn follow(lines: &[&str], code: i32) -> Activation {
		let mut follower = Follower {
			emitter: Arc::new(Emitter::null()),
			activity: ActivityId(1),
			observed: Observed::default(),
		};
		for line in lines {
			follower.line(line);
		}
		Activation {
			status: Ok(ExitStatus::from_raw(code << 8)),
			observed: follower.observed,
		}
	}

	#[test]
	fn failures_have_the_code_of_the_step_that_failed() {
		let bootloader = follow(
			&["updating GRUB 2 menu...", "Failed to install bootloader"],
			1,
		);
		assert_eq!(bootloader.code(), codes::BOOTLOADER);
		let units = follow(
			&[
				"stopping the following units: a.service",
				"activating the configuration...",
				"starting the following units: a.service, b.timer",
				"Failed to start a.service",
				"warning: the following units failed: a.service, c.service",
			],
			4,
		);
		assert_eq!(units.code(), codes::SERVICE_ACTIVATION);
		assert_eq!(units.observed.step, Some("start-units"));
		assert_eq!(units.observed.failed_units, ["a.service", "c.service"]);
		assert_eq!(
			follow(&["Failed to run activate script"], 2).code(),
			codes::ACTIVATION_SCRIPT
		);
		assert_eq!(follow(&[], 100).code(), codes::REBOOT_REQUIRED);
		// Not a unit, and no line that names a step.
		let other = follow(&["Failed to stop swapping to /dev/sda2: busy"], 1);
		assert_eq!(other.code(), codes::ACTIVATION_FAILED);
		assert!(other.observed.failed_units.is_empty());
	}
}
