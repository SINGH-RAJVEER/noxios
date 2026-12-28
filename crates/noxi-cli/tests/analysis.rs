//! `noxi lint`, `noxi names`, `noxi fix --with` and `noxi lsp`: static
//! analysis on the evaluator's parser, run through the real executable.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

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
	ok3 = config ? prt;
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
	pick = s: s.whatever or null;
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
	// `a`: both sets have it, and the inner one supplies it.
	let output = run(root.path(), &["names", "names.nix:8:3"]);
	assert!(output.status.success(), "{}", stderr(&output));
	let text = stdout(&output);
	assert!(
		text.contains("resolved: `with pkgs;` at names.nix:7:1 supplies `a`"),
		"{text}"
	);
	assert!(
		text.contains("not `with lib;` at names.nix:6:1: an inner set has the attribute"),
		"{text}"
	);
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

/// `NAMES` with sets that only a caller knows.
const UNKNOWN_SETS: &str = "{ lib, pkgs }:
let
	b = 5;
in
with lib;
with pkgs;
[ a b hello map ]
";

#[test]
fn ambiguous_with_is_what_the_file_does_not_decide() {
	let root = project(&[
		("unknown.nix", UNKNOWN_SETS),
		("names.nix", NAMES),
		(
			"mixed.nix",
			"{ pkgs }: let a = { x = 1; }; b = { y = 2; }; in with pkgs; with a; with b; [ x y z ]",
		),
		(
			"missing.nix",
			"let a = { x = 1; }; in with a; with { y = 2; }; [ x y z ]",
		),
	]);
	let (code, report) = lint_json(root.path(), &["unknown.nix"]);
	assert_eq!(code, Some(0), "warnings do not fail: {report:#}");
	// `a` and `hello` come from a `with`; `b` and `map` do not.
	assert_eq!(
		codes(&report),
		[
			(7, "ambiguous-with".to_owned()),
			(7, "ambiguous-with".to_owned())
		],
		"{report:#}"
	);
	let text = stdout(&run(root.path(), &["names", "unknown.nix:7:3"]));
	assert!(
		text.contains("the first of these `with` sets that has attribute `a` supplies it"),
		"{text}"
	);
	let pkgs = text.find("`with pkgs;`").expect(&text);
	let lib = text.find("`with lib;`").expect(&text);
	assert!(pkgs < lib, "innermost first: {text}");
	// Here the file has both sets, or every set but the outermost.
	let (_, report) = lint_json(root.path(), &["names.nix", "mixed.nix"]);
	assert_eq!(codes(&report), [], "{report:#}");
	for (column, set, others) in [
		(79, "with a;", 2),
		(81, "with b;", 2),
		(83, "with pkgs;", 2),
	] {
		let position = format!("mixed.nix:1:{column}");
		let text = stdout(&run(root.path(), &["names", "--json", &position]));
		let json: Value = serde_json::from_str(&text).unwrap();
		let resolution = &json["resolution"];
		assert_eq!(resolution["candidates"][0]["with"], set, "{json:#}");
		assert_eq!(resolution["decided"], column != 83, "{json:#}");
		assert_eq!(
			resolution["excluded"].as_array().unwrap().len(),
			others,
			"{json:#}"
		);
	}
	// No set has `z`, so evaluating it fails.
	let (code, report) = lint_json(root.path(), &["missing.nix"]);
	assert_eq!(code, Some(1), "{report:#}");
	assert_eq!(codes(&report), [(1, "undefined-variable".to_owned())]);
	let text = stdout(&run(root.path(), &["names", "missing.nix:1:55"]));
	assert!(text.contains("resolved: nothing"), "{text}");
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
	let root = project(&[("names.nix", UNKNOWN_SETS)]);
	let output = run(root.path(), &["fix", "--with", "--write", "names.nix"]);
	assert_eq!(output.status.code(), Some(1));
	let err = stderr(&output);
	assert!(err.contains("could also come from `with lib;`"), "{err}");
	assert!(err.contains("could also come from `with pkgs;`"), "{err}");
	assert_eq!(
		std::fs::read_to_string(root.path().join("names.nix")).unwrap(),
		UNKNOWN_SETS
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

#[test]
fn fix_with_decides_nested_sets_that_the_file_has() {
	let nested = "let a = { x = 1; z = 3; }; b = { y = 2; z = 4; }; in with a; with b; [ x y z ]";
	// An outer set that is itself a rewritten `with`.
	let inner = "let c = { l = { v = 1; }; }; in with (with c; l); [ v ]";
	// A use of the outer set in an inner one that is removed.
	let unread = "let u = { a = 1; }; in with u; [ (with { b = a; }; 2) a ]";
	// A function has no JSON form.
	let names = NAMES.replace("map ]", "(map (x: x) [ 1 ]) ]");
	for source in [names.as_str(), nested, inner, unread] {
		for style in ["inherit", "select"] {
			let root = project(&[("f.nix", source)]);
			let before = evaluate(root.path(), "f.nix");
			let arguments = ["fix", "--with", "--style", style, "--write", "f.nix"];
			let output = run(root.path(), &arguments);
			let text = std::fs::read_to_string(root.path().join("f.nix")).unwrap();
			assert_eq!(evaluate(root.path(), "f.nix"), before, "{text}");
			// The select style does not repeat `(with c; l)`, but rewrites
			// the `with` in it.
			let left = usize::from(source == inner && style == "select");
			assert_eq!(text.matches("with ").count(), left, "{text}");
			assert_eq!(output.status.success(), left == 0, "{}", stderr(&output));
		}
	}
}

/// The comments of `text` that the tests below use, in order.
fn comments(text: &str) -> Vec<&str> {
	text.split_inclusive(['\n', '/'])
		.flat_map(|part| part.split(' '))
		.filter(|word| word.starts_with("c-"))
		.map(str::trim)
		.collect()
}

#[test]
fn fix_with_keeps_every_comment() {
	for (used, source) in [
		(true, "let l = { a = 1; }; in with l; # c-1 \n[ a ]\n"),
		(true, "let l = { a = 1; }; in with /* c-1 */ l; [ a ]\n"),
		(
			true,
			"let l = { a = 1; }; in with l /* c-1 */; /* c-2 */ [ a ]\n",
		),
		(
			true,
			"let l = { a = 1; }; in with # c-1 \n l # c-2 \n ; # c-3 \n [ a /* c-4 */ ]\n",
		),
		(
			false,
			"let l = { a = 1; }; in with /* c-1 */ l /* c-2 */; # c-3 \n[ 2 ]\n",
		),
		(
			false,
			"let l = { a = 1; }; in with { /* c-1 */ b = 1; }; [ 2 ]\n",
		),
	] {
		for style in ["inherit", "select"] {
			let root = project(&[("f.nix", source)]);
			let before = evaluate(root.path(), "f.nix");
			let arguments = ["fix", "--with", "--style", style, "--write", "f.nix"];
			let output = run(root.path(), &arguments);
			assert!(output.status.success(), "{source}{}", stderr(&output));
			let text = std::fs::read_to_string(root.path().join("f.nix")).unwrap();
			assert_eq!(comments(&text), comments(source), "{style}: {source}{text}");
			assert_eq!(evaluate(root.path(), "f.nix"), before, "{text}");
			assert!(!text.contains("with "), "{text}");
			assert_eq!(
				used,
				text.contains("inherit (") || text.contains("l.a"),
				"{text}"
			);
		}
	}
}

#[cfg(unix)]
#[test]
fn fix_write_replaces_the_file_or_leaves_it() {
	use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
	let source = format!(
		"let l = {{ a = 1; }}; in with l; [ a ]\n# {}\n",
		"x".repeat(40_000)
	);
	let root = project(&[("real/f.nix", &source)]);
	let real = root.path().join("real/f.nix");
	let link = root.path().join("link.nix");
	symlink("real/f.nix", &link).unwrap();
	std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
	let entries = || std::fs::read_dir(root.path().join("real")).unwrap().count();
	// A limit on the size of files stands in for a full disk.
	let limited = |command: &Command| {
		let mut shell = Command::new("bash");
		shell
			.args(["-c", "trap '' XFSZ; ulimit -f 16; exec \"$@\"", "bash"])
			.arg(command.get_program())
			.args(command.get_args())
			.current_dir(root.path());
		for (name, value) in command.get_envs() {
			match value {
				Some(value) => shell.env(name, value),
				None => shell.env_remove(name),
			};
		}
		shell.output().unwrap()
	};
	let mut command = noxi(root.path());
	command.args(["fix", "--with", "--write", "link.nix"]);
	let output = limited(&command);
	assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
	assert!(
		stderr(&output).contains("was not written and is unchanged"),
		"{}",
		stderr(&output)
	);
	assert_eq!(std::fs::read_to_string(&real).unwrap(), source);
	assert_eq!(entries(), 1, "a temporary file is left");
	// Without the limit, the target of the link is replaced as a whole.
	let before = std::fs::metadata(&real).unwrap();
	let output = command.output().unwrap();
	assert!(output.status.success(), "{}", stderr(&output));
	assert!(link.is_symlink());
	let after = std::fs::metadata(&real).unwrap();
	assert_eq!(after.mode(), before.mode());
	assert_ne!(after.ino(), before.ino(), "the file was written in place");
	assert_eq!(entries(), 1);
	assert!(
		std::fs::read_to_string(&real)
			.unwrap()
			.contains("let inherit (l) a; in [ a ]")
	);
	// A file that may not be written is refused, though its directory
	// would allow replacing it.
	std::fs::write(&real, &source).unwrap();
	std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o440)).unwrap();
	if std::fs::OpenOptions::new().write(true).open(&real).is_err() {
		let output = command.output().unwrap();
		assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
		assert_eq!(std::fs::read_to_string(&real).unwrap(), source);
	}
}

