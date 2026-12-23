//! `noxi outputs`: outputs described by the `schemas` of the flake itself.
mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{Fixture, ok, text};
use serde_json::Value;

const SCHEMAS: &str = r#"
	schemas = {
		images = {
			version = 1;
			doc = "Disk images of this project.";
			inventory = output: {
				children = builtins.mapAttrs (system: images: {
					forSystems = [ system ];
					children = builtins.mapAttrs (name: image: {
						forSystems = [ system ];
						what = "disk image";
						shortDescription = image.about;
						derivationAttrPath = [ "image" ];
						isFlakeCheck = image.test or false;
						evalChecks.hasSize = image.size > 0;
					}) images;
				}) output;
			};
		};
	};
"#;

struct Project(Fixture);

impl Project {
	fn new(outputs: &str) -> Self {
		let fixture = Fixture::new();
		fs::write(
			fixture.path("project/flake.nix"),
			format!("{{ outputs = {{ self }}: {{ {outputs} }}; }}"),
		)
		.unwrap();
		Self(fixture)
	}

	fn json(&self, command: &str, flags: &[&str]) -> (Option<i32>, Value) {
		let mut args = vec!["outputs", command, "--json", "path:."];
		args.extend(flags);
		let output = self.0.noxi(&args);
		let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
			panic!("{}\n{}", text(&output.stdout), text(&output.stderr));
		});
		(output.status.code(), value)
	}
}

/// The error of a check at `at`.
fn failure(report: &Value, at: &str) -> String {
	report["failed"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|failure| failure["at"] == at)
		.map(|failure| failure["error"].as_str().unwrap().to_owned())
		.collect::<Vec<_>>()
		.join("\n")
}

