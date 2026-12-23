//! `noxi inputs`: ambient inputs, duplicated inputs and releases of flakes,
//! on local fixtures without a network.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{Fixture, fails, ok, text};
use serde_json::Value;

fn run(fixture: &Fixture, env: &[(&str, &str)], args: &[&str]) -> Output {
	fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
		.envs(env.iter().copied())
		.args(args)
		.output()
		.unwrap()
}

#[track_caller]
fn parse(output: &Output) -> Value {
	serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
		panic!(
			"{error}\nstdout: {}\nstderr: {}",
			text(&output.stdout),
			text(&output.stderr)
		)
	})
}

fn write(path: &Path, contents: &str) {
	fs::create_dir_all(path.parent().unwrap()).unwrap();
	fs::write(path, contents).unwrap();
}

fn git(dir: &Path, args: &[&str]) -> String {
	ok(Command::new("git")
		.current_dir(dir)
		.args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
		.args(args)
		.env("GIT_CONFIG_GLOBAL", "/dev/null")
		.env("GIT_CONFIG_NOSYSTEM", "1")
		.output()
		.unwrap())
}

/// A Git repository below the fixture.
struct Repo(PathBuf);

impl Repo {
	fn new(fixture: &Fixture, name: &str) -> Self {
		let dir = fixture.path(name);
		fs::create_dir_all(&dir).unwrap();
		git(&dir, &["init", "-q", "-b", "main"]);
		Self(dir)
	}

	/// Commit `files` and return the revision.
	fn commit(&self, files: &[(&str, &str)]) -> String {
		for (name, contents) in files {
			write(&self.0.join(name), contents);
		}
		git(&self.0, &["add", "-A"]);
		git(
			&self.0,
			&["commit", "-q", "--allow-empty", "-m", "a version"],
		);
		git(&self.0, &["rev-parse", "HEAD"])
	}

	fn branch(&self, name: &str) {
		git(&self.0, &["branch", "-f", name]);
	}

	fn url(&self) -> String {
		format!("git+file://{}", self.0.display())
	}
}

/// The entries of one kind in an ambient report, by name.
fn used<'a>(report: &'a Value, kind: &str, name: &str) -> Option<&'a Value> {
	report["uses"]
		.as_array()
		.unwrap_or_else(|| panic!("{report}"))
		.iter()
		.find(|entry| entry["kind"] == kind && entry["name"] == name)
}

const SECRET: &str = "correct-horse-battery";

/// A project whose expression uses some ambient inputs and only mentions
/// others.
fn ambient_project(fixture: &Fixture) -> (String, String) {
	write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
	write(&fixture.path("project/own.nix"), "\"own\"");
	write(&fixture.path("outside/data"), "outside\n");
	write(
		&fixture.path("trees/pkgs/default.nix"),
		"{ name = \"pkgs\"; }",
	);
	let outside = fixture.path("outside/data").display().to_string();
	write(
		&fixture.path("project/default.nix"),
		&format!(
			"{{
	pkgs = (import <pkgs>).name;
	own = import ./own.nix;
	set = builtins.stringLength (builtins.getEnv \"NOXI_TEST_SECRET\");
	unset = builtins.getEnv \"NOXI_TEST_UNSET\";
	system = builtins.currentSystem;
	data = builtins.readFile {outside};
	missing = builtins.pathExists {outside}.none;
	never = if false then builtins.getEnv \"NOXI_TEST_NEVER\" + toString builtins.currentTime else null;
}}"
		),
	);
	(
		outside,
		format!("pkgs={}", fixture.path("trees/pkgs").display()),
	)
}

const EVAL: &[&str] = &["--", "eval", "--json", "--file", "default.nix"];

fn ambient(fixture: &Fixture, env: &[(&str, &str)], flags: &[&str], command: &[&str]) -> Output {
	let mut args = vec!["inputs", "ambient"];
	args.extend(flags);
	args.extend(command);
	run(fixture, env, &args)
}

