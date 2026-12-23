//! Package questions through the real executable, against a fixture package
//! set in a private store.

mod support;

use std::collections::BTreeMap;
use std::process::Command;

use support::{Fixture, OLD_REVISION, serve};

#[test]
fn search_answers_from_the_lock_and_never_from_a_channel() {
	let fixture = Fixture::new();
	let rows = fixture.json(&["search", "--json", "finder"]);
	let finder = rows
		.as_array()
		.expect("rows")
		.iter()
		.find(|row| row["attr"] == "finder")
		.expect("finder");
	assert_eq!(finder["version"], "1.0");
	assert_eq!(finder["system"], fixture.system());
	assert_eq!(finder["source"]["kind"], "locked");

	// Installing from a channel would build the lock's version, not the
	// channel's, so it is refused with the reason.
	fixture.package_set("newer", "2.0");
	let channel = format!("path:{}", fixture.path("newer").display());
	let home = std::fs::read_to_string(fixture.path("config/home.nix")).unwrap();
	let said = fixture.fails(&[
		"--channel",
		&channel,
		"--target",
		"home-manager",
		"install",
		"finder",
		"--yes",
		"--no-rebuild",
	]);
	assert!(said.contains("Not installed"), "{said}");
	for part in [
		"pkgs.finder from the nixpkgs in its lock",
		"Installing it would build 1.0 from nixpkgs",
		", not 2.0",
		"`noxi settings --target home-manager install finder`",
	] {
		assert!(said.contains(part), "{part}: {said}");
	}
	assert_eq!(
		std::fs::read_to_string(fixture.path("config/home.nix")).unwrap(),
		home
	);

	let install = |package: &'static str| {
		[
			"--channel",
			&channel,
			"--target",
			"nixos",
			"install",
			package,
			"--dry-run",
		]
	};
	// A package the lock does not have would break the next rebuild.
	let set = std::fs::read_to_string(fixture.path("newer/default.nix")).unwrap();
	fixture.write(
		"newer/default.nix",
		&set.replace(
			"viewer = tool",
			"novel = tool { pname = \"novel\"; };\n\t\tviewer = tool",
		),
	);
	let said = fixture.fails(&install("novel"));
	assert!(said.contains("is no novel"), "{said}");
	assert!(!said.contains("would build"), "{said}");
	// A channel at the same packages as the lock is no reason to refuse.
	let same = format!("path:{}", fixture.path("nixpkgs").display());
	let mut from_same = install("finder");
	from_same[1] = &same;
	let said = fixture.ok(&from_same);
	assert!(!said.contains("Not installed"), "{said}");

	// The cached catalog belongs to the old lock, so it must not answer.
	fixture.lock("newer");
	let rows = fixture.json(&["search", "--json", "finder"]);
	assert_eq!(rows[0]["version"], "2.0");

	std::fs::remove_file(fixture.path("config/flake.lock")).unwrap();
	let said = fixture.fails(&["search", "finder"]);
	assert!(said.contains("no locked nixpkgs"), "{said}");
	assert!(
		!fixture.commands().contains("github:"),
		"{}",
		fixture.commands()
	);
}

