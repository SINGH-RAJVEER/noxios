//! `noxi system deploy` against a pretend machine that is also the target:
//! `ssh` runs the command locally and `systemd-run` backgrounds it.

mod machine;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use machine::Machine;

fn script(machine: &Machine, name: &str, text: &str) -> PathBuf {
	let path = machine.path(name);
	fs::write(&path, format!("#!/bin/sh\n{text}")).unwrap();
	fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
	path
}

struct Target {
	machine: Machine,
	running: String,
	candidate: String,
}

/// A target running generation 1, with a second system built and not active.
/// The connection dies for new logins when `unreachable` exists.
fn target() -> Target {
	let machine = Machine::new();
	machine.flake("lib.system { }");
	let running = machine.boot();
	machine.flake("lib.system { packages = [ (lib.package \"hello-1.0\" { }) ]; }");
	let candidate = machine
		.run(&["system", "build", "--flake", &machine.reference(), "--json"])
		.success()
		.json()["closure"]
		.as_str()
		.unwrap()
		.to_owned();
	script(
		&machine,
		"ssh",
		&format!(
			"fresh=\nwhile [ \"$1\" = -o ]; do [ \"$2\" = ControlPath=none ] && fresh=1; shift 2; done\n[ -n \"$fresh\" ] && [ -e '{}' ] && exit 255\nexec sh -c \"$2\"\n",
			machine.path("unreachable").display()
		),
	);
	script(
		&machine,
		"systemd-run",
		&format!(
			"while case \"$1\" in --*) true ;; *) false ;; esac; do shift; done\n\"$@\" > '{}' 2>&1 &\n",
			machine.path("activation-unit.log").display()
		),
	);
	// Like the real program, leaves the system the profile selects running.
	script(
		&machine,
		"switch-to-configuration",
		&format!(
			"generation=$(readlink '{profile}')\nsystem=$(readlink '{directory}'/\"$generation\")\necho \"$1 $generation\" >> '{log}'\nln -sfn \"$system\" '{current}'\n",
			profile = machine.path("profiles/system").display(),
			directory = machine.path("profiles").display(),
			log = machine.path("activation.log").display(),
			current = machine.path("current-system").display(),
		),
	);
	Target {
		machine,
		running,
		candidate,
	}
}

impl Target {
	fn deploy(&self, seconds: &str) -> machine::Run {
		let machine = &self.machine;
		let profile = machine.path("profiles/system");
		machine.finish(
			machine
				.command()
				.env("NOXI_SSH", machine.path("ssh"))
				.env("NOXI_SYSTEMD_RUN", machine.path("systemd-run"))
				.env("NOXI_DEPLOY_STATE", machine.path("deploy-state"))
				.env(
					"NOXI_ACTIVATION_PROGRAM",
					machine.path("switch-to-configuration"),
				)
				.args(["system", "deploy", "--target-host", "server", "--no-copy"])
				.args(["--remote-noxi", env!("CARGO_BIN_EXE_noxi")])
				.args(["--store-path", &self.candidate, "--profile"])
				.arg(profile)
				.args(["--confirm-timeout", seconds]),
		)
	}

	fn current(&self) -> String {
		fs::read_link(self.machine.path("current-system"))
			.unwrap()
			.display()
			.to_string()
	}
}

#[test]
fn a_reachable_target_keeps_the_new_system() {
	let target = target();
	let run = target.deploy("60").success();
	assert!(run.err.contains("keeps the new system"), "{}", run.err);
	assert_eq!(target.current(), target.candidate);
	assert_eq!(
		target.machine.read("activation.log"),
		"switch system-2-link\n"
	);
}

#[test]
fn a_target_that_cannot_be_reached_again_rolls_itself_back() {
	let target = target();
	target.machine.write("unreachable", "");
	let run = target.deploy("3").failure();
	assert!(
		run.err.contains("could not be reached again"),
		"{}",
		run.err
	);
	// The target acts on its own, a moment after the deployer gives up.
	for _ in 0..300 {
		if target.current() == target.running {
			break;
		}
		std::thread::sleep(std::time::Duration::from_millis(100));
	}
	assert_eq!(target.current(), target.running);
	assert_eq!(
		target.machine.read("activation.log"),
		"switch system-2-link\nswitch system-1-link\n"
	);
}