/// A signal stops a fix before or after it replaces the file.
#[cfg(unix)]
#[test]
fn fix_write_leaves_no_temporary_file_when_a_signal_stops_it() {
	let source = format!(
		"let l = {{ a = 1; }}; in with l; [ a ]\n# {}\n",
		"x".repeat(8 << 20)
	);
	let root = project(&[]);
	let file = root.path().join("real/f.nix");
	std::fs::create_dir(root.path().join("real")).unwrap();
	let mut hits = 0;
	for _ in 0..8 {
		std::fs::write(&file, &source).unwrap();
		let mut child = noxi(root.path())
			.args(["fix", "--with", "--write", "real/f.nix"])
			.stderr(Stdio::null())
			.spawn()
			.unwrap();
		let entries = || std::fs::read_dir(root.path().join("real")).unwrap().count();
		while entries() == 1 && child.try_wait().unwrap().is_none() {}
		hits += usize::from(entries() == 2);
		// SAFETY: the child is not waited for if it still runs.
		unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
		child.wait().unwrap();
		assert_eq!(entries(), 1, "a temporary file is left");
		let now = std::fs::read_to_string(&file).unwrap();
		assert!(
			now == source || now.starts_with("let l = { a = 1; }; in let inherit (l) a; in [ a ]")
		);
		if hits == 2 {
			return;
		}
	}
	eprintln!("the signal came during {hits} replacements");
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

/// The checks of all the files that calls lead to read a bounded amount of code
/// together. What they do not get to is left out.
#[test]
fn lint_reads_imported_files_a_bounded_number_of_times() {
	for (lines, errors) in [(1, 4), (1000, 0)] {
		let calls = "(f 1) ".repeat(150);
		let padding = "# padding\n".repeat(lines);
		let deep = format!("{{ c }}: let f = x: [\n{padding}x ]; in [ c.gone {calls}]\n");
		let middle = "{ c }: builtins.seq c.missing (import ./g.nix { c = { }; })\n";
		let main = "[ (import ./a.nix { c = { }; }) (import ./b.nix { c = { }; })
(import ./c.nix { c = { }; }) (import ./d.nix { c = { }; }) ]\n";
		let root = project(&[
			("g.nix", &deep),
			("a.nix", middle),
			("b.nix", middle),
			("c.nix", middle),
			("d.nix", middle),
			("main.nix", main),
		]);
		let (_, report) = lint_json(root.path(), &["main.nix"]);
		assert_eq!(report["errors"], errors, "{lines}: {report:#}");
	}
}

/// Arguments that the function of another file does not accept, or cannot use.
#[test]
fn lint_checks_functions_of_other_files_with_their_arguments() {
	let root = project(&[
		("p.nix", "{ stdenv, port ? 1 }: { inherit stdenv port; }\n"),
		("open.nix", "{ stdenv, ... }: stdenv\n"),
		("g.nix", "{ cfg }: cfg.port\n"),
		(
			"when.nix",
			"{ cfg, on }: { r = if on then cfg.port else 0; }\n",
		),
		("deep.nix", "x: import ./g.nix { cfg = x; }\n"),
		// These fail for any argument, which is not the fault of a call.
		("bad.nix", "{ cfg }: [ cfg (null.x) ]\n"),
		("worse.nix", "{ cfg }: let f = x: x.y; in [ cfg (f { }) ]\n"),
		("loop.nix", "{ n }: import ./loop.nix { n = n; }\n"),
		("a.nix", "import ./g.nix { cfg = { prot = 1; }; }\n"),
		("b.nix", "let g = import ./g.nix; in g { cfg = null; }\n"),
		("c.nix", "import ./deep.nix { prot = 1; }\n"),
		(
			"d.nix",
			"{ pkgs }: pkgs.callPackage ./p.nix { prot = 1; }\n",
		),
		(
			"e.nix",
			"{ callPackage }: callPackage ({ stdenv }: stdenv) { port = 1; }\n",
		),
		// More arguments follow, for what the function returns.
		(
			"f.nix",
			"{ pkgs }: (pkgs.callPackage ./p.nix { prot = 1; }) { a = 1; } { b = 2; }\n",
		),
		(
			"h.nix",
			"{ pkgs }: (pkgs.callPackage ./p.nix) { prot = 1; } { a = 1; }\n",
		),
		(
			"ok11.nix",
			"{ pkgs }: pkgs.callPackage ./p.nix { port = 1; } ./g.nix { a = 1; }\n",
		),
		(
			"ok12.nix",
			"{ pkgs }: ((pkgs.callPackage ./p.nix { }) ./g.nix) { a = 1; }\n",
		),
		// Only an attribute of what it returns fails.
		("ok10.nix", "import ./when.nix { cfg = { }; on = true; }\n"),
		("ok1.nix", "import ./g.nix { cfg = { port = 1; }; }\n"),
		("ok2.nix", "{ cfg }: import ./g.nix { inherit cfg; }\n"),
		("ok3.nix", "import ./when.nix { cfg = { }; on = false; }\n"),
		(
			"ok4.nix",
			"{ callPackage }: callPackage ./p.nix { port = 2; }\n",
		),
		(
			"ok5.nix",
			"{ callPackage }: callPackage ./open.nix { port = 2; }\n",
		),
		("ok6.nix", "import ./bad.nix { cfg = { }; }\n"),
		("ok7.nix", "import ./worse.nix { cfg = { }; }\n"),
		("ok8.nix", "import ./loop.nix { n = 1; }\n"),
		// Another `callPackage`, which leaves arguments out.
		(
			"ok9.nix",
			"let callPackage = f: a: import f { stdenv = a.prot; }; in callPackage ./p.nix { prot = 1; }\n",
		),
	]);
	for (file, code, place) in [
		("a.nix", "missing-attribute", Some("g.nix:1:14")),
		("b.nix", "select-non-set", Some("g.nix:1:14")),
		("c.nix", "missing-attribute", Some("g.nix:1:14")),
		("d.nix", "unexpected-argument", None),
		("e.nix", "unexpected-argument", None),
		("f.nix", "unexpected-argument", None),
		("h.nix", "unexpected-argument", None),
	] {
		let (status, report) = lint_json(root.path(), &[file]);
		assert_eq!(status, Some(1), "{file}: {report:#}");
		assert_eq!(codes(&report), [(1, code.to_owned())], "{file}: {report:#}");
		let text = report["diagnostics"][0]["notes"].to_string();
		assert!(place.is_none_or(|place| text.contains(place)), "{text}");
		if place.is_some() {
			let output = run(root.path(), &["eval", "--json", "--file", file]);
			assert!(!output.status.success(), "{file}");
		}
	}
	let quiet: Vec<String> = (1..=12).map(|i| format!("ok{i}.nix")).collect();
	for file in &quiet {
		let (_, report) = lint_json(root.path(), &[file]);
		assert_eq!(codes(&report), [], "{file}: {report:#}");
	}
}