#[test]
fn a_configuration_without_a_flake_answers_from_its_nixpkgs_search_path() {
	let mut fixture = Fixture::new();
	for file in ["config/flake.nix", "config/flake.lock"] {
		std::fs::remove_file(fixture.path(file)).unwrap();
	}
	let said = fixture.fails(&["search", "finder"]);
	assert!(said.contains("<nixpkgs> is not set"), "{said}");

	fixture.package_set("channel", "3.0");
	fixture.write("channel/.git-revision", OLD_REVISION);
	fixture.set(
		"NIX_PATH",
		format!("nixpkgs={}", fixture.path("channel").display()),
	);
	let rows = fixture.json(&["search", "--json", "finder"]);
	assert_eq!(rows[0]["version"], "3.0", "{rows}");
	assert_eq!(rows[0]["source"]["kind"], "searchPath", "{rows}");
	let output = fixture.run(&["search", "finder"]);
	let said = String::from_utf8_lossy(&output.stderr);
	assert!(
		said.contains(&format!("nixpkgs {} from <nixpkgs> (", &OLD_REVISION[..12])),
		"{said}"
	);
	// What it shows is what `pkgs.finder` builds there, so it installs.
	let said = fixture.ok(&["--target", "nixos", "install", "finder", "--dry-run"]);
	assert!(!said.contains("Not installed"), "{said}");

	// A patched channel keeps its `.git-revision`, and is another one.
	fixture.package_set("channel", "3.1");
	let rows = fixture.json(&["search", "--json", "finder"]);
	assert_eq!(rows[0]["version"], "3.1", "{rows}");
	let found = fixture.json(&["versions", "--json", "finder"]);
	assert_eq!(found["candidates"].as_array().unwrap().len(), 1, "{found}");
	let said = fixture.ok(&["versions", "finder"]);
	assert!(said.contains("finder in <nixpkgs>"), "{said}");
	fixture.package_set("newer", "4.0");
	let said = fixture.fails(&[
		"--channel",
		&format!("path:{}", fixture.path("newer").display()),
		"install",
		"finder",
		"--dry-run",
	]);
	assert!(
		said.contains("pkgs.finder from <nixpkgs>") && said.contains("would build 3.1"),
		"{said}"
	);

	// Git's own files are no part of the packages.
	fixture.write("channel/.git/HEAD", "ref: refs/heads/one\n");
	fixture.ok(&["search", "nothing-like-this"]);
	let evaluations = || fixture.commands().matches("allowAliases").count();
	let before = evaluations();
	fixture.write("channel/.git/HEAD", "ref: refs/heads/two\n");
	let rows = fixture.json(&["search", "--json", "finder"]);
	assert_eq!(rows[0]["version"], "3.1", "{rows}");
	assert_eq!(evaluations(), before, "{}", fixture.commands());
}

#[test]
fn info_reports_what_nixpkgs_records_and_only_checked_alternatives() {
	let fixture = Fixture::new();
	let info = fixture.json(&["info", "--json", "finder"]);
	assert_eq!(info["usable"], true);
	assert_eq!(info["maintainers"][0], "Fixture Maintainer");

	let said = fixture.ok(&["info", "orphan"]);
	assert!(said.contains("no declared maintainer"), "{said}");

	for (package, reason) in [
		("closed", "unfree"),
		("leaky", "CVE-2000-0001"),
		("elsewhere", fixture.system()),
		("wrecked", "broken"),
		("nothing-like-this", "no such attribute"),
	] {
		let said = fixture.fails(&["info", package]);
		assert!(said.contains(reason), "{package}: {said}");
	}

	// A removal message names the replacement, which was then checked.
	let said = fixture.fails(&["info", "gone"]);
	assert!(said.contains("upstream stopped"), "{said}");
	assert!(said.contains("finder 1.0"), "{said}");
	let said = fixture.fails(&["info", "findr"]);
	assert!(said.contains("not a known replacement"), "{said}");
	// A dependency's warning is shown as such, and names no replacement.
	let info = fixture.json(&["info", "--json", "consumer"]);
	assert_eq!(info["message"], serde_json::Value::Null, "{info}");
	assert_eq!(info["alternatives"], serde_json::json!([]), "{info}");
	assert_eq!(info["usable"], true, "{info}");
	let said = fixture.ok(&["info", "consumer"]);
	assert!(
		said.contains("Other warnings printed while evaluating it\n  'oldviewer'"),
		"{said}"
	);
	assert!(!said.contains("nixpkgs warns"), "{said}");
	// Neither is one that uses the package's name as an ordinary word.
	let info = fixture.json(&["info", "--json", "file"]);
	assert_eq!(info["usable"], true, "{info}");
	assert_eq!(info["warnings"], serde_json::json!([]), "{info}");
	assert_eq!(info["alternatives"], serde_json::json!([]), "{info}");
	// The package's own warning counts, whatever it calls the package.
	let said = String::from_utf8(fixture.run(&["info", "node_18"]).stdout).unwrap();
	assert!(
		said.contains("nixpkgs warns: Node.js 18 reached its end of life:"),
		"{said}"
	);
	assert!(said.contains("use 'finder' instead"), "{said}");
	assert!(said.contains("finder 1.0"), "{said}");
	assert!(!said.contains("Other warnings"), "{said}");
	// Not every refusal is a removal.
	let said = fixture.fails(&["info", "asserted"]);
	assert!(
		said.contains("refused by nixpkgs: asserted needs a newer kernel here"),
		"{said}"
	);
	assert!(!said.contains("removed"), "{said}");
	// An alias still works, but says so.
	let said = String::from_utf8(fixture.run(&["info", "seek"]).stdout).unwrap();
	assert!(said.contains("alias"), "{said}");
}