/// An image whose build runs `script`.
fn images(fixture: &Fixture, script: &str) -> String {
	// Pure evaluation cannot refer to a store path, so the shell is a file
	// of the flake.
	fs::create_dir(fixture.path("project/bin")).unwrap();
	fs::copy(
		Path::new(&fixture.busybox).join("bin/busybox"),
		fixture.path("project/bin/busybox"),
	)
	.unwrap();
	let good = format!(
		"(derivation {{ name = \"good\"; system = \"x86_64-linux\"; builder = \"${{./bin}}/busybox\"; args = [ \"sh\" \"-c\" ''{script}'' ]; }})"
	);
	format!(
		"images.x86_64-linux.good = {{ about = \"The good one\"; size = 1; test = true; image = {good}; }};
		images.aarch64-linux.other = {{ about = throw \"never looked at\"; }};
		packages.x86_64-linux.tool = {good};
		mystery = 1;"
	)
}

fn with_images(script: &str, more: &str) -> Project {
	let project = Project::new("");
	let outputs = images(&project.0, script);
	fs::write(
		project.0.path("project/flake.nix"),
		format!("{{ outputs = {{ self }}: {{ {SCHEMAS} {outputs} {more} }}; }}"),
	)
	.unwrap();
	project
}

#[test]
fn a_schema_says_how_an_output_is_shown_and_checked() {
	let project = with_images("echo good > $out", "");
	let shown = ok(project.0.noxi(&["outputs", "show", "path:."]));
	assert!(
		shown.contains("good: disk image - \"The good one\""),
		"{shown}"
	);
	assert!(shown.contains("aarch64-linux: omitted"), "{shown}");
	assert!(
		shown.contains("mystery: no schema, not inspected"),
		"{shown}"
	);
	assert!(shown.contains("packages: no schema (see"), "{shown}");

	let (code, report) = project.json("check", &[]);
	assert_eq!(code, Some(0), "{report}");
	let passed = report["passed"].to_string();
	for line in [
		"images.x86_64-linux.good: `hasSize` is true",
		"images.x86_64-linux.good: the derivation evaluates",
		"images.x86_64-linux.good.image: built",
	] {
		assert!(passed.contains(line), "{line}: {report}");
	}
	assert_eq!(
		report["withoutSchema"],
		serde_json::json!([
			{"output": "mystery", "conventional": false},
			{"output": "packages", "conventional": true},
		])
	);
	let (code, report) = project.json("check", &["--no-build"]);
	assert_eq!(code, Some(0));
	assert_eq!(
		report["notBuilt"],
		serde_json::json!([{"attribute": "images.x86_64-linux.good.image", "reason": "--no-build"}])
	);
	// The other system is only looked at when asked for.
	let (code, report) = project.json("check", &["--no-build", "--all-systems"]);
	assert_eq!(code, Some(1));
	assert!(
		failure(&report, "images.aarch64-linux.other").contains("never looked at"),
		"{report}"
	);
}

#[test]
fn failing_checks_and_builds_fail_the_command() {
	let project = with_images(
		"echo this is the reason; exit 3",
		"images.x86_64-linux.empty = { about = \"\"; size = 0; image = 1; };",
	);
	// Two definitions of `images` do not merge below a set, so write it once.
	let file = project.0.path("project/flake.nix");
	assert!(fs::read_to_string(&file).unwrap().contains("empty"));
	let (code, report) = project.json("check", &[]);
	assert_eq!(code, Some(1), "{report}");
	let empty = failure(&report, "images.x86_64-linux.empty");
	assert!(empty.contains("check `hasSize`: it is false"), "{report}");
	assert!(
		empty.contains("which is an int and not a derivation"),
		"{report}"
	);
	// With the end of the log, which says why.
	let build = failure(&report, "images.x86_64-linux.good.image");
	assert!(build.contains("does not build"), "{report}");
	assert!(build.contains("exit code 3"), "{report}");
	assert!(build.contains("this is the reason"), "{report}");
}

/// Derivations that a check would build, for this system and for others.
#[test]
fn only_derivations_for_this_system_are_built() {
	let build = |system: &str| {
		format!("derivation {{ name = \"x\"; system = \"{system}\"; builder = \"/none\"; }}")
	};
	let node = "{ derivationAttrPath = [ ]; isFlakeCheck = true; }";
	let project = Project::new(&format!(
		"things.below.deep.deeper = {};
		things.other = {};
		schemas.things = {{ version = 1; doc = \"\"; inventory = _: {{
			children.below = {{
				forSystems = [ \"aarch64-linux\" ];
				children.deep.children.deeper = {node};
			}};
			children.other = {node};
			children.nothing = {{ isFlakeCheck = true; }};
		}}; }};",
		build("x86_64-linux"),
		build("aarch64-linux"),
	));
	let (code, report) = project.json("check", &["--all-systems"]);
	assert_eq!(code, Some(1), "{report}");
	let not_built = report["notBuilt"].as_array().unwrap();
	let reason = |attribute: &str| {
		not_built
			.iter()
			.find(|entry| entry["attribute"] == attribute)
			.unwrap_or_else(|| panic!("{attribute}: {report}"))["reason"]
			.as_str()
			.unwrap()
			.to_owned()
	};
	assert!(reason("things.below.deep.deeper").contains("the schema says"));
	assert!(reason("things.other").contains("it is for aarch64-linux"));
	// The only failure is the node that does not say what to build.
	let failed = report["failed"].as_array().unwrap();
	assert_eq!(failed.len(), 1, "{report}");
	assert!(
		failure(&report, "things.nothing").contains("no `derivationAttrPath`"),
		"{report}"
	);
}

#[test]
fn a_check_that_does_not_end_is_ended() {
	let project = Project::new(
		"things = 1;
		schemas.things = { version = 1; doc = \"\"; inventory = _: {
			evalChecks.fine = true;
			evalChecks.endless =
				let
					items = builtins.genList (x: x) 10000;
					loop = depth: if depth == 0 then 0 else builtins.foldl' (a: _: a + loop (depth - 1)) 0 items;
				in
				loop 5 == 0;
		}; };",
	);
	let (code, report) = project.json("check", &["--time-limit", "10"]);
	assert_eq!(code, Some(1), "{report}");
	assert!(
		failure(&report, "things")
			.contains("check `endless`: it fails: it was ended after 10 seconds"),
		"{report}"
	);
	assert!(
		report["passed"]
			.to_string()
			.contains("things: `fine` is true"),
		"{report}"
	);
}

