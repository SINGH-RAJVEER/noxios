//! `noxi build-replay`: a shell or a command in the sandbox of a failed build.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nix_compat::store_path::StorePath;
use noxi_build::replay::{self, Allowed, Program, Record};
use noxi_build::settings::BuildSettings;
use noxi_store::DerivedPath;
use serde_json::json;

use super::super::command_store::print_json;
use super::super::expression;
use super::{Arguments, build_dir, local_time};
use crate::cli::{Failure, print_error};

pub(super) const USAGE: &str = "Usage: noxi build-replay [--json] [--rerun | --phase PHASE | --command COMMAND...] INSTALLABLE|DIRECTORY

Open a shell in the sandbox of a build that failed: the same mounts,
environment, user, network policy and inputs, in a copy of the build directory
and with the outputs as the build left them. DIRECTORY is a build directory
that '--keep-failed' kept. For an INSTALLABLE, the newest failed build of it
is used; if there is none, it is built now.

  --command COMMAND...  run a command instead of a shell
  --rerun               run the failed phase again, or the whole builder of a
                        derivation without stdenv
  --phase PHASE         run another stdenv phase
  --json                print the output, exit status and differences as JSON

What differs from the sandbox of the build is listed first. The exit status is
that of the command.";

/// The record of the failed build `args` name, building it if none is kept.
fn record(args: &mut Arguments) -> Result<Record, Failure> {
	if let [operand] = args.parsed.operands.as_slice()
		&& let directory = std::env::current_dir()?.join(operand)
		&& directory.is_dir()
		&& !args.parsed.has("expr")
		&& !args.parsed.has("file")
		&& Record::kept_in(&directory).is_some()
	{
		return Record::read(&directory).map_err(|e| Failure::Error(e.to_string()));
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
	let build_dir = build_dir(&args.parsed)?;
	let newest = || -> Result<Option<Record>, Failure> {
		Ok(Record::find(&build_dir, &name)
			.map_err(|e| Failure::Error(e.to_string()))?
			.into_iter()
			.next())
	};
	if let Some(record) = newest()? {
		return Ok(record);
	}
	eprintln!("no failed build of '{name}' is kept; building it now");
	match targets.store.build_paths(&[DerivedPath::Built {
		drv,
		outputs: Default::default(),
	}]) {
		Ok(()) => Err(Failure::Error(format!(
			"'{name}' did not fail, so there is no failed sandbox to replay"
		))),
		Err(error) => {
			let error = error.to_string();
			match newest()? {
				Some(record) => {
					print_error(&error);
					Ok(record)
				}
				None => Err(Failure::Error(format!(
					"{error}\n\nThe build left no record of its sandbox in '{}': it failed before its builder ran, a dependency failed, or a daemon other than noxi's ran it.",
					build_dir.display()
				))),
			}
		}
	}
}

pub(super) fn run(mut args: Arguments) -> Result<ExitCode, Failure> {
	let chosen = ["command", "phase", "rerun"]
		.iter()
		.filter(|name| args.has(name))
		.count();
	if chosen > 1 {
		return Err(Failure::Usage(
			"'--command', '--phase' and '--rerun' exclude each other".into(),
		));
	}
	if chosen == 0 && args.has("json") {
		return Err(Failure::Usage(
			"'--json' needs '--command', '--phase' or '--rerun'".into(),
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
	let allowed = allowed(&args, &record)?;
	let replay = replay::prepare(record, &temporary, &allowed).map_err(error)?;
	let record = replay.record();
	let program = if let Some(command) = args.own.get("command") {
		Program::Command(command.clone())
	} else if let Some(phase) = args.own.get("phase") {
		Program::Phase(phase[0].clone())
	} else if args.has("rerun") {
		replay.failed_phase()
	} else {
		Program::Shell
	};
	let what = match &program {
		Program::Shell => format!(
			"shell {}",
			replay.shell().unwrap_or("(the sandbox has none)")
		),
		Program::Command(command) => command.join(" "),
		Program::Phase(phase) => format!("phase {phase}"),
		Program::Builder => "the derivation's builder".into(),
	};
	if args.has("json") {
		let mut output = Vec::new();
		let status = replay
			.run(&program, &mut |data| output.extend_from_slice(data))
			.map_err(error)?;
		print_json(
			&args.parsed,
			&json!({
				"drvPath": record.drv_path(),
				"keptDirectory": record.directory.join("build"),
				"failedAt": record.time(),
				"failedPhase": record.phase(),
				"directory": replay.directory(),
				"ran": what,
				"differences": replay.differences,
				"output": String::from_utf8_lossy(&output),
				"exitCode": status.code(),
				"status": status.describe(),
			}),
		)?;
		return Ok(exit_code(&status));
	}
	eprintln!("replaying  {}", record.drv_path());
	eprintln!(
		"kept in    {} (this is a copy; changes to it are discarded)",
		record.directory.join("build").display()
	);
	eprintln!(
		"failed     {}, {}",
		local_time(record.time() as i64),
		match record.phase() {
			Some(phase) => format!("in {phase}"),
			None => "in an unknown phase: the builder named none".into(),
		}
	);
	eprintln!("directory  {}", replay.directory().display());
	eprintln!("running    {what}");
	eprintln!("differences from the build's sandbox:");
	for difference in &replay.differences {
		eprintln!("  - {difference}");
	}
	let mut stdout = std::io::stdout();
	let status = replay
		.run(&program, &mut |data| {
			let _ = stdout.write_all(data);
			let _ = stdout.flush();
		})
		.map_err(error)?;
	if !matches!(program, Program::Shell) {
		eprintln!("{what} {}", status.describe());
	}
	Ok(exit_code(&status))
}

/// What the sandbox of `record` may have, by its derivation and the settings.
fn allowed(args: &Arguments, record: &Record) -> Result<Allowed, Failure> {
	let opened = super::super::command_store::open(&args.parsed)?;
	let (real_store, _) = super::locations(&opened);
	let drv = StorePath::from_absolute_path(record.drv_path().as_bytes())
		.map_err(|e| Failure::Error(format!("the record names no derivation: {e}")))?;
	let network = match opened.store.read_build_derivation(&drv) {
		Ok(derivation) => derivation.is_fixed() || derivation.is_impure(),
		Err(_) => false,
	};
	let settings = BuildSettings::from_settings(&args.parsed.settings);
	let mut host: Vec<(PathBuf, PathBuf)> = settings
		.sandbox_paths
		.iter()
		.map(|path| (PathBuf::from(&path.target), PathBuf::from(&path.source)))
		.collect();
	if network
		&& let Some(file) = settings
			.ca_file()
			.and_then(|file| fs::canonicalize(file).ok())
	{
		host.push((PathBuf::from("/etc/ssl/certs/ca-certificates.crt"), file));
	}
	Ok(Allowed {
		network,
		host,
		real_store,
	})
}

fn exit_code(status: &noxi_build::sandbox::ExitStatus) -> ExitCode {
	ExitCode::from(status.code().unwrap_or(1))
}