/// Writes the table nixpkgs channels ship.
fn executable_index(fixture: &Fixture, tree: &str, rows: &[(&str, &str)]) {
	let path = fixture.path(tree).join("programs.sqlite");
	let database = rusqlite::Connection::open(path).unwrap();
	database
		.execute_batch("create table Programs (name text, system text, package text)")
		.unwrap();
	for (name, package) in rows {
		database
			.execute(
				"insert into Programs values (?1, ?2, ?3)",
				[name, fixture.system(), package],
			)
			.unwrap();
	}
}

#[test]
fn provides_names_the_package_and_output_from_the_index_of_the_locked_source() {
	let fixture = Fixture::new();
	executable_index(
		&fixture,
		"nixpkgs",
		&[
			("lookup", "resolver"),
			("finder", "finder-ng"),
			("finder", "finder"),
			("finder", "wrecked"),
			("finder", "viewer"),
			("finder", "vanished"),
			("finder", "asserted"),
			("finder", "husk"),
		],
	);
	fixture.lock("nixpkgs");
	let said = fixture.fails(&["provides", "lookup"]);
	assert!(said.contains("--update"), "{said}");

	// Nothing is built yet and no cache is configured, so the index alone is
	// not reported as confirmed.
	let answer = fixture.json(&["provides", "--update", "--json", "lookup"]);
	assert_eq!(answer["exact"], true);
	assert_eq!(answer["matches"][0]["attr"], "resolver");
	assert_eq!(answer["matches"][0]["outputs"].as_array().unwrap().len(), 0);
	assert_eq!(
		answer["matches"][0]["unchecked"].as_array().unwrap().len(),
		2
	);

	let set = format!("path:{}", fixture.path("nixpkgs").display());
	fixture.nix(&["build", "--no-link", &format!("{set}#resolver^*")]);
	let answer = fixture.json(&["provides", "--json", "lookup"]);
	let output = &answer["matches"][0]["outputs"][0];
	assert_eq!(output["name"], "tools");
	assert_eq!(output["installed"], false);
	assert_eq!(output["evidence"]["from"], "localStore");
	let said = fixture.ok(&["provides", "lookup"]);
	assert!(said.contains("use resolver.tools"), "{said}");

	let answer = fixture.json(&["provides", "--json", "finder"]);
	assert_eq!(answer["matches"][0]["attr"], "finder");
	// A stale index entry is shown as one, not under the packages that
	// provide the command.
	fixture.nix(&[
		"build",
		"--no-link",
		&format!("{set}#viewer"),
		&format!("{set}#finder"),
		&format!("{set}#husk"),
	]);
	let said = fixture.ok(&["provides", "finder"]);
	assert!(
		said.starts_with("Packages that provide finder\n\nfinder 1.0\n"),
		"{said}"
	);
	assert!(said.contains("viewer 1.0: does not provide it\n"), "{said}");
	assert!(said.contains("vanished: not in this nixpkgs\n"), "{said}");
	// No file of it was read, and this one has a file that cannot be run.
	assert!(said.contains("asserted: not confirmed\n"), "{said}");
	assert!(said.contains("husk 1.0: does not provide it\n"), "{said}");
	let said = fixture.fails(&["provides", "lokup"]);
	assert!(said.contains("Similar executables: lookup"), "{said}");
}

