//! Data of services that outlives a rollback: what is declared and what is
//! only found, backups before a switch, and putting them back. The services
//! are stand-ins, and their data is below a directory of the test.

mod machine;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use machine::{Machine, Run};
use serde_json::{Value, json};

/// A system with `app`, whose data has the version `schema`.
fn app(schema: u32, declaration: &Value) -> String {
	let mut whole = json!({
		"version": 1,
		"units": ["app.service"],
		"paths": ["/var/lib/app"],
		"schema": schema,
		"backup": "schema-change",
	});
	for (key, value) in declaration.as_object().unwrap() {
		whole[key] = value.clone();
	}
	format!(
		"lib.system {{ units.\"app.service\" = \"[Service]\\nExecStart=/bin/app-{schema}\\n\"; files.\"etc/noxi/data.d/app.json\" = builtins.fromJSON ''{}''; }}",
		serde_json::to_string(&whole.to_string()).unwrap()
	)
}

struct Fixture {
	machine: Machine,
	old: String,
	new: String,
}

impl Fixture {
	fn new(old: &str, new: &str, units: &[&str]) -> Self {
		let machine = Machine::new();
		let (old, new) = (machine.build(old), machine.build(new));
		machine.set_running(&old);
		machine.service_manager(units);
		machine.write("data/var/lib/app/db", "one");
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
			.env("NOXI_DATA_ROOT", self.machine.path("data"))
			.env("NOXI_BACKUP_DIR", self.machine.path("backups"))
			.args(args);
		command
	}

	fn run(&self, args: &[&str]) -> Run {
		self.machine.finish(&mut self.command(args))
	}

	/// `noxi` with a `cp` that runs `body`, in which `cp` is the real one.
	fn with_cp(&self, args: &[&str], body: &str) -> Command {
		let path = std::env::var("PATH").unwrap();
		self.machine
			.write("bin/cp", &format!("#!/bin/sh\nPATH='{path}'\n{body}\n"));
		let cp = self.machine.path("bin/cp");
		fs::set_permissions(&cp, fs::Permissions::from_mode(0o755)).unwrap();
		let bin = self.machine.path("bin");
		let mut command = self.command(args);
		command.env("PATH", format!("{}:{path}", bin.display()));
		command
	}

	/// Run noxi with a `cp` that copies and then waits, and send it `signal`
	/// there.
	fn signalled_while_copying(&self, args: &[&str], signal: &str) -> Run {
		let copied = self.machine.path("copied");
		let mut command = self.with_cp(
			args,
			&format!(
				"cp \"$@\" || exit 1\ntouch '{}'\nwhile :; do sleep 0.05; done",
				copied.display()
			),
		);
		self.signalled_when(&mut command, &copied, signal)
	}

	fn killed_while_copying(&self, args: &[&str]) {
		self.signalled_while_copying(args, "KILL");
	}

	/// Run noxi and kill it once `file` exists, which is removed.
	fn killed_when(&self, command: &mut Command, file: &Path) {
		self.signalled_when(command, file, "KILL");
	}

	fn signalled_when(&self, command: &mut Command, file: &Path, signal: &str) -> Run {
		// Files, since what outlives noxi would keep a pipe open.
		let output = |name: &str| fs::File::create(self.machine.path(name)).unwrap();
		let mut noxi = command
			.stdout(output("signalled.out"))
			.stderr(output("signalled.err"))
			.spawn()
			.unwrap();
		let deadline = Instant::now() + Duration::from_secs(60);
		while !file.exists() {
			assert!(Instant::now() < deadline, "it did not get there");
			std::thread::sleep(Duration::from_millis(20));
		}
		let sent = Command::new("kill")
			.args([&format!("-{signal}"), &noxi.id().to_string()])
			.status()
			.unwrap();
		assert!(sent.success());
		let code = noxi.wait().unwrap().code();
		fs::remove_file(file).unwrap();
		Run {
			code,
			out: self.machine.read("signalled.out"),
			err: self.machine.read("signalled.err"),
		}
	}

	/// The machine was started again: the services run, whatever noxi was
	/// at, and the activation is of another boot.
	fn reboot(&self) {
		let record = self.machine.read("snapshots/activation.json");
		let mut record: Value = serde_json::from_str(&record).unwrap();
		record["process"]["boot"] = json!("another");
		self.machine
			.write("snapshots/activation.json", &record.to_string());
		self.machine.write("units/app.service", "active 900\n");
		self.jobs();
	}

	/// What is next to the data.
	fn beside(&self) -> Vec<String> {
		self.machine.list("data/var/lib")
	}

	/// Activating `closure` restarts the service, which converts its data.
	fn activation(&self, closure: &str, data: &str) {
		let body = format!(
			"'{}' restart app.service\nprintf %s '{data}' > '{}'",
			self.machine.path("systemctl").display(),
			self.machine.path("data/var/lib/app/db").display()
		);
		self.machine.activation(closure, &body);
	}

	fn switch(&self) -> Run {
		self.run(&["system", "switch", "--store-path", &self.new, "--json"])
	}

	fn db(&self) -> String {
		self.machine.read("data/var/lib/app/db")
	}

	fn running(&self) -> String {
		let link = fs::read_link(self.machine.path("current-system")).unwrap();
		link.to_str().unwrap().to_owned()
	}

	fn profile(&self) -> PathBuf {
		fs::read_link(self.machine.path("profiles/system")).unwrap()
	}

	fn jobs(&self) -> Vec<String> {
		let log = self.machine.path("systemctl.log");
		let text = fs::read_to_string(&log).unwrap_or_default();
		let _ = fs::remove_file(log);
		text.lines().map(str::to_owned).collect()
	}
}

#[test]
fn declared_data_is_backed_up_and_a_rollback_can_put_it_back() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	let run = f.switch().success();
	assert_eq!(
		run.json()["data_backup"]["services"][0]["paths"][0]["path"],
		"/var/lib/app"
	);
	// Stopped and started for the copy, and then activated.
	assert_eq!(
		f.jobs(),
		[
			"stop app.service",
			"start app.service",
			"restart app.service"
		]
	);
	let mode = f.machine.path("backups").metadata().unwrap().permissions();
	assert_eq!(mode.mode() & 0o777, 0o700);
	assert_eq!(f.db(), "two");

	// The older system declares that it cannot read this.
	f.activation(&f.old, "one, and more");
	let run = f.run(&["system", "rollback", "--json"]).failure();
	assert_eq!(run.json()["outcome"]["status"], "not-applied");
	assert_eq!(run.json()["outcome"]["code"], "A0012");
	assert!(
		run.err.contains("--restore-data puts back the backup"),
		"{}",
		run.err
	);
	assert_eq!(f.profile(), PathBuf::from("system-2-link"));
	assert_eq!(f.jobs(), [] as [&str; 0]);

	let run = f
		.run(&["system", "rollback", "--restore-data", "--json"])
		.success();
	assert_eq!(f.profile(), PathBuf::from("system-1-link"));
	assert_eq!(f.db(), "one, and more");
	let replaced = run.json()["data"]["restored"]["replaced"][0]
		.as_str()
		.unwrap()
		.to_owned();
	assert_eq!(
		fs::read_to_string(format!("{replaced}/db")).unwrap(),
		"two",
		"what was written since the switch is not lost"
	);
	assert!(run.err.contains(&replaced), "{}", run.err);
	assert_eq!(f.machine.unit_state("app.service"), "active");

	// The newer data would be under the older system then, which cannot read
	// it. The backup of it is not for that system either.
	let run = f.run(&["system", "data", "undo", "--json"]).failure();
	assert!(run.err.contains("error[A0012]"), "{}", run.err);
	assert!(run.err.contains("--any-version"), "{}", run.err);
	assert_eq!(f.db(), "one, and more");

	// The user may know better, and nothing is lost of what the older system
	// wrote.
	let run = f
		.run(&["system", "data", "undo", "--any-version", "--json"])
		.success();
	assert_eq!(f.db(), "two");
	let kept = run.json()["kept"][0].as_str().unwrap().to_owned();
	assert_eq!(
		fs::read_to_string(format!("{kept}/db")).unwrap(),
		"one, and more"
	);
	f.activation(&f.new, "two");
	f.run(&["system", "rollback", "--to", "2", "--keep-data"])
		.success();
}

