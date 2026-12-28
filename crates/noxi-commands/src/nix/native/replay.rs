//! `noxi build-replay`: a shell or a command in the sandbox of a failed build.
use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use noxi_build::replay::{self, Choice, Found, Record};
use noxi_build::settings::BuildSettings;
use noxi_store::DerivedPath;
use serde_json::json;

use super::super::command_store::print_json;
use super::super::expression;
use super::{Arguments, build_dir, local_time};
use crate::cli::{Failure, print_error};

pub(super) const USAGE: &str = "Usage: noxi build-replay [--json] [--rerun | --builder | --phase PHASE | --command COMMAND...] INSTALLABLE|DIRECTORY
       noxi build-replay --prune [--json]

Open a shell in the sandbox of a build that failed: the same mounts,
environment, user, network policy and inputs, in a copy of the build directory
and with the outputs as the build left them. DIRECTORY is a build directory
that '--keep-failed' kept. For an INSTALLABLE, the newest failed build of it
is used; if there is none, it is built now. What the sandbox can reach follows
from the derivation and the settings as they are now.

  --command COMMAND...  run a command instead of a shell
  --rerun               run the failed phase again, on the files as the build
                        left them. Without stdenv, or if a phase before
                        buildPhase failed, run the whole builder
  --builder             run the whole builder again, in an empty directory
  --phase PHASE         run another stdenv phase
  --prune               delete the records and partial outputs of failed builds
                        whose directory is gone from its place, and the copies
                        that replays which were killed left. A record whose
                        directory may only be out of reach stays and is named
  --json                print the output, exit status and differences as JSON

What is known to differ from the sandbox of the build is listed first. The exit
status is that of the command, or 1 if the builder makes no output or stdenv
leaves the phase out. If the failure of the build was not reproduced, the last
line says so.";

