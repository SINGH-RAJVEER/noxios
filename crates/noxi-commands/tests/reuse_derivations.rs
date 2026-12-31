//! Reuse of evaluations that select derivations in a real store. Each step
//! runs a command with reuse in one private store and without it in another,
//! compares the output, the exit status and what is in the stores afterwards,
//! and says what the reuse did.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

/// Reads files, copies them, writes derivations and texts, and leaves one text
/// out of the closure of its result.
const PACKAGE: &str = r#"
{ text ? "file" }:
let
	unused = builtins.toFile "unused" "in no closure";
	dependency = derivation {
		name = "dependency";
		system = "x86_64-linux";
		builder = "${./tools}/sh";
		args = [ "-c" "echo dependency > $out" ];
	};
in
derivation {
	name = "package";
	system = "x86_64-linux";
	builder = "${./tools}/sh";
	args = [ "-c" "read -r line < ${./sources}/kept; echo \"$line\" ${text} ${dependency} > $out" ];
	mentioned = builtins.unsafeDiscardStringContext unused;
	entries = builtins.attrNames (builtins.readDir ./sources);
	optional = if builtins.pathExists ./optional then builtins.readFile ./optional else "";
	filtered = builtins.path {
		name = "filtered";
		path = ./sources;
		filter = path: type: baseNameOf path != "skipped";
	};
	# Building the dependency changes the answer.
	built = builtins.pathExists (builtins.unsafeDiscardStringContext dependency.outPath);
}
"#;

const FLAKE: &str = r#"
{
	inputs.dependency.url = "path:DEPENDENCY";
	outputs = { self, dependency }: {
		packages.x86_64-linux.default = import ./default.nix { inherit (dependency) text; };
	};
}
"#;

struct Fixture {
	_dir: noxi_test_support::TempDir,
	root: PathBuf,
	/// The stores are at their logical path instead of below another root.
	undiverted: bool,
	/// A daemon has the store of each side.
	daemons: Vec<Child>,
}

impl Drop for Fixture {
	fn drop(&mut self) {
		for daemon in &mut self.daemons {
			let _ = daemon.kill();
			let _ = daemon.wait();
		}
	}
}

/// The program, the arguments, and what comes on the standard input.
type Run<'a> = (&'a str, &'a [&'a str]);

const INSTANTIATE: Run<'static> = ("nix-instantiate", &["default.nix"]);
const BUILD: Run<'static> = ("nix-build", &["default.nix", "--no-out-link"]);
const FLAKE_BUILD: Run<'static> = ("nix", &["build", "--no-link", "--print-out-paths"]);
const FILE_BUILD: Run<'static> = (
	"nix",
	&["build", "-f", "default.nix", "--json", "--no-link"],
);

impl Fixture {
	fn new() -> Self {
		let dir = noxi_test_support::tempdir().unwrap();
		let root = dir.path().canonicalize().unwrap();
		for name in [
			"on/home",
			"off/home",
			"conf",
			"project/sources",
			"dependency",
		] {
			fs::create_dir_all(root.join(name)).unwrap();
		}
		let fixture = Self {
			_dir: dir,
			root,
			undiverted: false,
			daemons: Vec::new(),
		};
		fixture.write(
			"conf/nix.conf",
			"experimental-features = nix-command flakes\nsandbox = false\nsubstituters =\nflake-registry =\n",
		);
		fixture.write("project/default.nix", PACKAGE);
		// The host's shell is not in a store below another root.
		fs::create_dir(fixture.path("project/tools")).unwrap();
		fs::copy(busybox(), fixture.path("project/tools/sh")).unwrap();
		fixture.write("project/sources/kept", "kept\n");
		fixture.write("project/sources/skipped", "skipped\n");
		fixture.write(
			"dependency/flake.nix",
			"{ outputs = _: { text = import ./text.nix; }; }",
		);
		fixture.write("dependency/text.nix", "\"dependency\"");
		fixture
	}

	/// A project that is a flake in a Git repository, with its lock file.
	fn flake() -> Self {
		let fixture = Self::new();
		fixture.write(
			"project/flake.nix",
			&FLAKE.replace("DEPENDENCY", fixture.path("dependency").to_str().unwrap()),
		);
		fixture.git(&["init", "-q"]);
		fixture.git(&["add", "-A"]);
		for reuse in [false, true] {
			// Both sides lock, so that both have the same paths.
			let _ = fs::remove_file(fixture.path("project/flake.lock"));
			let locked = fixture.run(reuse, &("nix", &["flake", "lock"]));
			assert!(locked.status.success(), "{}", text(&locked.stderr));
		}
		fixture.commit();
		fixture
	}

