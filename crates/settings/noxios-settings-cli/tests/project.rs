//! The packages of a project through the real executable and the real `noxi`:
//! the list in its `devenv.nix` is edited, and only that.

mod support;

use std::fs;

use support::Fixture;

const DIR: &str = "work/app";
const FILE: &str = "work/app/devenv.nix";

const TEXT: &str = "{ pkgs, own, ... }:\n{\n\timports = [ ../shared.nix ./nix/more.nix ];\n\n\t# What we use.\n\tpackages = [\n\t\tpkgs.finder # searching\n\t];\n\tscripts.show.exec = builtins.readFile (own + \"/text\");\n}\n";

/// A project that imports a file above it, one below it, and an input with a
/// relative path.
fn project(yaml: &str) -> Fixture {
	let fixture = Fixture::new();
	fixture.write(
		"work/shared.nix",
		"{ pkgs, ... }: { packages = [ pkgs.viewer ]; }\n",
	);
	fixture.write(
		"work/app/nix/more.nix",
		"{ pkgs, ... }: { packages = [ pkgs.orphan ]; }\n",
	);
	fixture.write("work/app/source/text", "shown\n");
	fixture.write("work/app/deep/er/file", "");
	fixture.project(
		DIR,
		TEXT,
		&format!("  own: {{ url: \"path:./source\", flake: false }}\n{yaml}"),
	);
	fixture
}

fn read(fixture: &Fixture, path: &str) -> String {
	fs::read_to_string(fixture.path(path)).expect(path)
}

#[test]
fn a_package_is_added_to_the_project_and_removed_again() {
	let mut fixture = project("");
	let lock = read(&fixture, "work/app/devenv.lock");
	let at = fixture.path(DIR).display().to_string();
	let added = TEXT.replace(
		"# searching\n",
		"# searching\n\t\tpkgs.haskellPackages.\"3d-view\"\n",
	);

	let plan = fixture.json(&[
		"apps",
		"--project",
		&at,
		"add",
		"haskellPackages.3d-view",
		"--dry-run",
		"--json",
	]);
	assert_eq!(plan["changed"], true, "{plan}");
	assert_eq!(read(&fixture, FILE), TEXT);
	// Without a terminal and without --yes there is nobody to confirm.
	let said = fixture.fails(&["apps", "--project", &at, "add", "viewer"]);
	assert!(said.contains("--yes"), "{said}");
	assert_eq!(read(&fixture, FILE), TEXT);

	// From a directory below, without naming the project.
	fixture.current_dir = Some("work/app/deep/er".into());
	fixture.ok(&[
		"apps",
		"--project",
		"add",
		"haskellPackages.3d-view",
		"--yes",
	]);
	assert_eq!(read(&fixture, FILE), added);
	let status = fixture.json(&["apps", "--project", "list", "--json"]);
	assert_eq!(status["root"], at, "{status}");
	assert_eq!(status["problems"], serde_json::json!([]), "{status}");
	assert_eq!(
		status["listed"],
		serde_json::json!([
			{ "attr": "finder", "line": 7 },
			{ "attr": "haskellPackages.3d-view", "line": 8 },
		]),
		"{status}"
	);
	assert_eq!(
		status["environment"]["packages"],
		serde_json::json!(["finder-1.0", "3d-view-1.0", "viewer-1.0", "orphan-1.0"]),
		"{status}"
	);
	let said = fixture.ok(&["apps", "--project", "list"]);
	assert!(
		said.contains(&format!("Applications of the project {at}")),
		"{said}"
	);

	let said = fixture.ok(&["why", "3d-view"]);
	assert!(said.contains("packages of the project"), "{said}");
	assert!(said.contains(&format!("{at}/devenv.nix:8")), "{said}");
	let removal = format!("apps --project {at} remove haskellPackages.3d-view");
	assert!(said.contains(&removal), "{said}");
	fixture.current_dir = None;
	fixture.ok(&[&removal.split(' ').collect::<Vec<_>>()[..], &["--yes"]].concat());
	assert_eq!(read(&fixture, FILE), TEXT);

	// Nothing else was touched: no lock, no profile, no generation.
	assert_eq!(read(&fixture, "work/app/devenv.lock"), lock);
	assert!(!fixture.path("home/.local/state/nix").exists());
	assert!(
		!fixture
			.path("home/.config/noxios-settings/applications.nix")
			.exists()
	);
	assert!(!fixture.commands().contains("nix-env"));
}