#[test]
fn lint_names_the_fault_of_nested_calls_once() {
	let source = "let f = x: { a = x.y; }; g = x: { b = f x; }; h = x: { c = g x; }; in h { }\n";
	let root = project(&[("n.nix", source)]);
	let (_, report) = lint_json(root.path(), &["n.nix"]);
	let found = report["diagnostics"].as_array().unwrap();
	assert_eq!(found.len(), 1, "{report:#}");
	let message = found[0]["message"].as_str().unwrap();
	let what = "a part of the function fails";
	assert_eq!(message.matches(what).count(), 1, "{message}");
	let notes = found[0]["notes"].to_string();
	assert_eq!(notes.matches("the fault is at").count(), 1, "{notes}");
	assert!(notes.contains("n.nix:1:20"), "{notes}");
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
	// An attribute without a name is dropped with its value.
	"let proxy = null; in { ${if proxy != null then \"http_proxy\" else null} = \"http://${proxy}\"; }",
	"let proxy = null; n = if proxy == null then null else \"p\"; in { ${n} = \"http://${proxy}\"; }",
	"let proxy = null; in { a.${if proxy != null then \"p\" else null}.b = \"http://${proxy}\"; }",
	// Another attribute of the set says whether this one is read.
	"let proxy = null; in { enable = proxy != null; script = \"${proxy}\"; }.enable",
	"let x = null; o = { cond = x != null; val = x.y; }; in if o.cond then o.val else 0",
	// Conditions on numbers and lists, and names in a list.
	"let s = { a = 1; }; names = builtins.attrNames s; in if builtins.elem \"b\" names then s.b else 0",
	"let n = 0; s = { }; in if n > 0 then s.x else 0",
	"let v = 2; s = { }; in if v == 1 then s.x else 0",
	"let xs = [ ]; s = { }; in if xs != [ ] then s.x else 0",
	"let xs = [ ]; s = { }; in if builtins.length xs > 0 then s.x else 0",
	// Functions of the file that do not use an argument.
	"let x = null; f = { c, s }: if c then s else \"\"; in f { c = x != null; s = x.y; }",
	"let x = null; f = a: if a.c then a.s else \"\"; in f { c = x != null; s = x.y; }",
	"let x = null; f = c: s: if !c then \"\" else s; g = c: s: f c s; in g (x != null) x.y",
	"let x = null; f = c: s: let r = if c then s else \"\"; in r; in f (x != null) x.y",
	"let s = rec { x = null; a = if x != null then b else \"\"; b = \"${x}\"; }; in s.a",
	// The call passes the argument whose default would read the other one.
	"let x = { }; f = { a, b ? a }: b; in f { a = x.y; b = 1; }",
	"let x = { }; s = { a = x.y; }; in s ? a",
	// One text of a condition for two calls of a function, for two `with`
	// sets, or with another string.
	"let u = builtins.fromJSON \"false\"; w = builtins.fromJSON \"true\"; cfg = { }; port = cfg.port; mk = strict: { a = if cfg ? port || strict then port else 0; b = if cfg ? port || strict then 0 else port; }; in [ (mk u).a (mk w).b ]",
	"let u = builtins.fromJSON \"false\"; w = builtins.fromJSON \"true\"; x = null; q = x.y; mk = strict: let t = strict && u != 1; in { a = if x != null || t then q else 0; b = if x != null || t then 0 else q; }; h = y: mk y; in [ (h u).a (h w).b ]",
	"let a = builtins.fromJSON \"{\\\"ok\\\":false}\"; b = builtins.fromJSON \"{\\\"ok\\\":true}\"; cfg = { }; port = cfg.port; in [ (with a; if cfg ? port || ok then port else 0) (with b; if cfg ? port || ok then 0 else port) ]",
	"let x = null; k = builtins.fromJSON \"\\\"a b\\\"\"; q = x.y; in [ (if x != null || k == \"ab\" then q else 0) (if x != null || k == \"a b\" then 0 else q) ]",
	"let x = null; q = x.y; r = map (c: { a = if x != null || c then q else 0; b = if x != null || c then 0 else q; }) (builtins.fromJSON \"[false,true]\"); in [ (builtins.head r).a (builtins.elemAt r 1).b ]",
	// The condition is on what is around the function that has it.
	"let cfg = { }; u = builtins.fromJSON \"false\"; g = v: if cfg ? port || u then v else 0; in g cfg.port",
	"let cfg = { }; u = builtins.fromJSON \"false\"; g = v: if cfg ? port || u then v else 0; in g (let p = cfg.port; in p)",
	"let u = builtins.fromJSON \"false\"; h = cfg: let g = v: if cfg ? port || u then v else 0; in g cfg.port; in h { }",
	// Something in the function keeps the fault from being evaluated.
	"let f = { x }: let __sub = a: b: b; in x.y - 1; in f { x = { }; }",
	"let f = { x }: let __sub = a: b: 1; in -x.y; in f { x = { }; }",
	"let u = builtins.fromJSON \"false\"; f = { cfg, strict }: assert strict; cfg.port; in (builtins.tryEval (f { cfg = { }; strict = u; })).success",
	"let f = x: (throw \"a\") - x.y; in (builtins.tryEval (f { })).success",
	"let f = x: assert false; x.y; in (builtins.tryEval (f { })).success",
	// The operator does not evaluate its right operand.
	"let f = { i ? null, a ? null }: if i != null && a != null && i && !a then 1 else 2; in f { a = true; }",
	"let f = i: [ (i == null || i) (i != null -> i) (i != null && i) ]; in f null",
	"let f = i: builtins.isInt i && i > 0 && i < 3; in f \"a\"",
	// A `throw` before the fault, which `tryEval` catches.
	"(builtins.tryEval (builtins.getAttr (throw \"a\") \"b\")).success",
	"(builtins.tryEval ((throw \"a\") < null)).success",
	"(builtins.tryEval ((throw \"a\") && 1)).success",
	"(builtins.tryEval (builtins.concatLists [ (throw \"a\") null ])).success",
	"(builtins.tryEval (builtins.filter (x: x.a) [ (throw \"a\") { } ])).success",
	// What a builtin does not evaluate for these arguments.
	"let x = null; in if builtins.isList x then builtins.length x else 0",
	"builtins.length (map (x: x.ok) [ { } ])",
	"builtins.attrNames (builtins.mapAttrs (n: { x }: x) { b = { }; })",
	"builtins.any (x: x.ok) [ { ok = true; } { } ]",
	"let s = { a.${1} = 1; b = 2; }; in s.b",
	"let x = null; in if x != null then (with x; a) else 0",
];

/// Code that sets attributes in ways the analysis has to follow.
const OVERRIDES: &[&str] = &[
	"rec { __overrides = { b = 1; }; a = 2; }.b",
	"{ a = rec { __overrides = { b = 1; }; }; a.c = 2; }.a.b",
	"let { __overrides = { b = 1; body = 3; }; a = 2; body = 1; }",
	"rec { __overrides = { a = { z = 1; }; }; a = 2; b = a.z; }.b",
	// Functions that operators call.
	"let __div = a: b: { v = 8; }; in (\"a\" / 2).v",
	"let __sub = a: b: { v = 8; }; in (- \"a\").v",
	"let __lessThan = a: b: { v = 1; }; in (2 < 1).v",
	"let __findFile = a: b: { v = b; }; in <nixpkgs>.v",
];

#[test]
fn lint_follows_overrides_links_and_parent_directories() {
	for (expression, found) in evaluated_and_linted(OVERRIDES) {
		assert!(found.is_empty(), "{expression}: {found:#?}");
	}
	// `__overrides` is an ordinary name in a `let`.
	let root = project(&[
		("let.nix", "let __overrides = { b = 1; }; a = { }; in a.b"),
		("h.nix", "{ b = 1; }"),
		("sub/h.nix", "{ a = 1; }"),
		("sub/up.nix", "(import ../h.nix).b"),
		("dir/default.nix", "(import ./h.nix).b"),
		("dir/h.nix", "{ b = 1; }"),
	]);
	let (_, report) = lint_json(root.path(), &["let.nix"]);
	assert_eq!(codes(&report), [(1, "missing-attribute".to_owned())]);
	// Relative paths start in the directory of the file, wherever the
	// command runs and whatever link leads to the file.
	let up = |directory: &Path, file: &str| {
		assert_eq!(evaluate(directory, file).trim(), "1");
		let mut command = noxi(root.path());
		command
			.current_dir(directory)
			.args(["lint", "--json", file]);
		let output = command.output().unwrap();
		let report: Value = serde_json::from_slice(&output.stdout).unwrap();
		assert_eq!(codes(&report), [], "{file}: {report:#}");
	};
	std::fs::create_dir_all(root.path().join("sub/.config")).unwrap();
	std::fs::create_dir_all(root.path().join("sub/.store")).unwrap();
	up(&root.path().join("sub"), "up.nix");
	up(root.path(), "sub/up.nix");
	#[cfg(unix)]
	{
		std::os::unix::fs::symlink("../dir/default.nix", root.path().join("sub/link.nix")).unwrap();
		up(root.path(), "sub/link.nix");
	}
}

