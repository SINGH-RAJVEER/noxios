//! What an activation leaves behind, and `noxi system recover`: real
//! systems, with stand-ins for the activation program and for `systemctl`
//! that keep the state of every unit.

mod machine;

use std::fs;
use std::process::Command;
use std::time::{Duration, Instant};

use machine::{Machine, Run};
use serde_json::{Value, json};

/// A system whose services run version `version` of their program.
fn services(version: u32, names: &[&str]) -> String {
	let units: Vec<String> = names
		.iter()
		.map(|name| {
			format!("\"{name}.service\" = \"[Service]\\nExecStart=/bin/{name}-{version}\\n\";")
		})
		.collect();
	format!("lib.system {{ units = {{ {} }}; }}", units.join(" "))
}

struct Fixture {
	machine: Machine,
	old: String,
	new: String,
}

impl Fixture {
	/// Generation 1 runs with `before`. The new system has `after`.
	fn new(before: &[&str], after: &[&str]) -> Self {
		let machine = Machine::new();
		let old = machine.build(&services(1, before));
		let new = machine.build(&services(2, after));
		machine.set_running(&old);
		let units: Vec<String> = before
			.iter()
			.map(|name| format!("{name}.service"))
			.collect();
		machine.service_manager(&units.iter().map(String::as_str).collect::<Vec<_>>());
		Fixture { machine, old, new }
	}

	fn command(&self, args: &[&str]) -> Command {
		let mut command = self.machine.command();
		command
			.env("NOXI_SYSTEMCTL", self.machine.path("systemctl"))
			.env(
				"NOXI_ACTIVATION_PROGRAM",
				self.machine.path("switch-to-configuration"),
			)
			.args(args);
		command
	}

	fn run(&self, args: &[&str]) -> Run {
		self.machine.finish(&mut self.command(args))
	}

	/// The stand-in activation program, with `systemctl` as a command.
	fn activation(&self, closure: &str, body: &str) {
		let systemctl = self.machine.path("systemctl");
		self.machine.activation(
			closure,
			&body.replace("systemctl", systemctl.to_str().unwrap()),
		);
	}

	/// What `systemctl` was asked to change since the last call.
	fn jobs(&self) -> Vec<String> {
		let log = self.machine.path("systemctl.log");
		let text = fs::read_to_string(&log).unwrap_or_default();
		let _ = fs::remove_file(log);
		text.lines().map(str::to_owned).collect()
	}

	fn running(&self) -> String {
		let link = fs::read_link(self.machine.path("current-system")).unwrap();
		link.to_str().unwrap().to_owned()
	}
}

fn faults(services: &Value) -> Vec<(&str, &str)> {
	services["problems"]
		.as_array()
		.unwrap()
		.iter()
		.map(|problem| {
			(
				problem["unit"].as_str().unwrap(),
				problem["fault"].as_str().unwrap(),
			)
		})
		.collect()
}

#[test]
fn units_an_activation_forgot_are_named_and_put_right() {
	let f = Fixture::new(&["a", "b", "gone"], &["a", "b"]);
	// It says that all is well, and restarted only one of the units.
	f.activation(
		&f.new,
		"[ -e ../again ] || systemctl restart a.service\ntouch ../again",
	);
	let run = f
		.run(&["system", "switch", "--store-path", &f.new, "--json"])
		.success();
	let report = run.json();
	assert_eq!(
		faults(&report["services"]),
		[("b.service", "old"), ("gone.service", "running")]
	);
	assert!(
		run.err
			.contains("b.service: changed, but still runs as it did before"),
		"{}",
		run.err
	);
	f.jobs();

	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "incomplete");
	assert!(run.err.contains("error[A0011]"), "{}", run.err);
	let run = f
		.run(&["system", "recover", "--retry", "--dry-run", "--json"])
		.success();
	let program = f.machine.path("switch-to-configuration");
	assert_eq!(
		run.json()["commands"],
		json!([
			format!("{} switch", program.display()),
			"systemctl stop gone.service",
			"systemctl restart b.service",
		])
	);
	assert_eq!(f.jobs(), [] as [&str; 0]);

	let run = f.run(&["system", "recover", "--retry", "--json"]).success();
	assert_eq!(run.json()["status"], "complete");
	assert_eq!(f.jobs(), ["stop gone.service", "restart b.service"]);
	assert_eq!(f.machine.unit_state("gone.service"), "inactive");
	f.run(&["system", "recover"]).success();
}

