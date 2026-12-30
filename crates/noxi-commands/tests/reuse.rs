//! Reuse of whole evaluations: each step compares the command with reuse to
//! the same command without it, and says what the reuse did.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Uses each kind of answer that a machine gives.
const PROJECT: &str = r#"
{ name ? "none" }:
{
	inherit name;
	variable = builtins.getEnv "REUSE_TEST";
	config = if builtins.pathExists ./config.nix then import ./config.nix else "no config";
	linked = import ./current;
	found = import <part>;
	unknown = (builtins.tryEval <reuse-test-unknown>).success;
	tree = import ./tree;
	maybe = builtins.tryEval (import ./maybe.nix);
	filtered = builtins.unsafeDiscardStringContext (builtins.path {
		name = "filtered";
		path = ./sources;
		filter = path: type: type != "symlink" && baseNameOf path != "skipped";
	});
	pinned = builtins.unsafeDiscardStringContext (builtins.path {
		name = "pinned";
		path = ./sources/kept;
		recursive = false;
		sha256 = builtins.hashFile "sha256" ./sources/kept;
	});
	copied = builtins.unsafeDiscardStringContext "${./sources}";
	entries = builtins.readDir ./sources;
	position = (builtins.unsafeGetAttrPos "a" (import ./tree)).file;
}
"#;

struct Fixture {
	_dir: noxi_test_support::TempDir,
	root: PathBuf,
}

impl Fixture {
	fn new() -> Self {
		let dir = noxi_test_support::tempdir().unwrap();
		let root = dir.path().canonicalize().unwrap();
		for name in ["home", "first", "second", "tree", "sources/sub"] {
			fs::create_dir_all(root.join(name)).unwrap();
		}
		let fixture = Self { _dir: dir, root };
		fixture.write("default.nix", PROJECT);
		fixture.write("one.nix", "1");
		fixture.write("two.nix", "2");
		fixture.write("second/part.nix", "\"second\"");
		fixture.write("tree/default.nix", "{ a = import ./value.nix; }");
		fixture.write("tree/value.nix", "\"value\"");
		fixture.write("maybe.nix", "\"fine\"");
		fixture.write("sources/kept", "kept");
		fixture.write("sources/skipped", "skipped");
		fixture.write("sources/sub/kept", "kept below");
		symlink("one.nix", fixture.path("current")).unwrap();
		symlink(fixture.path("second/part.nix"), fixture.path("second/part")).unwrap();
		fixture
	}

	fn path(&self, name: &str) -> PathBuf {
		self.root.join(name)
	}

	fn write(&self, name: &str, contents: &str) {
		fs::write(self.path(name), contents).unwrap();
	}

	fn link(&self, target: &str) {
		fs::remove_file(self.path("current")).unwrap();
		symlink(target, self.path("current")).unwrap();
	}

	fn command(&self, reuse: bool, run: &Run) -> Command {
		let mut command = Command::new(env!("CARGO_BIN_EXE_nix-instantiate"));
		command
			.arg0("nix-instantiate")
			.env_clear()
			.current_dir(&self.root)
			.env("HOME", self.path("home"))
			.env("NIX_CONF_DIR", self.path("home"))
			.env("NIX_USER_CONF_FILES", "")
			.env("NIX_PATH", "")
			.env("NIX_REMOTE", "dummy://")
			.args(["--eval", "--strict", "--json"])
			.args(["-I", "first", "-I", "second"])
			.args(&run.args)
			.args(
				run.expression
					// The file has a function, which is called only with arguments.
					.map_or(vec!["--argstr", "unused", "", "default.nix"], |e| {
						vec!["--expr", e]
					}),
			);
		if let Some(value) = run.variable {
			command.env("REUSE_TEST", value);
		}
		if reuse {
			command
				.env("NOXI_EVAL_REUSE", run.mode)
				.env("NOXI_EVAL_REUSE_DIR", self.path("records"))
				.env("NOXI_EVAL_REUSE_LOG", self.path("log"));
		}
		command
	}

