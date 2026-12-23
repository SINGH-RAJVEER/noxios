//! `noxi system deploy`: switch another machine to a system, and have it
//! switch back by itself if it cannot be reached afterwards.
//!
//! The system is built here, copied there, and activated there by
//! `noxi system switch` under the protocol in [`crate::confirm`]. The
//! activation runs as a transient systemd unit, so it survives the loss of
//! the connection that started it.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use noxi_store::profiles;

use crate::confirm::{self, Status};
use crate::snapshot::DEFAULT_PROFILE;

pub const USAGE: &str = "usage: noxi system deploy --target-host [USER@]HOST [--flake PATH[#HOST] | --file PATH [--attr ATTR] | --store-path PATH] [--profile PATH] [--confirm-timeout SECONDS] [--activation-timeout SECONDS] [--remote-noxi PATH] [--sudo] [--no-copy] [--ssh-option OPTION]...";

/// Where the target keeps the state of a deployment. Only root writes here,
/// so only root can confirm.
const STATE_ROOT: &str = "/run/noxi-deploy";
/// The program that reaches the target instead of `ssh`.
const SSH_ENV: &str = "NOXI_SSH";
/// The program that detaches the activation instead of `systemd-run`.
const SYSTEMD_RUN_ENV: &str = "NOXI_SYSTEMD_RUN";
/// Where the target keeps deployment state instead of [`STATE_ROOT`].
const STATE_ENV: &str = "NOXI_DEPLOY_STATE";

struct Deploy {
	host: String,
	source: Vec<String>,
	store_path: Option<String>,
	profile: String,
	confirm_timeout: Duration,
	activation_timeout: Duration,
	remote_noxi: Option<String>,
	sudo: bool,
	copy: bool,
	ssh_options: Vec<String>,
}

fn parse(args: &[String]) -> Result<Deploy, String> {
	let mut deploy = Deploy {
		host: String::new(),
		source: Vec::new(),
		store_path: None,
		profile: DEFAULT_PROFILE.into(),
		confirm_timeout: Duration::from_secs(30),
		activation_timeout: Duration::from_secs(600),
		remote_noxi: None,
		sudo: false,
		copy: true,
		ssh_options: Vec::new(),
	};
	let mut args = args.iter();
	while let Some(arg) = args.next() {
		let mut value = || {
			args.next()
				.cloned()
				.ok_or_else(|| format!("'{arg}' needs a value"))
		};
		let seconds = |text: String| {
			text.parse()
				.ok()
				.filter(|seconds| *seconds > 0)
				.map(Duration::from_secs)
				.ok_or_else(|| format!("'{text}' is not a number of seconds"))
		};
		match arg.as_str() {
			"--target-host" => deploy.host = value()?,
			"--flake" | "--file" | "--attr" => {
				let value = value()?;
				deploy.source.extend([arg.clone(), value]);
			}
			"--store-path" => deploy.store_path = Some(value()?),
			"--profile" => deploy.profile = value()?,
			"--confirm-timeout" => deploy.confirm_timeout = seconds(value()?)?,
			"--activation-timeout" => deploy.activation_timeout = seconds(value()?)?,
			"--remote-noxi" => deploy.remote_noxi = Some(value()?),
			"--sudo" => deploy.sudo = true,
			"--no-copy" => deploy.copy = false,
			"--ssh-option" => deploy.ssh_options.push(value()?),
			other => return Err(format!("unrecognised argument '{other}'")),
		}
	}
	if deploy.host.is_empty() || deploy.host.starts_with('-') {
		return Err("name the machine with --target-host".into());
	}
	if deploy.store_path.is_some() && !deploy.source.is_empty() {
		return Err("--store-path takes no --flake, --file or --attr".into());
	}
	Ok(deploy)
}

/// One word of a command the target's shell reads.
fn quote(word: &str) -> String {
	format!("'{}'", word.replace('\'', r"'\''"))
}

fn from_env(name: &str, default: &str) -> String {
	std::env::var(name)
		.ok()
		.filter(|value| !value.is_empty())
		.unwrap_or_else(|| default.to_owned())
}

impl Deploy {
	/// `words` run on the target. A `fresh` command opens its own connection,
	/// whatever the user's configuration shares.
	fn remote(&self, fresh: bool, words: &[&str]) -> Command {
		let mut command = Command::new(from_env(SSH_ENV, "ssh"));
		if fresh {
			command.args(["-o", "ControlMaster=no", "-o", "ControlPath=none"]);
		}
		command.args(["-o", "ConnectTimeout=10"]);
		for option in &self.ssh_options {
			command.args(["-o", option]);
		}
		let mut line = if self.sudo {
			"sudo -n ".to_owned()
		} else {
			String::new()
		};
		line += &words
			.iter()
			.map(|word| quote(word))
			.collect::<Vec<_>>()
			.join(" ");
		command.arg(&self.host).arg(line).stdin(Stdio::null());
		command
	}

