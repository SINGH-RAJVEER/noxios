//! `noxi build-replay` in the sandboxes of builds that really failed.
mod common;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::{Fixture, fails, ok, text};
use serde_json::Value;

/// What a process can see of its sandbox, one fact per line.
const FACTS: &str = r#"
	id; hostname; umask; ulimit -c; pwd
	cat /etc/passwd /etc/group /etc/hosts /proc/self/uid_map /proc/self/gid_map
	ls -la / | awk '{ print $1, $3, $4, $9 }'
	ls -1 --color=never /dev /etc /nix/store
	awk '{ print $5, $6 }' /proc/self/mountinfo
	awk -F: '/:/ { print "interface", $1 }' /proc/net/dev
	grep -E 'NoNewPrivs|Seccomp|CapEff|CapBnd' /proc/self/status
	readlink /proc/self/fd/0
	env | grep -v SHLVL | sort
"#;

struct Failed {
	fixture: Fixture,
	file: PathBuf,
}

impl Failed {
	/// A derivation that records what it sees and fails half way.
	fn new(rest: &str) -> Self {
		let fixture = Fixture::new();
		let input = fixture.derivation("input", "echo input > $out", "");
		let script = format!(
			r#"
				mkdir $out; echo partial > $out/file; cat $input > /dev/null
				mkdir src; cd src; echo made > made; mkfifo pipe
				export ADDED="set \"by\" the script"
				facts() {{ {FACTS} }}
				facts > ../facts
				{{ env | sed -n 's/["\\$]/\\&/g; s/^\([A-Za-z_]*\)=\(.*\)$/declare -x \1="\2"/p'; }} > ../env-vars
				echo '@nix {{ "action": "setPhase", "phase": "checkPhase" }}'
				echo checking >&2
				exit 7
			"#
		);
		let expression = fixture.derivation(
			"failing",
			&script.replace("''", "'''"),
			&format!("input = {input}; {rest}"),
		);
		let file = fixture.path("project/failing.nix");
		fs::write(&file, expression).unwrap();
		Self { fixture, file }
	}

	fn replay(&self, args: &[&str]) -> std::process::Output {
		let mut line = vec!["build-replay", "--file", self.file.to_str().unwrap()];
		line.extend(args);
		self.fixture.noxi(&line)
	}

	fn kept(&self) -> Vec<PathBuf> {
		fs::read_dir(self.fixture.path("root/nix/var/nix/builds"))
			.unwrap()
			.map(|entry| entry.unwrap().path())
			.collect()
	}

	fn build(&self) -> String {
		fails(self.fixture.noxi(&[
			"build",
			"--no-link",
			"--keep-failed",
			"--file",
			self.file.to_str().unwrap(),
		]))
	}

	/// The message that refuses to replay what is in `directory`.
	fn refused(&self, directory: &Path) -> String {
		fails(self.fixture.noxi(&[
			"build-replay",
			directory.to_str().unwrap(),
			"--command",
			"true",
		]))
	}

	/// The directories in the state directory with records in them.
	fn records(&self) -> Vec<PathBuf> {
		fs::read_dir(self.fixture.path("root/nix/var/nix/noxi-replay"))
			.unwrap()
			.map(|entry| entry.unwrap().path())
			.collect()
	}
}

fn read_json(file: &Path) -> Value {
	serde_json::from_slice(&fs::read(file).unwrap()).unwrap()
}

fn parse(output: &std::process::Output) -> Value {
	serde_json::from_slice(&output.stdout)
		.unwrap_or_else(|_| panic!("{}{}", text(&output.stdout), text(&output.stderr)))
}

#[test]
fn a_command_sees_the_sandbox_the_builder_saw() {
	// With and without access to the network.
	for rest in [
		"",
		r#"outputHashMode = "recursive"; outputHashAlgo = "sha256"; outputHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="; impureEnvVars = [ "SECRET" ];"#,
	] {
		let failed = Failed::new(rest);
		// No failed build is kept yet, so this one is.
		let first = failed.replay(&["--json", "--command", "cat", "../facts"]);
		assert!(text(&first.stderr).contains("building it now"));
		let first = parse(&first);
		assert_eq!(first["exitCode"], 0);
		assert_eq!(first["failedPhase"], "checkPhase");
		assert_eq!(first["directory"], "/build/src");
		let kept = failed.kept();
		assert_eq!(kept.len(), 1);

		let facts = first["output"].as_str().unwrap();
		assert!(
			facts.contains("uid=1000(nixbld) gid=100(nixbld)"),
			"{facts}"
		);
		assert!(facts.contains("ADDED=set \"by\" the script"), "{facts}");
		let again = parse(&failed.replay(&["--json", "--command", "sh", "-c", FACTS]));
		let differing: Vec<&str> = again["output"]
			.as_str()
			.unwrap()
			.lines()
			.filter(|line| !facts.lines().any(|fact| fact == *line))
			.chain(facts.lines().filter(|fact| {
				!again["output"]
					.as_str()
					.unwrap()
					.lines()
					.any(|line| line == *fact)
			}))
			.collect();
		assert!(differing.is_empty(), "{differing:?}");
		// The network of a fixed-output derivation is the host's.
		let interfaces = fs::read_to_string("/proc/net/dev").unwrap().lines().count() - 2;
		if interfaces > 1 {
			let seen = facts
				.lines()
				.filter(|line| line.starts_with("interface "))
				.count();
			assert_eq!(seen == 1, rest.is_empty(), "{facts}");
		}
		let differences = again["differences"].to_string();
		assert_eq!(
			differences.contains("the impure variable 'SECRET' was not recorded"),
			!rest.is_empty(),
			"{differences}"
		);
		assert!(differences.contains("src/pipe"), "{differences}");

		// What the build left is there, and a replay does not change it.
		let changed = failed.replay(&[
			"--json",
			"--command",
			"sh",
			"-c",
			"cat made $out/file && rm made $out/file && exit 3",
		]);
		assert_eq!(changed.status.code(), Some(3));
		assert_eq!(parse(&changed)["output"], "made\npartial\n");
		assert!(kept[0].join("build/src/made").exists());
		assert_eq!(failed.kept(), kept);
	}
}

#[test]
fn an_impure_value_is_not_written_to_the_record() {
	let failed = Failed::new(
		r#"outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="; impureEnvVars = [ "SECRET" ];"#,
	);
	let noxi = Path::new(env!("CARGO_BIN_EXE_noxi"));
	let output = failed
		.fixture
		.command(noxi)
		.env("SECRET", "hunter2")
		.args(["build", "--no-link", "--keep-failed", "--file"])
		.arg(&failed.file)
		.output()
		.unwrap();
	assert!(!output.status.success());
	let record = failed.records()[0].join("record.json");
	let record = fs::read_to_string(record).unwrap();
	assert!(record.contains("SECRET") && !record.contains("hunter2"));
}