#[test]
fn a_switch_does_not_begin_without_the_backup() {
	// A service that starts again by itself would write to what is copied.
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.machine.write("units/app.service.stuck", "");
	let run = f.switch().failure();
	assert_eq!(run.json()["outcome"]["code"], "A0013");
	assert_eq!(run.json()["outcome"]["status"], "not-applied");
	assert!(
		run.err.contains("started while the data was worked on"),
		"{}",
		run.err
	);
	assert_eq!(f.profile(), PathBuf::from("system-1-link"));
	assert_eq!(f.db(), "one");
	assert_eq!(f.machine.list("backups"), [] as [&str; 0]);
	fs::remove_file(f.machine.path("units/app.service.stuck")).unwrap();

	// A copy that fails leaves the service running as it was.
	let db = f.machine.path("data/var/lib/app/db");
	fs::set_permissions(&db, fs::Permissions::from_mode(0o000)).unwrap();
	let run = f.switch().failure();
	assert_eq!(run.json()["outcome"]["code"], "A0013");
	fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
	assert_eq!(f.machine.unit_state("app.service"), "active");
	assert_eq!(f.machine.list("backups"), [] as [&str; 0]);

	f.run(&[
		"system",
		"switch",
		"--store-path",
		&f.new,
		"--no-data-backup",
	])
	.success();
	// Now there is no way back but with the data as it is.
	f.activation(&f.old, "?");
	let run = f.run(&["system", "rollback", "--restore-data"]).failure();
	assert!(run.err.contains("there is no backup"), "{}", run.err);
	assert_eq!(f.db(), "two");
}

#[test]
fn a_declaration_of_a_directory_of_the_system_is_refused() {
	let f = Fixture::new(
		&app(1, &json!({ "paths": ["/var/lib"] })),
		&app(2, &json!({})),
		&["app.service"],
	);
	f.activation(&f.new, "two");
	let run = f.switch().failure();
	assert!(
		run.err
			.contains("/var/lib belongs to the system, not to one service"),
		"{}",
		run.err
	);
	assert_eq!(f.jobs(), [] as [&str; 0]);
}

#[test]
fn the_data_goes_back_when_the_rollback_does_not_happen() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	// The program fails before it changes the running system.
	f.machine
		.write("switch-to-configuration", "#!/bin/sh\nexit 1\n");
	let run = f
		.run(&["system", "rollback", "--restore-data", "--json"])
		.failure();
	assert!(run.err.contains("so its data was put back"), "{}", run.err);
	assert_eq!(f.db(), "two");
	assert_eq!(f.machine.unit_state("app.service"), "active");
	assert_eq!(f.beside(), ["app"]);

	// Completing it does not put the older system on this data either.
	f.activation(&f.old, "one");
	for more in [&["--dry-run"][..], &[]] {
		let args = [&["system", "recover", "--retry", "--json"], more].concat();
		let run = f.run(&args).failure();
		assert_eq!(run.json()["error"]["code"], "A0012");
		assert_eq!(f.db(), "two");
	}
	f.run(&["system", "recover", "--retry", "--restore-data"])
		.success();
	assert_eq!(f.running(), f.old);
	assert_eq!(f.db(), "one");
	assert_eq!(
		f.machine
			.read(&format!("data/var/lib/{}/db", f.beside()[1])),
		"two"
	);
}

#[test]
fn returning_from_a_test_asks_about_the_data_too() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.run(&["system", "test", "--store-path", &f.new]).success();
	f.activation(&f.old, "one");
	let run = f.run(&["system", "recover", "--previous"]).failure();
	assert!(run.err.contains("error[A0012]"), "{}", run.err);
	assert_eq!((f.running(), f.db()), (f.new.clone(), "two".to_owned()));
	f.run(&["system", "recover", "--previous", "--restore-data"])
		.success();
	assert_eq!((f.running(), f.db()), (f.old.clone(), "one".to_owned()));
}

#[test]
fn data_does_not_stay_restored_for_a_system_that_a_retry_did_not_reach() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	f.killed_while_copying(&["system", "rollback", "--restore-data"]);
	f.machine
		.write("switch-to-configuration", "#!/bin/sh\nexit 1\n");
	let run = f.run(&["system", "recover", "--retry", "--json"]).failure();
	assert_eq!(run.json()["status"], "failed");
	assert_eq!(run.json()["data"], Value::Null);
	assert!(run.err.contains("so its data was put back"), "{}", run.err);
	assert_eq!(f.db(), "two");
	assert_eq!(f.beside(), ["app"]);
	assert_eq!(f.machine.unit_state("app.service"), "active");
}

#[test]
fn a_killed_backup_leaves_no_service_stopped_for_good() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	let switch = ["system", "switch", "--store-path", &f.new];
	f.killed_while_copying(&switch);
	assert_eq!(f.machine.unit_state("app.service"), "inactive");
	f.jobs();

	// The switch had not begun, so there is no activation to recover.
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "none");
	assert_eq!(run.json()["data"]["interrupted"], "backup");
	assert_eq!(run.json()["data"]["stopped"], json!(["app.service"]));
	assert!(
		run.err.contains("was interrupted with app.service stopped"),
		"{}",
		run.err
	);
	f.run(&["system", "recover", "--retry", "--dry-run"])
		.success();
	assert_eq!(f.jobs(), [] as [&str; 0]);
	f.run(&["system", "recover", "--retry"]).success();
	assert_eq!(f.jobs(), ["start app.service"]);
	assert_eq!(f.machine.list("backups"), [] as [&str; 0]);
	f.run(&["system", "recover"]).success();

	// The next backup does the same.
	f.killed_while_copying(&["system", "data", "backup"]);
	f.jobs();
	let run = f.run(&["system", "data", "backup", "--json"]).success();
	assert_eq!(
		f.jobs(),
		["start app.service", "stop app.service", "start app.service"]
	);
	assert_eq!(
		f.machine.list("backups"),
		[run.json()["id"].as_str().unwrap()]
	);
}

#[test]
fn a_restoration_that_was_killed_while_copying_goes_on_or_back() {
	for how in ["--retry", "--previous", "undo"] {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		f.activation(&f.new, "two");
		f.switch().success();
		f.activation(&f.old, "one, and more");
		f.killed_while_copying(&["system", "rollback", "--restore-data"]);
		f.reboot();
		f.machine
			.write("data/var/lib/app/db", "two, after the reboot");

		let run = f.run(&["system", "recover", "--json"]).failure();
		assert_eq!(run.json()["status"], "interrupted");
		assert_eq!(run.json()["data"]["interrupted"], "restore");
		let run = f.run(&["system", "data", "backup"]).failure();
		assert!(
			run.err.contains("restoring data was interrupted"),
			"{}",
			run.err
		);

		// It cannot be replaced under a service that does not stop.
		f.machine.write("units/app.service.stuck", "");
		f.jobs();
		let run = f.run(&["system", "recover", "--retry"]).failure();
		assert!(
			run.err.contains("started while the data was worked on"),
			"{}",
			run.err
		);
		assert_eq!(f.jobs()[0], "stop app.service", "{how}");
		assert_eq!(f.db(), "two, after the reboot");
		fs::remove_file(f.machine.path("units/app.service.stuck")).unwrap();

		if how == "undo" {
			f.run(&["system", "data", "undo"]).success();
		} else {
			if how == "--previous" {
				f.activation(&f.new, "two, after the reboot");
			}
			f.run(&["system", "recover", how]).success();
		}
		assert_eq!(f.machine.unit_state("app.service"), "active");
		let (beside, jobs) = (f.beside(), f.jobs());
		if how == "--retry" {
			assert_eq!(jobs[0], "stop app.service");
			assert_eq!(f.db(), "one, and more");
			assert_eq!(f.profile(), PathBuf::from("system-1-link"));
			assert_eq!(beside.len(), 2, "{beside:?}");
			assert_eq!(
				f.machine.read(&format!("data/var/lib/{}/db", beside[1])),
				"two, after the reboot"
			);
		} else {
			assert_eq!(f.db(), "two, after the reboot");
			assert_eq!(f.profile(), PathBuf::from("system-2-link"));
			assert_eq!(beside, ["app"]);
			// Only the copy next to it goes, so nothing was in the way.
			assert!(!jobs.contains(&"stop app.service".to_owned()), "{jobs:?}");
		}
		// Nothing is in the way of the next one.
		f.run(&["system", "data", "backup"]).success();
	}
}

