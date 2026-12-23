//! `noxi inputs`: ambient inputs, duplicated inputs and releases of flakes,
//! on local fixtures without a network.
mod common;

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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
	assert_eq!(file["ops"]["read"]["state"], "contents", "{file}");
	let missing = used(&report, "file", &format!("{outside}.none")).unwrap();
	assert_eq!(missing["ops"]["pathExists"]["state"], "missing");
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
	symlink(fixture.path("outside/data"), fixture.path("project/link")).unwrap();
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
	// But not if a value chose the link.
	let output = ok(ambient(
		&fixture,
		&[("NOXI_TEST_SECRET", "nk")],
		&["--json"],
		&[
			"--",
			"eval",
			"--impure",
			"--expr",
			&format!(
				"builtins.readFile ({} + \"/li${{builtins.getEnv \"NOXI_TEST_SECRET\"}}\")",
				fixture.path("project").display()
			),
		],
	));
	assert!(!output.contains("outside/data"), "{output}");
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
	let (code, report) = compare(&keyed, &save("b", SECRET, &["--key-file", &key]));
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(result(&report, "NOXI_TEST_SECRET"), None, "{report}");
	assert_eq!(report["differ"], false);
	assert_eq!(report["complete"], true);
	// What was the same, and by what it is known.
	let same = report["same"].as_array().unwrap();
	let by = |name: &str| same.iter().find(|entry| entry["name"] == name).unwrap()["by"].clone();
	assert_eq!(by("NOXI_TEST_SECRET"), "digest");
	assert_eq!(by("NOXI_TEST_UNSET"), "unset");
	assert_eq!(by("pkgs"), "digest of what was read");
	assert!(
		report["notCompared"]
			.to_string()
			.contains("the project itself"),
		"{report}"
	);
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
	assert!(text(&output.stdout).contains("error: no"), "{output:?}");

	// An error can repeat the value of a variable in any form, so it is left
	// out as a whole.
	let expression = "throw (\"bad \" + builtins.getEnv \"NOXI_TEST_SECRET\")";
	let command = ["--", "eval", "--impure", "--expr", expression];
	for flags in [&[][..], &["--json"]] {
		let output = ambient(&fixture, &[("NOXI_TEST_SECRET", SECRET)], flags, &command);
		let shown = text(&output.stdout) + &text(&output.stderr);
		assert!(!shown.contains(SECRET), "{shown}");
		assert!(
			shown.contains("it can quote what the evaluation read"),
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
/// `needs` only works with the old one. `own` uses the source of the flake.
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
				"{{\n  # My inputs.\n  inputs = {{\n    base.url = \"{}\";\n{inputs}  }};\n\n  outputs = {{ self, ... }}@inputs: {{\n    packages.x86_64-linux = {{\n      idle = inputs.idle.package;\n      uses = inputs.uses.package;\n      needs = inputs.needs.package;\n      own = {};\n    }};\n    packages.aarch64-linux.other = inputs.uses.package;\n    apps.x86_64-linux.run = {{ type = \"app\"; program = \"${{inputs.uses.package}}/bin/run\"; }};\n    legacyPackages.x86_64-linux = {{ plain = inputs.idle.package; set = {{ }}; }};\n    overlays.default = _: _: {{ }};\n  }};\n}}\n",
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
	// `own` has the source of the flake in it, which the edit changes. That
	// is not an effect of sharing, but it is said.
	let own = ".packages.x86_64-linux.own";
	let idle = &candidate(&report, "idle/base")["test"];
	assert_eq!(
		idle["result"], "evaluates, derivations change only with the source of the flake",
		"{report}"
	);
	assert_eq!(idle["changed"], serde_json::json!([]));
	assert_eq!(idle["changedByAnyEdit"], serde_json::json!([own]));
	let uses = &candidate(&report, "uses/base")["test"];
	assert_eq!(uses["result"], "evaluates, derivations change");
	assert_eq!(
		uses["changed"],
		serde_json::json!([".apps.x86_64-linux.run", ".packages.x86_64-linux.uses"])
	);
	let tested = report["tested"]["outputs"].as_array().unwrap();
	let uses_source: Vec<&Value> = tested
		.iter()
		.filter(|output| output["usesSource"] == true)
		.map(|output| &output["output"])
		.collect();
	assert_eq!(uses_source, [own], "{report}");
	assert!(
		tested
			.iter()
			.any(|output| output["output"] == ".legacyPackages.x86_64-linux.plain"),
		"{report}"
	);
	// What was not tested is named.
	let not_tested: Vec<&str> = report["tested"]["notTested"]
		.as_array()
		.unwrap()
		.iter()
		.map(|output| output["output"].as_str().unwrap())
		.collect();
	for output in [
		".packages.aarch64-linux",
		".legacyPackages.x86_64-linux.set",
		".overlays",
	] {
		assert!(not_tested.contains(&output), "{output}: {report}");
	}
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

	// The derivation of `own` really changes with any edit.
	let own = || {
		ok(flake
			.fixture
			.noxi(&["eval", "--raw", ".#packages.x86_64-linux.own.drvPath"]))
	};
	let own_before = own();

	// Only the edit without an effect of its own is written.
	let output = flake
		.fixture
		.noxi(&["inputs", "duplicates", "--json", "--test", "--apply"]);
	let (code, report) = (output.status.code(), parse(&output));
	assert_ne!(own(), own_before);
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
fn other_systems_are_tested_when_asked_for() {
	let flake = Duplicates::new();
	let (_, report) = flake.report(&["--test", "--all-systems"]);
	let changed = candidate(&report, "uses/base")["test"]["changed"].to_string();
	assert!(
		changed.contains(".packages.aarch64-linux.other"),
		"{report}"
	);
	// Outputs that were not named are, if only some were.
	let shown = ok(flake
		.fixture
		.noxi(&["inputs", "duplicates", "packages.x86_64-linux.idle"]));
	assert!(
		shown.contains(".packages.x86_64-linux.uses: it was not named"),
		"{shown}"
	);
	let shown = ok(flake.fixture.noxi(&["inputs", "duplicates", "--test"]));
	assert!(
		shown.contains("the source of the flake in them, so this edit changes them"),
		"{shown}"
	);
	assert!(shown.contains("not tested:\n"), "{shown}");
}

/// Links to flake.nix and flake.lock lead out of the copy that an edit is
/// tried in.
#[test]
fn a_trial_run_writes_only_to_its_copy() {
	let flake = Releases::new("release-24.11");
	let (project, real) = (flake.fixture.path("project"), flake.fixture.path("real"));
	fs::create_dir(&real).unwrap();
	let lock = fs::read(project.join("flake.lock")).unwrap();
	fs::rename(project.join("flake.lock"), real.join("flake.lock")).unwrap();
	symlink(real.join("flake.lock"), project.join("flake.lock")).unwrap();
	let (code, report) = flake.report(&["--migrate", HOST]);
	assert_eq!(fs::read(real.join("flake.lock")).unwrap(), lock);
	assert_eq!(code, Some(0), "{report}");
	assert!(report["migration"]["to"].is_string(), "{report}");

	let flake = Duplicates::new();
	let (project, real) = (flake.project(), flake.fixture.path("real"));
	fs::create_dir(&real).unwrap();
	for name in ["flake.nix", "flake.lock"] {
		fs::rename(project.join(name), real.join(name)).unwrap();
		symlink(real.join(name), project.join(name)).unwrap();
	}
	let read = || ["flake.nix", "flake.lock"].map(|name| fs::read(real.join(name)).unwrap());
	let before = read();
	let (code, report) = flake.report(&[
		"--flake",
		"path:.",
		"--option",
		"pure-eval",
		"false",
		"--test",
		"--apply",
	]);
	assert_eq!(read(), before);
	assert_eq!(code, Some(1), "{report}");
	assert!(
		candidate(&report, "idle/base")["test"]["reason"]
			.as_str()
			.unwrap()
			.contains("flake.nix is a link to"),
		"{report}"
	);
}

/// Run a command until `ready` finds something below its temporary
/// directory, end it with a signal and give what was found and what is left.
fn interrupted<T>(
	fixture: &Fixture,
	env: &[(&str, &str)],
	args: &[&str],
	ready: impl Fn(&Path) -> Option<T>,
) -> (T, usize) {
	let temporary = fixture.path("tmp");
	fs::create_dir(&temporary).unwrap();
	let mut child = fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
		.env("TMPDIR", &temporary)
		.envs(env.iter().copied())
		.args(args)
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();
	let start = Instant::now();
	let found = loop {
		let directories = fs::read_dir(&temporary).unwrap().flatten();
		if let Some(found) = directories
			.into_iter()
			.find_map(|entry| ready(&entry.path()))
		{
			break found;
		}
		assert!(child.try_wait().unwrap().is_none(), "it ended by itself");
		assert!(start.elapsed() < Duration::from_secs(120));
		std::thread::sleep(Duration::from_millis(5));
	};
	ok(Command::new("kill")
		.arg("-TERM")
		.arg(child.id().to_string())
		.output()
		.unwrap());
	let status = child.wait().unwrap();
	assert!(!status.success());
	let left = fs::read_dir(&temporary).unwrap().count();
	fs::remove_dir_all(&temporary).unwrap();
	(found, left)
}

fn mode(path: &Path) -> u32 {
	fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The values that an evaluation read are in its record, and the files of a
/// flake in its copy.
#[test]
fn temporary_files_are_private_and_removed() {
	let fixture = Fixture::new();
	ok(Command::new("mkfifo")
		.arg(fixture.path("fifo"))
		.output()
		.unwrap());
	// The evaluation waits for someone to write to the file.
	let expression = format!(
		"builtins.seq (builtins.pathExists (/. + builtins.getEnv \"NOXI_TEST_SECRET\")) (builtins.readFile {})",
		fixture.path("fifo").display()
	);
	let args = [
		"inputs",
		"ambient",
		"--",
		"eval",
		"--impure",
		"--expr",
		&expression,
	];
	let (modes, left) = interrupted(&fixture, &[("NOXI_TEST_SECRET", SECRET)], &args, |dir| {
		let record = dir.join("record");
		let written = fs::read_to_string(&record).is_ok_and(|text| text.contains(SECRET));
		written.then(|| (mode(dir), mode(&record)))
	});
	assert_eq!(modes, (0o700, 0o600));
	assert_eq!(left, 0);
	// The record of `offline check` names what the command asked for.
	let args = [&["offline", "check"], &args[2..]].concat();
	let (modes, left) = interrupted(&fixture, &[], &args, |dir| {
		let record = dir.join("record");
		record.exists().then(|| (mode(dir), mode(&record)))
	});
	assert_eq!(modes, (0o700, 0o600));
	assert_eq!(left, 0);

	let flake = Duplicates::new();
	let source = flake.read("flake.nix").replace(
		"      own = ",
		"      endless = builtins.genericClosure { startSet = [ { key = 0; } ]; operator = x: [ { key = x.key + 1; } ]; };\n      own = ",
	);
	fs::write(flake.project().join("flake.nix"), source).unwrap();
	let args = ["inputs", "duplicates", "packages.x86_64-linux.endless"];
	let (modes, left) = interrupted(&flake.fixture, &[], &args, |dir| {
		dir.join("flake/flake.lock").exists().then(|| mode(dir))
	});
	assert_eq!(modes, 0o700);
	assert_eq!(left, 0);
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

/// What a module system does with the probe module: `extendModules` gives the
/// users its options, made with the `lib` and `pkgs` that their modules get.
const MODULES: &str = "
		configuration = { lib, pkgs, user ? { inherit lib pkgs; }, hm, more ? { } }: let
			home = {
				home.stateVersion = \"24.05\";
				home.version.release = (builtins.fromJSON (builtins.readFile \"${hm}/release.json\")).release;
				warnings = [ ];
			} // more;
			result = {
				inherit pkgs;
				config.system.stateVersion = \"24.05\";
				config.system.build.toplevel = PACKAGE;
				config.home-manager.users.me = home;
				extendModules = { modules }: result // {
					config = result.config // {
						home-manager.users.me = home // builtins.mapAttrs (_: option: option.default)
							((builtins.head (builtins.head modules).home-manager.sharedModules)
								(user // { lib = user.lib // { mkOption = option: option; }; })).options;
					};
				};
			};
		in result;
";

impl Releases {
	fn new(home_manager: &str) -> Self {
		Self::with(home_manager, "")
	}

	/// With more configurations beside `host`. `configuration` makes one, and
	/// `old` is Nixpkgs 25.05.
	fn with(home_manager: &str, more: &str) -> Self {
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
				"{{\n  inputs.packages.url = \"{}?ref=nixos-25.11\";\n  # The home configuration.\n  inputs.hm = {{ url = \"{}?ref={home_manager}\"; }};\n\n  outputs = {{ self, packages, hm }}: let\n    {}\n    old = hm.inputs.nixpkgs;\n  in {{\n    nixosConfigurations.host = configuration {{ inherit (packages) lib; pkgs.lib = packages.lib; inherit hm; }};\n    nixosConfigurations.broken = throw \"broken\";\n    {more}\n  }};\n}}\n",
				nixpkgs.url(),
				home.url(),
				MODULES.replace("PACKAGE", &package("host", "hm.module")),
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
	// One that did not evaluate before says nothing about the change.
	assert!(
		migration["notTested"]
			.as_array()
			.unwrap()
			.iter()
			.any(|item| {
				item["output"] == "nixosConfigurations.broken"
					&& item["reason"].as_str().unwrap().contains("broken")
			}),
		"{migration}"
	);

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

/// Home Manager compares its release with those of the `lib` and of the
/// `pkgs` that the modules of a user get.
#[test]
fn a_match_needs_the_lib_and_the_pkgs_of_the_user() {
	let flake = Releases::with(
		"release-25.11",
		"nixosConfigurations.lib = configuration { inherit (old) lib; pkgs.lib = packages.lib; inherit hm; };
		nixosConfigurations.user = configuration { inherit (packages) lib; pkgs.lib = packages.lib; user = { inherit (packages) lib; pkgs.lib = old.lib; }; inherit hm; };
		nixosConfigurations.warns = configuration { inherit (packages) lib; pkgs.lib = packages.lib; inherit hm; more.warnings = [ \"You are using\\nmismatched versions\" ]; };
		nixosConfigurations.failing = configuration { inherit (packages) lib; pkgs.lib = packages.lib; inherit hm; more.warnings = throw \"no warnings\"; };
		nixosConfigurations.closed = removeAttrs (configuration { inherit (packages) lib; pkgs.lib = packages.lib; inherit hm; }) [ \"extendModules\" ];",
	);
	for (name, code, result, lib, pkgs) in [
		("host", 0, "no mismatch", "25.11", "25.11"),
		("lib", 1, "mismatch", "25.05", "25.11"),
		("user", 1, "mismatch", "25.11", "25.05"),
		("warns", 1, "mismatch", "25.11", "25.11"),
		("failing", 0, "no mismatch", "25.11", "25.11"),
		("closed", 2, "unknown", "", ""),
	] {
		let name = format!("nixosConfigurations.{name}");
		let (found, report) = flake.report(&[&name]);
		assert_eq!(found, Some(code), "{name}: {report}");
		let home = &report["configurations"][&name]["homes"][0];
		assert_eq!(home["result"], result, "{name}: {report}");
		assert_eq!(home["libRelease"].as_str().unwrap_or(""), lib, "{name}");
		assert_eq!(home["pkgsRelease"].as_str().unwrap_or(""), pkgs, "{name}");
	}
	let shown = text(
		&flake
			.fixture
			.noxi(&[
				"inputs",
				"releases",
				"--flake",
				"path:.",
				"nixosConfigurations.lib",
				"nixosConfigurations.closed",
			])
			.stdout,
	);
	assert!(
		shown.contains("the lib of Nixpkgs 25.05 and the pkgs of Nixpkgs 25.11: MISMATCH"),
		"{shown}"
	);
	assert!(shown.contains("has no `extendModules`"), "{shown}");
	// No release of Home Manager matches both.
	let (code, report) = flake.report(&["--migrate", "nixosConfigurations.lib"]);
	assert_eq!(code, Some(1));
	assert!(
		report["migration"]["error"]
			.as_str()
			.unwrap()
			.contains("matches both"),
		"{report}"
	);
}

#[test]
fn a_migration_does_not_break_what_was_not_named() {
	let flake = Releases::with(
		"release-25.05",
		"nixosConfigurations.old = configuration { inherit (old) lib; pkgs.lib = old.lib; inherit hm; };",
	);
	let before = flake.source();
	let (code, report) = flake.report(&["--migrate", "--apply", HOST]);
	assert_eq!(code, Some(1), "{report}");
	assert!(
		report["migration"]["rejected"][0]["reason"]
			.as_str()
			.unwrap()
			.contains("nixosConfigurations.old, which was not named, would no longer combine"),
		"{report}"
	);
	assert_eq!(flake.source(), before);
}

#[test]
fn credentials_of_a_migration_are_not_shown() {
	let flake = Releases::new("release-25.05");
	let home = flake.fixture.path("home");
	git(&home, &["update-server-info"]);
	let server = flake
		.fixture
		.serve()
		.replace("http://", "git+http://me:hunter2@");
	let source = flake.source().replace(
		&format!("git+file://{}", home.display()),
		&format!("{server}/home/.git"),
	);
	assert!(source.contains("hunter2"));
	fs::write(flake.fixture.path("project/flake.nix"), &source).unwrap();
	ok(flake.fixture.noxi(&["flake", "lock", "path:."]));
	let rejected = format!("{server}/absent/.git?ref=main&token=hunter2");
	for args in [
		&["--migrate", HOST][..],
		&["--json", "--migrate", HOST],
		&["--migrate", "--url", &rejected, HOST],
		&["--json", "--migrate", "--url", &rejected, HOST],
	] {
		let mut all = vec!["inputs", "releases", "--flake", "path:."];
		all.extend(args);
		let output = flake.fixture.noxi(&all);
		let shown = text(&output.stdout) + &text(&output.stderr);
		assert!(!shown.contains("hunter2"), "{shown}");
		assert!(shown.contains("/home/.git"), "{shown}");
		if args.contains(&rejected.as_str()) {
			assert!(
				shown.contains("/absent/.git?ref=main&token=<left out>"),
				"{shown}"
			);
		} else {
			assert!(shown.contains("ref=release-25.11"), "{shown}");
		}
	}
	// What is written still has them.
	let (code, report) = flake.report(&["--migrate", "--apply", HOST]);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(
		flake.source(),
		source.replace("release-25.05", "release-25.11")
	);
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
	// The code of the command is left out, so it needs a digest.
	let key = fixture.path("key").display().to_string();
	fs::write(&key, [7u8; 32]).unwrap();
	for expression in [
		format!("import (builtins.fetchTarball \"{url}/tree.tar.gz\")"),
		format!("builtins.hashFile \"sha256\" (builtins.fetchurl \"{url}/tree.tar.gz\")"),
	] {
		let save = |name: &str| {
			let report = ok(ambient(
				&fixture,
				&[],
				&["--json", "--key-file", &key, "--option", "tarball-ttl", "0"],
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

/// Everything that a report shows of an evaluation that read secrets, as text
/// and as JSON.
fn shown_reports(fixture: &Fixture, env: &[(&str, &OsStr)], command: &[&str]) -> String {
	let key = fixture.path("key").display().to_string();
	fs::write(&key, [7u8; 32]).unwrap();
	let mut shown = String::new();
	for flags in [&[][..], &["--json"], &["--json", "--key-file", &key]] {
		let output = fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.envs(env.iter().copied())
			.args(["inputs", "ambient"])
			.args(flags)
			.arg("--")
			.args(command)
			.output()
			.unwrap();
		assert!(!output.stdout.is_empty(), "{output:?}");
		shown.push_str(&text(&output.stdout));
		shown.push_str(&text(&output.stderr));
	}
	shown
}

#[test]
fn no_secret_is_in_a_report() {
	let fixture = Fixture::new();
	let host = fixture.serve().replace("http://", "");
	fs::write(fixture.path("data"), "data").unwrap();
	let pem = "-----BEGIN KEY-----\nMIIEvQIBADAN\nBgkqhkiG9w0B\n-----END KEY-----";
	let odd = "s3cr\"t+va lue/x";
	let throws = "throw (\"bad \" + builtins.getEnv \"NOXI_TEST_SECRET\")";
	let fetch =
		|url: &str| format!("(builtins.fetchTree {{ type = \"file\"; url = \"{url}\"; }}).narHash");
	let password = fetch(&format!(
		"http://user:hunter2@{host}/data?token=t0kenvalue&ref=main"
	));
	let from_value = fetch(&format!(
		"http://{host}/${{builtins.getEnv \"NOXI_TEST_SECRET\"}}"
	));
	let missing = "builtins.pathExists (/srv + \"/${builtins.getEnv \"NOXI_TEST_SECRET\"}/x\")";
	let hashed = "builtins.pathExists (/srv + \"/${builtins.hashString \"sha256\" (builtins.getEnv \"NOXI_TEST_SECRET\")}\")";
	let typed = "1 + builtins.getEnv \"NOXI_TEST_SECRET\"";
	let digest = ok(fixture.noxi(&[
		"eval",
		"--raw",
		"--expr",
		"builtins.hashString \"sha256\" \"short\"",
	]));
	for (value, expression, secrets) in [
		("", password.as_str(), &["hunter2", "t0kenvalue"][..]),
		(pem, throws, &["MIIEvQIBADAN", "BgkqhkiG9w0B"]),
		(odd, throws, &["s3cr", "va lue", "va%20lue"]),
		(odd, typed, &["s3cr", "va lue"]),
		(odd, &from_value, &["s3cr", "va lue", "va%20lue"]),
		("../unusual", missing, &["unusual"]),
		("short", hashed, &[&digest[..12]]),
	] {
		let shown = shown_reports(
			&fixture,
			&[("NOXI_TEST_SECRET", OsStr::new(value))],
			&["eval", "--impure", "--expr", expression],
		);
		for secret in secrets {
			assert!(!shown.contains(secret), "{secret}: {shown}");
		}
		assert!(shown.contains("withheld"), "{shown}");
	}

	// A value that is not UTF-8.
	let shown = shown_reports(
		&fixture,
		&[("NOXI_TEST_SECRET", OsStr::from_bytes(b"\xff\xfeconcealed"))],
		&["eval", "--impure", "--expr", throws],
	);
	assert!(!shown.contains("concealed"), "{shown}");
	assert!(!shown.contains("bad"), "{shown}");

	// The words of the command.
	let command = [
		"eval",
		"--impure",
		"--option",
		"access-tokens",
		"github.com=s3cret1",
		"--argstr",
		"token",
		"s3cret2",
		"--access-tokens",
		"gitlab.com=s3cret3",
		"--expr",
		"{ token }: \"s3cret4\"",
	];
	let shown = shown_reports(&fixture, &[], &command);
	assert!(!shown.contains("s3cret"), "{shown}");
	assert!(shown.contains("--argstr token <left out>"), "{shown}");

	// A URL in NIX_PATH is split at its colons.
	for path in [
		"x=http://user:hunter2@host.invalid/x",
		"x=http://user:/hunter2@host.invalid/x",
		"x=http://host.invalid/x?token=hunter2",
	] {
		let shown = shown_reports(
			&fixture,
			&[("NIX_PATH", OsStr::new(path))],
			&["eval", "--impure", "--expr", "import <x>"],
		);
		assert!(!shown.contains("hunter2"), "{path}: {shown}");
		assert!(shown.contains("<x>"), "{shown}");
	}
}

/// Every builtin that takes a path, with one that is not in the project.
#[test]
fn every_way_to_read_an_outside_path_is_reported() {
	let fixture = Fixture::new();
	write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
	let dir = fixture.path("outside");
	write(&dir.join("data.nix"), "1");
	write(&dir.join("flake.nix"), "{ outputs = _: { x = 1; }; }");
	let (file, dir) = (dir.join("data.nix"), dir.display().to_string());
	let file = file.display().to_string();
	for expression in [
		format!("import {file}"),
		format!("builtins.scopedImport {{ }} {file}"),
		format!("builtins.readFile {file}"),
		format!("builtins.readDir {dir}"),
		format!("builtins.readFileType {file}"),
		format!("builtins.pathExists {file}"),
		format!("builtins.hashFile \"sha256\" {file}"),
		format!("builtins.path {{ path = {dir}; }}"),
		format!("builtins.path {{ path = {file}; recursive = false; }}"),
		format!("builtins.path {{ path = {dir}; name = \"other\"; filter = _: _: true; }}"),
		format!("builtins.filterSource (_: _: true) {dir}"),
		format!("\"${{{dir}}}\""),
		format!(
			"(derivation {{ name = \"d\"; system = \"s\"; builder = \"b\"; src = {dir}; }}).drvPath"
		),
		format!("(builtins.fetchTree {{ type = \"path\"; path = \"{dir}\"; }}).narHash"),
		format!("(builtins.getFlake \"path:{dir}\").x"),
		format!("builtins.readFile (builtins.fetchurl \"file://{file}\")"),
	] {
		let report = parse(&ambient(
			&fixture,
			&[],
			&["--json"],
			&["--", "eval", "--impure", "--expr", &expression],
		));
		assert_eq!(report["succeeded"], true, "{expression}: {report}");
		assert!(
			report["uses"].as_array().unwrap().iter().any(|entry| {
				["file", "fetch"].iter().any(|kind| entry["kind"] == *kind)
					&& entry["name"].to_string().contains(&dir)
			}),
			"{expression}: {report}"
		);
	}
}

/// Reports with a key on two states of the machine.
struct Pair {
	fixture: Fixture,
	key: String,
}

impl Pair {
	fn new() -> Self {
		let fixture = Fixture::new();
		write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
		let key = fixture.path("key").display().to_string();
		fs::write(&key, [7u8; 32]).unwrap();
		Self { fixture, key }
	}

	fn add(&self, dir: &str) -> String {
		ok(self.fixture.noxi(&[
			"store",
			"add-path",
			"--name",
			"source",
			&self.fixture.path(dir).to_string_lossy(),
		]))
	}

	fn save(&self, name: &str, nix_path: &str, expression: &str) -> String {
		let report = ok(ambient(
			&self.fixture,
			&[("NIX_PATH", nix_path)],
			&["--json", "--key-file", &self.key],
			&["--", "eval", "--impure", "--expr", expression],
		));
		let file = self.fixture.path(name).display().to_string();
		fs::write(&file, report).unwrap();
		file
	}

	fn compare(&self, a: &str, b: &str) -> (Option<i32>, Value) {
		let output = self.fixture.noxi(&["inputs", "compare", "--json", a, b]);
		(output.status.code(), parse(&output))
	}
}

fn result_of(report: &Value, kind: &str, name: &str) -> Option<String> {
	report["findings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|finding| finding["kind"] == kind && finding["name"] == name)
		.map(|finding| finding["result"].as_str().unwrap().to_owned())
}

#[test]
fn lookups_are_compared_by_their_contents() {
	let pair = Pair::new();
	for (tree, value) in [("one", "a"), ("two", "b")] {
		for (name, contents) in [
			("default.nix", format!("\"{value}\"")),
			("lib/.version", "26.05\n".into()),
			(
				".git-revision",
				"0123456789012345678901234567890123456789\n".into(),
			),
			("pkgs/top-level/all-packages.nix", "{ }".into()),
			("sub1/default.nix", "\"one\"".into()),
			("sub2/default.nix", "\"two\"".into()),
		] {
			write(&pair.fixture.path(tree).join(name), &contents);
		}
	}
	let (one, two) = (pair.add("one"), pair.add("two"));
	let code =
		"[ (import <nixpkgs>) (builtins.stringLength (builtins.readFile <nix/fetchurl.nix>)) ]";
	let first = pair.save("first", &format!("nixpkgs={one}"), code);
	// The built-in file is the same in the same noxi.
	let (code_same, report) =
		pair.compare(&first, &pair.save("again", &format!("nixpkgs={one}"), code));
	assert_eq!(code_same, Some(0), "{report}");
	let same = report["same"].to_string();
	assert!(same.contains("the built-in file"), "{same}");
	assert!(same.contains("NAR hash"), "{same}");
	// A store with another root is a store too, and its files are read there.
	let report: Value = serde_json::from_str(&fs::read_to_string(&first).unwrap()).unwrap();
	let lookup = used(&report, "lookup", "nixpkgs").unwrap();
	assert_eq!(lookup["contents"]["kind"], "store", "{lookup}");
	assert_eq!(lookup["nixpkgs"]["release"], "26.05", "{lookup}");
	assert_eq!(
		lookup["nixpkgs"]["revision"],
		"0123456789012345678901234567890123456789"
	);
	// Another tree that states the same revision.
	let (_, report) = pair.compare(&first, &pair.save("other", &format!("nixpkgs={two}"), code));
	assert_eq!(
		result_of(&report, "lookup", "nixpkgs").as_deref(),
		Some("differs"),
		"{report}"
	);

	// Two directories of one store path, through a link outside of it.
	let link = pair.fixture.path("link");
	let mut reports = Vec::new();
	for sub in ["sub1", "sub2"] {
		let _ = fs::remove_file(&link);
		symlink(format!("{one}/{sub}"), &link).unwrap();
		reports.push(pair.save(sub, &format!("x={one}/{sub}"), "import <x>"));
	}
	let (_, report) = pair.compare(&reports[0], &reports[1]);
	assert_eq!(
		result_of(&report, "lookup", "x").as_deref(),
		Some("differs"),
		"{report}"
	);
}

#[test]
fn a_second_result_for_one_name_is_compared() {
	let pair = Pair::new();
	for name in ["a", "b", "c"] {
		write(
			&pair.fixture.path(name).join("default.nix"),
			&format!("\"{name}\""),
		);
	}
	let link = pair.fixture.path("link");
	let entry = |dir: &Path| format!("{{ prefix = \"x\"; path = \"{}\"; }}", dir.display());
	let code = format!(
		"map (entry: import (builtins.findFile [ entry ] \"x\")) [ {} {} ]",
		entry(&pair.fixture.path("a")),
		entry(&link)
	);
	let mut reports = Vec::new();
	for name in ["b", "c"] {
		let _ = fs::remove_file(&link);
		symlink(pair.fixture.path(name), &link).unwrap();
		reports.push(pair.save(&format!("with-{name}"), "", &code));
	}
	let (code, report) = pair.compare(&reports[0], &reports[1]);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(
		result_of(&report, "lookup", "x").as_deref(),
		Some("differs"),
		"{report}"
	);
}

#[test]
fn a_file_is_not_a_directory() {
	let pair = Pair::new();
	let path = pair.fixture.path("thing");
	let code = format!("builtins.readFileType {}", path.display());
	fs::write(&path, "").unwrap();
	let file = pair.save("file", "", &code);
	fs::remove_file(&path).unwrap();
	fs::create_dir(&path).unwrap();
	let (code, report) = pair.compare(&file, &pair.save("directory", "", &code));
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(
		result_of(&report, "file", &path.display().to_string()).as_deref(),
		Some("differs")
	);
	let shown = text(
		&pair
			.fixture
			.noxi(&[
				"inputs",
				"compare",
				&file,
				&pair.fixture.path("directory").to_string_lossy(),
			])
			.stdout,
	);
	assert!(shown.contains("1 differs, 0 only in a"), "{shown}");
	// What was the same is named, with what that is known by.
	assert!(shown.contains("\n  setting "), "{shown}");
	assert!(shown.contains("store directory (text)"), "{shown}");
	assert!(shown.contains("not compared: "), "{shown}");
}

#[test]
fn files_beside_a_lookup_file_are_reported() {
	let fixture = Fixture::new();
	write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
	write(&fixture.path("conf.d/foo.nix"), "import ./other.nix");
	write(&fixture.path("conf.d/other.nix"), "1");
	let path = format!("foo={}", fixture.path("conf.d/foo.nix").display());
	let report = parse(&ambient(
		&fixture,
		&[("NIX_PATH", &path)],
		&["--json"],
		&["--", "eval", "--impure", "--expr", "import <foo>"],
	));
	let other = fixture.path("conf.d/other.nix").display().to_string();
	assert!(used(&report, "file", &other).is_some(), "{report}");
	assert!(used(&report, "lookup", "foo").is_some());
	let own = fixture.path("conf.d/foo.nix").display().to_string();
	assert!(used(&report, "file", &own).is_none(), "{report}");
	// The code there is a source: the names it makes are shown.
	write(
		&fixture.path("conf.d/config.nix"),
		"builtins.pathExists (/. + builtins.getEnv \"HOME\" + \"/.config/nixpkgs/overlays.nix\")",
	);
	fs::create_dir(fixture.path("user")).unwrap();
	let home = fixture.path("user").display().to_string();
	let dir = format!("dir={}", fixture.path("conf.d").display());
	let report = parse(&ambient(
		&fixture,
		&[("NIX_PATH", &dir), ("HOME", &home)],
		&["--json"],
		&[
			"--",
			"eval",
			"--impure",
			"--expr",
			"import <dir/config.nix>",
		],
	));
	let overlays = "~/.config/nixpkgs/overlays.nix";
	assert!(used(&report, "file", overlays).is_some(), "{report}");
	// Only code counts as one: other files can hold a password.
	write(&fixture.path("conf.d/password"), "hunter2");
	let report = ok(ambient(
		&fixture,
		&[("NIX_PATH", &dir)],
		&["--json"],
		&[
			"--",
			"eval",
			"--impure",
			"--expr",
			"builtins.pathExists (/srv + \"/${builtins.readFile <dir/password>}\")",
		],
	));
	assert!(!report.contains("hunter2"), "{report}");
	// Nor are the places where a name was not found inputs of their own.
	let report = parse(&ambient(
		&fixture,
		&[("NIX_PATH", &path)],
		&["--json"],
		&["--", "eval", "--impure", "--expr", "import <absent>"],
	));
	assert_eq!(
		used(&report, "lookup", "absent").unwrap()["result"],
		"missing"
	);
	assert!(
		report["uses"]
			.as_array()
			.unwrap()
			.iter()
			.all(|entry| entry["kind"] != "file"),
		"{report}"
	);
}

#[test]
fn damaged_reports_are_refused() {
	let pair = Pair::new();
	let good = pair.save("good", "", "builtins.getEnv \"NOXI_TEST_UNSET\"");
	let report: Value = serde_json::from_str(&fs::read_to_string(&good).unwrap()).unwrap();
	assert_eq!(pair.compare(&good, &good).0, Some(0));
	for (path, value) in [
		("/uses/0/set", None),
		("/uses/0/name", Some(Value::from(1))),
		("/settings/system", None),
		("/version", Some(Value::from(1))),
		("/key", Some(Value::from("short"))),
	] {
		let mut damaged = report.clone();
		let (parent, name) = path.rsplit_once('/').unwrap();
		let fields = damaged
			.pointer_mut(parent)
			.unwrap()
			.as_object_mut()
			.unwrap();
		match value {
			Some(value) => fields.insert(name.into(), value),
			None => fields.remove(name),
		};
		let file = pair.fixture.path("damaged").display().to_string();
		fs::write(&file, damaged.to_string()).unwrap();
		let error = fails(pair.fixture.noxi(&["inputs", "compare", &good, &file]));
		assert!(error.contains("is not a report"), "{path}: {error}");
	}
}
