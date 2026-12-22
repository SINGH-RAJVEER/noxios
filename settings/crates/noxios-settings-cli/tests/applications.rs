//! User applications through the real executable: a private store, real
//! builds, and a profile in a temporary home.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use support::Fixture;

const PROFILE: &str = "home/.local/state/nix/profiles/noxios-applications";
const DECLARATION: &str = "home/.config/noxios-settings/applications.nix";

fn output_of(fixture: &Fixture, executable: &str) -> String {
	let output = Command::new(fixture.path(PROFILE).join("bin").join(executable))
		.output()
		.expect("installed application");
	String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn generation(fixture: &Fixture) -> Option<PathBuf> {
	fs::read_link(fixture.path(PROFILE)).ok()
}

/// No command of a user application change may reach a configuration.
fn assert_no_system_work(fixture: &Fixture) {
	let commands = fixture.commands();
	assert!(!commands.is_empty());
	for forbidden in [
		"nixosConfigurations",
		"homeConfigurations",
		"toplevel",
		"switch-to-configuration",
		"activationPackage",
		"sudo",
		"/nix/var/nix/profiles",
		&fixture.path("config").display().to_string(),
	] {
		assert!(!commands.contains(forbidden), "{forbidden} in:\n{commands}");
	}
}

#[test]
fn an_application_is_added_updated_removed_and_rolled_back_without_the_system() {
	let mut fixture = Fixture::new();
	// A configuration that cannot even be evaluated does not get in the way.
	fixture.write(
		"config/configuration.nix",
		"throw \"must not be evaluated\"\n",
	);
	let before = fs::read_to_string(fixture.path("config/home.nix")).unwrap();

	let plan = fixture.json(&["apps", "add", "finder", "--dry-run", "--json"]);
	assert_eq!(plan["changed"], true);
	assert!(plan["source"].is_object());
	assert!(!fixture.path(DECLARATION).exists());
	assert_eq!(generation(&fixture), None);

	let built = fixture.json(&["apps", "add", "finder", "--build-only", "--json"]);
	assert!(built["generation"].is_null());
	assert!(!fixture.path(DECLARATION).exists());

	// The system state comes from the profile root, as everything else does.
	fixture.link("system-7-link", "root/nix/var/nix/profiles/system");
	let applied = fixture.json(&["apps", "add", "finder", "--yes", "--json"]);
	assert_eq!(applied["generation"], 1);
	assert_eq!(applied["systemUnchanged"], true);
	assert_eq!(
		applied["system"]["bootDefault"], "system-7-link",
		"{applied}"
	);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.0");

	fixture.ok(&["apps", "add", "viewer", "--yes"]);
	assert_eq!(output_of(&fixture, "viewer"), "viewer 1.0");

	fixture.package_set("newer", "2.0");
	fixture.lock("newer");
	// The scope keeps its own nixpkgs until it is updated.
	fixture.ok(&["apps", "remove", "viewer", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.0");
	assert!(!fixture.path(PROFILE).join("bin/viewer").exists());
	fixture.ok(&["apps", "update", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 2.0");

	fixture.ok(&["apps", "rollback", "2", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.0");
	assert_eq!(output_of(&fixture, "viewer"), "viewer 1.0");
	let status = fixture.json(&["apps", "list", "--json"]);
	assert_eq!(status["inSync"], true, "{status}");
	assert!(status["applications"]["viewer"].is_object());
	assert_eq!(status["generations"].as_array().unwrap().len(), 4);

	// Keeping the declaration makes the difference visible instead.
	fixture.ok(&["apps", "rollback", "1", "--keep-declaration", "--yes"]);
	let status = fixture.json(&["apps", "list", "--json"]);
	assert_eq!(status["inSync"], false, "{status}");

	assert_no_system_work(&fixture);
	assert_eq!(
		fs::read_to_string(fixture.path("config/home.nix")).unwrap(),
		before
	);

	// Another copy earlier on PATH wins, and that is reported.
	fixture.script("bin/finder", "echo other");
	fixture.set(
		"PATH",
		format!(
			"{}:{}",
			fixture.path("bin").display(),
			fixture.path(PROFILE).join("bin").display()
		),
	);
	let said = fixture.ok(&["apps", "list"]);
	assert!(said.contains("earlier in PATH"), "{said}");
	let said = fixture.ok(&["why", "finder"]);
	assert!(said.contains("noxi settings apps remove finder"), "{said}");
}

#[test]
fn a_refused_or_failed_change_leaves_the_declaration_and_profile_alone() {
	let fixture = Fixture::new();
	fixture.ok(&["apps", "add", "finder", "--yes"]);
	let declaration = fs::read_to_string(fixture.path(DECLARATION)).unwrap();
	let active = generation(&fixture);
	let unchanged = |what: &str| {
		assert_eq!(
			fs::read_to_string(fixture.path(DECLARATION)).unwrap(),
			declaration,
			"{what}"
		);
		assert_eq!(generation(&fixture), active, "{what}");
	};
	for (package, reason) in [
		("wrecked", "broken"),
		("closed", "--allow-unfree"),
		("leaky", "--allow-insecure"),
		("elsewhere", fixture.system()),
		("gone", "nixpkgs names finder instead"),
		("failing", "building the application environment failed"),
	] {
		let said = fixture.fails(&["apps", "add", package, "--yes"]);
		assert!(said.contains(reason), "{package}: {said}");
		unchanged(package);
	}
	fixture.fails(&["apps", "remove", "viewer", "--yes"]);
	// Without a terminal and without --yes there is nobody to confirm.
	assert!(fixture.fails(&["apps", "add", "viewer"]).contains("--yes"));
	unchanged("unconfirmed");

	// The profile switch failing takes the saved declaration back.
	fixture.write("fail-nix-env", "");
	let said = fixture.fails(&["apps", "add", "viewer", "--yes"]);
	assert!(said.contains("nothing was changed"), "{said}");
	unchanged("failed switch");
	fs::remove_file(fixture.path("fail-nix-env")).unwrap();

	fixture.ok(&["apps", "add", "closed", "--allow-unfree", "--yes"]);
	assert_eq!(output_of(&fixture, "closed"), "closed 1.0");
	fixture.ok(&["apps", "add", "leaky", "--allow-insecure", "--yes"]);

	fs::write(fixture.path(DECLARATION), "{ }\n").unwrap();
	fixture.fails(&["apps", "remove", "finder", "--yes"]);
	assert_eq!(
		fs::read_to_string(fixture.path(DECLARATION)).unwrap(),
		"{ }\n"
	);
}

#[test]
fn a_change_that_died_before_switching_is_undone() {
	let fixture = Fixture::new();
	fixture.ok(&["apps", "add", "finder", "--yes"]);
	let declaration = fs::read_to_string(fixture.path(DECLARATION)).unwrap();
	fixture.write("crash-nix-env", "");
	let output = fixture.run(&["apps", "add", "viewer", "--yes"]);
	assert_eq!(output.status.code(), None, "killed by the fixture");
	let candidate = fixture.path("home/.local/state/noxios-settings/applications-candidate");
	assert!(
		candidate.symlink_metadata().is_ok(),
		"the dead change left its root"
	);
	assert_ne!(
		fs::read_to_string(fixture.path(DECLARATION)).unwrap(),
		declaration
	);
	fs::remove_file(fixture.path("crash-nix-env")).unwrap();
	let status = fixture.json(&["apps", "list", "--json"]);
	assert!(
		status["recovered"].as_str().unwrap().contains("undone"),
		"{status}"
	);
	assert_eq!(status["inSync"], true);
	assert!(
		candidate.symlink_metadata().is_err(),
		"the next command removed it"
	);
	assert_eq!(
		fs::read_to_string(fixture.path(DECLARATION)).unwrap(),
		declaration
	);
	fixture.ok(&["apps", "add", "viewer", "--yes"]);
}

#[test]
fn an_application_can_be_held_at_its_own_revision() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	let old = format!("path:{}", fixture.path("old").display());
	fixture.ok(&["apps", "add", "viewer", "--yes"]);
	fixture.ok(&["--channel", &old, "apps", "add", "finder", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 0.5");
	assert_eq!(output_of(&fixture, "viewer"), "viewer 1.0");
	fixture.package_set("newer", "2.0");
	fixture.lock("newer");
	let said = fixture.ok(&["apps", "update", "--dry-run"]);
	assert!(said.contains("finder stays"), "{said}");
	fixture.ok(&["apps", "update", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 0.5");
	assert_eq!(output_of(&fixture, "viewer"), "viewer 2.0");
}

#[test]
fn connecting_the_profile_is_an_ordinary_reviewed_configuration_change() {
	let fixture = Fixture::new();
	let line = fixture.ok(&["apps", "connect", "--print"]);
	assert_eq!(
		line,
		"export PATH=\"$HOME/.local/state/nix/profiles/noxios-applications/bin:$PATH\"\n"
	);
	let connect = [
		"--target",
		"home-manager",
		"apps",
		"connect",
		"--yes",
		"--no-rebuild",
	];
	fixture.ok(&connect);
	let home = fs::read_to_string(fixture.path("config/home.nix")).unwrap();
	assert!(
		home.contains("$HOME/.local/state/nix/profiles/noxios-applications/bin"),
		"{home}"
	);
	// Doing it again adds nothing.
	fixture.ok(&connect);
	assert_eq!(
		fs::read_to_string(fixture.path("config/home.nix")).unwrap(),
		home
	);
}