#[test]
fn ambient_inputs_are_those_the_evaluation_used() {
	let fixture = Fixture::new();
	let (outside, path) = ambient_project(&fixture);
	let env = [("NIX_PATH", path.as_str()), ("NOXI_TEST_SECRET", SECRET)];
	let output = ambient(&fixture, &env, &["--json"], EVAL);
	let report = parse(&output);
	assert!(output.status.success(), "{report}");

	let lookup = used(&report, "lookup", "pkgs").unwrap();
	assert_eq!(lookup["entry"], path.as_str());
	assert!(
		lookup["resolved"].as_str().unwrap().ends_with("trees/pkgs"),
		"{lookup}"
	);
	assert_eq!(used(&report, "env", "NIX_PATH").unwrap()["set"], true);
	assert_eq!(
		used(&report, "env", "NOXI_TEST_SECRET").unwrap()["set"],
		true
	);
	assert_eq!(
		used(&report, "env", "NOXI_TEST_UNSET").unwrap()["set"],
		false
	);
	assert_eq!(
		used(&report, "builtin", "currentSystem").unwrap()["resolved"],
		"x86_64-linux"
	);
	let file = used(&report, "file", &outside).unwrap();
	assert_eq!(file["found"], true);
	let missing = used(&report, "file", &format!("{outside}.none")).unwrap();
	assert_eq!(missing["found"], false);
	// What was only mentioned, and what belongs to the project.
	assert!(used(&report, "env", "NOXI_TEST_NEVER").is_none());
	assert!(used(&report, "builtin", "currentTime").is_none());
	assert!(!report["uses"].to_string().contains("own.nix"), "{report}");
	assert!(!text(&output.stdout).contains(SECRET));
	assert!(!text(&output.stdout).contains("digest\":\"hmac"));

	assert_eq!(report["settings"]["system"], "x86_64-linux");
	let mut command = EVAL.to_vec();
	command.extend(["--option", "eval-system", "aarch64-linux"]);
	let other = parse(&ambient(&fixture, &env, &["--json"], &command));
	assert_eq!(other["settings"]["eval-system"], "aarch64-linux");
	assert_eq!(
		used(&other, "builtin", "currentSystem").unwrap()["resolved"],
		"aarch64-linux"
	);

	let shown = ok(ambient(&fixture, &env, &[], EVAL));
	assert!(shown.contains("NOXI_TEST_SECRET (set)"), "{shown}");
	assert!(
		shown.contains("builtins.currentSystem = x86_64-linux"),
		"{shown}"
	);
	assert!(!shown.contains(SECRET), "{shown}");
	let shown = ok(ambient(&fixture, &env, &["--show-values"], EVAL));
	assert!(shown.contains(SECRET), "{shown}");
}

#[test]
fn pure_evaluation_hides_the_environment_and_says_so() {
	let fixture = Fixture::new();
	write(
		&fixture.path("project/flake.nix"),
		"{ outputs = _: { value = builtins.getEnv \"NOXI_TEST_SECRET\"; }; }",
	);
	let output = ambient(
		&fixture,
		&[("NOXI_TEST_SECRET", SECRET)],
		&["--json"],
		&["--", "eval", "--json", "path:.#value"],
	);
	let report = parse(&output);
	assert!(
		used(&report, "env", "NOXI_TEST_SECRET").is_none(),
		"{report}"
	);
	assert_eq!(report["hidden"], serde_json::json!(["NOXI_TEST_SECRET"]));
	let output = ambient(
		&fixture,
		&[("NOXI_TEST_SECRET", SECRET)],
		&["--json"],
		&["--", "eval", "--impure", "--json", "path:.#value"],
	);
	let report = parse(&output);
	assert!(
		used(&report, "env", "NOXI_TEST_SECRET").is_some(),
		"{report}"
	);
	assert_eq!(report["hidden"], serde_json::json!([]));
}

#[test]
fn registries_and_unlocked_fetches_are_ambient() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	write(&fixture.path("tree/top/default.nix"), "1");
	ok(Command::new("tar")
		.arg("-czf")
		.arg(fixture.path("tree.tar.gz"))
		.arg("-C")
		.arg(fixture.path("tree"))
		.arg("top")
		.output()
		.unwrap());
	let fetch = |hash: &str| {
		format!("import (builtins.fetchTarball {{ url = \"{url}/tree.tar.gz\"; {hash} }})")
	};
	let hash = ok(fixture.noxi(&["hash", "path", &fixture.path("tree/top").to_string_lossy()]));
	for (hash, locked) in [
		(String::new(), false),
		(format!("sha256 = \"{hash}\";"), true),
	] {
		let expression = fetch(&hash);
		let report = parse(&ambient(
			&fixture,
			&[],
			&["--json"],
			&["--", "eval", "--impure", "--expr", &expression],
		));
		assert_eq!(report["succeeded"], true, "{report}");
		let fetches: Vec<&Value> = report["uses"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|entry| entry["kind"] == "fetch")
			.collect();
		assert_eq!(fetches.len(), usize::from(!locked), "{report}");
	}

	write(
		&fixture.path("thing/flake.nix"),
		"{ outputs = _: { value = 1; }; }",
	);
	write(
		&fixture.path("home/.config/nix/registry.json"),
		&format!(
			"{{\"version\":2,\"flakes\":[{{\"from\":{{\"type\":\"indirect\",\"id\":\"thing\"}},\"to\":{{\"type\":\"path\",\"path\":\"{}\"}}}}]}}",
			fixture.path("thing").display()
		),
	);
	let report = parse(&ambient(
		&fixture,
		&[],
		&["--json"],
		&["--", "eval", "thing#value"],
	));
	assert_eq!(report["succeeded"], true, "{report}");
	let entry = report["uses"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["kind"] == "registry")
		.unwrap_or_else(|| panic!("{report}"));
	assert_eq!(entry["registry"], "user");
	assert!(
		entry["resolved"].as_str().unwrap().contains("/thing"),
		"{entry}"
	);
	// The flake itself has no revision or hash, so its contents can differ.
	let fetch = used(
		&report,
		"fetch",
		&format!("path:{}", fixture.path("thing").display()),
	)
	.unwrap_or_else(|| panic!("{report}"));
	assert!(
		fetch["resolved"].as_str().unwrap().contains("narHash="),
		"{fetch}"
	);
}

