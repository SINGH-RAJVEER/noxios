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

/// Errors in the pinned Nixpkgs that are real, each confirmed with
/// `noxi eval --impure`: they fail whenever the code is evaluated, which
/// laziness has so far avoided.
const TRUE_POSITIVES: &[(&str, u64, &str)] = &[
	// `"${ipv6Pieces}"` with `ipv6Pieces = 8`, in a `throw` message.
	("lib/network/internal.nix", 109, "invalid-interpolation"),
	// `types.null` does not exist ("Did you mean nullOr?").
	("lib/tests/misc.nix", 4701, "missing-attribute"),
	// `systems.examples.iphone32` was removed ("Did you mean iphone64?").
	("pkgs/top-level/release-cross.nix", 205, "missing-attribute"),
];

fn intended(nixpkgs: &Path, diagnostic: &Value) -> bool {
	let file = diagnostic["file"].as_str().unwrap();
	let relative = file
		.strip_prefix(&format!("{}/", nixpkgs.display()))
		.unwrap_or(file);
	TRUE_POSITIVES.iter().any(|(f, line, code)| {
		*f == relative && diagnostic["line"] == *line && diagnostic["code"] == *code
	})
}

#[test]
fn nixpkgs_lib_and_top_level_have_no_false_positives() {
	let Some(nixpkgs) = std::env::var_os("NOXI_NIXPKGS").map(PathBuf::from) else {
		eprintln!("NOXI_NIXPKGS is not set; skipping the Nixpkgs sweep");
		return;
	};
	let errors: Vec<Value> = ["lib", "pkgs/top-level"]
		.into_iter()
		.flat_map(|dir| nixpkgs_errors(&nixpkgs, dir))
		.collect();
	let (known, unexpected): (Vec<_>, Vec<_>) =
		errors.into_iter().partition(|d| intended(&nixpkgs, d));
	assert!(
		unexpected.is_empty(),
		"false positives: {:#}",
		Value::Array(unexpected)
	);
	assert_eq!(
		known.len(),
		TRUE_POSITIVES.len(),
		"{:#}",
		Value::Array(known)
	);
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