#[test]
fn what_cannot_be_edited_safely_is_refused() {
	let fixture = project("");
	let at = fixture.path(DIR).display().to_string();
	let add = |package: &str| fixture.fails(&["apps", "--project", &at, "add", package, "--yes"]);
	for (package, reason) in [
		("missing", "no such attribute"),
		("gone", "nixpkgs names finder instead"),
		("elsewhere", fixture.system()),
		("wrecked", "allow_broken: true"),
		("closed", "allow_unfree: true"),
		(
			"leaky",
			"leaky-1.0 under nixpkgs.permitted_insecure_packages",
		),
	] {
		let said = add(package);
		assert!(said.contains(reason), "{package}: {said}");
	}
	let said = fixture.fails(&["apps", "--project", &at, "remove", "viewer", "--yes"]);
	assert!(said.contains("not in the packages list"), "{said}");
	assert_eq!(read(&fixture, FILE), TEXT);

	for (text, reason) in [
		(
			TEXT.replace("\t];\n\tscripts", "\t] ++ [ ];\n\tscripts"),
			"not written as a plain list",
		),
		// The edited file is evaluated before it is saved.
		(
			TEXT.replace("./nix/more.nix", "./nix/absent.nix"),
			"could not be evaluated as it is now",
		),
		(TEXT.replace('\n', "\r\n"), "line endings"),
	] {
		fixture.write(FILE, &text);
		let said = add("resolver");
		assert!(said.contains(reason), "{reason}: {said}");
		assert_eq!(read(&fixture, FILE), text);
	}
	fixture.write(FILE, TEXT);

	// Another module has the last word, so the list has no effect.
	fixture.write(
		"work/app/devenv.local.nix",
		"{ pkgs, lib, ... }: { packages = lib.mkForce [ pkgs.finder ]; }\n",
	);
	let said = add("resolver");
	assert!(said.contains("gains nothing and loses nothing"), "{said}");
	assert_eq!(read(&fixture, FILE), TEXT);
	fs::remove_file(fixture.path("work/app/devenv.local.nix")).unwrap();

	fs::rename(fixture.path(FILE), fixture.path("work/real.nix")).unwrap();
	fixture.link("../real.nix", FILE);
	let said = add("resolver");
	assert!(said.contains("is a link to ../real.nix"), "{said}");
	fs::remove_file(fixture.path(FILE)).unwrap();
	fs::rename(fixture.path("work/real.nix"), fixture.path(FILE)).unwrap();

	fs::remove_file(fixture.path("work/app/devenv.lock")).unwrap();
	let said = add("resolver");
	assert!(said.contains("noxi env lock"), "{said}");
	assert!(!fixture.path("work/app/devenv.lock").exists());
	assert_eq!(read(&fixture, FILE), TEXT);

	// The scopes and commands that a project does not have.
	for (args, reason) in [
		(&["--machine", "list"][..], "pass one of them"),
		(&["update"], "noxi env update nixpkgs"),
		(&["rollback", "--yes"], "version control"),
		(&["connect"], "noxi develop"),
		(&["add", "finder", "--allow-unfree"], "devenv.yaml"),
	] {
		let said = fixture.fails(&[&["apps", "--project", &at], args].concat());
		assert!(said.contains(reason), "{args:?}: {said}");
	}
	let config = fixture.path("config").display().to_string();
	let said = fixture.fails(&["apps", "--project", &config, "list"]);
	assert!(said.contains("in no project"), "{said}");
}

#[test]
fn a_project_that_allows_a_package_gets_it() {
	let fixture =
		project("allow_unfree: true\nnixpkgs:\n  permitted_insecure_packages: [ \"leaky-1.0\" ]\n");
	let at = fixture.path(DIR).display().to_string();
	fixture.ok(&["apps", "--project", &at, "add", "closed", "leaky", "--yes"]);
	assert!(read(&fixture, FILE).contains("\t\tpkgs.closed\n\t\tpkgs.leaky\n"));
}

#[test]
fn a_project_allows_only_what_noxi_reads_in_its_yaml() {
	for (yaml, allowed) in [
		("nixpkgs: { allow_unfree: true }\n", true),
		(
			"allow_unfree: true\nnixpkgs: { allow_unfree: false }\n",
			false,
		),
		(
			"nixpkgs:\n  per_platform:\n    aarch64-linux:\n      allow_unfree: true\n",
			false,
		),
		(
			"nixpkgs:\n  permitted_unfree_packages:\n    - closed\n",
			false,
		),
	] {
		let fixture = project(yaml);
		let at = fixture.path(DIR).display().to_string();
		let add = ["apps", "--project", &at, "add", "closed", "--yes"];
		if allowed {
			fixture.ok(&add);
			assert!(read(&fixture, FILE).contains("pkgs.closed"), "{yaml}");
		} else {
			let said = fixture.fails(&add);
			assert!(
				said.contains("nixpkgs.allow_unfree: true"),
				"{yaml}: {said}"
			);
			assert_eq!(read(&fixture, FILE), TEXT, "{yaml}");
		}
	}
}