#[test]
fn a_link_out_of_the_project_is_followed() {
	let fixture = Fixture::new();
	write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
	write(&fixture.path("outside/data"), "outside\n");
	std::os::unix::fs::symlink(fixture.path("outside/data"), fixture.path("project/link")).unwrap();
	write(
		&fixture.path("project/default.nix"),
		"builtins.readFile ./link",
	);
	let report = parse(&ambient(&fixture, &[], &["--json"], EVAL));
	assert!(
		used(
			&report,
			"file",
			&fixture.path("outside/data").display().to_string()
		)
		.is_some(),
		"{report}"
	);
}

#[test]
fn reports_are_compared_by_what_can_be_known() {
	let fixture = Fixture::new();
	let (outside, path) = ambient_project(&fixture);
	let key = fixture.path("key").display().to_string();
	fs::write(&key, [7u8; 32]).unwrap();
	let other_key = fixture.path("other-key").display().to_string();
	fs::write(&other_key, [8u8; 32]).unwrap();
	let save = |name: &str, secret: &str, flags: &[&str]| {
		let env = [("NIX_PATH", path.as_str()), ("NOXI_TEST_SECRET", secret)];
		let mut all = vec!["--json"];
		all.extend(flags);
		let report = ok(ambient(&fixture, &env, &all, EVAL));
		assert!(!report.contains(secret));
		let file = fixture.path(name).display().to_string();
		fs::write(&file, report).unwrap();
		file
	};
	let compare = |a: &str, b: &str| {
		let output = fixture.noxi(&["inputs", "compare", "--json", a, b]);
		(output.status.code(), parse(&output))
	};
	let result = |report: &Value, name: &str| {
		report["findings"]
			.as_array()
			.unwrap()
			.iter()
			.find(|finding| finding["name"] == name)
			.map(|finding| finding["result"].as_str().unwrap().to_owned())
	};
	let keyed = save("a", SECRET, &["--key-file", &key]);
	let (_, report) = compare(&keyed, &save("b", SECRET, &["--key-file", &key]));
	assert_eq!(result(&report, "NOXI_TEST_SECRET"), None, "{report}");
	assert_eq!(report["differ"], false);
	fs::write(&outside, "changed\n").unwrap();
	let (code, report) = compare(&keyed, &save("c", "another-secret", &["--key-file", &key]));
	assert_eq!(code, Some(1));
	assert_eq!(
		result(&report, "NOXI_TEST_SECRET").as_deref(),
		Some("differs")
	);
	assert_eq!(result(&report, &outside).as_deref(), Some("differs"));
	assert_eq!(result(&report, "currentSystem"), None);
	// Nothing is claimed about values that were not recorded, or were with
	// different keys.
	for other in [
		save("d", "another-secret", &[]),
		save("e", "another-secret", &["--key-file", &other_key]),
	] {
		let (code, report) = compare(&keyed, &other);
		assert_eq!(code, Some(2), "{report}");
		assert_eq!(
			result(&report, "NOXI_TEST_SECRET").as_deref(),
			Some("not comparable")
		);
	}
	fs::write(fixture.path("not-a-report"), "{}").unwrap();
	let file = fixture.path("not-a-report").display().to_string();
	let error = fails(fixture.noxi(&["inputs", "compare", &keyed, &file]));
	assert!(error.contains("is not a report"), "{error}");
}