#[test]
fn the_failed_builder_runs_again() {
	let failed = Failed::new("");
	let build = failed.fixture.noxi(&[
		"build",
		"--no-link",
		"--keep-failed",
		"--file",
		failed.file.to_str().unwrap(),
	]);
	fails(build);
	// By the directory the failure message names, this time.
	let directory = failed.kept()[0].join("build");
	let again = failed.fixture.noxi(&[
		"build-replay",
		"--rerun",
		"--json",
		directory.to_str().unwrap(),
	]);
	let again = parse(&again);
	assert_eq!(again["ran"], "the derivation's builder");
	// It starts in an empty directory, without what it left the first time.
	let output = again["output"].as_str().unwrap();
	assert!(output.ends_with("\nchecking\n"), "{again}");
	assert!(!output.contains("mkdir"), "{again}");
	assert_eq!(again["exitCode"], 7);
	assert_eq!(again["failedStatus"], "failed with exit code 7", "{again}");
	// The same status does not show that the reason is the same.
	assert!(again["reproduced"].is_null(), "{again}");
}

/// What `noxi build-replay` says in JSON about `expression`, which is built
/// first and has to fail, and its exit status.
fn again(fixture: &Fixture, expression: &str, args: &[&str]) -> (Option<i32>, Value) {
	let file = fixture.path("project/again.nix");
	fs::write(&file, expression).unwrap();
	let mut line = vec!["build-replay", "--json", "--impure", "--file"];
	line.push(file.to_str().unwrap());
	line.extend(args);
	let output = fixture.noxi(&line);
	(output.status.code(), parse(&output))
}

#[test]
fn a_failure_that_does_not_come_back_is_said_not_to() {
	let fixture = Fixture::new();
	let attributes = r#"text = "from a file"; passAsFile = [ "text" ];"#;
	// Each with what the program ends with, what the command does, and whether
	// the failure was seen again.
	for (name, script, rest, more, ended, code, reproduced) in [
		(
			"directory",
			"mkdir x || exit 9; cat $textPath; exit 3",
			attributes,
			&[][..],
			3,
			3,
			Value::Null,
		),
		// The build of a derivation without its output fails.
		("nothing", "echo hi", "", &[], 0, 1, true.into()),
		(
			"half",
			"echo hi > $out",
			r#"outputs = [ "out" "dev" ];"#,
			&[],
			0,
			1,
			true.into(),
		),
		// The builder works, and what it made is refused.
		(
			"refused",
			"echo $bb > $out",
			"inherit bb; allowedReferences = [];",
			&[],
			0,
			0,
			false.into(),
		),
		// It was stopped, and is not now.
		(
			"slow",
			"sleep 3; echo hi > $out",
			"",
			&["--timeout", "1"],
			0,
			0,
			false.into(),
		),
	] {
		let expression = fixture.derivation(name, script, rest);
		let mut args = vec!["--rerun"];
		args.extend(more);
		let (status, report) = again(&fixture, &expression, &args);
		assert_eq!(
			report["ran"], "the derivation's builder",
			"{name}: {report}"
		);
		assert_eq!(report["exitCode"], ended, "{name}: {report}");
		assert_eq!(status, Some(code), "{name}: {report}");
		assert_eq!(report["reproduced"], reproduced, "{name}: {report}");
		assert_eq!(
			report["outcome"]
				.as_str()
				.unwrap()
				.contains("not reproduced"),
			reproduced == false,
			"{name}: {report}"
		);
		if name == "directory" {
			assert_eq!(report["output"], "from a file", "{report}");
		}
	}
	// A record of a version that did not note how the build ended.
	let (_, report) = again(
		&fixture,
		&fixture.derivation("nothing", "echo hi", ""),
		&["--rerun"],
	);
	assert_eq!(report["missingOutputs"], serde_json::json!(["out"]));
	for entry in fs::read_dir(fixture.path("root/nix/var/nix/noxi-replay")).unwrap() {
		let file = entry.unwrap().path().join("record.json");
		let mut json = read_json(&file);
		for field in ["ended", "expected"] {
			json.as_object_mut().unwrap().remove(field);
		}
		fs::write(&file, json.to_string()).unwrap();
	}
	let expression = fixture.derivation(
		"directory",
		"mkdir x || exit 9; cat $textPath; exit 3",
		attributes,
	);
	let (status, report) = again(&fixture, &expression, &["--rerun"]);
	assert_eq!(status, Some(3), "{report}");
	assert!(report["reproduced"].is_null(), "{report}");
	assert!(
		report["outcome"].as_str().unwrap().contains("not recorded"),
		"{report}"
	);
}

/// The parts of the `setup` of nixpkgs' stdenv that a replay deals with. In
/// place of `make` a shell runs the `Makefile`.
const SETUP: &str = r#"
original=$-
set -eu -o pipefail
if [ -n "${NIX_ATTRS_JSON_FILE:-}" ]; then
	for output in "${!outputs[@]}"; do export "$output=${outputs[$output]}"; done
fi
export PATH=$initialPath
exitHandler() {
	exitCode=$?
	set +e
	if [ $exitCode != 0 ]; then runHook failureHook; fi
	return $exitCode
}
trap exitHandler EXIT
runHook() { eval "${!1:-}"; }
dumpVars() { export >| "$NIX_BUILD_TOP/env-vars"; }
unpackPhase() { cp -r $src source; chmod -R u+w source; sourceRoot=source; }
configurePhase() { runHook preConfigure; }
target() {
	if [ -z "${foundMakefile:-}" ]; then echo "no Makefile, doing nothing"; else sh ./Makefile $1; fi
}
buildPhase() {
	runHook preBuild
	if [ -z "${makeFlags-}${makefile:-}" ] && [ ! -e Makefile ]; then
		echo "no Makefile, doing nothing"
	else
		foundMakefile=1
		sh ./Makefile all
	fi
}
checkPhase() { runHook preCheck; target check; runHook postCheck; }
installPhase() { foundMakefile=1; sh ./Makefile install; runHook postInstall; }
installCheckPhase() { target installcheck; }
runPhase() {
	local curPhase=$1
	if [ $curPhase = buildPhase ] && [ -n "${dontBuild:-}" ]; then return; fi
	if [ $curPhase = checkPhase ] && [ -z "${doCheck:-}" ]; then return; fi
	if [ $curPhase = installCheckPhase ] && [ -z "${doInstallCheck:-}" ]; then return; fi
	echo "Running phase: $curPhase"
	dumpVars
	eval "${!curPhase:-$curPhase}"
	if [ $curPhase = unpackPhase ]; then cd $sourceRoot; fi
}
definePhases() {
	if [ -z "${phases[*]:-}" ]; then
		phases="unpackPhase configurePhase buildPhase checkPhase installPhase installCheckPhase"
	fi
}
genericBuild() {
	definePhases
	for curPhase in ${phases[*]}; do runPhase "$curPhase"; done
}
[[ $original == *e* ]] || set +e
[[ $original == *u* ]] || set +u
"#;