	fn start_daemons(&mut self) {
		for side in ["on", "off"] {
			let side = self.path(side);
			let daemon = Command::new(env!("CARGO_BIN_EXE_nix"))
				.arg0("nix-daemon")
				.arg("--store")
				.arg(format!("local?root={}", side.join("store").display()))
				.env_clear()
				.env("PATH", std::env::var_os("PATH").unwrap())
				.env("HOME", side.join("home"))
				.env("NIX_CONF_DIR", self.path("conf"))
				.env("NIX_DAEMON_SOCKET_PATH", side.join("socket"))
				.stdin(Stdio::null())
				.stdout(Stdio::null())
				.stderr(Stdio::null())
				.spawn()
				.unwrap();
			self.daemons.push(daemon);
			let start = Instant::now();
			while UnixStream::connect(side.join("socket")).is_err() {
				assert!(start.elapsed() < Duration::from_secs(20));
				std::thread::sleep(Duration::from_millis(10));
			}
		}
	}

	fn git(&self, args: &[&str]) {
		let status = Command::new("git")
			.args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
			.args(args)
			.env("GIT_CONFIG_GLOBAL", "/dev/null")
			.current_dir(self.path("project"))
			.status()
			.unwrap();
		assert!(status.success());
	}

	fn commit(&self) {
		self.git(&["add", "-A"]);
		self.git(&["commit", "-qm", "change"]);
	}

	fn path(&self, name: &str) -> PathBuf {
		self.root.join(name)
	}

	fn write(&self, name: &str, contents: &str) {
		fs::write(self.path(name), contents).unwrap();
	}

	fn command(&self, reuse: bool, (program, args): &Run) -> Command {
		let side = self.path(if reuse { "on" } else { "off" });
		let mut command = Command::new(match *program {
			"nix-instantiate" => env!("CARGO_BIN_EXE_nix-instantiate"),
			"nix-build" => env!("CARGO_BIN_EXE_nix-build"),
			"nix-store" => env!("CARGO_BIN_EXE_nix-store"),
			_ => env!("CARGO_BIN_EXE_nix"),
		});
		command
			.arg0(program)
			.env_clear()
			.env("PATH", std::env::var_os("PATH").unwrap())
			.env("HOME", side.join("home"))
			.env("NIX_CONF_DIR", self.path("conf"))
			.env("NIX_USER_CONF_FILES", "")
			.env("NIX_PATH", "")
			.current_dir(self.path("project"))
			.stdin(Stdio::null())
			.args(*args);
		if self.undiverted {
			// The two sides take turns in the same place.
			command
				.env("NIX_STORE_DIR", self.path("store"))
				.env("NIX_STATE_DIR", self.path("var"))
				.env("NIX_LOG_DIR", self.path("log-dir"))
				.env("NIX_REMOTE", "local");
		} else if !self.daemons.is_empty() {
			command.arg("--store").arg(format!(
				"unix://{}?root={}",
				side.join("socket").display(),
				side.join("store").display()
			));
		} else {
			command.arg("--store").arg(side.join("store"));
		}
		if reuse {
			command
				.env("NOXI_EVAL_REUSE", "on")
				.env("NOXI_EVAL_REUSE_DIR", self.path("records"))
				.env("NOXI_EVAL_REUSE_LOG", self.path("log"));
		}
		command
	}

	fn run(&self, reuse: bool, run: &Run) -> Output {
		self.command(reuse, run).output().unwrap()
	}

	/// The names in the store of a side, which say what is in each path.
	fn stored(&self, side: &str) -> BTreeSet<String> {
		let store = self.path(side).join("store/nix/store");
		let Ok(entries) = fs::read_dir(store) else {
			return BTreeSet::new();
		};
		entries
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.filter(|name| !name.starts_with('.') && !name.ends_with(".lock"))
			.collect()
	}

	/// What the reuse did, after a comparison with a run without it.
	#[track_caller]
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
		assert_eq!(self.stored("on"), self.stored("off"));
		fs::read_to_string(self.path("log"))
			.unwrap_or_default()
			.lines()
			.map(|line| {
				let line: serde_json::Value = serde_json::from_str(line).unwrap();
				line["outcome"].as_str().unwrap().to_owned()
			})
			.collect::<Vec<_>>()
			.join(" ")
	}

	/// The run is evaluated once more, and then reused.
	#[track_caller]
	fn changed(&self, run: &Run) {
		assert_eq!(self.compare(run), "miss stored");
		assert_eq!(self.compare(run), "hit");
		// A run that reuses a record leaves it as it is.
		assert_eq!(self.compare(run), "hit");
	}

	/// Run a store command on both sides.
	#[track_caller]
	fn both(&self, run: &Run) {
		for reuse in [false, true] {
			let done = self.run(reuse, run);
			assert!(done.status.success(), "{}", text(&done.stderr));
		}
	}

	/// The path in both stores whose name ends like this.
	#[track_caller]
	fn named(&self, end: &str) -> String {
		let stored = self.stored("on");
		let mut names = stored.iter().filter(|name| name.ends_with(end));
		let name = names.next().unwrap();
		assert_eq!(names.next(), None);
		format!("/nix/store/{name}")
	}
}