#[test]
fn an_index_from_another_revision_is_only_used_when_asked_for_and_says_so() {
	let mut fixture = Fixture::new();
	fixture.package_set("release", "1.0");
	fixture.write("release/.git-revision", OLD_REVISION);
	executable_index(&fixture, "release", &[("finder", "finder")]);
	let archive = fixture.path("nixexprs.tar");
	let packed = Command::new("tar")
		.args(["--transform", "s,^release,nixos-1.0.7.0123456789ab,", "-cf"])
		.arg(&archive)
		.arg("-C")
		.arg(fixture.path(""))
		.arg("release")
		.status()
		.expect("tar");
	assert!(packed.success());
	let name = "nixos/unstable/nixos-1.0.7.0123456789ab";
	let server = serve(BTreeMap::from([
		(
			"/".to_owned(),
			format!("<ListBucketResult><IsTruncated>false</IsTruncated><CommonPrefixes><Prefix>{name}/</Prefix></CommonPrefixes></ListBucketResult>").into_bytes(),
		),
		(
			format!("/{name}/nixexprs.tar.xz"),
			std::fs::read(&archive).unwrap(),
		),
	]));
	fixture.set("NOXIOS_SETTINGS_RELEASE_LISTING", server.clone());
	fixture.set("NOXIOS_SETTINGS_RELEASE_FILES", server);

	// The locked source has no revision and no index of its own.
	fixture.fails(&["provides", "--update", "finder"]);
	let said = fixture.ok(&["provides", "--update", "--from", "nixos-unstable", "finder"]);
	assert!(
		said.contains("the index is from another revision"),
		"{said}"
	);
	assert!(said.contains(&OLD_REVISION[..12]), "{said}");
	let answer = fixture.json(&["provides", "--json", "finder"]);
	assert_eq!(answer["exact"], false);
}