#[test]
fn a_failed_command_gives_a_partial_report() {
	let fixture = Fixture::new();
	let expression = "builtins.seq (builtins.getEnv \"NOXI_TEST_UNSET\") (builtins.seq (throw \"no\") (builtins.getEnv \"NOXI_TEST_NEVER\"))";
	let command = ["--", "eval", "--impure", "--expr", expression];
	let output = ambient(&fixture, &[], &["--json"], &command);
	assert_eq!(output.status.code(), Some(1));
	let report = parse(&output);
	assert_eq!(report["succeeded"], false);
	assert!(used(&report, "env", "NOXI_TEST_UNSET").is_some());
	assert!(used(&report, "env", "NOXI_TEST_NEVER").is_none());
	let output = ambient(&fixture, &[], &[], &command);
	assert!(text(&output.stdout).contains("the command failed"));

	// An error can repeat the value of a variable.
	let expression = "throw (\"bad \" + builtins.getEnv \"NOXI_TEST_SECRET\")";
	let command = ["--", "eval", "--impure", "--expr", expression];
	for flags in [&[][..], &["--json"]] {
		let output = ambient(&fixture, &[("NOXI_TEST_SECRET", SECRET)], flags, &command);
		let shown = text(&output.stdout) + &text(&output.stderr);
		assert!(!shown.contains(SECRET), "{shown}");
		assert!(
			shown.contains("bad <value of $NOXI_TEST_SECRET>"),
			"{shown}"
		);
	}

	let error = fails(ambient(&fixture, &[], &[], &["--", "run", "x"]));
	assert!(error.contains("give one of these commands"), "{error}");
	fs::write(fixture.path("short"), "short").unwrap();
	let short = fixture.path("short").display().to_string();
	let error = fails(ambient(&fixture, &[], &["--key-file", &short], &command));
	assert!(error.contains("at least 16"), "{error}");
}

/// A derivation that is only evaluated.
fn package(name: &str, value: &str) -> String {
	format!(
		"derivation {{ name = \"{name}\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; value = {value}; }}"
	)
}

/// A flake with `base` locked at two revisions: its own, and an older one
/// for each of three inputs. `idle` does not use it, `uses` does, and
/// `needs` only works with the old one.
struct Duplicates {
	fixture: Fixture,
}

impl Duplicates {
	fn new() -> Self {
		let fixture = Fixture::new();
		let base = Repo::new(&fixture, "base");
		let old = base.commit(&[(
			"flake.nix",
			"{ outputs = _: { version = \"old\"; removed = \"was here\"; }; }",
		)]);
		base.commit(&[("flake.nix", "{ outputs = _: { version = \"new\"; }; }")]);
		let mut inputs = String::new();
		for (name, value) in [
			("idle", "\"nothing\""),
			("uses", "base.version"),
			("needs", "base.removed"),
		] {
			let repo = Repo::new(&fixture, name);
			repo.commit(&[(
				"flake.nix",
				&format!(
					"{{ inputs.base.url = \"{}?rev={old}\"; outputs = {{ self, base }}: {{ package = {}; }}; }}",
					base.url(),
					package(name, value)
				),
			)]);
			inputs.push_str(&format!("    {name}.url = \"{}\"; # {name}\n", repo.url()));
		}
		write(
			&fixture.path("project/flake.nix"),
			&format!(
				"{{\n  # My inputs.\n  inputs = {{\n    base.url = \"{}\";\n{inputs}  }};\n\n  outputs = {{ self, ... }}@inputs: {{\n    packages.x86_64-linux = {{\n      idle = inputs.idle.package;\n      uses = inputs.uses.package;\n      needs = inputs.needs.package;\n      own = {};\n    }};\n  }};\n}}\n",
				base.url(),
				package("own", "\"${self}\"")
			),
		);
		let result = Self { fixture };
		git(&result.project(), &["init", "-q", "-b", "main"]);
		git(&result.project(), &["add", "-A"]);
		ok(result.fixture.noxi(&["flake", "lock"]));
		git(&result.project(), &["add", "-A"]);
		result
	}

	fn project(&self) -> PathBuf {
		self.fixture.path("project")
	}

	fn read(&self, name: &str) -> String {
		fs::read_to_string(self.project().join(name)).unwrap()
	}

	fn report(&self, args: &[&str]) -> (Option<i32>, Value) {
		let mut all = vec!["inputs", "duplicates", "--json"];
		all.extend(args);
		let output = self.fixture.noxi(&all);
		(output.status.code(), parse(&output))
	}
}

fn candidate<'a>(report: &'a Value, input: &str) -> &'a Value {
	report["candidates"]
		.as_array()
		.unwrap_or_else(|| panic!("{report}"))
		.iter()
		.find(|candidate| candidate["input"] == input)
		.unwrap_or_else(|| panic!("{report}"))
}

