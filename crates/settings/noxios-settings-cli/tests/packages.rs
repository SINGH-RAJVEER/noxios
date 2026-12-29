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

#[test]
fn info_offers_no_package_that_nixpkgs_wants_replaced_as_well() {
	let fixture = Fixture::new();
	let set = fixture.path("nixpkgs/default.nix");
	let old = "node_18 = builtins.warn";
	let text = std::fs::read_to_string(&set).unwrap().replace(
		old,
		&format!(
			"oldnode = builtins.warn \"'oldnode' has been renamed to 'node_18'\" packages.node_18;\n{old}"
		),
	);
	std::fs::write(&set, text).unwrap();
	fixture.lock("nixpkgs");
	let offered = |package: &str| -> Vec<String> {
		let output = fixture.run(&["info", "--json", package]);
		let info: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
		info["alternatives"]
			.as_array()
			.unwrap()
			.iter()
			.map(|alternative| alternative["attr"].as_str().unwrap().to_owned())
			.collect()
	};
	// Its new name warns too, and its old name is no other package.
	assert!(!offered("oldnode").contains(&"node_18".to_owned()));
	assert_eq!(offered("node_18"), ["finder"]);
	let said = String::from_utf8(fixture.run(&["info", "oldnode"]).stdout).unwrap();
	assert!(
		said.contains("node_18 (named by nixpkgs) is not offered"),
		"{said}"
	);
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

	// The import joins the module, not a set of its `let` or of a user in it,
	// and a list that a condition adds is one that declares the package.
	let listed = "{ lib, pkgs, ... }:\nlet\n\tcolors = {\n\t\tred = 1;\n\t};\nin\n{\n\thome-manager.users.me = { imports = [ ./home.nix ]; };\n\tenvironment.systemPackages = with pkgs; [\n\t\tfinder\n\t\tviewer\n\t];\n}\n";
	std::fs::write(&main, listed).unwrap();
	fixture.ok(&pin);
	let text = read(&main);
	assert!(
		text.contains("in\n{\n") && !text.contains("\t\tfinder\n"),
		"{text}"
	);
	let module_starts = text.find("in\n{").unwrap();
	let import_at = text.find("./noxios-settings-system-overrides.nix").unwrap();
	assert!(import_at > module_starts, "{text}");
	assert!(text.contains("me = { imports = [ ./home.nix ]; };") || text.contains("./home.nix"));
	assert_eq!(pinned(), 1);
	std::fs::remove_file(&module).unwrap();
	// A copy that Settings cannot take out would stay beside the pin.
	for value in [
		"with pkgs; [\n\t\tviewer\n\t] ++ lib.optionals true [\n\t\tfinder\n\t]",
		"lib.flatten [\n\t\tpkgs.finder\n\t\t(with pkgs; [ viewer ])\n\t]",
		"with pkgs; [\n\t\t(finder)\n\t]",
		"with pkgs; [\n\t\tfinder\n\t\t(finder.override { })\n\t]",
		"with pkgs; [ viewer ] ++ lib.optional true finder",
		"builtins.attrValues { inherit (pkgs) finder; }",
		"let\n\t\ttools = [\n\t\t\tpkgs.finder\n\t\t];\n\tin\n\ttools",
	] {
		let text =
			format!("{{ lib, pkgs, ... }}:\n{{\n\tenvironment.systemPackages = {value};\n}}\n");
		std::fs::write(&main, &text).unwrap();
		let said = fixture.fails(&pin);
		assert!(said.contains("both versions"), "{said}");
		assert_eq!(read(&main), text);
	}
	// So would one in a file that the module imports, also under `config`.
	let part = fixture.path("config/part.nix");
	let with_part = "{ pkgs, ... }:\n{\n\timports = [ ./part.nix ];\n\tenvironment.systemPackages = with pkgs; [\n\t\tfinder\n\t];\n}\n";
	for text in [
		"{ pkgs, ... }: { environment.systemPackages = [ pkgs.finder ]; }\n",
		"{ lib, pkgs, ... }: { options.a = lib.mkEnableOption \"a\"; config = lib.mkIf true { environment.systemPackages = [ pkgs.finder ]; }; }\n",
		"{ lib, pkgs, ... }: { config = lib.mkMerge [ { environment.systemPackages = [ pkgs.finder ]; } ]; }\n",
	] {
		std::fs::write(&part, text).unwrap();
		std::fs::write(&main, with_part).unwrap();
		let said = fixture.fails(&pin);
		assert!(said.contains("part.nix:1"), "{said}");
		assert_eq!(read(&main), with_part);
	}
	// A container is a system of its own, also when a file has it.
	let system = "{ pkgs, ... }: { environment.systemPackages = [ pkgs.finder ]; }\n";
	std::fs::write(&part, system).unwrap();
	for container in [
		"containers.web = { autoStart = true; config = { config, pkgs, ... }: {\n\t\tenvironment.systemPackages = with pkgs; [\n\t\t\tfinder\n\t\t];\n\t}; };",
		"containers.web.config = import ./part.nix;",
		"containers.web.config = { imports = [ ./part.nix ]; };",
		"containers.web = mine.container { config = { environment.systemPackages = [ pkgs.finder ]; }; };",
	] {
		let text = format!(
			"{{ pkgs, ... }}:\n{{\n\t{container}\n\tenvironment.systemPackages = with pkgs; [\n\t\tfinder\n\t\tviewer\n\t];\n}}\n"
		);
		std::fs::write(&main, &text).unwrap();
		fixture.ok(&pin);
		let left = text.matches("finder").count() - 1;
		assert_eq!(
			read(&main).matches("finder").count(),
			left,
			"{}",
			read(&main)
		);
		std::fs::remove_file(&module).unwrap();
	}

	// A specialisation and a virtual machine variant have what the system has.
	for variant in [
		"specialisation.x.configuration = {",
		"specialisation = { x = { configuration = { pkgs, ... }: {",
		"virtualisation.vmVariant = {",
		"virtualisation = { vmVariant = {",
	] {
		let close = "}".repeat(variant.matches('{').count() - variant.matches('}').count());
		let close = close.replace('}', "};");
		let text = format!(
			"{{ pkgs, ... }}:\n{{\n\t{variant}\n\t\tenvironment.systemPackages = with pkgs; [\n\t\t\tfinder\n\t\t];\n\t{close}\n}}\n"
		);
		std::fs::write(&main, &text).unwrap();
		let said = fixture.fails(&pin);
		assert!(said.contains("configuration.nix:"), "{said}");
		assert!(said.contains("remove it there first"), "{said}");
		assert_eq!(read(&main), text);
	}
	// Also from a file that only the variant imports.
	for variant in [
		"specialisation.x.configuration.imports = [ ./part.nix ];",
		"specialisation = { x = { configuration = { imports = [ ./part.nix ]; }; }; };",
		"specialisation.x.configuration = import ./part.nix;",
		"virtualisation.vmVariant.imports = [ ./part.nix ];",
	] {
		let text = format!("{{ pkgs, ... }}:\n{{\n\t{variant}\n}}\n");
		std::fs::write(&main, &text).unwrap();
		let said = fixture.fails(&pin);
		assert!(said.contains("part.nix:1"), "{variant}: {said}");
	}
	// A package list beside `config` would not evaluate.
	let dotted = "{ pkgs, ... }:\n{\n\tconfig.environment.systemPackages = with pkgs; [\n\t\tviewer\n\t];\n}\n";
	std::fs::write(&main, dotted).unwrap();
	let said = fixture.fails(&change(&["install", "finder"]));
	assert!(said.contains("explicit config"), "{said}");
	assert_eq!(read(&main), dotted);

	// Something else of that name is no copy, and an import that a condition
	// can leave out does not count.
	let other = "{ lib, pkgs, ... }:\n{\n\timports = [ ] ++ lib.optional false ./noxios-settings-system-overrides.nix;\n\tenvironment.systemPackages = with pkgs; [\n\t\tfinder\n\t\t(writeShellScriptBin \"finder\" \"exit\")\n\t];\n}\n";
	std::fs::write(&main, other).unwrap();
	fixture.ok(&pin);
	assert!(
		read(&main).contains("imports = [ ./noxios-settings-system-overrides.nix ]"),
		"{}",
		read(&main)
	);
	std::fs::remove_file(&module).unwrap();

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
			"is read-only",
		),
	] {
		std::fs::write(&main, &text).unwrap();
		if reason.contains("read-only") {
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

/// Everything a command said, and whether it succeeded.
fn said(fixture: &Fixture, args: &[&str]) -> (bool, String) {
	let output = fixture.run(args);
	let text = format!(
		"{}{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
	(output.status.success(), text)
}

/// Names of the packages `file` of the configuration puts in `option`, with
/// the packages of the lock.
fn evaluated(fixture: &Fixture, file: &str, option: &str) -> String {
	fixture.nix(&[
		"eval",
		"--impure",
		"--json",
		"--expr",
		&format!(
			"map (package: package.name) (import {} {{ lib = {{ }}; config = {{ }}; pkgs = import {} {{ system = \"{}\"; }}; }}).{option}",
			fixture.path("config").join(file).display(),
			fixture.path("nixpkgs").display(),
			fixture.system(),
		),
	])
}

#[test]
fn an_overrides_module_that_was_edited_by_hand_is_read_as_it_is() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	let home = |command: &[&str]| {
		let args = [&["--target", "home-manager"], command].concat();
		said(&fixture, &args)
	};
	let (pinned, text) = home(&[
		"pin",
		"finder",
		"--revision",
		OLD_REVISION,
		"--yes",
		"--no-rebuild",
	]);
	assert!(pinned, "{text}");
	let module = fixture.path("config/noxios-settings-home-overrides.nix");
	let generated = std::fs::read_to_string(&module).unwrap();

	// Another revision in the code is the one that gets built.
	let other = "f".repeat(40);
	let moved: String = generated
		.lines()
		.map(|line| {
			let line = if line.trim_start().starts_with('#') {
				line.to_owned()
			} else {
				line.replace(OLD_REVISION, &other)
			};
			format!("{line}\n")
		})
		.collect();
	assert_ne!(moved, generated);
	std::fs::write(&module, moved).unwrap();
	assert_eq!(fixture.json(&["pins", "--json"])[0]["revision"], other);
	let (_, text) = home(&["why", "finder"]);
	assert!(text.contains("pin to nixpkgs ffffffffffff"), "{text}");
	assert!(text.contains("edited by hand"), "{text}");

	// Without its line in the list, nothing installs it.
	let edited = generated.replace("\t\tpinned0.finder\n", "");
	assert_ne!(edited, generated);
	std::fs::write(&module, &edited).unwrap();
	for command in [&["pins"][..], &["list"], &["doctor"], &["status"]] {
		let (_, text) = home(command);
		assert!(
			text.contains("edited by hand") || text.contains("edited"),
			"{command:?}: {text}"
		);
		assert!(!text.contains("0123456789ab"), "{command:?}: {text}");
	}
	// Also when it checks the other target.
	let (_, text) = said(&fixture, &["--target", "nixos", "doctor"]);
	assert!(text.contains("edited by hand"), "{text}");
	assert_eq!(fixture.json(&["pins", "--json"]), serde_json::json!([]));
	let (_, text) = home(&["why", "finder"]);
	assert!(!text.contains("pin to nixpkgs"), "{text}");
	let (_, text) = home(&["install", "finder", "--yes", "--no-rebuild"]);
	assert!(text.contains("edited by hand"), "{text}");
	assert!(!text.contains("already managed"), "{text}");
	assert_eq!(std::fs::read_to_string(&module).unwrap(), edited);
}

#[test]
fn a_new_file_that_git_refuses_is_named() {
	let mut fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	for args in [&["init", "--quiet"][..], &["add", "--all"]] {
		let mut git = std::process::Command::new("git");
		git.arg("-C").arg(fixture.path("config")).args(args);
		assert!(git.status().unwrap().success());
	}
	// How Git's own tests have it take every repository for someone else's.
	fixture.set("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
	let module = "noxios-settings-home-overrides.nix";
	let (pinned, text) = said(
		&fixture,
		&[
			"--target",
			"home-manager",
			"pin",
			"viewer",
			"--revision",
			OLD_REVISION,
			"--yes",
			"--no-rebuild",
		],
	);
	assert!(
		pinned && fixture.path("config").join(module).exists(),
		"{text}"
	);
	assert!(
		text.contains(&format!("{module} could not be added to Git"))
			&& text.contains("dubious ownership"),
		"{text}"
	);
}

#[test]
fn a_pin_beside_a_copy_in_a_variant_is_refused_in_the_dendritic_layout() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	fixture.dendritic();
	let list = "environment.systemPackages = with pkgs; [\n\t\t\tfinder\n\t\t];";
	for (variant, refused) in [
		(
			format!("virtualisation.vmVariant = {{\n\t\t{list}\n\t}};"),
			true,
		),
		(
			format!("virtualisation = {{ vmVariant = {{\n\t\t{list}\n\t}}; }};"),
			true,
		),
		(
			format!("specialisation.x.configuration = {{\n\t\t{list}\n\t}};"),
			true,
		),
		(
			format!("containers.x.config = {{\n\t\t{list}\n\t}};"),
			false,
		),
	] {
		let file = fixture.path("config/modules/desktop.nix");
		let before = std::fs::read_to_string(&file).unwrap();
		let marker = "flake.modules.nixos.desktop = {";
		assert!(before.contains(marker), "{before}");
		let with_variant =
			format!("flake.modules.nixos.desktop = {{ pkgs, ... }}: {{\n\t{variant}");
		let text = before.replacen(marker, &with_variant, 1);
		std::fs::write(&file, &text).unwrap();
		let pin = [
			"--target",
			"nixos",
			"pin",
			"finder",
			"--revision",
			OLD_REVISION,
			"--yes",
			"--no-rebuild",
		];
		if refused {
			let said = fixture.fails(&pin);
			assert!(said.contains("remove it there first"), "{said}");
			assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
		} else {
			fixture.ok(&pin);
		}
		std::fs::write(&file, &before).unwrap();
	}
}

#[test]
fn a_package_moves_and_its_entry_in_a_variant_stays() {
	let variant = "specialisation.x.configuration = {\n\t\tenvironment.systemPackages = with pkgs; [\n\t\t\tviewer\n\t\t];\n\t};";
	let host = "users.users.me.packages = with pkgs; [\n\t\tfinder\n\t\tviewer\n\t];";
	for dendritic in [false, true] {
		for names in [&["--all"][..], &["viewer"]] {
			let fixture = Fixture::new();
			let file = if dendritic {
				fixture.dendritic();
				let file = "config/modules/desktop.nix";
				let before = std::fs::read_to_string(fixture.path(file)).unwrap();
				let marker = "flake.modules.nixos.desktop = {";
				let ours = format!(
					"flake.modules.nixos.desktop = {{ pkgs, ... }}: {{\n\t{variant}\n\t{host}"
				);
				fixture.write(file, &before.replacen(marker, &ours, 1));
				file
			} else {
				let file = "config/configuration.nix";
				fixture.write(
					file,
					&format!("{{ pkgs, ... }}:\n{{\n\t{variant}\n\t{host}\n}}\n"),
				);
				file
			};
			let command = [
				&["--target", "nixos", "migrate"],
				names,
				&["--yes", "--no-rebuild"],
			]
			.concat();
			fixture.ok(&command);
			let text = std::fs::read_to_string(fixture.path(file)).unwrap();
			let (_, rest) = text.split_once("specialisation").expect("the variant");
			let list = rest.split_once(']').unwrap().0;
			assert!(list.contains("viewer"), "{text}");
			let (_, users) = text.split_once("users").expect("the list of the user");
			let users = users.split_once(']').unwrap().0;
			assert!(!users.contains("viewer"), "{text}");
			// Only the variant has it now, besides the managed list.
			assert_eq!(users.contains("finder"), names == ["viewer"], "{text}");
		}
	}
}

#[test]
fn a_pin_in_a_module_that_nothing_imports_is_not_reported_as_active() {
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	let home = |command: &[&str]| {
		let args = [&["--target", "home-manager"], command].concat();
		said(&fixture, &args)
	};
	let change = |command: &[&str]| home(&[command, &["--yes", "--no-rebuild"]].concat());
	let (pinned, text) = change(&["pin", "finder", "--revision", OLD_REVISION]);
	assert!(pinned, "{text}");
	let (_, text) = home(&["why", "finder"]);
	assert!(text.contains("pin to nixpkgs 0123456789ab"), "{text}");
	let main = fixture.path("config/home.nix");
	let module = fixture.path("config/noxios-settings-home-overrides.nix");
	let generated = std::fs::read_to_string(&module).unwrap();
	let imported = std::fs::read_to_string(&main).unwrap();
	let import = "./noxios-settings-home-overrides.nix";
	assert!(imported.contains(import), "{imported}");

	// As a comment, or taken out.
	for replacement in [format!("# {import}\n"), String::new()] {
		let alone = imported.replace(import, &replacement);
		std::fs::write(&main, &alone).unwrap();
		assert_eq!(fixture.json(&["pins", "--json"]), serde_json::json!([]));
		for command in [&["pins"][..], &["list"], &["doctor"], &["status"]] {
			let (_, text) = home(command);
			assert!(text.contains("no effect"), "{command:?}: {text}");
			assert!(!text.contains("0123456789ab"), "{command:?}: {text}");
		}
		let (_, text) = home(&["why", "finder"]);
		assert!(!text.contains("pin to nixpkgs"), "{text}");
		assert!(text.contains("Nothing imports"), "{text}");
		// Nothing installs it, so there is something to install.
		let (installed, text) = change(&["install", "finder"]);
		assert!(installed && !text.contains("already managed"), "{text}");
		assert!(
			evaluated(&fixture, "home.nix", "home.packages").contains("finder-1.0"),
			"{text}"
		);
		assert_eq!(std::fs::read_to_string(&module).unwrap(), generated);
	}
	// The same pin again makes it take effect.
	std::fs::write(&main, imported.replace(import, "")).unwrap();
	let (pinned, text) = change(&["pin", "finder", "--revision", OLD_REVISION]);
	assert!(pinned && text.contains("imports it again"), "{text}");
	assert!(std::fs::read_to_string(&main).unwrap().contains(import));
	assert_eq!(
		fixture.json(&["pins", "--json"])[0]["revision"],
		OLD_REVISION
	);

	// One whose package is listed again by hand would collide with the list, so
	// another pin that makes the module take effect takes it out, and says so.
	let again = imported
		.replace(import, "")
		.replace("viewer", "viewer finder");
	assert!(again.contains("finder"), "{again}");
	std::fs::write(&main, &again).unwrap();
	let (pinned, text) = change(&["pin", "orphan", "--revision", OLD_REVISION]);
	assert!(
		pinned && text.contains("finder is in the package list again"),
		"{text}"
	);
	let pins = fixture.json(&["pins", "--json"]);
	assert_eq!(pins.as_array().unwrap().len(), 1, "{pins}");
	assert_eq!(pins[0]["package"], "orphan");
	std::fs::write(&module, &generated).unwrap();

	// A module that something else imports is in use.
	std::fs::write(&main, imported.replace(import, "./more.nix")).unwrap();
	fixture.write(
		"config/more.nix",
		&format!("{{ imports = [ {import} ]; }}\n"),
	);
	assert_eq!(
		fixture.json(&["pins", "--json"])[0]["revision"],
		OLD_REVISION
	);
}

#[test]
fn a_refused_install_says_what_the_configuration_would_build() {
	let mut fixture = Fixture::new();
	fixture.set("NOXIOS_SETTINGS_HOST", "probe");
	fixture.package_set("newer", "2.0");
	// Unfree packages are allowed, and an overlay has its own finder.
	fixture.write(
		"config/flake.nix",
		&format!(
			"{{ inputs.nixpkgs.url = \"path:{nixpkgs}\"; outputs = _: {{ nixosConfigurations.probe.pkgs = let pkgs = import {nixpkgs} {{ system = \"{system}\"; config.allowUnfree = true; }}; in pkgs // {{ finder = pkgs.finder // {{ version = \"9.9\"; }}; stdenv.hostPlatform.system = \"{system}\"; }}; }}; }}\n",
			nixpkgs = fixture.path("nixpkgs").display(),
			system = fixture.system(),
		),
	);
	let channel = format!("path:{}", fixture.path("newer").display());
	let install = |fixture: &Fixture, package: &str| {
		let args = [
			"--channel",
			&channel,
			"--target",
			"nixos",
			"install",
			package,
			"--dry-run",
		];
		fixture.fails(&args)
	};
	for (package, version) in [("finder", "9.9"), ("closed", "1.0")] {
		let text = install(&fixture, package);
		assert!(
			text.contains(&format!("Installing it would build {version} from")),
			"{package}: {text}"
		);
		assert!(
			text.contains("settings and overlays of nixosConfigurations.probe"),
			"{package}: {text}"
		);
	}
	let text = install(&fixture, "wrecked");
	assert!(
		text.contains("is refused with the settings and overlays of nixosConfigurations.probe"),
		"{text}"
	);
	// The usual name of a Home Manager configuration has the host.
	let flake = std::fs::read_to_string(fixture.path("config/flake.nix")).unwrap();
	fixture.write(
		"config/flake.nix",
		&flake.replace(
			"nixosConfigurations.probe",
			"homeConfigurations.\"tester@probe\"",
		),
	);
	let text = fixture.fails(&[
		"--channel",
		&channel,
		"--target",
		"home-manager",
		"install",
		"finder",
		"--dry-run",
	]);
	assert!(
		text.contains("Installing it would build 9.9 from")
			&& text.contains("homeConfigurations.\"tester@probe\""),
		"{text}"
	);
	// Without a configuration to ask, that is said.
	fixture.write("config/flake.nix", "{ outputs = _: { }; }\n");
	let text = install(&fixture, "closed");
	assert!(text.contains("nixpkgs' default settings"), "{text}");
}

#[test]
fn info_keeps_a_dependency_and_a_requirement_apart_from_the_package() {
	let fixture = Fixture::new();
	let info = fixture.json(&["info", "--json", "veneer"]);
	assert_eq!(info["warnings"], serde_json::json!([]), "{info}");
	assert_eq!(info["alternatives"], serde_json::json!([]), "{info}");
	assert_eq!(info["usable"], true, "{info}");
	let text = fixture.fails(&["info", "outrun"]);
	assert!(
		text.contains("refused by nixpkgs: kernel 5.4 is no longer supported"),
		"{text}"
	);
}

#[test]
fn names_that_need_quotes_are_written_with_them() {
	const NAME: &str = "haskellPackages.3d-view";
	let fixture = Fixture::new();
	fixture.package_set("old", "0.5");
	fixture.lock_with_old("nixpkgs", "old");
	let both = r#"["viewer-1.0","3d-view-1.0"]"#;
	let one = r#"["viewer-1.0"]"#;
	let change = |command: &[&str]| {
		let args = [
			&["--target", "home-manager"],
			command,
			&["--yes", "--no-rebuild"],
		]
		.concat();
		fixture.ok(&args)
	};
	for (list, spelled) in [
		("with pkgs; [ viewer ]", NAME),
		("[\n\t\tpkgs.viewer\n\t]", "haskellPackages.\"3d-view\""),
	] {
		fixture.write(
			"config/home.nix",
			&format!("{{ pkgs, ... }}:\n{{\n\thome.packages = {list};\n}}\n"),
		);
		let packages = || evaluated(&fixture, "home.nix", "home.packages");
		change(&["install", spelled]);
		assert_eq!(packages(), both, "{list}");
		change(&["remove", spelled]);
		assert_eq!(packages(), one, "{list}");
		change(&["pin", NAME, "--revision", OLD_REVISION]);
		assert_eq!(fixture.json(&["pins", "--json"])[0]["package"], NAME);
		let module = "config/noxios-settings-home-overrides.nix";
		fixture.nix(&["eval", "--file", &fixture.path(module).display().to_string(), "--apply", "module: builtins.typeOf (module { lib = { }; config = { }; pkgs = { stdenv.hostPlatform.system = \"x\"; config = { }; }; }).home.packages"]);
		// Without its pin it stays installed, in the list.
		change(&["unpin", NAME]);
		assert_eq!(packages(), both, "{list}");
		change(&["remove", NAME]);
		assert_eq!(packages(), one, "{list}");
	}
}

#[test]
fn a_deleted_overrides_module_only_comes_back_where_it_is_imported() {
	let fixture = Fixture::new();
	let module = fixture.path("config/noxios-settings-home-overrides.nix");
	let remove = [
		"--target",
		"home-manager",
		"remove",
		"viewer",
		"--yes",
		"--no-rebuild",
	];
	let home = |imports: &str, packages: &str| {
		format!(
			"{{ pkgs, ... }}:\n{{\n\timports = [\n\t\t{imports}\n\t];\n\thome.packages = {packages};\n}}\n"
		)
	};
	let listed = "with pkgs; [\n\t\tviewer\n\t]";
	fixture.write(
		"config/home.nix",
		&home("# ./noxios-settings-home-overrides.nix", listed),
	);
	let (_, text) = said(&fixture, &remove);
	assert!(!text.contains("was deleted"), "{text}");
	assert!(!module.exists());

	// A change that fails takes the module it wrote back again.
	let text = home("./noxios-settings-home-overrides.nix", listed);
	fixture.write("config/home.nix", &text);
	let mut permissions = std::fs::metadata(fixture.path("config/home.nix"))
		.unwrap()
		.permissions();
	permissions.set_readonly(true);
	std::fs::set_permissions(fixture.path("config/home.nix"), permissions).unwrap();
	fixture.fails(&remove);
	assert!(!module.exists());
	assert_eq!(
		std::fs::read_to_string(fixture.path("config/home.nix")).unwrap(),
		text
	);
}

#[test]
fn only_a_script_that_always_starts_one_program_is_a_wrapper() {
	let mut fixture = Fixture::new();
	let store = fixture.path("root/nix/store");
	let other = store.join("aaaa-other-1.0/bin/other").display().to_string();
	fixture.script("root/nix/store/aaaa-other-1.0/bin/other", "echo other");
	fixture.set("NIX_STORE_DIR", store.display().to_string());
	fixture.set(
		"PATH",
		store.join("bbbb-finder-1.0/bin").display().to_string(),
	);
	let file = "root/nix/store/bbbb-finder-1.0/bin/finder";
	let wraps =
		|fixture: &Fixture| fixture.json(&["why", "--json", "finder"])["path"][0]["wraps"].clone();
	for (what, body) in [
		(
			"a branch",
			format!("if [ -n \"$X\" ]; then\n\texec echo no\nfi\nexec {other} \"$@\"\n"),
		),
		(
			"a branch at the end",
			format!("echo finder\nif [ -n \"$X\" ]; then\nexec {other} \"$@\"\nfi\n"),
		),
		("its own arguments", format!("exec {other} --version\n")),
		("a comment", format!("echo finder\n# exec {other} \"$@\"\n")),
	] {
		fixture.script(file, &body);
		assert_eq!(wraps(&fixture), serde_json::json!([]), "{what}");
	}
	// Python, with the line in a string.
	fixture.write(
		file,
		&format!("#!/usr/bin/env python3\nprint(\"\"\"\nexec {other} \"$@\"\n\"\"\")\n"),
	);
	assert_eq!(wraps(&fixture), serde_json::json!([]));
	for body in [
		format!("exec \"{other}\" \"$@\"\n"),
		format!("exec -a \"finder\" \"{other}\"  \"$@\" \n"),
		format!("export A=1\nexec -a \"$0\" \"{other}\" --flag \"$@\"\n"),
	] {
		fixture.script(file, &body);
		assert_eq!(wraps(&fixture), serde_json::json!([other]), "{body}");
	}
}

#[test]
fn a_security_wrapper_is_followed_to_the_program_it_was_built_for() {
	let mut fixture = Fixture::new();
	let store = fixture.path("root/nix/store");
	let at = |name: &str| store.join(name).display().to_string();
	let program = at("aaaa-finder-1.0/bin/finder");
	let copy = at("bbbb-security-wrapper-finder-x86_64-unknown-linux-musl/bin/security-wrapper");
	let built = format!("\u{7f}ELF\0{}\0{program}\0", at("cccc-other-1.0"));
	fixture.script("root/nix/store/aaaa-finder-1.0/bin/finder", "echo finder");
	fixture.write(
		"root/nix/store/bbbb-security-wrapper-finder-x86_64-unknown-linux-musl/bin/security-wrapper",
		&built,
	);
	fixture.write(
		"root/nix/store/dddd-unit-script/bin/start",
		&format!("#!/bin/sh\nwrapperDir=$(mktemp)\ncp {copy} \"$wrapperDir/finder\"\n"),
	);
	fixture.write(
		"root/run/current-system/etc/systemd/system/suid-sgid-wrappers.service",
		&format!(
			"[Service]\nExecStart={} \n",
			at("dddd-unit-script/bin/start")
		),
	);
	fixture.script("root/run/wrappers/bin/finder", "");
	fixture.link(&program, "root/run/current-system/sw/bin/finder");
	let wrapper = fixture.path("root/run/wrappers/bin/finder");
	std::fs::write(&wrapper, &built).unwrap();
	fixture.set("NIX_STORE_DIR", store.display().to_string());
	fixture.set(
		"PATH",
		format!(
			"{}:{}",
			fixture.path("root/run/wrappers/bin").display(),
			fixture.path("root/run/current-system/sw/bin").display()
		),
	);
	let answer = fixture.json(&["why", "--json", "finder"]);
	assert_eq!(
		answer["path"][0]["wraps"],
		serde_json::json!([program]),
		"{answer}"
	);
	// The package it belongs to is explained too.
	assert_eq!(answer["providers"][0]["kind"], "system", "{answer}");

	// One that another system made is not guessed at.
	std::fs::write(&wrapper, format!("{built} ")).unwrap();
	let text = fixture.ok(&["why", "finder"]);
	assert!(
		text.contains("a wrapper, and what it starts could not be determined"),
		"{text}"
	);
}

#[test]
fn why_reads_the_forms_of_a_list_and_says_which_parts_it_did_not_read() {
	let fixture = Fixture::new();
	let why = |more: &[&str]| {
		said(
			&fixture,
			&[&["--target", "home-manager", "why", "orphan"][..], more].concat(),
		)
	};
	let home = fixture.path("config/home.nix").display().to_string();
	fixture.write(
		"config/tools.nix",
		"{ pkgs, ... }:\n{\n\thome.packages = [ pkgs.orphan ];\n}\n",
	);
	let tools = fixture.path("config/tools.nix").display().to_string();
	for (text, at) in [
		(
			"{ pkgs, ... }: { home.packages = [ (pkgs.orphan) ]; }",
			&home,
		),
		(
			"{ pkgs, ... }: { home.packages = [ (pkgs.orphan.overrideAttrs (_: { })) ]; }",
			&home,
		),
		(
			"{ pkgs, ... }: { home.packages = builtins.attrValues { inherit (pkgs) orphan; }; }",
			&home,
		),
		(
			"{ pkgs, ... }: let mine = with pkgs; [ orphan ]; in { home.packages = mine ++ [ pkgs.viewer ]; }",
			&home,
		),
		("{ pkgs, ... }: { imports = [ ./tools.nix ]; }", &tools),
	] {
		fixture.write("config/home.nix", text);
		let (found, said) = why(&[]);
		assert!(found && said.contains(at.as_str()), "{text}: {said}");
		assert!(!said.contains("not found"), "{text}: {said}");
	}
	// Whatever is computed is named, and nothing is said to be absent.
	for (text, named) in [
		(
			"{ pkgs, ... }: { home.packages = map (name: pkgs.${name}) [ \"orphan\" ]; }",
			"home.packages",
		),
		(
			"{ pkgs, ... }: { home.packages = import ./list.nix pkgs; }",
			"home.packages",
		),
		(
			"{ pkgs, ... }: { imports = [ (./. + \"/x.nix\") ]; }",
			"imports",
		),
		(
			"{ pkgs, ... }: { home.packages = [ (pkgs.writeShellScriptBin \"x\" \"${pkgs.orphan}/bin/orphan\") ]; }",
			"which has the name you asked for",
		),
		(
			"{ pkgs, ... }: { imports = [ ./absent.nix ]; }",
			"absent.nix",
		),
	] {
		fixture.write("config/home.nix", text);
		let (found, said) = why(&[]);
		assert!(!found, "{text}: {said}");
		assert!(
			said.contains("part of your configuration could not be read"),
			"{text}: {said}"
		);
		assert!(said.contains(named), "{text}: {said}");
		assert!(said.contains("why orphan --evaluate"), "{text}: {said}");
		assert_eq!(
			fixture.json_of_failure(&["why", "--json", "orphan"])["incomplete"],
			true,
			"{text}"
		);
	}
	// Only a configuration that was read as a whole can miss it.
	fixture.write(
		"config/home.nix",
		"{ pkgs, ... }: { home.packages = [ pkgs.viewer ]; }",
	);
	let (found, said) = why(&[]);
	assert!(
		!found && said.contains("your configuration does not name it"),
		"{said}"
	);
	assert!(said.contains("noxi settings provides orphan"), "{said}");
	// Evaluating one target says nothing about what the other one has.
	fixture.write(
		"config/flake.nix",
		&format!(
			"{{ inputs.nixpkgs.url = \"path:{0}\"; outputs = _: let pkgs = import {0} {{ system = \"{1}\"; }}; made = rec {{ inherit pkgs; config.home.packages = [ pkgs.viewer ]; options.home.packages = {{ value = config.home.packages; definitionsWithLocations = [ ]; }}; }}; in {{ homeConfigurations.tester = made; }}; }}\n",
			fixture.path("nixpkgs").display(),
			fixture.system()
		),
	);
	let computed = "{ pkgs, ... }: { imports = [ (./. + \"/x.nix\") ]; }";
	fixture.write("config/home.nix", computed);
	let (_, said) = why(&["--evaluate"]);
	assert!(
		said.contains("your configuration does not name it"),
		"{said}"
	);
	for text in [computed, "{ programs.orphan.enable = true; }"] {
		fixture.write("config/configuration.nix", text);
		let (_, said) = why(&["--evaluate"]);
		assert!(
			said.contains("part of your configuration could not be read")
				&& said.contains("configuration.nix:1")
				&& said.contains("Only homeConfigurations.tester was evaluated"),
			"{text}: {said}"
		);
	}
	// An evaluation that fails answers nothing.
	fixture.write(
		"config/flake.nix",
		"{ inputs.nixpkgs.url = \"nixpkgs\"; outputs = _: { homeConfigurations.tester = throw \"broken\"; }; }\n",
	);
	let (_, said) = why(&["--evaluate"]);
	assert!(
		said.contains("part of your configuration could not be read"),
		"{said}"
	);
}