/// Start a switch and kill it when the program has stopped `b.service`.
/// The program itself goes on until the file `gate` is gone.
fn killed() -> Fixture {
	let f = Fixture::new(&["a", "b"], &["a", "b"]);
	let gate = f.machine.path("gate");
	fs::write(&gate, "").unwrap();
	// Run again, it finds nothing to do, as the real one.
	f.activation(
		&f.new,
		&format!(
			"if [ -e '{gate}' ]; then systemctl stop b.service; while [ -e '{gate}' ]; do sleep 0.05; done; exit 1; fi",
			gate = gate.display()
		),
	);
	let mut noxi = f
		.command(&["system", "switch", "--store-path", &f.new])
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::null())
		.spawn()
		.unwrap();
	let deadline = Instant::now() + Duration::from_secs(60);
	while f.machine.unit_state("b.service") != "inactive" {
		assert!(Instant::now() < deadline, "the activation did not begin");
		std::thread::sleep(Duration::from_millis(20));
	}
	noxi.kill().unwrap();
	noxi.wait().unwrap();

	// The program outlives noxi, and nothing may run beside it.
	let run = f.run(&["system", "recover", "--retry", "--json"]).failure();
	assert_eq!(run.json()["status"], "running");
	assert!(run.err.contains("still running, as process"), "{}", run.err);
	fs::remove_file(&gate).unwrap();
	let run = loop {
		let run = f.run(&["system", "recover", "--json"]).failure();
		if run.json()["status"] != "running" {
			break run;
		}
		assert!(Instant::now() < deadline, "the program did not end");
	};
	assert_eq!(run.json()["status"], "interrupted");
	assert_eq!(
		faults(&run.json()["services"]),
		[("a.service", "old"), ("b.service", "stopped")]
	);
	assert!(
		run.err.contains("was interrupted before it was done"),
		"{}",
		run.err
	);
	f.jobs();
	f
}

#[test]
fn a_killed_activation_is_completed() {
	let f = killed();
	let run = f.run(&["system", "recover", "--retry", "--json"]).success();
	assert_eq!(run.json()["status"], "complete");
	assert_eq!(f.jobs(), ["restart a.service", "start b.service"]);
	assert_eq!(f.running(), f.new);
	assert_eq!(f.machine.unit_state("b.service"), "active");
	let id = run.json()["snapshot"].as_str().unwrap().to_owned();
	let record = f.run(&["snapshot", "show", &id, "--json"]).success().json();
	assert_eq!(record["action"], "switch");
	assert_eq!(record["outcome"]["status"], "success");
}

#[test]
fn a_killed_activation_is_returned_from() {
	let f = killed();
	f.activation(&f.old, "");
	let run = f
		.run(&["system", "recover", "--previous", "--json"])
		.success();
	assert_eq!(run.json()["status"], "complete");
	assert_eq!(f.running(), f.old);
	assert_eq!(
		fs::read_link(f.machine.path("profiles/system")).unwrap(),
		std::path::Path::new("system-1-link")
	);
	// It never ran the new version, and does not run at all.
	assert_eq!(f.jobs(), ["start b.service"]);
}

#[test]
fn units_that_failed_are_told_from_those_that_had_failed() {
	let f = Fixture::new(&["a", "b", "z"], &["a", "b", "z"]);
	f.machine.write("units/z.service", "failed 3\n");
	f.machine.write("units/a.service.broken", "");
	f.activation(
		&f.new,
		"systemctl restart b.service\nsystemctl restart a.service || exit 4",
	);
	let run = f
		.run(&["system", "switch", "--store-path", &f.new, "--json"])
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "A0008");
	assert_eq!(faults(&report["services"]), [("a.service", "failed")]);
	assert_eq!(report["services"]["failed_before"], json!(["z.service"]));
	assert!(
		run.err.contains("noxi system recover --retry"),
		"{}",
		run.err
	);

	// Still broken: the retry says so and does not claim success.
	let run = f.run(&["system", "recover", "--retry", "--json"]).failure();
	assert_eq!(run.json()["status"], "failed");
	assert_eq!(faults(&run.json()["services"]), [("a.service", "failed")]);
	fs::remove_file(f.machine.path("units/a.service.broken")).unwrap();
	let run = f.run(&["system", "recover", "--retry", "--json"]).success();
	assert_eq!(run.json()["status"], "complete");
	assert_eq!(f.machine.unit_state("z.service"), "failed");
}

#[test]
fn a_profile_that_moved_on_is_not_touched() {
	let f = Fixture::new(&["a"], &["a"]);
	f.activation(&f.new, "exit 1");
	f.run(&["system", "switch", "--store-path", &f.new])
		.failure();
	let other = f.machine.build(&services(3, &["a"]));
	let profile = f.machine.path("profiles/system");
	std::os::unix::fs::symlink(&other, f.machine.path("profiles/system-3-link")).unwrap();
	fs::remove_file(&profile).unwrap();
	std::os::unix::fs::symlink("system-3-link", &profile).unwrap();
	f.jobs();
	let run = f.run(&["system", "recover", "--retry", "--json"]).failure();
	assert!(
		run.err
			.contains("the profile was changed since the activation"),
		"{}",
		run.err
	);
	assert_eq!(f.jobs(), [] as [&str; 0]);
	assert_eq!(f.machine.read("activation.log"), "switch\n");
}