	fn run(&self, reuse: bool, run: &Run) -> Output {
		self.command(reuse, run).output().unwrap()
	}

	/// Run with and without reuse, compare, and give what the reuse did.
	fn compare(&self, run: &Run) -> String {
		let _ = fs::remove_file(self.path("log"));
		let expected = self.run(false, run);
		let actual = self.run(true, run);
		assert_eq!(
			(
				actual.status.code(),
				text(&actual.stdout),
				text(&actual.stderr)
			),
			(
				expected.status.code(),
				text(&expected.stdout),
				text(&expected.stderr)
			),
		);
		fs::read_to_string(self.path("log"))
			.unwrap()
			.lines()
			.map(|line| {
				let line: serde_json::Value = serde_json::from_str(line).unwrap();
				line["outcome"].as_str().unwrap().to_owned()
			})
			.collect::<Vec<_>>()
			.join(" ")
	}

	/// The machine changed in a way that the result depends on, so that it is
	/// evaluated once more and then reused.
	#[track_caller]
	fn changed(&self, run: &Run) {
		assert_eq!(self.compare(run), "miss stored");
		assert_eq!(self.compare(run), "hit");
	}
}

fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

struct Run<'a> {
	mode: &'a str,
	args: Vec<&'a str>,
	variable: Option<&'a str>,
	expression: Option<&'a str>,
}

impl Default for Run<'_> {
	fn default() -> Self {
		Self {
			mode: "on",
			args: Vec::new(),
			variable: None,
			expression: None,
		}
	}
}

fn expression(expression: &str) -> Run<'_> {
	Run {
		expression: Some(expression),
		..Run::default()
	}
}

/// Every change of an answer that the evaluation got is noticed, and so is
/// that it was undone.
#[test]
fn a_changed_answer_is_evaluated_again() {
	let fixture = Fixture::new();
	let run = Run::default();
	fixture.changed(&run);

	// The file that the command names.
	fixture.write("default.nix", &PROJECT.replace("none", "other"));
	fixture.changed(&run);
	fixture.write("default.nix", PROJECT);
	fixture.changed(&run);

	// A variable: another value, an empty one, and none again.
	for variable in [Some("value"), Some(""), None] {
		fixture.changed(&Run {
			variable,
			..Run::default()
		});
	}

	// A file that was not there.
	fixture.write("config.nix", "\"config\"");
	fixture.changed(&run);
	fs::remove_file(fixture.path("config.nix")).unwrap();
	fixture.changed(&run);

	// A link that leads elsewhere, even to the same contents.
	fixture.link("two.nix");
	fixture.changed(&run);
	fixture.write("same.nix", "2");
	fixture.link("same.nix");
	fixture.changed(&run);
	fixture.link("one.nix");
	fixture.changed(&run);

	// An earlier entry of the lookup path gets the file.
	fixture.write("first/part", "\"first\"");
	fixture.changed(&run);
	fs::remove_file(fixture.path("first/part")).unwrap();
	fixture.changed(&run);

	// Entries of a directory that a filter goes through.
	fixture.write("sources/sub/kept", "KEPT below");
	fixture.changed(&run);
	fixture.write("sources/sub/new", "");
	fixture.changed(&run);
	fs::remove_file(fixture.path("sources/sub/new")).unwrap();
	fixture.write("sources/sub/kept", "kept below");
	fixture.changed(&run);
	// An archive says whether a file can be executed.
	for mode in [0o755, 0o644] {
		fs::set_permissions(
			fixture.path("sources/kept"),
			fs::Permissions::from_mode(mode),
		)
		.unwrap();
		fixture.changed(&run);
	}
	// The same names with another type.
	fs::remove_file(fixture.path("sources/skipped")).unwrap();
	fs::create_dir(fixture.path("sources/skipped")).unwrap();
	fixture.changed(&run);

	// A failure that the evaluation catches, and then none.
	fixture.write("maybe.nix", "throw \"no\"");
	fixture.changed(&run);
	fixture.write("maybe.nix", "\"fine\"");
	fixture.changed(&run);

	// A message is not stored, and the result from before it is still right.
	fixture.write("maybe.nix", "builtins.trace \"traced\" \"fine\"");
	assert_eq!(fixture.compare(&run), "miss refused");
	fixture.write("maybe.nix", "\"fine\"");
	assert_eq!(fixture.compare(&run), "hit");

	// What nothing asked for does not matter.
	fixture.write("unrelated.nix", "1");
	assert_eq!(fixture.compare(&run), "hit");
}