#[test]
fn versions_can_be_pinned_after_a_check_and_unpinned_again() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	let found = fixture.json(&["--target", "home-manager", "versions", "--json", "finder"]);
	let versions: Vec<&str> = found["candidates"]
		.as_array()
		.unwrap()
		.iter()
		.map(|candidate| candidate["version"].as_str().unwrap())
		.collect();
	assert!(
		versions.contains(&"1.0") && versions.contains(&"0.5"),
		"{found}"
	);

	let home = std::fs::read_to_string(fixture.path("config/home.nix")).unwrap();
	let pin = |package: &'static str, revision: &'static str| {
		[
			"--target",
			"home-manager",
			"pin",
			package,
			"--revision",
			revision,
			"--yes",
			"--no-rebuild",
		]
	};
	for (package, reason) in [
		("wrecked", "broken"),
		("closed", "unfree"),
		("elsewhere", fixture.system()),
		("missing", "no such attribute"),
	] {
		let said = fixture.fails(&pin(package, OLD_REVISION));
		assert!(said.contains(reason), "{package}: {said}");
	}
	// Listed by hand elsewhere, so pinning it would install both versions.
	fixture.write(
		"config/configuration.nix",
		"{ pkgs, ... }:\n{\n\tfonts.packages = with pkgs; [\n\t\tfinder-ng\n\t];\n}\n",
	);
	let mut by_hand = pin("finder-ng", OLD_REVISION);
	by_hand[1] = "nixos";
	let said = fixture.fails(&by_hand);
	assert!(said.contains("migrate it first"), "{said}");
	assert_eq!(
		std::fs::read_to_string(fixture.path("config/home.nix")).unwrap(),
		home
	);
	assert_eq!(
		fixture.json(&["pins", "--json"]).as_array().unwrap().len(),
		0
	);

	fixture.ok(&pin("finder", OLD_REVISION));
	let pins = fixture.json(&["pins", "--json"]);
	assert_eq!(pins[0]["package"], "finder");
	assert_eq!(pins[0]["revision"], OLD_REVISION);
	// The generated module really yields the older package.
	let overrides = fixture.path("config/noxios-settings-home-overrides.nix");
	let overrides = std::fs::read_to_string(overrides).unwrap();
	fixture.write("overrides.nix", &fixture.offline(&overrides));
	let module = format!(
		"map (package: package.name) (import {} {{ lib = {{ }}; config = {{ }}; pkgs = import {} {{ system = \"{}\"; }} // {{ stdenv.hostPlatform.system = \"{}\"; config = {{ }}; }}; }}).home.packages",
		fixture.path("overrides.nix").display(),
		fixture.path("nixpkgs").display(),
		fixture.system(),
		fixture.system()
	);
	assert_eq!(
		fixture.nix(&["eval", "--impure", "--json", "--expr", &module]),
		"[\"finder-0.5\"]"
	);
	// A package that is already listed moves to its pin instead of being
	// installed twice, and moves back.
	let listed = || {
		std::fs::read_to_string(fixture.path("config/home.nix"))
			.unwrap()
			.contains("viewer")
	};
	fixture.ok(&pin("viewer", OLD_REVISION));
	assert!(!listed());
	fixture.ok(&[
		"--target",
		"home-manager",
		"unpin",
		"viewer",
		"--yes",
		"--no-rebuild",
	]);
	assert!(listed());
	let said = fixture.ok(&["why", "finder"]);
	assert!(said.contains("pin to nixpkgs 0123456789ab"), "{said}");

	// A pin never rewrites a module that holds edits it would lose.
	let module = fixture.path("config/noxios-settings-home-overrides.nix");
	let generated = std::fs::read_to_string(&module).unwrap();
	let edited = generated.replace(
		"\t\tpinned0.finder\n",
		"\t\tpinned0.finder\n\t\tpkgs.viewer # mine\n",
	);
	assert_ne!(edited, generated);
	let broken = edited.replace("{\"priorities\"", "{\"priorities\"!");
	assert_ne!(broken, edited);
	for (text, reason) in [
		(&edited, "edited by hand"),
		(&broken, "cannot be read back"),
	] {
		std::fs::write(&module, text).unwrap();
		let said = fixture.fails(&pin("viewer", OLD_REVISION));
		assert!(said.contains(reason), "{said}");
		assert_eq!(&std::fs::read_to_string(&module).unwrap(), text);
	}
	// Nor does removing a package it lists. Another package can still go,
	// unless the module cannot be read to tell.
	let remove = |package: &'static str| {
		[
			"--target",
			"home-manager",
			"remove",
			package,
			"--yes",
			"--no-rebuild",
		]
	};
	let said = fixture.fails(&remove("viewer"));
	assert!(said.contains("line is not valid"), "{said}");
	assert!(listed());
	// Nothing is reported as absent while the pins are not known.
	let said = fixture.fails(&["why", "orphan"]);
	assert!(
		said.contains("part of your configuration could not be read"),
		"{said}"
	);
	assert!(said.contains("Packages pinned for "), "{said}");
	let said = fixture.run(&["--target", "home-manager", "list"]).stderr;
	let said = String::from_utf8(said).unwrap();
	assert!(said.contains("Warning: packages pinned for "), "{said}");
	assert!(fixture.ok(&["status"]).contains("are not known"));
	std::fs::write(&module, &edited).unwrap();
	let said = fixture.fails(&remove("finder"));
	assert!(said.contains("edited by hand"), "{said}");
	fixture.ok(&remove("viewer"));
	assert!(!listed());
	assert_eq!(std::fs::read_to_string(&module).unwrap(), edited);
	std::fs::write(&module, &generated).unwrap();

	let unpin = [
		"--target",
		"home-manager",
		"unpin",
		"finder",
		"--yes",
		"--no-rebuild",
	];
	fixture.ok(&unpin);
	assert_eq!(
		fixture.json(&["pins", "--json"]).as_array().unwrap().len(),
		0
	);
	assert!(fixture.fails(&unpin).contains("not pinned"));

	// The fixture flake has no configuration, so nixpkgs' defaults decide,
	// and the check says why.
	let checked = |fixture: &Fixture, package: &str| {
		let output = fixture.run(&[
			"--target",
			"nixos",
			"pin",
			package,
			"--revision",
			OLD_REVISION,
			"--dry-run",
		]);
		let said = format!(
			"{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		(output.status.success(), said)
	};
	let (allowed, said) = checked(&fixture, "finder");
	assert!(allowed, "{said}");
	assert!(
		said.contains("could not be evaluated (nixosConfigurations.noxios does not evaluate: "),
		"{said}"
	);
	assert!(
		said.contains("checked with nixpkgs' default settings"),
		"{said}"
	);
}

