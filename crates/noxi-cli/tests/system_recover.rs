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

/// Start a switch whose program has stopped `b.service` and goes on until
/// the file `gate` is gone.
fn begun() -> (Fixture, std::process::Child, std::path::PathBuf) {
	let f = Fixture::new(&["a", "b"], &["a", "b"]);
	let gate = f.machine.path("gate");
	fs::write(&gate, "").unwrap();
	// Run again, also beside itself, it finds nothing to do.
	f.activation(
		&f.new,
		&format!(
			"if mkdir '{gate}.first' 2> /dev/null; then systemctl stop b.service; while [ -e '{gate}' ]; do sleep 0.05; done; exit 1; fi",
			gate = gate.display()
		),
	);
	let noxi = f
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
	(f, noxi, gate)
}

/// The switch of [`begun`], killed. Its program outlived it and is done.
fn killed() -> Fixture {
	let (f, mut noxi, gate) = begun();
	let deadline = Instant::now() + Duration::from_secs(60);
	noxi.kill().unwrap();
	noxi.wait().unwrap();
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

#[test]
fn a_second_activation_does_not_run_beside_the_first() {
	let (f, mut noxi, gate) = begun();
	f.jobs();
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "running");
	for args in [
		&["system", "switch", "--store-path", &f.new][..],
		&["system", "test", "--store-path", &f.new],
		&["system", "rollback", "--to", "1"],
		&["system", "recover", "--retry"],
	] {
		let run = f.run(args).failure();
		assert!(run.err.contains("error[A0011]"), "{}", run.err);
		assert!(!run.err.contains("was interrupted"), "{}", run.err);
	}
	assert_eq!(f.jobs(), [] as [&str; 0]);
	assert_eq!(f.machine.read("activation.log"), "switch\n");
	assert_eq!(f.machine.unit_state("b.service"), "inactive");
	fs::remove_file(&gate).unwrap();
	noxi.wait().unwrap();
	// The record is still that of the first.
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "failed");
	f.run(&["system", "recover", "--retry"]).success();
}

#[test]
fn a_rollback_that_cannot_happen_touches_nothing() {
	let f = killed();
	f.activation(&f.old, "");
	fs::remove_file(f.machine.path("profiles/system-1-link")).unwrap();
	for more in [&["--dry-run"][..], &[]] {
		let args = [&["system", "recover", "--previous"][..], more].concat();
		let run = f.run(&args).failure();
		assert!(run.err.contains("does not exist any more"), "{}", run.err);
		assert!(run.err.contains("--retry"), "{}", run.err);
		assert!(!run.out.contains("complete"), "{}", run.out);
	}
	assert_eq!(f.jobs(), [] as [&str; 0]);
	assert_eq!(f.running(), f.new);
	// Another system under the same number is not the one before either.
	let other = f.machine.build(&services(3, &["a", "b"]));
	std::os::unix::fs::symlink(&other, f.machine.path("profiles/system-1-link")).unwrap();
	let run = f.run(&["system", "recover", "--previous"]).failure();
	assert!(run.err.contains("is another system now"), "{}", run.err);
	assert_eq!(f.jobs(), [] as [&str; 0]);
}

#[test]
fn nothing_runs_beside_a_program_that_outlived_noxi() {
	let (f, mut noxi, gate) = begun();
	noxi.kill().unwrap();
	noxi.wait().unwrap();
	for args in [
		&["system", "switch", "--store-path", &f.new][..],
		&["system", "rollback", "--to", "1"],
	] {
		let run = f.run(args).failure();
		assert!(run.err.contains("error[A0011]"), "{}", run.err);
	}
	assert_eq!(f.machine.read("activation.log"), "switch\n");
	fs::remove_file(&gate).unwrap();
}

#[test]
fn a_killed_activation_is_unfinished_in_the_list() {
	let f = killed();
	let list = f.run(&["snapshot", "list"]).success();
	let first = list.out.lines().nth(1).unwrap();
	assert!(first.contains("unfinished"), "{}", list.out);
}

#[test]
fn a_unit_that_was_repaired_and_fails_again_is_not_excused() {
	let f = Fixture::new(&["a", "b"], &["a", "b"]);
	// It had failed before the first switch, which is left open.
	f.machine.write("units/a.service", "failed 7\n");
	f.machine.write("units/a.service.broken", "");
	let fails = "systemctl restart b.service\nsystemctl restart a.service || exit 4";
	f.activation(&f.new, fails);
	f.run(&["system", "switch", "--store-path", &f.new])
		.failure();
	// Somebody repairs it, and the next switch breaks it again.
	f.machine.write("units/a.service", "active 500\n");
	let third = f.machine.build(&services(3, &["a", "b"]));
	f.activation(&third, fails);
	let run = f
		.run(&["system", "switch", "--store-path", &third, "--json"])
		.failure();
	let report = run.json();
	assert_eq!(report["outcome"]["code"], "A0008");
	assert_eq!(faults(&report["services"]), [("a.service", "failed")]);
	assert_eq!(report["services"]["failed_before"], json!([]));
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "failed");
}

