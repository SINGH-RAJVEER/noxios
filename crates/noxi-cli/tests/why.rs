//! `noxi why`: explanations of failed evaluations and of the store
//! dependencies of strings and derivations.

use std::path::Path;
use std::process::{Command, Output};

use noxi_test_support::{TempDir, tempdir};

/// A project of `files`, evaluated with a store of its own.
fn project(files: &[(&str, &str)]) -> TempDir {
	let directory = tempdir().expect("temporary directory");
	for (name, text) in files {
		let path = directory.path().join(name);
		std::fs::create_dir_all(path.parent().expect("a file in the project")).unwrap();
		std::fs::write(path, text).unwrap();
	}
	for name in [".config", ".store"] {
		std::fs::create_dir_all(directory.path().join(name)).unwrap();
	}
	directory
}

/// The settings of a command with the store at `store`.
fn settings(store: &Path) -> String {
	format!(
		"store = local?root={}\nexperimental-features =\nsubstituters =\nflake-registry =\nbuild-users-group =\n",
		store.display(),
	)
}

fn noxi(root: &Path) -> Command {
	let mut command = Command::new(env!("CARGO_BIN_EXE_noxi"));
	command
		.current_dir(root)
		.env_remove("NIX_REMOTE")
		.env_remove("NIX_PATH")
		.env("NIX_CONF_DIR", root.join(".config"))
		.env("NIX_USER_CONF_FILES", "")
		.env("NIX_CONFIG", settings(&root.join(".store")));
	command
}

fn why(root: &Path, args: &[&str]) -> Output {
	noxi(root).arg("why").args(args).output().expect("run noxi")
}

/// The explanation of an evaluation that fails.
fn failure(root: &Path, args: &[&str]) -> String {
	let output = why(root, args);
	let text = String::from_utf8(output.stdout).unwrap();
	assert_eq!(
		output.status.code(),
		Some(1),
		"{text}{}",
		String::from_utf8_lossy(&output.stderr)
	);
	text
}

/// The report on an evaluation that succeeds.
fn success(root: &Path, args: &[&str]) -> String {
	let output = why(root, args);
	let text = String::from_utf8(output.stdout).unwrap();
	assert!(
		output.status.success(),
		"{text}{}",
		String::from_utf8_lossy(&output.stderr)
	);
	text
}