#[test]
fn a_pin_change_happens_in_every_file_or_in_none() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	let change = |command: &'static [&'static str]| {
		let mut args = vec!["--target", "nixos"];
		args.extend(command);
		args.extend(["--yes", "--no-rebuild"]);
		args
	};
	let pin = change(&["pin", "finder", "--revision", OLD_REVISION]);
	let unpin = change(&["unpin", "finder"]);
	let main = fixture.path("config/configuration.nix");
	let module = fixture.path("config/noxios-settings-system-overrides.nix");
	let read = |path: &std::path::Path| std::fs::read_to_string(path).unwrap();
	let pinned = || fixture.json(&["pins", "--json"]).as_array().unwrap().len();

	// A main file that cannot import the module gets no pin at all.
	std::fs::write(&main, "import ./elsewhere.nix\n").unwrap();
	let said = fixture.fails(&pin);
	assert!(said.contains("has to import"), "{said}");
	assert!(!module.exists());

	let computed = "{ lib, pkgs, ... }:\nlet\n\tmine = [ pkgs.viewer ];\nin\n{\n\tenvironment.systemPackages = lib.mkIf true (mine ++ [ ]);\n}\n";
	std::fs::write(&main, computed).unwrap();
	fixture.ok(&pin);
	let imported = read(&main);
	let generated = read(&module);
	let writable = std::fs::metadata(&main).unwrap().permissions();
	for (text, reason) in [
		(imported.clone(), "plain list"),
		(
			imported.replace("mkIf true (", "mkIf true (("),
			"nothing was changed",
		),
		(
			"{ ... }:\n{\n\timports = [ ./noxios-settings-system-overrides.nix ];\n}\n".into(),
			"ermission denied",
		),
	] {
		std::fs::write(&main, &text).unwrap();
		if reason.contains("denied") {
			let mut permissions = writable.clone();
			permissions.set_readonly(true);
			std::fs::set_permissions(&main, permissions).unwrap();
		}
		let said = fixture.fails(&unpin);
		assert!(said.contains(reason), "{said}");
		assert!(said.contains("nothing was changed"), "{said}");
		assert_eq!(read(&main), text);
		assert_eq!(read(&module), generated);
		assert_eq!(pinned(), 1);
	}
	std::fs::set_permissions(&main, writable).unwrap();

	// New whitespace is not an edit.
	fixture.ok(&["config", "set", "nix-indent", "spaces"]);
	std::fs::write(&module, format!("{generated}\n")).unwrap();
	fixture.ok(&unpin);
	assert_eq!(pinned(), 0);
	assert!(read(&main).contains("finder"));

	// The configuration still evaluates after the module was deleted.
	std::fs::remove_file(&module).unwrap();
	let output = fixture.run(&change(&["remove", "finder"]));
	assert!(output.status.success());
	let said = String::from_utf8(output.stderr).unwrap();
	assert!(said.contains("was deleted"), "{said}");
	assert!(module.exists());
}

