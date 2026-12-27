//! The configuration a generation was built from, and putting it back: real
//! systems built from a flake in a Git repository.

mod machine;

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use machine::{Machine, Run};
use serde_json::{Value, json};

struct Fixture {
	machine: Machine,
}

impl Fixture {
	fn new() -> Self {
		let machine = Machine::new();
		machine.flake("lib.system { packages = [ (lib.package (import ./package.nix) { }) ]; }");
		machine.write("etc/nixos/package.nix", "\"one-1.0\"\n");
		let f = Fixture { machine };
		f.git(&["init", "-q", "-b", "main"]);
		f.commit("first");
		f
	}

	fn git(&self, args: &[&str]) -> String {
		let output = Command::new("git")
			.arg("-C")
			.arg(self.machine.path("etc/nixos"))
			.args([
				"-c",
				"user.name=Test",
				"-c",
				"user.email=test@invalid",
				"-c",
				"commit.gpgsign=false",
			])
			.args(args)
			.env("GIT_CONFIG_GLOBAL", "/dev/null")
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"{}",
			String::from_utf8_lossy(&output.stderr)
		);
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	}

	fn commit(&self, message: &str) {
		self.git(&["add", "-A"]);
		self.git(&["commit", "-q", "-m", message]);
	}

	fn write(&self, name: &str, text: &str) {
		self.machine.write(&format!("etc/nixos/{name}"), text);
	}

	fn read(&self, name: &str) -> String {
		self.machine.read(&format!("etc/nixos/{name}"))
	}

	/// Switch to the configuration as it is.
	fn switch(&self, more: &[&str]) {
		let reference = format!("{}#host", self.machine.path("etc/nixos").display());
		// The real program would activate what the profile points at.
		let program = self.machine.path("switch-to-configuration");
		self.machine.write(
			"switch-to-configuration",
			&format!(
				"#!/bin/sh\nln -sfn \"$(readlink '{dir}'/\"$(readlink '{dir}/system')\")\" '{current}'\n",
				dir = self.machine.path("profiles").display(),
				current = self.machine.path("current-system").display()
			),
		);
		fs::set_permissions(
			&program,
			std::os::unix::fs::PermissionsExt::from_mode(0o755),
		)
		.unwrap();
		let args = ["system", "switch", "--flake", &reference];
		self.run(&[&args[..], more].concat()).success();
	}

	fn command(&self, args: &[&str]) -> Command {
		let mut command = self.machine.command();
		command
			.env(
				"NOXI_ACTIVATION_PROGRAM",
				self.machine.path("switch-to-configuration"),
			)
			.args(args);
		// Not every test has a service manager.
		let systemctl = self.machine.path("systemctl");
		if systemctl.exists() {
			command.env("NOXI_SYSTEMCTL", systemctl);
		}
		command
	}

	fn run(&self, args: &[&str]) -> Run {
		self.machine.finish(&mut self.command(args))
	}

	fn generation(&self) -> String {
		let link = fs::read_link(self.machine.path("profiles/system")).unwrap();
		link.to_str().unwrap().to_owned()
	}
}