#[test]
fn a_rollback_that_runs_is_not_complete_while_its_restoration_is_open() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	// Killed with the profile and the running system changed already.
	let (gate, there) = (f.machine.path("gate"), f.machine.path("there"));
	fs::write(&gate, "").unwrap();
	f.machine.activation(
		&f.old,
		&format!(
			"touch '{}'\nwhile [ -e '{}' ]; do sleep 0.05; done",
			there.display(),
			gate.display()
		),
	);
	f.killed_when(
		&mut f.command(&["system", "rollback", "--restore-data"]),
		&there,
	);
	fs::remove_file(&gate).unwrap();
	assert_eq!(f.profile(), PathBuf::from("system-1-link"));
	f.reboot();
	f.machine
		.write("data/var/lib/app/db", "one, after the reboot");

	let deadline = Instant::now() + Duration::from_secs(60);
	let run = loop {
		let run = f.run(&["system", "recover", "--json"]).failure();
		if run.json()["status"] != "running" {
			break run;
		}
		assert!(Instant::now() < deadline, "the program did not end");
	};
	assert_eq!(run.json()["status"], "data-interrupted");
	assert!(run.err.contains("noxi system data undo"), "{}", run.err);
	f.run(&["system", "recover", "--retry"]).success();
	assert_eq!(f.jobs(), ["stop app.service", "start app.service"]);
	assert_eq!(f.db(), "one, after the reboot");
	let run = f.run(&["system", "recover", "--json"]).success();
	assert_eq!(run.json()["status"], "complete");
	f.run(&["system", "data", "backup"]).success();

	// What cannot be read is not taken for complete.
	f.machine.write("backups/restore.json", "{");
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "data-unknown");
	assert!(run.err.contains("restore.json is not valid"), "{}", run.err);
}

#[test]
fn versions_that_are_declared_to_be_read_and_the_version_of_the_file_decide() {
	// The newer system says 2, and the data was never converted.
	let file = json!({ "schemaFile": "/var/lib/app/version", "backup": "never" });
	let f = Fixture::new(&app(1, &file), &app(2, &file), &["app.service"]);
	f.machine.write("data/var/lib/app/version", "1\n");
	f.activation(&f.new, "one");
	let run = f.switch().success();
	assert_eq!(run.json()["data_backup"], Value::Null);
	let check = ["system", "data", "check", "--json"];
	let report = f.run(&check).success().json();
	assert_eq!(report["services"][0]["verdict"], "compatible");
	f.machine.write("data/var/lib/app/version", "2\n");
	let report = f.run(&check).failure().json();
	assert_eq!(report["services"][0]["verdict"], "incompatible");
	assert_eq!(report["services"][0]["declared"], true);
}

#[test]
fn evidence_about_undeclared_data_is_told_and_does_not_stop_a_rollback() {
	const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
	let system = |postgres: &str, tool: &str| {
		format!(
			"lib.system {{ units = {{ \"postgresql.service\" = \"[Service]\\nExecStart=/nix/store/{HASH}-postgresql-{postgres}/bin/postgres\\nEnvironment=PGDATA=/var/lib/pg\\n\"; \"tool.service\" = \"[Service]\\nExecStart=/nix/store/{HASH}-tool-{tool}/bin/tool\\nStateDirectory=tool\\n\"; }}; }}"
		)
	};
	let f = Fixture::new(
		&system("16.4", "1.0"),
		&system("17.2", "1.1"),
		&["postgresql.service", "tool.service"],
	);
	f.machine.activation(&f.new, "");
	f.switch().success();
	f.machine.write("data/var/lib/pg/PG_VERSION", "17\n");
	f.machine.write("data/var/lib/tool/state", "new");
	f.machine.activation(&f.old, "");
	let run = f.run(&["system", "rollback", "--json"]).success();
	let report = run.json();
	let services = report["data"]["services"].as_array().unwrap();
	assert_eq!(services.len(), 2);
	for service in services {
		assert_eq!(service["verdict"], "unknown");
		assert_eq!(service["declared"], false);
	}
	for text in [
		"/var/lib/pg has the format of PostgreSQL 17, which PostgreSQL 16 does not read",
		"tool: not known whether its data is compatible; tool is 1.1 now and 1.0 there; it was written to since that system ran",
	] {
		assert!(run.err.contains(text), "{}", run.err);
	}
	// Nothing of it was touched.
	assert_eq!(f.machine.list("data/var/lib"), ["app", "pg", "tool"]);
	assert_eq!(f.machine.list("backups"), [] as [&str; 0]);
}

/// A system that runs with the declaration of `app` changed.
fn running(f: &Fixture, declaration: Value) {
	let system = f.machine.build(&app(1, &declaration));
	f.machine.set_running(&system);
}

#[test]
fn a_service_is_stopped_whatever_name_it_is_declared_by() {
	let f = Fixture::new(
		&app(1, &json!({ "units": ["ali.service"] })),
		&app(2, &json!({ "units": ["app"] })),
		&["app.service"],
	);
	f.machine
		.write("units/aliases", "ali.service app.service\n");
	f.activation(&f.new, "two");
	f.switch().success();
	assert_eq!(f.jobs()[..2], ["stop app.service", "start app.service"]);
	f.activation(&f.old, "one");
	f.run(&["system", "rollback", "--restore-data"]).success();
	assert_eq!(f.jobs()[0], "stop app.service");
	assert_eq!(f.db(), "one");
}

#[test]
fn nothing_is_copied_when_it_is_not_known_what_uses_it() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	for (units, why) in [
		(json!(["ap.service"]), "which systemd does not know"),
		(json!([]), "names no unit"),
		(json!(["--root=/x"]), "is not the name of a unit"),
		(json!(["app@.service"]), "is a template"),
	] {
		running(&f, json!({ "units": units }));
		f.activation(&f.new, "two");
		let run = f.switch().failure();
		assert_eq!(run.json()["outcome"]["code"], "A0013", "{units}");
		assert!(run.err.contains(why), "{units}: {}", run.err);
		assert_eq!(f.jobs(), [] as [&str; 0], "{units}");
		assert_eq!(f.machine.list("backups"), [] as [&str; 0], "{units}");
		assert_eq!(f.profile(), PathBuf::from("system-1-link"));
	}
}