/// A static shell: `NOXI_TEST_BUSYBOX`, or what `target/test-busybox` is.
fn busybox() -> PathBuf {
	std::env::var_os("NOXI_TEST_BUSYBOX")
		.map_or_else(
			|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-busybox"),
			PathBuf::from,
		)
		.join("bin/busybox")
}

fn text(bytes: &[u8]) -> String {
	String::from_utf8_lossy(bytes).into_owned()
}

/// Every change of a source that decides the derivation is noticed, also
/// after the result was reused.
#[test]
fn a_changed_source_is_evaluated_again() {
	let fixture = Fixture::new();
	fixture.changed(&INSTANTIATE);
	fixture.write("project/sources/kept", "other\n");
	fixture.changed(&INSTANTIATE);
	fixture.write("project/sources/new", "");
	fixture.changed(&INSTANTIATE);
	fs::remove_file(fixture.path("project/sources/new")).unwrap();
	fixture.changed(&INSTANTIATE);
	fs::set_permissions(
		fixture.path("project/sources/kept"),
		fs::Permissions::from_mode(0o755),
	)
	.unwrap();
	fixture.changed(&INSTANTIATE);
	symlink("kept", fixture.path("project/sources/link")).unwrap();
	fixture.changed(&INSTANTIATE);
	fixture.write("project/optional", "now there");
	fixture.changed(&INSTANTIATE);
	fixture.write("project/unrelated", "");
	assert_eq!(fixture.compare(&INSTANTIATE), "hit");
}

/// A build changes an answer that the evaluation got from the store, and what
/// it leaves is reused with the usual links and messages.
#[test]
fn builds_continue_from_a_reused_evaluation() {
	let fixture = Fixture::new();
	assert_eq!(fixture.compare(&BUILD), "miss stored");
	fixture.changed(&BUILD);
	fixture.changed(&FILE_BUILD);
	let linked: Run = ("nix-build", &["default.nix"]);
	// The link is not part of the evaluation.
	assert_eq!(fixture.compare(&linked), "hit");
	assert!(fixture.path("project/result").is_symlink());
}

/// An output is not part of what is reused: the build makes it again.
#[test]
fn a_deleted_output_is_built_from_a_reused_evaluation() {
	let fixture = Fixture::new();
	assert_eq!(fixture.compare(&BUILD), "miss stored");
	fixture.changed(&BUILD);
	let output = text(&fixture.run(true, &BUILD).stdout);
	fixture.both(&("nix-store", &["--delete", output.trim()]));
	assert_eq!(fixture.compare(&BUILD), "hit");
	assert!(
		fixture
			.stored("on")
			.iter()
			.any(|name| output.contains(name.as_str()))
	);
}

/// What was collected is made again, even if the result does not refer to it.
#[test]
fn a_collected_path_is_evaluated_again() {
	let fixture = Fixture::new();
	fixture.changed(&INSTANTIATE);
	fixture.both(&("nix-store", &["--gc"]));
	fixture.changed(&INSTANTIATE);
	let unused = fixture.named("-unused");
	fixture.both(&("nix-store", &["--delete", &unused]));
	fixture.changed(&INSTANTIATE);
}