/// A tree that is gone makes the evaluation fail, which is not stored.
#[test]
fn a_removed_tree_is_an_error_again() {
	let fixture = Fixture::new();
	let run = Run::default();
	fixture.changed(&run);
	fs::rename(fixture.path("tree"), fixture.path("gone")).unwrap();
	for _ in 0..2 {
		assert_eq!(fixture.compare(&run), "miss refused");
	}
	fs::rename(fixture.path("gone"), fixture.path("tree")).unwrap();
	assert_eq!(fixture.compare(&run), "hit");
}

/// A pipe gives its contents once, so they are neither stored nor taken from
/// the evaluation by a check, not even where a file was before.
#[test]
fn a_pipe_is_left_to_the_evaluation() {
	let fixture = Fixture::new();
	let piped = |expression: &str, contents: &str| {
		let mut child = fixture
			.command(true, &self::expression(expression))
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.spawn()
			.unwrap();
		let mut stdin = child.stdin.take().unwrap();
		stdin.write_all(contents.as_bytes()).unwrap();
		drop(stdin);
		text(&child.wait_with_output().unwrap().stdout)
	};
	for contents in ["one", "one", "two"] {
		assert_eq!(
			piped("builtins.readFile /dev/stdin", contents),
			format!("\"{contents}\"\n")
		);
	}
	fixture.write("input", "file");
	let read = "builtins.readFile ./input";
	fixture.changed(&expression(read));
	fs::remove_file(fixture.path("input")).unwrap();
	symlink("/dev/stdin", fixture.path("input")).unwrap();
	assert_eq!(piped(read, "pipe"), "\"pipe\"\n");
}

/// What the command is asked for is a part of the request.
#[test]
fn another_request_is_another_evaluation() {
	let fixture = Fixture::new();
	fixture.changed(&Run::default());
	for args in [
		vec!["--argstr", "name", "a"],
		vec!["--arg", "name", "\"a\" + \"b\""],
		vec!["-A", "tree"],
		vec!["-I", "part=one.nix"],
		vec!["--option", "max-call-depth", "5000"],
	] {
		fixture.changed(&Run {
			args,
			..Run::default()
		});
	}
	assert_eq!(fixture.compare(&Run::default()), "hit");

	// The result depends on the depth: with less of it there is an error.
	let deep = "let f = n: if n == 0 then 0 else 1 + f (n - 1); in f 300";
	fixture.changed(&expression(deep));
	let shallow = Run {
		args: vec!["--option", "max-call-depth", "100"],
		..expression(deep)
	};
	assert_eq!(fixture.compare(&shallow), "miss refused");
	assert_eq!(fixture.compare(&expression(deep)), "hit");
}