#[test]
fn a_rollback_puts_back_uncommitted_files_and_keeps_the_ones_it_replaces() {
	let f = Fixture::new();
	// Generation 1 is built from edits nobody committed.
	f.write("package.nix", "\"two-1.0\"\n");
	f.write("extra.nix", "{ }\n");
	f.git(&["add", "-N", "extra.nix"]);
	f.switch(&[]);
	let kept = f.machine.path("snapshots/sources");
	let mode = std::os::unix::fs::PermissionsExt::mode(&kept.metadata().unwrap().permissions());
	assert_eq!(mode & 0o777, 0o700, "a configuration can have secrets");

	fs::remove_file(f.machine.path("etc/nixos/extra.nix")).unwrap();
	f.write("package.nix", "\"three-1.0\"\n");
	f.commit("later");
	f.write("package.nix", "\"four-1.0\"\n");
	f.switch(&[]);
	// Edited once more since, and a file of its own.
	f.write("package.nix", "\"five-1.0\" # not saved anywhere\n");
	f.write("notes.txt", "mine\n");
	let head = f.git(&["rev-parse", "HEAD"]);

	// Without the flag the files stay, and the message says what to do.
	let run = f.run(&["system", "rollback", "--json"]).success();
	assert_eq!(f.generation(), "system-1-link");
	assert_eq!(f.read("package.nix"), "\"five-1.0\" # not saved anywhere\n");
	assert!(
		run.err.contains("2 files there are different now"),
		"{}",
		run.err
	);
	assert!(
		run.err.contains("noxi system source restore 1"),
		"{}",
		run.err
	);
	let changes = json!([
		{ "path": "extra.nix", "change": "added" },
		{ "path": "package.nix", "change": "modified" },
	]);
	assert_eq!(run.json()["generation_source"]["found"]["changes"], changes);

	let run = f
		.run(&["system", "source", "restore", "1", "--dry-run", "--json"])
		.success();
	assert_eq!(run.json()["changes"], changes);
	assert_eq!(f.read("package.nix"), "\"five-1.0\" # not saved anywhere\n");

	// The rollback built nothing, and its snapshot leads to the files too.
	let snapshot = f.run(&["system", "rollback", "--to", "2", "--json"]);
	let snapshot = snapshot.success().json()["snapshot"].clone();
	let show = ["system", "source", "show", "--json", "--snapshot"];
	let run = f.run(&[&show[..], &[snapshot.as_str().unwrap()]].concat());
	assert_eq!(run.success().json()["snapshot"], "0002");

	// From generation 2, whose source is another one again.
	let run = f
		.run(&["system", "rollback", "--restore-source", "--json"])
		.success();
	assert_eq!(f.read("package.nix"), "\"two-1.0\"\n");
	assert_eq!(f.read("extra.nix"), "{ }\n");
	assert_eq!(f.read("notes.txt"), "mine\n");
	// A flake does not see files that Git does not know.
	assert_eq!(f.git(&["ls-files", "extra.nix"]), "extra.nix");
	assert_eq!(f.git(&["rev-parse", "HEAD"]), head, "the commit stays");
	let restored = &run.json()["generation_source"]["restored"];
	assert_eq!(restored["other_files"], json!(["notes.txt"]));
	let version = &restored["kept"][0];
	assert_eq!(version["path"], "package.nix");
	let version = version["file"].as_str().unwrap();
	assert_eq!(
		fs::read_to_string(version).unwrap(),
		"\"five-1.0\" # not saved anywhere\n"
	);
	let dir = Path::new(version).parent().unwrap();
	assert!(run.err.contains(dir.to_str().unwrap()), "{}", run.err);
	// It was named, so no later command has to, and no copy is left.
	let left = |dir: &Path| fs::read_dir(dir).unwrap().count();
	assert_eq!(left(dir.parent().unwrap()), 1);
	let list = f.run(&["system", "candidate", "list", "--json"]).success();
	assert_eq!(list.json()["candidates"], json!([]));

	// The restored files build the generation again.
	let reference = format!("{}#host", f.machine.path("etc/nixos").display());
	let run = f
		.run(&["system", "build", "--flake", &reference, "--json"])
		.success();
	let generation = fs::read_link(f.machine.path("profiles/system-1-link")).unwrap();
	assert_eq!(run.json()["closure"], generation.to_str().unwrap());

	// That build and the rollbacks are not mistaken for the source.
	let run = f
		.run(&["system", "source", "show", "2", "--json"])
		.success();
	assert_eq!(run.json()["snapshot"], "0002");
	assert_eq!(run.json()["current"], false);
}