/// The inputs of a flake are resolved by each run, so that the same sources in
/// another state are not the same request.
#[test]
fn a_flake_is_reused_only_with_its_locked_inputs() {
	let fixture = Fixture::flake();
	// Pure evaluation does not see the output that the first run builds.
	fixture.changed(&FLAKE_BUILD);

	// A file that Git does not have changes nothing.
	fixture.write("project/untracked", "");
	assert_eq!(fixture.compare(&FLAKE_BUILD), "hit");
	fs::remove_file(fixture.path("project/untracked")).unwrap();

	// A clean tree turns dirty.
	fixture.write("project/sources/kept", "dirty\n");
	assert_eq!(fixture.compare(&FLAKE_BUILD), "miss stored");
	assert_eq!(fixture.compare(&FLAKE_BUILD), "hit");
	fixture.commit();
	assert_eq!(fixture.compare(&FLAKE_BUILD), "miss stored");
	assert_eq!(fixture.compare(&FLAKE_BUILD), "hit");

	// The input is no longer in the store. The run has it fetched, which is
	// not stored, and the one after that finds it.
	let locked = |fixture: &Fixture| {
		fixture
			.stored("on")
			.into_iter()
			.filter(|name| {
				let path = fixture.path("on/store/nix/store").join(name);
				path.join("text.nix").exists()
			})
			.map(|name| format!("/nix/store/{name}"))
			.collect::<Vec<_>>()
	};
	let [input] = &locked(&fixture)[..] else {
		panic!("one path has the input");
	};
	fixture.both(&("nix-store", &["--delete", input]));
	assert_eq!(fixture.compare(&FLAKE_BUILD), "miss refused");
	assert_eq!(fixture.compare(&FLAKE_BUILD), "hit");

	// The input changes and is locked again.
	fixture.write("dependency/text.nix", "\"another\"");
	fixture.both(&("nix", &["flake", "update"]));
	assert_eq!(fixture.compare(&FLAKE_BUILD), "miss stored");
	assert_eq!(fixture.compare(&FLAKE_BUILD), "hit");
	let built = text(&fixture.run(true, &FLAKE_BUILD).stdout);
	let built = fixture.path("on/store").join(&built.trim()[1..]);
	assert!(fs::read_to_string(built).unwrap().contains("another"));
}

/// A record says nothing of another store.
#[test]
fn another_store_is_another_request() {
	let fixture = Fixture::new();
	fixture.changed(&INSTANTIATE);
	for side in ["on", "off"] {
		fs::rename(
			fixture.path(side).join("store"),
			fixture.path(side).join("before"),
		)
		.unwrap();
	}
	// It is in the same place, but nothing is in it.
	fixture.changed(&INSTANTIATE);
	let elsewhere = fixture.path("elsewhere");
	let mut command = fixture.command(true, &INSTANTIATE);
	let _ = fs::remove_file(fixture.path("log"));
	assert!(
		command
			.arg("--store")
			.arg(&elsewhere)
			.status()
			.unwrap()
			.success()
	);
	assert!(
		fs::read_to_string(fixture.path("log"))
			.unwrap()
			.contains("there is no record")
	);
	assert!(elsewhere.join("nix/store").exists());
}

/// Failures, messages, builds during the evaluation and pipes happen each
/// time.
#[test]
fn effects_are_never_stored() {
	let fixture = Fixture::new();
	let package = |attribute: &str| {
		format!(
			"derivation {{ name = \"effect\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; effect = {attribute}; }}"
		)
	};
	for effect in [
		"throw \"no\"",
		"builtins.trace \"traced\" 1",
		"builtins.seq builtins.currentTime 1",
		"builtins.readFile (derivation { name = \"built\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; args = [ \"-c\" \"echo > $out\" ]; })",
		"builtins.storePath \"/nix/store/00000000000000000000000000000000-absent\"",
		"builtins.fetchTree { type = \"path\"; path = toString ./sources; }",
	] {
		let expression = package(effect);
		let run: Run = ("nix-instantiate", &["--expr", &expression]);
		for _ in 0..2 {
			assert_eq!(fixture.compare(&run), "miss refused", "{effect}");
		}
	}
	// A file turns into a pipe with other contents.
	let read = package("builtins.readFile ./input");
	let run: Run = ("nix-instantiate", &["--expr", &read]);
	fixture.write("project/input", "file");
	fixture.changed(&run);
	let from_file = text(&fixture.run(true, &run).stdout);
	fs::remove_file(fixture.path("project/input")).unwrap();
	symlink("/dev/stdin", fixture.path("project/input")).unwrap();
	let piped = fixture
		.command(true, &run)
		.stdin(fs::File::open(fixture.path("project/sources/kept")).unwrap())
		.output()
		.unwrap();
	assert!(piped.status.success(), "{}", text(&piped.stderr));
	assert_ne!(text(&piped.stdout), from_file);
	for args in [
		&["-"][..],
		&["default.nix", "--option", "restrict-eval", "true"],
		&["default.nix", "--dry-run"],
		&["default.nix", "-vvvv"],
	] {
		let mut command = fixture.command(true, &("nix-instantiate", args));
		let _ = fs::remove_file(fixture.path("log"));
		command.output().unwrap();
		assert!(
			fs::read_to_string(fixture.path("log"))
				.unwrap()
				.starts_with("{\"outcome\":\"off\""),
			"{args:?}"
		);
	}
}