/// `select` applied to the JSON report, evaluated by noxi itself.
fn read_json(root: &Path, json: &str, select: &str) -> String {
	std::fs::write(root.join("report.json"), json).unwrap();
	let output = noxi(root)
		.args(["eval", "--impure", "--json", "--expr"])
		.arg(format!(
			"({select}) (builtins.fromJSON (builtins.readFile ./report.json))"
		))
		.output()
		.expect("run noxi");
	assert!(
		output.status.success(),
		"{json}\n{}",
		String::from_utf8_lossy(&output.stderr)
	);
	String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Assert that `text` has each of `parts`, in this order.
#[track_caller]
fn contains_in_order(text: &str, parts: &[&str]) {
	let mut rest = text;
	for part in parts {
		let Some(at) = rest.find(part) else {
			panic!("`{part}` is missing, or out of order, in:\n{text}");
		};
		rest = &rest[at + part.len()..];
	}
}

const SITES: &[(&str, &str)] = &[
	(
		"default.nix",
		"let\n\tsettings = import ./settings.nix;\n\tlib = import ./lib.nix;\nin\n{\n\tsummary = map (site: lib.render site) settings.sites;\n}\n",
	),
	(
		"settings.nix",
		"{\n\tsites = [\n\t\t{ name = \"a\"; host = \"a.example\"; port = 80; }\n\t];\n}\n",
	),
	(
		"lib.nix",
		"rec {\n\turl = site: \"http://${site.host}:${toString site.prot}\";\n\tlink = site: { href = url site; text = site.name; };\n\trender = site: \"<a href=${(link site).href}>\";\n}\n",
	),
];

#[test]
fn follows_a_typo_through_a_chain_of_functions_and_files() {
	let project = project(SITES);
	let text = failure(project.path(), &["--file", "default.nix", "summary"]);
	contains_in_order(
		&text,
		&[
			"error: attribute 'prot' missing",
			"Did you mean port?",
			"Raised at lib.nix:2:46, in `url`",
			"Values it used:",
			// The set was written in another file than the function.
			"is the set with `host = \"a.example\";`  settings.nix:3:17",
			"from the first consumer to the failure:",
			"`site: lib.render site`  default.nix:6:17",
			"call of `render`  lib.nix:4:11",
			"needs `(link site).href`  lib.nix:4:28",
			"`href` = `url site`  lib.nix:3:24",
			"call of `url`  lib.nix:2:8",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn reports_the_same_failure_as_json() {
	let project = project(SITES);
	let root = project.path();
	let json = failure(root, &["--json", "--file", "default.nix", "summary"]);
	assert_eq!(
		read_json(
			root,
			&json,
			"r: [ r.version r.status r.cause.direct r.cause.binding r.cause.location.line (baseNameOf r.cause.location.file) r.cycle (map (o: o.set_at.line) r.operands) (map (s: s.kind) r.frames) ]"
		),
		"[1,\"failed\",true,\"url\",2,\"lib.nix\",null,[3],[\"value\",\"call\",\"call\",\"value\",\"call\",\"builtin\",\"value\"]]"
	);
}

#[test]
fn shows_a_recursion_across_files_as_a_cycle() {
	let project = project(&[
		(
			"default.nix",
			"let\n\ta = import ./a.nix { inherit b; };\n\tb = import ./b.nix { inherit a; };\nin\na.total\n",
		),
		("a.nix", "{ b }: { total = b.count + 1; }\n"),
		(
			"b.nix",
			"{ a }: rec { count = base * 2; base = a.total - 1; }\n",
		),
	]);
	let text = failure(project.path(), &["--file", "default.nix"]);
	contains_in_order(
		&text,
		&[
			"error: infinite recursion encountered",
			"Raised at b.nix:1:41, in `base`",
			"Cycle (3 steps, each needing the next, and the last needing the first):",
			"1. `total` = `b.count + 1`  a.nix:1:18",
			"needs `b.count`  a.nix:1:18",
			"2. `count` = `base * 2`  b.nix:1:22",
			"3. `base` = `a.total - 1`  b.nix:1:39",
			"needs `a.total`  b.nix:1:39",
			"back to 1.",
			"How the cycle was reached",
			"`a.total`  default.nix:5:1",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn shows_a_cycle_of_nothing_but_names() {
	let project = project(&[]);
	let text = failure(project.path(), &["--expr", "let a = b; b = a; in a"]);
	contains_in_order(
		&text,
		&[
			"Cycle (2 steps",
			"1. `a` = `b`  «string»:1:9",
			"2. `b` = `a`  «string»:1:16",
			"back to 1.",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn folds_a_recursion_that_ends_at_the_call_depth() {
	let project = project(&[]);
	let text = failure(
		project.path(),
		&[
			"--option",
			"max-call-depth",
			"500",
			"--expr",
			"let f = n: f (n + 1) + 1; in f 0",
		],
	);
	contains_in_order(
		&text,
		&[
			"max-call-depth exceeded",
			"call of `f`",
			"the last entry repeated 49",
			"more times",
		],
	);
	assert!(text.lines().count() < 30, "{text}");
}

#[test]
fn states_what_it_cannot_determine() {
	let project = project(&[]);
	let root = project.path();
	contains_in_order(
		&failure(
			root,
			&[
				"--expr",
				"with builtins.fromJSON \"{\\\"a\\\":{}}\"; a.b + 1",
			],
		),
		&[
			"Values it used:",
			"`a` is the attribute `a` of `builtins.fromJSON",
			"origin not determined: it is computed by `builtins.fromJSON",
		],
	);
	contains_in_order(
		&failure(
			root,
			&[
				"--expr",
				"let t = throw \"no\"; tried = (builtins.tryEval t).success; in if tried then 1 else t",
			],
		),
		&[
			"error: no",
			"Not determined:",
			"first computed inside `builtins.tryEval`",
		],
	);
	let text = failure(root, &["--expr", "1 +"]);
	contains_in_order(
		&text,
		&["syntax error", "Raised at «string»:1:4", "did not compile"],
	);
	assert!(!text.contains("How it was reached"), "{text}");
}

#[test]
fn rejects_options_that_do_not_apply() {
	let project = project(&[]);
	let output = why(project.path(), &["--raw", "--expr", "1"]);
	assert_eq!(output.status.code(), Some(1));
	assert!(output.stdout.is_empty());
	assert!(String::from_utf8_lossy(&output.stderr).contains("'--raw' has no meaning for `why`"));
	let help = success(project.path(), &["--help"]);
	assert!(help.starts_with("Usage: noxi why"), "{help}");
}

#[test]
fn tells_a_flake_from_its_inputs() {
	let project = project(&[
		(
			"input/flake.nix",
			"{ outputs = _: { lib.greet = person: \"hello ${person.name}\"; }; }\n",
		),
		(
			"flake/flake.nix",
			"{\n\tinputs.dep.url = \"path:../input\";\n\toutputs = { self, dep }: {\n\t\tmessage = dep.lib.greet { nam = \"x\"; };\n\t};\n}\n",
		),
	]);
	let root = project.path();
	let flake = std::fs::read_to_string(root.join("flake/flake.nix")).unwrap();
	std::fs::write(
		root.join("flake/flake.nix"),
		flake.replace("path:../input", &format!("path:{}/input", root.display())),
	)
	.unwrap();
	let text = failure(root, &[&format!("path:{}/flake#message", root.display())]);
	contains_in_order(
		&text,
		&[
			"error: attribute 'name' missing",
			"Values of yours that the failing code used:",
			"`person` is `{ nam = \"x\"; }`  flake/flake.nix:4:27",
			"Last expression in your files: flake/flake.nix:4:13, in `message`",
			"The error was raised on its behalf at",
			"-source/flake.nix:1:47.",
			"1 step outside your files",
		],
	);
}

const PACKAGES: &str = "let
	make = name: extra: derivation ({ inherit name; system = \"x86_64-linux\"; builder = \"/bin/sh\"; } // extra);
	tool = make \"tool\" { };
	conf = make \"conf\" { src = ./data.txt; };
	path = \"${tool}/bin\";
	script = \"PATH=${path}:$PATH\\n\" + \"cat ${conf}\";
in
{
	inherit script;
	app = make \"app\" {
		args = [ \"-c\" script ];
		data = \"${./data.txt}\";
		plain = builtins.unsafeDiscardStringContext path;
	};
	lost = \"see ${builtins.unsafeDiscardStringContext script}\";
	plain = \"hello\";
	number = 3;
	written = builtins.toFile \"note\" \"text\";
}
";

#[test]
fn follows_store_dependencies_through_nested_interpolation() {
	let project = project(&[("default.nix", PACKAGES), ("data.txt", "data\n")]);
	let root = project.path();
	let text = success(root, &["--file", "default.nix", "script"]);
	contains_in_order(&text, &["has 2 store dependencies:"]);
	contains_in_order(
		&text,
		&[
			"-tool.drv",
			"through the concatenation `\"PATH=${path}:$PATH\\n\"` at default.nix:6:11",
			"through the interpolation `path` at default.nix:6:19",
			"through the interpolation `tool` at default.nix:5:12",
			"from the derivation `tool`, named at default.nix:2:44",
		],
	);
	contains_in_order(
		&text,
		&[
			"-conf.drv",
			"through the concatenation `\"cat ${conf}\"`",
			"through the interpolation `conf`",
			"from the derivation `conf`",
		],
	);
	assert!(!text.contains("Dropped"), "{text}");
}

#[test]
fn explains_the_dependencies_of_a_derivation_by_attribute() {
	let project = project(&[("default.nix", PACKAGES), ("data.txt", "data\n")]);
	let root = project.path();
	let text = success(root, &["--file", "default.nix", "app"]);
	contains_in_order(
		&text,
		&[
			"The derivation `app` has 3 store dependencies:",
			"`args`: output `out` of",
			"in the attribute at default.nix:11:3",
			"through the interpolation `conf`",
			"`data`: /nix/store/",
			"from a path copied to the store at default.nix:12:11",
			"Dropped on the way",
			"-tool.drv",
			"dropped by `builtins.unsafeDiscardStringContext` at default.nix:13:11",
		],
	);
	let json = success(root, &["--json", "--file", "default.nix", "app"]);
	assert_eq!(
		read_json(
			root,
			&json,
			"r: [ r.status r.kind (map (d: d.attribute) r.dependencies) (map (d: d.source.type) r.dependencies) (map (d: d.builtin) r.dropped) ]"
		),
		"[\"ok\",\"derivation\",[\"args\",\"args\",\"data\"],[\"derivation\",\"derivation\",\"path\"],[\"unsafeDiscardStringContext\"]]"
	);
}

#[test]
fn finds_where_dependencies_were_dropped_or_added() {
	let project = project(&[("default.nix", PACKAGES), ("data.txt", "data\n")]);
	let root = project.path();
	let text = success(root, &["--file", "default.nix", "lost"]);
	contains_in_order(
		&text,
		&[
			"has no store dependencies.",
			"Dropped on the way, so it does not depend on them:",
			"dropped by `builtins.unsafeDiscardStringContext` at default.nix:15:16",
			"from the derivation `",
		],
	);
	assert!(
		text.contains("`tool`") && text.contains("`conf`"),
		"both dependencies were dropped:\n{text}"
	);
	contains_in_order(
		&success(root, &["--file", "default.nix", "written"]),
		&["-note", "added by `builtins.toFile` at default.nix:18:12"],
	);
	assert_eq!(
		success(root, &["--file", "default.nix", "plain"]),
		"The string `hello` has no store dependencies.\n"
	);
	contains_in_order(
		&success(root, &["--file", "default.nix", "number"]),
		&["a value of type int", "Only strings and derivations"],
	);
}

/// The builtin is called by another builtin, and not by code.
#[test]
fn tells_a_derivation_from_all_it_needs() {
	let project = project(&[]);
	let text = success(
		project.path(),
		&[
			"--expr",
			&format!("builtins.unsafeDiscardOutputDependency ({TOOL}).drvPath"),
		],
	);
	contains_in_order(
		&text,
		&[
			"has 1 store dependency:",
			"-tool.drv\n",
			"added by `builtins.unsafeDiscardOutputDependency`",
			"Dropped on the way",
			"-tool.drv and everything needed to build it\n",
			"dropped by `builtins.unsafeDiscardOutputDependency`",
		],
	);
}

#[test]
fn follows_store_dependencies_through_builtins_called_by_builtins() {
	let project = project(&[(
		"default.nix",
		"let\n\ttool = derivation { name = \"tool\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; };\n\tfirst = f: builtins.head (map f [ \"${tool}/bin\" ]);\nin\n{\n\tcut = \"at ${first (builtins.substring 0 20)}\";\n\tlost = \"at ${first builtins.unsafeDiscardStringContext}\";\n}\n",
	)]);
	contains_in_order(
		&success(project.path(), &["--file", "default.nix", "cut"]),
		&[
			"has 1 store dependency:",
			"through `builtins.substring` at default.nix:3:28",
			"from the derivation `tool`, named at default.nix:2:22",
		],
	);
	contains_in_order(
		&success(project.path(), &["--file", "default.nix", "lost"]),
		&[
			"has no store dependencies.",
			"dropped by `builtins.unsafeDiscardStringContext` at default.nix:3:28",
			"from the derivation `tool`, named at default.nix:2:22",
		],
	);
}

/// Evaluation output of the first run is kept, and not repeated by the second.
#[test]
fn prints_traces_once() {
	let project = project(&[]);
	let output = why(
		project.path(),
		&["--expr", "builtins.trace \"traced\" \"text\""],
	);
	assert!(output.status.success());
	assert_eq!(
		String::from_utf8_lossy(&output.stderr)
			.matches("traced")
			.count(),
		1
	);
}

/// A tool derivation, for the tests of store dependencies.
const TOOL: &str =
	"derivation { name = \"tool\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; }";

#[test]
fn evaluates_attribute_positions_as_eval_does() {
	let project = project(&[
		(
			"default.nix",
			"let\n\tp = s: (builtins.unsafeGetAttrPos \"a\" s).line;\nin [\n\t(p (removeAttrs { a = 1; b = 2; } [ \"b\" ]))\n\t(p (builtins.intersectAttrs { a = 0; } { b = 1;\n\t\ta = 2; }))\n\t(p (builtins.listToAttrs [ { name = \"a\";\n\t\tvalue = 3; } ]))\n]\n",
		),
		(
			"known.nix",
			"if builtins.unsafeGetAttrPos \"a\" (removeAttrs { a = 1; b = 2; } [ \"b\" ]) == null then \"lost\" else throw \"known\"\n",
		),
	]);
	let root = project.path();
	// CppNix gives each attribute the position it had before.
	let output = noxi(root)
		.args(["eval", "--json", "--file", "default.nix"])
		.output()
		.expect("run noxi");
	assert_eq!(String::from_utf8_lossy(&output.stdout), "[4,6,8]\n");
	// The explanation evaluates the same: the list has no dependencies.
	let text = success(root, &["--file", "default.nix"]);
	assert!(text.contains("value of type list"), "{text}");
	let output = noxi(root)
		.args(["eval", "--file", "known.nix"])
		.output()
		.expect("run noxi");
	assert!(String::from_utf8_lossy(&output.stderr).contains("known"));
	let text = failure(root, &["--file", "known.nix"]);
	assert!(text.starts_with("error: known"), "{text}");
}

#[test]
fn keeps_the_chain_after_many_caught_errors() {
	let project = project(&[(
		"default.nix",
		"let\n\ttry = n: (builtins.tryEval (throw \"e${toString n}\")).success;\n\tmany = builtins.foldl' (a: n: if try n then a + 1 else a) 0 (builtins.genList (n: n) 5000);\n\tbad = throw \"the real failure\";\nin if many == 0 then bad else 1\n",
	)]);
	let text = failure(project.path(), &["--file", "default.nix"]);
	contains_in_order(
		&text,
		&[
			"error: the real failure",
			"Raised at default.nix:4:8, in `bad`",
			"How it was reached",
			"`bad` = `throw \"the real failure\"`",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn follows_a_parameter_to_its_default() {
	let project = project(&[(
		"default.nix",
		"let\n\tmkHost = { name, port ? 80 }: \"${name}:${port}\";\n\tnamed = _: { name = \"web\"; };\nin {\n\tplain = mkHost { name = \"web\"; };\n\tupdated = mkHost ({ name = \"web\"; } // { });\n\tcomputed = mkHost (named { });\n}\n",
	)]);
	let root = project.path();
	for attribute in ["plain", "updated"] {
		let text = failure(root, &["--file", "default.nix", attribute]);
		contains_in_order(
			&text,
			&["Values it used:", "`port` is `80`  default.nix:2:26"],
		);
		assert!(!text.contains("`port` is `{ name"), "{text}");
		assert!(!text.contains("`port` is `({ name"), "{text}");
	}
	// Whether the argument made by a call has the attribute is not known.
	contains_in_order(
		&failure(root, &["--file", "default.nix", "computed"]),
		&["Values it used:", "`port` is `80`  default.nix:2:26"],
	);
}

/// A cycle through a value that only names another, which has no frame.
fn shows_a_cycle_through_names(expression: &str, steps: &[&str]) {
	let project = project(&[]);
	let text = failure(project.path(), &["--expr", expression]);
	contains_in_order(&text, steps);
	contains_in_order(&text, &["Cycle (", "back to 1."]);
	assert!(!text.contains("Not determined"), "{text}");
	assert!(!text.contains("not in a source file"), "{text}");
}

#[test]
fn shows_a_cycle_through_a_name_from_with() {
	shows_a_cycle_through_names(
		"let env = rec { a = with extra; b; extra = { b = c; }; c = a + 1; }; in env.a",
		&[
			"Cycle (3 steps",
			"`env.a` = `with extra; b`  «string»:1:21",
			"`env.extra.b` = `c`  «string»:1:50",
			"`env.c` = `a + 1`  «string»:1:60",
		],
	);
}

#[test]
fn shows_a_cycle_through_an_inherited_name() {
	shows_a_cycle_through_names(
		"let p = rec { inherit (q) z; q = { z = p.y; }; y = \"s${z}\"; }; in p.z",
		&[
			"Cycle (3 steps",
			"`z` = `q.z`  «string»:1:24",
			"`p.q.z` = `p.y`  «string»:1:40",
			"`p.y` = `\"s${z}\"`  «string»:1:52",
		],
	);
}

#[test]
fn shows_a_cycle_through_a_name_from_with_on_its_own_set() {
	shows_a_cycle_through_names(
		"let pkgs = { foo = with pkgs; bar; bar = \"x${pkgs.foo}\"; }; in pkgs.foo",
		&[
			"1. `pkgs.foo` = `with pkgs; bar`  «string»:1:20",
			"2. `pkgs.bar` = `\"x${pkgs.foo}\"`  «string»:1:42",
		],
	);
}

#[test]
fn shows_a_cycle_of_names_in_a_recursive_set() {
	shows_a_cycle_through_names(
		"let h = { n }: rec { v = w; w = g'; g' = v; }; in (h { n = 1; }).v",
		&[
			"Cycle (3 steps",
			"`v` = `w`  «string»:1:26",
			"`w` = `g'`  «string»:1:33",
			"`g'` = `v`  «string»:1:42",
		],
	);
}

fn strings_that_lost_dependencies() -> TempDir {
	project(&[(
		"default.nix",
		&format!(
			"let\n\ttool = {TOOL};\n\tparts = builtins.match \"(.*)/bin/(.*)\" \"${{tool}}/bin/run\";\n\ta = \"${{tool}}/bin\";\nin {{\n\tliteral = if builtins.elemAt parts 1 != \"\" then \"run\" else \"x\";\n\treadded = builtins.appendContext (builtins.unsafeDiscardStringContext a) (builtins.getContext a);\n}}\n"
		),
	)])
}

#[test]
fn does_not_take_a_literal_for_a_string_that_lost_dependencies() {
	let project = strings_that_lost_dependencies();
	let text = success(project.path(), &["--file", "default.nix", "literal"]);
	contains_in_order(&text, &["The string `run` has no store dependencies."]);
	assert!(!text.contains("Dropped on the way"), "{text}");
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn credits_a_readded_dependency_to_the_builtin_that_added_it() {
	let project = strings_that_lost_dependencies();
	let text = success(project.path(), &["--file", "default.nix", "readded"]);
	contains_in_order(
		&text,
		&[
			"has 1 store dependency:",
			"added by `builtins.appendContext` at default.nix:7:12",
		],
	);
	assert!(!text.contains("interpolation"), "{text}");
}

#[test]
fn says_when_more_places_made_the_same_text_than_are_counted() {
	let mut code = format!("let\n\ttool = {TOOL};\n");
	for index in 0..12 {
		code.push_str(&format!("\ts{index} = \"${{tool}}/bin\";\n"));
	}
	code.push_str(
		"in builtins.foldl' (a: b: builtins.seq b b) \"\" [ s0 s1 s2 s3 s4 s5 s6 s7 s8 s9 s10 s11 ]\n",
	);
	let project = project(&[("default.nix", &code)]);
	let text = success(project.path(), &["--file", "default.nix"]);
	contains_in_order(
		&text,
		&["at least 7 other operations produced the same text, and this is one of them"],
	);
	assert!(!text.contains("the last one"), "{text}");
}

#[test]
fn prints_no_terminal_escapes_from_values() {
	let project = project(&[(
		"default.nix",
		"let e = builtins.fromJSON ''\"\\u001b[31mRED\\u001b]0;title\\u0007\"''; in { thrown = throw e; value = e; }\n",
	)]);
	let root = project.path();
	for (attribute, ok) in [("thrown", false), ("value", true)] {
		let output = why(root, &["--file", "default.nix", attribute]);
		assert_eq!(output.status.success(), ok);
		let text = String::from_utf8_lossy(&output.stdout);
		assert!(text.contains("RED"), "{text}");
		assert!(
			!text.contains('\u{1b}') && !text.contains('\u{7}'),
			"{text:?}"
		);
	}
}

/// `noxi why` on `default.nix`, which takes the path of a flag file. The file
/// is written once the first evaluation has printed the trace `MARK`, before
/// the repeated one.
fn repeat_differently(code: &str, args: &[&str]) -> String {
	let project = project(&[("default.nix", code)]);
	let root = project.path();
	let flag = root.join("flag");
	let mut child = noxi(root)
		.args(["why", "--impure", "--file", "default.nix", "--arg", "flag"])
		.arg(&flag)
		.args(args)
		.stdout(std::process::Stdio::piped())
		.stderr(std::process::Stdio::piped())
		.spawn()
		.expect("run noxi");
	// The flag appears once the first evaluation has looked for it.
	let stderr = child.stderr.take().expect("piped");
	let watcher = std::thread::spawn(move || {
		use std::io::BufRead;
		for line in std::io::BufReader::new(stderr).lines() {
			if line.is_ok_and(|line| line.contains("MARK")) {
				std::fs::write(&flag, "").unwrap();
			}
		}
	});
	let output = child.wait_with_output().expect("wait for noxi");
	watcher.join().unwrap();
	let text = String::from_utf8_lossy(&output.stdout).into_owned();
	assert!(output.status.success(), "{text}");
	text
}

/// A file whose value is `first`, and then `second`.
fn changing(first: &str, second: &str) -> String {
	format!(
		"{{ flag }}:\nlet\n\ttool = {TOOL};\n\thas = builtins.pathExists flag;\n\tr = if has then {second} else {first};\nin builtins.seq has (builtins.trace \"MARK\" r)\n"
	)
}

#[test]
fn says_when_the_repeated_evaluation_gives_another_value() {
	contains_in_order(
		&repeat_differently(&changing("\"first\"", "\"second ${tool}\""), &[]),
		&[
			"The string `second ",
			"has 1 store dependency:",
			"Not determined:",
			"gave another value when it was repeated",
		],
	);
}

#[test]
fn says_when_the_repeated_evaluation_fails() {
	let code = changing("\"first ${tool}\"", "throw \"gone the second time\"");
	let text = repeat_differently(&code, &[]);
	contains_in_order(
		&text,
		&[
			"The store dependencies of the string `first ",
			"could not be followed.",
			"Not determined:",
			"but failed with `gone the second time` at default.nix:5:18 when it was repeated",
		],
	);
	assert!(!text.contains("has no store dependencies"), "{text}");
	let json = repeat_differently(&code, &["--json"]);
	assert!(json.contains("\"dependencies\": null"), "{json}");
}

#[test]
fn says_when_the_repeated_evaluation_gives_a_value_of_another_type() {
	contains_in_order(
		&repeat_differently(&changing("\"first ${tool}\"", "{ a = 1; }"), &[]),
		&[
			"value of type set",
			"Not determined:",
			"gave another value when it was repeated",
		],
	);
}

#[test]
fn explains_another_derivation_of_the_repeated_evaluation() {
	let text = repeat_differently(
		&changing(
			"tool",
			"derivation { name = \"other\"; system = \"x\"; builder = \"${tool}/bin/sh\"; }",
		),
		&[],
	);
	contains_in_order(
		&text,
		&[
			"The derivation `other` has 1 store dependency:",
			"from the derivation `tool`",
			"gave another value when it was repeated",
		],
	);
	assert!(!text.contains("did not create the derivation"), "{text}");
}

#[test]
fn names_the_value_too_deep_to_compute() {
	let project = project(&[(
		"default.nix",
		"let mk = n: if n == 0 then null else { next = mk (n - 1); }; in mk 15000\n",
	)]);
	let text = failure(project.path(), &["--file", "default.nix"]);
	contains_in_order(
		&text,
		&[
			"max-call-depth exceeded",
			"Raised at default.nix:1:47, in `next`",
		],
	);
}

/// The cycle of an evaluation of `code`, up to its last step.
fn cycle(code: &str) -> String {
	let project = project(&[("default.nix", code)]);
	let text = failure(project.path(), &["--file", "default.nix"]);
	assert!(text.starts_with("error: infinite recursion"), "{text}");
	text
}

#[test]
fn starts_a_cycle_at_the_step_the_names_lead_back_to() {
	let text = cycle(
		"let\n\tcfg = rec {\n\t\tuser = with settings; owner;\n\t\tsettings = { owner = \"u-${group}\"; };\n\t\tgroup = user;\n\t};\nin cfg.user\n",
	);
	contains_in_order(
		&text,
		&[
			"Cycle (3 steps",
			"`cfg.user` = `with settings; owner`  default.nix:3:10",
			"`cfg.settings.owner` = `\"u-${group}\"`  default.nix:4:24",
			"`cfg.group` = `user`  default.nix:5:11",
			"back to 1.",
			"How the cycle was reached",
			"the value of the file",
		],
	);
	assert_eq!(text.matches("`cfg.settings.owner` =").count(), 1, "{text}");
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn completes_a_cycle_with_the_values_that_only_name_another() {
	let text = cycle("rec { a = b; b = \"x${a}\"; }.b\n");
	contains_in_order(
		&text,
		&[
			"Cycle (2 steps",
			"`b` = `\"x${a}\"`  default.nix:1:18",
			"`a` = `b`  default.nix:1:11",
			"back to 1.",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn completes_a_cycle_between_recorded_values() {
	let text = cycle(
		"rec {\n\tname = \"app-${version}\";\n\tversion = meta.version;\n\tmeta = { version = pname; };\n\tpname = name;\n}.name\n",
	);
	contains_in_order(
		&text,
		&[
			"Cycle (4 steps",
			"`name` = `\"app-${version}\"`  default.nix:2:9",
			"`version` = `meta.version`  default.nix:3:12",
			"`meta.version` = `pname`  default.nix:4:21",
			"`pname` = `name`  default.nix:5:10",
			"back to 1.",
		],
	);
}

#[test]
fn names_only_functions_that_have_the_name() {
	let project = project(&[]);
	let text = failure(
		project.path(),
		&[
			"--expr",
			"let mk = x: builtins.all (y: y + x) [ 1 ]; in mk null",
		],
	);
	contains_in_order(
		&text,
		&[
			"call of `mk`",
			"call of an anonymous function  «string»:1:27",
		],
	);
}

#[test]
fn completes_a_cycle_at_its_last_step() {
	contains_in_order(
		&cycle(
			"let\n\tpkgs = rec {\n\t\tpython = pythonFor;\n\t\tpythonFor = \"py-${toolchain.cc}\";\n\t\ttoolchain = { cc = \"gcc-${python}\"; };\n\t};\nin pkgs.pythonFor\n",
		),
		&[
			"Cycle (3 steps",
			"`pkgs.pythonFor` = `\"py-${toolchain.cc}\"`  default.nix:4:15",
			"`pkgs.toolchain.cc` = `\"gcc-${python}\"`  default.nix:5:22",
			"`pkgs.python` = `pythonFor`  default.nix:3:12",
			"back to 1.",
		],
	);
}

#[test]
fn completes_a_cycle_through_a_fixed_point() {
	// What `self` is cannot be read from the source.
	let text = cycle(
		"let\n\tfix = f: let x = f x; in x;\nin (fix (self: rec {\n\ta = \"x${self.b}\";\n\tb = c;\n\tc = \"y${a}\";\n})).a\n",
	);
	contains_in_order(
		&text,
		&[
			"Cycle (3 steps",
			"`a` = `\"x${self.b}\"`  default.nix:4:6",
			"`b` = `c`  default.nix:5:6",
			"`c` = `\"y${a}\"`  default.nix:6:6",
			"back to 1.",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
	let text = cycle(
		"let\n\tfix = f: let x = f x; in x;\nin (fix (self: {\n\ta = \"x${self.c}\";\n\tc = \"y${self.a}\";\n})).a\n",
	);
	contains_in_order(&text, &["Cycle (2 steps", "back to 1."]);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn completes_a_cycle_through_the_interpolation_that_leads_on() {
	let text = cycle("rec { ok = \"o\"; a = \"${ok}-${b}\"; b = c; c = \"z${ok}${a}\"; }.a\n");
	contains_in_order(
		&text,
		&[
			"Cycle (3 steps",
			"`a` = `\"${ok}-${b}\"`  default.nix:1:21",
			"`b` = `c`  default.nix:1:39",
			"`c` = `\"z${ok}${a}\"`  default.nix:1:46",
			"back to 1.",
		],
	);
	assert!(!text.contains("Not determined"), "{text}");
}

#[test]
fn traces_the_value_an_attribute_is_selected_from() {
	let project = project(&[(
		"default.nix",
		"let\n\tcfg = { foo = null; port = 8080; };\n\tname = \"abc\";\n\tf = c: c.foo.bar;\nin {\n\tplain = name.y;\n\tnested = f cfg;\n}\n",
	)]);
	let root = project.path();
	let text = failure(root, &["--file", "default.nix", "plain"]);
	contains_in_order(
		&text,
		&[
			"error: expected a set but found a string: \"abc\"",
			"Raised at default.nix:6:10",
			"^^^^^^",
			"Values it used:",
			"`name` is `\"abc\"`  default.nix:3:9",
		],
	);
	assert!(!text.contains("`y`"), "{text}");
	let text = failure(root, &["--file", "default.nix", "nested"]);
	contains_in_order(
		&text,
		&[
			"error: expected a set but found null: null",
			"Raised at default.nix:4:9, in `f`",
			"Values it used:",
			"`c.foo` is the attribute `foo` of `cfg`  default.nix:7:13",
			"from the attribute `foo` of `{ foo = null; port = 8080; }`  default.nix:2:8",
			"from `null`  default.nix:2:16",
		],
	);
	assert!(!text.contains("is not bound"), "{text}");
	assert!(!text.contains("not determined"), "{text}");
}

#[test]
fn names_the_attribute_of_an_argument() {
	let project = project(&[(
		"default.nix",
		"let\n\tmk = { name, port }: \"${name}:${toString port.nmu}\";\nin mk { name = \"web\"; port = { num = 8080; }; }\n",
	)]);
	contains_in_order(
		&failure(project.path(), &["--file", "default.nix"]),
		&[
			"error: attribute 'nmu' missing",
			"`port` is the attribute `port` of `{ name = \"web\"; port = { num = 8080; }; }`  default.nix:3:7",
			"from `{ num = 8080; }`  default.nix:3:30",
		],
	);
}

#[test]
fn keeps_the_position_of_an_error_whose_chain_was_not_kept() {
	let project = project(&[(
		"default.nix",
		"let\n\tbad = throw \"the real failure\";\n\tcaught = builtins.tryEval bad;\n\ttry = n: (builtins.tryEval (throw \"e${toString n}\")).success;\n\tmany = builtins.foldl' (a: n: if try n then a + 1 else a) 0 (builtins.genList (n: n) 5000);\nin builtins.seq caught (builtins.seq many bad)\n",
	)]);
	contains_in_order(
		&failure(project.path(), &["--file", "default.nix"]),
		&[
			"error: the real failure",
			"Raised at default.nix:2:8",
			"Not determined:",
			"the chain of this error was not kept",
		],
	);
}

#[test]
fn does_not_take_an_equal_text_for_the_string_that_lost_dependencies() {
	let project = project(&[(
		"default.nix",
		&format!(
			"let\n\ttool = {TOOL};\n\tbare = builtins.unsafeDiscardStringContext \"${{tool}}/bin/run\";\n\tread = builtins.readFile ./path.txt;\nin {{\n\tlost = \"exec \" + bare;\n\tequal = builtins.seq bare read;\n\tfolded = builtins.foldl' (a: _: builtins.seq a read) bare [ 1 ];\n\tpath = bare;\n}}\n"
		),
	)]);
	let root = project.path();
	let path = success(root, &["--file", "default.nix", "--json", "path"]);
	let path = read_json(root, &path, "report: report.value + \"\"");
	let path = path.trim_matches('"');
	std::fs::write(root.join("path.txt"), path).unwrap();
	let text = success(root, &["--file", "default.nix", "lost"]);
	contains_in_order(
		&text,
		&[
			"Dropped on the way",
			"dropped by `builtins.unsafeDiscardStringContext` at default.nix:3:9",
		],
	);
	// Another string, read from a file, with the text of the one above. A
	// function that a builtin calls with the one above can read it as well.
	for attribute in ["equal", "folded"] {
		let text = success(root, &["--file", "default.nix", attribute]);
		assert!(!text.contains("Dropped on the way"), "{text}");
		contains_in_order(
			&text,
			&[
				"has no store dependencies.",
				"Not determined:",
				"an operation that produced the same text as this string dropped store dependencies, but no recorded operation produced this string itself",
			],
		);
	}
}

#[test]
fn does_not_suspect_common_short_texts() {
	// `match` gives `-` without the dependencies of what it matched. The
	// literal `-` is not that string.
	let project = project(&[(
		"default.nix",
		&format!(
			"let\n\ttool = {TOOL};\n\tdash = builtins.elemAt (builtins.match \".*(-)tool\" \"${{tool}}\") 0;\nin builtins.seq dash (\"/etc/some/directory/of/this/system\" + \"-\" + \"unit\")\n"
		),
	)]);
	let text = success(project.path(), &["--file", "default.nix"]);
	assert_eq!(
		text,
		"The string `/etc/some/directory/of/this/system-unit` has no store dependencies.\n"
	);
}

#[test]
fn follows_a_string_that_lost_dependencies_through_copies() {
	let project = project(&[
		(
			"default.nix",
			&format!(
				"let\n\ttool = {TOOL};\n\tbare = builtins.unsafeDiscardStringContext \"${{tool}}/bin/run\";\n\tdata = ./data.txt;\nin {{\n\tinterpolated = \"exec ${{bare}}\";\n\tconverted = \"exec \" + toString bare;\n\tcopied = \"see ${{data}}\";\n\tpart = \"exec \" + builtins.readFile (builtins.seq bare ./path.txt);\n}}\n"
			),
		),
		("data.txt", "data\n"),
	]);
	let root = project.path();
	for attribute in ["interpolated", "converted"] {
		contains_in_order(
			&success(root, &["--file", "default.nix", attribute]),
			&[
				"has no store dependencies.",
				"Dropped on the way",
				"dropped by `builtins.unsafeDiscardStringContext` at default.nix:3:9",
			],
		);
	}
	// A path that is bound to a name is copied the same way.
	contains_in_order(
		&success(root, &["--file", "default.nix", "copied"]),
		&[
			"has 1 store dependency:",
			"through the interpolation `data` at default.nix:8:18",
			"copied",
		],
	);
	// A part that only has the text of the one that lost them.
	let output = noxi(root)
		.args(["eval", "--raw", "--expr"])
		.arg(format!(
			"let tool = {TOOL}; in builtins.unsafeDiscardStringContext \"${{tool}}/bin/run\""
		))
		.output()
		.expect("run noxi");
	assert!(output.status.success());
	std::fs::write(root.join("path.txt"), output.stdout).unwrap();
	let text = success(root, &["--file", "default.nix", "part"]);
	assert!(!text.contains("Dropped on the way"), "{text}");
	contains_in_order(
		&text,
		&[
			"Not determined:",
			"an operation that produced the same text as a part of this string dropped store dependencies",
		],
	);
}

#[test]
fn follows_long_strings_by_a_sample() {
	let project = project(&[(
		"default.nix",
		&format!(
			"let\n\ttool = {TOOL};\nin builtins.foldl' (a: b: a + b) \"${{tool}}\" (builtins.genList (n: \"line ${{toString n}}\") 2000)\n"
		),
	)]);
	contains_in_order(
		&success(project.path(), &["--file", "default.nix"]),
		&[
			"has 1 store dependency:",
			"through the concatenation `a` at default.nix:3:27",
			"more operations, not listed here",
			"from the derivation `tool`",
			"Not determined:",
			"longer than 4096 bytes are recognised by their length, dependencies and 3072 of their bytes",
		],
	);
}

#[test]
fn points_at_the_expression_after_an_escape_sequence_in_its_line() {
	let project = project(&[("default.nix", "let x = \"\u{1b}]0;title\u{7}\"; in x.y\n")]);
	contains_in_order(
		&failure(project.path(), &["--file", "default.nix"]),
		&[
			"Raised at default.nix:1:",
			"let x = \"\"; in x.y\n    |                ^^^\n",
		],
	);
}

#[test]
fn exits_as_eval_does_after_a_failed_import() {
	let text = success(Path::new("."), &["--help"]);
	assert!(
		text.contains("the exit status is that of `noxi eval`, such as 1, or 100"),
		"{text}"
	);
	// The builder does not exist, so the build fails.
	let project = project(&[(
		"default.nix",
		"import (derivation { name = \"bad\"; system = builtins.currentSystem; builder = \"/nonexistent\"; })\n",
	)]);
	let args = ["--impure", "--file", "default.nix"];
	let eval = noxi(project.path())
		.arg("eval")
		.args(args)
		.output()
		.expect("run noxi");
	let why = why(project.path(), &args);
	assert_eq!(eval.status.code(), Some(100), "{eval:?}");
	assert_eq!(why.status.code(), Some(100), "{why:?}");
}

/// A module evaluation in several files, `extra` being one more module.
fn modules(extra: &str) -> (TempDir, String) {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let project = project(&[
		(
			"default.nix",
			"{ nixpkgs }:\n(import (nixpkgs + \"/lib\")).evalModules { modules = [ ./options.nix ./web.nix ./extra.nix ]; }\n",
		),
		(
			"options.nix",
			"{ lib, config, ... }:\n{\n\toptions.web = {\n\t\tport = lib.mkOption { type = lib.types.port; };\n\t\thost = lib.mkOption { type = lib.types.str; default = \"localhost\"; };\n\t\turl = lib.mkOption { type = lib.types.str; };\n\t\ttls = lib.mkEnableOption \"TLS\";\n\t};\n\tconfig.web.url = \"http://${config.web.host}:${toString config.web.port}\";\n}\n",
		),
		(
			"web.nix",
			"{ lib, ... }: { web.port = lib.mkDefault 80; }\n",
		),
		("extra.nix", extra),
	]);
	(project, nixpkgs)
}

fn module_failure(extra: &str) -> String {
	let (project, nixpkgs) = modules(extra);
	failure(
		project.path(),
		&[
			"--file",
			"default.nix",
			"--arg",
			"nixpkgs",
			&nixpkgs,
			"config",
		],
	)
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn puts_the_definition_before_the_module_system() {
	let text = module_failure("{ lib, ... }: { web = { port = lib.mkForce \"eighty\"; }; }\n");
	contains_in_order(
		&text,
		&[
			"error: A definition for option `web.port' is not of type",
			"Definitions in your files that the message is about:",
			"extra.nix:1:25",
			"port = lib.mkForce \"eighty\";",
			"The error was raised at",
			"/lib/modules.nix:",
			"steps outside your files",
			"while evaluating the option `web.port':",
			"--full lists the steps",
		],
	);
	// The library's frames are collapsed: only the total and the position of
	// the error name it.
	assert!(text.matches("/lib/modules.nix").count() <= 2, "{text}");

	let text = module_failure("{ web.prot = 1; }\n");
	contains_in_order(
		&text,
		&[
			"error: The option `web.prot' does not exist.",
			"Definitions in your files that the message is about:",
			"extra.nix:1:3",
			"The error was raised at",
		],
	);
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn shows_a_cycle_through_the_module_fixed_point() {
	// An option that depends on itself through another file's definition.
	let text = module_failure(
		"{ config, lib, ... }: { web.host = lib.mkForce \"${config.web.url}.local\"; }\n",
	);
	contains_in_order(
		&text,
		&[
			"error: infinite recursion encountered",
			"Cycle (",
			"1. `web.host` = `\"${config.web.url}.local\"`  extra.nix:1:48",
			"needs `config.web.url`  extra.nix:1:51",
			"steps outside your files",
			"while evaluating the option `web.url':",
			"`config.web.url` = ",
			"options.nix:9:19",
			"needs `config.web.host`  options.nix:9:29",
			"while evaluating the option `web.host':",
			"back to 1.",
		],
	);

	// A module whose definitions depend on an option it defines.
	let text = module_failure(
		"{ config, lib, ... }: { config = lib.mkIf config.web.tls { web.tls = true; }; }\n",
	);
	contains_in_order(
		&text,
		&[
			"Cycle (",
			"1. `config.web.tls`  extra.nix:1:43",
			"while evaluating the option `web.tls':",
			"back to 1.",
		],
	);
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn names_the_definitions_of_an_option_used_wrongly() {
	let text =
		module_failure("{ config, ... }: { web.tls = config.web.port + \"1\" == \"801\"; }\n");
	contains_in_order(
		&text,
		&[
			"error: cannot add a string to an integer",
			"extra.nix:1:48, in `web.tls`",
			"Values it used:",
			"`config.web.port`",
			"is an option, by its name defined or declared at:",
			"`web.port = lib.mkDefault 80;`  web.nix:1:17",
		],
	);
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn finds_the_attribute_a_package_builder_failed_on() {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let project = project(&[(
		"default.nix",
		"{ nixpkgs }:\nlet pkgs = import nixpkgs { system = \"x86_64-linux\"; config = { }; overlays = [ ]; }; in\n{\n\tbad = pkgs.stdenv.mkDerivation {\n\t\tpname = \"tool\";\n\t\tversion = 1;\n\t};\n}\n",
	)]);
	let text = failure(
		project.path(),
		&["--file", "default.nix", "--arg", "nixpkgs", &nixpkgs, "bad"],
	);
	contains_in_order(
		&text,
		&[
			"error: cannot coerce an integer to a string: 1",
			"Values of yours that the failing code used:",
			"was set by `version = 1;`  default.nix:6:3",
			"The error was raised at",
			"make-derivation.nix",
		],
	);
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn lists_only_definitions_that_reach_the_module() {
	let text = module_failure(
		"{ lib, ... }: let mk = x: { web.port = x; }; other = [ { web.port = 1; } ]; in {\n\tweb.host = builtins.toJSON { web.port = \"nor this\"; };\n\tweb.port = lib.mkForce \"eighty\";\n}\n",
	);
	contains_in_order(
		&text,
		&[
			"Definitions in your files that the message is about:",
			"extra.nix:3:2",
			"The error was raised at",
		],
	);
	assert_eq!(text.matches("extra.nix:").count(), 1, "{text}");
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn says_when_definitions_made_by_a_function_cannot_be_located() {
	let text =
		module_failure("{ lib, ... }: { web = lib.genAttrs [ \"port\" ] (name: \"eighty\"); }\n");
	contains_in_order(
		&text,
		&[
			"error: A definition for option `web.port' is not of type",
			"Not determined:",
			"the definition `\"eighty\"` in `extra.nix` that the message names could not be located by the option's name",
		],
	);
	assert!(!text.contains("take part"), "{text}");
	assert!(!text.contains("is in your files, so"), "{text}");
	assert!(!text.contains("no expression in a source file"), "{text}");
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn finds_definitions_in_modules_written_inline() {
	for extra in [
		"{ lib, ... }: {\n\timports = [ { web.port = \"eighty\"; } ];\n}\n",
		"{ lib, ... }: {\n\timports = [ { _file = ./extra.nix; web.port = \"eighty\"; } ];\n}\n",
		"{ lib, ... }: {\n\timports = [ ] ++ [ ({ lib, ... }: { web.port = \"eighty\"; }) ];\n}\n",
	] {
		let text = module_failure(extra);
		contains_in_order(
			&text,
			&[
				"Definitions in your files that the message is about:",
				"extra.nix:2:",
				"web.port = \"eighty\";",
			],
		);
		assert!(!text.contains("could not be located"), "{text}");
	}
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn finds_definitions_in_the_modules_of_an_evaluation() {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let project = project(&[
		(
			"default.nix",
			"{ nixpkgs }:\nlet lib = import (nixpkgs + \"/lib\"); in\n(lib.evalModules {\n\tmodules = [ ./options.nix { web.port = \"eighty\"; } ];\n}).config.web.port\n",
		),
		(
			"options.nix",
			"{ lib, ... }: { options.web.port = lib.mkOption { type = lib.types.port; }; }\n",
		),
	]);
	contains_in_order(
		&failure(
			project.path(),
			&["--file", "default.nix", "--arg", "nixpkgs", &nixpkgs],
		),
		&[
			"In `<unknown-file>': \"eighty\"",
			"Definitions of `web.port` in your files (it is not known if the message is about any of these):",
			"default.nix:4:30",
		],
	);
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn ignores_sets_that_define_nothing() {
	for other in [
		"toString { web.port = 1; }.web.port",
		"if { web.port = 1; } ? web then \"a\" else \"b\"",
		"with { web.port = 1; }; \"n\"",
		"assert { web.port = 1; } != null; \"n\"",
	] {
		let text = module_failure(&format!(
			"{{ lib, ... }}: {{\n\tweb.host = {other};\n\tweb.port = \"eighty\";\n}}\n"
		));
		contains_in_order(
			&text,
			&[
				"Definitions in your files that the message is about:",
				"extra.nix:3:2",
			],
		);
		assert_eq!(text.matches("extra.nix:").count(), 1, "{text}");
	}
}

/// Evaluate `select` for the JSON reports on each of `codes`, all at once.
///
/// Each is a file of the directory `cases`, which is evaluated with the
/// arguments `args` gives for its index, or by itself if there are none.
fn reports(
	root: &Path,
	codes: &[String],
	args: impl Fn(usize) -> Vec<String> + Sync,
	select: &str,
) -> Vec<String> {
	std::fs::create_dir_all(root.join("cases")).unwrap();
	let next = std::sync::atomic::AtomicUsize::new(0);
	std::thread::scope(|scope| {
		for worker in 0..4 {
			let next = &next;
			let args = &args;
			scope.spawn(move || {
				// A store has one writer at a time.
				let store = root.join(format!(".store{worker}"));
				std::fs::create_dir_all(&store).unwrap();
				loop {
					let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					let Some(code) = codes.get(index) else { break };
					let file = format!("cases/{index}.nix");
					std::fs::write(root.join(&file), code).unwrap();
					let mut given = args(index);
					if given.is_empty() {
						given = vec!["--file".into(), file];
					}
					let mut all = vec!["--impure", "--json"];
					all.extend(given.iter().map(String::as_str));
					let output = noxi(root)
						.env("NIX_CONFIG", settings(&store))
						.arg("why")
						.args(&all)
						.output()
						.expect("run noxi");
					assert!(!output.stdout.is_empty(), "{code}: {output:?}");
					let text = String::from_utf8_lossy(&output.stdout);
					assert!(!text.contains("did not compile"), "{code}: {text}");
					std::fs::write(root.join(format!("cases/{index}.json")), output.stdout)
						.unwrap();
				}
			});
		}
	});
	let output = noxi(root)
		.args(["eval", "--impure", "--raw", "--expr"])
		.arg(format!(
			"builtins.concatStringsSep \"\\n\" (builtins.genList (n: ({select}) (builtins.fromJSON (builtins.readFile (./cases + \"/${{toString n}}.json\")))) {})",
			codes.len()
		))
		.output()
		.expect("run noxi");
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let text = String::from_utf8(output.stdout).unwrap();
	text.split('\n').map(str::to_owned).collect()
}

/// Compare what is reported on each case with what is expected of it, and
/// name all that differ.
#[track_caller]
fn assert_cases(codes: &[String], reported: &[String], expected: &[String]) {
	let differ: Vec<String> = codes
		.iter()
		.zip(reported)
		.zip(expected)
		.filter(|((_, reported), expected)| reported != expected)
		.map(|((code, reported), expected)| {
			format!("{code}\n  reported: {reported}\n  expected: {expected}")
		})
		.collect();
	assert_eq!(reported.len(), expected.len());
	assert!(differ.is_empty(), "{}", differ.join("\n"));
}

/// Shapes a value can come through, with where each value used by the failing
/// expression ends: at the expression that wrote it, or `?` if that is said
/// not to be known. A wrong place is worse than none.
const ORIGINS: &[(&str, &str)] = &[
	// What was passed to a call that a value is the result of.
	(
		"let f = x: x; b = { q = 1; }; a = f b; in \"x${a}\"",
		"a = ?, b = { q = 1; }",
	),
	(
		"let f = x: x; g = x: x; c = null; b = g c; a = f b; in \"x${a}\"",
		"a = ?, b = ?, c = null",
	),
	(
		"let f = x: x; b = null; a = f b; in builtins.stringLength (a)",
		"a = ?, b = null",
	),
	(
		"let f = x: x; g = p: let a = f p; in \"x${a}\"; n = null; in g n",
		"a = ?, p = null",
	),
	(
		"(q: let f = x: y: x; b = null; c = throw \"c\"; a = f b c; in \"x${a}\") 1",
		"a = ?, b = null",
	),
	(
		"let f = x: x; g = x: x; c = null; a = f (g c); in \"x${a}\"",
		"a = ?, c = null",
	),
	// Defaults of selections.
	(
		"let d = { }; in (d.port or null) + 1",
		"d.port or null = null",
	),
	(
		"let c = { port = null; }; d = { }; in (d.port or c.port) + 1",
		"d.port or c.port = null",
	),
	(
		"let d = { port = \"p\"; }; in 1 + (d.port or 2)",
		"d.port or 2 = \"p\"",
	),
	(
		"let d = 4; in (d.port or null) + 1",
		"d.port or null = null",
	),
	(
		"let d.a = { x = 1; }; in (d.a.y.z or null) + 1",
		"d.a.y.z or null = null",
	),
	(
		"let f = d: (d.port or null) + 1; in f (builtins.fromJSON \"{}\")",
		"d.port or null = null",
	),
	// Computed names.
	(
		"let k = \"foo\"; bar = 5; cfg = { foo = null; }; in cfg.${k}.bar",
		"cfg.${k} = null",
	),
	(
		"let f = k: cfg: cfg.${k}.bar; bar = 5; in f \"foo\" { foo = null; }",
		"cfg.${k} = null",
	),
	(
		"let k = \"v\"; s = { ${k} = null; }; in s.v + 1",
		"s.v = ${k} = null;",
	),
	// Inherited names.
	(
		"let a = 1; x = null; s = { inherit (x) a; }; in s.a",
		"x = null",
	),
	(
		"let x = { b = 8; }; s = { inherit (x) a; }; in s.a",
		"x = { b = 8; }",
	),
	(
		"let s = { v = null; }; in let inherit (s) v; in v + 1",
		"v = null",
	),
	("let v = null; s = { inherit v; }; in s.v + 1", "s.v = null"),
	(
		"let s = rec { p = null; q = p; }; t = { inherit (s) q; }; u = t // { z = 1; }; in \"a\" + u.q",
		"u.q = null",
	),
	// Sets written in several places.
	(
		"let c = { a = { x = 1; }; a.y = null; }; in c.a.y.z",
		"c.a.y = null",
	),
	("let c.a.x = 1; c.a.y = null; in c.a.y + 1", "c.a.y = null"),
	(
		"let defaults = { port = 80; }; f = cfg: \"u\" + cfg.port; in f (defaults // { host = \"a\"; })",
		"cfg.port = 80",
	),
	(
		"let defaults = { port = \"80\"; }; f = user: let cfg = defaults // user; in \"u\" + cfg.port; in f { port = 80; }",
		"cfg.port = 80",
	),
	(
		"let cfg = { web = { host = \"a\"; port = 80; }; }; in cfg.web.prot",
		"cfg.web = { host = \"a\"; port = 80; }",
	),
	// `with`, whose sets are looked up from the inside, after all other names.
	("with { a = { }; }; with { b = 1; }; a.b + 1", "a = { }"),
	(
		"with { v = \"outer\"; }; with { v = null; }; v + 1",
		"v = null",
	),
	("let v = null; in with { v = 3; }; v + 1", "v = null"),
	("let s = { v = null; }; in with s; v + 1", "v = null"),
	(
		"let f = s: with s; with { w = 1; }; v + 1; in f { v = null; }",
		"v = null",
	),
	(
		"with builtins.fromJSON \"{\\\"v\\\":null}\"; v + 1",
		"v = ?",
	),
	// Parameters and their defaults.
	("let f = x: x + 1; in f null", "x = null"),
	(
		"let x = \"o\"; f = { x }: x + 1; in f { x = null; }",
		"x = null",
	),
	("let f = { a ? 1 }: a + 1; in f { a = null; }", "a = null"),
	("let f = { a ? null }: a + 1; in f { }", "a = null"),
	(
		"let f = { a ? null }: a + 1; g = _: { }; in f (g 1)",
		"a = null",
	),
	(
		"let f = { a, ... }@all: all.a + 1; in f { a = null; }",
		"all.a = null",
	),
	("let f = x: let y = x + 1; in y + 2; in f null", "x = null"),
	(
		"let f = { x ? \"d${y}\", y ? null }: x; in f { }",
		"y = null",
	),
	(
		"let mk = { config }: { r = \"p\" + config.port; }; in (mk { config = { port = null; }; }).r",
		"config.port = port = null;",
	),
	// A call that has returned made the value, and another one is running.
	(
		"let node = value: prev: builtins.seq prev.out { out = \"x\" + value; }; bad = node null { out = \"\"; }; good = node \"ok\" bad; in good.out",
		"value = ?",
	),
	(
		"let node = value: prev: builtins.seq prev.out { out = \"x\" + value; }; bad = node null { out = \"\"; }; good = node null bad; in good.out",
		"value = ?",
	),
	(
		"let f = c: if c ? prev then c.prev.v + 1 else { v = c.foo.bar; }; bad = f { foo = null; }; in f { foo = { bar = 1; }; prev = bad; }",
		"c.foo = foo = null;",
	),
	// Calls whose last argument is not the one asked for.
	("let f = x: y: x + y; h = f null; in h 3", "x = ?, y = 3"),
	(
		"let f = a: b: a + b; mk = x: f (x + 1); in mk 1 \"s\"",
		"a = ?, b = \"s\"",
	),
	("let f = x: y: x + y; in f null 3", "x = null, y = 3"),
	(
		"let f = x: y: z: x + y + z; in f 1 null 3",
		"x = 1, y = null",
	),
	(
		"let f = x: y: z: x + y + z; in (f 1 2) null",
		"x + y = ?, z = null",
	),
	(
		"let f = x: y: z: x + y + z; g = f 1; in g null 3",
		"x = ?, y = null",
	),
	("let f = x: y: x + y; in (f 1) null", "x = 1, y = null"),
	(
		"let f = x: y: x + y; in (f null) null",
		"x = null, y = null",
	),
	(
		"let f = a: b: a + b; mk = x: f (x + 1); in (mk 1) \"s\"",
		"a = ?, b = \"s\"",
	),
	(
		"let g = a: b: c: a; f = x: (y: z: x + y + z); in f (g 1 2 3) null 3",
		"x = ?, y = null",
	),
	(
		"let s = { __functor = self: x: x + null; }; in s 26",
		"x = ?",
	),
	("builtins.head (map (x: x + 1) [ null ])", "x = ?"),
	// Branches.
	(
		"let on = false; v = if on then \"a\" else null; in v + 1",
		"v = null",
	),
	(
		"let on = 1 == 2; v = if on then \"a\" else null; in builtins.seq on (v + 1)",
		"v = null",
	),
	(
		"let on = 1 == 2; v = if on then w else x; w = 2; x = null; in v + 1",
		"v = ?",
	),
	(
		"let on = 1 == 2; v = if on then \"a\" else null; in \"x${v}\"",
		"v = null",
	),
	("let v = if v2 then 1 else 2; v2 = null; in v", "v2 = null"),
	("let v = let w = null; in w; in v + 1", "v = null"),
	// Values that are computed.
	("let f = x: x; v = f null; in v + 1", "v = ?"),
	// The part of an expression that failed.
	(
		"let path = null; in \"/srv/${path}\" != \"\"",
		"path = null",
	),
	// Of these, only the operand at fault, since another one may not have been
	// computed.
	("let a = \"x\"; b = null; in a && b", "a = \"x\""),
	("let a = \"x\"; b = \"x\"; in a || b", "a = \"x\""),
	("let a = true; b = 2; in a -> b", "b = 2"),
	("let f = a: b: a // b; in f { } null", "b = null"),
	("let f = a: b: a - b; in f \"x\" 3", "a = \"x\""),
	(
		"let ok = \"a\"; path = null; in \"/srv/${ok}/${path}\"",
		"path = null",
	),
	("rec { v = null; w = v + 1; }.w", "v = null"),
	// Either operand of a sum can be the wrong one.
	(
		"let cfg = { port = \"80\"; }; in cfg.port + 1",
		"cfg.port = \"80\"",
	),
	(
		"let port = 8080; host = \"h\"; in port + host",
		"port = 8080, host = \"h\"",
	),
	("let f = x: x + 1; in f \"a\"", "x = \"a\""),
	("let a = null; b = null; in a + b", "a = null, b = null"),
	(
		"let s = { outPath = null; }; in s + \"x\"",
		"s = { outPath = null; }",
	),
	// The last one was not used.
	(
		"let a = 1; b = null; c = \"z\"; in a + b + c",
		"a = 1, b = null",
	),
	// A call gave the value, not what is passed to it.
	(
		"let ports = { }; portOf = name: ports.${name} or null; in \"x${portOf \"db\"}\"",
		"portOf \"db\" = ?",
	),
	(
		"\"n\" + builtins.stringLength \"abc\"",
		"builtins.stringLength \"abc\" = ?",
	),
	(
		"let cfg = { host = null; }; hostOf = c: c.host; in \"x${hostOf cfg}\"",
		"hostOf cfg = ?, cfg = { host = null; }",
	),
	(
		"let s = { user = null; }; inherit (s) user; in \"x${user}\"",
		"user = null",
	),
	// An element of a list written in the call, without those not computed.
	(
		"let h = { ip = null; }; e = throw \"no\"; in builtins.concatStringsSep \",\" [ \"a\" h.ip e ]",
		"h.ip = null",
	),
];

/// Where each value used ends.
const ENDS: &str = "r: builtins.concatStringsSep \", \" (map (o:
	let
		last = builtins.elemAt o.through (builtins.length o.through - 1);
		end =
			if o.unknown != null then \"?\"
			else if o.through != [ ] then last.expression + (if last ? attribute then \".${last.attribute}\" else \"\")
			else o.set_at.expression;
	in \"${o.expression} = ${end}\") r.operands)";

/// The arguments that evaluate `code` from the command line.
fn given(code: &str) -> Vec<String> {
	vec!["--expr".to_owned(), code.to_owned()]
}

#[test]
fn names_the_right_origin_or_none() {
	let project = project(&[]);
	let codes: Vec<String> = ORIGINS.iter().map(|(code, _)| (*code).to_owned()).collect();
	let expected: Vec<String> = ORIGINS.iter().map(|(_, end)| (*end).to_owned()).collect();
	let reported = reports(project.path(), &codes, |_| vec![], ENDS);
	assert_cases(&codes, &reported, &expected);
	// Code from the command line has positions of its own.
	let reported = reports(project.path(), &codes, |index| given(&codes[index]), ENDS);
	assert_cases(&codes, &reported, &expected);
}

#[test]
fn says_which_values_were_passed_to_a_call() {
	let project = project(&[(
		"default.nix",
		"let\n\tid = x: x;\n\thost = null;\n\tname = id host;\nin \"run ${name}\"\n",
	)]);
	contains_in_order(
		&failure(project.path(), &["--file", "default.nix"]),
		&[
			"`name` is `id host`  default.nix:4:9",
			"origin not determined: it is computed by `id host`",
			"`host`, passed to `id host`, is `null`  default.nix:3:9",
		],
	);
}

/// The expression an error is said to be raised at, and the steps to it, each
/// with what it is needed by and what it needs. A value that is said to be
/// computed last follows.
const STEPS: &[(&str, &str)] = &[
	("let a = 1; in a.b", "a.b | the value of the file > a.b"),
	(
		"let f = x: x + 1; in f \"a\"",
		"1 | the value of the file > f \"a\"; `f` < f \"a\" > 1",
	),
	(
		"let pkg = with outer; with inner; host; outer = { host = \"h-${name}\"; }; inner = { other = 1; }; name = \"n-${pkg}\"; in \"run ${name}\"",
		"${name} | the value of the file > \"run ${name}\" | `name` < \"h-${name}\"; `pkg` < \"n-${pkg}\" > host; `outer.host` < host",
	),
	(
		"let a = b; b = \"x${b}\"; in \"y${a}\"",
		"${b} | the value of the file > \"y${a}\"; `a` < \"y${a}\" | `b`",
	),
	(
		"let a = throw \"t\"; in \"x\" + a",
		"throw \"t\" | the value of the file > a; `a` < a; `builtins.throw` < throw \"t\"",
	),
	// The operator or builtin fails, not the value it computed last.
	(
		"let f = x: x; s = null; u = f s; in \"a${u}\"",
		"${u} | the value of the file > \"a${u}\"",
	),
	(
		"let f = x: x; s = null; u = f s; in builtins.stringLength u",
		"builtins.stringLength u | the value of the file > builtins.stringLength u; `builtins.stringLength` < builtins.stringLength u",
	),
	(
		"let a = null; in a + \"x\"",
		"a + \"x\" | the value of the file > a + \"x\"",
	),
	(
		"let a = null; in \"x\" + a",
		"a | the value of the file > a",
	),
	(
		"{ __functor = null; } 2",
		"{ __functor = null; } 2 | the value of the file",
	),
	(
		"let a = 7; b = null; in a < b",
		"< | the value of the file > a < b",
	),
	(
		"let a = 7; b = \"s\"; in builtins.head [ (a - b) ]",
		"- | the value of the file > builtins.head [ (a - b) ]; the list element `a - b` < builtins.head [ (a - b) ]",
	),
	(
		"let a = null; in \"${\"ok\"}/${a}/y\"",
		"${a} | the value of the file > \"${\"ok\"}/${a}/y\"",
	),
	(
		"let f = x: null; in builtins.concatStringsSep \",\" [ \"s\" (f 1) ]",
		"builtins.concatStringsSep \",\" [ \"s\" (f 1) ] | the value of the file > builtins.concatStringsSep \",\" [ \"s\" (f 1) ]; `builtins.concatStringsSep` < builtins.concatStringsSep \",\" [ \"s\" (f 1) ] | computed last: f 1",
	),
	// Values that end in one that needs them.
	("let x = x; in x", "x | the value of the file | `x`"),
	(
		"rec { a = if true then a else 2; }.a",
		"if true then a else 2 | the value of the file | `a`",
	),
	(
		"rec { a = if a then 1 else 2; }.a",
		"a | the value of the file | `a` < a > a",
	),
	(
		"let s = { a = s.a.b 1; }; in s.a",
		"s.a.b | the value of the file > s.a | `s.a` < s.a.b > s.a.b",
	),
];

const STEP: &str = "r:
	let
		by = sign: at: step: if at == null || at.expression == (step.written.expression or null) then \"\" else \" ${sign} ${at.expression}\";
		show = step: if step.type != \"step\" then step.type else step.name + by \"<\" step.needed_at step + by \">\" step.waiting_for step;
		all = builtins.concatStringsSep \"; \";
	in r.raised_at.expression + \" | \"
		+ (if r.cycle == null then all (map show r.chain) else all (map show r.cycle.reached_through) + \" | \" + all (map show r.cycle.links))
		+ (if r.computed_last or null == null then \"\" else \" | computed last: \" + r.computed_last.expression)";

#[test]
fn says_what_needs_each_step() {
	let project = project(&[]);
	let codes: Vec<String> = STEPS.iter().map(|(code, _)| (*code).to_owned()).collect();
	let expected: Vec<String> = STEPS.iter().map(|(_, steps)| (*steps).to_owned()).collect();
	let reported = reports(project.path(), &codes, |_| vec![], STEP);
	assert_cases(&codes, &reported, &expected);
}

#[test]
fn names_the_value_a_failing_builtin_computed_last() {
	let project = project(&[(
		"default.nix",
		"let\n\tjoin = list: builtins.concatStringsSep \",\" list;\nin join (map (host: host.port) [ { port = 80; } ])\n",
	)]);
	contains_in_order(
		&failure(project.path(), &["--file", "default.nix"]),
		&[
			"Raised at default.nix:2:15, in `join`",
			"The value the failing operation computed last, which need not be the one at fault:",
			"`host.port`  default.nix:3:21",
		],
	);
	// An element of a list that is the result of a call.
	std::fs::write(
		project.path().join("default.nix"),
		"let\n\tport = _: null;\nin builtins.concatStringsSep \",\" [ \"s\" (port \"http\") ]\n",
	)
	.expect("write default.nix");
	contains_in_order(
		&failure(project.path(), &["--file", "default.nix"]),
		&[
			"The value the failing operation computed last, which need not be the one at fault:",
			"`port \"http\"`  default.nix:3:41",
		],
	);
}

/// Where strings are said to have a dependency from: the operations with their
/// operands, `=` for those that leave the text as it is and `?` for those that
/// others can be meant in place of, and the source with its line.
const SOURCES: &[(&str, &str)] = &[
	// Operations that leave the text as it is.
	("let\na = \"${../f}\";\nin a + \"\"", "a= < path 2"),
	(
		"let\na = builtins.toFile \"x\" \"t\";\nin a + \"\"",
		"a= < builtin 2",
	),
	(
		"let\na = \"run ${../f}\";\nin \"\" + a + (if a == \"\" then \"x\" else \"\")",
		"\"\" + a= < a < ../f < path 2",
	),
	// Sources that are used twice.
	(
		"let\na = \"${../f}\";\nb = \"${../f}\";\nin builtins.seq a (builtins.seq b (a + \"/x\"))",
		"a < path 3?",
	),
	(
		"let\na = builtins.toFile \"x\" \"t\";\nb = builtins.toFile \"x\" \"t\";\nin builtins.seq a (builtins.seq b (a + \"/x\"))",
		"a < builtin 3?",
	),
	(
		"let\na = \"one ${../f}\";\nb = \"two ${../f}\";\nin builtins.seq a (builtins.seq b a)",
		"../f < path 2",
	),
	// Values that are made strings by the operation.
	("\"a\" + ../f", "path 1"),
	("let x.outPath = ../f; in \"${x}\"", "path 1"),
	// More values than are looked at.
	(
		"builtins.toJSON (builtins.genList (i: if i == 300 then \"${../f}\" else i) 301)",
		"unknown",
	),
];

#[test]
fn finds_the_source_of_a_dependency_that_is_used_again() {
	let project = project(&[("f", "text")]);
	let codes: Vec<String> = SOURCES.iter().map(|(code, _)| (*code).to_owned()).collect();
	let expected: Vec<String> = SOURCES.iter().map(|(_, from)| (*from).to_owned()).collect();
	let reported = reports(
		project.path(),
		&codes,
		|_| vec![],
		"r: builtins.concatStringsSep \", \" (map (d:
			let
				others = x: if x.other_places or 0 > 0 then \"?\" else \"\";
				hop = h: \"${h.part.expression or h.operation}${if h.unchanged or false then \"=\" else \"\"}${others h} < \";
			in builtins.concatStringsSep \"\" (map hop d.through) + (if d.incomplete or false then \"... < \" else \"\")
				+ (if d.source.type == \"unknown\" then \"unknown\" else \"${d.source.type} ${toString d.source.location.line}\") + others d.source) r.dependencies)",
	);
	assert_cases(&codes, &reported, &expected);
}

#[test]
fn says_that_an_imported_file_did_not_compile() {
	let project = project(&[
		("default.nix", "{ a = import ./broken.nix; }\n"),
		("broken.nix", "{ b = nothing; }\n"),
	]);
	let text = failure(project.path(), &["--file", "default.nix", "a"]);
	contains_in_order(
		&text,
		&[
			"error: undefined variable 'nothing'",
			"Raised at broken.nix:1:7",
			"the file with the error did not compile, so none of its values was being computed",
		],
	);
	assert!(!text.contains("there is no chain"), "{text}");
}

/// The names of the values of a cycle, and of those of them that are said to
/// lead to it, which none can.
const CYCLE: &str = "r:
	let
		names = links: builtins.concatMap (l: if l.type == \"step\" && l.kind == \"value\" then [ l.name ] else [ ]) links;
		cycle = if r.cycle == null then [ ] else names r.cycle.links;
	in builtins.concatStringsSep \" \" (builtins.sort builtins.lessThan cycle)
		+ (if r.cycle == null then \"unknown\" else if r.cycle.complete then \"\" else \" or more\")
		+ builtins.concatStringsSep \"\" (map (note: \" note: ${note}\") (builtins.filter (note: r.cycle.complete or true || builtins.match \"not all names between .*\" note == null) r.unknown))
		+ builtins.concatStringsSep \"\" (map (n: \" outside: ${n}\") (builtins.filter (n: builtins.elem n cycle) (names (r.cycle.reached_through or [ ]))))";

#[test]
fn shows_all_of_a_cycle_and_only_that() {
	let project = project(&[]);
	let mut codes: Vec<String> = vec![];
	let mut expected: Vec<String> = vec![];
	// Cycles of one to five values, each of which computes something with the
	// next one, only names it, or does so in turns.
	for length in 1..=5 {
		for style in 0..3 {
			let bindings = |prefix: &str| -> String {
				(0..length)
					.map(|index| {
						let next = format!("{prefix}v{}", (index + 1) % length);
						if style == 0 || style == 1 && index % 2 == 0 {
							format!("v{index} = \"x${{{next}}}\"; ")
						} else if index == 0 {
							format!("v{index} = \"y${{{next}}}\"; ")
						} else {
							format!("v{index} = {next}; ")
						}
					})
					.collect()
			};
			let names: Vec<String> = (0..length).map(|index| format!("`v{index}`")).collect();
			for code in [
				format!("let {}top = v0; in top", bindings("")),
				format!("rec {{ {}top = v0; }}.top", bindings("")),
				format!(
					"let fix = f: let x = f x; in x; in (fix (self: {{ {}top = self.v0; }})).top",
					bindings("self.")
				),
				format!(
					"let fix = f: let x = f x; in x; over = final: prev: {{ {}}}; in (fix (final: let prev = {{ top = \"t${{final.v0}}\"; }}; in prev // over final prev)).top",
					bindings("final.")
				),
			] {
				codes.push(code);
				expected.push(names.join(" "));
			}
		}
	}
	for (code, names) in [
		(
			"rec { flag = false; a = if flag then b else c; b = a; c = \"x${a}\"; }.a",
			"`a` `c`",
		),
		(
			"rec { a = if true then b else \"n\"; b = m; m = \"m${d}\"; d = \"d${a}\"; }.a",
			"`a` `b` `d` `m`",
		),
		(
			"rec { outer = { host = target; }; inner = { other = 1; }; target = \"t${url}\"; url = with outer; with inner; host; }.url",
			"`outer.host` `target` `url`",
		),
		(
			"rec { flag = 1 == 2; a = if flag then b else c; b = d; d = \"n\"; c = \"x${a}\"; }.a",
			"`a` `c`",
		),
		(
			"let c = { a = { x = c.b; }; a.y = c.a.x; b = \"b${c.a.y}\"; }; in c.a.y",
			"`c.a.x` `c.a.y` `c.b`",
		),
		("rec { a = let z = 1; in c; c = \"x${a}\"; }.a", "`a` `c`"),
		("rec { a = assert true; c; c = \"x${a}\"; }.a", "`a` `c`"),
		("let d = { }; a = d.p or b; b = \"b\" + a; in a", "`a` `b`"),
		("let a = b * 2; b = c - 1; c = -a; in a", "`a` `b` `c`"),
		(
			"let f = a: rec { n = m * 2; m = a.n / 1; }; x = f x; in x.n",
			"`m` `n`",
		),
		(
			"let p = { x ? \"d${y}\", y ? \"e${x}\" }: x; in p { }",
			"the default of `x` the default of `y`",
		),
		(
			"let p = { x ? \"d${y}\", y ? \"e${z}\", z ? \"f${x}\" }: x; in p { }",
			"the default of `x` the default of `y` the default of `z`",
		),
		(
			"let v = builtins.head [ (\"a\" + v) ]; in v",
			"`v` the list element `\"a\" + v`",
		),
		// Names that only calls lead to.
		("let v = builtins.head [ v ]; in v", "`v` or more"),
		(
			"let f = _: { v = v; }; v = \"a${(f 1).v}\"; in v",
			"`v` or more",
		),
		(
			"let k = \"a\"; s = { a = \"p${t}\"; }; t = s.${k}; in s.a",
			"`s.a` `t`",
		),
	] {
		codes.push(code.to_owned());
		expected.push(names.to_owned());
	}
	let reported = reports(project.path(), &codes, |_| vec![], CYCLE);
	assert_cases(&codes, &reported, &expected);
	let reported = reports(project.path(), &codes, |index| given(&codes[index]), CYCLE);
	assert_cases(&codes, &reported, &expected);
}

/// Shapes a string loses store dependencies in, with the derivations of
/// those that are reported and the number of notes on what is not known.
/// All tools have names of the same length, so that the texts cut from their
/// paths are equal.
const LOSSES: &[(&str, &str)] = &[
	// One operation that runs for two derivations with equal results.
	(
		"let f = d: strip (tail \"${d}/share/applications/browser.desktop\"); in second (map f [ a b ])",
		"bbb 0",
	),
	(
		"let f = d: \"cp \" + strip (tail \"${d}/share/applications/browser.desktop\"); in second (map f [ a b ])",
		"bbb 0",
	),
	(
		"let f = d: \"cp ${strip (tail \"${d}/x\")}\"; in builtins.seq (f a) (f b)",
		"bbb 0",
	),
	// More of them than are told apart by their text.
	(
		"let l = map (n: strip (tail \"${tool \"t${toString n}\"}/bin/run\")) (builtins.genList (n: n + 10) 12); in builtins.deepSeq l (builtins.elemAt l 10)",
		"t20 0",
	),
	// Short strings, whole and as a part.
	("strip (tail \"${a}/bin/run\")", "aaa 0"),
	("\"exec ${strip (tail \"${a}/bin/run\")}\"", "aaa 0"),
	("\"exec \" + strip (tail \"${a}/bin/run\")", "aaa 0"),
	(
		"builtins.concatStringsSep \":\" [ (strip (tail \"${a}/bin\")) (strip (tail \"${b}/bin\")) ]",
		"aaa bbb 0",
	),
	// A literal is not the string that lost them.
	("builtins.seq (strip (tail \"${a}/bin\")) \"/bin\"", "0"),
	(
		"builtins.seq (strip (tail \"${a}/bin\")) (builtins.trace \"t\" (\"x\" + \"y\"))",
		"0",
	),
	(
		"builtins.head [ (\"x\" + \"y\") (strip (tail \"${a}/bin\")) ]",
		"0",
	),
	(
		"builtins.seq (strip (tail \"${a}/bin\")) (\"x\" + \"/bin\")",
		"0",
	),
	// Equal strings with dependencies, made from different ones.
	(
		"let f = d: \"${c}\" + strip (tail \"${d}/share/x\"); in second (map f [ a b ])",
		"1",
	),
	(
		"let f = d: \"${c}\" + strip (tail \"${d}/share/x\"); in f a",
		"aaa 0",
	),
];

#[test]
fn credits_a_loss_to_the_right_derivation_or_none() {
	let project = project(&[]);
	let codes: Vec<String> = LOSSES
		.iter()
		.map(|(code, _)| {
			format!(
				"let
	tool = name: derivation {{ inherit name; system = \"x86_64-linux\"; builder = \"/bin/sh\"; }};
	a = tool \"aaa\"; b = tool \"bbb\"; c = tool \"ccc\";
	strip = builtins.unsafeDiscardStringContext;
	tail = s: builtins.substring (builtins.stringLength \"${{a}}\") (-1) s;
	second = l: builtins.deepSeq l (builtins.elemAt l 1);
in {code}\n"
			)
		})
		.collect();
	let expected: Vec<String> = LOSSES.iter().map(|(_, lost)| (*lost).to_owned()).collect();
	let reported = reports(
		project.path(),
		&codes,
		|_| vec![],
		"r: builtins.concatStringsSep \" \" (builtins.sort builtins.lessThan (map (d: d.source.name) r.dropped) ++ [ (toString (builtins.length r.unknown)) ])",
	);
	assert_cases(&codes, &reported, &expected);
}

/// Modules with a definition that is wrong, with the definitions said to be
/// meant, those that are only possible, and the number of notes.
const DEFINITIONS: &[(&str, &str)] = &[
	(
		"{ lib, ... }: lib.mkMerge [ { web.port = lib.mkDefault 80; } (lib.mkIf false { web.port = 81; }) { web.port = lib.mkForce \"e\"; } ]",
		"web.port = lib.mkForce \"e\"; | | 0",
	),
	(
		"{ hosts.a = { config, ... }: { port = \"e\"; }; port = 1; }",
		"port = \"e\"; | | 0",
	),
	(
		"let common = { web.port = \"e\"; }; in { imports = [ common ]; }",
		"web.port = \"e\"; | | 0",
	),
	(
		"let port = \"e\"; web = { inherit port; }; in { inherit web; }",
		"port | | 0",
	),
	(
		"{ lib, ... }: { config = lib.mkMerge ([ { web.name = \"n\"; } ] ++ lib.optional true { web.port = \"e\"; }); }",
		"web.port = \"e\"; | | 0",
	),
	(
		"{ extra.home.imports = [ { web.port = 1; } ]; web.port = \"e\"; }",
		"web.port = \"e\"; | | 0",
	),
	(
		"{ imports = [ { web.name = \"a\"; } ]; web.name = \"b\"; }",
		"web.name = \"a\"; web.name = \"b\"; | | 0",
	),
	(
		"{ web = if true then { port = \"e\"; } else { port = \"other\"; }; }",
		"port = \"e\"; | | 0",
	),
	// Two with the value of the message, one of which is turned off.
	(
		"{ lib, ... }: { imports = [ { web.port = lib.mkIf false \"e\"; } ]; web.port = \"e\"; }",
		"| web.port = lib.mkIf false \"e\"; web.port = \"e\"; | 0",
	),
	// One that is not in effect, with the value of one that is.
	(
		"{ lib, ... }: let f = v: { web.port = lib.mkForce v; }; in { imports = [ (f \"e\") ]; web.port = \"e\"; }",
		"| web.port = \"e\"; | 0",
	),
	// The default of an option, which the message gives as a definition.
	(
		"{ lib, ... }: { options.own = lib.mkOption { type = lib.types.port; default = \"e\"; }; config = { own = lib.mkIf false \"e\"; web.port = 1; }; }",
		"| own = lib.mkIf false \"e\"; | 0",
	),
	(
		"{ lib, ... }: { options.own = lib.mkOption { type = lib.types.port; default = \"e\"; }; config = { own = \"e\"; web.port = 1; }; }",
		"own = \"e\"; | | 0",
	),
	// Made by a function.
	(
		"{ lib, ... }: { web = lib.genAttrs [ \"port\" ] (name: \"e\"); }",
		"| | 1",
	),
	(
		"{ imports = map (x: x) [ { web.port = \"e\"; } ]; }",
		"| | 1",
	),
	// An element of a list.
	(
		"{ lib, config, ... }: { options.own = lib.mkOption { type = lib.types.listOf lib.types.port; }; config = { own = [ 80 \"e\" ]; web.port = builtins.elemAt config.own 1; }; }",
		"\"e\" | | 0",
	),
	(
		"{ lib, config, ... }: { options.own = lib.mkOption { type = lib.types.listOf lib.types.port; }; config = { own = [ 80 ] ++ [ \"e\" ]; web.port = builtins.elemAt config.own 1; }; }",
		"| own = [ 80 ] ++ [ \"e\" ]; | 0",
	),
	// Another name of the option.
	(
		"{ lib, ... }: { imports = [ (lib.mkRenamedOptionModule [ \"svc\" \"p\" ] [ \"web\" \"port\" ]) ]; options.warnings = lib.mkOption { }; config.svc.p = \"e\"; }",
		"| config.svc.p = \"e\"; | 0",
	),
	(
		"{ lib, ... }: { imports = [ (lib.mkAliasOptionModule [ \"svc\" \"p\" ] [ \"web\" \"port\" ]) { svc.p = \"e\"; } ]; }",
		"| svc.p = \"e\"; | 0",
	),
	// A function of the user's with the name of one of the library.
	(
		"let mkForce = x: if x == \"e\" then 80 else \"e\"; in { web.port = mkForce 80; imports = [ { web.port = mkForce \"e\"; } ]; }",
		"| web.port = mkForce 80; web.port = mkForce \"e\"; | 0",
	),
	// A module that names a file which was not read.
	(
		"{ imports = [ { _file = \"other.nix\"; web.port = \"e\"; } ]; }",
		"| web.port = \"e\"; | 0",
	),
	// A message that is not one of the module system.
	(
		"{ web.name = \"n\"; web.port = throw \"The option `web.name' is no longer used\"; }",
		"| | 0",
	),
];

/// The same for whole evaluations, given `lib`.
const EVALUATIONS: &[(&str, &str)] = &[
	// Another evaluation in the same file.
	(
		"let ok = lib.evalModules { modules = [ ../options.nix { web.port = 80; } ]; }; bad = lib.evalModules { modules = [ ../options.nix { web.port = \"e\"; } ]; }; in builtins.seq ok.config.web.port bad.config.web.port",
		"| web.port = \"e\"; | 0",
	),
	// One whose definition is equal to one that only a call gives.
	(
		"let mk = n: { web.name = n; }; ok = lib.evalModules { modules = [ ../options.nix { web.name = \"a\"; } ]; }; bad = lib.evalModules { modules = [ ../options.nix (mk \"a\") { web.name = \"b\"; } ]; }; in builtins.seq ok.config.web.name bad.config.web.name",
		"| web.name = \"b\"; web.name = \"a\"; | 0",
	),
	(
		"let ok = lib.evalModules { modules = [ ../options.nix { web.port = \"w\"; } ]; }; in (lib.evalModules { modules = [ ../options.nix (import ../wrong.nix) ]; }).config.web.port",
		"| web.port = \"w\"; web.port = \"w\"; | 0",
	),
	(
		"let ok = lib.evalModules { modules = [ ../options.nix { web.port = \"e\"; } ]; }; in (lib.evalModules (builtins.listToAttrs [ { name = \"modules\"; value = [ ../options.nix ] ++ map (v: { web.port = v; }) [ \"e\" ]; } ])).config.web.port",
		"| web.port = \"e\"; | 0",
	),
	// A module that is turned off.
	(
		"(lib.evalModules { modules = [ ../options.nix ../off.nix { disabledModules = [ ../off.nix ]; web.port = \"e\"; } ]; }).config.web.port",
		"| web.port = \"e\"; | 0",
	),
	// One definition in a file and one in a module without a name.
	(
		"(lib.evalModules { modules = [ ../options.nix ../named.nix { web.name = \"b\"; } ]; }).config.web.name",
		"web.name = \"a\"; | web.name = \"b\"; | 0",
	),
	(
		"(lib.evalModules { modules = [ ../options.nix { imports = lib.optionals true [ { web.port = \"e\"; } ]; } ]; }).config.web.port",
		"| web.port = \"e\"; | 0",
	),
	// NixOS names modules without a name by the file that passes them.
	(
		"(import ../system.nix lib { modules = [ ../named.nix { web.port = \"e\"; } ]; }).config.web.port",
		"web.port = \"e\"; | | 0",
	),
	(
		"let mk = v: { modules = [ { web = lib.genAttrs [ \"port\" ] (_: v); } ]; }; ok = import ../system.nix lib { modules = [ { web.port = \"e\"; } ]; }; in (import ../system.nix lib (mk \"e\")).config.web.port",
		"| web.port = \"e\"; | 0",
	),
	// A module without a name that is written in a file.
	(
		"(lib.evalModules { modules = [ ../options.nix (import ../wrong.nix) ]; }).config.web.port",
		"| web.port = \"w\"; | 0",
	),
];

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn lists_the_definitions_a_message_is_about_and_no_others() {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let project = project(&[
		(
			"options.nix",
			"{ lib, ... }: {\n\toptions.port = lib.mkOption { type = lib.types.port; default = 1; };\n\toptions.web.port = lib.mkOption { type = lib.types.port; };\n\toptions.web.name = lib.mkOption { type = lib.types.str; };\n\toptions.extra = lib.mkOption { type = lib.types.anything; default = { }; };\n\toptions.hosts = lib.mkOption { default = { }; type = lib.types.attrsOf (lib.types.submodule {\n\t\toptions.port = lib.mkOption { type = lib.types.port; };\n\t\toptions.url = lib.mkOption { type = lib.types.str; };\n\t}); };\n}\n",
		),
		("off.nix", "{ web.port = 7; }\n"),
		("named.nix", "{ web.name = \"a\"; }\n"),
		("wrong.nix", "{ web.port = \"w\"; }\n"),
		(
			"system.nix",
			"lib: args: lib.evalModules { modules = [ ./options.nix ] ++ map (lib.setDefaultModuleLocation (builtins.unsafeGetAttrPos \"modules\" args).file) args.modules; }\n",
		),
		(
			"run.nix",
			"{ nixpkgs, case }:\nlet config = ((import (nixpkgs + \"/lib\")).evalModules { modules = [ ./options.nix (./cases + \"/${case}.nix\") ]; }).config; in\nbuiltins.seq (if config.hosts == { } then null else config.hosts.a.port) (builtins.seq (if case == \"6\" then config.web.name else null) (builtins.seq (config.own or null) config.web.port))\n",
		),
	]);
	let select = "r: let list = l: map (d: d.expression) l; in builtins.concatStringsSep \" \" (list r.definitions ++ [ \"|\" ] ++ builtins.concatMap (c: list c.definitions) r.candidates ++ [ \"|\" (toString (builtins.length r.unknown)) ])";
	let codes: Vec<String> = DEFINITIONS
		.iter()
		.map(|(code, _)| (*code).to_owned())
		.collect();
	let expected: Vec<String> = DEFINITIONS
		.iter()
		.map(|(_, end)| (*end).to_owned())
		.collect();
	let reported = reports(
		project.path(),
		&codes,
		|index| {
			[
				"--file",
				"run.nix",
				"--argstr",
				"case",
				&index.to_string(),
				"--arg",
				"nixpkgs",
				&nixpkgs,
			]
			.map(str::to_owned)
			.to_vec()
		},
		select,
	);
	assert_cases(&codes, &reported, &expected);
	let codes: Vec<String> = EVALUATIONS
		.iter()
		.map(|(code, _)| format!("let lib = import {nixpkgs}/lib; in {code}"))
		.collect();
	let expected: Vec<String> = EVALUATIONS
		.iter()
		.map(|(_, end)| (*end).to_owned())
		.collect();
	let reported = reports(project.path(), &codes, |_| vec![], select);
	assert_cases(&codes, &reported, &expected);
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn names_what_gave_an_option_no_value() {
	let text = module_failure(
		"{ lib, config, ... }: {\n\toptions.note = lib.mkOption { type = lib.types.str; };\n\tconfig.note = lib.mkIf false \"n\";\n\tconfig.web.host = config.note;\n}\n",
	);
	contains_in_order(
		&text,
		&[
			"error: The option `note' was accessed but has no value defined.",
			"Definitions of `note` in your files, which gave it no value:",
			"extra.nix:3:2",
			"`note` is declared at:",
			"extra.nix:2:2",
		],
	);
	assert!(!text.contains("the message is about"), "{text}");
	assert!(!text.contains("that the message names"), "{text}");
}

/// `config` in a submodule is not that of the whole system.
#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree"]
fn reads_config_of_the_module_it_is_an_argument_of() {
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let project = project(&[]);
	let options = "({ lib, ... }: { options.port = lib.mkOption { type = lib.types.port; }; options.hosts = lib.mkOption { type = lib.types.attrsOf (lib.types.submodule { options.port = lib.mkOption { type = lib.types.port; }; options.url = lib.mkOption { type = lib.types.str; }; }); }; })";
	let codes: Vec<String> = [
		"{ port = 9; hosts.a = { config, ... }: { port = 8080; url = \"http://\" + config.port; }; }",
		"{ hosts.a = { config, ... }: { port = 8080; url = \"http://\" + config.port; }; }",
		"({ config, ... }: { port = 9; hosts.a = { port = 8080; url = \"http://\" + config.port; }; })",
	]
	.map(|module| {
		format!(
			"((import {nixpkgs}/lib).evalModules {{ modules = [ {options} {module} ]; }}).config.hosts.a.url"
		)
	})
	.to_vec();
	let reported = reports(
		project.path(),
		&codes,
		|_| vec![],
		"r: builtins.concatStringsSep \", \" (builtins.concatMap (o: map (d: \"${o.expression} = ${d.expression}\") o.definitions ++ (if o.unknown == null then [ ] else [ o.unknown ])) r.operands)",
	);
	let expected = ["port = 8080;", "port = 8080;", "port = 9;"]
		.map(|definition| format!("config.port = {definition}"));
	assert_cases(&codes, &reported, &expected);
}