/// Messages, errors, the time and fetches happen each time. A quiet command
/// does not store them either.
#[test]
fn effects_are_never_stored() {
	let fixture = Fixture::new();
	for effect in [
		"builtins.trace \"traced\" 1",
		"builtins.tryEval (builtins.trace \"traced\" (throw \"caught\"))",
		"builtins.warn \"warned\" 1",
		"builtins.convertHash { hash = \"d41d8cd98f00b204e9800998ecf8427e\"; hashAlgo = \"md5\"; toHashFormat = \"base32\"; }",
		"builtins.findFile [ { prefix = \"\"; path = ./absent; } { prefix = \"\"; path = ./second; } ] \"part\"",
		"throw \"uncaught\"",
		"(builtins.fetchTarball ./absent.tar.gz)",
		"import (derivation { name = \"built\"; system = builtins.currentSystem; builder = \"/bin/sh\"; })",
		"builtins.tryEval (builtins.readFile (derivation { name = \"built\"; system = \"none\"; builder = \"none\"; }))",
		"builtins.fetchurl \"http://127.0.0.1:9/none\"",
		// Its value changes, but not whether it is used.
		"builtins.seq builtins.currentTime 1",
		"builtins.seq (builtins.deepSeq (builtins.attrValues { inherit (builtins) currentTime; }) 1) 2",
	] {
		for args in [vec![], vec!["--quiet"]] {
			let run = Run {
				args,
				..expression(effect)
			};
			for _ in 0..2 {
				assert_eq!(fixture.compare(&run), "miss refused", "{effect}");
			}
		}
	}
	// These take part in no result.
	fixture.changed(&expression("builtins ? currentTime"));
	fixture.changed(&expression("[ builtins.currentSystem builtins.nixPath ]"));
}

/// Requests that are not understood are evaluated as if there were no reuse.
#[test]
fn other_commands_are_left_alone() {
	let fixture = Fixture::new();
	for args in [
		vec!["--read-write-mode"],
		vec!["--option", "restrict-eval", "true"],
		vec!["--store", "dummy://?read-only=false"],
	] {
		let run = Run {
			args,
			..expression("1 + 1")
		};
		assert_eq!(fixture.compare(&run), "off");
	}
}

/// Damaged records and those that others could have written are not used, and
/// no record shows the value of a variable.
#[test]
fn records_are_not_trusted_blindly() {
	let fixture = Fixture::new();
	let secret = "a secret value of a variable";
	let run = Run {
		variable: Some(secret),
		..expression("builtins.stringLength (builtins.getEnv \"REUSE_TEST\")")
	};
	fixture.changed(&run);
	assert_eq!(
		fixture.compare(&Run {
			mode: "observe",
			..run
		}),
		"stored"
	);
	let records = fixture.path("records");
	let files: Vec<PathBuf> = fs::read_dir(&records)
		.unwrap()
		.map(|entry| entry.unwrap().path())
		.collect();
	// The key, a record and its summary.
	assert_eq!(files.len(), 3, "{files:?}");
	let contains = |bytes: &[u8]| {
		bytes
			.windows(secret.len())
			.any(|part| part == secret.as_bytes())
	};
	for file in &files {
		assert!(!contains(&fs::read(file).unwrap()));
		assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
	}
	let run = Run {
		variable: Some(secret),
		..expression("builtins.stringLength (builtins.getEnv \"REUSE_TEST\")")
	};
	let record = files
		.iter()
		.find(|file| file.extension() == Some("record".as_ref()))
		.unwrap();
	let whole = fs::read(record).unwrap();
	let mut damaged = whole.clone();
	*damaged.last_mut().unwrap() ^= 1;
	for contents in [&damaged[..], &whole[..whole.len() / 2], b""] {
		fs::write(record, contents).unwrap();
		fixture.changed(&run);
	}
	let open = |path: &Path, mode| {
		fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
	};
	open(record, 0o666);
	fixture.changed(&run);
	open(&records, 0o777);
	assert_eq!(fixture.compare(&run), "off");
}

/// `check` writes the stored output or fails, and never evaluates.
#[test]
fn a_check_does_not_evaluate() {
	let fixture = Fixture::new();
	for mode in ["check", "check-store"] {
		let check = Run {
			mode,
			..Run::default()
		};
		let absent = fixture.run(true, &check);
		assert_eq!(absent.status.code(), Some(1));
		assert!(absent.stdout.is_empty());
	}
	fixture.changed(&Run::default());
	for mode in ["check", "check-store"] {
		let check = Run {
			mode,
			..Run::default()
		};
		assert_eq!(fixture.compare(&check), "hit");
		fixture.write("tree/value.nix", "\"other\"");
		assert_eq!(fixture.run(true, &check).status.code(), Some(1));
		fixture.write("tree/value.nix", "\"value\"");
	}
}
