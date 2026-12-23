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

fn noxi(root: &Path) -> Command {
	let mut command = Command::new(env!("CARGO_BIN_EXE_noxi"));
	command
		.current_dir(root)
		.env_remove("NIX_REMOTE")
		.env_remove("NIX_PATH")
		.env("NIX_CONF_DIR", root.join(".config"))
		.env("NIX_USER_CONF_FILES", "")
		.env(
			"NIX_CONFIG",
			format!(
				"store = local?root={}\nexperimental-features =\nsubstituters =\nflake-registry =\nbuild-users-group =\n",
				root.join(".store").display(),
			),
		);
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
			"Cycle (4 steps, each needing the next, and the last needing the first):",
			"1. `total` = `b.count + 1`  a.nix:1:18",
			"needs `b.count`  a.nix:1:18",
			"2. `count` = `base * 2`  b.nix:1:22",
			"3. `base` = `a.total - 1`  b.nix:1:39",
			"4. `a.total`  b.nix:1:39",
			"back to 1.",
			"How the cycle was reached",
			"`a.total`  default.nix:5:1",
		],
	);
}

#[test]
fn says_when_a_recursion_leaves_no_cycle_to_show() {
	let project = project(&[]);
	let text = failure(project.path(), &["--expr", "let a = b; b = a; in a"]);
	contains_in_order(
		&text,
		&[
			"`b` is `a`  «string»:1:16",
			"from `b`  «string»:1:9",
			"Not determined:",
			"so there is no recorded cycle",
		],
	);
	assert!(!text.contains("Cycle ("), "{text}");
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
		&failure(root, &["--expr", "with { a = { }; }; a.b + 1"]),
		&[
			"Values it used:",
			"origin not determined: `a` comes from a `with`",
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
		&[
			"`port`",
			"origin not determined: `port` is the argument's attribute if it has one, and otherwise the default `80` at default.nix:2:26",
		],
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
		&["1. `g'` = `v`  «string»:1:42"],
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
	contains_in_order(
		&text,
		&[
			"The string `run` has no store dependencies.",
			"Not determined:",
			"literals are not recorded",
		],
	);
	assert!(!text.contains("Dropped on the way"), "{text}");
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
		&["at least 7 other places produced the same text, and this is one of them"],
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
			"`cfg.group` = `user`  default.nix:5:11",
			"`cfg.user` = `with settings; owner`  default.nix:3:10",
			"`cfg.settings.owner` = `\"u-${group}\"`  default.nix:4:24",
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
fn hedges_a_cycle_whose_names_cannot_be_followed() {
	// What `self` is cannot be read from the source, and `b` has no record.
	let text = cycle(
		"let\n\tfix = f: let x = f x; in x;\nin (fix (self: rec {\n\ta = \"x${self.b}\";\n\tb = c;\n\tc = \"y${a}\";\n})).a\n",
	);
	contains_in_order(
		&text,
		&[
			"Cycle (",
			"`a` = `\"x${self.b}\"`  default.nix:4:6",
			"back to 1.",
			"Not determined:",
			"it can have more steps than are shown",
		],
	);
	// Without such a name in between, the cycle is complete.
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
fn documents_the_exit_status_of_a_failed_import() {
	let text = success(Path::new("."), &["--help"]);
	assert!(
		text.contains("the exit status is that of `noxi eval`, such as 1, or 100"),
		"{text}"
	);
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
			"the definitions in `extra.nix` that the message names could not be located by the option's name",
		],
	);
	assert!(!text.contains("none of your files take part"), "{text}");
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
			"Definitions in your files that the message is about:",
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