#[test]
fn nothing_is_replaced_when_it_is_not_known_what_uses_it() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	let backup = f
		.run(&["system", "data", "backup", "--json"])
		.success()
		.json();
	let id = backup["id"].as_str().unwrap();
	// Undoing a restoration that is done replaces data as well.
	f.run(&["system", "data", "restore", id]).success();
	f.machine.write("data/var/lib/app/db", "one, and more");
	f.jobs();
	// The declaration of another service could be about the same paths, and
	// the units in the backup are those of the system that made it.
	let another = app(1, &json!({})).replacen(
		"lib.system {",
		"lib.system { files.\"etc/noxi/data.d/other.json\" = \"{ }\";",
		1,
	);
	for (system, why) in [
		(another, "other.json is not usable"),
		(app(1, &json!({ "bakcup": 1 })), "app.json is not usable"),
		(app(1, &json!({ "units": [] })), "names no unit"),
	] {
		f.machine.set_running(&f.machine.build(&system));
		for args in [&["restore", id][..], &["undo"], &["undo", "--any-version"]] {
			let run = f.run(&[&["system", "data"][..], args].concat()).failure();
			assert!(run.err.contains(why), "{args:?}: {}", run.err);
			assert_eq!(f.jobs(), [] as [&str; 0]);
			assert_eq!(f.db(), "one, and more");
		}
	}
}

#[test]
fn an_interrupted_restoration_is_completed_below_a_declaration_that_is_not_usable() {
	for declaration in [
		json!({ "bakcup": 1 }),
		json!({ "units": [] }),
		json!({ "units": ["ap.service"] }),
	] {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		let backup = f
			.run(&["system", "data", "backup", "--json"])
			.success()
			.json();
		f.machine.write("data/var/lib/app/db", "one, and more");
		f.killed_while_copying(&["system", "data", "restore", backup["id"].as_str().unwrap()]);
		running(&f, declaration);
		f.jobs();
		f.run(&["system", "recover", "--retry"]).success();
		assert_eq!(f.db(), "one");
		assert_eq!(f.jobs(), ["stop app.service", "start app.service"]);
		assert_eq!(f.machine.unit_state("app.service"), "active");
	}
}

#[test]
fn a_declaration_without_units_still_says_what_it_reads() {
	let old = app(1, &json!({ "units": [] }));
	let f = Fixture::new(&old, &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.run(&[
		"system",
		"switch",
		"--store-path",
		&f.new,
		"--no-data-backup",
	])
	.success();
	f.activation(&f.old, "one");
	let run = f.run(&["system", "rollback"]).failure();
	assert!(run.err.contains("error[A0012]"), "{}", run.err);
	assert_eq!(f.db(), "two");
	assert_eq!(f.profile(), PathBuf::from("system-2-link"));
}

#[test]
fn a_declaration_is_not_taken_for_less_than_it_says() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	for (declaration, why) in [
		(json!({ "bakcup": "always" }), "unknown field `bakcup`"),
		(json!({ "paths": [] }), "names no path"),
	] {
		running(&f, declaration);
		let run = f.run(&["system", "data", "backup"]).failure();
		assert!(run.err.contains(why), "{}", run.err);
		assert_eq!(f.jobs(), [] as [&str; 0]);
	}
}

#[test]
fn a_declared_path_does_not_lead_to_another_place() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.machine.write("data/etc/shadow", "secret");
	std::os::unix::fs::symlink("../../etc", f.machine.path("data/var/lib/link")).unwrap();
	for (declaration, why) in [
		(
			json!({ "paths": ["/var/lib/link/shadow"] }),
			"leads through the link",
		),
		(json!({ "paths": ["/home/somebody"] }), "home directory"),
		(
			json!({ "paths": ["/var/run/app"] }),
			"belongs to the system",
		),
	] {
		running(&f, declaration);
		let run = f.run(&["system", "data", "backup"]).failure();
		assert!(run.err.contains(why), "{}", run.err);
		assert_eq!(f.jobs(), [] as [&str; 0]);
	}
}

#[test]
fn the_newest_backup_the_target_reads_is_the_one_that_is_restored() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	let run = f.switch().success();
	let id = run.json()["data_backup"]["id"].as_str().unwrap().to_owned();
	// A later one of the same system, made while it ran with newer data.
	let later = "99990101T000000Z-000";
	let copied = Command::new("cp")
		.arg("-a")
		.arg(f.machine.path(&format!("backups/{id}")))
		.arg(f.machine.path(&format!("backups/{later}")))
		.status()
		.unwrap();
	assert!(copied.success());
	let manifest = format!("backups/{later}/backup.json");
	let mut backup: Value = serde_json::from_str(&f.machine.read(&manifest)).unwrap();
	backup["id"] = json!(later);
	backup["created_at"] = json!("9999-01-01T00:00:00Z");
	backup["services"]["app"]["schema"] = json!(2);
	f.machine.write(&manifest, &backup.to_string());

	f.activation(&f.old, "one");
	let run = f.run(&["system", "rollback", "--restore-data"]).success();
	assert!(
		run.err.contains(&format!("from backup {id}")),
		"{}",
		run.err
	);
	assert!(!run.err.contains(later), "{}", run.err);
	// Without that one there is none it reads.
	let g = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	g.activation(&g.new, "two");
	let run = g.switch().success();
	let id = run.json()["data_backup"]["id"].as_str().unwrap().to_owned();
	let manifest = format!("backups/{id}/backup.json");
	let mut backup: Value = serde_json::from_str(&g.machine.read(&manifest)).unwrap();
	backup["services"]["app"]["schema"] = json!(2);
	g.machine.write(&manifest, &backup.to_string());
	g.activation(&g.old, "one");
	let run = g.run(&["system", "rollback", "--restore-data"]).failure();
	assert!(run.err.contains("error[A0012]"), "{}", run.err);
	assert_eq!(g.db(), "two");
	assert_eq!(g.profile(), PathBuf::from("system-2-link"));
}

#[test]
fn one_broken_backup_hides_neither_the_verdict_nor_the_others() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	let run = f.switch().success();
	let id = run.json()["data_backup"]["id"].as_str().unwrap().to_owned();
	fs::create_dir(f.machine.path("backups/lost+found")).unwrap();
	// What a killed `data delete` leaves.
	f.machine.write("backups/.partial-old/0-0/db", "one");

	f.activation(&f.old, "one");
	let run = f.run(&["system", "rollback", "--json"]).failure();
	assert_eq!(run.json()["outcome"]["code"], "A0012");
	assert_eq!(f.profile(), PathBuf::from("system-2-link"));
	let list = f
		.run(&["system", "data", "list", "--json"])
		.success()
		.json();
	assert_eq!(list["backups"][0]["id"], id.as_str());
	assert_eq!(list["unusable"][0]["name"], "lost+found");
	let report = f
		.run(&["system", "data", "check", "--json"])
		.failure()
		.json();
	assert_eq!(report["services"][0]["verdict"], "incompatible");
	assert!(
		report["backups_unusable"][0]
			.as_str()
			.unwrap()
			.contains("lost+found"),
		"{report}"
	);
	f.run(&["system", "rollback", "--restore-data"]).success();
	assert_eq!(f.db(), "one");
	assert!(!f.machine.path("backups/.partial-old").exists());
	f.run(&["system", "data", "delete", &id]).success();
}