	/// The status a remote command printed; `None` if it could not be asked.
	fn ask(&self, fresh: bool, words: &[&str]) -> Option<Status> {
		let output = self
			.remote(fresh, words)
			.stderr(Stdio::inherit())
			.output()
			.ok()?;
		Status::decode(&String::from_utf8_lossy(&output.stdout))
	}
}

fn this_program() -> Result<PathBuf, String> {
	std::env::current_exe().map_err(|error| format!("locating noxi: {error}"))
}

fn check(mut command: Command, what: &str) -> Result<(), String> {
	let status = command
		.status()
		.map_err(|error| format!("{what}: {error}"))?;
	if status.success() {
		Ok(())
	} else {
		Err(format!("{what} failed"))
	}
}

/// Builds the system here and returns its store path.
fn build(source: &[String]) -> Result<String, String> {
	let directory = tempfile::tempdir().map_err(|error| format!("temporary directory: {error}"))?;
	let link = directory.path().join("system");
	let mut command = Command::new(this_program()?);
	command
		.args(["system", "build", "--out-link"])
		.arg(&link)
		.args(source)
		.stdout(Stdio::null());
	check(command, "building the system")?;
	std::fs::read_link(&link)
		.map(|path| path.display().to_string())
		.map_err(|error| format!("reading the built system: {error}"))
}

/// The `noxi` the target runs: the one named, or this one, which is then
/// copied with the system if it is itself in the store.
fn remote_noxi(deploy: &Deploy) -> Result<(String, Option<String>), String> {
	if let Some(path) = &deploy.remote_noxi {
		return Ok((path.clone(), None));
	}
	let program = this_program()?;
	let program = program.display().to_string();
	let in_store = program
		.strip_prefix("/nix/store/")
		.and_then(|rest| rest.split('/').next())
		.map(|name| format!("/nix/store/{name}"));
	match in_store {
		Some(package) if deploy.copy => Ok((program, Some(package))),
		_ => {
			Err("name the target's noxi with --remote-noxi; this one cannot be copied there".into())
		}
	}
}

fn deploy(deploy: &Deploy) -> Result<(), String> {
	let (noxi, package) = remote_noxi(deploy)?;
	let system = match &deploy.store_path {
		Some(path) => path.clone(),
		None => build(&deploy.source)?,
	};
	let root = from_env(STATE_ENV, STATE_ROOT);
	let state = confirm::state_directory(Path::new(&root), &system)?;
	let state = state.display().to_string();
	if deploy.copy {
		eprintln!("Copying {system} to {}.", deploy.host);
		let mut command = Command::new(this_program()?);
		command
			.args([
				"--extra-experimental-features",
				"nix-command",
				"copy",
				"--to",
			])
			.arg(format!("ssh-ng://{}", deploy.host))
			.arg(&system)
			.args(package.as_ref());
		if !deploy.ssh_options.is_empty() {
			let options: Vec<String> = deploy
				.ssh_options
				.iter()
				.map(|option| format!("-o {option}"))
				.collect();
			command.env("NIX_SSHOPTS", options.join(" "));
		}
		check(command, "copying the system")?;
	}

	eprintln!("Activating on {}.", deploy.host);
	let detach = from_env(SYSTEMD_RUN_ENV, "systemd-run");
	let unit = format!(
		"noxi-deploy-{}",
		Path::new(&state)
			.file_name()
			.unwrap_or_default()
			.to_string_lossy()
	);
	let timeout = deploy.confirm_timeout.as_secs().to_string();
	// Clears the status of an earlier deployment of the same system, so that
	// it is not read as this one's.
	check(
		deploy.remote(false, &[&noxi, "system", "deploy-reset", &state]),
		"preparing the target",
	)?;
	check(
		deploy.remote(
			false,
			&[
				&detach,
				"--collect",
				"--quiet",
				&format!("--unit={unit}"),
				&noxi,
				"system",
				"deploy-activate",
				&state,
				&system,
				&deploy.profile,
				&timeout,
			],
		),
		"starting the activation",
	)?;

	let deadline = Instant::now() + deploy.activation_timeout;
	let status = loop {
		// The connection may drop while the target restarts its network.
		let status = deploy.ask(false, &[&noxi, "system", "deploy-wait", &state]);
		match status {
			Some(Status::Activating) | None if Instant::now() < deadline => {
				std::thread::sleep(Duration::from_millis(500));
			}
			other => break other,
		}
	};
	match status {
		Some(Status::Waiting) => {}
		Some(Status::RolledBack(why)) => {
			return Err(format!("{} rolled back: {why}", deploy.host));
		}
		Some(Status::Failed(why)) => return Err(format!("{}: {why}", deploy.host)),
		_ => {
			return Err(format!(
				"{} did not report an activation in time; if it is not confirmed it rolls back. Look at `journalctl -u {unit}` there",
				deploy.host
			));
		}
	}

	eprintln!("Confirming over a new connection.");
	let deadline = Instant::now() + deploy.confirm_timeout;
	loop {
		match deploy.ask(true, &[&noxi, "system", "deploy-confirm", &state]) {
			Some(Status::Confirmed) => return Ok(()),
			Some(status) => {
				return Err(format!("too late to confirm: {}", status.encode()));
			}
			None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(500)),
			None => {
				return Err(format!(
					"{} could not be reached again; it rolls back to the previous system",
					deploy.host
				));
			}
		}
	}
}