#[test]
fn an_exact_restoration_takes_away_later_files_and_keeps_them() {
	use std::os::unix::fs::PermissionsExt;

	let f = Fixture::new();
	f.write("private.nix", "\"token\"\n");
	let private = f.machine.path("etc/nixos/private.nix");
	fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
	f.commit("private");
	f.switch(&[]);
	fs::remove_file(&private).unwrap();
	f.write("package.nix", "\"two-1.0\"\n");
	f.commit("later");
	f.switch(&[]);
	f.write("draft.nix", "mine\n");
	f.write(".gitignore", "secret\n");
	f.write("secret", "ignored\n");

	let restore = ["system", "source", "restore", "1", "--exact", "--json"];
	let run = f.run(&[&restore[..], &["--dry-run"]].concat()).success();
	let changes = json!([
		{ "path": ".gitignore", "change": "removed" },
		{ "path": "draft.nix", "change": "removed" },
		{ "path": "package.nix", "change": "modified" },
		{ "path": "private.nix", "change": "added" },
	]);
	assert_eq!(run.json()["changes"], changes);
	assert_eq!(f.read("draft.nix"), "mine\n");

	let run = f.run(&restore).success().json();
	assert_eq!(run["changes"], changes);
	assert_eq!(f.read("package.nix"), "\"one-1.0\"\n");
	assert!(!f.machine.path("etc/nixos/draft.nix").exists());
	let kept = run["kept"].as_array().unwrap();
	let version = |path: &str| {
		let kept = kept.iter().find(|kept| kept["path"] == path).unwrap();
		fs::read_to_string(kept["file"].as_str().unwrap()).unwrap()
	};
	assert_eq!(version("draft.nix"), "mine\n");
	assert_eq!(version(".gitignore"), "secret\n");
	assert_eq!(version("package.nix"), "\"two-1.0\"\n");
	// Git never showed this one, so noxi does not know of it.
	assert_eq!(f.read("secret"), "ignored\n");
	let mode = private.metadata().unwrap().permissions().mode();
	assert_eq!(mode & 0o777, 0o600, "it was private");
}

#[test]
fn a_rollback_to_a_snapshot_can_restore_its_source() {
	let f = Fixture::new();
	f.write("package.nix", "\"two-1.0\"\n");
	f.switch(&[]);
	f.write("package.nix", "\"three-1.0\"\n");
	f.switch(&[]);
	// This command opens no store, so the system has to be where the
	// generation and the snapshot say it is.
	let link = f.machine.path("profiles/system-1-link");
	let logical = fs::read_link(&link).unwrap();
	let logical = logical.to_str().unwrap();
	let physical = f.machine.physical(logical);
	fs::remove_file(&link).unwrap();
	std::os::unix::fs::symlink(&physical, &link).unwrap();
	let record = "snapshots/0001.json";
	let text = f.machine.read(record);
	assert!(text.contains(logical));
	f.machine
		.write(record, &text.replace(logical, physical.to_str().unwrap()));

	let profile = f.machine.path("profiles/system");
	let run = f
		.run(&[
			"snapshot",
			"rollback",
			"0001",
			"--restore-source",
			"--profile",
			profile.to_str().unwrap(),
		])
		.success();
	assert_eq!(f.generation(), "system-1-link");
	assert_eq!(f.read("package.nix"), "\"two-1.0\"\n");
	// What runs is what runs on this machine, not on the host of the test.
	let running = fs::read_link(f.machine.path("current-system")).unwrap();
	assert!(
		run.out
			.contains(&format!("running:    {}", running.display())),
		"{}",
		run.out
	);
	assert!(
		format!("{}{}", run.out, run.err).contains("the versions that were there are in "),
		"{}{}",
		run.out,
		run.err
	);
}

#[test]
fn a_source_that_is_not_known_stops_a_restoration_and_not_a_rollback() {
	let f = Fixture::new();
	f.switch(&["--no-snapshot"]);
	f.write("package.nix", "\"two-1.0\"\n");
	f.switch(&[]);
	f.write("package.nix", "\"three-1.0\"\n");
	f.commit("clean");
	f.switch(&[]);

	let run = f
		.run(&["system", "rollback", "--to", "1", "--restore-source"])
		.failure();
	assert!(run.err.contains("error[R0006]"), "{}", run.err);
	assert_eq!(f.generation(), "system-3-link");
	assert_eq!(f.read("package.nix"), "\"three-1.0\"\n");

	// Older snapshots have no files. A clean commit is as good, and one
	// with changes on top is not the source.
	fs::remove_dir_all(f.machine.path("snapshots/sources")).unwrap();
	f.write("package.nix", "\"four-1.0\"\n");
	let run = f.run(&["system", "source", "restore", "2"]).failure();
	assert!(run.err.contains("changes on top of commit"), "{}", run.err);
	let run = f
		.run(&["system", "source", "restore", "3", "--json"])
		.success();
	assert_eq!(f.read("package.nix"), "\"three-1.0\"\n");
	let version = run.json()["kept"][0]["file"].as_str().unwrap().to_owned();
	assert_eq!(fs::read_to_string(version).unwrap(), "\"four-1.0\"\n");

	f.run(&["system", "rollback", "--to", "1"]).success();
	assert_eq!(f.generation(), "system-1-link");
}