#[test]
fn data_is_not_called_compatible_without_evidence() {
	// They only differ in what makes them another system.
	let says = |when: &str| json!({ "schemaFile": "/var/lib/app/version", "backup": when });
	let f = Fixture::new(
		&app(1, &says("never")),
		&app(1, &says("always")),
		&["app.service"],
	);
	let elsewhere = f.machine.build(&app(
		1,
		&json!({ "paths": ["/var/lib/other"], "backup": "never" }),
	));
	let runs = |number: u32, closure: &str| {
		for (to, link) in [
			(closure.to_owned(), format!("profiles/system-{number}-link")),
			(
				format!("system-{number}-link"),
				"profiles/system".to_owned(),
			),
			(closure.to_owned(), "current-system".to_owned()),
		] {
			let _ = fs::remove_file(f.machine.path(&link));
			std::os::unix::fs::symlink(to, f.machine.path(&link)).unwrap();
		}
	};
	let check = ["system", "data", "check", "--to", "1", "--json"];
	let unknown = |why: &str| {
		let report = f.run(&check).success().json();
		assert_eq!(report["services"][0]["verdict"], "unknown", "{report}");
		let reasons = report["services"][0]["reasons"].to_string();
		assert!(reasons.contains(why), "{reasons}");
	};
	runs(2, &f.new);
	// The file that is to say it is missing, and then not readable.
	unknown("cannot be read");
	f.machine.write("data/var/lib/app/version", "1\n");
	let version = f.machine.path("data/var/lib/app/version");
	fs::set_permissions(&version, fs::Permissions::from_mode(0o000)).unwrap();
	unknown("cannot be read");
	fs::set_permissions(&version, fs::Permissions::from_mode(0o644)).unwrap();
	let report = f.run(&check).success().json();
	assert_eq!(report["services"][0]["verdict"], "compatible");

	// What was written since is not where the target looks.
	runs(3, &elsewhere);
	unknown("in different places");
	f.machine.activation(&f.old, "");
	let run = f.run(&["system", "rollback", "--to", "1"]).success();
	assert!(run.err.contains("in different places"), "{}", run.err);
}

#[test]
fn data_that_was_kept_keeps_its_version_and_its_backup_is_not_for_the_older_system() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	f.activation(&f.old, "two");
	f.run(&["system", "rollback", "--keep-data"]).success();
	// The older system runs with it. It does not make it its own, and may
	// have written to it what the newer one does not read.
	let report = f
		.run(&["system", "data", "check", "--to", "2", "--json"])
		.success()
		.json();
	assert_eq!(report["services"][0]["verdict"], "unknown");
	let reasons = report["services"][0]["reasons"].to_string();
	assert!(reasons.contains("the data had version 2"), "{reasons}");
	let backup = f
		.run(&["system", "data", "backup", "--json"])
		.success()
		.json();
	assert_eq!(backup["services"][0]["schema"], 2);
	let id = backup["id"].as_str().unwrap();
	let run = f.run(&["system", "data", "restore", id]).failure();
	assert!(run.err.contains("error[A0012]"), "{}", run.err);

	// This is the newest backup of the older system, and not one it reads.
	f.activation(&f.new, "two, and more");
	f.switch().success();
	f.machine.activation(&f.old, "");
	f.run(&["system", "rollback", "--restore-data"]).success();
	assert_eq!(f.db(), "one");
}

#[test]
fn what_goes_down_with_a_service_is_started_with_it() {
	let f = Fixture::new(
		&app(1, &json!({})),
		&app(2, &json!({})),
		&["app.service", "web.service", "idle.service"],
	);
	f.machine
		.write("units/web.service.requires", "app.service\n");
	f.machine
		.write("units/idle.service.requires", "app.service\n");
	f.machine.write("units/idle.service", "inactive 7\n");
	f.run(&["system", "data", "backup"]).success();
	assert_eq!(
		f.jobs(),
		["stop app.service", "start app.service web.service"]
	);
	assert_eq!(f.machine.unit_state("web.service"), "active");
	assert_eq!(f.machine.unit_state("idle.service"), "inactive");

	f.killed_while_copying(&["system", "data", "backup"]);
	assert_eq!(f.machine.unit_state("web.service"), "inactive");
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(
		run.json()["data"]["stopped"],
		json!(["app.service", "web.service"])
	);
	f.run(&["system", "recover", "--retry"]).success();
	assert_eq!(f.machine.unit_state("web.service"), "active");
}

#[test]
fn a_service_that_does_not_start_again_is_not_forgotten() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.machine.write("units/app.service.broken", "");
	let run = f.run(&["system", "data", "backup"]).failure();
	assert!(
		run.err.contains("app.service does not run again"),
		"{}",
		run.err
	);
	// The copy was good, and is not thrown away for it.
	let list = f
		.run(&["system", "data", "list", "--json"])
		.success()
		.json();
	assert_eq!(list["backups"].as_array().unwrap().len(), 1);
	for args in [
		&["system", "recover"][..],
		&["system", "recover", "--retry"],
	] {
		let run = f.run(args).failure();
		assert!(run.err.contains("app.service"), "{}", run.err);
	}
	// One that systemd starts over and over does not run either.
	fs::remove_file(f.machine.path("units/app.service.broken")).unwrap();
	f.machine.write("units/app.service.loops", "");
	let run = f.run(&["system", "recover", "--retry"]).failure();
	assert!(run.err.contains("again and again"), "{}", run.err);
	f.run(&["system", "recover"]).failure();
	fs::remove_file(f.machine.path("units/app.service.loops")).unwrap();
	f.machine.write("units/app.service", "failed 300\n");
	f.run(&["system", "recover", "--retry"]).success();
	assert_eq!(f.machine.unit_state("app.service"), "active");
	f.run(&["system", "recover"]).success();
	// noxi stops and starts it, too, which systemd counts.
	f.machine.write("units/app.service.limited", "");
	f.run(&["system", "data", "backup"]).success();
	assert_eq!(f.machine.unit_state("app.service"), "active");
}

#[test]
fn a_service_is_not_down_while_its_copy_is_compared() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	// The copy is changed when the service starts. It is noticed, so the
	// copy is read, and the disk waited for, after that.
	f.machine.write(
		"units/app.service.onstart",
		&format!(
			"for copy in '{}'/.partial-*/0-0/db; do echo more >> \"$copy\"; done\n",
			f.machine.path("backups").display()
		),
	);
	let run = f.run(&["system", "data", "backup"]).failure();
	assert!(
		run.err.contains("is not the same as the original"),
		"{}",
		run.err
	);
	assert_eq!(f.machine.unit_state("app.service"), "active");
	assert_eq!(f.machine.list("backups"), [] as [&str; 0]);
}

#[test]
fn a_signal_does_not_leave_a_service_stopped() {
	for signal in ["INT", "TERM", "HUP"] {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		f.activation(&f.new, "two");
		let switch = ["system", "switch", "--store-path", &f.new];
		let run = f.signalled_while_copying(&switch, signal);
		assert_eq!(run.code, None, "it ends by the signal: {}", run.err);
		assert!(
			run.err.contains(&format!("interrupted by SIG{signal}")),
			"{}",
			run.err
		);
		assert_eq!(f.jobs(), ["stop app.service", "start app.service"]);
		assert_eq!(f.machine.list("backups"), [] as [&str; 0]);
		assert_eq!(f.profile(), PathBuf::from("system-1-link"));

		// The same while the backup is copied next to the data.
		f.switch().success();
		f.jobs();
		f.activation(&f.old, "one");
		let run = f.signalled_while_copying(&["system", "rollback", "--restore-data"], signal);
		assert_eq!(run.code, None, "{}", run.err);
		assert_eq!(f.jobs(), [] as [&str; 0]);
		assert_eq!(
			(f.db().as_str(), f.beside()),
			("two", vec!["app".to_owned()])
		);
		assert_eq!(f.profile(), PathBuf::from("system-2-link"));
	}
}

#[test]
fn a_restoration_that_runs_out_of_space_leaves_nothing_behind() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	f.jobs();
	f.activation(&f.old, "one");
	let rollback = ["system", "rollback", "--restore-data"];
	let run = f
		.machine
		.finish(&mut f.with_cp(
			&rollback,
			"for to; do :; done\nmkdir \"$to\"\necho part > \"$to/db\"\necho 'cp: No space left on device' >&2\nexit 1",
		))
		.failure();
	assert!(run.err.contains("No space left on device"), "{}", run.err);
	assert!(run.err.contains("the data is as it was"), "{}", run.err);
	assert_eq!(f.jobs(), [] as [&str; 0], "no service was stopped for it");
	assert_eq!(
		(f.db().as_str(), f.beside()),
		("two", vec!["app".to_owned()])
	);
	// Nothing is in the way of another attempt.
	f.run(&rollback).success();
	assert_eq!(f.db(), "one");
}