#[test]
fn a_pin_is_checked_with_the_nixpkgs_settings_of_the_configuration() {
	let mut fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	fixture.set("NOXIOS_SETTINGS_HOST", "probe");
	fixture.write(
		"config/flake.nix",
		&format!(
			"{{ inputs.nixpkgs.url = \"path:{}\"; inputs.nixpkgs-old.url = \"github:NixOS/nixpkgs/{OLD_REVISION}\"; outputs = _: {{ nixosConfigurations.probe.pkgs = import {} {{ system = \"{system}\"; }} // {{ stdenv.hostPlatform.system = \"{system}\"; config = {{ allowUnfree = true; permittedInsecurePackages = [ \"leaky-0.5\" ]; }}; }}; }}; }}\n",
			fixture.path("nixpkgs").display(),
			fixture.path("nixpkgs").display(),
			system = fixture.system(),
		),
	);
	for package in ["closed", "leaky"] {
		let output = fixture.run(&[
			"--target",
			"nixos",
			"pin",
			package,
			"--revision",
			OLD_REVISION,
			"--dry-run",
		]);
		let said = format!(
			"{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		assert!(output.status.success(), "{package}: {said}");
		assert!(
			said.contains("allowed by the nixpkgs settings of nixosConfigurations.probe"),
			"{package}: {said}"
		);
	}
	let said = fixture.fails(&[
		"--target",
		"nixos",
		"pin",
		"wrecked",
		"--revision",
		OLD_REVISION,
		"--dry-run",
	]);
	assert!(
		said.contains("refused by the nixpkgs settings of nixosConfigurations.probe"),
		"{said}"
	);
}

#[test]
fn why_lists_every_provider_and_the_one_that_runs() {
	let mut fixture = Fixture::new();
	// One wrapper of each kind nixpkgs makes, the second inside the first.
	let binary = fixture.path("root/nix/store/eeee-finder-2.0/bin/finder");
	let real = fixture.path("root/nix/store/ffff-finder-unwrapped-2.0/bin/finder");
	let shell_wrapper = format!(
		"export FINDER_HOME=/nowhere\nexec -a \"$0\" \"{}\"  \"$@\"\n",
		binary.display()
	);
	let binary_wrapper = format!(
		"\0# makeCWrapper '{}' \\\n#     --inherit-argv0\n",
		real.display()
	);
	for (path, body) in [
		("root/nix/store/aaaa-finder-1.0/bin/finder", "echo one"),
		("root/nix/store/bbbb-finder-2.0/bin/finder", &shell_wrapper),
		("root/nix/store/eeee-finder-2.0/bin/finder", &binary_wrapper),
		(
			"root/nix/store/ffff-finder-unwrapped-2.0/bin/finder",
			"echo two",
		),
		("root/nix/store/cccc-finder-3.0/bin/finder", "echo three"),
	] {
		fixture.script(path, body);
	}
	// The second kind is a program, not a script.
	let raw = std::fs::read(&binary).unwrap();
	let program = [b"\x7fELF", &raw["#!/bin/sh\n".len()..]].concat();
	std::fs::write(&binary, program).unwrap();
	let at = |name: &str| fixture.path(&format!("root/nix/store/{name}"));
	fixture.link(
		at("aaaa-finder-1.0/bin/finder"),
		"root/run/current-system/sw/bin/finder",
	);
	// A `nix profile` profile records what was asked for.
	fixture.link(
		at("bbbb-finder-2.0/bin/finder"),
		"root/nix/store/dddd-profile/bin/finder",
	);
	fixture.write(
		"root/nix/store/dddd-profile/manifest.json",
		&serde_json::json!({ "version": 3, "elements": { "finder": {
			"storePaths": [at("bbbb-finder-2.0")],
		} } })
		.to_string(),
	);
	fixture.link(
		at("dddd-profile"),
		"home/.local/state/nix/profiles/profile-1-link",
	);
	fixture.link("profile-1-link", "home/.local/state/nix/profiles/profile");
	fixture.link(
		fixture.path("home/.local/state/nix/profiles/profile"),
		"home/.nix-profile",
	);
	let path = [
		at("cccc-finder-3.0/bin"),
		fixture.path("home/.nix-profile/bin"),
		fixture.path("root/run/current-system/sw/bin"),
	];
	let store = fixture.path("root/nix/store").display().to_string();
	fixture.set("NIX_STORE_DIR", store);
	fixture.set(
		"PATH",
		std::env::join_paths(&path).unwrap().into_string().unwrap(),
	);

	let answer = fixture.json(&["why", "--json", "finder"]);
	let runs: Vec<&str> = answer["path"]
		.as_array()
		.unwrap()
		.iter()
		.map(|entry| entry["package"].as_str().unwrap())
		.collect();
	assert_eq!(runs.len(), 3, "{answer}");
	assert!(runs[0].ends_with("cccc-finder-3.0"));
	assert_eq!(answer["path"][0]["kind"], "shell");
	assert!(runs[1].ends_with("bbbb-finder-2.0"));
	assert_eq!(
		answer["path"][1]["wraps"],
		serde_json::json!([binary, real]),
		"{answer}"
	);
	assert_eq!(answer["path"][0]["wraps"], serde_json::json!([]));
	let kinds: Vec<&str> = answer["providers"]
		.as_array()
		.unwrap()
		.iter()
		.map(|provider| provider["kind"].as_str().unwrap())
		.collect();
	assert_eq!(kinds, ["user", "system"], "{answer}");
	let said = fixture.ok(&["why", "finder"]);
	assert!(said.contains("nix profile remove --profile"), "{said}");
	assert!(said.contains("current shell environment"), "{said}");
	assert!(
		said.contains(&format!("a wrapper that starts {}", real.display())),
		"{said}"
	);

	// An empty PATH entry is the current directory, which comes first here.
	fixture.script("work/finder", "echo here");
	fixture.current_dir = Some("work".into());
	fixture.set(
		"PATH",
		format!(
			":{}",
			std::env::join_paths(&path).unwrap().into_string().unwrap()
		),
	);
	let answer = fixture.json(&["why", "--json", "finder"]);
	let winner = answer["path"][0]["file"].as_str().unwrap_or_default();
	assert_eq!(
		winner,
		fixture.path("work/finder").display().to_string(),
		"{answer}"
	);
	fixture.current_dir = None;

	// One declared by hand and installed nowhere is still explained.
	let said = fixture.ok(&["why", "viewer"]);
	assert!(said.contains("home.nix"), "{said}");
	let said = fixture.fails(&["why", "absent-tool"]);
	assert!(said.contains("not found in any profile"), "{said}");
	assert_eq!(fixture.commands(), "");
}

/// The same commands against a whole nixpkgs in the host's store. Nothing is
/// built or installed.
#[test]
#[ignore = "needs NOXI_NIXPKGS, a store path of nixpkgs, and evaluates all of it"]
fn a_real_nixpkgs_answers_every_question() {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let mut fixture = Fixture::new();
	for (name, value) in [
		("NIX_REMOTE", "daemon"),
		("NIX_STORE_DIR", "/nix/store"),
		("NIX_STATE_DIR", "/nix/var/nix"),
		("NIX_LOG_DIR", "/nix/var/log/nix"),
	] {
		fixture.set(name, value);
	}
	fixture.lock_path(&nixpkgs);
	let rows = fixture.json(&["search", "--json", "ripgrep"]);
	assert_eq!(rows[0]["attr"], "ripgrep");
	let said = String::from_utf8(fixture.run(&["search", "--timings", "ripgrep"]).stderr).unwrap();
	assert!(said.contains("Loaded"), "{said}");

	let info = fixture.json(&["info", "--json", "ripgrep"]);
	assert_eq!(info["mainProgram"], "rg");
	assert!(!info["maintainers"].as_array().unwrap().is_empty());
	assert!(
		fixture
			.fails(&["info", "abbreviate"])
			.contains("has been removed")
	);
	assert!(fixture.fails(&["info", "google-chrome"]).contains("unfree"));
	assert!(fixture.fails(&["info", "ripgerp"]).contains("ripgrep"));

	let plan = fixture.json(&["apps", "add", "ripgrep", "--dry-run", "--json"]);
	assert_eq!(plan["changed"], true);
	assert!(
		fixture
			.fails(&["apps", "add", "google-chrome", "--dry-run"])
			.contains("--allow-unfree")
	);
	let said = fixture.ok(&["apps", "add", "firefox", "--dry-run"]);
	assert!(said.contains("`programs.firefox` module"), "{said}");

	// A whole NixOS configuration, and a package that only a module adds.
	let flake = format!(
		"{{ inputs.nixpkgs.url = \"path:{nixpkgs}\"; outputs = {{ nixpkgs, ... }}: {{ nixosConfigurations.probe = nixpkgs.lib.nixosSystem {{ system = \"{}\"; modules = [ ./configuration.nix ]; }}; }}; }}\n",
		fixture.system()
	);
	fixture.write("config/flake.nix", &flake);
	fixture.write(
		"config/configuration.nix",
		"{\n\tboot.loader.grub.enable = false;\n\tfileSystems.\"/\" = { device = \"none\"; fsType = \"tmpfs\"; };\n\tprograms.htop.enable = true;\n\tsystem.stateVersion = \"26.11\";\n}\n",
	);
	fixture.set("NOXIOS_SETTINGS_HOST", "probe");
	let why = ["--target", "nixos", "why", "htop"];
	fixture.fails(&why);
	let said = fixture.ok(&[&why[..], &["--evaluate"]].concat());
	assert!(
		said.contains("htop: environment.systemPackages in "),
		"{said}"
	);
	assert!(
		said.contains("the NixOS module programs/htop.nix"),
		"{said}"
	);
}
