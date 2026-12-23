//! Data of services that outlives a rollback: what is declared and what is
//! only found, backups before a switch, and putting them back. The services
//! are stand-ins, and their data is below a directory of the test.

mod machine;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

	/// Run noxi with a `cp` that copies and then waits, and kill it there.
	fn killed_while_copying(&self, args: &[&str]) {
		let path = std::env::var("PATH").unwrap();
		let copied = self.machine.path("copied");
		self.machine.write(
			"bin/cp",
			&format!(
				"#!/bin/sh\nPATH='{path}'\ncp \"$@\" || exit 1\ntouch '{}'\nwhile :; do sleep 0.05; done\n",
				copied.display()
			),
		);
		let cp = self.machine.path("bin/cp");
		fs::set_permissions(&cp, fs::Permissions::from_mode(0o755)).unwrap();
		let bin = self.machine.path("bin");
		self.killed_when(
			self.command(args)
				.env("PATH", format!("{}:{path}", bin.display())),
			&copied,
		);
	}

	/// Run noxi and kill it once `file` exists, which is removed.
	fn killed_when(&self, command: &mut Command, file: &Path) {
		let mut noxi = command
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.spawn()
			.unwrap();
		let deadline = Instant::now() + Duration::from_secs(60);
		while !file.exists() {
			assert!(Instant::now() < deadline, "it did not get there");
			std::thread::sleep(Duration::from_millis(20));
		}
		noxi.kill().unwrap();
		noxi.wait().unwrap();
		fs::remove_file(file).unwrap();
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

	// And it can be undone, without losing what the older system wrote.
	let run = f.run(&["system", "data", "undo", "--json"]).success();
	assert_eq!(f.db(), "two");
	let kept = run.json()["kept"][0].as_str().unwrap().to_owned();
	assert_eq!(
		fs::read_to_string(format!("{kept}/db")).unwrap(),
		"one, and more"
	);
	// The user may know better.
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
fn a_restoration_that_was_killed_while_copying_stops_the_service_again() {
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
		let run = f.run(&["system", "recover", "--retry"]).failure();
		assert!(
			run.err.contains("started while the data was worked on"),
			"{}",
			run.err
		);
		assert_eq!(f.db(), "two, after the reboot");
		fs::remove_file(f.machine.path("units/app.service.stuck")).unwrap();
		f.jobs();

		if how == "undo" {
			f.run(&["system", "data", "undo"]).success();
		} else {
			if how == "--previous" {
				f.activation(&f.new, "two, after the reboot");
			}
			f.run(&["system", "recover", how]).success();
		}
		assert_eq!(f.jobs()[0], "stop app.service", "{how}");
		assert_eq!(f.machine.unit_state("app.service"), "active");
		let beside = f.beside();
		if how == "--retry" {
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