#[test]
fn duplicates_are_shared_only_as_far_as_they_were_tested() {
	let flake = Duplicates::new();
	let (source, lock) = (flake.read("flake.nix"), flake.read("flake.lock"));

	let (code, report) = flake.report(&[]);
	assert_eq!(code, Some(0), "{report}");
	let groups = report["groups"].as_array().unwrap();
	assert_eq!(groups.len(), 1, "{report}");
	assert_eq!(groups[0]["versions"], 2);
	assert_eq!(groups[0]["nodes"].as_array().unwrap().len(), 4);
	assert_eq!(groups[0]["nodes"][0]["input"], "base");
	for name in ["idle", "uses", "needs"] {
		let candidate = candidate(&report, &format!("{name}/base"));
		assert_eq!(candidate["follows"], "base");
		assert_eq!(candidate["test"]["result"], "not tested");
		assert_eq!(
			candidate["edit"],
			format!("inputs.{name}.inputs.base.follows = \"base\";")
		);
	}
	let shown = ok(flake.fixture.noxi(&["inputs", "duplicates"]));
	assert!(shown.contains("not tested"), "{shown}");
	assert!(!shown.contains("safe"), "{shown}");

	let (code, report) = flake.report(&["--test"]);
	assert_eq!(code, Some(0), "{report}");
	// `own` depends on the source of the flake, which the edit changes. That
	// is not an effect of sharing.
	assert_eq!(
		candidate(&report, "idle/base")["test"]["result"],
		"evaluates, derivations unchanged",
		"{report}"
	);
	let uses = &candidate(&report, "uses/base")["test"];
	assert_eq!(uses["result"], "evaluates, derivations change");
	assert_eq!(
		uses["changed"],
		serde_json::json!([".packages.x86_64-linux.uses"])
	);
	let needs = &candidate(&report, "needs/base")["test"];
	assert_eq!(needs["result"], "does not evaluate");
	assert!(
		needs["error"].as_str().unwrap().contains("removed"),
		"{needs}"
	);
	assert_eq!(
		report["together"]["inputs"],
		serde_json::json!(["idle/base", "uses/base"])
	);
	assert_eq!(
		(flake.read("flake.nix"), flake.read("flake.lock")),
		(source.clone(), lock.clone())
	);

	// Only the edit without an effect is written.
	let (code, report) = flake.report(&["--test", "--apply"]);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["applied"]["written"], true, "{report}");
	let edited = flake.read("flake.nix");
	let added = "    idle.inputs.base.follows = \"base\";\n";
	assert_eq!(edited.replace(added, ""), source);
	assert!(edited.contains(&format!("# idle\n{added}")), "{edited}");
	let lock = flake.read("flake.lock");
	ok(flake
		.fixture
		.noxi(&["flake", "lock", "--no-update-lock-file"]));
	assert_eq!(flake.read("flake.lock"), lock);

	let (code, report) = flake.report(&["--apply-changed", "packages.x86_64-linux.uses"]);
	// The edit for `needs` leaves the named output alone and breaks another.
	assert_eq!(
		candidate(&report, "needs/base")["test"]["result"],
		"does not evaluate",
		"{report}"
	);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["applied"]["written"], true, "{report}");
	let (_, report) = flake.report(&[]);
	let left: Vec<&Value> = report["candidates"]
		.as_array()
		.unwrap()
		.iter()
		.map(|candidate| &candidate["input"])
		.collect();
	assert_eq!(left, ["needs/base"]);
	assert!(!flake.read("flake.nix").contains("needs.inputs"));
}

#[test]
fn sharing_that_cannot_be_tested_is_not_offered() {
	let flake = Duplicates::new();
	let error = fails(flake.fixture.noxi(&["inputs", "duplicates", "--apply"]));
	assert!(error.contains("tested"), "{error}");

	let before = flake.read("flake.nix");
	let (code, report) = flake.report(&["--apply", "packages.x86_64-linux.absent"]);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(report["applied"]["written"], false);
	assert!(
		report["applied"]["error"]
			.as_str()
			.unwrap()
			.contains("absent does not evaluate"),
		"{report}"
	);
	assert_eq!(flake.read("flake.nix"), before);

	// Inputs that are computed cannot be edited, so nothing is claimed.
	let computed = before.replace("inputs = {\n", "inputs = rec {\n");
	fs::write(flake.project().join("flake.nix"), &computed).unwrap();
	let (code, report) = flake.report(&["--test", "--apply"]);
	assert_eq!(code, Some(1), "{report}");
	assert!(
		candidate(&report, "idle/base")["test"]["reason"]
			.as_str()
			.unwrap()
			.contains("recursive"),
		"{report}"
	);
	assert_eq!(flake.read("flake.nix"), computed);

	fs::remove_file(flake.project().join("flake.lock")).unwrap();
	let error = fails(flake.fixture.noxi(&["inputs", "duplicates"]));
	assert!(error.contains("noxi flake lock"), "{error}");
}