/// One derivation of stdenv that fails, and what a replay of it does.
struct Phase {
	name: &'static str,
	/// More attributes.
	rest: &'static str,
	/// Fails in the `Makefile` with exit code 5.
	target: &'static str,
	ran: &'static str,
	code: i32,
	/// What the replay prints and what it does not.
	prints: &'static str,
	not: &'static str,
	reproduced: Value,
}

fn phases() -> Vec<Phase> {
	let phase = |name, rest, target, ran, code, prints, not| Phase {
		name,
		rest,
		target,
		ran,
		code,
		prints,
		not,
		reproduced: Value::Null,
	};
	let builder = "the derivation's builder";
	vec![
		phase(
			"build",
			"",
			"all",
			"phase buildPhase",
			5,
			"running all",
			"doing nothing",
		),
		phase(
			"check",
			"doCheck = true;",
			"check",
			"phase checkPhase",
			5,
			"running check",
			"doing nothing",
		),
		phase(
			"install",
			"",
			"install",
			"phase installPhase",
			5,
			"running install",
			"File exists",
		),
		phase(
			"installcheck",
			"doInstallCheck = true;",
			"installcheck",
			"phase installCheckPhase",
			5,
			"running installcheck",
			"doing nothing",
		),
		// This finds the Makefile, and the phase after it needs to know.
		phase(
			"dontbuild",
			"dontBuild = true; doInstallCheck = true;",
			"installcheck",
			"phase installCheckPhase",
			5,
			"running installcheck",
			"doing nothing",
		),
		// No phase found the Makefile, so the default phase did nothing.
		phase(
			"custom",
			"doCheck = true; buildPhase = \"echo built\"; preCheck = \"echo $unknown\"; postCheck = \"exit 6\";",
			"check",
			"phase checkPhase",
			6,
			"doing nothing",
			"running check",
		),
		phase(
			"structured",
			"__structuredAttrs = true; foo = [ \"a b\" \"c\" ]; buildPhase = ''echo \"<''${foo[0]}>\"; exit 8'';",
			"",
			"phase buildPhase",
			8,
			"<a b>",
			"not found",
		),
		phase(
			"structuredcheck",
			"__structuredAttrs = true; doCheck = true; failureHook = ''echo hook'';",
			"check",
			"phase checkPhase",
			5,
			"hook",
			"doing nothing",
		),
		// It cannot begin in the directory it left.
		phase(
			"configure",
			"preConfigure = \"cd ..; mkdir sub; echo configuring; exit 4\";",
			"",
			builder,
			4,
			"configuring",
			"File exists",
		),
		phase(
			"structuredconfigure",
			"__structuredAttrs = true; preConfigure = \"cd ..; mkdir sub; echo configuring; exit 4\";",
			"",
			builder,
			4,
			"configuring",
			"File exists",
		),
		Phase {
			reproduced: false.into(),
			..phase(
				"once",
				"preBuild = \"[ -e ../once ] || { touch ../once; exit 7; }\";",
				"",
				"phase buildPhase",
				0,
				"running all",
				"doing nothing",
			)
		},
		Phase {
			reproduced: false.into(),
			..phase(
				"another",
				"preBuild = \"mkdir made || exit 9; exit 7\";",
				"",
				"phase buildPhase",
				9,
				"File exists",
				"running all",
			)
		},
	]
}

/// Build and replay every one of [`phases`], where `expression` gives the
/// derivation of a name with more attributes.
fn replay_phases(fixture: &Fixture, expression: impl Fn(&str, &str) -> String + Sync) {
	let cases = std::sync::Mutex::new(phases());
	std::thread::scope(|scope| {
		for _ in 0..4 {
			scope.spawn(|| {
				loop {
					let Some(case) = cases.lock().unwrap().pop() else {
						return;
					};
					replay_phase(fixture, &case, &expression(case.name, case.rest));
				}
			});
		}
	});
}

fn replay_phase(fixture: &Fixture, case: &Phase, expression: &str) {
	let directory = fixture.path("project").join(case.name);
	let source = directory.join("src");
	fs::create_dir_all(&source).unwrap();
	let name = case.name;
	let mut makefile = String::new();
	for target in ["all", "check", "install", "installcheck"] {
		makefile += &format!(
			"{target}:\n\t@echo running {target}; {}\n",
			if target == case.target {
				"exit 5"
			} else if target == "install" {
				"mkdir -p $$out"
			} else {
				"true"
			}
		);
	}
	fs::write(source.join("Makefile"), makefile).unwrap();
	let file = directory.join("default.nix");
	fs::write(&file, expression).unwrap();
	let derivation = ok(fixture.noxi(&[
		"eval",
		"--impure",
		"--raw",
		"--file",
		file.to_str().unwrap(),
		"drvPath",
	])) + "^*";
	let again = |args: &[&str]| {
		let mut line = vec!["build-replay", "--json", derivation.as_str()];
		line.extend(args);
		let output = fixture.noxi(&line);
		(output.status.code(), parse(&output))
	};
	let (status, report) = again(&["--rerun"]);
	assert_eq!(report["ran"], case.ran, "{name}: {report}");
	// GNU make has one status for every failure below it.
	let make = !case.target.is_empty() && case.code == 5;
	assert!(
		status == Some(case.code) || make && status == Some(2),
		"{name}: {report}"
	);
	let output = report["output"].as_str().unwrap();
	assert!(output.contains(case.prints), "{name}: {report}");
	assert!(!output.contains(case.not), "{name}: {report}");
	assert_eq!(report["reproduced"], case.reproduced, "{name}: {report}");
	if case.rest.contains("__structuredAttrs") {
		// The functions and the attributes, for a command and any phase.
		let (status, report) = again(&["--command", "eval", "type -t buildPhase; echo $name"]);
		assert_eq!(status, Some(0), "{name}: {report}");
		assert!(
			report["output"]
				.as_str()
				.unwrap()
				.contains(&format!("function\n{name}")),
			"{name}: {report}"
		);
	}
	// The whole builder does what it did.
	let (_, report) = again(&["--builder"]);
	assert_eq!(report["status"], report["failedStatus"], "{name}: {report}");
	assert!(report["reproduced"].is_null(), "{name}: {report}");
	if name == "build" {
		let (status, report) = again(&["--phase", "checkPhase"]);
		assert_eq!(status, Some(1), "{report}");
		assert_eq!(report["phaseLeftOut"], true, "{report}");
		assert!(
			report["outcome"].as_str().unwrap().contains("was not run"),
			"{report}"
		);
	}
}

