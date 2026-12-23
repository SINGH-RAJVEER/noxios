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
	let said = fixture.fails(&["apps", "remove", "finder", "--yes"]);
	assert!(
		said.contains("which has closed 1.0, finder 1.0, leaky 1.0"),
		"{said}"
	);
	assert_eq!(
		fs::read_to_string(fixture.path(DECLARATION)).unwrap(),
		"{ }\n"
	);
}

#[test]
fn following_the_refusal_of_an_edited_declaration_keeps_every_application() {
	let fixture = Fixture::new();
	let declaration = fixture.path(DECLARATION);
	fixture.ok(&["apps", "add", "finder", "--yes"]);
	let generated = fs::read_to_string(&declaration).unwrap();
	// A formatter is welcome to it.
	fs::write(&declaration, generated.replace('\t', "  ")).unwrap();
	fixture.ok(&["apps", "add", "viewer", "--yes"]);
	fixture.ok(&["apps", "rollback", "1", "--keep-declaration", "--yes"]);

	let generated = fs::read_to_string(&declaration).unwrap();
	let edited = format!("{generated}# mine\n");
	fs::write(&declaration, &edited).unwrap();
	let add = ["apps", "add", "resolver", "--yes"];
	let said = fixture.fails(&add);
	assert!(said.contains("It has:\n  # mine\n"), "{said}");
	assert!(
		said.contains(
			"active generation, which has finder 1.0. It differs from the file in viewer."
		),
		"{said}"
	);
	assert_eq!(fs::read_to_string(&declaration).unwrap(), edited);

	fs::rename(&declaration, fixture.path("mine.nix")).unwrap();
	let status = fixture.json(&["apps", "list", "--json"]);
	assert_eq!(status["missing"], true, "{status}");
	assert!(status["applications"]["finder"].is_object(), "{status}");
	let plan = fixture.ok(&["apps", "add", "resolver", "--dry-run"]);
	assert!(
		plan.contains("starts from the active generation: finder 1.0"),
		"{plan}"
	);
	fixture.ok(&add);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.0");

	// Other applications that a change brings back or drops are named.
	fs::write(&declaration, &generated).unwrap();
	let plan = fixture.ok(&["apps", "remove", "finder", "--dry-run"]);
	for line in [
		"remove finder 1.0\n",
		"add viewer 1.0, because",
		"remove resolver 1.0, because",
	] {
		assert!(plan.contains(line), "{plan}");
	}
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
fn machine_applications_are_shared_and_only_their_profile_needs_an_administrator() {
	const SHARED: &str = "root/nix/var/nix/profiles/noxios-applications";
	let mut fixture = Fixture::new();
	fixture.script(
		"bin/sudo",
		&format!(
			"if [ -e {dir}/deny-sudo ]; then echo 'sudo: a password is required' >&2; exit 1; fi\nif [ -s {dir}/race ]; then read other < {dir}/race; : > {dir}/race; \"$1\" \"$2\" \"$3\" --set \"$other\"; fi\nprintf '%s\\n' \"$*\" >> {dir}/sudo.log\nexec \"$@\"\n",
			dir = fixture.path("").display()
		),
	);
	let sudo = fixture.path("bin/sudo").display().to_string();
	fixture.set("NOXIOS_SETTINGS_SUDO", sudo);
	fixture.ok(&["apps", "add", "viewer", "--yes"]);
	fixture.link("system-7-link", "root/nix/var/nix/profiles/system");

	let plan = fixture.ok(&["apps", "--machine", "add", "finder", "--dry-run"]);
	assert!(plan.contains("every user of this machine"), "{plan}");
	fixture.ok(&["apps", "--machine", "add", "finder", "--build-only"]);
	assert!(!fixture.path("sudo.log").exists());
	fixture.write("deny-sudo", "");
	let said = fixture.fails(&["apps", "--machine", "add", "finder", "--yes"]);
	assert!(said.contains("nothing was changed"), "{said}");
	assert!(said.contains("a password is required"), "{said}");
	assert!(!fixture.path(SHARED).exists());
	fs::remove_file(fixture.path("deny-sudo")).unwrap();

	let applied = fixture.json(&["apps", "--machine", "add", "finder", "--yes", "--json"]);
	assert_eq!(applied["owner"], "machine", "{applied}");
	assert_eq!(applied["generation"], 1, "{applied}");
	assert_eq!(applied["systemUnchanged"], true, "{applied}");
	let run = |executable: &str| {
		let output = Command::new(fixture.path(SHARED).join("bin").join(executable))
			.output()
			.expect("shared application");
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	};
	assert_eq!(run("finder"), "finder 1.0");
	let said = fixture.ok(&["why", "finder"]);
	assert!(
		said.contains("noxi settings apps --machine remove finder"),
		"{said}"
	);
	// The scopes do not know each other's applications.
	let own = fixture.json(&["apps", "list", "--json"]);
	assert!(own["applications"]["finder"].is_null(), "{own}");
	fixture.fails(&["apps", "--machine", "remove", "viewer", "--yes"]);

	// Another administrator works on the same applications.
	let mut other = fixture;
	for (name, dir) in [
		("HOME", "other"),
		("XDG_CACHE_HOME", "other/.cache"),
		("XDG_CONFIG_HOME", "other/.config"),
		("XDG_STATE_HOME", "other/.local/state"),
	] {
		let dir = other.path(dir).display().to_string();
		other.set(name, dir);
	}
	other.package_set("newer", "2.0");
	other.lock("newer");
	other.ok(&["apps", "--machine", "add", "viewer", "--yes"]);
	other.ok(&["apps", "--machine", "update", "--yes"]);
	let run = |executable: &str| {
		let output = Command::new(other.path(SHARED).join("bin").join(executable))
			.output()
			.expect("shared application");
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	};
	assert_eq!(
		(run("finder"), run("viewer")),
		("finder 2.0".into(), "viewer 2.0".into())
	);
	other.ok(&["apps", "--machine", "rollback", "--yes"]);
	assert_eq!(
		(run("finder"), run("viewer")),
		("finder 1.0".into(), "viewer 1.0".into())
	);
	assert_eq!(output_of(&other, "viewer"), "viewer 1.0");

	let store = other.nix(&["eval", "--impure", "--raw", "--expr", "builtins.storeDir"]);
	assert_eq!(PathBuf::from(store), other.path("store"));
	other.nix(&["store", "gc"]);
	other.ok(&["apps", "--machine", "rollback", "3", "--yes"]);
	assert_eq!(run("finder"), "finder 2.0");
	other.ok(&["apps", "--machine", "remove", "viewer", "--yes"]);
	assert!(!other.path(SHARED).join("bin/viewer").exists());

	// Somebody else switches while sudo asks for the password.
	let theirs = other.json(&[
		"apps",
		"--machine",
		"add",
		"resolver",
		"--build-only",
		"--json",
	]);
	other.write(
		"race",
		&format!("{}\n", theirs["environment"].as_str().unwrap()),
	);
	let said = other.ok(&["apps", "--machine", "add", "viewer", "--yes"]);
	assert!(
		said.contains(
			"Generation 5 is theirs, and it has resolver 2.0, which generation 6 does not"
		),
		"{said}"
	);
	assert!(
		said.contains("`noxi settings apps --machine rollback 5`"),
		"{said}"
	);

	let profile = other.path(SHARED).display().to_string();
	let allowed = format!(
		"{}/nix-env --profile {profile} --",
		other.path("engine").display()
	);
	let log = fs::read_to_string(other.path("sudo.log")).unwrap();
	assert_eq!(log.lines().count(), 7, "{log}");
	for line in log.lines() {
		let rest = line.strip_prefix(&allowed).unwrap_or_default();
		assert!(
			rest.starts_with("set ") || rest.starts_with("switch-generation "),
			"{line}"
		);
	}

	other.ok(&[
		"--target",
		"nixos",
		"apps",
		"--machine",
		"connect",
		"--yes",
		"--no-rebuild",
	]);
	let system = fs::read_to_string(other.path("config/configuration.nix")).unwrap();
	assert!(system.contains(&profile), "{system}");
}

#[test]
fn applications_and_their_generations_survive_garbage_collection() {
	let fixture = Fixture::new();
	fixture.ok(&["apps", "add", "finder", "--yes"]);
	fixture.package_set("newer", "2.0");
	fixture.lock("newer");
	fixture.ok(&["apps", "update", "--yes"]);
	fixture.write("garbage", "no root holds this\n");
	let garbage = fixture.nix(&[
		"store",
		"add-path",
		&fixture.path("garbage").display().to_string(),
	]);
	assert!(fs::exists(&garbage).unwrap());

	// Only ever this fixture's own store.
	let store = fixture.nix(&["eval", "--impure", "--raw", "--expr", "builtins.storeDir"]);
	assert_eq!(PathBuf::from(&store), fixture.path("store"));
	assert!(garbage.starts_with(&store), "{garbage}");
	fixture.nix(&["store", "gc"]);

	assert!(!fs::exists(&garbage).unwrap());
	assert_eq!(output_of(&fixture, "finder"), "finder 2.0");
	fixture.ok(&["apps", "rollback", "1", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.0");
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