#[test]
fn a_failure_is_not_turned_into_a_success_by_looking_at_it() {
	// It had failed before, and the activation was to start it.
	let f = Fixture::new(&["a", "b"], &["a", "b"]);
	f.machine.write("units/a.service", "failed 7\n");
	f.machine.write("units/a.service.broken", "");
	f.activation(
		&f.new,
		"systemctl restart b.service\nsystemctl restart a.service && exit 0\necho 'warning: the following units failed: a.service' >&2\nexit 4",
	);
	f.run(&["system", "switch", "--store-path", &f.new])
		.failure();
	for _ in 0..2 {
		let run = f.run(&["system", "recover", "--json"]).failure();
		assert_eq!(run.json()["status"], "failed");
		assert_eq!(faults(&run.json()["services"]), [("a.service", "failed")]);
	}
	fs::remove_file(f.machine.path("units/a.service.broken")).unwrap();
	f.run(&["system", "recover", "--retry"]).success();
}

#[test]
fn a_unit_that_is_started_over_and_over_does_not_count_as_running() {
	let f = Fixture::new(&["a"], &["a"]);
	f.machine.write("units/a.service.loops", "");
	// systemd says that it started.
	f.activation(&f.new, "systemctl restart a.service");
	let run = f
		.run(&["system", "switch", "--store-path", &f.new, "--json"])
		.success();
	assert_eq!(faults(&run.json()["services"]), [("a.service", "failed")]);
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "incomplete");
}

#[test]
fn a_unit_that_waits_to_be_started_again_does_not_run() {
	let f = Fixture::new(&["a"], &["a"]);
	f.activation(&f.new, "systemctl restart a.service");
	f.run(&["system", "switch", "--store-path", &f.new])
		.success();
	// It failed and `systemctl reset-failed` made its result a success.
	f.machine.write("units/a.service", "waiting 900\n");
	f.machine.write("units/a.service.broken", "");
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(faults(&run.json()["services"]), [("a.service", "failed")]);
	// It is waited for, and runs when `complete` is said.
	fs::remove_file(f.machine.path("units/a.service.broken")).unwrap();
	fs::remove_file(f.machine.path("units/a.service.looks")).unwrap();
	f.run(&["system", "recover", "--retry"]).success();
	assert_eq!(f.machine.unit_state("a.service"), "active");
}

#[test]
fn complete_is_only_said_of_what_was_looked_at() {
	let f = Fixture::new(&["a"], &["a"]);
	f.activation(&f.new, "systemctl restart a.service");
	f.run(&["system", "switch", "--store-path", &f.new])
		.success();
	let recover = ["system", "recover", "--json"];
	assert_eq!(f.run(&recover).success().json()["status"], "complete");
	// systemd does not answer.
	let run = f.machine.finish(
		f.command(&recover)
			.env("NOXI_SYSTEMCTL", f.machine.path("no-such-program")),
	);
	assert_eq!(run.failure().json()["status"], "units-unknown");
	// Something else runs by now.
	let link = f.machine.path("current-system");
	fs::remove_file(&link).unwrap();
	std::os::unix::fs::symlink(&f.old, &link).unwrap();
	assert_eq!(f.run(&recover).failure().json()["status"], "superseded");
}

#[test]
fn a_unit_that_is_still_starting_is_not_complete() {
	// The switch succeeds, and one unit is on its way.
	let f = Fixture::new(&["a", "b"], &["a", "b"]);
	f.activation(&f.new, "systemctl restart a.service b.service");
	f.run(&["system", "switch", "--store-path", &f.new])
		.success();
	f.machine.write("units/a.service", "activating 300\n");
	let changing = |args: &[&str]| {
		let run = f.run(args).failure();
		assert_eq!(run.json()["status"], "units-changing", "{}", run.out);
		assert_eq!(run.json()["services"]["changing"], json!(["a.service"]));
		assert!(run.err.contains("not complete yet"), "{}", run.err);
	};
	changing(&["system", "recover", "--json"]);
	f.jobs();
	let ran = f.machine.read("activation.log");
	changing(&["system", "recover", "--retry", "--json"]);
	assert_eq!(f.machine.read("activation.log"), ran, "nothing is repeated");
	assert_eq!(f.jobs(), [] as [&str; 0]);
	f.machine.write("units/a.service", "active 300\n");
	f.run(&["system", "recover"]).success();

	// It failed because of a unit that is started again.
	let f = Fixture::new(&["a"], &["a"]);
	f.machine.write("units/a.service.broken", "");
	f.activation(
		&f.new,
		"systemctl restart a.service\necho 'warning: the following units failed: a.service'\nexit 4",
	);
	f.run(&["system", "switch", "--store-path", &f.new])
		.failure();
	f.machine.write("units/a.service", "activating 400\n");
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "units-changing");
	f.machine.write("units/a.service", "failed 400\n");
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "failed");
}