#[test]
fn phases_of_stdenv_run_again_as_in_the_build() {
	let fixture = Fixture::new();
	let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
		.filter_map(|directory| fs::canonicalize(directory.join("bash")).ok())
		.find(|bash| bash.starts_with("/nix/store"))
		.expect("a bash from the store on PATH");
	let package = bash.parent().unwrap().parent().unwrap();
	ok(std::process::Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(["--extra-experimental-features", "nix-command"])
		.args(["copy", "--no-check-sigs", "--to", &fixture.store()])
		.arg(package)
		.output()
		.unwrap());
	fs::write(fixture.path("project/setup"), SETUP).unwrap();
	replay_phases(&fixture, |name, rest| {
		// The target that an imitated make is given is a function here.
		format!(
			r#"let
				bb = builtins.storePath {busybox};
				bash = builtins.storePath {bash};
				stdenv = derivation {{
					name = "stdenv"; system = "x86_64-linux"; builder = "${{bb}}/bin/sh";
					args = [ "-c" "${{bb}}/bin/mkdir $out; ${{bb}}/bin/cp ${{../setup}} $out/setup" ];
				}};
				makefile = builtins.toFile "makefile.sh" ''
					recipe=$(sed -n "/^$1:/{{n;s/^\t@//;s/[$][$]/$/g;p}}" ./Makefile)
					eval "$recipe"
				'';
				src = derivation {{
					name = "src"; system = "x86_64-linux"; builder = "${{bb}}/bin/sh"; PATH = "${{bb}}/bin";
					args = [ "-c" "cp -r ${{./src}} $out; chmod u+w $out; mv $out/Makefile $out/rules; {{ sed 's#[.]/Makefile#./rules#' ${{makefile}}; }} > $out/Makefile" ];
				}};
			in derivation ({{
				name = "{name}"; system = "x86_64-linux"; builder = "${{bash}}/bin/bash";
				args = [ "-e" (builtins.toFile "source-stdenv.sh" ''
					if [ -e "$NIX_ATTRS_SH_FILE" ]; then . "$NIX_ATTRS_SH_FILE"; fi
					source "$stdenv/setup"
					source "$1"
				'') (builtins.toFile "default-builder.sh" "genericBuild") ];
				initialPath = "${{bb}}/bin"; inherit stdenv src;
			}} // {{ {rest} }})"#,
			busybox = fixture.busybox,
			bash = package.display(),
		)
	});
}

#[test]
#[ignore = "needs NOXI_NIXPKGS set to a Nixpkgs source tree whose stdenv is in the store"]
fn phases_of_the_stdenv_of_nixpkgs_run_again_as_in_the_build() {
	let fixture = Fixture::new();
	let nixpkgs = std::env::var("NOXI_NIXPKGS").expect("NOXI_NIXPKGS");
	let packages = format!(
		"(import {nixpkgs} {{ system = \"x86_64-linux\"; config = {{}}; overlays = []; }})"
	);
	let stdenv = ok(fixture.noxi(&[
		"eval",
		"--impure",
		"--raw",
		"--expr",
		&format!("builtins.unsafeDiscardStringContext {packages}.stdenv.outPath"),
	]));
	ok(std::process::Command::new(env!("CARGO_BIN_EXE_noxi"))
		.args(["--extra-experimental-features", "nix-command"])
		.args(["copy", "--no-check-sigs", "--to", &fixture.store(), &stdenv])
		.output()
		.unwrap());
	replay_phases(&fixture, |name, rest| {
		format!(
			"{packages}.stdenv.mkDerivation {{ name = \"{name}\"; src = ./src; outputs = [ \"out\" \"dev\" ]; preInstall = \"mkdir -p $dev\"; {rest} }}"
		)
	});
}

#[test]
fn a_replay_says_why_it_cannot_run() {
	let failed = Failed::new("");
	let record = |args: &[&str]| fails(failed.replay(args));
	assert!(record(&["--json"]).contains("'--json' needs"));
	assert!(record(&["--rerun", "--phase", "x"]).contains("exclude each other"));
	// The first replay builds; a shell then needs a terminal.
	assert!(record(&[]).contains("a shell needs a terminal"));

	// An input that a collection took is named.
	let json = read_json(&failed.records()[0].join("record.json"));
	let input = json["binds"]
		.as_array()
		.unwrap()
		.iter()
		.map(|bind| bind["source"].as_str().unwrap())
		.find(|source| source.ends_with("-input"))
		.unwrap()
		.to_owned();
	fs::rename(&input, failed.fixture.path("taken")).unwrap();
	let error = fails(failed.fixture.noxi(&[
		"build-replay",
		failed.kept()[0].to_str().unwrap(),
		"--rerun",
	]));
	assert!(error.contains("1 input of the sandbox"), "{error}");
	assert!(error.contains(&input), "{error}");

	let good = failed.fixture.derivation("good", "echo good > $out", "");
	let error =
		fails(
			failed
				.fixture
				.noxi(&["build-replay", "--impure", "--expr", &good, "--rerun"]),
		);
	assert!(error.contains("did not fail"), "{error}");
}

#[test]
fn a_shell_gets_the_terminal() {
	let failed = Failed::new("");
	fails(failed.fixture.noxi(&[
		"build",
		"--no-link",
		"--keep-failed",
		"--file",
		failed.file.to_str().unwrap(),
	]));
	let (mut master, mut slave) = (0, 0);
	let size = libc::winsize {
		ws_row: 33,
		ws_col: 101,
		ws_xpixel: 0,
		ws_ypixel: 0,
	};
	// SAFETY: both descriptors are written before use, and owned below.
	let (mut master, slave) = unsafe {
		assert_eq!(
			libc::openpty(
				&mut master,
				&mut slave,
				std::ptr::null_mut(),
				std::ptr::null(),
				&size
			),
			0
		);
		libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
		(File::from_raw_fd(master), File::from_raw_fd(slave))
	};
	let mut command = failed
		.fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
	command
		.arg("build-replay")
		.arg(&failed.kept()[0])
		.stdin(Stdio::from(slave.try_clone().unwrap()))
		.stdout(Stdio::from(slave.try_clone().unwrap()))
		.stderr(Stdio::from(slave));
	// SAFETY: only async-signal-safe calls between fork and exec.
	unsafe {
		command.pre_exec(|| {
			libc::setsid();
			libc::ioctl(0, libc::TIOCSCTTY, 0);
			Ok(())
		});
	}
	let mut child = command.spawn().unwrap();
	drop(command);
	let mut seen = String::new();
	let mut buffer = [0; 4096];
	let mut read_until = |wanted: &str, master: &mut File| {
		while !seen.contains(wanted) {
			let mut poll = libc::pollfd {
				fd: master.as_raw_fd(),
				events: libc::POLLIN,
				revents: 0,
			};
			// SAFETY: one valid pollfd.
			assert_eq!(unsafe { libc::poll(&mut poll, 1, 30000) }, 1, "{seen}");
			let count = master.read(&mut buffer).unwrap_or(0);
			assert!(count > 0, "the shell ended early:\n{seen}");
			seen.push_str(&String::from_utf8_lossy(&buffer[..count]));
		}
	};
	read_until("[replay]", &mut master);
	// The terminal is a controlling one of the right size, and an interrupt
	// from it stops the foreground command but not the shell.
	master
		.write_all(b"stty size < /dev/tty; cat made; sleep 1000\n")
		.unwrap();
	read_until("33 101", &mut master);
	read_until("\nmade", &mut master);
	std::thread::sleep(std::time::Duration::from_millis(300));
	master.write_all(b"\x03").unwrap();
	master
		.write_all(b"echo still $((40 + 2)); exit 5\n")
		.unwrap();
	read_until("still 42", &mut master);
	assert_eq!(child.wait().unwrap().code(), Some(5));
	ok(failed.replay(&["--command", "true"]));
}

/// The names and modes of everything below `directory`.
fn listing(directory: &Path) -> Vec<(PathBuf, u32)> {
	let mut found = Vec::new();
	let mut pending = vec![directory.to_owned()];
	while let Some(path) = pending.pop() {
		let metadata = fs::symlink_metadata(&path).unwrap();
		if metadata.is_dir() {
			pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
		}
		let name = path.strip_prefix(directory).unwrap().to_owned();
		found.push((name, metadata.permissions().mode()));
	}
	found.sort();
	found
}

#[test]
fn a_kept_directory_is_the_one_the_reference_keeps() {
	let failed = Failed::new("");
	failed.build();
	let ours = failed.kept()[0].clone();
	let reference = std::env::var_os("NOXI_REFERENCE_BIN")
		.map(PathBuf::from)
		.expect("set NOXI_REFERENCE_BIN to the pinned CppNix 2.35.2");
	fails(
		failed
			.fixture
			.command(&reference.join("nix"))
			.args(["build", "--no-link", "--keep-failed", "--file"])
			.arg(&failed.file)
			.output()
			.unwrap(),
	);
	let theirs = failed
		.kept()
		.into_iter()
		.find(|directory| *directory != ours)
		.unwrap();
	assert_eq!(listing(&ours), listing(&theirs));
	// What the failed build wrote to its outputs is only for its user.
	let outputs = failed.records()[0].join("outputs");
	let outputs = fs::metadata(outputs).unwrap().permissions().mode();
	assert_eq!(outputs & 0o777, 0o700);

	// The reference leaves no record, and what the builder wrote there is not
	// evaluated in its place.
	fs::write(theirs.join("build/flake.nix"), "{ outputs = _: { }; }").unwrap();
	for directory in [theirs.clone(), theirs.join("build")] {
		let error = failed.refused(&directory);
		assert!(error.contains("has no record of the sandbox"), "{error}");
	}
	// A record is deleted once a build fails after its directory is gone.
	fs::remove_dir_all(&ours).unwrap();
	assert_eq!(failed.records().len(), 1);
	failed.build();
	let records = failed.records();
	assert_eq!(records.len(), 1);
	let record = read_json(&records[0].join("record.json"));
	assert!(Path::new(record["directory"].as_str().unwrap()).exists());
}

#[test]
fn the_sandbox_follows_from_the_derivation_and_the_settings() {
	let failed = Failed::new("");
	failed.build();
	let kept = failed.kept()[0].clone();
	let files = failed.records()[0].clone();
	let real = read_json(&files.join("record.json"));
	let home = failed.fixture.path("home");
	fs::write(home.join("private"), "of the user\n").unwrap();
	let mut wider = real.clone();
	wider["network"] = true.into();
	wider["binds"]
		.as_array_mut()
		.unwrap()
		.push(serde_json::json!({"present": true, "source": home, "target": "/x"}));
	let look = "cat /x/private 2>&1; grep -c : /proc/net/dev; true";
	let looks = |more: &[&str]| {
		let mut args = vec!["build-replay", kept.to_str().unwrap(), "--json"];
		args.extend(more);
		args.extend(["--command", "sh", "-c", look]);
		let replay = parse(&failed.fixture.noxi(&args));
		assert_eq!(replay["exitCode"], 0, "{replay}");
		(
			replay["output"].as_str().unwrap().to_owned(),
			replay["differences"].to_string(),
		)
	};
	let unchanged = looks(&[]);
	assert!(unchanged.0.ends_with("\n1\n"), "{unchanged:?}");
	assert!(!unchanged.0.contains("of the user"), "{unchanged:?}");

	// What lies where the builder can write is no record.
	for file in ["build/noxi-replay.json", "noxi-replay.json"] {
		fs::write(kept.join(file), wider.to_string()).unwrap();
	}
	assert_eq!(looks(&[]), unchanged);
	let replay = parse(&failed.replay(&["--json", "--command", "true"]));
	assert_eq!(replay["failedAt"], real["time"], "{replay}");

	// Neither does the real record say what the sandbox gets.
	fs::write(files.join("record.json"), wider.to_string()).unwrap();
	let (output, differences) = looks(&[]);
	assert_eq!(output, unchanged.0);
	assert!(
		differences.contains("the sandbox is without the network"),
		"{differences}"
	);
	assert!(
		differences.contains("these were in the sandbox and are not") && differences.contains("/x"),
		"{differences}"
	);

	// The settings do, and the replay says that they changed.
	fs::write(files.join("record.json"), real.to_string()).unwrap();
	let path = format!("/x={}", home.display());
	let (output, differences) = looks(&["--option", "sandbox-paths", &path]);
	assert_eq!(output, "of the user\n1\n");
	assert!(
		differences.contains("these are in the sandbox and were not: /x"),
		"{differences}"
	);
	let error = fails(failed.fixture.noxi(&[
		"build-replay",
		kept.to_str().unwrap(),
		"--option",
		"sandbox-build-dir",
		"/elsewhere",
		"--rerun",
	]));
	assert!(
		error.contains("--option sandbox-build-dir /build"),
		"{error}"
	);
}

#[test]
fn a_record_that_is_not_the_one_noxi_left_is_refused() {
	let failed = Failed::new("");
	failed.build();
	let kept = failed.kept()[0].clone();
	let files = failed.records()[0].clone();
	let record = files.join("record.json");

	fs::set_permissions(&record, fs::Permissions::from_mode(0o666)).unwrap();
	let error = failed.refused(&kept);
	assert!(error.contains("others can write"), "{error}");
	fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();

	// A builder without a sandbox had all access of its user.
	let real = fs::read(&record).unwrap();
	let mut outside = read_json(&record);
	outside["sandboxed"] = false.into();
	fs::write(&record, outside.to_string()).unwrap();
	let error = failed.refused(&kept);
	assert!(error.contains("was built without a sandbox"), "{error}");
	fs::write(&record, real).unwrap();

	// The directory is known where it is now, and another one that has its
	// name is not taken for it.
	let moved = failed.fixture.path("moved");
	fs::rename(&kept, &moved).unwrap();
	fs::create_dir(&kept).unwrap();
	let replay = failed.fixture.noxi(&[
		"build-replay",
		moved.to_str().unwrap(),
		"--command",
		"cat",
		"made",
	]);
	assert_eq!(ok(replay), "made");
	let error = failed.refused(&kept);
	assert!(error.contains("has no record of the sandbox"), "{error}");

	// What versions before this one left.
	fs::rename(&record, kept.join("noxi-replay.json")).unwrap();
	fs::create_dir(kept.join("build")).unwrap();
	for directory in [kept.clone(), kept.join("build")] {
		let error = failed.refused(&directory);
		assert!(
			error.contains("the builder could have written it")
				&& error.contains("build again with '--keep-failed'"),
			"{error}"
		);
	}
	let replay = failed.replay(&["--json", "--command", "true"]);
	let shown = text(&replay.stderr);
	assert!(shown.contains("building it now"), "{shown}");
	assert!(shown.contains("earlier version"), "{shown}");
	assert_eq!(parse(&replay)["exitCode"], 0);
}

#[test]
fn a_record_that_is_not_used_is_named() {
	let failed = Failed::new("");
	failed.build();
	let kept = failed.kept()[0].clone();

	// The device number may change, and is not in the record.
	let record = read_json(&failed.records()[0].join("record.json"));
	assert_eq!(record["identity"]["device"], Value::Null, "{record}");

	fs::set_permissions(&kept, fs::Permissions::from_mode(0o775)).unwrap();
	let replay = failed.replay(&["--json", "--command", "true"]);
	let shown = text(&replay.stderr);
	assert!(shown.contains(kept.to_str().unwrap()), "{shown}");
	assert!(shown.contains("others can write"), "{shown}");
	assert!(shown.contains("can be used; building it now"), "{shown}");
	assert_eq!(parse(&replay)["exitCode"], 0);

	// Why a record could not be written.
	let directory = failed.fixture.path("root/nix/var/nix/noxi-replay");
	fs::remove_dir_all(&directory).unwrap();
	fs::create_dir(&directory).unwrap();
	fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();
	let error = fails(failed.replay(&["--command", "true"]));
	assert!(error.contains("others can write"), "{error}");
	assert!(!error.contains("a dependency failed"), "{error}");
}

#[test]
fn a_directory_that_got_the_inode_of_a_deleted_one_is_not_it() {
	let failed = Failed::new("");
	failed.build();
	let kept = failed.kept()[0].clone();
	let record = failed.records()[0].join("record.json");
	fs::remove_dir_all(&kept).unwrap();
	let flake = failed.fixture.path("flake");
	fs::create_dir(&flake).unwrap();
	let broken = failed.fixture.derivation("broken", "exit 4", "");
	fs::write(
		flake.join("flake.nix"),
		format!("{{ outputs = _: {{ packages.x86_64-linux.default = {broken}; }}; }}"),
	)
	.unwrap();
	// As the file system gives it to the next directory.
	let mut json = read_json(&record);
	json["identity"]["inode"] =
		std::os::unix::fs::MetadataExt::ino(&fs::metadata(&flake).unwrap()).into();
	fs::write(&record, json.to_string()).unwrap();
	let replay = failed.fixture.noxi(&[
		"build-replay",
		"--impure",
		flake.to_str().unwrap(),
		"--rerun",
	]);
	assert_eq!(replay.status.code(), Some(4), "{}", text(&replay.stderr));
}

#[test]
fn an_impure_variable_is_said_to_come_from_where_it_does() {
	let failed = Failed::new(
		r#"outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="; impureEnvVars = [ "SECRET" ];"#,
	);
	let run = |value: Option<&str>, args: &[&str]| {
		let mut command = failed
			.fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")));
		if let Some(value) = value {
			command.env("SECRET", value);
		}
		command
			.args(["build-replay", "--json", "--file"])
			.arg(&failed.file)
			.args(args);
		parse(&command.output().unwrap())
	};
	let look = ["--command", "sh", "-c", "echo $SECRET"];
	run(Some("first"), &look);
	for value in [None, Some("second")] {
		let replay = run(value, &look);
		assert_eq!(replay["output"], "first\n");
		let differences = replay["differences"].to_string();
		assert!(
			differences.contains("has its value from the 'env-vars' that the build left"),
			"{differences}"
		);
	}
	let replay = run(Some("second"), &["--rerun"]);
	let differences = replay["differences"].to_string();
	assert!(
		differences.contains("has its value from this environment"),
		"{differences}"
	);
}

#[test]
fn a_resolved_derivation_is_found_by_the_one_it_comes_from() {
	let fixture = Fixture::new();
	let addressed =
		"__contentAddressed = true; outputHashMode = \"recursive\"; outputHashAlgo = \"sha256\";";
	let input = fixture.derivation("input", "echo input > $out", addressed);
	let failing = fixture.derivation(
		"failing",
		"cat $input; exit 6",
		&format!("input = {input}; {addressed}"),
	);
	let replay = || {
		fixture.noxi(&[
			"build-replay",
			"--extra-experimental-features",
			"ca-derivations",
			"--impure",
			"--expr",
			&failing,
			"--rerun",
		])
	};
	let first = replay();
	assert_eq!(first.status.code(), Some(6), "{}", text(&first.stderr));
	let second = replay();
	assert_eq!(second.status.code(), Some(6), "{}", text(&second.stderr));
	let shown = text(&second.stderr);
	assert!(!shown.contains("building it now"), "{shown}");
}

#[test]
fn what_a_builder_writes_is_shown_escaped_and_copied_as_it_is() {
	let fixture = Fixture::new();
	let failing = fixture.derivation(
		"failing",
		r#"truncate -s 1G holes; echo end >> holes; echo '@nix { "action": "setPhase", "phase": "\u001b[31mred" }'; exit 5"#,
		"",
	);
	let replay = fixture.noxi(&[
		"build-replay",
		"--impure",
		"--expr",
		&failing,
		"--command",
		"sh",
		"-c",
		"tail -c 4 holes; ls -l holes | awk '{ print $5 }'; du -k holes | cut -f 1",
	]);
	let shown = text(&replay.stderr);
	assert!(shown.contains("named is \\u{1b}[31mred"), "{shown}");
	let seen = ok(replay);
	let seen: Vec<&str> = seen.lines().collect();
	assert_eq!(seen[..2], ["end", "1073741828"]);
	assert!(seen[2].parse::<u64>().unwrap() < 1024, "{seen:?}");
}

/// The directories of replays beside the kept ones.
fn copies(failed: &Failed) -> Vec<PathBuf> {
	let mut kept = failed.kept();
	kept.retain(|path| {
		path.file_name()
			.unwrap()
			.as_encoded_bytes()
			.starts_with(b"noxi-replay-")
	});
	kept
}

#[test]
fn an_interrupted_replay_leaves_nothing() {
	let failed = Failed::new("");
	failed.build();
	let kept = failed.kept()[0].clone();
	let start = |copies_then: usize| {
		let child = failed
			.fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.arg("build-replay")
			.arg(&kept)
			.args(["--command", "sh", "-c", "echo started; sleep 1000"])
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn();
		let mut child = child.unwrap();
		let mut started = [0; 7];
		child
			.stdout
			.as_mut()
			.unwrap()
			.read_exact(&mut started)
			.unwrap();
		assert_eq!(copies(&failed).len(), copies_then);
		child
	};
	let child = start(1);
	// SAFETY: a signal to a child that has not been waited for.
	unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
	let error = fails(child.wait_with_output().unwrap());
	assert!(error.contains("interrupted by the user"), "{error}");
	assert!(copies(&failed).is_empty());

	// One that is killed cannot clean up. The next does, but leaves the ones
	// that still run.
	let mut killed = start(1);
	killed.kill().unwrap();
	killed.wait().unwrap();
	let abandoned = copies(&failed);
	assert_eq!(abandoned.len(), 1);
	let mut running = start(1);
	let left = copies(&failed);
	assert!(left.len() == 1 && left != abandoned, "{left:?}");
	let report: Value = serde_json::from_str(&ok(failed.fixture.noxi(&[
		"build-replay",
		"--prune",
		"--json",
	])))
	.unwrap();
	assert_eq!(report["deletedReplays"], 0, "{report}");
	assert_eq!(copies(&failed), left);
	running.kill().unwrap();
	running.wait().unwrap();

	// With the kept directory gone, nothing uses its outputs either.
	fs::remove_dir_all(&kept).unwrap();
	let report: Value = serde_json::from_str(&ok(failed.fixture.noxi(&[
		"build-replay",
		"--prune",
		"--json",
	])))
	.unwrap();
	assert_eq!(report["deletedReplays"], 1, "{report}");
	assert_eq!(report["deletedRecords"], 1, "{report}");
	assert!(failed.records().is_empty() && copies(&failed).is_empty());
}

#[test]
fn only_what_a_replay_made_is_deleted() {
	let failed = Failed::new("");
	failed.build();
	let kept = failed.kept()[0].clone();
	let builds = failed.fixture.path("root/nix/var/nix/builds");
	let demo = |name: &str, mode: u32, lock: &[u8]| {
		let directory = builds.join(name);
		fs::create_dir(&directory).unwrap();
		fs::write(directory.join("data"), "of the user\n").unwrap();
		fs::write(directory.join("lock"), lock).unwrap();
		fs::set_permissions(&directory, fs::Permissions::from_mode(mode)).unwrap();
		directory
	};
	// A copy that a killed replay left, to have a real lock file.
	let mut killed = failed
		.fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
		.arg("build-replay")
		.arg(&kept)
		.args(["--command", "sh", "-c", "echo started; sleep 1000"])
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();
	let mut started = [0; 7];
	killed
		.stdout
		.as_mut()
		.unwrap()
		.read_exact(&mut started)
		.unwrap();
	killed.kill().unwrap();
	killed.wait().unwrap();
	let abandoned = copies(&failed);
	assert_eq!(abandoned.len(), 1);
	let real = fs::read(abandoned[0].join("lock")).unwrap();
	let foreign = [
		demo("noxi-replay-demo", 0o755, b""),
		demo("noxi-replay-abcdef", 0o700, b""),
		// A copy of one, which a user made to keep it.
		demo("noxi-replay-ghijkl", 0o700, &real),
	];
	// Neither may a directory among the records be taken for one.
	let records = failed.fixture.path("root/nix/var/nix/noxi-replay");
	let mine = records.join("mine");
	fs::create_dir(&mine).unwrap();
	fs::write(mine.join("record.json"), "{").unwrap();
	let report: Value = serde_json::from_str(&ok(failed.fixture.noxi(&[
		"build-replay",
		"--prune",
		"--json",
	])))
	.unwrap();
	assert_eq!(report["deletedReplays"], 1, "{report}");
	assert!(!abandoned[0].exists());
	ok(failed.replay(&["--command", "true"]));
	for directory in &foreign {
		assert!(directory.join("data").exists(), "{directory:?}");
	}
	assert!(mine.exists());
}

#[test]
fn a_record_stays_while_its_directory_may_come_back() {
	let failed = Failed::new("");
	failed.build();
	let builds = failed.fixture.path("root/nix/var/nix/builds");
	let away = failed.fixture.path("away");
	let prune = || -> Value {
		serde_json::from_str(&ok(failed.fixture.noxi(&[
			"build-replay",
			"--prune",
			"--json",
		])))
		.unwrap()
	};
	// As without its file system: nothing is there, or the empty directory it
	// is mounted on.
	fs::rename(&builds, &away).unwrap();
	for mounted_on in [false, true] {
		if mounted_on {
			fs::create_dir(&builds).unwrap();
		}
		let report = prune();
		assert_eq!(report["deletedRecords"], 0, "{report}");
		let undecided = report["undecided"].as_array().unwrap();
		assert_eq!(undecided.len(), 1, "{report}");
		assert!(
			undecided[0].as_str().unwrap().contains("is not known"),
			"{report}"
		);
	}
	// A build that fails meanwhile does not delete it either.
	failed.build();
	assert_eq!(failed.records().len(), 2);
	fs::remove_dir_all(&builds).unwrap();
	fs::rename(&away, &builds).unwrap();
	let kept = failed.kept()[0].clone();
	let replay = failed.fixture.noxi(&[
		"build-replay",
		kept.to_str().unwrap(),
		"--command",
		"cat",
		"made",
	]);
	assert_eq!(ok(replay), "made");
	// It is deleted once the directory is gone from where it was.
	fs::remove_dir_all(&kept).unwrap();
	assert_eq!(prune()["deletedRecords"], 1);
}

#[test]
fn a_derivation_that_never_started_has_no_unwritten_record() {
	let fixture = Fixture::new();
	let bottom = fixture.derivation("bottom", "exit 3", "");
	let top = fixture.derivation("top", "echo $bottom > $out", &format!("bottom = {bottom};"));
	// It can be read, and no record can be written there.
	let directory = fixture.path("root/nix/var/nix/noxi-replay");
	fs::create_dir_all(&directory).unwrap();
	fs::set_permissions(&directory, fs::Permissions::from_mode(0o555)).unwrap();
	let replay = |expression: &str| {
		fails(fixture.noxi(&[
			"build-replay",
			"--impure",
			"--expr",
			expression,
			"--command",
			"true",
		]))
	};
	let error = replay(&top);
	assert!(!error.contains("could not be written"), "{error}");
	let error = replay(&bottom);
	assert!(error.contains("could not be written"), "{error}");
}

#[test]
fn a_flake_below_a_directory_with_a_date_in_its_name_is_evaluated() {
	let fixture = Fixture::new();
	let top = fixture.path("nix-2024-12");
	let flake = top.join("flake");
	fs::create_dir_all(top.join("build")).unwrap();
	fs::create_dir(&flake).unwrap();
	let broken = fixture.derivation("broken", "exit 4", "");
	let write = |directory: &Path| {
		fs::write(
			directory.join("flake.nix"),
			format!("{{ outputs = _: {{ packages.x86_64-linux.default = {broken}; }}; }}"),
		)
		.unwrap();
	};
	let replay =
		|installable: &str| fixture.noxi(&["build-replay", "--impure", installable, "--rerun"]);
	write(&flake);
	let output = replay(flake.to_str().unwrap());
	assert_eq!(output.status.code(), Some(4), "{}", text(&output.stderr));

	// With nothing but `build` it is what a copy of a kept directory looks
	// like. The message says how to evaluate a flake in it all the same.
	fs::remove_dir_all(&flake).unwrap();
	let build = top.join("build");
	write(&build);
	let error = fails(replay(build.to_str().unwrap()));
	let named = format!("path:{}", build.display());
	assert!(error.contains(&named), "{error}");
	let output = replay(&named);
	assert_eq!(output.status.code(), Some(4), "{}", text(&output.stderr));
}

/// Whether a process with `argument` on its command line runs, within a few
/// seconds of it being expected to end.
fn outlives(argument: &str) -> bool {
	for _ in 0..50 {
		let runs = fs::read_dir("/proc").unwrap().flatten().any(|entry| {
			fs::read(entry.path().join("cmdline")).is_ok_and(|line| {
				line.split(|byte| *byte == 0)
					.any(|part| part == argument.as_bytes())
			})
		});
		if !runs {
			return false;
		}
		std::thread::sleep(std::time::Duration::from_millis(100));
	}
	true
}

/// Wait until the command prints a line that starts with `text`.
fn wait_for(output: &mut impl Read, text: &str) {
	let mut seen = Vec::new();
	let mut byte = [0];
	while !String::from_utf8_lossy(&seen).contains(text) {
		assert_eq!(
			output.read(&mut byte).unwrap(),
			1,
			"{}",
			String::from_utf8_lossy(&seen)
		);
		seen.push(byte[0]);
	}
}

#[test]
fn a_builder_does_not_outlive_noxi() {
	let fixture = Fixture::new();
	// On this machine, and through a build hook, which has a store of its own.
	let machine = format!("{} x86_64-linux - 1 1", fixture.path("machine").display());
	for (number, more) in [&[][..], &["--max-jobs", "0", "--builders", &machine]]
		.into_iter()
		.enumerate()
	{
		// A time nobody else sleeps for.
		let time = format!("{}.1{number}", std::process::id());
		let builder = fixture.derivation("waits", &format!("echo started; sleep {time}; true"), "");
		let mut child = fixture
			.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
			.args([
				"build",
				"--impure",
				"--no-link",
				"--print-build-logs",
				"--expr",
				&builder,
			])
			.args(more)
			.stderr(Stdio::piped())
			.spawn()
			.unwrap();
		wait_for(child.stderr.as_mut().unwrap(), "started");
		child.kill().unwrap();
		child.wait().unwrap();
		assert!(!outlives(&time), "{more:?}");
	}

	// A hook that declines a build is asked about later ones, whichever thread
	// started it.
	let machine = format!("{} no-such-system - 1 1", fixture.path("machine").display());
	let mut last = "\"\"".to_owned();
	for number in 0..4 {
		last = fixture.derivation(
			&format!("step{number}"),
			"echo $last > $out",
			&format!("last = {last};"),
		);
	}
	fixture.build(&last, &["--no-link", "--builders", &machine]);
	fs::create_dir_all(fixture.path("machine")).unwrap();
	let machine = format!("{} x86_64-linux - 1 1", fixture.path("machine").display());
	let slow = fixture.derivation("accepted", "sleep 2; echo done > $out", "");
	fixture.build(
		&slow,
		&["--no-link", "--max-jobs", "0", "--builders", &machine],
	);
}

#[test]
fn the_program_of_a_killed_replay_ends_before_its_copy_goes() {
	let failed = Failed::new("");
	failed.build();
	let time = format!("{}.9", std::process::id());
	let mut child = failed
		.fixture
		.command(Path::new(env!("CARGO_BIN_EXE_noxi")))
		.arg("build-replay")
		.arg(&failed.kept()[0])
		.args([
			"--command",
			"sh",
			"-c",
			&format!("echo started; sleep {time}; true"),
		])
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();
	wait_for(child.stdout.as_mut().unwrap(), "started");
	child.kill().unwrap();
	child.wait().unwrap();
	assert!(!outlives(&time));
	assert_eq!(copies(&failed).len(), 1);
	ok(failed.fixture.noxi(&["build-replay", "--prune"]));
	assert!(copies(&failed).is_empty());
}