/// Repositories that look like Nixpkgs and Home Manager, with branches whose
/// names do not always tell the release, and a flake that combines them.
struct Releases {
	fixture: Fixture,
}

impl Releases {
	fn new(home_manager: &str) -> Self {
		let fixture = Fixture::new();
		let nixpkgs = Repo::new(&fixture, "nixpkgs");
		for release in ["25.05", "25.11"] {
			nixpkgs.commit(&[
				("flake.nix", "{ outputs = _: { lib = import ./lib; }; }"),
				("lib/default.nix", "{ trivial = import ./trivial.nix; }"),
				(
					"lib/trivial.nix",
					&format!("{{ release = \"{release}\"; }}"),
				),
				("pkgs/top-level/all-packages.nix", "{ }"),
			]);
			nixpkgs.branch(&format!("nixos-{release}"));
		}
		let home = Repo::new(&fixture, "home");
		for (branch, release, module) in [
			("release-25.05", "25.05", "\"works\""),
			("release-24.11", "25.05", "\"works\""),
			("release-25.11", "25.11", "\"works\""),
		] {
			home.commit(&[
				(
					"flake.nix",
					&format!("{{ inputs.nixpkgs.url = \"{}?ref=nixos-25.05\"; outputs = {{ self, nixpkgs }}: {{ module = {module}; }}; }}", nixpkgs.url()),
				),
				("modules/home-environment.nix", "{ }"),
				("modules/misc/version.nix", "{ }"),
				(
					"release.json",
					&format!("{{ \"release\": \"{release}\", \"isReleaseBranch\": true }}"),
				),
			]);
			home.branch(branch);
		}
		write(
			&fixture.path("project/flake.nix"),
			&format!(
				"{{\n  inputs.packages.url = \"{}?ref=nixos-25.11\";\n  # The home configuration.\n  inputs.hm = {{ url = \"{}?ref={home_manager}\"; }};\n\n  outputs = {{ self, packages, hm }}: {{\n    nixosConfigurations.host = {{\n      pkgs.lib = packages.lib;\n      config.system.stateVersion = \"24.05\";\n      config.system.build.toplevel = {};\n      config.home-manager.users.me.home = {{\n        stateVersion = \"24.05\";\n        version.release = (builtins.fromJSON (builtins.readFile \"${{hm}}/release.json\")).release;\n      }};\n    }};\n    nixosConfigurations.broken = throw \"broken\";\n  }};\n}}\n",
				nixpkgs.url(),
				home.url(),
				package("host", "hm.module")
			),
		);
		let result = Self { fixture };
		ok(result.fixture.noxi(&["flake", "lock", "path:."]));
		result
	}

	fn report(&self, args: &[&str]) -> (Option<i32>, Value) {
		let mut all = vec!["inputs", "releases", "--json", "--flake", "path:."];
		all.extend(args);
		let output = self.fixture.noxi(&all);
		(output.status.code(), parse(&output))
	}

	fn source(&self) -> String {
		fs::read_to_string(self.fixture.path("project/flake.nix")).unwrap()
	}
}

const HOST: &str = "nixosConfigurations.host";

#[test]
fn releases_are_read_from_the_sources() {
	// The branch is called 24.11, and its source is 25.05.
	let flake = Releases::new("release-24.11");
	let (code, report) = flake.report(&[]);
	assert_eq!(code, Some(2), "{report}");
	assert_eq!(report["mismatch"], Value::Null);
	let source = |input: &str| {
		report["sources"]
			.as_array()
			.unwrap()
			.iter()
			.find(|source| source["input"] == input)
			.unwrap_or_else(|| panic!("{report}"))
	};
	assert_eq!(source("hm")["kind"], "home-manager");
	assert_eq!(source("hm")["release"], "25.05");
	assert_eq!(source("packages")["kind"], "nixpkgs");
	assert_eq!(source("packages")["release"], "25.11");
	// Its own Nixpkgs matches, and which one is used is not known yet.
	assert_eq!(report["homeManagerInputs"][0]["result"], "no mismatch");
	assert_eq!(
		report["availableConfigurations"],
		serde_json::json!(["nixosConfigurations.broken", HOST])
	);
	let shown = text(
		&flake
			.fixture
			.noxi(&["inputs", "releases", "--flake", "path:."])
			.stdout,
	);
	assert!(shown.contains("is not known"), "{shown}");

	let (code, report) = flake.report(&[HOST]);
	assert_eq!(code, Some(1));
	assert_eq!(report["mismatch"], true);
	let host = &report["configurations"][HOST];
	assert_eq!(host["nixpkgsRelease"], "25.11");
	assert_eq!(host["homes"][0]["homeManagerRelease"], "25.05");
	assert_eq!(host["homes"][0]["result"], "mismatch");
	assert_eq!(host["stateVersion"], "24.05");

	let (code, report) = flake.report(&["nixosConfigurations.broken"]);
	assert_eq!(code, Some(2));
	assert_eq!(report["mismatch"], Value::Null);
	assert!(
		report["configurations"]["nixosConfigurations.broken"]["error"]
			.as_str()
			.unwrap()
			.contains("broken")
	);
}