/// A fetch with a hash whose path is in the store asks nothing else. Once the
/// path is gone, the source is fetched and compared with the hash again.
#[test]
fn a_fetch_with_a_hash_counts_only_while_its_path_is_there() {
	let fixture = Fixture::new();
	let hash = "sha256-eAUfqt4FnXCGbfaj+4PvNIch/XSofpPvlcST+H0NI2s=";
	let expression = format!(
		"derivation {{ name = \"fetched\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; source = builtins.readFile (builtins.fetchurl {{ url = \"file://{}\"; sha256 = \"{hash}\"; }}); }}",
		fixture.path("project/sources/kept").display()
	);
	let run: Run = ("nix-instantiate", &["--expr", &expression]);
	assert_eq!(fixture.compare(&run), "miss refused");
	fixture.changed(&run);
	fixture.both(&("nix-store", &["--gc"]));
	assert_eq!(fixture.compare(&run), "miss refused");
	// The path is there again, as the record says.
	assert_eq!(fixture.compare(&run), "hit");
	fixture.both(&("nix-store", &["--gc"]));
	fixture.write("project/sources/kept", "other\n");
	assert_eq!(fixture.compare(&run), "miss refused");
	assert!(!fixture.run(true, &run).status.success());
}

/// Arguments count by what they are, not by where they came from.
#[test]
fn an_argument_from_a_file_or_a_pipe_is_part_of_the_request() {
	let fixture = Fixture::new();
	fixture.write("argument", "one");
	let argument = fixture.path("argument");
	let run: Run = (
		"nix-instantiate",
		&[
			"default.nix",
			"--arg-from-file",
			"text",
			argument.to_str().unwrap(),
		],
	);
	fixture.changed(&run);
	fixture.write("argument", "two");
	fixture.changed(&run);
	let piped = |name: &str| {
		let _ = fs::remove_file(fixture.path("log"));
		let run: Run = (
			"nix-instantiate",
			&["default.nix", "--arg-from-stdin", "text"],
		);
		let done = fixture
			.command(true, &run)
			.stdin(fs::File::open(fixture.path(name)).unwrap())
			.output()
			.unwrap();
		assert!(done.status.success(), "{}", text(&done.stderr));
		text(&done.stdout)
	};
	let (one, two) = (
		piped("project/sources/kept"),
		piped("project/sources/skipped"),
	);
	assert_ne!(one, two);
	assert_eq!(piped("project/sources/kept"), one);
	assert!(
		fs::read_to_string(fixture.path("log"))
			.unwrap()
			.contains("\"outcome\":\"hit\"")
	);
}

/// What a daemon has is asked for, not assumed.
#[test]
fn a_collected_path_of_a_daemon_is_evaluated_again() {
	let mut fixture = Fixture::new();
	fixture.start_daemons();
	fixture.changed(&INSTANTIATE);
	fixture.both(&("nix-store", &["--gc"]));
	fixture.changed(&INSTANTIATE);
	fixture.write("project/sources/kept", "other\n");
	fixture.changed(&INSTANTIATE);
}

/// The same with a store that is at its logical path, as most are.
#[test]
fn a_store_in_its_own_place_is_checked_too() {
	let mut fixture = Fixture::new();
	fixture.undiverted = true;
	fixture.write(
		"project/default.nix",
		&PACKAGE.replace("built = builtins.pathExists", "built = builtins.typeOf"),
	);
	fixture.changed(&INSTANTIATE);
	fixture.write("project/sources/kept", "other\n");
	fixture.changed(&INSTANTIATE);
	let read = "let text = builtins.toFile \"text\" \"${./sources}\"; in derivation { name = \"read\"; system = \"x86_64-linux\"; builder = \"/bin/sh\"; text = builtins.readFile text; }";
	let run: Run = ("nix-instantiate", &["--expr", read]);
	fixture.changed(&run);
	let collected = fixture.run(true, &("nix-store", &["--gc"]));
	assert!(collected.status.success(), "{}", text(&collected.stderr));
	assert!(Path::new(&fixture.path("store")).exists());
	// The side without reuse runs first and makes the paths again.
	assert_eq!(fixture.compare(&run), "hit");
	let collected = fixture.run(true, &("nix-store", &["--gc"]));
	assert!(collected.status.success(), "{}", text(&collected.stderr));
	let _ = fs::remove_file(fixture.path("log"));
	assert!(fixture.run(true, &run).status.success());
	assert!(
		fs::read_to_string(fixture.path("log"))
			.unwrap()
			.starts_with("{\"outcome\":\"miss\"")
	);
}