/// The record of the failed build `args` name, building it if none is kept.
fn record(args: &mut Arguments) -> Result<Record, Failure> {
	let state_dir = super::locations(&super::super::command_store::open(&args.parsed)?).1;
	let build_dir = build_dir(&args.parsed)?;
	if let [operand] = args.parsed.operands.as_slice()
		&& let directory = std::env::current_dir()?.join(operand)
		&& directory.is_dir()
		&& !args.parsed.has("expr")
		&& !args.parsed.has("file")
	{
		let build_dirs = [build_dir.clone(), state_dir.join("builds")];
		let absent = Record::absent(&directory, &build_dirs);
		let found = match Record::of(&state_dir, &directory) {
			Ok(found) => found,
			// It is only about this directory if a build may have left it.
			Err(_) if absent.is_none() => Found::default(),
			Err(error) => return Err(Failure::Error(error.to_string())),
		};
		if let Some(record) = found.records.into_iter().next() {
			return Ok(record);
		}
		let certain = found
			.skipped
			.iter()
			.find(|skipped| skipped.directory().is_some());
		if let Some(skipped) = certain {
			return Err(Failure::Error(skipped.reason.clone()));
		}
		if let Some(mut reason) = absent {
			if !found.skipped.is_empty() {
				reason += "\nThese records cannot be used, and may be of it:";
				for skipped in &found.skipped {
					reason += &format!("\n  {}", skipped.reason);
				}
			}
			return Err(Failure::Error(reason));
		}
	}
	args.parsed
		.settings
		.set("keep-failed", "true")
		.map_err(|e| e.to_string())?;
	let targets = match expression::targets(&args.parsed)? {
		Ok(targets) => targets,
		Err(_) => {
			return Err(Failure::Error(
				"the installable could not be evaluated".into(),
			));
		}
	};
	let [path] = targets.paths.as_slice() else {
		return Err(Failure::Usage(
			"build-replay needs an installable that is one derivation".into(),
		));
	};
	let drv = match path {
		DerivedPath::Built { drv, .. } => drv.clone(),
		DerivedPath::Opaque(path) if path.name().ends_with(".drv") => path.clone(),
		DerivedPath::Opaque(path) => {
			return Err(Failure::Error(format!(
				"'{}' is not a derivation",
				path.to_absolute_path()
			)));
		}
	};
	let name = drv.to_absolute_path();
	let find =
		|| Record::find(&state_dir, &name).map_err(|error| Failure::Error(error.to_string()));
	let found = find()?;
	let newest = found.records.into_iter().next();
	let mut unusable = 0;
	for skipped in &found.skipped {
		match (&newest, skipped.time()) {
			// An older one would not have been used.
			(Some(record), Some(time)) if time < record.time() => continue,
			// Nor is it known to be of this derivation.
			(Some(_), None) => continue,
			(_, Some(_)) => {
				unusable += 1;
				warn_line!(
					"note: not using the record of a failed build: {}",
					skipped.reason
				);
			}
			(_, None) => warn_line!(
				"note: a record that may be of this derivation is not used: {}",
				skipped.reason
			),
		}
	}
	if let Some(record) = newest {
		return Ok(record);
	}
	let outdated = Record::outdated(&build_dir);
	if outdated > 0 {
		warn_line!(
			"note: not using {} in '{}': earlier versions of noxi left them where the builder could write",
			super::plural(outdated, "record", "records"),
			build_dir.display()
		);
	}
	if unusable > 0 {
		warn_line!("no record of a failed build of '{name}' can be used; building it now");
	} else {
		warn_line!("no failed build of '{name}' is recorded; building it now");
	}
	let start = super::now() as u64;
	match targets.store.build_paths(&[DerivedPath::Built {
		drv,
		outputs: Default::default(),
	}]) {
		Ok(()) => Err(Failure::Error(format!(
			"'{name}' did not fail, so there is no failed sandbox to replay"
		))),
		Err(error) => {
			let error = error.to_string();
			if let Some(record) = find()?.records.into_iter().next() {
				print_error(&super::plain_lines(&error));
				return Ok(record);
			}
			let mut says =
				format!("{error}\n\nThere is no record of the sandbox of this build of '{name}'");
			let others = Record::since(&state_dir, start).unwrap_or_default();
			if let Some(problem) = replay::not_kept(&name) {
				says += &format!(", as it could not be written: {problem}");
			} else if !others.is_empty() {
				says += ". Builds of these derivations failed after it began and left a record:";
				for other in others {
					says += &format!("\n  {other}");
				}
			} else {
				says += &format!(
					" in '{}'. Only a builder that was started and failed on this machine, by noxi or a daemon of noxi, leaves one; which of these was not so is not known.",
					state_dir.display()
				);
			}
			Err(Failure::Error(says))
		}
	}
}

