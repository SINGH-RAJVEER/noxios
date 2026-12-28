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
	// Something small can be guessed from its hash.
	let shown = fetch["resolved"]["shown"].as_str().unwrap();
	assert!(shown.ends_with("&narHash=<left out>"), "{fetch}");
	assert_eq!(fetch["pinned"], true);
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
	assert_eq!(by("files that were read"), "digest of what was read");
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
	// Its code is left out, so what quotes that is, too.
	assert!(!text(&output.stdout).contains("error: no"), "{output:?}");

	// An error of the project's own code is shown.
	write(
		&fixture.path("project/default.nix"),
		"if builtins.pathExists ./absent then 1 else throw \"it is absent\"",
	);
	let output = ambient(&fixture, &[], &[], EVAL);
	assert!(
		text(&output.stdout).contains("error: it is absent"),
		"{output:?}"
	);

	// An error can repeat the value of a variable in any form, so it is left
	// out as a whole.
	let expression = "throw (\"bad \" + builtins.getEnv \"NOXI_TEST_SECRET\")";
	let command = ["--", "eval", "--impure", "--expr", expression];
	for flags in [&[][..], &["--json"]] {
		let output = ambient(&fixture, &[("NOXI_TEST_SECRET", SECRET)], flags, &command);
		let shown = text(&output.stdout) + &text(&output.stderr);
		assert!(!shown.contains(SECRET), "{shown}");
		assert!(shown.contains("it can quote the code"), "{shown}");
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
fn an_interrupted_copy_is_removed() {
	let flake = Duplicates::new();
	for index in 0..3000 {
		write(
			&flake.project().join(format!("many/{}/{index}", index % 50)),
			"",
		);
	}
	let args = [
		"inputs",
		"duplicates",
		"--flake",
		"path:.",
		"packages.x86_64-linux.idle",
	];
	let ((), left) = interrupted(&flake.fixture, &[], &args, |dir| {
		dir.join("flake/many").exists().then_some(())
	});
	assert_eq!(left, 0);
}

#[test]
fn an_interrupted_edit_is_in_both_files_or_in_neither() {
	let flake = Duplicates::new();
	let files = ["flake.nix", "flake.lock"];
	let before = files.map(|name| flake.read(name));
	let project = flake.project();
	let args = [
		"inputs",
		"duplicates",
		"--apply",
		"packages.x86_64-linux.idle",
	];
	let ((), left) = interrupted(&flake.fixture, &[], &args, |_| {
		(fs::read_to_string(project.join("flake.nix")).unwrap() != before[0]).then_some(())
	});
	assert_eq!(left, 0);
	let after = files.map(|name| flake.read(name));
	assert!(before[0] != after[0] && before[1] != after[1]);
	ok(flake
		.fixture
		.noxi(&["flake", "lock", "--no-update-lock-file"]));
	let mut names: Vec<String> = fs::read_dir(&project)
		.unwrap()
		.map(|entry| entry.unwrap().file_name().into_string().unwrap())
		.filter(|name| name != ".git")
		.collect();
	names.sort();
	assert_eq!(names, ["flake.lock", "flake.nix"]);
}

/// The copy of a flake is made in the temporary directory, which can be in
/// the flake.
#[test]
fn a_flake_is_not_copied_into_itself() {
	let flake = Duplicates::new();
	let temporary = flake.project().join("tmp");
	fs::create_dir(&temporary).unwrap();
	write(&temporary.join("kept"), "");
	let output = flake
		.fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
		.env("TMPDIR", &temporary)
		.args([
			"inputs",
			"duplicates",
			"--json",
			"--flake",
			"path:.",
			"packages.x86_64-linux.idle",
		])
		.output()
		.unwrap();
	let report = parse(&output);
	assert!(
		candidate(&report, "idle/base")["test"]["result"]
			.as_str()
			.is_some_and(|result| result.starts_with("evaluates")),
		"{report}"
	);
	assert_eq!(fs::read_dir(&temporary).unwrap().count(), 1);
}

#[test]
fn an_edit_of_a_read_only_flake_is_tested_and_written() {
	let flake = Duplicates::new();
	let path = flake.project().join("flake.nix");
	fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
	let before = flake.read("flake.nix");
	let (code, report) = flake.report(&["--apply", "packages.x86_64-linux.idle"]);
	assert_eq!(code, Some(0), "{report}");
	assert_eq!(report["applied"]["written"], true, "{report}");
	assert_ne!(flake.read("flake.nix"), before);
	assert_eq!(mode(&path), 0o444);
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

/// A reference without `://` can have a password too. Its host is this one.
#[test]
fn a_reference_that_is_left_out_is_not_in_the_reason() {
	let flake = Releases::new("release-25.05");
	let host = flake.fixture.serve().replace("http://", "");
	let url = format!("gitlab:a/PWLEAK2@x?host={host}");
	for flags in [&["--migrate"][..], &["--json", "--migrate"]] {
		let mut all = vec!["inputs", "releases", "--flake", "path:."];
		all.extend(flags);
		all.extend(["--url", &url, HOST]);
		let output = flake.fixture.noxi(&all);
		let shown = text(&output.stdout) + &text(&output.stderr);
		assert!(!shown.contains("PWLEAK2"), "{shown}");
		assert!(shown.contains("<left out"), "{shown}");
	}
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
		"x=http://me:k=v:/hunter2@host.invalid/x",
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

/// Prepares a place outside the project that holds a token in every way the
/// expressions of [`SOURCES`] read it.
fn hide(fixture: &Fixture, token: &str) -> String {
	write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
	write(&fixture.path("project/own.nix"), "1");
	write(&fixture.path("project/password"), token);
	let ext = fixture.path("ext");
	for (name, text) in [
		("token", token.to_owned()),
		("token.nix", format!("\"{token}\"")),
		("token.json", format!("{{ \"a\": \"{token}\" }}")),
		(&format!("names/{token}"), String::new()),
		(
			"flake/flake.nix",
			format!("{{ outputs = _: {{ token = \"{token}\"; }}; }}"),
		),
		("tar/top/token", token.to_owned()),
	] {
		write(&ext.join(name), &text);
	}
	symlink(ext.join("token"), fixture.path("project/link")).unwrap();
	symlink(&ext, fixture.path("project/linked")).unwrap();
	Repo::new(fixture, "repository").commit(&[("token", token)]);
	Repo::new(fixture, &format!("named/{token}")).commit(&[("a", "")]);
	ok(Command::new("tar")
		.arg("-czf")
		.arg(ext.join("token.tar.gz"))
		.arg("-C")
		.arg(ext.join("tar"))
		.arg("top")
		.output()
		.unwrap());
	ext.display().to_string()
}

/// Expressions that get a token from outside, or a hash of it. `EXT` is the
/// place that [`hide`] prepares, `URL` a server for it.
const SOURCES: &[(&str, &str)] = &[
	("read", "readFile EXT/token"),
	("copy", "readFile \"${EXT/token}\""),
	(
		"path",
		"readFile (path { path = EXT/token; name = \"t\"; })",
	),
	("directory", "readFile (path { path = EXT; } + \"/token\")"),
	(
		"filter",
		"readFile (path { path = EXT; name = \"t\"; filter = _: _: true; } + \"/token\")",
	),
	(
		"filterSource",
		"readFile (filterSource (_: _: true) EXT + \"/token\")",
	),
	("link", "readFile ./link"),
	("linked", "readFile ./linked/token"),
	("copied link", "readFile \"${./linked}/token\""),
	("own data", "readFile ./password"),
	("own data copied", "readFile \"${./.}/password\""),
	(
		"tree",
		"readFile (fetchTree { type = \"path\"; path = \"EXT\"; } + \"/token\")",
	),
	("file", "readFile (fetchurl \"file://EXT/token\")"),
	("download", "readFile (fetchurl \"URL/ext/token\")"),
	(
		"locked",
		"readFile (fetchurl { url = \"file://EXT/token\"; sha256 = hashFile \"sha256\" EXT/token; })",
	),
	(
		"tarball",
		"readFile (fetchTarball \"file://EXT/token.tar.gz\" + \"/token\")",
	),
	(
		"git",
		"readFile (fetchGit { url = \"file://EXT/../repository\"; ref = \"refs/heads/main\"; shallow = 1 == 1; } + \"/token\")",
	),
	("import", "import EXT/token.nix"),
	("scoped", "scopedImport { } EXT/token.nix"),
	("json", "(fromJSON (readFile \"${EXT/token.json}\")).a"),
	("names", "head (attrNames (readDir EXT/names))"),
	(
		"copied names",
		"head (attrNames (readDir \"${EXT/names}\"))",
	),
	("flake", "(getFlake \"path:EXT/flake\").token"),
	("lookup", "readFile <x/token>"),
	("lookup import", "import <x/token.nix>"),
	("lookup copied", "readFile \"${<x>}/token\""),
	("variable", "getEnv \"NOXI_TEST_SECRET\""),
	("argument", "text"),
	("argument from a file", "file"),
	("hash", "hashFile \"sha256\" EXT/token"),
	(
		"hash of a tree",
		"substring 7 44 (fetchTree { type = \"path\"; path = \"EXT\"; }).narHash",
	),
	("name of a copy", "\"${EXT/token}\""),
];

/// What an evaluation can do with a text `s` that ends up in a report, though
/// the evaluation goes on. The first ones bring in nothing themselves.
const USES: &str = "[
		(pathExists (/srv + \"/${s}\"))
		(getEnv s)
		(tryEval (findFile [ { prefix = \"p\"; path = \"/srv/${s}\"; } ] s)).success
		(trace s (warn s null))
		(pathExists (path { path = ./own.nix; name = \"n-${one}\"; }))
		(fetchTree { type = \"file\"; url = \"URL/ext/token?x=${one}\"; }).narHash
	]";

/// The same if it ends the evaluation.
const ENDS: &[&str] = &[
	"throw s",
	"abort s",
	"s.a",
	"hashString s \"\"",
	"convertHash { hash = s; toHashFormat = \"sri\"; hashAlgo = \"sha256\"; }",
	"{ }.${s}",
	"import (/srv + \"/${one}\")",
	"addErrorContext s (throw \"x\")",
	"trace s (throw \"x\")",
	"fetchurl \"file:///srv/${one}\"",
	"fetchGit \"file:///srv/${one}\"",
	"getFlake \"path:/srv/${one}\"",
	"getFlake one",
	"toFile \"a b ${one}\" \"\"",
	"fromJSON \"\\\"${one}\"",
	"match \"[${s}\" \"a\"",
	"findFile [ ] s",
	"derivationStrict { name = one; }",
];

/// The forms of a token: as it is, hashed, encoded in two ways, in pieces and
/// in several lines.
const FORMS: &str = "[
		token
		(hashString \"sha256\" token)
		(concatStringsSep \"\" (map (c: \"%${codes.${c} or \"2D\"}\") letters))
		(replaceStrings [ \"Z\" \"q\" \"X\" \"v\" ] [ \"y\" \"j\" \"b\" \"f\" ] token)
		\"${substring 0 6 token}/${substring 6 (0 - 1) token}\"
		(substring 0 6 token)
		(substring 6 (0 - 1) token)
		\"BEGIN\\n${token}\\nEND\"
	]";

/// Whether a report has one of the forms of the token, or a piece of one.
fn leaks(shown: &str, forms: &[String]) -> Option<String> {
	let letters = |text: &str| -> String {
		text.chars()
			.filter(char::is_ascii_alphanumeric)
			.flat_map(char::to_lowercase)
			.collect()
	};
	let plain = letters(shown);
	forms.iter().find_map(|form| {
		let form = letters(form);
		// A piece of a hash can be in a digest by chance.
		let length = if form.len() < 20 { 6 } else { 12 };
		(0..=form.len().saturating_sub(length))
			.map(|at| form[at..].chars().take(length).collect::<String>())
			// The words around the lines are in the code.
			.filter(|piece| {
				piece.len() == length && !piece.starts_with("begin") && !piece.ends_with("end")
			})
			.find(|piece| plain.contains(piece))
	})
}

/// Each way to get a text from outside, with each place where a report could
/// show it, in each form. No text is looked for in the reports by what the
/// program knows of it: the forms come from an evaluation of their own.
#[test]
fn no_way_to_read_a_secret_leads_to_a_report() {
	let fixture = Fixture::new();
	let token = "Zq7Xv4kestrel91";
	let ext = hide(&fixture, token);
	let url = fixture.serve();
	let key = fixture.path("key").display().to_string();
	fs::write(&key, [7u8; 32]).unwrap();
	let codes: String = token
		.chars()
		.collect::<std::collections::BTreeSet<_>>()
		.into_iter()
		.map(|c| format!("\"{c}\" = \"{:02X}\"; ", c as u32))
		.collect();
	let nix_path = format!("x={ext}");
	let token_file = format!("{ext}/token");
	let program = |source: &str, end: &str| {
		format!(
			"{{ text ? \"\", file ? \"\" }}: with builtins; let
	token = unsafeDiscardStringContext ({source});
	codes = {{ {codes}}};
	letters = genList (at: substring at 1 token) (stringLength token);
	forms = {FORMS};
	one_line = replaceStrings [ \"\\n\" \"%\" \"/\" \"=\" ] [ \"-\" \"_\" \"-\" \"-\" ];
	uses = s: let one = one_line s; in {USES};
	ends = s: let one = one_line s; in {end};
in {{
	inherit forms;
	uses = deepSeq (map uses forms) null;
	ends = ends (concatStringsSep \" \" forms);
}}"
		)
		.replace("EXT", &ext)
		.replace("URL", &url)
	};
	let cases: Vec<(String, String, bool)> = SOURCES
		.iter()
		.map(|(name, source)| ((*name).to_owned(), program(source, ENDS[0]), true))
		.chain(
			["copy", "own data", "argument from a file"]
				.iter()
				.flat_map(|wanted| {
					let (name, source) = SOURCES.iter().find(|(name, _)| name == wanted).unwrap();
					ENDS.iter()
						.map(move |end| (format!("{name}, {end}"), program(source, end), false))
						.collect::<Vec<_>>()
				}),
		)
		.collect();
	let next = std::sync::atomic::AtomicUsize::new(0);
	let failures = std::sync::Mutex::new(Vec::new());
	let look = |index: usize, (name, code, uses): &(String, String, bool)| {
		let file = format!("case{index}.nix");
		fs::write(fixture.path("project").join(&file), code).unwrap();
		let run = |before: &[&str], attribute: &str| {
			let mut command = fixture.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
			command
				.envs([("NIX_PATH", nix_path.as_str()), ("NOXI_TEST_SECRET", token)])
				.args(before)
				.args(["eval", "--json", "--file", &file]);
			// Arguments are left out from the start, which hides the rest.
			if name.starts_with("argument from") {
				command.args(["--arg-from-file", "file", &token_file]);
			} else if name.starts_with("argument") {
				command.args(["--argstr", "text", token]);
			}
			command.arg(attribute).output().unwrap()
		};
		let output = run(&[], "forms");
		let forms: Vec<String> = serde_json::from_slice(&output.stdout)
			.unwrap_or_else(|error| panic!("{name}: {error}: {output:?}"));
		assert!(forms[0].len() > 10 && forms.len() == 8, "{name}: {forms:?}");
		let check = |shown: &str, how: &str| {
			if let Some(found) = leaks(shown, &forms) {
				failures
					.lock()
					.unwrap()
					.push(format!("{name}, {how}: {found}\n{shown}"));
			}
		};
		let attributes: &[&str] = if *uses { &["uses", "ends"] } else { &["ends"] };
		for attribute in attributes {
			for flags in [&[][..], &["--json", "--key-file", &key]] {
				let before = [&["inputs", "ambient"], flags, &["--"]].concat();
				let output = run(&before, attribute);
				assert_eq!(
					output.status.success(),
					*attribute == "uses",
					"{name}: {output:?}"
				);
				check(
					&(text(&output.stdout) + &text(&output.stderr)),
					&format!("{attribute} {flags:?}"),
				);
			}
			// The forms are where a report could show them.
			let all = run(
				&["inputs", "ambient", "--json", "--show-values", "--"],
				attribute,
			);
			let all = text(&all.stdout);
			assert!(leaks(&all, &forms).is_some(), "{name}: {all}");
		}
	};
	std::thread::scope(|scope| {
		for _ in 0..8 {
			scope.spawn(|| {
				loop {
					let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					let Some(case) = cases.get(index) else {
						break;
					};
					look(index, case);
				}
			});
		}
	});
	let failures = failures.into_inner().unwrap();
	assert!(
		failures.is_empty(),
		"{} leaks:\n{}",
		failures.len(),
		failures.join("\n\n")
	);
}

/// A directory that is only called `.git` does not make what is beside the
/// project a part of it.
#[test]
fn an_empty_git_directory_is_no_project() {
	let fixture = Fixture::new();
	fs::create_dir(fixture.path(".git")).unwrap();
	write(&fixture.path("other.nix"), "\"LitWombat9\"");
	write(
		&fixture.path("project/default.nix"),
		"builtins.getEnv (import ../other.nix)",
	);
	let shown = shown_reports(&fixture, &[], &EVAL[1..]);
	assert!(!shown.contains("LitWombat9"), "{shown}");
	fs::write(fixture.path(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
	let shown = shown_reports(&fixture, &[], &EVAL[1..]);
	assert!(shown.contains("LitWombat9"), "{shown}");
}

/// Code on the command line can have a secret in it, and its errors quote it.
#[test]
fn code_of_the_command_is_not_shown_by_its_errors() {
	let fixture = Fixture::new();
	write(&fixture.path("project/default.nix"), "{ a = 1; }");
	for command in [
		&["--expr", "throw \"LitWombat9\""][..],
		&["--expr", "1 + \"LitWombat9\""],
		&["--expr", "LitWombat9"],
		&["--expr", "{ }.LitWombat9"],
		&["--expr", "builtins.pathExists \"/srv/LitWombat9\""],
		&["--expr", "builtins.getEnv (\"Lit\" + \"Wombat9\")"],
		&["--file", "default.nix", "--apply", "x: x.LitWombat9"],
	] {
		let shown = shown_reports(&fixture, &[], &[&["eval", "--impure"], command].concat());
		assert!(!shown.contains("LitWombat9"), "{command:?}: {shown}");
	}
}

/// Addresses of stores and flakes can have a token without being URLs, and
/// errors quote them.
#[test]
fn an_address_with_an_unknown_parameter_is_not_shown() {
	let fixture = Fixture::new();
	write(&fixture.path("project/default.nix"), "1");
	let store = format!(
		"local?root={}&trusted=1&x=LitWombat9",
		fixture.path("root").display()
	);
	for (env, command) in [
		(
			&[("NIX_REMOTE", OsStr::new(&store))][..],
			&["eval", "--file", "default.nix"][..],
		),
		(&[], &["eval", "--file", "github:o/r?token=LitWombat9"]),
		(&[], &["eval", "--file", "x:LitWombat9@h"]),
	] {
		let shown = shown_reports(&fixture, env, command);
		assert!(!shown.contains("LitWombat9"), "{command:?}: {shown}");
		assert!(shown.contains("--file"), "{command:?}: {shown}");
	}
}

/// What a fetch led to says again what was asked for.
#[test]
fn the_address_of_a_fetch_is_not_shown_by_its_result() {
	let fixture = Fixture::new();
	write(&fixture.path("project/.git/HEAD"), "ref: refs/heads/main\n");
	for token in [
		"9f3c1e7ab2d84c60f1e2d3c4b5a69788776655ab",
		"0123456789abcdfghijklmnpqrsvwxyz",
	] {
		Repo::new(&fixture, &format!("ext/{token}")).commit(&[("a", "")]);
		fs::write(fixture.path("token"), token).unwrap();
		write(
			&fixture.path("project/default.nix"),
			&format!(
				"let t = builtins.readFile {}; in builtins.pathExists (builtins.fetchGit {{ url = \"file://{}/${{t}}\"; ref = \"refs/heads/main\"; shallow = 1 == 1; }})",
				fixture.path("token").display(),
				fixture.path("ext").display()
			),
		);
		let shown = shown_reports(&fixture, &[], &EVAL[1..]);
		assert!(!shown.contains(token), "{shown}");
	}
	// If it was written in the project, so is the result.
	let repository = Repo::new(&fixture, "plain");
	let revision = repository.commit(&[("a", "")]);
	write(
		&fixture.path("project/default.nix"),
		&format!(
			"builtins.pathExists (builtins.fetchGit \"file://{}\")",
			repository.0.display()
		),
	);
	let shown = shown_reports(&fixture, &[], &EVAL[1..]);
	assert!(shown.contains(&revision), "{shown}");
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
			&["--json", "--key-file", &self.key][..if self.key.is_empty() { 1 } else { 3 }],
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
		symlink(pair.fixture.real(&one).join(sub), &link).unwrap();
		reports.push(pair.save(sub, &format!("x={}", link.display()), "import <x>"));
	}
	let (_, report) = pair.compare(&reports[0], &reports[1]);
	assert_eq!(
		result_of(&report, "lookup", "x").as_deref(),
		Some("differs"),
		"{report}"
	);
}

/// The tree of a lookup can be in the project, as in a home directory with a
/// channel or with `-I x=./x`. Its files are then sources, too.
#[test]
fn a_lookup_in_the_project_is_compared_by_what_was_read() {
	let mut pair = Pair::new();
	let tree = pair.fixture.path("project/x");
	symlink(
		pair.fixture.path("project/y"),
		pair.fixture.path("project/link"),
	)
	.unwrap();
	let digests = pair.key.clone();
	for (name, entry, code, file) in [
		("tree", "x=./x", "import <x>", "x/default.nix"),
		("data", "x=./x", "builtins.readFile <x/data>", "x/data"),
		(
			"copy",
			"x=./x",
			"builtins.readFile \"${<x>}/data\"",
			"x/data",
		),
		("list", "x=./x", "builtins.readDir <x>", "x/new"),
		(
			"fetch",
			"x=./x",
			"builtins.readFile (builtins.fetchTree { type = \"path\"; path = toString <x>; } + \"/data\")",
			"x/data",
		),
		("link", "x=./link", "import <x>", "y/default.nix"),
		(
			"fetch through a link",
			"x=./link",
			"builtins.readFile (builtins.fetchTree { type = \"path\"; path = toString <x>; } + \"/data\")",
			"y/data",
		),
		(
			"beside the lookup",
			"x=./link",
			"[ (import <x>) (builtins.readFile ./y/data) ]",
			"y/data",
		),
	] {
		for dir in ["x", "y"] {
			let dir = pair.fixture.path("project").join(dir);
			let _ = fs::remove_dir_all(&dir);
			write(&dir.join("default.nix"), "\"one\"");
			write(&dir.join("data"), "one");
		}
		let first = pair.save("first", entry, code);
		let again = pair.save("again", entry, code);
		let (status, report) = pair.compare(&first, &again);
		assert_eq!(status, Some(0), "{name}: {report}");
		pair.key = String::new();
		let unkeyed = pair.save("unkeyed", entry, code);
		pair.key.clone_from(&digests);
		let (status, report) = pair.compare(&unkeyed, &unkeyed);
		assert_eq!(status, Some(2), "{name}: {report}");
		let looked_up = if name == "data" { "x/data" } else { "x" };
		// The command alone cannot be compared either, so this has to say it.
		assert_eq!(
			result_of(&report, "lookup", looked_up).as_deref(),
			Some("not comparable"),
			"{name}: {report}"
		);
		write(&pair.fixture.path("project").join(file), "\"two\"");
		let (status, report) = pair.compare(&first, &pair.save("changed", entry, code));
		assert_eq!(status, Some(1), "{name}: {report}");
		// What was read of a copy of the project is compared with the project,
		// and that says that it differs.
		let expected = if name.starts_with("fetch") {
			"not comparable"
		} else {
			"differs"
		};
		assert_eq!(
			result_of(&report, "lookup", looked_up).as_deref(),
			Some(expected),
			"{name}: {report}"
		);
	}
	assert!(tree.exists());
}

/// A file of a lookup can be read by another way than the lookup.
#[test]
fn a_link_into_the_tree_of_a_lookup_is_compared() {
	let pair = Pair::new();
	let data = pair.fixture.path("tree/data");
	write(&pair.fixture.path("tree/default.nix"), "1");
	symlink(&data, pair.fixture.path("project/data")).unwrap();
	let entry = format!("x={}", pair.fixture.path("tree").display());
	let mut reports = Vec::new();
	for value in ["one", "two"] {
		fs::write(&data, value).unwrap();
		reports.push(pair.save(value, &entry, "[ (import <x>) (builtins.readFile ./data) ]"));
	}
	let (code, report) = pair.compare(&reports[0], &reports[1]);
	assert_eq!(code, Some(1), "{report}");
	assert_eq!(
		result_of(&report, "lookup", "x").as_deref(),
		Some("differs"),
		"{report}"
	);
	let report: Value = serde_json::from_str(&fs::read_to_string(&reports[0]).unwrap()).unwrap();
	assert_eq!(used(&report, "lookup", "x").unwrap()["filesRead"], 2);
}

#[test]
fn two_users_with_the_same_lookup_path_differ_only_in_their_home() {
	let pair = Pair::new();
	let mut reports = Vec::new();
	for user in ["me", "you"] {
		let home = pair.fixture.path(user);
		write(&home.join("x/default.nix"), "1");
		let output = ok(ambient(
			&pair.fixture,
			&[
				("HOME", &home.to_string_lossy()),
				("NIX_PATH", &format!("x={}/x", home.display())),
			],
			&["--json", "--key-file", &pair.key],
			&["--", "eval", "--impure", "--expr", "import <x>"],
		));
		let file = pair.fixture.path(&format!("{user}.json"));
		fs::write(&file, output).unwrap();
		reports.push(file.display().to_string());
	}
	let (code, report) = pair.compare(&reports[0], &reports[1]);
	// An evaluation can use the name of a directory below it.
	assert_eq!(code, Some(2), "{report}");
	assert_eq!(report["findings"].as_array().unwrap().len(), 1, "{report}");
	assert_eq!(
		result_of(&report, "place", "the home directory").as_deref(),
		Some("not comparable"),
		"{report}"
	);
	assert!(report["same"].to_string().contains("NIX_PATH"), "{report}");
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
		("/evidence", None),
		("/evidence/record", Some(Value::from("short"))),
		("/evidence/project/digest", None),
		("/evidence/named/home", None),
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

/// Something that an evaluation reads, which is changed between two reports.
struct Change<'a> {
	name: &'a str,
	/// The files before, by their path below the fixture. `@` in a text is the
	/// fixture, and a name with `->` is a link.
	files: &'a [(&'a str, &'a str)],
	/// The files that are written over them, or removed if there is no text.
	then: &'a [(&'a str, Option<&'a str>)],
	env: &'a [(&'a str, &'a str)],
	command: &'a [&'a str],
	/// What is expected of the comparison, if it matters which of the two.
	code: Option<i32>,
	/// The kind and result of a finding that has to be there.
	finding: Option<(&'a str, &'a str)>,
}

const CHANGE: Change = Change {
	name: "",
	files: &[],
	then: &[],
	env: &[],
	command: &[],
	code: Some(1),
	finding: None,
};

const EXPR: [&str; 3] = ["eval", "--impure", "--expr"];

impl Change<'_> {
	fn put(base: &Path, name: &str, text: Option<&str>) {
		let at = |text: &str| text.replace('@', &base.display().to_string());
		let (name, link) = match name.split_once("->") {
			Some((name, target)) => (name, Some(target)),
			None => (name, None),
		};
		let path = base.join(name);
		fs::create_dir_all(path.parent().unwrap()).unwrap();
		if link.is_some() || text.is_none() {
			let _ = fs::remove_file(&path);
		}
		match (link, text) {
			(Some(target), _) => symlink(at(target), &path).unwrap(),
			(None, Some(text)) => fs::write(&path, at(text)).unwrap(),
			(None, None) => {}
		}
	}

	/// Compare two reports with what the evaluations came to.
	fn check(&self) {
		let pair = Pair::new();
		let base = pair.fixture.path("").components().collect::<PathBuf>();
		let at = |text: &str| text.replace('@', &base.display().to_string());
		let env: Vec<(&str, String)> = self.env.iter().map(|(k, v)| (*k, at(v))).collect();
		let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
		let command: Vec<String> = self.command.iter().map(|word| at(word)).collect();
		let command: Vec<&str> = command.iter().map(String::as_str).collect();
		for (name, text) in self.files {
			Self::put(&base, name, Some(text));
		}
		let look = |name: &str| {
			let value = run(&pair.fixture, &env, &command);
			let mut words = vec!["--"];
			words.extend(&command);
			let report = ambient(
				&pair.fixture,
				&env,
				&["--json", "--key-file", &pair.key],
				&words,
			);
			let file = pair.fixture.path(name).display().to_string();
			fs::write(&file, &report.stdout).unwrap();
			((value.status.success(), text(&value.stdout)), file)
		};
		let (before, first) = look("first");
		assert!(before.0, "{}: does not evaluate", self.name);
		let (code, report) = pair.compare(&first, &look("again").1);
		assert_eq!(code, Some(0), "{}, unchanged: {report}", self.name);
		for (name, text) in self.then {
			Self::put(&base, name, *text);
		}
		let (after, changed) = look("changed");
		let (code, report) = pair.compare(&first, &changed);
		assert!(
			before == after || code != Some(0),
			"{}: {before:?} and {after:?} are called the same: {report}",
			self.name
		);
		if let Some(expected) = self.code {
			assert_eq!(code, Some(expected), "{}: {report}", self.name);
		}
		if let Some((kind, result)) = self.finding {
			assert!(
				report["findings"]
					.as_array()
					.unwrap()
					.iter()
					.any(|finding| finding["kind"] == kind && finding["result"] == result),
				"{}: {report}",
				self.name
			);
		}
	}
}

const REGISTRY: (&str, &str) = (
	"registry.json",
	r#"{"version":2,"flakes":[{"from":{"type":"indirect","id":"foo"},"to":{"type":"path","path":"@/project/foo"}}]}"#,
);
const REGISTRIES: (&str, &str) = (
	"NIX_CONFIG",
	"experimental-features = nix-command flakes\nflake-registry = @/registry.json",
);

#[test]
fn a_link_is_compared_by_where_it_leads() {
	let import = |expression| [EXPR[0], EXPR[1], EXPR[2], expression];
	for change in [
		Change {
			name: "a link in a lookup to another directory of the project",
			files: &[
				("project/x/default.nix", "import ./l"),
				("project/x/l->../p", ""),
				("project/p/default.nix", "\"1\""),
				("project/q/default.nix", "\"2\""),
			],
			then: &[("project/x/l->../q", None)],
			env: &[("NIX_PATH", "x=@/project/x")],
			command: &import("import <x>"),
			finding: Some(("lookup", "differs")),
			..CHANGE
		},
		Change {
			name: "a file of the project that a lookup leads to",
			files: &[
				("project/x/default.nix", "import ./l"),
				("project/x/l->../p", ""),
				("project/p/default.nix", "\"1\""),
			],
			then: &[("project/p/default.nix", Some("\"2\""))],
			env: &[("NIX_PATH", "x=@/project/x")],
			command: &import("import <x>"),
			finding: Some(("lookup", "not comparable")),
			..CHANGE
		},
		Change {
			name: "a file beside a lookup",
			files: &[
				("project/x/default.nix", "import ../y.nix"),
				("project/y.nix", "\"1\""),
			],
			then: &[("project/y.nix", Some("\"2\""))],
			env: &[("NIX_PATH", "x=@/project/x")],
			command: &import("import <x>"),
			finding: Some(("project", "differs")),
			..CHANGE
		},
		Change {
			name: "a file of the project that a lookup outside of it reads",
			files: &[
				("x/default.nix", "import ../project/y.nix"),
				("project/y.nix", "\"1\""),
			],
			then: &[("project/y.nix", Some("\"2\""))],
			env: &[("NIX_PATH", "x=@/x")],
			command: &import("import <x>"),
			finding: Some(("lookup", "not comparable")),
			..CHANGE
		},
		Change {
			name: "a link of the project",
			files: &[
				("project/l->a.nix", ""),
				("project/a.nix", "\"1\""),
				("project/b.nix", "\"2\""),
			],
			then: &[("project/l->b.nix", None)],
			command: &import("import ./l"),
			..CHANGE
		},
		Change {
			name: "a link above what is read, with the same contents",
			files: &[
				("project/l->a", ""),
				("project/a/x/default.nix", "toString ./."),
				("project/b/x/default.nix", "toString ./."),
			],
			then: &[("project/l->b", None)],
			command: &import("import ./l/x"),
			code: None,
			..CHANGE
		},
		Change {
			name: "a link outside",
			files: &[("l->a", ""), ("a", "1"), ("b", "2")],
			then: &[("l->b", None)],
			command: &import("builtins.readFile @/l"),
			finding: Some(("file", "differs")),
			..CHANGE
		},
		Change {
			name: "a link of the project to another file outside",
			files: &[
				("project/l.nix->../a.nix", ""),
				("a.nix", "\"1\""),
				("b.nix", "\"2\""),
			],
			then: &[("project/l.nix->../b.nix", None)],
			command: &import("import ./l.nix"),
			..CHANGE
		},
		Change {
			name: "a lookup that leads to another place with the same contents",
			files: &[("l->a", ""), ("a/f", ""), ("b/f", "")],
			then: &[("l->b", None)],
			env: &[("NIX_PATH", "x=@/l")],
			command: &import("toString <x>"),
			finding: Some(("place", "not comparable")),
			..CHANGE
		},
		Change {
			name: "a file that a lookup did not find",
			files: &[("project/x/a", "1")],
			then: &[("project/x/z", Some(""))],
			env: &[("NIX_PATH", "x=@/project/x")],
			command: &import("builtins.pathExists (<x> + \"/../x/z\")"),
			..CHANGE
		},
	] {
		change.check();
	}
}

#[test]
fn a_registry_entry_is_compared_by_what_it_leads_to() {
	let flake = |value: &str| format!("{{ outputs = _: {{ v = \"{value}\"; }}; }}");
	let (one, two) = (flake("1"), flake("2"));
	let to_dir = |dir: &str| {
		REGISTRY.1.replace(
			"\"path\":\"@/project/foo\"",
			&format!("\"path\":\"@/project/foo\",\"dir\":\"{dir}\""),
		)
	};
	let (dir_a, dir_b) = (to_dir("a"), to_dir("b"));
	let registry = Some(("registry", "differs"));
	for change in [
		Change {
			name: "an operand",
			files: &[REGISTRY, ("project/foo/flake.nix", &one)],
			then: &[("project/foo/flake.nix", Some(&two))],
			env: &[REGISTRIES],
			command: &["eval", "--impure", "foo#v"],
			finding: registry,
			..CHANGE
		},
		Change {
			name: "getFlake",
			files: &[REGISTRY, ("project/foo/flake.nix", &one)],
			then: &[("project/foo/flake.nix", Some(&two))],
			env: &[REGISTRIES],
			command: &[
				"eval",
				"--impure",
				"--expr",
				"(builtins.getFlake \"foo\").v",
			],
			finding: registry,
			..CHANGE
		},
		Change {
			name: "a lookup path entry",
			files: &[REGISTRY, ("project/foo/default.nix", "\"1\"")],
			then: &[("project/foo/default.nix", Some("\"2\""))],
			env: &[REGISTRIES, ("NIX_PATH", "x=flake:foo")],
			command: &["eval", "--impure", "--expr", "import <x>"],
			finding: registry,
			..CHANGE
		},
		Change {
			name: "the directory of an entry",
			files: &[
				("registry.json", &dir_a),
				("project/foo/a/flake.nix", &one),
				("project/foo/b/flake.nix", &two),
			],
			then: &[("registry.json", Some(&dir_b))],
			env: &[REGISTRIES],
			command: &["eval", "--impure", "foo#v"],
			finding: registry,
			..CHANGE
		},
	] {
		change.check();
	}
}

#[test]
fn what_the_command_line_names_is_compared() {
	let flake = |value: &str| format!("{{ outputs = _: {{ v = \"{value}\"; }}; }}");
	let (one, two) = (flake("1"), flake("2"));
	let with_input = (
		"project/flake.nix",
		"{ inputs.dep.url = \"path:@/dep\"; outputs = i: { v = i.dep.v; }; }",
	);
	let project = Some(("project", "differs"));
	for change in [
		Change {
			name: "a flake in the project",
			files: &[("project/foo/flake.nix", &one)],
			then: &[("project/foo/flake.nix", Some(&two))],
			command: &["eval", "path:@/project/foo#v"],
			finding: project,
			..CHANGE
		},
		Change {
			name: "a file in the project",
			files: &[("project/a.nix", "\"1\"")],
			then: &[("project/a.nix", Some("\"2\""))],
			command: &["eval", "--file", "a.nix"],
			finding: project,
			..CHANGE
		},
		Change {
			name: "--arg-from-file in the project",
			files: &[("project/t", "1"), ("project/a.nix", "{ t }: t")],
			then: &[("project/t", Some("2"))],
			command: &["eval", "--file", "a.nix", "--arg-from-file", "t", "t"],
			finding: project,
			..CHANGE
		},
		Change {
			name: "--arg-from-file outside",
			files: &[("t", "1"), ("project/a.nix", "{ t }: t")],
			then: &[("t", Some("2"))],
			command: &["eval", "--file", "a.nix", "--arg-from-file", "t", "@/t"],
			finding: Some(("file", "differs")),
			..CHANGE
		},
		Change {
			name: "-I",
			files: &[("project/x/default.nix", "\"1\"")],
			then: &[("project/x/default.nix", Some("\"2\""))],
			command: &["eval", "--impure", "-I", "x=./x", "--expr", "import <x>"],
			finding: Some(("lookup", "differs")),
			..CHANGE
		},
		Change {
			name: "--override-input",
			files: &[
				with_input,
				("dep/flake.nix", &two),
				("other/flake.nix", &one),
			],
			then: &[("other/flake.nix", Some(&two))],
			command: &[
				"eval",
				"path:@/project#v",
				"--override-input",
				"dep",
				"path:@/other",
			],
			finding: Some(("fetch", "differs")),
			..CHANGE
		},
		Change {
			name: "a setting that is not listed",
			files: &[(
				"project/a.nix",
				"let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 50",
			)],
			then: &[("home/.config/nix/nix.conf", Some("max-call-depth = 20"))],
			command: &["eval", "--file", "a.nix"],
			code: None,
			finding: Some(("setting", "not comparable")),
			..CHANGE
		},
	] {
		change.check();
	}
}

#[test]
fn places_and_times_are_compared_if_they_can_be_used() {
	let time = "(builtins.fetchTree { type = \"path\"; path = \"@/dep\"; }).lastModified";
	Change {
		name: "the time of a source with the same contents",
		files: &[("dep/a", "1")],
		then: &[],
		command: &[EXPR[0], EXPR[1], EXPR[2], time],
		code: Some(0),
		..CHANGE
	}
	.check();
	let pair = Pair::new();
	write(&pair.fixture.path("dep/a"), "1");
	let base = pair.fixture.path("dep/a");
	let time = time.replace("@/dep", &pair.fixture.path("dep").display().to_string());
	let first = pair.save("first", "", &time);
	fs::File::open(&base)
		.unwrap()
		.set_modified(std::time::SystemTime::now() + Duration::from_secs(5))
		.unwrap();
	let (code, report) = pair.compare(&first, &pair.save("later", "", &time));
	assert_eq!(code, Some(2), "{report}");
	assert!(
		report["findings"]
			.to_string()
			.contains("the contents are the same"),
		"{report}"
	);

	// The answer for a path of the store that is gone afterwards.
	let path = pair.add("dep");
	let code = format!("builtins.pathExists \"{path}\"");
	let first = pair.save("there", "", &code);
	ok(pair.fixture.noxi(&["store", "delete", &path]));
	let (code, report) = pair.compare(&first, &pair.save("gone", "", &code));
	assert_eq!(code, Some(1), "{report}");

	// An operand that two users have at the same place below their homes.
	let mut reports = Vec::new();
	for user in ["ann", "bob"] {
		let home = pair.fixture.path(user);
		write(&home.join("p/flake.nix"), "{ outputs = _: { v = 1; }; }");
		let operand = format!("path:{}#v", home.join("p").display());
		let report = ok(ambient(
			&pair.fixture,
			&[("HOME", home.to_str().unwrap())],
			&["--json", "--key-file", &pair.key],
			&["--", "eval", &operand],
		));
		let file = pair.fixture.path(&format!("{user}.json"));
		fs::write(&file, report).unwrap();
		reports.push(file.display().to_string());
	}
	let (_, report) = pair.compare(&reports[0], &reports[1]);
	assert_eq!(result_of(&report, "command", "arguments"), None, "{report}");

	// The same code in another check-out, whose name it can use.
	let mut reports = Vec::new();
	for dir in ["one", "two"] {
		let project = pair.fixture.path(dir);
		write(&project.join("a.nix"), "toString ./.");
		let report = ok(ambient(
			&pair.fixture,
			&[],
			&[
				"--json",
				"--key-file",
				&pair.key,
				"--project",
				&project.to_string_lossy(),
			],
			&[
				"--",
				"eval",
				"--file",
				&project.join("a.nix").to_string_lossy(),
			],
		));
		let file = pair.fixture.path(&format!("{dir}.json"));
		fs::write(&file, report).unwrap();
		reports.push(file.display().to_string());
	}
	let (code, report) = pair.compare(&reports[0], &reports[1]);
	assert_ne!(code, Some(0), "{report}");
	assert_eq!(
		result_of(&report, "place", "the project").as_deref(),
		Some("not comparable"),
		"{report}"
	);
	assert_eq!(
		result_of(&report, "project", "files that were read"),
		None,
		"{report}"
	);
}

/// Numbers that are the same in each run.
struct Numbers(u64);

impl Numbers {
	fn below(&mut self, limit: usize) -> usize {
		self.0 = self
			.0
			.wrapping_mul(6_364_136_223_846_793_005)
			.wrapping_add(1_442_695_040_888_963_407);
		((self.0 >> 33) as usize) % limit
	}

	fn of<'a>(&mut self, items: &[&'a str]) -> &'a str {
		items[self.below(items.len())]
	}
}

/// Files that read each other in a random way: what one evaluation comes to
/// before and after a random change of one of them, and what `compare` says.
/// `NOXI_TEST_CASES` sets how many are tried.
#[test]
fn no_change_of_a_result_is_called_the_same() {
	const FILES: usize = 6;
	const PLACES: &[&str] = &[
		"project",
		"project/d",
		"project/look",
		"tree",
		"tree/d",
		"outside",
	];
	const WAYS: &[&str] = &[
		"import FILE",
		"import FILE",
		"builtins.readFile FILE",
		"builtins.readFileType FILE",
		"builtins.toJSON (builtins.pathExists FILE)",
		"builtins.hashFile \"sha256\" FILE",
		"builtins.toJSON (builtins.readDir DIR)",
		"\"${FILE}\"",
		"builtins.path { path = FILE; name = \"n\"; }",
		"builtins.path { path = DIR; name = \"n\"; filter = _: type: type != \"symlink\"; }",
		"builtins.readFile \"${DIR}/NAME\"",
		"toString (dirOf FILE)",
		"builtins.toJSON (builtins.fetchTree { type = \"path\"; path = toString DIR; }).lastModified",
		"(builtins.fetchTree { type = \"path\"; path = toString DIR; }).narHash",
		"import ((builtins.fetchTree { type = \"path\"; path = toString DIR; }) + \"/NAME\")",
		"builtins.getEnv \"NOXI_TEST_SECRET\"",
	];
	let cases: usize = std::env::var("NOXI_TEST_CASES")
		.ok()
		.and_then(|count| count.parse().ok())
		.unwrap_or(40);
	let workers = 4;
	std::thread::scope(|scope| {
		for worker in 0..workers {
			scope.spawn(move || {
				for case in (worker..cases).step_by(workers) {
					random_change(case as u64, FILES, PLACES, WAYS);
				}
			});
		}
	});
}

fn random_change(seed: u64, count: usize, places: &[&str], ways: &[&str]) {
	let mut numbers = Numbers(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5851_f42d);
	numbers.below(2);
	let pair = Pair::new();
	let base = pair.fixture.path("").components().collect::<PathBuf>();
	for dir in [
		"project/look",
		"project/d",
		"tree/d",
		"outside",
		"project/flake",
	] {
		fs::create_dir_all(base.join(dir)).unwrap();
	}
	// A file reads only those after it, so that there is an end.
	let files: Vec<PathBuf> = (0..count)
		.map(|index| base.join(numbers.of(places)).join(format!("n{index}.nix")))
		.collect();
	let reading = |numbers: &mut Numbers, from: usize| {
		let to = from + 1 + numbers.below(count - from - 1);
		let path = &files[to];
		let (dir, name) = (path.parent().unwrap(), format!("n{to}.nix"));
		let written = |path: &Path, numbers: &mut Numbers| {
			for (prefix, tree) in [("x", "tree"), ("y", "project/look")] {
				if let Ok(below) = path.strip_prefix(base.join(tree))
					&& numbers.below(3) > 0
				{
					let name = Path::new(prefix).join(below).display().to_string();
					return format!("<{}>", name.trim_end_matches('/'));
				}
			}
			if numbers.below(2) == 0 {
				return format!("(/. + \"{}\")", path.display());
			}
			let up = files[from].parent().unwrap().strip_prefix(&base).unwrap();
			let ups = "../".repeat(up.components().count());
			format!("./{ups}{}", path.strip_prefix(&base).unwrap().display())
		};
		let way = numbers.of(ways).replace("NAME", &name);
		let way = way.replace("FILE", &written(path, numbers));
		way.replace("DIR", &written(dir, numbers))
	};
	let contents = |numbers: &mut Numbers, index: usize| {
		if index + 1 == count {
			return format!("\"v{}\"", numbers.below(1000));
		}
		let parts = 1 + numbers.below(2);
		let parts: Vec<String> = (0..parts).map(|_| reading(numbers, index)).collect();
		format!("\"{}\" + {}", numbers.below(1000), parts.join(" + "))
	};
	let put = |numbers: &mut Numbers, index: usize| {
		let path = &files[index];
		let _ = fs::remove_file(path);
		if index > 0 && index + 1 < count && numbers.below(3) == 0 {
			let to = &files[index + 1 + numbers.below(count - index - 1)];
			symlink(to, path).unwrap();
		} else {
			fs::write(path, contents(numbers, index)).unwrap();
		}
	};
	for index in 0..count {
		put(&mut numbers, index);
	}
	let registry = REGISTRY.1.replace(
		"@/project/foo",
		&format!("{}/project/flake", base.display()),
	);
	write(&base.join("registry.json"), &registry);
	write(
		&base.join("project/flake/flake.nix"),
		"{ outputs = _: { v = builtins.readFile ./data; }; }",
	);
	write(&base.join("project/flake/data"), "1");
	let config = REGISTRIES.1.replace('@', &base.display().to_string());
	let path = format!("x={0}/tree:y={0}/project/look", base.display());
	let first = files[0].display().to_string();
	let code = format!("import {first}");
	let from_file = format!("{{ t }}: t + import {first}");
	let from_flake = format!("(builtins.getFlake \"foo\").v + import {first}");
	write(&base.join("project/args.nix"), &from_file);
	let last = files[count - 1].display().to_string();
	let command: Vec<&str> = match numbers.below(5) {
		0 => vec!["eval", "--impure", "--file", &first],
		1 => vec![
			"eval",
			"--impure",
			"--file",
			"args.nix",
			"--arg-from-file",
			"t",
			&last,
		],
		2 => vec!["eval", "--impure", "--expr", &from_flake],
		3 => vec!["eval", "--impure", "foo#v"],
		_ => vec!["eval", "--impure", "--expr", &code],
	};
	let look = |name: &str, secret: &str| {
		let env = [
			("NIX_PATH", path.as_str()),
			("NIX_CONFIG", config.as_str()),
			("NOXI_TEST_SECRET", secret),
		];
		let value = run(&pair.fixture, &env, &command);
		let mut words = vec!["--"];
		words.extend(&command);
		let report = ambient(
			&pair.fixture,
			&env,
			&["--json", "--key-file", &pair.key],
			&words,
		);
		assert_eq!(value.status.success(), report.status.success());
		let file = pair.fixture.path(name).display().to_string();
		fs::write(&file, &report.stdout).unwrap();
		((value.status.success(), text(&value.stdout)), file)
	};
	let (before, report) = look("first", "1");
	let (code, compared) = pair.compare(&report, &look("again", "1").1);
	assert_eq!(
		code,
		Some(if before.0 { 0 } else { 2 }),
		"{seed}: {compared}"
	);
	let mut secret = "1";
	let index = numbers.below(count);
	let what = match numbers.below(8) {
		0 => {
			let _ = fs::remove_file(&files[index]);
			"removed"
		}
		1 => {
			let _ = fs::remove_file(&files[index]);
			fs::create_dir(&files[index]).unwrap();
			"a directory"
		}
		2 => {
			secret = "2";
			"a variable"
		}
		3 => {
			write(&base.join("project/flake/data"), "2");
			"the flake"
		}
		_ => {
			put(&mut numbers, index);
			"written again"
		}
	};
	let (after, changed) = look("changed", secret);
	let (code, compared) = pair.compare(&report, &changed);
	assert!(
		before == after || code != Some(0),
		"{seed}: {} {what}, {command:?}: {before:?} and {after:?} are called the same: {compared}",
		files[index].display()
	);
}