#[test]
fn broken_schemas_do_not_hide_the_others() {
	let more = r#"
		thrown = 1; typed = 1; aborted = 1; endless = 1; number = 1; listed = 1; parts = 1; future = 1; bare = 1; deep = 1;
	"#;
	let broken = r#"
		thrown = { version = 1; doc = ""; inventory = _: throw "on purpose"; };
		typed = { version = 1; doc = ""; inventory = _: { children.a = { what = "fine"; }; children.b = { what = 1 + "x"; evalChecks = { bad = 1 + "y"; good = true; }; }; }; };
		aborted = { version = 1; doc = ""; inventory = _: builtins.abort "stop"; };
		endless = { version = 1; doc = ""; inventory = _: let x = x; in x; };
		number = 5;
		listed = { version = 1; doc = ""; inventory = _: [ ]; };
		parts = { version = 1; doc = 3; inventory = _: { what = [ ]; forSystems = "x"; evalChecks = { text = "yes"; thrown = throw "check"; }; derivationAttrPath = [ "none" ]; }; };
		future = { version = 2; doc = ""; inventory = _: { }; };
		bare = { version = 1; };
		deep = { version = 1; doc = ""; inventory = _: let node = { children.again = node; }; in node; };
	"#;
	let project = with_images("echo good > $out", more);
	let file = project.0.path("project/flake.nix");
	let source = fs::read_to_string(&file).unwrap();
	fs::write(
		&file,
		source.replacen("schemas = {", &format!("schemas = {{ {broken}"), 1),
	)
	.unwrap();
	let (code, report) = project.json("check", &["--no-build"]);
	assert_eq!(code, Some(1));
	for (at, error) in [
		("thrown", "on purpose"),
		("typed.b", "`what` cannot be evaluated"),
		("typed.b", "check `bad`: it fails"),
		("aborted", "stop"),
		("endless", "infinite recursion"),
		("schemas.number", "this is an int"),
		("schemas.number", "has to be an attribute set"),
		("listed", "this is a list"),
		("schemas.parts", "`doc` has to be a string"),
		("parts", "`what` has to be a string"),
		("parts", "`forSystems` has to be a list of strings"),
		(
			"parts",
			"check `text`: it has to be a Boolean, but it is a string",
		),
		("parts", "check `thrown`: it fails: check"),
		("schemas.future", "version 2"),
		("schemas.bare", "no `inventory`"),
	] {
		let found = failure(&report, at);
		assert!(
			found.contains(error),
			"{at}: {error}: {found:?}\n{report:#}"
		);
	}
	assert!(report.to_string().contains("nested more than 32 deep"));
	let passed = report["passed"].to_string();
	assert!(passed.contains("typed.b: `good` is true"), "{passed}");
	assert!(
		passed.contains("images.x86_64-linux.good: `hasSize` is true"),
		"{passed}"
	);
	let output = project.0.noxi(&["outputs", "show", "path:."]);
	assert_eq!(output.status.code(), Some(1));
	let shown = text(&output.stdout);
	assert!(shown.contains("a: fine"), "{shown}");
	assert!(shown.contains("good: disk image"), "{shown}");
}

#[test]
fn nothing_is_checked_without_schemas() {
	let project = Project::new("mystery = 1;");
	let output = project.0.noxi(&["outputs", "check", "path:."]);
	assert_eq!(output.status.code(), Some(1));
	assert!(text(&output.stdout).contains("nothing was checked"));
	let (code, report) = project.json("show", &[]);
	assert_eq!(code, Some(0));
	assert_eq!(report["declaresSchemas"], false);

	let project = Project::new("schemas = [ ]; mystery = 1;");
	let (code, report) = project.json("check", &[]);
	assert_eq!(code, Some(1));
	assert!(
		failure(&report, "schemas").contains("it is a list"),
		"{report}"
	);
	let project = Project::new("mystery = 1; } // throw \"no outputs\" // {");
	let output = project.0.noxi(&["outputs", "check", "path:."]);
	assert_eq!(output.status.code(), Some(1));
	assert!(text(&output.stderr).contains("no outputs"));
}

/// The lines of the messages in an order of their own: the warnings about
/// unknown outputs come at different times.
fn messages(output: &Output) -> Vec<String> {
	let mut lines: Vec<String> = text(&output.stderr).lines().map(str::to_owned).collect();
	lines.sort();
	lines
}

/// `flake show` and `flake check` do not look at the schemas.
#[test]
fn the_reference_commands_ignore_schemas() {
	let reference = PathBuf::from(
		std::env::var_os("NOXI_REFERENCE_BIN").expect("set NOXI_REFERENCE_BIN to the reference"),
	)
	.join("nix");
	let project = with_images("echo good > $out", "");
	for args in [
		&["flake", "show", "--json", "path:."][..],
		&["flake", "show", "path:."],
		&["flake", "check", "path:."],
	] {
		let expected = project.0.command(&reference).args(args).output().unwrap();
		let mut command: Command = project.0.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
		let actual = command.args(args).output().unwrap();
		assert_eq!(text(&actual.stdout), text(&expected.stdout), "{args:?}");
		assert_eq!(messages(&actual), messages(&expected), "{args:?}");
		assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
	}
}