/// A valid call of each builtin that only looks at its arguments, or at the
/// files `v.nix` and `d/` of the test.
const BUILTIN_CALLS: &[&[&str]] = &[
	&["add", "1", "2"],
	&["all", "(x: true)", "[ 1 ]"],
	&["any", "(x: true)", "[ 1 ]"],
	&["attrNames", "{ a = 1; }"],
	&["attrValues", "{ a = 1; }"],
	&["baseNameOf", "\"a/b\""],
	&["bitAnd", "1", "2"],
	&["bitOr", "1", "2"],
	&["bitXor", "1", "2"],
	&["catAttrs", "\"a\"", "[ { a = 1; } ]"],
	&["ceil", "1.5"],
	&["compareVersions", "\"1\"", "\"2\""],
	&["concatLists", "[ [ 1 ] ]"],
	&["concatMap", "(x: [ x ])", "[ 1 ]"],
	&["concatStringsSep", "\",\"", "[ \"a\" ]"],
	&["deepSeq", "1", "2"],
	&["dirOf", "\"/a/b\""],
	&["div", "1", "2"],
	&["elem", "1", "[ 1 ]"],
	&["elemAt", "[ 1 2 ]", "1"],
	&["filter", "(x: true)", "[ 1 ]"],
	&["filter", "(x: true)", "[ ]"],
	&["floor", "1.5"],
	&["foldl'", "(a: b: a)", "0", "[ 1 ]"],
	&["fromJSON", "\"1\""],
	&["fromTOML", "\"a = 1\""],
	&["functionArgs", "({ a }: a)"],
	&["genList", "(x: x)", "2"],
	&["getAttr", "\"a\"", "{ a = 1; }"],
	&["getContext", "\"a\""],
	&["getEnv", "\"A\""],
	&["groupBy", "(x: \"a\")", "[ 1 ]"],
	&["hasAttr", "\"a\"", "{ a = 1; }"],
	&["hasContext", "\"a\""],
	&["hashFile", "\"sha256\"", "./v.nix"],
	&["hashString", "\"sha256\"", "\"a\""],
	&["head", "[ 1 ]"],
	&["import", "./v.nix"],
	&["intersectAttrs", "{ a = 1; }", "{ a = 2; }"],
	&["isAttrs", "1"],
	&["length", "[ 1 ]"],
	&["lessThan", "1", "2"],
	&["lessThan", "\"a\"", "\"b\""],
	&["listToAttrs", "[ { name = \"a\"; value = 1; } ]"],
	&["map", "(x: x)", "[ 1 ]"],
	&["map", "(x: x)", "[ ]"],
	&["mapAttrs", "(n: v: v)", "{ a = 1; }"],
	&["mapAttrs", "(n: v: v)", "{ }"],
	&["match", "\"a\"", "\"a\""],
	&["mul", "1", "2"],
	&["parseDrvName", "\"a-1\""],
	&["partition", "(x: true)", "[ 1 ]"],
	&["pathExists", "./v.nix"],
	&["readDir", "./d"],
	&["readFile", "./v.nix"],
	&["readFileType", "./v.nix"],
	&["removeAttrs", "{ a = 1; }", "[ \"a\" ]"],
	&["replaceStrings", "[ \"a\" ]", "[ \"b\" ]", "\"a\""],
	&["replaceStrings", "[ \"a\" ]", "[ \"b\" ]", "\"c\""],
	&["seq", "1", "2"],
	&["sort", "(a: b: true)", "[ 1 ]"],
	&["sort", "(a: b: true)", "[ ]"],
	&["split", "\"a\"", "\"a\""],
	&["splitVersion", "\"1.2\""],
	&["stringLength", "\"a\""],
	&["sub", "1", "2"],
	&["substring", "0", "1", "\"ab\""],
	&["tail", "[ 1 ]"],
	&["toJSON", "1"],
	&["toString", "1"],
	&["toXML", "1"],
	&["trace", "1", "2"],
	&["typeOf", "1"],
	&["unsafeDiscardStringContext", "\"a\""],
	&["unsafeGetAttrPos", "\"a\"", "{ a = 1; }"],
	&["zipAttrsWith", "(n: v: v)", "[ { a = 1; } ]"],
];

/// A value of each kind, some of which can stand for another kind, and lists
/// with an element of the wrong kind.
const KINDS: &[&str] = &[
	"1",
	"1.5",
	"true",
	"null",
	"\"a\"",
	"./v.nix",
	"[ ]",
	"[ 1 ]",
	"[ null ]",
	"[ { } ]",
	"[ \"a\" ]",
	"[ [ ] ]",
	"{ }",
	"(x: x)",
	"map",
	"{ outPath = \"a\"; }",
	"{ outPath = null; }",
	"{ outPath = { outPath = ./v.nix; }; }",
	"{ __toString = _: \"a\"; }",
	"{ __functor = _: x: x; }",
];

/// Each argument of each builtin with each kind of value: what is an error
/// fails in the evaluator.
#[test]
fn lint_knows_what_builtins_accept() {
	let mut calls = Vec::new();
	for call in BUILTIN_CALLS {
		calls.push((format!("builtins.{}", call.join(" ")), true));
		for index in 1..call.len() {
			for kind in KINDS {
				let mut call = call.to_vec();
				call[index] = kind;
				calls.push((format!("builtins.{}", call.join(" ")), false));
			}
		}
	}
	let root = project(&[("v.nix", "1\n"), ("d/x", "")]);
	let names: Vec<String> = (0..calls.len()).map(|i| format!("b{i}.nix")).collect();
	for (name, (call, _)) in names.iter().zip(&calls) {
		std::fs::write(root.path().join(name), format!("{call}\n")).unwrap();
	}
	let arguments: Vec<&str> = names.iter().map(String::as_str).collect();
	let (_, report) = lint_json(root.path(), &arguments);
	let found = report["diagnostics"].as_array().unwrap();
	let wrong: Vec<&str> = found
		.iter()
		.filter(|d| d["severity"] == "error")
		.map(|d| d["file"].as_str().unwrap())
		.collect();
	std::thread::scope(|scope| {
		for part in 0..8 {
			let (names, calls, wrong, root) = (&names, &calls, &wrong, root.path());
			scope.spawn(move || {
				for (name, (call, valid)) in names.iter().zip(calls).skip(part).step_by(8) {
					let is_wrong = wrong.contains(&name.as_str());
					if !is_wrong && !valid {
						continue;
					}
					let output = noxi(root)
						.args(["eval", "--file", name])
						.env("NIX_CONFIG", "store = dummy://")
						.output()
						.unwrap();
					assert_eq!(
						output.status.success(),
						!is_wrong,
						"{call}: {}",
						stderr(&output)
					);
				}
			});
		}
	});
	assert!(wrong.len() > 1000, "only {} are reported", wrong.len());
}

/// Places for a condition `@C` and a faulty value `@F` that shares bindings,
/// sets and functions with it.
const PLACES: &[&str] = &[
	"if @C then @F else 0",
	"if @C then 0 else @F",
	"let q = @F; in [ (if @C then q else 0) q ]",
	"let q = @F; in [ q (if @C then q else 0) ]",
	"let q = @F; r = [ (if @C then q else 0) q ]; in r",
	"let q = @F; r = [ (if @C then q else 0) (if @C then 0 else q) ]; in r",
	"let q = @F; r = if @C then [ q 1 ] else { v = q; }; in r",
	"let q = @F; r = { v = if @C then q else 1; w = q; }; in r.v",
	"let q = @F; r = { v = if @C then q else 1; w = q; }; z = r; in z",
	"{ c = @C; v = @F; }",
	"{ c = @C; v = @F; }.c",
	"let o = { c = @C; v = @F; }; in if o.c then o.v else 0",
	"let o = { c = @C; v = @F; }; in if o.c then 0 else o.v",
	"let o = rec { c = @C; v = @F; r = if c then v else 0; }; in [ o.c o.r ]",
	"with { c = @C; v = @F; }; if c then v else 0",
	"let f = c: v: let r = (if c then v else 0); in r; in f @C @F",
	"let f = c: v: let r = (if c then v else 0); in [ r v ]; in f @C @F",
	"let f = c: v: let r = v; in if c then r else [ r ]; in f @C @F",
	"let f = { c, v, w ? v }: if c then w else 0; in f { c = @C; v = @F; }",
	"let f = { c, v, w ? v }: w; in f { c = @C; v = @F; w = 1; }",
	"let f = a: if a.c then a.v else 0; in f { c = @C; v = @F; }",
	"let s = { a = @F; }; in [ @C (s ? a) (s ? b.c) ]",
	"let s = { a = @F; }; in @C && s ? a.b",
];

/// Conditions that test the faulty value, another one, or an unknown one, and
/// whether the analysis knows the result.
const CONDITIONS: &[(&str, bool)] = &[
	("(x != null)", true),
	("(x == null)", true),
	("(cfg.kind == \"k\")", true),
	("(cfg.kind != \"k\")", true),
	("(cfg ? prot)", true),
	("(cfg ? port)", true),
	("(u == 1)", false),
	("(u == 2)", false),
	("(x != null || u == 1)", false),
];