#[test]
fn a_package_that_the_list_does_not_name_plainly_is_found_or_said_to_be_unread() {
	let mut fixture = project("");
	let at = fixture.path(DIR).display().to_string();
	fixture.current_dir = Some(DIR.into());
	// From another module of the project.
	let said = fixture.ok(&["why", "orphan"]);
	assert!(
		said.contains("orphan-1.0: environment of the project"),
		"{said}"
	);

	// As an expression, and in a list that is computed.
	fixture.write("work/app/nix/more.nix", "{ }\n");
	let plain = "\t\tpkgs.finder # searching\n";
	let expression = TEXT.replace(plain, "\t\tpkgs.finder\n\t\t(pkgs.orphan // { })\n");
	let computed = TEXT
		.replace(plain, "\t\tpkgs.orphan\n")
		.replace("\t];\n\tscripts", "\t] ++ [ pkgs.resolver ];\n\tscripts");
	for text in [&expression, &computed] {
		fixture.write(FILE, text);
		let said = fixture.ok(&["why", "orphan"]);
		assert!(
			said.contains("orphan-1.0: environment of the project"),
			"{said}"
		);
	}
	let said = fixture.ok(&["apps", "--project", "list"]);
	assert!(said.contains("not known"), "{said}");
	fixture.write(FILE, &expression);
	let said = fixture.ok(&["apps", "--project", "list"]);
	assert!(
		said.contains("1 entry that Settings does not read, at line 8: (pkgs.orphan // { })"),
		"{said}"
	);
	let status = fixture.json(&["apps", "--project", "list", "--json"]);
	assert_eq!(status["unread"][0]["line"], 8, "{status}");
	let said = fixture.fails(&["apps", "--project", "remove", "orphan", "--yes"]);
	assert!(said.contains("at line 8: (pkgs.orphan // { })"), "{said}");

	// What cannot be looked up is not said to be absent.
	fs::remove_file(fixture.path("engine/noxi")).unwrap();
	let said = fixture.fails(&["why", "orphan"]);
	assert!(said.contains("could not be read"), "{said}");
	assert!(
		said.contains(&format!("{at}/devenv.nix has 1 entry")),
		"{said}"
	);
}

#[test]
fn a_project_that_changes_during_the_check_is_not_overwritten() {
	let fixture = project("");
	let at = fixture.path(DIR).display().to_string();
	let edited = TEXT.replace("What we use", "What I use");
	fixture.write("edited.nix", &edited);
	// Somebody saves the file while the copy is evaluated.
	let real = fs::read_link(fixture.path("engine/noxi")).unwrap();
	fs::remove_file(fixture.path("engine/noxi")).unwrap();
	fixture.link(fs::canonicalize(support::busybox()).unwrap(), "bin/cp");
	fixture.script(
		"engine/noxi",
		&format!(
			"{} {} {}\nexec {} \"$@\"\n",
			fixture.path("bin/cp").display(),
			fixture.path("edited.nix").display(),
			fixture.path(FILE).display(),
			real.display()
		),
	);
	let said = fixture.fails(&["apps", "--project", &at, "add", "resolver", "--yes"]);
	assert!(
		said.contains("changed while the change was being checked"),
		"{said}"
	);
	assert_eq!(read(&fixture, FILE), edited);

	// Without noxi there is nothing to check a change with.
	fs::remove_file(fixture.path("engine/noxi")).unwrap();
	let said = fixture.fails(&["apps", "--project", &at, "add", "resolver", "--yes"]);
	assert!(said.contains("only noxi evaluates a project"), "{said}");
	assert_eq!(read(&fixture, FILE), edited);
	let status = fixture.json(&["apps", "--project", &at, "list", "--json"]);
	assert_eq!(status["listed"][0]["attr"], "finder", "{status}");
	assert!(status["environment"].is_null(), "{status}");
}

#[test]
fn a_name_beside_an_expression_is_listed_removed_and_not_added_twice() {
	let fixture = project("");
	let at = fixture.path(DIR).display().to_string();
	let line = "\t\t(pkgs.finder // { }) pkgs.viewer (pkgs.resolver)\n";
	let text = TEXT.replace("\t\tpkgs.finder # searching\n", line);
	assert_ne!(text, TEXT);
	fixture.write(FILE, &text);
	let status = fixture.json(&["apps", "--project", &at, "list", "--json"]);
	let listed: Vec<&str> = status["listed"]
		.as_array()
		.unwrap()
		.iter()
		.map(|listed| listed["attr"].as_str().unwrap())
		.collect();
	assert!(
		listed.contains(&"viewer") && listed.contains(&"resolver"),
		"{status}"
	);
	let output = fixture.run(&["apps", "--project", &at, "add", "viewer", "--yes"]);
	let said = String::from_utf8_lossy(&output.stderr);
	assert!(output.status.success(), "{said}");
	assert!(said.contains("viewer is already in the list"), "{said}");
	assert_eq!(read(&fixture, FILE), text);
	fixture.ok(&["apps", "--project", &at, "remove", "viewer", "--yes"]);
	assert_eq!(read(&fixture, FILE), text.replace(" pkgs.viewer", ""));
}