#[test]
fn a_configuration_that_was_replaced_is_not_forgotten_when_noxi_is_killed() {
	let f = Fixture::new();
	f.machine.service_manager(&[]);
	f.write("package.nix", "\"two-1.0\"\n");
	f.switch(&[]);
	f.write("package.nix", "\"three-1.0\"\n");
	f.switch(&[]);
	// It waits for the profile, which comes after the configuration.
	let lock = fs::File::create(f.machine.path("profiles/system.lock")).unwrap();
	lock.lock().unwrap();
	let mut noxi = f
		.command(&["system", "rollback", "--restore-source"])
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();
	let record = || {
		let text = fs::read(f.machine.path("snapshots/activation.json")).unwrap();
		serde_json::from_slice::<Value>(&text).unwrap()
	};
	let deadline = Instant::now() + Duration::from_secs(60);
	while !record()["source"]
		.as_str()
		.is_some_and(|text| text.contains("was restored from snapshot 0001"))
	{
		assert!(Instant::now() < deadline, "{}", record());
		std::thread::sleep(Duration::from_millis(20));
	}
	noxi.kill().unwrap();
	noxi.wait().unwrap();
	drop(lock);
	assert_eq!(f.read("package.nix"), "\"two-1.0\"\n");
	assert_eq!(f.generation(), "system-2-link");

	let run = f.run(&["system", "recover"]).failure();
	assert!(run.out.contains("interrupted"), "{}", run.out);
	assert!(
		run.out.contains("was restored from snapshot 0001 (modified package.nix), and the versions that were there are in "),
		"{}",
		run.out
	);
	let run = f.run(&["system", "recover", "--retry"]).success();
	assert!(run.err.contains("was restored from"), "{}", run.err);
	assert_eq!(f.generation(), "system-1-link");
	f.run(&["system", "recover"]).success();
}

#[test]
fn a_rollback_that_moved_the_profile_and_stopped_is_not_complete() {
	let f = Fixture::new();
	f.write(
		"flake.lock",
		"{ \"nodes\": { \"root\": {} }, \"root\": \"root\", \"version\": 7 }\n",
	);
	f.commit("lock");
	f.switch(&[]);
	f.write("package.nix", "\"two-1.0\"\n");
	f.switch(&[]);
	// The system has to be where the generation says it is.
	let link = f.machine.path("profiles/system-1-link");
	let logical = fs::read_link(&link).unwrap().into_os_string();
	let logical = logical.to_str().unwrap();
	let physical = f.machine.physical(logical);
	fs::remove_file(&link).unwrap();
	std::os::unix::fs::symlink(&physical, &link).unwrap();
	let text = f.machine.read("snapshots/0001.json");
	f.machine.write(
		"snapshots/0001.json",
		&text.replace(logical, physical.to_str().unwrap()),
	);
	let configuration = f.machine.path("etc/nixos");
	let mode = |mode| {
		let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
		fs::set_permissions(&configuration, mode).unwrap();
	};
	mode(0o555);
	let profile = f.machine.path("profiles/system");
	let run = f.run(&[
		"snapshot",
		"rollback",
		"0001",
		"--restore-lock",
		"--profile",
		profile.to_str().unwrap(),
	]);
	mode(0o755);
	let run = run.failure();
	assert!(run.err.contains("the lock was not restored"), "{}", run.err);
	assert_eq!(f.generation(), "system-1-link");
	let run = f.run(&["system", "recover", "--json"]).failure();
	assert_eq!(run.json()["status"], "failed");
}