/// What lint says about a fault is compared with a trace in the evaluator.
#[test]
fn lint_notes_agree_with_what_is_evaluated() {
	let mut programs = Vec::new();
	for place in PLACES {
		for (condition, known) in CONDITIONS {
			for fault in ["cfg.prot", "x.y"] {
				let program = |fault: &str| {
					format!(
						"let x = null; cfg = {{ kind = \"k\"; port = 1; }}; u = builtins.stringLength (builtins.toJSON 1); in {}\n",
						place.replace("@C", condition).replace("@F", fault),
					)
				};
				programs.push((
					program(&format!("({fault})")),
					program(&format!("(builtins.trace \"reached\" {fault})")),
					*known,
				));
			}
		}
	}
	let root = project(&[]);
	let names: Vec<String> = (0..programs.len()).map(|i| format!("p{i}.nix")).collect();
	for (name, (plain, traced, _)) in names.iter().zip(&programs) {
		std::fs::write(root.path().join(name), plain).unwrap();
		std::fs::write(root.path().join(format!("t{name}")), traced).unwrap();
	}
	let arguments: Vec<&str> = names.iter().map(String::as_str).collect();
	let (_, report) = lint_json(root.path(), &arguments);
	let found = report["diagnostics"].as_array().unwrap();
	let check = |name: &str, plain: &str, known: bool| {
		let output = noxi(root.path())
			.args(["eval", "--json", "--file", &format!("t{name}")])
			// These run at the same time, and need no store.
			.env("NIX_CONFIG", "store = dummy://")
			.output()
			.unwrap();
		let reached = stderr(&output).contains("reached");
		assert_eq!(
			reached,
			!output.status.success(),
			"{plain}{}",
			stderr(&output)
		);
		if !reached {
			return;
		}
		let mine: Vec<_> = found.iter().filter(|d| d["file"] == *name).collect();
		assert!(!mine.is_empty(), "nothing reported: {plain}");
		if mine.iter().any(|d| d["severity"] == "error") {
			return;
		}
		// A warning has to say which condition it depends on.
		let notes = mine[0]["notes"].to_string();
		assert!(!notes.contains("it is not evaluated"), "{plain}{notes}");
		assert!(
			notes.contains("beside it") || (!known && notes.contains("it fails only if")),
			"{plain}{notes}"
		);
	};
	std::thread::scope(|scope| {
		for part in 0..8 {
			let (names, programs, check) = (&names, &programs, &check);
			scope.spawn(move || {
				for (name, (plain, _, known)) in names.iter().zip(programs).skip(part).step_by(8) {
					check(name, plain, *known);
				}
			});
		}
	});
}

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
	// These evaluate in CppNix, which evaluates the `throw` first.
	for source in [
		"let f = x: (throw \"a\") + x.y; in (builtins.tryEval (f { })).success",
		"(builtins.tryEval \"${throw \"a\"}${null}\").success",
		"(builtins.tryEval { ${throw \"a\"} = 1; ${1} = 2; }).success",
		"(builtins.tryEval (throw \"a\").${1}).success",
	] {
		let root = project(&[("e.nix", source)]);
		let (status, report) = lint_json(root.path(), &["e.nix"]);
		assert_eq!(status, Some(0), "{source}: {report:#}");
	}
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
		// The function uses the argument, whatever its condition is.
		(
			"let s = { port = 1; }; mkService = enable: port: { inherit enable port; }; in (mkService false s.prot).port",
			"missing-attribute",
		),
		("let f = a: b: b; in f false (1 + \"a\")", "invalid-operand"),
		(
			"let f = a: b: a; s = { }; in f s.prot false",
			"missing-attribute",
		),
		(
			"builtins.foldl' (a: b: a || b) false null.x",
			"select-non-set",
		),
		(
			"let x = null; mkIf = c: v: v; in mkIf (x != null) x.y",
			"select-non-set",
		),
		(
			"let x = null; in builtins.seq (builtins.isAttrs x) x.y",
			"select-non-set",
		),
		(
			"let x = null; f = c: s: if c then \"\" else s; in f (x != null) x.y",
			"select-non-set",
		),
		(
			"let s = { a = 1; }; in { has = s ? a; v = s.b; }.v",
			"missing-attribute",
		),
		// A second use of the binding is live, in either order, also behind
		// another binding and in a function.
		(
			"let c = { host = \"a\"; }; ssl = false; addr = \"${c.hots}:80\"; vhost = { listen = if ssl then [ addr \"443\" ] else [ addr ]; }; in { services.x = vhost; }",
			"missing-attribute",
		),
		(
			"let x = null; p = x.y; q = p + (if x != null then p else 0); in q",
			"select-non-set",
		),
		(
			"let x = null; p = x.y; q = (if x != null then p else 0) + p; in q",
			"select-non-set",
		),
		(
			"let f = c: v: let r = (if c then v else 0) + v; in r; in f false (null.x)",
			"select-non-set",
		),
		// Both branches of a test that nothing decides use it.
		(
			"let s = { a = 1; }; u = builtins.stringLength (builtins.toJSON 1); p = s.b; in if u == 1 then [ p ] else { v = p; }",
			"missing-attribute",
		),
		// A test of another attribute of the same set guards nothing.
		(
			"let cfg = { kind = \"k\"; port = 1; }; in { enable = cfg.kind == \"k\"; port = cfg.prot; }",
			"missing-attribute",
		),
		(
			"let v = { major = \"1\"; }; in { isNew = v.major == \"2\"; name = \"x-${v.minor}\"; }",
			"missing-attribute",
		),
		(
			"let cfg = { kind = \"k\"; q = builtins.fromJSON \"\\\"z\\\"\"; }; in if cfg.q == \"z\" then cfg.prot else 0",
			"missing-attribute",
		),
		// The test beside it is true, or nothing reads the test.
		(
			"let n = 2; o = { c = n > 1; v = !n; }; in if o.c then o.v else 0",
			"invalid-operand",
		),
		(
			"let x = null; g = a: a.v; in g { c = x != null; v = x.y; }",
			"select-non-set",
		),
		// Looking for `b` in `s.a` evaluates `s.a`.
		(
			"let x = { }; s = { a = x.y; }; in s ? a.b",
			"missing-attribute",
		),
		(
			"let x = { }; f = { a, b ? a }: b; in f { a = x.y; }",
			"missing-attribute",
		),
		// `inherit` uses a name that is written as a string.
		("let a = null.x; in { inherit \"a\"; }", "select-non-set"),
		// Faults in a function for the arguments of a call.
		("let f = x: x.y; in f { }", "missing-attribute"),
		("let f = { a }: a.b; in f { a = 1; }", "select-non-set"),
		("let f = x: x + 1; in f { }", "invalid-operand"),
		// Kinds of results of builtins.
		("(toString 1).a", "select-non-set"),
		("builtins.length [ ] + \"a\"", "invalid-operand"),
		("(builtins.attrNames { a = 1; }) { }", "not-a-function"),
		// Ways through a function that evaluation certainly takes.
		(
			"let g = { x }: { a = \"${x}\"; b = 1; }.a; in g { x = null; }",
			"invalid-interpolation",
		),
		("let g = x: x.y or x.z; in g { }", "missing-attribute"),
		(
			"let g = x: with { a = x.y; }; a; in g { }",
			"missing-attribute",
		),
		("let g = x: (v: v) x.y; in g { }", "missing-attribute"),
		(
			"let g = x: builtins.head [ x.y ]; in g { }",
			"missing-attribute",
		),
		("let f = x: assert true; x.y; in f { }", "missing-attribute"),
		// It is one condition: the same call, or the same `with`.
		(
			"let u = builtins.fromJSON \"false\"; x = null; q = x.y; mk = strict: { a = if x != null || strict then q else 0; b = if x != null || strict then 0 else q; }; in mk u",
			"select-non-set",
		),
		(
			"let x = null; q = x.y; in with builtins.fromJSON \"{\\\"ok\\\":true}\"; [ (if x != null || ok then q else 0) (if x != null || ok then 0 else q) ]",
			"select-non-set",
		),
		// The function has a `cfg` of its own.
		(
			"let cfg = { }; other = { }; u = builtins.fromJSON \"true\"; g = cfg: v: if cfg ? port || u then v else 0; in g other cfg.port",
			"missing-attribute",
		),
		// Names that a `with` cannot look up, and names that are not strings.
		("with 1; a", "select-non-set"),
		("with { a = 1; }; with 1; a", "select-non-set"),
		("with 1; with { b = 1; }; a", "select-non-set"),
		("let f = x: with x; a; in f 1", "select-non-set"),
		("{ ${1} = 1; }", "invalid-attribute-name"),
		("{ a.${1} = 1; }.a", "invalid-attribute-name"),
		("{ a = 1; } ? ${null}", "invalid-attribute-name"),
		("let f = n: { ${n} = 1; }; in f 1", "invalid-attribute-name"),
		// Comparisons, also with something unknown.
		("1 < \"a\"", "invalid-operand"),
		("null < builtins.fromJSON \"1\"", "invalid-operand"),
		("let f = a: b: a <= b; in f 1 null", "invalid-operand"),
		("builtins.lessThan ./a \"a\"", "invalid-operand"),
		// Builtins, by themselves and calling a function.
		("builtins.head [ ]", "invalid-argument"),
		("builtins.elemAt [ 1 2 ] 2", "invalid-argument"),
		("(x: map (x + 1)) 1 [ 1 ]", "invalid-argument"),
		("removeAttrs [ \"a\" ] { }", "invalid-argument"),
		(
			"builtins.concatStringsSep \",\" [ \"a\" 1 ]",
			"invalid-argument",
		),
		("builtins.getAttr \"b\" { a = 1; }", "missing-attribute"),
		(
			"builtins.listToAttrs [ { name = \"a\"; } ]",
			"missing-attribute",
		),
		("let f = x: builtins.length x; in f { }", "invalid-argument"),
		(
			"builtins.filter (x: x.ok) [ { ok = true; } { } ]",
			"missing-attribute",
		),
		(
			"builtins.foldl' (a: b: a + b.n) 0 [ { n = 1; } { } ]",
			"missing-attribute",
		),
		("builtins.all ({ ok }: ok) [ { } ]", "missing-argument"),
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
		text.contains("supplies `__foo`; its set has that attribute"),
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