/// Two services with one version each, whose data is where `paths` says.
fn pair(schema: u32, paths: [&str; 2]) -> String {
	let files: String = ["ali", "app"]
		.iter()
		.zip(paths)
		.map(|(name, path)| {
			let declaration = json!({
				"version": 1,
				"units": [format!("{name}.service")],
				"paths": [path],
				"schema": schema,
				"backup": "schema-change",
			});
			format!(
				"units.\"{name}.service\" = \"[Service]\\nExecStart=/bin/{name}-{schema}\\n\"; files.\"etc/noxi/data.d/{name}.json\" = builtins.fromJSON ''{}''; ",
				serde_json::to_string(&declaration.to_string()).unwrap()
			)
		})
		.collect();
	format!("lib.system {{ {files} }}")
}

impl Fixture {
	/// Make a backup, and return its name.
	fn backup(&self, services: &[&str]) -> String {
		let args = [&["system", "data", "backup", "--json"], services].concat();
		let run = self.run(&args).success();
		run.json()["id"].as_str().unwrap().to_owned()
	}

	/// What is in the files that were put aside as `what`, sorted.
	fn aside(&self, what: &str) -> Vec<String> {
		let mut found: Vec<String> = self
			.beside()
			.iter()
			.filter(|name| name.contains(&format!(".noxi-{what}-")))
			.map(|name| {
				let path = self.machine.path("data/var/lib").join(name);
				fs::read_to_string(path.join("db"))
					.or_else(|_| fs::read_to_string(path))
					.unwrap()
			})
			.collect();
		found.sort();
		found
	}
}

#[test]
fn what_was_written_where_nothing_was_before_survives_an_undo() {
	let paths = json!({ "paths": ["/var/lib/app", "/var/lib/new", "/var/lib/app.json"] });
	let f = Fixture::new(&app(1, &paths), &app(2, &paths), &["app.service"]);
	let id = f.backup(&[]);
	f.machine.write("data/var/lib/new/db", "before");
	f.run(&["system", "data", "restore", &id]).success();
	assert!(!f.machine.path("data/var/lib/new").exists());
	f.machine.write("data/var/lib/new/db", "since");
	// A service writes a file like this.
	f.machine.write("data/var/lib/app.json.tmp", "since, too");
	fs::rename(
		f.machine.path("data/var/lib/app.json.tmp"),
		f.machine.path("data/var/lib/app.json"),
	)
	.unwrap();
	let run = f.run(&["system", "data", "undo", "--json"]).success();
	assert_eq!(f.machine.read("data/var/lib/new/db"), "before");
	assert!(!f.machine.path("data/var/lib/app.json").exists());
	assert_eq!(f.aside("undone"), ["since", "since, too"]);
	assert_eq!(run.json()["kept"].as_array().unwrap().len(), 2);
}

#[test]
fn data_that_was_removed_is_not_said_to_be_back() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	let id = f.backup(&[]);
	f.machine.write("data/var/lib/app/db", "later");
	f.run(&["system", "data", "restore", &id]).success();
	let replaced = f.machine.path("data/var/lib").join(&f.beside()[1]);
	fs::remove_dir_all(replaced).unwrap();
	f.jobs();
	let run = f.run(&["system", "data", "undo"]).failure();
	assert!(run.err.contains("does not exist any more"), "{}", run.err);
	assert!(run.err.contains("nothing was changed"), "{}", run.err);
	assert_eq!((f.db().as_str(), f.jobs().len()), ("one", 0));
}

#[test]
fn services_that_share_a_directory_are_restored_together() {
	let shared = ["/var/lib/app", "/var/lib/app"];
	let units = ["ali.service", "app.service"];
	let f = Fixture::new(&pair(1, shared), &pair(2, shared), &units);
	f.activation(&f.new, "two");
	let backup = f.switch().success().json()["data_backup"].clone();
	assert_eq!(backup["bytes"], 3, "it is copied once: {backup}");
	f.activation(&f.old, "one, and more");
	f.run(&["system", "rollback", "--restore-data"]).success();
	assert_eq!(f.db(), "one, and more");
	assert_eq!(f.aside("replaced"), ["two"]);
	f.run(&["system", "data", "undo", "--any-version"])
		.success();
	assert_eq!(f.db(), "two");
	assert_eq!(f.aside("undone"), ["one, and more"]);

	// Asked for one of them, the data of both changes, and its version.
	let id = backup["id"].as_str().unwrap();
	f.run(&["system", "data", "restore", id, "app"]).success();
	assert_eq!(f.db(), "one");
	f.jobs();
	let id = f.backup(&["app"]);
	assert_eq!(f.jobs()[0], "stop ali.service app.service");
	let list = f
		.run(&["system", "data", "list", "--json"])
		.success()
		.json();
	let last = list["backups"].as_array().unwrap().last().unwrap().clone();
	assert_eq!(last["id"], id.as_str());
	let versions: Vec<&Value> = last["services"]
		.as_array()
		.unwrap()
		.iter()
		.map(|service| &service["schema"])
		.collect();
	assert_eq!(versions, [&json!(1), &json!(1)]);
}

#[test]
fn services_that_were_backed_up_one_by_one_are_restored_together() {
	let apart = ["/var/lib/ali", "/var/lib/app"];
	let units = ["ali.service", "app.service"];
	let f = Fixture::new(&pair(1, apart), &pair(2, apart), &units);
	f.machine.write("data/var/lib/ali/db", "one");
	let ids = [f.backup(&["app"]), f.backup(&["ali"])];
	f.activation(&f.new, "two");
	let args = [
		"system",
		"switch",
		"--no-data-backup",
		"--store-path",
		&f.new,
	];
	f.run(&args).success();
	f.machine.write("data/var/lib/ali/db", "two");
	f.machine.activation(&f.old, "");
	let run = f.run(&["system", "rollback"]).failure();
	assert!(run.err.contains("puts back the backups of"), "{}", run.err);
	let run = f
		.run(&["system", "rollback", "--restore-data", "--json"])
		.success();
	for id in &ids {
		assert!(
			run.err.contains(&format!("from backup {id}")),
			"{}",
			run.err
		);
	}
	assert_eq!(run.json()["data"]["backups"].as_array().unwrap().len(), 2);
	assert_eq!(f.db(), "one");
	assert_eq!(f.machine.read("data/var/lib/ali/db"), "one");
	assert_eq!(f.aside("replaced"), ["two", "two"]);
}

#[test]
fn a_signal_during_the_activation_waits_for_the_services() {
	for signal in ["INT", "TERM", "HUP"] {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		f.activation(&f.new, "two");
		f.switch().success();
		let there = f.machine.path("there");
		f.machine
			.activation(&f.old, &format!("touch '{}'; sleep 0.5", there.display()));
		let mut command = f.command(&["system", "rollback", "--restore-data"]);
		let run = f.signalled_when(&mut command, &there, signal);
		assert_eq!(run.code, None, "it ends by the signal: {}", run.err);
		assert!(
			run.err.contains(&format!("interrupted by SIG{signal}")),
			"{}",
			run.err
		);
		assert_eq!(f.machine.unit_state("app.service"), "active");
		assert_eq!((f.running(), f.db()), (f.old.clone(), "one".to_owned()));
		f.run(&["system", "recover"]).success();
	}
}