/// Delete what failed builds and replays left that nothing uses any more.
fn prune(args: &Arguments) -> Result<ExitCode, Failure> {
	if !args.parsed.operands.is_empty() {
		return Err(Failure::Usage("'--prune' takes no installable".into()));
	}
	let state_dir = super::locations(&super::super::command_store::open(&args.parsed)?).1;
	let mut directories = vec![
		build_dir(&args.parsed)?,
		state_dir.join("builds"),
		std::env::temp_dir(),
	];
	directories.sort();
	directories.dedup();
	let pruned =
		replay::prune(&state_dir, &directories).map_err(|e| Failure::Error(e.to_string()))?;
	if args.has("json") {
		print_json(
			&args.parsed,
			&json!({
				"deletedRecords": pruned.records,
				"deletedReplays": pruned.replays,
				"bytes": pruned.bytes,
				"failed": pruned.failed,
				"undecided": pruned.undecided,
			}),
		)?;
	} else {
		println!(
			"deleted {} and {}, which took {}",
			super::plural(pruned.records, "record", "records"),
			super::plural(
				pruned.replays,
				"copy of a killed replay",
				"copies of killed replays"
			),
			super::size(pruned.bytes)
		);
		for error in &pruned.failed {
			warn_line!("not deleted: {error}");
		}
		for reason in &pruned.undecided {
			warn_line!("kept: {reason}");
		}
	}
	Ok(if pruned.failed.is_empty() {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

pub(super) fn run(mut args: Arguments) -> Result<ExitCode, Failure> {
	let chosen = ["command", "phase", "rerun", "builder", "prune"]
		.iter()
		.filter(|name| args.has(name))
		.count();
	if chosen > 1 {
		return Err(Failure::Usage(
			"'--command', '--phase', '--rerun', '--builder' and '--prune' exclude each other"
				.into(),
		));
	}
	if args.has("prune") {
		return prune(&args);
	}
	if chosen == 0 && args.has("json") {
		return Err(Failure::Usage(
			"'--json' needs '--command', '--phase', '--rerun' or '--builder'".into(),
		));
	}
	let record = record(&mut args)?;
	// The kept directory's file system has room for a build; a user who may
	// not write there has a temporary directory.
	let beside = record.directory.parent().filter(|parent| {
		tempfile::Builder::new()
			.prefix("noxi-replay-")
			.tempdir_in(parent)
			.is_ok()
	});
	let temporary = beside.map_or_else(std::env::temp_dir, Path::to_owned);
	let error = |error: noxi_build::BuildError| Failure::Error(error.to_string());
	let opened = super::super::command_store::open(&args.parsed)?;
	let settings = BuildSettings::from_settings(&args.parsed.settings);
	let choice = if let Some(command) = args.own.get("command") {
		Choice::Command(command.clone())
	} else if let Some(phase) = args.own.get("phase") {
		Choice::Phase(phase[0].clone())
	} else if args.has("rerun") {
		Choice::Failed
	} else if args.has("builder") {
		Choice::Builder
	} else {
		Choice::Shell
	};
	let replay = replay::prepare(record, &temporary, opened.store.as_ref(), &settings, choice)
		.map_err(error)?;
	let record = replay.record();
	let what = replay.what();
	if args.has("json") {
		let mut output = Vec::new();
		let outcome = replay
			.run(&mut |data| output.extend_from_slice(data))
			.map_err(error)?;
		print_json(
			&args.parsed,
			&json!({
				"drvPath": record.drv_path(),
				"keptDirectory": record.directory.join("build"),
				"failedAt": record.time(),
				"failedPhase": record.phase(),
				"failedStatus": record.ended(),
				"directory": replay.directory(),
				"ran": what,
				"differences": replay.differences(),
				"output": String::from_utf8_lossy(&output),
				"exitCode": outcome.status.code(),
				"status": outcome.status.describe(),
				"missingOutputs": outcome.missing,
				"phaseLeftOut": outcome.skipped,
				// `null` if the status is the same, as the reason may be another.
				"reproduced": outcome.reproduced,
				"outcome": outcome.says,
			}),
		)?;
		return Ok(ExitCode::from(outcome.code()));
	}
	warn_line!("replaying  {}", record.drv_path());
	warn_line!(
		"kept in    {} (this is a copy; changes to it are discarded)",
		record.directory.join("build").display()
	);
	warn_line!(
		"failed     {}, {}",
		local_time(record.time() as i64),
		match record.phase() {
			Some(phase) => format!("and the last phase its builder named is {phase}"),
			None => "in an unknown phase: the builder named none".into(),
		}
	);
	warn_line!("directory  {}", replay.directory().display());
	warn_line!("running    {what}");
	eprintln!("known differences from the build's sandbox:");
	for difference in replay.differences() {
		warn_line!("  - {difference}");
	}
	let mut stdout = std::io::stdout();
	let outcome = replay
		.run(&mut |data| {
			let _ = stdout.write_all(data);
			let _ = stdout.flush();
		})
		.map_err(error)?;
	if !replay.is_shell() {
		warn_line!("{}", outcome.says);
	}
	Ok(ExitCode::from(outcome.code()))
}