/// `noxi system deploy-activate STATE SYSTEM PROFILE SECONDS`, on the target.
fn activate(args: &[String]) -> Result<Status, String> {
	let [state, system, profile, timeout] = args else {
		return Err("deploy-activate takes STATE SYSTEM PROFILE SECONDS".into());
	};
	let timeout = Duration::from_secs(
		timeout
			.parse()
			.map_err(|_| format!("'{timeout}' is not a number of seconds"))?,
	);
	let (_, previous) =
		profiles::find_generations(Path::new(profile)).map_err(|error| error.to_string())?;
	let previous = previous.ok_or_else(|| {
		format!(
			"profile {profile} has no generation to roll back to; switch on the machine once first"
		)
	});
	let program = this_program()?;
	let system_command = |args: &[&str]| {
		let mut command = Command::new(&program);
		command
			.arg("system")
			.args(args)
			.args(["--profile", profile]);
		command
	};
	let state = Path::new(state);
	let previous = match previous {
		Ok(previous) => previous.to_string(),
		Err(message) => {
			// Told to the deployer, with nothing changed.
			return confirm::run(state, timeout, || Err(message), || Ok(()))
				.map_err(|error| error.to_string());
		}
	};
	confirm::run(
		state,
		timeout,
		|| {
			check(
				system_command(&["switch", "--store-path", system]),
				"activation",
			)
		},
		|| {
			// Nobody is there to decide about data the previous system cannot
			// read, and a machine out of reach is worse.
			check(
				system_command(&["rollback", "--to", &previous, "--keep-data"]),
				"rollback",
			)
		},
	)
	.map_err(|error| error.to_string())
}

/// The deployer's command and the three the target answers it with.
pub fn main(command: &str, args: &[String]) -> ExitCode {
	let state = args.first().map(Path::new);
	let result = match (command, state) {
		("deploy", _) => {
			if args.iter().any(|arg| arg == "--help" || arg == "-h") {
				println!("{USAGE}");
				return ExitCode::SUCCESS;
			}
			match parse(args) {
				Ok(request) => deploy(&request).map(|()| {
					eprintln!("Confirmed: {} keeps the new system.", request.host);
				}),
				Err(message) => {
					eprintln!("error: {message}\n{USAGE}");
					return ExitCode::from(2);
				}
			}
		}
		("deploy-activate", Some(_)) => activate(args).and_then(|status| match status {
			Status::Confirmed => Ok(()),
			other => Err(other.encode()),
		}),
		("deploy-reset", Some(state)) => match std::fs::remove_file(state.join("status")) {
			Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
				Err(format!("{}: {error}", state.display()))
			}
			_ => Ok(()),
		},
		("deploy-wait", Some(state)) => {
			let status = confirm::await_activation(state, Duration::from_secs(10));
			println!("{}", status.unwrap_or(Status::Activating).encode());
			Ok(())
		}
		("deploy-confirm", Some(state)) => confirm::confirm(state)
			.map_err(|error| format!("confirming: {error}"))
			.map(|removed| {
				let status = if removed {
					// The activation writes this too, once it sees the
					// canary gone.
					Status::Confirmed
				} else {
					Status::read(state).unwrap_or_else(|| Status::Failed("no deployment".into()))
				};
				println!("{}", status.encode());
			}),
		_ => Err(format!("{command} needs its state directory")),
	};
	match result {
		Ok(()) => ExitCode::SUCCESS,
		Err(message) => {
			eprintln!("error: {message}");
			ExitCode::FAILURE
		}
	}
}