#[test]
fn a_migration_is_tried_before_it_is_offered() {
	let flake = Releases::new("release-24.11");
	let before = flake.source();
	let (code, report) = flake.report(&["--migrate", HOST]);
	assert_eq!(code, Some(0), "{report}");
	let migration = &report["migration"];
	assert_eq!(migration["input"], "hm");
	assert_eq!(migration["release"], "25.11");
	assert!(
		migration["to"]
			.as_str()
			.unwrap()
			.ends_with("?ref=release-25.11"),
		"{migration}"
	);
	assert_eq!(
		migration["configurations"][HOST]["homes"][0]["result"],
		"no mismatch"
	);
	assert_eq!(flake.source(), before);

	let (code, report) = flake.report(&["--migrate", "--apply", HOST]);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["applied"]["written"], true);
	assert_eq!(
		flake.source(),
		before.replace("release-24.11", "release-25.11")
	);
	let (code, report) = flake.report(&[HOST]);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["configurations"][HOST]["stateVersion"], "24.05");
	let (code, report) = flake.report(&["--migrate", HOST]);
	assert_eq!(code, Some(1));
	assert!(
		report["migration"]["error"]
			.as_str()
			.unwrap()
			.contains("no mismatch")
	);
}

#[test]
fn a_migration_that_does_not_hold_is_not_written() {
	let flake = Releases::new("release-25.05");
	let before = flake.source();
	let home = format!("git+file://{}", flake.fixture.path("home").display());
	// A branch named after the wanted release that is another one.
	let (code, report) = flake.report(&[
		"--migrate",
		"--apply",
		"--url",
		&format!("{home}?ref=release-24.11"),
		HOST,
	]);
	assert_eq!(code, Some(1), "{report}");
	assert!(report["migration"]["to"].is_null());
	assert!(
		report["migration"]["rejected"][0]["reason"]
			.as_str()
			.unwrap()
			.contains("release 25.05, not 25.11"),
		"{report}"
	);
	let (code, report) = flake.report(&[
		"--migrate",
		"--apply",
		"--url",
		&format!("{home}?ref=absent"),
		HOST,
	]);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(flake.source(), before);

	// The other way round: Nixpkgs of the release Home Manager has.
	let (code, report) = flake.report(&["--migrate", "--change", "packages", HOST]);
	assert_eq!(code, Some(0), "{report}");
	assert!(
		report["migration"]["to"]
			.as_str()
			.unwrap()
			.ends_with("?ref=nixos-25.05"),
		"{report}"
	);
	let error =
		fails(
			flake
				.fixture
				.noxi(&["inputs", "releases", "--flake", "path:.", "--migrate"]),
		);
	assert!(error.contains(HOST), "{error}");
}

#[test]
fn every_command_that_is_accepted_can_be_reported_on() {
	let fixture = Fixture::new();
	write(&fixture.path("other/flake.nix"), "{ outputs = _: { }; }");
	write(
		&fixture.path("project/flake.nix"),
		&format!(
			"{{ inputs.other.url = \"path:{}\"; outputs = _: {{ packages.x86_64-linux.default = {}; }}; }}",
			fixture.path("other").display(),
			package("default", "1")
		),
	);
	for command in [
		&["eval", "path:.#default.name"][..],
		&["build", "path:."],
		&["flake", "show", "path:."],
		&["flake", "check", "path:."],
		&["flake", "metadata", "path:."],
	] {
		let mut words = vec!["--"];
		words.extend(command);
		let report = parse(&ambient(&fixture, &[], &["--json"], &words));
		assert_eq!(report["succeeded"], true, "{command:?}: {report}");
		// The input is not locked, and stays so.
		let input = format!("path:{}", fixture.path("other").display());
		assert!(
			used(&report, "fetch", &input).is_some(),
			"{command:?}: {report}"
		);
	}
	assert!(!fixture.path("project/flake.lock").exists());
	assert!(!fixture.path("project/result").exists());
}