#[test]
fn lint_explains_shell_names_that_nix_does_not_have() {
	let source = r#"{ pkgs, hello, gtk-doc, a, b }:
{
	buildPhase = ''
		for f in *; do echo ${f}; done
		dest=$out/lib; mkdir -p ${dest}
		echo ${NIX_CFLAGS_COMPILE-} ${dontStrip-}
		echo ${FOO-word} ${FOO+word}
		echo ${f//a/b}
	'';
	installPhase = with pkgs; ''
		for f in *; do echo ${f}; done
		hello=${hello}; world=${world}; echo ${world} ${stdenv}
		echo ${gtk-doc} ${toString (a // b)} ${a + b}
	'';
}
"#;
	let root = project(&[("s.nix", source)]);
	let (code, report) = lint_json(root.path(), &["s.nix"]);
	assert_eq!(code, Some(1), "{report:#}");
	let found: Vec<(u64, &str, &str)> = report["diagnostics"]
		.as_array()
		.unwrap()
		.iter()
		.map(|d| {
			assert_eq!(d["code"], "shell-expansion", "{d:#}");
			assert_eq!(d["fix"]["edits"][0]["text"], "''", "{d:#}");
			let message = d["message"].as_str().unwrap();
			(
				d["line"].as_u64().unwrap(),
				message.split('`').nth(1).unwrap(),
				d["severity"].as_str().unwrap(),
			)
		})
		.collect();
	assert_eq!(
		found,
		[
			(4, "${f}", "error"),
			(5, "${dest}", "error"),
			(6, "${NIX_CFLAGS_COMPILE-}", "error"),
			(6, "${dontStrip-}", "error"),
			(7, "${FOO-word}", "error"),
			(7, "${FOO+word}", "error"),
			(8, "${f//a/b}", "error"),
			// A package could have the name.
			(11, "${f}", "warning"),
		],
		"{report:#}"
	);
}

#[test]
fn escaped_interpolations_are_reported_only_where_the_shell_expands_them() {
	let quiet = r#"{ mkDerivation, writeShellApplication, common }:
let libdir = "l"; version = "1"; flag = "f"; in
{
	quoted = mkDerivation { buildPhase = ''
		substituteInPlace foo.pc.in --replace-fail 'libdir=''${libdir}' x # don't
		sed 's/''${version}/1/' f # ''${version}
		cat > g <<'EOF'
		''${libdir}
		EOF
	''; };
	path = mkDerivation { env.version = "2"; buildPhase = ''echo ''${version}''; };
	set = mkDerivation { env = { version = "2"; }; buildPhase = ''echo ''${version}''; };
	runtime = writeShellApplication { runtimeEnv = { inherit flag; }; text = ''echo ''${flag}''; };
	sourced = mkDerivation { buildPhase = ''source ./env; echo ''${flag}''; };
	dot = mkDerivation { buildPhase = ''. ./env && echo ''${flag}''; };
	evaluated = mkDerivation { buildPhase = ''eval "$settings"; echo ''${flag}''; };
	shared = mkDerivation { buildPhase = ''
		${common}
		echo ''${flag}
	''; };
	written = mkDerivation { buildPhase = ''
		${if common then "flag=1; export flag" else ""}
		echo ''${flag}
	''; };
	phases = mkDerivation { preBuild = "flag=1"; buildPhase = ''echo ''${flag}''; };
	assigned = mkDerivation { buildPhase = '': ''${flag:=1}; let version=1; echo ''${flag} ''${version}''; };
}
"#;
	let loud = r#"{ mkDerivation }:
let flag = "f"; in
{
	double = mkDerivation { buildPhase = ''echo "it's ''${flag}"''; };
	document = mkDerivation { buildPhase = ''
		cat > g <<EOF
		'don't' ''${flag}
		EOF
	''; };
	written = mkDerivation { buildPhase = ''
		${toString (map (x: "echo ${x} y") [ ])}
		echo ''${flag}
	''; };
	after = mkDerivation { buildPhase = ''echo 'a' ''${flag} # source''; };
	other = mkDerivation { env.other = 1; buildPhase = ''echo $(echo ''${flag})''; };
}
"#;
	let root = project(&[("quiet.nix", quiet), ("loud.nix", loud)]);
	let (_, report) = lint_json(root.path(), &["quiet.nix"]);
	assert_eq!(codes(&report), [], "{report:#}");
	let (_, report) = lint_json(root.path(), &["loud.nix"]);
	let expected: Vec<_> = [4, 7, 12, 14, 15]
		.map(|line| (line, "escaped-interpolation".to_owned()))
		.into();
	assert_eq!(codes(&report), expected, "{report:#}");
}

/// A path that leads to a file is one that the author meant.
#[test]
fn relative_paths_that_exist_are_not_shell_code() {
	let source = "{ perl }: {
	buildCommand = ''
		perl -w ${rpm/prog.pl} ${rpm/other.pl}
	'';
}
";
	let root = project(&[
		("p.nix", source),
		(
			"broken.nix",
			&source.replace("other.pl}", "other.pl} ${#perl[@]}"),
		),
		("rpm/prog.pl", ""),
	]);
	let (_, report) = lint_json(root.path(), &["p.nix"]);
	let found = report["diagnostics"].as_array().unwrap();
	assert_eq!(found.len(), 1, "{report:#}");
	assert!(found[0].to_string().contains("rpm/other.pl"), "{report:#}");
	// The same in a file that does not parse.
	let (_, report) = lint_json(root.path(), &["broken.nix"]);
	let text = report.to_string();
	assert!(text.contains("${rpm/other.pl}` looks like"), "{report:#}");
	assert!(!text.contains("${rpm/prog.pl}` looks like"), "{report:#}");
}

/// Code in other languages, arguments that look like assignments, and
/// variables that only arithmetic, a helper or a service sets.
#[test]
fn shell_diagnostics_need_shell_code_and_real_assignments() {
	let quiet = r#"{ pkgs, writeScript, writeText, mkDerivation, cmake }:
let version = "1"; in
{
	a = writeScript "x.js" ''
		#!/usr/bin/env node
		const version = 2; console.log(`v''${version} ${"1"}`);
	'';
	b = writeScript "x" ''
		#!${pkgs.nodejs}/bin/node
		console.log(`v''${version}`);
	'';
	c = writeScript "x.js" "console.log(`v\${version}`)";
	javascript = "f(`\${version}`)";
	userscript = "f(`\${version}`)";
	transcript = "f(`\${version}`)";
	subscription = "f(`\${version}`)";
	testScript = "f('\${version}')";
	d = mkDerivation { installPhase = ''(( version = 1 + 2 )); echo ''${version}''; };
	e = mkDerivation { installPhase = ''concatTo version flags; echo ''${version}''; };
	f = { script = ''echo ''${version}''; serviceConfig.EnvironmentFile = "/e"; };
	g = { script = ''echo ''${version}''; serviceConfig = { Environment = "version=2"; }; };
	h = { script = ''echo ''${version}''; serviceConfig = cmake; };
	i.systemd.services.x = { script = ''echo ''${version}''; environment.version = "1"; };
	k = readAll: mkDerivation { installPhase = ''${readAll} version; echo ''${version}''; };
	j = with pkgs; mkDerivation {
		installPhase = ''
			cmake -D openssl=yes ${openssl}
			make f=1 ${f}
			# g=1
			echo "h=1" 'i=1' ${g} ${h} ${i}
			k=1 make ${k}
			export PATH=${l}/bin l=1
		'';
	};
}
"#;
	let loud = r#"{ pkgs, writeText, mkDerivation }:
let version = "1"; in
{
	a = writeText "run" ''
		#!${pkgs.runtimeShell} -e
		echo ''${version}
	'';
	b = { startScript = ''echo ''${version}''; };
	c = { script = ''echo ''${version}''; serviceConfig.User = "x"; };
	d = with pkgs; mkDerivation {
		installPhase = ''
			f=1; echo ${f}
			if true; then export g=1; fi; echo ${g}
			(( h = 1 )); echo ${h}
		'';
	};
}
"#;
	let root = project(&[("quiet.nix", quiet), ("loud.nix", loud)]);
	let (_, report) = lint_json(root.path(), &["quiet.nix"]);
	assert_eq!(codes(&report), [], "{report:#}");
	let (_, report) = lint_json(root.path(), &["loud.nix"]);
	let expected: Vec<_> = [
		(6, "escaped-interpolation"),
		(8, "escaped-interpolation"),
		(9, "escaped-interpolation"),
		(12, "shell-expansion"),
		(13, "shell-expansion"),
		(14, "shell-expansion"),
	]
	.map(|(line, code)| (line, code.to_owned()))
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

const ERROR_CODES: &str = "invalid-attribute-name,undefined-variable,not-a-function,select-non-set,missing-attribute,missing-argument,unexpected-argument,invalid-operand,invalid-interpolation,invalid-argument,shell-expansion,escaped-interpolation,parse-error";

/// The errors in the pinned Nixpkgs. All are real: the code fails whenever it
/// is evaluated, which laziness has so far avoided.
const TRUE_POSITIVES: &[(&str, u64, &str)] = &[
	// `"${ipv6Pieces}"` with `ipv6Pieces = 8`, in a `throw` message.
	("lib/network/internal.nix", 109, "invalid-interpolation"),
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
	// `with import ../../lib;` has no `strict`, and nothing else binds it.
	(
		"nixos/maintainers/option-usages.nix",
		107,
		"undefined-variable",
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
	paths.extend(TRUE_POSITIVES[2..].iter().map(|(file, ..)| *file));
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

/// How long a test waits for the server before it gives up.
const PATIENCE: Duration = Duration::from_secs(120);

fn start_server(command: &mut Command) -> Child {
	command
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit())
		.spawn()
		.expect("start noxi lsp")
}

fn wait(child: &mut Child) -> ExitStatus {
	let start = Instant::now();
	loop {
		if let Some(status) = child.try_wait().unwrap() {
			return status;
		}
		assert!(start.elapsed() < PATIENCE, "the server does not end");
		std::thread::sleep(Duration::from_millis(10));
	}
}

fn read_message(output: &mut impl BufRead) -> Option<Value> {
	let mut length = 0;
	loop {
		let mut line = String::new();
		if output.read_line(&mut line).ok()? == 0 {
			return None;
		}
		let line = line.trim_end();
		if line.is_empty() {
			break;
		}
		if let Some(value) = line.strip_prefix("Content-Length: ") {
			length = value.parse().ok()?;
		}
	}
	let mut body = vec![0; length];
	output.read_exact(&mut body).ok()?;
	serde_json::from_slice(&body).ok()
}

fn framed(message: &Value) -> Vec<u8> {
	let body = message.to_string();
	format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
}

/// A client of `noxi lsp` that never waits longer than [`PATIENCE`]: threads
/// do the reading and writing, which can block.
struct Server {
	child: Child,
	input: Sender<Vec<u8>>,
	output: Receiver<Value>,
	next: u64,
}

impl Drop for Server {
	fn drop(&mut self) {
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

impl Server {
	/// A server that has not been initialized.
	fn spawn(root: &Path) -> Self {
		Self::spawn_command(noxi(root).arg("lsp"))
	}

	fn spawn_command(command: &mut Command) -> Self {
		let mut child = start_server(command);
		let mut stdin = child.stdin.take().unwrap();
		let mut stdout = BufReader::new(child.stdout.take().unwrap());
		let (input, to_send) = channel::<Vec<u8>>();
		let (received, output) = channel();
		std::thread::spawn(move || {
			for bytes in to_send {
				if stdin
					.write_all(&bytes)
					.and_then(|()| stdin.flush())
					.is_err()
				{
					return;
				}
			}
		});
		std::thread::spawn(move || {
			while let Some(message) = read_message(&mut stdout) {
				if received.send(message).is_err() {
					return;
				}
			}
		});
		Self {
			child,
			input,
			output,
			next: 1,
		}
	}

	fn start(root: &Path) -> Self {
		let mut server = Self::spawn(root);
		let response = server.request("initialize", json!({"capabilities": {}}));
		assert!(response["result"].is_object(), "{response:#}");
		server.notify("initialized", json!({}));
		server
	}

	fn send(&mut self, message: Value) {
		self.send_bytes(framed(&message));
	}

	fn send_bytes(&mut self, bytes: Vec<u8>) {
		self.input.send(bytes).unwrap();
	}

	fn receive(&mut self) -> Value {
		self.output
			.recv_timeout(PATIENCE)
			.expect("a message of the server")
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
		assert!(wait(&mut self.child).success());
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
	let mut server = Server::spawn(root.path());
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
	let mut child = start_server(noxi(root.path()).arg("lsp"));
	let mut input = child.stdin.take().unwrap();
	let mut output = BufReader::new(child.stdout.take().unwrap());
	let uri = format!("file://{}", root.path().join("c.nix").display());
	let request = |id: u64, method: &str, params: Value| json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
	let mut messages = vec![
		request(1, "initialize", json!({"capabilities": {}})),
		json!({
			"jsonrpc": "2.0",
			"method": "textDocument/didOpen",
			"params": {"textDocument": {"uri": uri, "languageId": "nix", "version": 1, "text": "let a = 1; in a\n"}},
		}),
	];
	// More answers and more requests than two pipes hold.
	let completion = |id| request(id, "textDocument/completion", at(&uri, 0, 14));
	messages.extend((1000..1300).map(completion));
	let filler = "x".repeat(200_000);
	let changed = change(&uri, 2, &format!("let a = 1; in a # {filler}\n"));
	messages.extend(std::iter::repeat_n(changed, 5));
	messages.push(completion(1300));
	let (sent, all_sent) = channel();
	let writer = std::thread::spawn(move || {
		for message in messages {
			input.write_all(&framed(&message)).ok()?;
		}
		sent.send(()).ok()?;
		Some(input)
	});
	if all_sent.recv_timeout(Duration::from_secs(30)).is_err() {
		child.kill().unwrap();
		child.wait().unwrap();
		panic!("the server stopped reading while nobody read its output");
	}
	// The answers are all there once the client reads them: a completion, or
	// that the text has changed since the request.
	drop(writer.join().unwrap());
	let (answers, all_answers) = channel();
	std::thread::spawn(move || {
		let messages: Vec<Value> = std::iter::from_fn(|| read_message(&mut output)).collect();
		let _ = answers.send(messages);
	});
	let answers = all_answers.recv_timeout(PATIENCE);
	let _ = child.kill();
	child.wait().unwrap();
	let mut answered = Vec::new();
	let mut dropped = 0;
	for message in answers.expect("the server ends") {
		let Some(id @ 1000..) = message["id"].as_u64() else {
			continue;
		};
		let superseded = message["error"]["code"] == -32801 && id < 1300;
		assert!(superseded || message["result"].is_object(), "{message:#}");
		dropped += usize::from(superseded);
		answered.push(id);
	}
	answered.sort_unstable();
	assert_eq!(answered, (1000..=1300).collect::<Vec<_>>());
	// The output blocks before all requests are answered, and the text changes
	// after them.
	assert!(dropped > 0);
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

#[test]
fn lsp_reads_open_buffers_and_checks_importers_again() {
	let root = project(&[
		("main.nix", "let lib = import ./lib.nix; in lib.b\n"),
		("lib.nix", "{ a = 1; }\n"),
		("disk.nix", "(import ./other.nix).b\n"),
		("other.nix", "{ a = 1; }\n"),
		("later.nix", "(import ./new).b\n"),
	]);
	let mut server = Server::start(root.path());
	let main = server.open(&root.path().join("main.nix"));
	let found = server.diagnostics(&main);
	assert_eq!(found[0]["code"], "missing-attribute", "{found:#?}");
	// A change in the buffer of the import counts before it is saved.
	let lib = server.open(&root.path().join("lib.nix"));
	assert_eq!(server.diagnostics(&main).len(), 1);
	server.send(change(&lib, 2, "{\n\ta = 1;\n\tb = 2;\n}\n"));
	assert_eq!(server.diagnostics(&main), [] as [Value; 0]);
	let definition = server.request("textDocument/definition", at(&main, 0, 35));
	assert_eq!(definition["result"][0]["uri"], lib, "{definition:#}");
	assert_eq!(
		definition["result"][0]["range"]["start"],
		json!({"line": 2, "character": 1})
	);
	// Closing it without saving goes back to the file.
	server.notify(
		"textDocument/didClose",
		json!({"textDocument": {"uri": lib}}),
	);
	assert_eq!(server.diagnostics(&main).len(), 1);
	// Files that are not open change on disk, or appear.
	let disk = server.open(&root.path().join("disk.nix"));
	assert_eq!(server.diagnostics(&disk).len(), 1);
	let later = server.open(&root.path().join("later.nix"));
	assert_eq!(server.diagnostics(&later), [] as [Value; 0]);
	let changed = |name: &str| json!({"changes": [{"uri": format!("file://{}", root.path().join(name).display()), "type": 2}]});
	std::fs::write(root.path().join("other.nix"), "{ b = 1; }\n").unwrap();
	server.notify("workspace/didChangeWatchedFiles", changed("other.nix"));
	assert_eq!(server.diagnostics(&disk), [] as [Value; 0]);
	std::fs::create_dir(root.path().join("new")).unwrap();
	std::fs::write(root.path().join("new/default.nix"), "{ a = 1; }\n").unwrap();
	server.notify(
		"workspace/didChangeWatchedFiles",
		changed("new/default.nix"),
	);
	assert_eq!(server.diagnostics(&later).len(), 1);
	server.shutdown();
}

#[cfg(unix)]
#[test]
fn lsp_notices_imports_replaced_by_files_with_the_same_time() {
	let root = project(&[
		("main.nix", "(import ./lib.nix).b\n"),
		("a.nix", "{ a = 1; }\n"),
		("b.nix", "{ b = 1; }\n"),
	]);
	// Files of the store all have the same time, and these the same size.
	for name in ["a.nix", "b.nix"] {
		let file = std::fs::File::options()
			.write(true)
			.open(root.path().join(name))
			.unwrap();
		file.set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1))
			.unwrap();
	}
	let import = root.path().join("lib.nix");
	std::fs::rename(root.path().join("a.nix"), &import).unwrap();
	std::thread::sleep(Duration::from_millis(200));
	let mut server = Server::start(root.path());
	let main = server.open(&root.path().join("main.nix"));
	assert_eq!(server.diagnostics(&main).len(), 1);
	std::fs::rename(root.path().join("b.nix"), &import).unwrap();
	server.send(change(&main, 2, "(import ./lib.nix).b # again\n"));
	assert_eq!(server.diagnostics(&main), [] as [Value; 0]);
	server.shutdown();
}

#[test]
fn lsp_follows_the_life_cycle_of_the_protocol() {
	let root = project(&[("a.nix", "nope\n")]);
	let mut server = Server::spawn(root.path());
	let error = |response: Value| response["error"]["code"].as_i64();
	let early = server.request("textDocument/hover", json!({}));
	assert_eq!(error(early), Some(-32002));
	let capabilities = json!({"capabilities": {"workspace": {"didChangeWatchedFiles": {"dynamicRegistration": true}}}});
	let first = server.request("initialize", capabilities.clone());
	assert_eq!(
		first["result"]["capabilities"]["renameProvider"]["prepareProvider"],
		true
	);
	server.notify("initialized", json!({}));
	let watch = server.receive();
	assert_eq!(watch["method"], "client/registerCapability", "{watch:#}");
	// The answer to the server's request is not a request.
	server.send(json!({"jsonrpc": "2.0", "id": watch["id"], "result": null}));
	let again = server.request("initialize", capabilities);
	assert_eq!(error(again), Some(-32600));
	server.send(json!([1]));
	assert_eq!(error(server.receive()), Some(-32600));
	// What is not JSON is refused, and the next message is read.
	server.send_bytes(b"Content-Length: 5\r\n\r\n{nope".to_vec());
	assert_eq!(error(server.receive()), Some(-32700));
	let uri = server.open(&root.path().join("a.nix"));
	assert_eq!(server.diagnostics(&uri).len(), 1);
	assert_eq!(
		server.request("shutdown", Value::Null)["result"],
		Value::Null
	);
	let late = server.request("textDocument/hover", at(&uri, 0, 0));
	assert_eq!(error(late), Some(-32600));
	server.notify("exit", Value::Null);
	assert!(wait(&mut server.child).success());
	// A header that does not say where the next message starts ends it.
	for header in [
		"Content-Length: 18000000000000000000\r\n\r\n",
		"Content-Length: 1000000000000000\r\n\r\n",
		"Content-Length: x\r\n\r\n",
		"Content-Type: x\r\n\r\n",
	] {
		let mut server = Server::start(root.path());
		server.send_bytes(header.into());
		assert_eq!(error(server.receive()), Some(-32700), "{header}");
		assert_eq!(wait(&mut server.child).code(), Some(1), "{header}");
	}
}

#[test]
fn lsp_finds_references_and_renames_them() {
	let source = "let
	n = 1;
	s.a = n;
	s.b = 2;
	f = x@{ y ? n, ... }: x.y + y;
	inherit (s) a;
in
{
	inherit n s;
	r = rec { m = 2; v = n; inherit n; };
	w = with { n = 5; k = 6; }; [ n k a (f { y = 3; }) ];
}
";
	let root = project(&[("r.nix", source)]);
	let before = evaluate(root.path(), "r.nix");
	let mut server = Server::start(root.path());
	let uri = server.open(&root.path().join("r.nix"));
	let mut references = |line, character, declaration| {
		let mut params = at(&uri, line, character);
		params["context"] = json!({"includeDeclaration": declaration});
		let response = server.request("textDocument/references", params);
		response["result"]
			.as_array()
			.unwrap_or_else(|| panic!("{response:#}"))
			.iter()
			.map(|r| {
				let start = &r["range"]["start"];
				(
					start["line"].as_u64().unwrap(),
					start["character"].as_u64().unwrap(),
				)
			})
			.collect::<Vec<_>>()
	};
	// `n` in the value of `v` is the attribute that `inherit n;` adds.
	let uses = [(2, 7), (4, 13), (8, 9), (9, 33), (10, 31)];
	assert_eq!(references(1, 1, false), uses);
	// From a use, with the binding.
	let mut all = uses.to_vec();
	all.insert(0, (1, 1));
	assert_eq!(references(2, 7, true), all);
	// Both definitions bind `s`.
	assert_eq!(references(3, 1, true), [(2, 1), (3, 1), (5, 10), (8, 11)]);
	let mut rename = |line, character, name: &str| {
		let mut params = at(&uri, line, character);
		params["newName"] = json!(name);
		server.request("textDocument/rename", params)
	};
	let apply = |response: &Value| {
		let mut edits: Vec<_> = response["result"]["changes"][&uri]
			.as_array()
			.unwrap_or_else(|| panic!("{response:#}"))
			.clone();
		edits.sort_by_key(|e| {
			let start = &e["range"]["start"];
			(start["line"].as_u64(), start["character"].as_u64())
		});
		let offset = |position: &Value| {
			let line = position["line"].as_u64().unwrap() as usize;
			let start: usize = source.split_inclusive('\n').take(line).map(str::len).sum();
			start + position["character"].as_u64().unwrap() as usize
		};
		let mut text = source.to_owned();
		for e in edits.iter().rev() {
			let range = offset(&e["range"]["start"])..offset(&e["range"]["end"]);
			text.replace_range(range, e["newText"].as_str().unwrap());
		}
		text
	};
	for (line, character, name, expected) in [
		(1, 1, "number", "inherit s; n = number;"),
		(2, 1, "set", "inherit (set) a;"),
		(
			4,
			5,
			"arguments",
			"arguments@{ y ? n, ... }: arguments.y + y",
		),
	] {
		let text = apply(&rename(line, character, name));
		assert!(text.contains(expected), "{text}");
		std::fs::write(root.path().join("renamed.nix"), &text).unwrap();
		assert_eq!(evaluate(root.path(), "renamed.nix"), before, "{text}");
	}
	// Taken names, names in the way at a use, and names that others use.
	for (line, character, name) in [
		(1, 1, "s"),
		(1, 1, "m"),
		(1, 1, "k"),
		(1, 1, "with"),
		(4, 9, "z"),
		(5, 13, "z"),
		(9, 11, "z"),
		(10, 33, "z"),
		// Names that operators and `<x>` look up, and one that is syntax.
		(1, 1, "__sub"),
		(1, 1, "__mul"),
		(1, 1, "__div"),
		(1, 1, "__lessThan"),
		(1, 1, "__findFile"),
		(1, 1, "__nixPath"),
		(1, 1, "__curPos"),
	] {
		let response = rename(line, character, name);
		assert!(
			response["error"]["message"].is_string(),
			"{line}:{character} {name}: {response:#}"
		);
	}
	let prepared = server.request("textDocument/prepareRename", at(&uri, 1, 1));
	assert_eq!(prepared["result"]["placeholder"], "n", "{prepared:#}");
	let refused = server.request("textDocument/prepareRename", at(&uri, 9, 11));
	assert!(
		refused["error"]["message"]
			.as_str()
			.unwrap()
			.contains("`rec` set"),
		"{refused:#}"
	);
	// `1 - 2` uses `__sub` without naming it.
	let special = root.path().join("special.nix");
	std::fs::write(&special, "let __sub = x: y: 9; in 1 - 2\n").unwrap();
	assert_eq!(evaluate(root.path(), "special.nix").trim(), "9");
	let uri = server.open(&special);
	let mut params = at(&uri, 0, 5);
	params["newName"] = json!("a");
	for (method, params) in [
		("textDocument/prepareRename", at(&uri, 0, 5)),
		("textDocument/rename", params),
	] {
		let refused = server.request(method, params);
		assert!(
			refused["error"]["message"]
				.as_str()
				.is_some_and(|message| message.contains("Nix syntax uses")),
			"{refused:#}"
		);
	}
	server.shutdown();
}

#[test]
fn lsp_follows_search_paths_and_decided_with_sets() {
	let root = project(&[
		(
			"m.nix",
			"let pkgs = import <nixpkgs> { }; a = { x = 1; }; b = { y = 2; }; in with a; with b; [ x pkgs.hello builtins.h ]\n",
		),
		("channel/default.nix", "{ ... }: { hello = 1; }\n"),
	]);
	let mut command = noxi(root.path());
	command.env(
		"NIX_PATH",
		format!("nixpkgs={}", root.path().join("channel").display()),
	);
	let mut server = Server::spawn_command(command.arg("lsp"));
	server.request("initialize", json!({"capabilities": {}}));
	let uri = server.open(&root.path().join("m.nix"));
	let channel = format!(
		"file://{}",
		root.path().join("channel/default.nix").display()
	);
	for character in [20, 95] {
		let definition = server.request("textDocument/definition", at(&uri, 0, character));
		assert_eq!(definition["result"][0]["uri"], channel, "{definition:#}");
	}
	// `x` is in the outer set only, which the file shows.
	let definition = server.request("textDocument/definition", at(&uri, 0, 86));
	assert_eq!(
		definition["result"],
		json!([{"uri": uri, "range": {"start": {"line": 0, "character": 39}, "end": {"line": 0, "character": 40}}}])
	);
	let hover = server.request("textDocument/hover", at(&uri, 0, 86));
	let text = hover["result"]["contents"]["value"].as_str().unwrap();
	assert!(text.contains("supplied by `with a;`"), "{text}");
	let completion = server.request("textDocument/completion", at(&uri, 0, 109));
	assert!(
		completion["result"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|item| item["label"] == "hashString"),
		"{completion:#}"
	);
	server.shutdown();
}
