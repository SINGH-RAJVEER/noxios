//! User applications through the real executable: a private store, real
//! builds, and a profile in a temporary home.

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use support::{Fixture, MACHINE_PROFILE};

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
	let mut fixture = Fixture::new();
	fixture.machine_applications();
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
	assert!(!fixture.path(MACHINE_PROFILE).exists());
	fs::remove_file(fixture.path("deny-sudo")).unwrap();

	let applied = fixture.json(&["apps", "--machine", "add", "finder", "--yes", "--json"]);
	assert_eq!(applied["owner"], "machine", "{applied}");
	assert_eq!(applied["generation"], 1, "{applied}");
	assert_eq!(applied["systemUnchanged"], true, "{applied}");
	let run = |executable: &str| {
		let output = Command::new(fixture.path(MACHINE_PROFILE).join("bin").join(executable))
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
		let output = Command::new(other.path(MACHINE_PROFILE).join("bin").join(executable))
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

	other.collect_garbage();
	other.ok(&["apps", "--machine", "rollback", "3", "--yes"]);
	assert_eq!(run("finder"), "finder 2.0");
	other.ok(&["apps", "--machine", "remove", "viewer", "--yes"]);
	assert!(!other.path(MACHINE_PROFILE).join("bin/viewer").exists());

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
		&format!("--set {}\n", theirs["environment"].as_str().unwrap()),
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

	let profile = other.path(MACHINE_PROFILE).display().to_string();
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

	fixture.collect_garbage();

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

#[test]
fn why_tells_applications_with_the_same_package_name_apart() {
	let mut fixture = Fixture::new();
	fixture.machine_applications();
	for scope in [&["apps"][..], &["apps", "--machine"]] {
		let command = scope.join(" ");
		let changed = [scope, &["add", "dnsutils", "finder", "finder_2", "--yes"]].concat();
		fixture.ok(&changed);
		// By attribute, by package name, and by command.
		for name in ["dnsutils", "bind", "dig"] {
			let said = fixture.ok(&["why", name]);
			assert!(
				said.contains(&format!("{command} remove dnsutils\n")),
				"{name}: {said}"
			);
		}
		let said = fixture.ok(&["why", "finder2"]);
		assert!(
			said.contains(&format!("{command} remove finder_2\n")),
			"{said}"
		);
		assert!(said.contains("finder-1.0 (finder_2) "), "{said}");
		// The same for the package that shares the name, and only for it.
		let answer = fixture.json(&["why", "--json", "finder2"]);
		for provider in answer["providers"].as_array().unwrap() {
			let package = provider["package"].as_str().unwrap();
			let expected = if std::path::Path::new(package).join("bin/finder2").exists() {
				"finder_2"
			} else {
				"finder"
			};
			assert_eq!(
				provider["elements"],
				serde_json::json!([expected]),
				"{answer}"
			);
		}
		fixture.ok(&[scope, &["remove", "finder_2", "--yes"]].concat());
		let status = fixture.json(&[scope, &["list", "--json"]].concat());
		assert!(status["applications"]["finder"].is_object(), "{status}");
	}

	// With the command on PATH both packages called finder-1.0 are listed, and
	// the one that supplies it is named.
	fixture.ok(&["apps", "add", "finder_2", "--yes"]);
	let programs = "home/.local/state/nix/profiles/noxios-applications/bin";
	let path = [fixture.path("bin"), fixture.path(programs)].map(|dir| dir.display().to_string());
	fixture.set("PATH", path.join(":"));
	let said = fixture.ok(&["why", "finder2"]);
	let user = "user applications: finder-1.0 (";
	let listed: Vec<&str> = said.lines().filter(|line| line.contains(user)).collect();
	assert_eq!(listed.len(), 2, "{said}");
	for line in listed {
		assert_eq!(
			line.contains("(finder_2)"),
			line.ends_with(", which has the command finder2"),
			"{said}"
		);
	}
}

#[test]
fn applications_can_be_changed_after_their_nixpkgs_moved_and_garbage_was_collected() {
	// Once as a channel, which is in the store, once as a Git checkout.
	for checkout in [false, true] {
		let mut fixture = Fixture::new();
		fixture.machine_applications();
		for file in ["config/flake.nix", "config/flake.lock"] {
			fs::remove_file(fixture.path(file)).unwrap();
		}
		let channel = |fixture: &mut Fixture, name: &str, version: &str| {
			fixture.package_set(name, version);
			let mut path = fixture.path(name).display().to_string();
			if checkout {
				fixture.write(&format!("{name}/.git/HEAD"), "ref: refs/heads/one\n");
			} else {
				path = fixture.nix(&["store", "add-path", &path]);
			}
			fixture.set("NIX_PATH", format!("nixpkgs={path}"));
			path
		};
		let old = channel(&mut fixture, "nixos-1", "1.0");
		let scopes = [&["apps"][..], &["apps", "--machine"]];
		for scope in scopes {
			fixture.ok(&[scope, &["add", "finder", "viewer", "orphan", "--yes"]].concat());
		}
		channel(&mut fixture, "nixos-2", "2.0");
		fixture.collect_garbage();
		if checkout {
			fs::remove_dir_all(old).unwrap();
		}
		for scope in scopes {
			fixture.ok(&[scope, &["remove", "viewer", "--yes"]].concat());
			fixture.ok(&[scope, &["add", "resolver", "--yes"]].concat());
			fixture.ok(&[scope, &["update", "finder", "--yes"]].concat());
			let status = fixture.json(&[scope, &["list", "--json"]].concat());
			let version = |attr: &str| status["applications"][attr]["version"].clone();
			assert_eq!(version("finder"), "2.0", "{status}");
			assert_eq!(version("resolver"), "1.0", "{status}");
			assert_eq!(version("orphan"), "1.0", "{status}");
		}
	}
}

#[test]
fn applications_from_a_directory_that_was_edited_keep_the_packages_they_had() {
	let fixture = Fixture::new();
	fixture.ok(&["apps", "add", "finder", "viewer", "--yes"]);
	// The same directory, so the hash in the lock is wrong too.
	fixture.package_set("nixpkgs", "1.5");
	fixture.ok(&["apps", "remove", "viewer", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.0");

	// Gone in spite of everything: the way out is named, and works.
	let declared = fs::read_to_string(fixture.path(DECLARATION)).unwrap();
	let kept = declared
		.split('"')
		.find(|text| text.starts_with(&fixture.path("store").display().to_string()))
		.expect("the nixpkgs in the store")
		.to_owned();
	let removed = Command::new("chmod")
		.args(["-R", "u+w", &kept])
		.status()
		.expect("chmod");
	assert!(removed.success());
	fs::remove_dir_all(&kept).unwrap();
	fixture.lock("nixpkgs");
	let active = generation(&fixture);
	let said = fixture.fails(&["apps", "add", "orphan", "--yes"]);
	assert!(said.contains("`noxi settings apps update` moves"), "{said}");
	assert_eq!(generation(&fixture), active);
	assert_eq!(
		fs::read_to_string(fixture.path(DECLARATION)).unwrap(),
		declared
	);
	fixture.ok(&["apps", "update", "--yes"]);
	assert_eq!(output_of(&fixture, "finder"), "finder 1.5");
	fixture.ok(&["apps", "add", "orphan", "--yes"]);
}

#[test]
fn a_switch_that_happened_counts_although_its_command_failed() {
	let mut fixture = Fixture::new();
	fixture.machine_applications();
	for scope in [&["apps"][..], &["apps", "--machine"]] {
		fixture.ok(&[scope, &["add", "finder", "--yes"]].concat());
		fixture.write("late-nix-env", "");
		for change in [&["add", "viewer", "--yes"][..], &["rollback", "--yes"]] {
			let said = fixture.ok(&[scope, change].concat());
			assert!(!said.contains("nothing was changed"), "{said}");
			assert!(said.contains("failed at the end"), "{said}");
			let status = fixture.json(&[scope, &["list", "--json"]].concat());
			assert_eq!(status["inSync"], true, "{status}");
			assert_eq!(
				status["applications"]["viewer"].is_object(),
				change[0] == "add",
				"{status}"
			);
		}
		fs::remove_file(fixture.path("late-nix-env")).unwrap();
	}
}

#[test]
fn a_generation_that_was_replaced_under_its_number_is_noticed() {
	let mut fixture = Fixture::new();
	fixture.machine_applications();
	fixture.ok(&["apps", "--machine", "add", "finder", "--yes"]);
	fixture.ok(&["apps", "--machine", "add", "viewer", "--yes"]);
	let theirs = fixture.json(&[
		"apps",
		"--machine",
		"add",
		"resolver",
		"--build-only",
		"--json",
	]);
	// Another administrator makes a new generation 2 meanwhile.
	fixture.write(
		"race",
		&format!(
			"--switch-generation 1\n--delete-generations 2\n--set {}\n",
			theirs["environment"].as_str().unwrap()
		),
	);
	let said = fixture.ok(&["apps", "--machine", "add", "orphan", "--yes"]);
	assert!(
		said.contains("Generation 2 is theirs, and it has resolver 1.0"),
		"{said}"
	);
}

#[test]
fn an_application_that_somebody_adds_while_a_change_is_planned_stays() {
	let mut fixture = Fixture::new();
	fixture.machine_applications();
	fixture.ok(&["apps", "--machine", "add", "finder", "--yes"]);
	// The other administrator is done before the dry run of this change is.
	let real = fixture.path("engine/nix-real");
	fs::rename(fixture.path("engine/nix"), &real).unwrap();
	let dir = fixture.path("").display().to_string();
	fs::create_dir(fixture.path("other")).unwrap();
	fixture.script(
		"engine/nix",
		&format!(
			"case \" $* \" in *\" --dry-run \"*) if [ -e {dir}theirs ]; then {busybox} rm {dir}theirs; HOME={dir}other XDG_CACHE_HOME={dir}other/cache XDG_CONFIG_HOME={dir}other/config XDG_STATE_HOME={dir}other/state '{settings}' apps --machine add file --yes > {dir}said 2>&1 || exit 1; fi ;; esac\nexec {real} \"$@\"\n",
			busybox = support::busybox().display(),
			settings = env!("CARGO_BIN_EXE_noxios-settings"),
			real = real.display(),
		),
	);
	fixture.write("theirs", "");
	let said = fixture.fails(&["apps", "--machine", "add", "viewer", "--yes"]);
	assert!(!fixture.path("theirs").exists(), "{said}");
	assert!(said.contains("plan it again"), "{said}");
	let status = fixture.json(&["apps", "--machine", "list", "--json"]);
	let names: Vec<&String> = status["applications"].as_object().unwrap().keys().collect();
	assert_eq!(names, ["file", "finder"], "{status}");
	// Planned again, it keeps both.
	fixture.ok(&["apps", "--machine", "add", "viewer", "--yes"]);
	let status = fixture.json(&["apps", "--machine", "list", "--json"]);
	let names: Vec<&String> = status["applications"].as_object().unwrap().keys().collect();
	assert_eq!(names, ["file", "finder", "viewer"], "{status}");
}