#[test]
fn a_service_that_runs_before_the_new_system_is_noticed() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	let run = f.switch().success();
	let id = run.json()["data_backup"]["id"].as_str().unwrap().to_owned();
	let program = |before: &str| {
		f.machine.activation(&f.old, "");
		let path = "switch-to-configuration";
		let text = f.machine.read(path);
		f.machine.write(
			path,
			&text.replacen("case", &format!("{before}\nsleep 0.05\ncase"), 1),
		);
	};
	let db = f.machine.path("data/var/lib/app/db");
	let start = format!(
		"'{}' start app.service",
		f.machine.path("systemctl").display()
	);
	let write = format!("printf two > '{}'", db.display());
	for before in [format!("{start}\n{write}"), write] {
		if f.running() == f.old {
			f.activation(&f.new, "two");
			f.run(&[
				"system",
				"switch",
				"--no-data-backup",
				"--store-path",
				&f.new,
			])
			.success();
		}
		program(&before);
		f.jobs();
		let run = f
			.run(&["system", "rollback", "--to", "1", "--restore-data"])
			.success();
		assert!(!run.err.contains("is in place"), "{}", run.err);
		assert!(
			run.err.contains(&format!(
				"`noxi system data restore {id}` puts it in place again"
			)),
			"{}",
			run.err
		);
		if before.contains("start") {
			assert!(
				run.err.contains("something started app.service"),
				"{}",
				run.err
			);
			// It was the program of the system before.
			assert!(f.jobs().contains(&"restart app.service".to_owned()));
		}
		let report = f
			.run(&["system", "data", "check", "--to", "1", "--json"])
			.success()
			.json();
		assert_eq!(report["services"][0]["verdict"], "unknown", "{report}");
		// What it says is the way out.
		f.run(&["system", "data", "restore", &id]).success();
		assert_eq!(f.db(), "one");
		let report = f
			.run(&["system", "data", "check", "--to", "1", "--json"])
			.success()
			.json();
		assert_eq!(report["services"][0]["verdict"], "compatible", "{report}");
	}
}

#[test]
fn a_socket_does_not_start_its_service_while_the_data_is_worked_on() {
	let units = ["app.service", "app.socket"];
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &units);
	f.machine
		.write("units/app.socket.triggers", "app.service\n");
	let id = f.backup(&[]);
	assert_eq!(
		f.jobs(),
		[
			"stop app.service app.socket",
			"start app.socket app.service"
		]
	);
	// The service need not run for that.
	f.machine.write("units/app.service", "inactive 7\n");
	f.run(&["system", "data", "restore", &id]).success();
	assert_eq!(f.jobs(), ["stop app.socket", "start app.socket"]);
	f.machine.write("units/app.service", "active 8\n");
	// The socket is refused while the service runs, which something started.
	f.machine
		.write("units/onshow.sh", "./../systemctl start app.service\n");
	f.machine.write("units/onshow", "6");
	f.run(&["system", "data", "undo"]);
	for unit in units {
		assert_eq!(f.machine.unit_state(unit), "active");
	}
}

#[test]
fn a_service_that_starts_during_an_undo_does_not_keep_the_wrong_data() {
	let mut noticed = 0;
	for after in 2..8 {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		let id = f.backup(&[]);
		f.machine.write("data/var/lib/app/db", "later");
		f.run(&["system", "data", "restore", &id]).success();
		f.machine.write("data/var/lib/app/db", "since");
		f.machine
			.write("units/onshow.sh", "./../systemctl start app.service\n");
		f.machine.write("units/onshow", &after.to_string());
		f.jobs();
		let run = f.run(&["system", "data", "undo"]);
		assert_eq!(f.machine.unit_state("app.service"), "active");
		if run.code == Some(0) {
			assert_eq!(f.db(), "later");
			assert_eq!(f.aside("undone"), ["since"]);
			if run
				.out
				.contains("app.service was started by something else")
			{
				noticed += 1;
				assert_eq!(
					f.jobs()
						.iter()
						.filter(|job| job.starts_with("stop"))
						.count(),
					2
				);
			}
		} else {
			noticed += 1;
			assert!(run.err.contains("app.service started while"), "{}", run.err);
			assert!(run.err.contains("nothing was changed"), "{}", run.err);
			assert_eq!(f.db(), "since");
			f.run(&["system", "recover"]).success();
		}
	}
	assert!(noticed >= 2, "it was noticed {noticed} times");
}

#[test]
fn an_undo_without_space_changes_nothing_or_all() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	let id = f.backup(&[]);
	for nth in 1..12 {
		f.machine.write("data/var/lib/app/db", "later");
		f.run(&["system", "data", "restore", &id]).success();
		f.machine.write("data/var/lib/app/db", "since");
		let fault = format!("inject=fsync:error=ENOSPC:when={nth}+");
		let command = f.command(&["system", "data", "undo"]);
		let run = f.machine.finish(
			&mut f
				.machine
				.traced(&command, &["-e", "trace=fsync", "-e", &fault]),
		);
		assert_eq!(
			f.machine.unit_state("app.service"),
			"active",
			"{nth}: {}",
			run.err
		);
		if run.code == Some(0) {
			assert_eq!(f.db(), "later", "{nth}");
		} else {
			assert_eq!(f.db(), "since", "{nth}: {}", run.err);
		}
		let _ = f.run(&["system", "recover", "--retry"]);
		f.run(&["system", "recover"]).success();
	}
}

#[test]
fn an_undo_that_was_killed_between_two_renames_can_be_finished() {
	for (path, file) in [
		("/var/lib/app", "app/db"),
		("/var/lib/app.json", "app.json"),
	] {
		// Which call it is does not matter, only that it is each of them.
		let calls = (1..4).map(|nth| ("renameat2", nth));
		for (call, nth) in calls.chain((3..8).map(|nth| ("rename", nth))) {
			let paths = json!({ "paths": [path] });
			let f = Fixture::new(&app(1, &paths), &app(2, &paths), &["app.service"]);
			let file = format!("data/var/lib/{file}");
			f.machine.write(&file, "one");
			let id = f.backup(&[]);
			f.machine.write(&file, "later");
			f.run(&["system", "data", "restore", &id]).success();
			f.machine.write(&file, "since");
			let fault = format!("inject={call}:signal=KILL:when={nth}");
			let command = f.command(&["system", "data", "undo"]);
			let run = f.machine.finish(
				&mut f
					.machine
					.traced(&command, &["-e", "trace=rename,renameat2", "-e", &fault]),
			);
			// The machine is started again, and the service makes its data
			// where it finds none.
			let fresh = !f.machine.path(&file).exists();
			if fresh {
				f.machine.write(&file, "fresh");
			}
			f.machine.write("units/app.service", "active 900\n");
			if run.code != Some(0) {
				let left = f
					.machine
					.finish(&mut f.command(&["system", "recover", "--json"]));
				let run = if left.json()["data"].is_null() {
					// It had not begun.
					f.run(&["system", "data", "undo"]).success()
				} else {
					f.run(&["system", "recover", "--retry"]).success()
				};
				for name in f.beside().iter().filter(|name| name.contains("undone")) {
					assert!(run.out.contains(name.as_str()), "{}", run.out);
				}
			}
			assert_eq!(f.machine.read(&file), "later", "{path} {nth}");
			let mut kept = vec!["fresh"; usize::from(fresh)];
			kept.push("since");
			assert_eq!(f.aside("undone"), kept, "{path} {nth}");
			assert_eq!(f.machine.unit_state("app.service"), "active");
		}
	}
}