/// `env show` evaluates the modules of a standalone project impurely. The
/// Nixpkgs here has just enough of a module system for that.
#[test]
fn a_standalone_environment_can_be_reported_on() {
	let fixture = Fixture::new();
	write(
		&fixture.path("project/source/lib/default.nix"),
		"{
	concatLists = builtins.concatLists;
	concatMap = builtins.concatMap;
	mapAttrsToList = f: set: map (name: f name set.${name}) (builtins.attrNames set);
	optional = condition: value: if condition then [ value ] else [ ];
	evalModules = { modules, ... }: {
		config = import (builtins.elemAt modules (builtins.length modules - 1)) { pkgs = { }; };
	};
}",
	);
	write(
		&fixture.path("project/devenv.yaml"),
		"inputs:\n  nixpkgs: { url: 'path:./source', flake: false }\n  devenv: { follows: nixpkgs }\n",
	);
	write(
		&fixture.path("project/devenv.nix"),
		"_: { packages = [ { name = \"p\" + builtins.getEnv \"NOXI_TEST_SECRET\"; } ]; scripts = { }; }",
	);
	ok(fixture.noxi(&["env", "lock"]));
	let lock = fs::read(fixture.path("project/devenv.lock")).unwrap();
	let env = [("NOXI_TEST_SECRET", SECRET)];
	let output = ambient(&fixture, &env, &["--json"], &["--", "env", "show"]);
	let report = parse(&output);
	assert_eq!(report["succeeded"], true, "{report}");
	assert_eq!(
		used(&report, "env", "NOXI_TEST_SECRET").unwrap()["set"],
		true
	);
	assert!(used(&report, "builtin", "currentSystem").is_some());
	assert_eq!(report["settings"]["system"], "x86_64-linux");
	assert!(!text(&output.stdout).contains(SECRET));
	assert_eq!(fs::read(fixture.path("project/devenv.lock")).unwrap(), lock);
	let error = fails(ambient(
		&fixture,
		&[],
		&["--option", "cores", "1"],
		&["--", "env", "show"],
	));
	assert!(error.contains("takes no flags"), "{error}");
}

#[test]
fn an_unlocked_download_that_changed_is_a_difference() {
	let fixture = Fixture::new();
	let url = fixture.serve();
	let pack = |contents: &str| {
		write(&fixture.path("tree/top/default.nix"), contents);
		ok(Command::new("tar")
			.arg("-czf")
			.arg(fixture.path("tree.tar.gz"))
			.arg("-C")
			.arg(fixture.path("tree"))
			.arg("top")
			.output()
			.unwrap());
	};
	for expression in [
		format!("import (builtins.fetchTarball \"{url}/tree.tar.gz\")"),
		format!("builtins.hashFile \"sha256\" (builtins.fetchurl \"{url}/tree.tar.gz\")"),
	] {
		let save = |name: &str| {
			let report = ok(ambient(
				&fixture,
				&[],
				&["--json", "--option", "tarball-ttl", "0"],
				&["--", "eval", "--impure", "--expr", &expression],
			));
			let file = fixture.path(name).display().to_string();
			fs::write(&file, report).unwrap();
			file
		};
		pack("1");
		let (first, again) = (save("first"), save("again"));
		pack("2");
		let changed = save("changed");
		let compare = |other: &str| {
			fixture
				.noxi(&["inputs", "compare", &first, other])
				.status
				.code()
		};
		assert_eq!(compare(&again), Some(0), "{expression}");
		assert_eq!(compare(&changed), Some(1), "{expression}");
	}
}

#[test]
fn nix_path_is_reported_only_if_it_was_searched() {
	let fixture = Fixture::new();
	let (_, path) = ambient_project(&fixture);
	let tree = fixture.path("trees/pkgs").display().to_string();
	let listed = format!(
		"(import (builtins.findFile [ {{ prefix = \"mine\"; path = \"{tree}\"; }} ] \"mine\")).name"
	);
	for (expression, expected) in [
		(listed.as_str(), false),
		("(import <pkgs>).name", true),
		("builtins.length builtins.nixPath", true),
	] {
		let report = parse(&ambient(
			&fixture,
			&[("NIX_PATH", &path)],
			&["--json"],
			&["--", "eval", "--impure", "--expr", expression],
		));
		assert_eq!(report["succeeded"], true, "{report}");
		assert_eq!(
			used(&report, "env", "NIX_PATH").is_some(),
			expected,
			"{expression}: {report}"
		);
	}
}

#[test]
fn two_partial_reports_are_not_called_the_same() {
	let fixture = Fixture::new();
	let report = ambient(
		&fixture,
		&[],
		&["--json"],
		&["--", "eval", "--expr", "throw \"no\""],
	);
	let file = fixture.path("partial").display().to_string();
	fs::write(&file, &report.stdout).unwrap();
	let output = fixture.noxi(&["inputs", "compare", &file, &file]);
	assert_eq!(output.status.code(), Some(2));
	assert!(text(&output.stdout).contains("covers only part"));
}
