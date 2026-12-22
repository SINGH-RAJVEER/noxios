//! `noxi lint`, `noxi names`, `noxi fix --with` and `noxi lsp`: static
//! analysis on the evaluator's parser, run through the real executable.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};

use noxi_test_support::{TempDir, tempdir};
use serde_json::{Value, json};

fn project(files: &[(&str, &str)]) -> TempDir {
	let directory = tempdir().expect("temporary directory");
	for (name, text) in files {
		let path = directory.path().join(name);
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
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
				"store = local?root={}\nsubstituters =\nflake-registry =\nbuild-users-group =\n",
				root.join(".store").display(),
			),
		);
	command
}

fn run(root: &Path, args: &[&str]) -> Output {
	noxi(root).args(args).output().expect("run noxi")
}

fn stdout(output: &Output) -> String {
	String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
	String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The diagnostics of `noxi lint --json`.
fn lint_json(root: &Path, args: &[&str]) -> (Option<i32>, Value) {
	let mut all = vec!["lint", "--json"];
	all.extend_from_slice(args);
	let output = run(root, &all);
	let report = serde_json::from_slice(&output.stdout)
		.unwrap_or_else(|_| panic!("JSON report\n{}{}", stdout(&output), stderr(&output)));
	(output.status.code(), report)
}

/// `(line, code)` of each diagnostic.
fn codes(report: &Value) -> Vec<(u64, String)> {
	report["diagnostics"]
		.as_array()
		.unwrap()
		.iter()
		.map(|d| {
			(
				d["line"].as_u64().unwrap(),
				d["code"].as_str().unwrap().to_owned(),
			)
		})
		.collect()
}

const SHAPES: &str = r#"let
	config = { port = 8080; host = "localhost"; };
	mk = { name, version, debug ? false }: "${name}-${version}";
	n = 1;
	f = x: x;
in
{
	a = config.prot;
	b = n.attr;
	c = "abc".x;
	d = n 1;
	e = mk { name = "x"; };
	g = mk { name = "x"; version = "1"; colour = "red"; };
	h = 1 + "x";
	i = if n then 1 else 2;
	j = "port ${n}";
	ok1 = config.port or 80;
	ok2 = f { anything = 1; };
	ok3 = config ? prot;
	ok4 = (x: x.foo) { foo = 1; };
	ok5 = { __functor = self: x: x; } 1;
	ok6 = mk { name = "x"; version = "1"; };
	ok7 = config // { extra = true; };
	ok8 = (config // builtins.fromJSON "{}").anything;
}
"#;

#[test]
fn lint_reports_definite_shape_errors_and_nothing_on_valid_lines() {
	let root = project(&[("shapes.nix", SHAPES)]);
	let (code, report) = lint_json(root.path(), &["shapes.nix"]);
	assert_eq!(code, Some(1), "{report:#}");
	let found = codes(&report);
	let expected = [
		(8, "missing-attribute"),
		(9, "select-non-set"),
		(10, "select-non-set"),
		(11, "not-a-function"),
		(12, "missing-argument"),
		(13, "unexpected-argument"),
		(14, "invalid-operand"),
		(15, "invalid-operand"),
		(16, "invalid-interpolation"),
	];
	for (line, code) in expected {
		assert!(
			found.iter().any(|(l, c)| *l == line && c == code),
			"no {code} on line {line}: {found:?}"
		);
	}
	// The `ok` lines are valid code: no diagnostic may point at them.
	assert!(
		found.iter().all(|(line, _)| *line < 17),
		"false positive: {found:?}"
	);
	let text = stdout(&run(root.path(), &["lint", "shapes.nix"]));
	assert!(text.contains("did you mean `port`?"), "{text}");
	assert!(
		text.contains("shapes.nix:8:13: error[missing-attribute]"),
		"{text}"
	);
	assert!(
		text.contains("without its required argument `version`"),
		"{text}"
	);
	assert!(
		text.contains("argument `colour`, which it does not accept"),
		"{text}"
	);
}

#[test]
fn lint_treats_unknown_values_as_unknown() {
	let source = r#"{ lib, pkgs, config, ... }@args:
let
	cfg = config.services.foo;
	merged = { a = 1; } // args;
	pick = s: s.whatever;
	dynamic = { ${lib.name} = 1; };
in
with pkgs;
{
	x = cfg.enable && cfg.port + 1 > 0;
	y = merged.anything;
	z = pick { };
	w = dynamic.other;
	v = hello.override { };
	u = builtins.map (p: p.name) [ ];
	t = (import ./missing.nix).attr;
	s = "${toString 1}" + lib.version;
	r = if args ? x then args.x else 1;
}
"#;
	let root = project(&[("module.nix", source)]);
	let (code, report) = lint_json(root.path(), &["module.nix"]);
	assert_eq!(code, Some(0), "{report:#}");
	assert_eq!(report["errors"], 0, "{report:#}");
}

#[test]
fn lint_fails_on_missing_paths_and_bad_options() {
	let root = project(&[]);
	let output = run(root.path(), &["lint", "missing.nix"]);
	assert_eq!(output.status.code(), Some(2));
	assert!(stderr(&output).contains("cannot read 'missing.nix'"));
	let output = run(root.path(), &["lint", "--bogus", "x.nix"]);
	assert_eq!(output.status.code(), Some(2));
	let output = run(root.path(), &["lint"]);
	assert_eq!(output.status.code(), Some(2));
}

const NAMES: &str = "let
	lib = { a = 1; b = 2; map = 3; };
	pkgs = { a = 10; hello = \"h\"; };
	b = 5;
in
with lib;
with pkgs;
[ a b hello map ]
";

#[test]
fn names_explain_bindings_with_scopes_and_builtins() {
	let root = project(&[("names.nix", NAMES)]);
	// `a`: only the two `with` scopes can supply it.
	let output = run(root.path(), &["names", "names.nix:8:3"]);
	assert!(output.status.success(), "{}", stderr(&output));
	let text = stdout(&output);
	assert!(
		text.contains("the first of these `with` sets that has attribute `a` supplies it"),
		"{text}"
	);
	let pkgs = text.find("`with pkgs;`").expect(&text);
	let lib = text.find("`with lib;`").expect(&text);
	assert!(pkgs < lib, "innermost first: {text}");
	// `b`: the `let` binding wins over both `with` scopes.
	let text = stdout(&run(root.path(), &["names", "names.nix:8:5"]));
	assert!(text.contains("resolved: `let` binding `b` at"), "{text}");
	assert!(text.contains("`with lib;` at"), "{text}");
	assert!(text.contains("a lexical binding"), "{text}");
	// `map`: the builtin wins even though `lib` has `map`.
	let text = stdout(&run(root.path(), &["names", "--json", "names.nix:8:15"]));
	let json: Value = serde_json::from_str(&text).unwrap();
	assert_eq!(json["resolution"]["kind"], "builtin", "{json:#}");
	assert_eq!(json["withScopes"].as_array().unwrap().len(), 2);
	// The binding of `b` shadows the `with` scopes at its use.
	let text = stdout(&run(root.path(), &["names", "names.nix:4:2"]));
	assert!(text.contains("used 1 time"), "{text}");
	assert!(
		text.contains("takes precedence over these inner `with` scopes"),
		"{text}"
	);
}

#[test]
fn names_fail_without_a_name_or_a_position() {
	let root = project(&[("names.nix", NAMES), ("broken.nix", "let a = ; in a")]);
	let output = run(root.path(), &["names", "names.nix:8:1"]);
	assert_eq!(output.status.code(), Some(1));
	assert!(stderr(&output).contains("no name at names.nix:8:1"));
	let output = run(root.path(), &["names", "names.nix"]);
	assert_eq!(output.status.code(), Some(2));
	let output = run(root.path(), &["names", "broken.nix:1:13"]);
	assert_eq!(output.status.code(), Some(1));
	assert!(
		stderr(&output).contains("parse-error"),
		"{}",
		stderr(&output)
	);
}

#[test]
fn lint_warns_about_ambiguous_with() {
	let root = project(&[("names.nix", NAMES)]);
	let (code, report) = lint_json(root.path(), &["names.nix"]);
	assert_eq!(code, Some(0), "warnings do not fail: {report:#}");
	let ambiguous: Vec<_> = codes(&report)
		.into_iter()
		.filter(|(_, c)| c == "ambiguous-with")
		.collect();
	// `a` and `hello` come from a `with`; `b` and `map` do not.
	assert_eq!(ambiguous.len(), 2, "{report:#}");
}

/// The value of a file under `noxi eval`.
fn evaluate(root: &Path, file: &str) -> String {
	let output = run(root, &["eval", "--json", "--file", file]);
	assert!(output.status.success(), "{}", stderr(&output));
	stdout(&output)
}

#[test]
fn fix_with_keeps_the_value_of_the_code() {
	let source = "let
	lib = { a = 1; b = 2; map = 3; greet = n: \"hi \" + n; };
	b = 5;
in
with lib; {
	x = [ a b (map greet [ \"x\" ]) ];
	inherit a;
}
";
	for style in ["inherit", "select"] {
		let root = project(&[("f.nix", source)]);
		let before = evaluate(root.path(), "f.nix");
		let output = run(
			root.path(),
			&["fix", "--with", "--style", style, "--write", "f.nix"],
		);
		let rewritten = std::fs::read_to_string(root.path().join("f.nix")).unwrap();
		if style == "select" {
			// `inherit a;` cannot be qualified; the select style refuses.
			assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
			assert!(
				stderr(&output).contains("use the inherit style"),
				"{}",
				stderr(&output)
			);
			assert_eq!(rewritten, source);
			continue;
		}
		assert!(output.status.success(), "{}", stderr(&output));
		assert!(
			rewritten.contains("let inherit (lib) a greet; in {"),
			"{rewritten}"
		);
		assert!(!rewritten.contains("with lib"), "{rewritten}");
		assert_eq!(evaluate(root.path(), "f.nix"), before, "{rewritten}");
	}
	let source = "let pkgs = { hello = \"h\"; xs = [ 1 ]; }; in with pkgs; [ hello ] ++ xs\n";
	let root = project(&[("g.nix", source)]);
	let before = evaluate(root.path(), "g.nix");
	let output = run(
		root.path(),
		&["fix", "--with", "--style", "select", "g.nix"],
	);
	assert!(output.status.success(), "{}", stderr(&output));
	assert_eq!(
		stdout(&output),
		"let pkgs = { hello = \"h\"; xs = [ 1 ]; }; in [ pkgs.hello ] ++ pkgs.xs\n"
	);
	std::fs::write(root.path().join("g.nix"), stdout(&output)).unwrap();
	assert_eq!(evaluate(root.path(), "g.nix"), before);
}

#[test]
fn fix_with_refuses_rewrites_that_could_change_meaning() {
	let root = project(&[("names.nix", NAMES)]);
	let output = run(root.path(), &["fix", "--with", "--write", "names.nix"]);
	assert_eq!(output.status.code(), Some(1));
	let err = stderr(&output);
	assert!(err.contains("could also come from `with lib;`"), "{err}");
	assert!(err.contains("could also come from `with pkgs;`"), "{err}");
	assert_eq!(
		std::fs::read_to_string(root.path().join("names.nix")).unwrap(),
		NAMES
	);
	// The set expression names a binding the rewrite would capture.
	let source = "let a = { a = { x = 1; }; }; in with a; a.x\n";
	let root = project(&[("c.nix", source)]);
	let output = run(root.path(), &["fix", "--with", "c.nix"]);
	assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
	assert!(stderr(&output).contains("no name in the body comes from this `with`"));
	let output = run(root.path(), &["fix", "names.nix"]);
	assert_eq!(output.status.code(), Some(2));
}

const SHELL: &str = r#"let
	tag = "v1";
in
{
	buildPhase = ''
		echo ${HOME}
		echo ${1}
		echo ${name:-default}
		echo ''${tag}
		echo ''${PWD} ''${out}
	'';
	installPhase = ''
		for tag in a b; do echo ''${tag}; done
	'';
	quoted = "${tag} \${HOME}";
}
"#;

#[test]
fn lint_finds_shell_expansions_read_as_nix() {
	let root = project(&[("shell.nix", SHELL)]);
	let (code, report) = lint_json(root.path(), &["shell.nix"]);
	assert_eq!(code, Some(1), "{report:#}");
	let found = codes(&report);
	assert!(
		found.contains(&(6, "shell-expansion".to_owned())),
		"{found:?}"
	);
	assert!(
		found.contains(&(7, "shell-expansion".to_owned())),
		"{found:?}"
	);
	assert!(
		found.contains(&(8, "shell-expansion".to_owned())),
		"{found:?}"
	);
	assert!(
		found.contains(&(9, "escaped-interpolation".to_owned())),
		"{found:?}"
	);
	// Shell variables, a variable the shell sets, and Nix interpolations
	// of bindings are left alone.
	assert!(
		found.iter().all(|(line, _)| (6..=9).contains(line)),
		"{found:?}"
	);
	let diagnostics = report["diagnostics"].as_array().unwrap();
	let default = diagnostics.iter().find(|d| d["line"] == 8).unwrap();
	assert!(
		default["message"].as_str().unwrap().contains("URI literal"),
		"{default:#}"
	);
	assert_eq!(default["fix"]["edits"][0]["text"], "''");
	let home = diagnostics.iter().find(|d| d["line"] == 6).unwrap();
	assert_eq!(home["severity"], "error");
}

#[test]
fn lint_explains_shell_syntax_that_breaks_parsing() {
	let source = "{\n\tscript = ''\n\t\techo ${#arr[@]}\n\t'';\n\tother = \"${PATH%:*}\";\n}\n";
	let root = project(&[("bad.nix", source)]);
	let output = run(root.path(), &["lint", "bad.nix"]);
	assert_eq!(output.status.code(), Some(1));
	let text = stdout(&output);
	assert!(text.contains("error[parse-error]"), "{text}");
	assert!(text.contains("the length of a shell variable"), "{text}");
	assert!(text.contains("''${#arr[@]}"), "{text}");
	assert!(
		stderr(&output).contains("1 with syntax errors"),
		"{}",
		stderr(&output)
	);
}

/// Write each expression to a file of its own, evaluate it with
/// `noxi eval`, and return the diagnostics of `noxi lint` for it.
fn evaluated_and_linted(expressions: &[&str]) -> Vec<(String, Vec<Value>)> {
	let names: Vec<String> = (0..expressions.len())
		.map(|i| format!("e{i}.nix"))
		.collect();
	let files: Vec<(&str, &str)> = names
		.iter()
		.map(String::as_str)
		.zip(expressions.iter().copied())
		.collect();
	let root = project(&files);
	let arguments: Vec<&str> = names.iter().map(String::as_str).collect();
	let (_, report) = lint_json(root.path(), &arguments);
	files
		.iter()
		.map(|(name, expression)| {
			evaluate(root.path(), name);
			let found = report["diagnostics"]
				.as_array()
				.unwrap()
				.iter()
				.filter(|d| d["file"] == *name)
				.cloned()
				.collect();
			((*expression).to_owned(), found)
		})
		.collect()
}

#[test]
fn lint_merges_definitions_as_the_parser_does() {
	let valid = [
		"{ a = rec { b = 1; c = b; }; a.d = 2; }.a.b",
		"{ a.d = 2; a = rec { b = 1; }; }.a.b",
		"{ a = rec { b = d; }; a.d = 2; }.a.b",
		"{ x.a = rec { b = d; }; x.a.d = 2; }.x.a.b",
		"{ a = { b = rec { c = d; }; }; a.b.d = 3; }.a.b.c",
		"let b = 5; in { a = rec { b = 1; }; a.d = b; }.a.d",
		"let a = rec { b = d; }; a.d = 2; in a.b",
		"let d = 1; in { a = rec { b = d.x; }; a.d = { x = 3; }; }.a.b",
		"let b = { x = 1; }; in { a.d = 2; a = rec { b = 3; c = b.x; }; }.a.c",
	];
	for (expression, found) in evaluated_and_linted(&valid) {
		assert!(found.is_empty(), "{expression}: {found:#?}");
	}
	// The `rec` of a later definition has no effect, and a name that no
	// merged definition has is still missing.
	let root = project(&[
		("later.nix", "{ a.d = 2; a = rec { b = 1; c = b; }; }.a.c"),
		("typo.nix", "{ a = rec { b = 1; }; a.d = 2; }.a.e"),
	]);
	let (_, report) = lint_json(root.path(), &["later.nix", "typo.nix"]);
	let found: Vec<_> = codes(&report).into_iter().map(|(_, code)| code).collect();
	assert_eq!(
		found,
		["undefined-variable", "missing-attribute"],
		"{report:#}"
	);
	for file in ["later.nix", "typo.nix"] {
		assert!(!run(root.path(), &["eval", "--file", file]).status.success());
	}
}

/// Code whose faulty part a condition keeps from being evaluated.
const GUARDED: &[&str] = &[
	"let s = { a = 1; }; in if s ? b then s.b else 0",
	"let x = null; in x != null && x.enable",
	"let x = null; in x == null || x.enable",
	"let x = false; in x -> (1 + \"a\" == 2)",
	"let proxy = null; in if proxy != null then \"export http_proxy=${proxy}\" else \"\"",
	"let optionalString = c: s: if c then s else \"\"; cfg = { port = null; }; in optionalString (cfg.port != null) \"--port ${cfg.port}\"",
	"let lib = { optionalAttrs = c: s: if c then s else { }; }; cfg = { }; in lib.optionalAttrs (cfg ? port) { inherit (cfg) port; }",
	// The condition or the guarded code has a name.
	"let optionalString = c: s: if c then s else \"\"; cfg = { port = null; }; hasPort = cfg.port != null; in optionalString hasPort \"${cfg.port}\"",
	"let cfg = { port = null; }; flag = \"--port ${cfg.port}\"; in if cfg.port != null then flag else \"\"",
	"let cfg = { port = null; }; inherit (cfg) port; in if cfg.port != null then \"${port}\" else \"\"",
	"let cfg = { port = null; }; in with cfg; if cfg.port != null then \"${port}\" else \"\"",
	// The analysis cannot decide the condition, or it is another function.
	"let x = null; in if builtins.isAttrs x then x.a else 0",
	"let x = null; in if builtins.length [ ] == 1 && x != null then x.a else 0",
	"let when = c: v: if c then v else 0; x = null; in when (x != null) x.a",
	"let port = null; optionalString = c: s: if c then s else \"\"; in optionalString false \"--port ${port}\"",
	// A binding without uses.
	"let s = { a = 1; }; inherit (s) a b; in a",
];

#[test]
fn lint_reports_no_errors_on_guarded_code() {
	let mut silent = 0;
	for (expression, found) in evaluated_and_linted(GUARDED) {
		assert!(
			found.iter().all(|d| d["severity"] == "warning"),
			"{expression}: {found:#?}"
		);
		silent += usize::from(found.is_empty());
	}
	// A test of the same value that is certain leaves nothing to report.
	assert!(silent >= 9, "only {silent} are silent");
}

#[test]
fn lint_keeps_errors_that_guards_do_not_cover() {
	let failing = [
		// The guard holds, tests something else, or guards the other branch.
		(
			"let s = { a = 1; }; in if s ? a then s.b else 0",
			"missing-attribute",
		),
		(
			"let s = { a = 1; }; in if s ? b then 0 else s.b",
			"missing-attribute",
		),
		("let x = null; in x == null && x.enable", "select-non-set"),
		(
			"let s = { a = 1; }; t = { }; in if t ? b then 0 else s.b",
			"missing-attribute",
		),
		// One use of the binding is not guarded.
		(
			"let cfg = { port = null; }; flag = \"${cfg.port}\"; in [ (if cfg.port != null then flag else \"\") flag ]",
			"invalid-interpolation",
		),
		// Undefined names fail wherever they are.
		("if false then nope else 1", "undefined-variable"),
	];
	for (expression, code) in failing {
		let root = project(&[("e.nix", expression)]);
		let (status, report) = lint_json(root.path(), &["e.nix"]);
		assert_eq!(status, Some(1), "{expression}: {report:#}");
		assert_eq!(codes(&report), [(1, code.to_owned())], "{expression}");
		let output = run(root.path(), &["eval", "--json", "--file", "e.nix"]);
		assert!(!output.status.success(), "{expression}");
	}
	// Faults in branches that nothing decides are what the check is for.
	for source in [
		"{ enable }: let s = { a = 1; }; in if enable then s.b else 0",
		// Comparing the value with something unknown does not guard it.
		"{ n }: let size = 8; in if n == size then 0 else \"${size}\"",
	] {
		let root = project(&[("f.nix", source)]);
		let (status, report) = lint_json(root.path(), &["f.nix"]);
		assert_eq!(status, Some(1), "{source}: {report:#}");
	}
}

#[test]
fn global_names_are_the_ones_the_evaluator_has() {
	let root = project(&[]);
	let features = |command: &mut Command| {
		let config = command
			.get_envs()
			.find(|(name, _)| *name == "NIX_CONFIG")
			.and_then(|(_, value)| value)
			.unwrap()
			.to_string_lossy()
			.into_owned();
		command.env(
			"NIX_CONFIG",
			format!(
				"{config}extra-experimental-features = nix-command flakes fetch-tree fetch-closure dynamic-derivations\n"
			),
		);
	};
	let eval = |file: &str| -> Value {
		let mut command = noxi(root.path());
		features(&mut command);
		let output = command
			.args(["eval", "--impure", "--json", "--file", file])
			.output()
			.unwrap();
		assert!(output.status.success(), "{}", stderr(&output));
		serde_json::from_slice(&output.stdout).unwrap()
	};
	std::fs::write(
		root.path().join("builtins.nix"),
		"builtins.attrNames builtins",
	)
	.unwrap();
	let mut names: Vec<String> = eval("builtins.nix")
		.as_array()
		.unwrap()
		.iter()
		.map(|name| name.as_str().unwrap().to_owned())
		.collect();
	assert!(names.len() > 100, "{names:?}");
	names.extend(["curPos", "foo", "splicedPackages"].map(str::to_owned));
	let forms: Vec<String> = names
		.iter()
		.flat_map(|name| [name.clone(), format!("__{name}")])
		// `__curPos` is syntax, not a name.
		.filter(|name| name != "__curPos")
		.collect();
	// The evaluator: which names does a `with` not supply?
	let mut source = String::from("let w = {\n");
	for name in &forms {
		source.push_str(&format!("\"{name}\" = \"WITH\";\n"));
	}
	source.push_str("}; global = x: !(builtins.isString x && x == \"WITH\"); in with w; [\n");
	for name in &forms {
		source.push_str(&format!("(global {name})\n"));
	}
	source.push(']');
	std::fs::write(root.path().join("with.nix"), source).unwrap();
	let evaluated = eval("with.nix");
	// The analysis: which names are undefined without a `with`?
	std::fs::write(
		root.path().join("list.nix"),
		format!("[\n{}\n]\n", forms.join("\n")),
	)
	.unwrap();
	let (_, report) = lint_json(root.path(), &["list.nix"]);
	let undefined: Vec<u64> = codes(&report).into_iter().map(|(line, _)| line).collect();
	for (i, name) in forms.iter().enumerate() {
		let global = evaluated[i].as_bool().unwrap();
		assert_eq!(
			global,
			!undefined.contains(&(i as u64 + 2)),
			"`{name}` is global in the evaluator: {global}"
		);
	}
}

#[test]
fn double_underscore_names_come_from_with() {
	let source = "with { __foo = 1; __map = 3; a = 2; }; [ a __foo __map ]";
	let root = project(&[
		("d.nix", source),
		("fetch.nix", "with { a = 1; }; [ a (__getFlake or 1) ]"),
	]);
	let text = stdout(&run(root.path(), &["names", "d.nix:1:44"]));
	assert!(
		text.contains("supplies `__foo` if its set has that attribute"),
		"{text}"
	);
	let before = evaluate(root.path(), "d.nix");
	assert_eq!(before.trim(), "[2,1,3]");
	let output = run(root.path(), &["fix", "--with", "--write", "d.nix"]);
	assert!(output.status.success(), "{}", stderr(&output));
	let rewritten = std::fs::read_to_string(root.path().join("d.nix")).unwrap();
	assert!(rewritten.contains("__foo __map a; in"), "{rewritten}");
	assert_eq!(evaluate(root.path(), "d.nix"), before);
	// Whether `__getFlake` is a builtin depends on a setting.
	let root = project(&[("f.nix", "with { a = 1; }; [ a __getFlake ]")]);
	let output = run(root.path(), &["fix", "--with", "f.nix"]);
	assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
	assert!(stderr(&output).contains("experimental feature"));
}

#[test]
fn lint_explains_default_values_of_names_with_underscores() {
	let root = project(&[
		("a.nix", "{ buildPhase = ''echo ${MY_VAR:-bar} ${x:-y}''; }"),
		(
			"b.nix",
			"{ HOME_DIR ? \"/h\" }: ''echo ${HOME_DIR:-/tmp} ${XDG_CONFIG_HOME:-$HOME/.config}''\n",
		),
	]);
	let (code, report) = lint_json(root.path(), &["a.nix"]);
	assert_eq!(code, Some(1), "{report:#}");
	let found = report["diagnostics"].as_array().unwrap();
	assert_eq!(found.len(), 2, "{report:#}");
	assert_eq!(found[0]["code"], "shell-expansion");
	assert_eq!(found[0]["severity"], "error");
	assert!(
		found[0]["message"]
			.as_str()
			.unwrap()
			.contains("a shell default-value expansion, but Nix reads it as a function"),
		"{report:#}"
	);
	assert_eq!(found[0]["fix"]["edits"][0]["text"], "''");
	// This one evaluates, to the text without `${` and `}`.
	assert_eq!(found[1]["severity"], "warning");
	assert!(
		found[1]["message"]
			.as_str()
			.unwrap()
			.contains("contains the plain text `x:-y`"),
		"{report:#}"
	);
	std::fs::write(root.path().join("uri.nix"), "\"${x:-y}\"").unwrap();
	assert_eq!(evaluate(root.path(), "uri.nix").trim(), "\"x:-y\"");
	// Only the second expansion keeps the file from being parsed.
	let (_, report) = lint_json(root.path(), &["b.nix"]);
	let messages: Vec<&str> = report["diagnostics"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|d| d["code"] == "shell-expansion")
		.map(|d| d["message"].as_str().unwrap())
		.collect();
	assert_eq!(messages.len(), 2, "{report:#}");
	assert!(!messages[0].contains("does not parse"), "{messages:?}");
	assert!(messages[0].contains("${HOME_DIR:-/tmp}"), "{messages:?}");
	assert!(messages[1].contains("does not parse"), "{messages:?}");
}

#[test]
fn escaped_interpolations_are_reported_only_where_the_shell_lacks_the_name() {
	let quiet = r#"{ runCommand, writeText, mkDerivation, env }:
let name = "n"; out = "o"; dev = "d"; dir = "x"; file = "f"; lines = "l"; opt = "p"; flag = "q"; in
{
	a = runCommand name { } ''mkdir -p ''${out}; echo ''${name}'';
	b = runCommand "x" { inherit dir; } ''echo ''${dir}'';
	c = runCommand "x" env ''echo ''${dir}'';
	d = mkDerivation { outputs = [ "out" "dev" ]; installPhase = ''mkdir ''${dev}''; };
	e = runCommand "x" { } ''
		printf -v dir '%s' 1; mapfile -t file < x; readarray lines < y
		while getopts "a:" opt; do echo ''${opt}; done
		echo ''${dir} ''${file} ''${lines}
	'';
	f = writeText "template.js" "const s = `\${name} \${flag}`";
	g = mkDerivation (env // { buildPhase = ''echo ''${flag}''; });
}
"#;
	let loud = r#"{ runCommand, writeShellScript, mkDerivation }:
let flag = "f"; out = "o"; in
{
	a = runCommand "x" { } ''echo ''${flag}'';
	b = mkDerivation { buildPhase = ''echo ''${flag}''; };
	c = writeShellScript "x" ''echo ''${out}'';
}
"#;
	let root = project(&[("quiet.nix", quiet), ("loud.nix", loud)]);
	let (_, report) = lint_json(root.path(), &["quiet.nix"]);
	assert_eq!(codes(&report), [], "{report:#}");
	let (_, report) = lint_json(root.path(), &["loud.nix"]);
	let expected: Vec<_> = [4, 5, 6]
		.map(|line| (line, "escaped-interpolation".to_owned()))
		.into();
	assert_eq!(codes(&report), expected, "{report:#}");
}

#[cfg(unix)]
#[test]
fn lint_reads_each_directory_once_and_prints_safe_text() {
	let root = project(&[
		("d/a.nix", "{ a = 1; }"),
		("e.nix", "\"\u{1b}[2J\u{202e}\" + 1 + 2 + nope\u{20}\n"),
	]);
	std::os::unix::fs::symlink(".", root.path().join("d/loop")).unwrap();
	std::os::unix::fs::symlink("../d", root.path().join("d/again")).unwrap();
	let (_, report) = lint_json(root.path(), &["d"]);
	assert_eq!(report["files"], 1, "{report:#}");
	let text = stdout(&run(root.path(), &["lint", "e.nix"]));
	assert!(text.contains("undefined variable `nope`"), "{text}");
	assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text:?}");
	assert!(text.contains("\u{241b}[2J"), "{text:?}");
}

/// Lint a directory of real Nixpkgs code and return the errors.
fn nixpkgs_errors(nixpkgs: &Path, dir: &str) -> Vec<Value> {
	let root = project(&[]);
	let path = nixpkgs.join(dir);
	let (_, report) = lint_json(
		root.path(),
		&[path.to_str().unwrap(), "--only", ERROR_CODES],
	);
	report["diagnostics"].as_array().unwrap().clone()
}

const ERROR_CODES: &str = "undefined-variable,not-a-function,select-non-set,missing-attribute,missing-argument,unexpected-argument,invalid-operand,invalid-interpolation,invalid-argument,shell-expansion,escaped-interpolation,parse-error";

/// The errors in the pinned Nixpkgs. All are real: the code fails whenever it
/// is evaluated, which laziness has so far avoided.
const TRUE_POSITIVES: &[(&str, u64, &str)] = &[
	// `"${ipv6Pieces}"` with `ipv6Pieces = 8`, in a `throw` message.
	("lib/network/internal.nix", 109, "invalid-interpolation"),
	// `types.null` does not exist ("Did you mean nullOr?").
	("lib/tests/misc.nix", 4701, "missing-attribute"),
	// `systems.examples.iphone32` was removed ("Did you mean iphone64?").
	("pkgs/top-level/release-cross.nix", 205, "missing-attribute"),
	// Files outside the two directories, from a sweep of all of Nixpkgs.
	("pkgs/stdenv/nix/default.nix", 28, "missing-argument"),
	("pkgs/stdenv/nix/default.nix", 28, "missing-argument"),
	("pkgs/stdenv/nix/default.nix", 28, "missing-argument"),
	("pkgs/stdenv/nix/default.nix", 35, "unexpected-argument"),
	("pkgs/stdenv/nix/default.nix", 41, "unexpected-argument"),
	(
		"pkgs/tools/security/pass/default.nix",
		55,
		"missing-attribute",
	),
	(
		"pkgs/tools/typesetting/tex/nix/default.nix",
		195,
		"missing-argument",
	),
	(
		"nixos/lib/eval-cacheable-options.nix",
		47,
		"missing-attribute",
	),
	(
		"nixos/modules/services/misc/errbot.nix",
		100,
		"select-non-set",
	),
	(
		"nixos/tests/initrd-network-openvpn/default.nix",
		4,
		"unexpected-argument",
	),
	(
		"nixos/tests/kernel-generic/default.nix",
		4,
		"unexpected-argument",
	),
	(
		"nixos/tests/networking/networkd-and-scripted.nix",
		4,
		"unexpected-argument",
	),
	(
		"nixos/tests/networking/networkmanager.nix",
		4,
		"unexpected-argument",
	),
];

#[test]
fn nixpkgs_lib_and_top_level_have_no_false_positives() {
	let Some(nixpkgs) = std::env::var_os("NOXI_NIXPKGS").map(PathBuf::from) else {
		eprintln!("NOXI_NIXPKGS is not set; skipping the Nixpkgs sweep");
		return;
	};
	let mut paths = vec!["lib", "pkgs/top-level"];
	paths.extend(TRUE_POSITIVES[3..].iter().map(|(file, ..)| *file));
	paths.dedup();
	let mut found: Vec<(String, u64, String)> = paths
		.into_iter()
		.flat_map(|path| nixpkgs_errors(&nixpkgs, path))
		.filter(|d| d["severity"] == "error")
		.map(|d| {
			let file = Path::new(d["file"].as_str().unwrap());
			(
				file.strip_prefix(&nixpkgs)
					.unwrap()
					.to_str()
					.unwrap()
					.to_owned(),
				d["line"].as_u64().unwrap(),
				d["code"].as_str().unwrap().to_owned(),
			)
		})
		.collect();
	found.sort();
	let mut expected: Vec<_> = TRUE_POSITIVES
		.iter()
		.map(|(file, line, code)| ((*file).to_owned(), *line, (*code).to_owned()))
		.collect();
	expected.sort();
	assert_eq!(found, expected);
}

struct Server {
	child: Child,
	input: ChildStdin,
	output: BufReader<ChildStdout>,
	next: u64,
}

impl Server {
	fn start(root: &Path) -> Self {
		let mut child = noxi(root)
			.arg("lsp")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.spawn()
			.expect("start noxi lsp");
		let input = child.stdin.take().unwrap();
		let output = BufReader::new(child.stdout.take().unwrap());
		Self {
			child,
			input,
			output,
			next: 1,
		}
	}

	fn send(&mut self, message: Value) {
		let body = message.to_string();
		write!(self.input, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
		self.input.flush().unwrap();
	}

	fn receive(&mut self) -> Value {
		let mut length = 0;
		loop {
			let mut line = String::new();
			assert!(
				self.output.read_line(&mut line).unwrap() > 0,
				"server closed"
			);
			let line = line.trim_end();
			if line.is_empty() {
				break;
			}
			if let Some(value) = line.strip_prefix("Content-Length: ") {
				length = value.parse().unwrap();
			}
		}
		let mut body = vec![0; length];
		self.output.read_exact(&mut body).unwrap();
		serde_json::from_slice(&body).unwrap()
	}

	fn request(&mut self, method: &str, params: Value) -> Value {
		let id = self.next;
		self.next += 1;
		self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
		loop {
			let message = self.receive();
			if message["id"] == id {
				return message;
			}
		}
	}

	fn notify(&mut self, method: &str, params: Value) {
		self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
	}

	/// The next diagnostics published for `uri`.
	fn diagnostics(&mut self, uri: &str) -> Vec<Value> {
		loop {
			let message = self.receive();
			if message["method"] == "textDocument/publishDiagnostics"
				&& message["params"]["uri"] == uri
			{
				return message["params"]["diagnostics"].as_array().unwrap().clone();
			}
		}
	}

	fn open(&mut self, path: &Path) -> String {
		let uri = format!("file://{}", path.display());
		let text = std::fs::read_to_string(path).unwrap();
		self.notify(
			"textDocument/didOpen",
			json!({"textDocument": {"uri": uri, "languageId": "nix", "version": 1, "text": text}}),
		);
		uri
	}

	fn shutdown(mut self) {
		let response = self.request("shutdown", Value::Null);
		assert_eq!(response["result"], Value::Null);
		self.notify("exit", Value::Null);
		let status = self.child.wait().unwrap();
		assert!(status.success());
	}
}

fn at(uri: &str, line: u32, character: u32) -> Value {
	json!({"textDocument": {"uri": uri}, "position": {"line": line, "character": character}})
}

#[test]
fn lsp_serves_diagnostics_definitions_hover_and_completion() {
	let root = project(&[
		(
			"default.nix",
			"let\n\t/** The answer. */\n\tanswer = 42;\n\tother = import ./other.nix;\n\ts = \"äö😀\"; t = other.vaule;\nin\nanswer + other.value\n",
		),
		("other.nix", "{\n\t/** A value. */\n\tvalue = 1;\n}\n"),
	]);
	let mut server = Server::start(root.path());
	let init = server.request("initialize", json!({"capabilities": {}}));
	assert_eq!(init["result"]["capabilities"]["definitionProvider"], true);
	server.notify("initialized", json!({}));
	let uri = server.open(&root.path().join("default.nix"));
	let diagnostics = server.diagnostics(&uri);
	let typo = diagnostics
		.iter()
		.find(|d| d["code"] == "missing-attribute")
		.unwrap_or_else(|| panic!("{diagnostics:#?}"));
	// UTF-16 columns: `\ts = "äö😀"; t = other.` is 23 code units.
	assert_eq!(
		typo["range"]["start"],
		json!({"line": 4, "character": 23}),
		"{typo:#}"
	);
	// `answer` in the body goes to its binding, with its doc comment.
	let definition = server.request("textDocument/definition", at(&uri, 6, 2));
	assert_eq!(
		definition["result"][0]["range"]["start"],
		json!({"line": 2, "character": 1})
	);
	let hover = server.request("textDocument/hover", at(&uri, 6, 2));
	let text = hover["result"]["contents"]["value"].as_str().unwrap();
	assert!(
		text.contains("`let` binding") && text.contains("The answer."),
		"{text}"
	);
	// `other.value` and `./other.nix` go to the other file.
	let other = format!("file://{}", root.path().join("other.nix").display());
	let definition = server.request("textDocument/definition", at(&uri, 6, 17));
	assert_eq!(definition["result"][0]["uri"], other, "{definition:#}");
	assert_eq!(
		definition["result"][0]["range"]["start"],
		json!({"line": 2, "character": 1})
	);
	let hover = server.request("textDocument/hover", at(&uri, 6, 17));
	assert!(
		hover["result"]["contents"]["value"]
			.as_str()
			.unwrap()
			.contains("A value."),
		"{hover:#}"
	);
	let definition = server.request("textDocument/definition", at(&uri, 3, 18));
	assert_eq!(definition["result"][0]["uri"], other, "{definition:#}");
	// Completion while typing an incomplete selection.
	server.notify(
		"textDocument/didChange",
		json!({"textDocument": {"uri": uri, "version": 2}, "contentChanges": [{"text": "let\n\tanswer = 42;\n\tother = import ./other.nix;\nin\nother.\n"}]}),
	);
	let diagnostics = server.diagnostics(&uri);
	assert!(
		diagnostics.iter().any(|d| d["code"] == "parse-error"),
		"{diagnostics:#?}"
	);
	let completion = server.request("textDocument/completion", at(&uri, 4, 6));
	let labels: Vec<_> = completion["result"]["items"]
		.as_array()
		.unwrap()
		.iter()
		.map(|i| i["label"].clone())
		.collect();
	assert_eq!(labels, vec![json!("value")], "{completion:#}");
	let completion = server.request("textDocument/completion", at(&uri, 4, 0));
	let labels: Vec<_> = completion["result"]["items"]
		.as_array()
		.unwrap()
		.iter()
		.map(|i| i["label"].clone())
		.collect();
	assert!(
		labels.contains(&json!("answer")) && labels.contains(&json!("map")),
		"{labels:?}"
	);
	// Unknown requests are answered with an error.
	let unknown = server.request("textDocument/unknownThing", json!({}));
	assert_eq!(unknown["error"]["code"], -32601);
	server.shutdown();
}

#[test]
fn lsp_resolves_flake_inputs_from_the_lock_without_fetching() {
	let Some(nixpkgs) = std::env::var_os("NOXI_NIXPKGS").map(PathBuf::from) else {
		eprintln!("NOXI_NIXPKGS is not set; skipping");
		return;
	};
	let lock = json!({
		"nodes": {
			"nixpkgs": {"locked": {"type": "path", "path": nixpkgs.to_str().unwrap()}, "original": {"type": "path", "path": nixpkgs.to_str().unwrap()}},
			"missing": {"locked": {"type": "github", "owner": "o", "repo": "r", "rev": "0000000000000000000000000000000000000000", "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}, "original": {"type": "github", "owner": "o", "repo": "r"}},
			"root": {"inputs": {"nixpkgs": "nixpkgs", "missing": "missing"}},
		},
		"root": "root",
		"version": 7,
	});
	let flake = "{\n\tinputs.nixpkgs.url = \"github:NixOS/nixpkgs\";\n\toutputs = { self, nixpkgs, missing }@inputs: {\n\t\tx = inputs.nixpkgs.lib.mkIf true 1;\n\t\ty = missing.foo;\n\t\tz = inputs.nixpkgs.lib.\n\t};\n}\n";
	let root = project(&[("flake.nix", flake), ("flake.lock", &lock.to_string())]);
	let mut server = Server::start(root.path());
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("flake.nix"));
	let completion = server.request("textDocument/completion", at(&uri, 5, 25));
	let labels: Vec<String> = completion["result"]["items"]
		.as_array()
		.unwrap()
		.iter()
		.map(|i| i["label"].as_str().unwrap().to_owned())
		.collect();
	for name in ["mkIf", "genAttrs", "nixosSystem", "attrsets"] {
		assert!(
			labels.iter().any(|l| l == name),
			"no {name} in {} labels",
			labels.len()
		);
	}
	// `mkIf` is defined in the pinned Nixpkgs.
	let definition = server.request("textDocument/definition", at(&uri, 3, 27));
	let target = definition["result"][0]["uri"]
		.as_str()
		.unwrap_or_else(|| panic!("{definition:#}"));
	assert!(
		target.starts_with(&format!("file://{}/lib/", nixpkgs.display())),
		"{target}"
	);
	let hover = server.request("textDocument/hover", at(&uri, 3, 27));
	assert!(
		hover["result"]["contents"]["value"]
			.as_str()
			.unwrap()
			.contains("mkIf"),
		"{hover:#}"
	);
	// The input that is not in the store resolves to nothing, not a guess.
	let completion = server.request("textDocument/completion", at(&uri, 4, 14));
	assert_eq!(completion["result"]["items"], json!([]), "{completion:#}");
	server.shutdown();
}

#[test]
fn lsp_hovers_after_text_that_is_not_ascii() {
	let source = "let\n  s = \"ääääääää\"; z = 1;\n  # doc for q\n  q = 2; /** doc for ü */ r = 3;\nin [ z q r ]\n";
	let root = project(&[("u.nix", source)]);
	let mut server = Server::start(root.path());
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("u.nix"));
	let mut hover = |character| {
		let response = server.request("textDocument/hover", at(&uri, 4, character));
		response["result"]["contents"]["value"]
			.as_str()
			.unwrap_or_else(|| panic!("{response:#}"))
			.to_owned()
	};
	let z = hover(5);
	assert!(z.contains("u.nix:2:19") && !z.contains("doc for"), "{z}");
	assert!(hover(7).contains("doc for q"));
	assert!(hover(9).contains("doc for ü"));
	server.shutdown();
}

/// A document that takes a debug build a noticeable time to check.
fn slow_document(version: usize) -> String {
	let depth = 1500;
	format!(
		"let v{version} = 1; in [ v{version} {}{} ]\n",
		"[".repeat(depth),
		"]".repeat(depth)
	)
}

fn change(uri: &str, version: usize, text: &str) -> Value {
	json!({
		"jsonrpc": "2.0",
		"method": "textDocument/didChange",
		"params": {
			"textDocument": {"uri": uri, "version": version},
			"contentChanges": [{"text": text}],
		},
	})
}

#[test]
fn lsp_checks_only_the_last_of_a_burst_of_changes() {
	let root = project(&[("s.nix", &slow_document(1))]);
	let mut server = Server::start(root.path());
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("s.nix"));
	let last = 40;
	for version in 2..last {
		server.send(change(&uri, version, &slow_document(version)));
	}
	server.send(change(&uri, last, "undefinedName\n"));
	let mut published = 0;
	loop {
		let message = server.receive();
		assert_eq!(message["method"], "textDocument/publishDiagnostics");
		published += 1;
		assert!(published < 10, "every change is checked");
		if message["params"]["version"] == last {
			assert_eq!(
				message["params"]["diagnostics"][0]["code"],
				"undefined-variable"
			);
			break;
		}
	}
	server.shutdown();
}

#[test]
fn lsp_cancels_requests() {
	let root = project(&[("s.nix", &slow_document(1))]);
	let mut server = Server::start(root.path());
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("s.nix"));
	// The first request keeps the server busy while the others wait.
	for id in 101..=110 {
		server.send(json!({
			"jsonrpc": "2.0",
			"id": id,
			"method": "textDocument/hover",
			"params": at(&uri, 0, 18),
		}));
	}
	for id in 102..=109 {
		server.send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": id}}));
	}
	let mut cancelled = Vec::new();
	let mut answered = Vec::new();
	while cancelled.len() + answered.len() < 10 {
		let message = server.receive();
		let Some(id) = message["id"].as_u64() else {
			continue;
		};
		if message["error"]["code"] == -32800 {
			cancelled.push(id);
		} else {
			assert!(message["result"].is_object(), "{message:#}");
			answered.push(id);
		}
	}
	// Each request gets one answer, and the ones not cancelled a real one.
	assert!(
		answered.contains(&101) && answered.contains(&110),
		"{answered:?}"
	);
	assert!(
		cancelled.len() >= 6,
		"cancelled {cancelled:?}, answered {answered:?}"
	);
	server.shutdown();
}

#[test]
fn lsp_reads_input_while_its_output_is_blocked() {
	let root = project(&[("c.nix", "let a = 1; in a\n")]);
	let mut server = Server::start(root.path());
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("c.nix"));
	// More answers and more requests than two pipes hold.
	let filler = "x".repeat(200_000);
	let changed = change(&uri, 2, &format!("let a = 1; in a # {filler}\n"));
	let mut requests = Vec::new();
	for id in 1000..1300 {
		requests.push(json!({
			"jsonrpc": "2.0",
			"id": id,
			"method": "textDocument/completion",
			"params": at(&uri, 0, 14),
		}));
	}
	requests.extend(std::iter::repeat_n(changed, 5));
	let (sent, all_sent) = std::sync::mpsc::channel();
	let Server {
		mut child,
		mut input,
		mut output,
		..
	} = server;
	let writer = std::thread::spawn(move || {
		for request in requests {
			let body = request.to_string();
			if write!(input, "Content-Length: {}\r\n\r\n{body}", body.len()).is_err() {
				return None;
			}
		}
		sent.send(()).ok()?;
		Some(input)
	});
	let finished = all_sent.recv_timeout(std::time::Duration::from_secs(30));
	if finished.is_err() {
		child.kill().unwrap();
		child.wait().unwrap();
		panic!("the server stopped reading while nobody read its output");
	}
	// The answers are all there once the client reads them.
	drop(writer.join().unwrap());
	let mut text = String::new();
	output.read_to_string(&mut text).unwrap();
	assert_eq!(text.matches("\"isIncomplete\"").count(), 300);
	child.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn lsp_frees_the_old_text_of_changed_imports() {
	let big = |version: usize| {
		let mut text = format!("{{ version = {version};\n");
		for i in 0..6000 {
			text.push_str(&format!("a{i} = {{ value = {i}; name = \"n{i}\"; }};\n"));
		}
		text.push('}');
		text
	};
	let root = project(&[
		("main.nix", "let b = import ./big.nix; in b.a5\n"),
		("big.nix", &big(0)),
	]);
	let mut server = Server::start(root.path());
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("main.nix"));
	let resident = |server: &Server| -> u64 {
		std::fs::read_to_string(format!("/proc/{}/status", server.child.id()))
			.unwrap()
			.lines()
			.find_map(|line| line.strip_prefix("VmRSS:"))
			.and_then(|rest| rest.split_whitespace().next())
			.unwrap()
			.parse()
			.unwrap()
	};
	let mut settled = 0;
	for version in 1..=30 {
		std::fs::write(root.path().join("big.nix"), big(version * 1000)).unwrap();
		let definition = server.request("textDocument/definition", at(&uri, 0, 32));
		assert_eq!(
			definition["result"][0]["range"]["start"]["line"], 6,
			"{definition:#}"
		);
		if version == 5 {
			settled = resident(&server);
		}
	}
	let grown = resident(&server).saturating_sub(settled);
	assert!(
		grown < 20_000,
		"{grown} KiB more after 25 more versions of an import"
	);
	server.shutdown();
}

/// Copy `from` into `to`, writable.
fn copy_tree(from: &Path, to: &Path) {
	std::fs::create_dir_all(to).unwrap();
	for entry in std::fs::read_dir(from).unwrap() {
		let entry = entry.unwrap();
		let target = to.join(entry.file_name());
		if entry.file_type().unwrap().is_dir() {
			copy_tree(&entry.path(), &target);
		} else {
			std::fs::write(&target, std::fs::read(entry.path()).unwrap()).unwrap();
		}
	}
}

#[test]
fn fix_with_keeps_the_value_of_nixpkgs_lib() {
	let Some(nixpkgs) = std::env::var_os("NOXI_NIXPKGS").map(PathBuf::from) else {
		eprintln!("NOXI_NIXPKGS is not set; skipping");
		return;
	};
	let probe = r#"let lib = import ./lib; in
map (s: let p = lib.systems.elaborate s; in [ p.isLinux p.isMusl p.isAarch64 p.isWindows p.isDarwin p.parsed.cpu.name p.parsed.abi.name p.libc (lib.types.nullOr lib.types.str).description ])
[ "x86_64-linux" "aarch64-linux" "armv7l-linux" "x86_64-unknown-linux-musl" "x86_64-w64-mingw32" "aarch64-darwin" "powerpc64le-linux" "mips64el-linux" ]
"#;
	let root = project(&[("probe.nix", probe)]);
	copy_tree(&nixpkgs.join("lib"), &root.path().join("lib"));
	let before = evaluate(root.path(), "probe.nix");
	for file in [
		"lib/systems/inspect.nix",
		"lib/systems/parse.nix",
		"lib/systems/default.nix",
		"lib/options.nix",
	] {
		let output = run(root.path(), &["fix", "--with", "--write", file]);
		assert!(output.status.success(), "{file}: {}", stderr(&output));
		let text = std::fs::read_to_string(root.path().join(file)).unwrap();
		assert!(text.contains("let inherit ("), "{file} was not rewritten");
	}
	assert_eq!(evaluate(root.path(), "probe.nix"), before);
}