#[test]
fn a_restoration_goes_on_where_two_files_cannot_change_places() {
	for nth in 1..4 {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		let id = f.backup(&[]);
		f.machine.write("data/var/lib/app/db", "later");
		let command = f.command(&["system", "data", "restore", &id]);
		let kill = format!("inject=rename:signal=KILL:when={nth}");
		// The renames of the journal come first.
		let kill = kill.replace(&format!("when={nth}"), &format!("when={}", nth + 4));
		let run = f.machine.finish(&mut f.machine.traced(
			&command,
			&[
				"-e",
				"trace=rename,renameat2",
				"-e",
				"inject=renameat2:error=EINVAL",
				"-e",
				&kill,
			],
		));
		let fresh = !f.machine.path("data/var/lib/app").exists();
		if fresh {
			f.machine.write("data/var/lib/app/db", "fresh");
		}
		if run.code != Some(0) {
			f.run(&["system", "recover", "--retry"]).success();
		}
		assert_eq!(f.db(), "one", "{nth}");
		let mut replaced = vec!["fresh"; usize::from(fresh)];
		replaced.push("later");
		assert_eq!(f.aside("replaced"), replaced, "{nth}");
		assert_eq!(f.aside("restore"), [] as [&str; 0], "{nth}");
	}
}

#[test]
fn a_program_that_only_says_it_succeeded_does_not_keep_the_restored_data() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	f.machine
		.write("switch-to-configuration", "#!/bin/sh\nexit 0\n");
	let run = f.run(&["system", "rollback", "--restore-data"]).failure();
	assert!(run.err.contains("so its data was put back"), "{}", run.err);
	assert_eq!((f.running(), f.db()), (f.new.clone(), "two".to_owned()));
	assert_eq!(f.machine.unit_state("app.service"), "active");
}

/// The verdict on `app` for a generation, with the exit status.
fn verdict(f: &Fixture, to: &str, journal: Option<&Path>) -> (String, String) {
	let mut command = f.command(&["system", "data", "check", "--to", to, "--json"]);
	if let Some(journal) = journal {
		command.env("NOXI_JOURNALCTL", journal);
	}
	let service = f.machine.finish(&mut command).json()["services"][0].clone();
	(
		service["verdict"].as_str().unwrap().to_owned(),
		service["reasons"].to_string(),
	)
}

#[test]
fn an_older_system_that_noxi_did_not_start_does_not_say_what_the_data_is() {
	for how in ["menu", "test"] {
		let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
		f.activation(&f.new, "two");
		let action = if how == "menu" { "switch" } else { "test" };
		f.run(&["system", action, "--store-path", &f.new]).success();
		// The machine is started again, with the older system.
		f.machine.started_with(&f.old);
		let (found, why) = verdict(&f, "1", None);
		assert_eq!(found, "incompatible", "{how}: {why}");
		// Its own backup does not have version 1 either.
		let id = f.backup(&[]);
		let run = f.run(&["system", "data", "restore", &id]).failure();
		assert!(run.err.contains("error[A0012]"), "{}", run.err);

		// The way back is the backup from before, although the older system
		// runs already.
		f.machine.activation(&f.old, "");
		if how == "menu" {
			let run = f.run(&["system", "rollback"]).failure();
			assert!(run.err.contains("error[A0012]"), "{}", run.err);
			assert!(run.err.contains("--restore-data puts back"), "{}", run.err);
			f.run(&["system", "rollback", "--restore-data"]).success();
		} else {
			// The profile never left it, so only the data is to go back.
			let first = &f.machine.list("backups")[0];
			f.run(&["system", "data", "restore", first]).success();
		}
		assert_eq!(f.db(), "one", "{how}");
		assert_eq!(verdict(&f, "1", None).0, "compatible", "{how}");
	}
}

#[test]
fn ordinary_ways_to_a_system_leave_the_version_known() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	// Nothing was ever written down.
	assert_eq!(verdict(&f, "1", None).0, "compatible");
	let generation = |number: u32, closure: &str| {
		for (to, link) in [
			(closure.to_owned(), format!("profiles/system-{number}-link")),
			(
				format!("system-{number}-link"),
				"profiles/system".to_owned(),
			),
		] {
			let _ = fs::remove_file(f.machine.path(&link));
			std::os::unix::fs::symlink(to, f.machine.path(&link)).unwrap();
		}
	};
	// Another tool made and started the newer one.
	generation(2, &f.new);
	f.machine.started_with(&f.new);
	assert_eq!(verdict(&f, "2", None).0, "compatible");
	assert_eq!(verdict(&f, "1", None).0, "incompatible");
	// noxi installs a third for the next boot, which happens, twice.
	let third = f.machine.build(&app(3, &json!({})));
	f.machine.activation(&third, "");
	f.run(&["system", "boot", "--store-path", &third]).success();
	for _ in 0..2 {
		f.machine.started_with(&third);
		assert_eq!(verdict(&f, "3", None).0, "compatible");
		assert_eq!(verdict(&f, "2", None).0, "incompatible");
	}
	// A backup from then is of use.
	let fourth = f.machine.build(&app(4, &json!({})));
	f.activation(&fourth, "four");
	f.run(&["system", "switch", "--store-path", &fourth])
		.success();
	f.machine.activation(&third, "");
	f.run(&["system", "rollback", "--restore-data"]).success();
	assert_eq!(f.db(), "one");
}

#[test]
fn a_later_generation_that_may_have_run_leaves_a_doubt_unless_the_journal_tells() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	f.machine.activation(&f.old, "");
	f.run(&["system", "rollback", "--restore-data"]).success();
	assert_eq!(verdict(&f, "1", None).0, "compatible");
	// After a reboot, nobody says that it was the first.
	f.machine.started_with(&f.old);
	let (found, why) = verdict(&f, "1", None);
	assert_eq!(found, "unknown");
	assert!(why.contains("it can have version 2 by now"), "{why}");
	let boot = |system: &str| {
		format!("Kernel command line: init=/nix/store/x/init quiet init={system}/init")
	};
	let journal = f.machine.journal(&[boot(&f.old)]);
	assert_eq!(verdict(&f, "1", Some(&journal)).0, "compatible");
	let journal = f.machine.journal(&[
		boot(&f.old),
		format!("switching to system configuration {}", f.new),
		boot(&f.old),
	]);
	assert_eq!(verdict(&f, "1", Some(&journal)).0, "incompatible");
	// One that does not go back far enough is no evidence.
	f.machine.write("journalctl", "#!/bin/sh\nexit 1\n");
	assert_eq!(verdict(&f, "1", Some(&journal)).0, "unknown");
}

#[test]
fn a_system_without_declarations_gets_no_file() {
	let plain = |version: u32| {
		format!(
			"lib.system {{ units.\"app.service\" = \"[Service]\\nExecStart=/bin/app-{version}\\n\"; }}"
		)
	};
	let f = Fixture::new(&plain(1), &plain(2), &["app.service"]);
	f.activation(&f.new, "two");
	f.switch().success();
	f.machine.activation(&f.old, "");
	f.run(&["system", "rollback"]).success();
	assert_eq!(f.machine.list("backups"), [] as [&str; 0]);
}

#[test]
fn an_undo_that_cannot_write_down_the_version_does_not_leave_the_old_one() {
	let f = Fixture::new(&app(1, &json!({})), &app(2, &json!({})), &["app.service"]);
	f.activation(&f.new, "two");
	let run = f.switch().success();
	let id = run.json()["data_backup"]["id"].as_str().unwrap().to_owned();
	f.machine.activation(&f.old, "");
	f.run(&["system", "rollback", "--restore-data"]).success();
	let mut undone = 0;
	for nth in 1..14 {
		let fault = format!("inject=fsync:error=ENOSPC:when={nth}+");
		let command = f.command(&["system", "data", "undo", "--any-version"]);
		f.machine.finish(
			&mut f
				.machine
				.traced(&command, &["-e", "trace=fsync", "-e", &fault]),
		);
		if f.db() == "two" {
			undone += 1;
			let (found, why) = verdict(&f, "1", None);
			assert_ne!(found, "compatible", "{nth}: {why}");
			f.run(&["system", "recover", "--retry"]);
			f.run(&["system", "data", "restore", &id]).success();
		}
		assert_eq!(f.db(), "one");
	}
	assert!(undone > 0);
}
