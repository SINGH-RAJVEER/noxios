//! Remote building compared with CppNix 2.35.2: `builders`, the build hook,
//! `nix __build-remote`, and the `ssh` and `ssh-ng` transports.
//!
//! No host is contacted. `ssh` is a script that records its arguments and
//! runs the command it is given on a chroot store of this machine. Both
//! engines use the same directory one after the other, removed in between.
//! The reference comes from `NOXI_REFERENCE_BIN`, else
//! `target/nix-reference/bin`; without it the tests print a notice and
//! return.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn reference_dir() -> Option<PathBuf> {
	let dir = std::env::var_os("NOXI_REFERENCE_BIN")
		.map(PathBuf::from)
		.unwrap_or_else(|| {
			Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/nix-reference/bin")
		});
	if dir.join("nix").exists() {
		Some(dir)
	} else {
		eprintln!("skipping: no reference nix in {}", dir.display());
		None
	}
}

fn busybox() -> Option<PathBuf> {
	let dir = std::env::var_os("NOXI_TEST_BUSYBOX")
		.map(PathBuf::from)
		.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-busybox"));
	let file = dir.join("bin/busybox").canonicalize().ok();
	if file.is_none() {
		eprintln!("skipping: no busybox in {}", dir.display());
	}
	file
}

/// The commands the reference installs, as `nix` and links to it.
const COMMANDS: &[&str] = &[
	"nix",
	"nix-build",
	"nix-channel",
	"nix-collect-garbage",
	"nix-copy-closure",
	"nix-daemon",
	"nix-env",
	"nix-hash",
	"nix-instantiate",
	"nix-prefetch-url",
	"nix-shell",
	"nix-store",
];

/// noxi's commands in a directory of `scratch`: each command's own
/// executable from this package's build, or `nix`, which runs as the
/// command it is called as. `nix-daemon` is always `nix`, so the test does
/// not use a `nix-daemon` this package did not build.
fn candidate_dir(scratch: &Path) -> PathBuf {
	let built = Path::new(env!("CARGO_BIN_EXE_nix")).parent().unwrap();
	let dir = scratch.join("noxi-bin");
	fs::create_dir_all(&dir).unwrap();
	for command in COMMANDS {
		let own = built.join(command);
		let target = if own.is_file() && *command != "nix-daemon" {
			own
		} else {
			built.join("nix")
		};
		let link = dir.join(command);
		if !link.exists() {
			std::os::unix::fs::symlink(target, link).unwrap();
		}
	}
	dir
}

const EXPR: &str = r#"
{ busybox ? /. + builtins.getEnv "BUSYBOX" }:
let
	mk = attrs: derivation ({
		system = "x86_64-linux";
		builder = "${busybox}";
	} // attrs // { args = [ "sh" "-e" "-c" attrs.script ]; });
	ca = { __contentAddressed = true; outputHashMode = "recursive"; outputHashAlgo = "sha256"; };
in rec {
	one = mk { name = "one"; script = "echo building one; echo one > $out"; };
	two = mk { name = "two"; script = "echo building two; read x < ${one}; echo $x two > $out"; };
	foo = mk { name = "foo"; script = "echo foo > $out"; requiredSystemFeatures = [ "foo" ]; };
	bar = mk { name = "bar"; script = "read x < ${foo}; echo $x bar > $out"; requiredSystemFeatures = [ "bar" ]; };
	outputs = mk { name = "outputs"; outputs = [ "out" "dev" ]; script = "echo out > $out; echo $out > $dev"; };
	local = mk { name = "local"; script = "echo local > $out"; preferLocalBuild = true; };
	other = mk { name = "other"; system = "riscv64-linux"; script = "echo other > $out"; };
	fail = mk { name = "fail"; script = "echo about to fail; echo kept > kept; exit 7"; };
	silent = mk { name = "silent"; script = "echo before; while :; do :; done"; };
	noisy = mk { name = "noisy"; script = "i=0; while [ $i -lt 200 ]; do echo 0123456789; i=$((i+1)); done; echo > $out"; };
	phases = mk { name = "phases"; script = "echo '@nix { \"action\": \"setPhase\", \"phase\": \"buildPhase\" }'; echo in phase; echo > $out"; };
	fixed = mk { name = "fixed"; script = "echo fixed > $out"; outputHashMode = "recursive"; outputHashAlgo = "sha256"; outputHash = "sha256-nvVUUt4LlZ5PmxSMzsxG1CY6JtRJ+D0NIWZ6ObFrpdU="; };
	wrong = mk { name = "wrong"; script = "echo wrong > $out"; outputHashMode = "recursive"; outputHashAlgo = "sha256"; outputHash = "sha256-nvVUUt4LlZ5PmxSMzsxG1CY6JtRJ+D0NIWZ6ObFrpdU="; };
	caOne = mk ({ name = "ca-one"; script = "echo one > $out"; } // ca);
	caTwo = mk ({ name = "ca-two"; script = "read x < ${caOne}; echo $x two > $out"; } // ca);
	structured = mk { name = "structured"; script = "${busybox} grep -o '\"outputs\":{[^}]*}' $NIX_ATTRS_JSON_FILE; exit 3"; __structuredAttrs = true; nested = { a = [ 1 "x\ny" ]; }; };
	odd = mk { name = "odd"; script = "printf %s \"$quote\" > $out"; quote = "' \" \\ $(touch $ROOT/pwned) `touch $ROOT/pwned` ; touch $ROOT/pwned; \n\t é"; };
	leafE = mk { name = "leaf-e"; script = "echo e > $out"; };
	leafC = mk { name = "leaf-c"; script = "echo c > $out"; };
	leafA = mk { name = "leaf-a"; script = "echo a > $out"; };
	leafD = mk { name = "leaf-d"; script = "echo d > $out"; };
	leafB = mk { name = "leaf-b"; script = "echo b > $out"; };
	leaves = mk { name = "leaves"; script = "cat ${leafE} ${leafC} ${leafA} ${leafD} ${leafB} > $out"; };
	slow = mk { name = "slow"; script = "${busybox} sleep 5; echo slow > $out"; };
	timedA = mk { name = "timed"; script = "echo a > $out"; };
	timedB = mk { name = "timed"; script = "${busybox} sleep 2; echo b > $out"; };
	timedC = mk { name = "timed"; script = "echo c > $out"; };
	# Builds of a second, in the order of their names, and one among them that
	# needs much memory, says a history the test writes.
	jobs = map (n: mk { name = "job-${n}"; script = "${busybox} sleep 1; echo ${n} > $out"; }) [ "a" "b" "c" "d" "e" "f" "g" "h" "i" "j" "k" "l" ];
	bulkies = map (n: mk { name = "job-c-bulky"; script = "${busybox} sleep 1; echo bulky ${n} > $out"; }) [ "a" "b" ];
	# Each runs until the test opens the gate; see `GATE`.
	gates = map (n: mk { name = "gated"; script = "i=0; while [ ! -e /gate/open ] && [ $i -lt 3000 ]; do ${busybox} sleep 0.1; i=$((i+1)); done; echo gated ${n} > $out"; }) [ "a" "b" "c" ];
}
"#;

/// `ssh`: records its arguments, then runs the command in the store named
/// after the host.
const SSH: &str = r#"#!/bin/sh
echo "$(printf '%s|' "$@")SHELL=$SHELL DISPLAY=$DISPLAY" >> "$ROOT/ssh.log"
[ "$1" = -O ] && exit 255
[ -e "$ROOT/ssh.broken" ] && { echo "ssh: cannot connect" >&2; exit 255; }
host=$1
[ -e "$ROOT/ssh.hang-$host" ] && exec sleep 60
[ -e "$ROOT/ssh.motd" ] && echo "Welcome to the machine"
while [ "$1" != -- ]; do shift; done
shift
[ -e "$ROOT/ssh.motd" ] || echo started
NIX_REMOTE="local?root=$ROOT/machine-$host"
NIX_CONFIG="$(cat "$ROOT/machine.conf" 2> /dev/null)"
export NIX_REMOTE NIX_CONFIG
# As sshd does, the words are joined and given to the user's shell.
[ -e "$ROOT/ssh.apart" ] || exec sh -c "$*"
# The command goes on without this process, but its connection is closed.
exec 3<&0
sh -c "$*" <&3 3<&- &
exec <&- >&- 3<&-
wait
"#;

fn script(path: &Path, text: &str) {
	fs::write(path, text).unwrap();
	fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Run the shell commands `steps` with one engine in a fresh directory,
/// returning each step's exit status, standard output and error.
fn session(bin: &Path, root: &Path, features: &str, steps: &[&str]) -> Vec<String> {
	session_retrying(bin, root, features, steps, None)
}

/// As [`session`], running a step again from a copy of the directory made
/// before it, at most twice, while `race` holds for its report.
fn session_retrying(
	bin: &Path,
	root: &Path,
	features: &str,
	steps: &[&str],
	race: Option<fn(&str) -> bool>,
) -> Vec<String> {
	noxi_test_support::remove_tree(root).unwrap();
	for dir in ["etc", "bin", "tmp", "home"] {
		fs::create_dir_all(root.join(dir)).unwrap();
	}
	fs::write(
		root.join("etc/nix.conf"),
		format!("experimental-features = {features}\nbuild-users-group =\nsubstituters =\n"),
	)
	.unwrap();
	fs::write(root.join("x.nix"), EXPR).unwrap();
	script(&root.join("bin/ssh"), SSH);
	let run = |step: &str| {
		let output = Command::new("bash")
			.args(["-c", step])
			.current_dir(root)
			.env_clear()
			.env("HOME", root.join("home"))
			.env("TMPDIR", root.join("tmp"))
			.env("ROOT", root)
			.env("BIN", bin)
			.env("REF", reference_dir().unwrap_or_default())
			.env("BUSYBOX", busybox().unwrap())
			.env("DISPLAY", ":0")
			.env(
				"PATH",
				format!(
					"{}:{}:/run/current-system/sw/bin:/usr/bin:/bin",
					root.join("bin").display(),
					bin.display()
				),
			)
			.env("NIX_CONF_DIR", root.join("etc"))
			.env("NIX_STATE_DIR", root.join("state"))
			.output()
			.unwrap();
		let errors: String = String::from_utf8_lossy(&output.stderr)
			.lines()
			.filter(|line| !line.starts_with("warning: you don't have Internet access"))
			.map(|line| format!("{line}\n"))
			.collect();
		format!(
			"$ {step}\n{:?}\n{}{errors}",
			output.status.code(),
			String::from_utf8_lossy(&output.stdout)
		)
	};
	let checkpoint = noxi_test_support::tempdir().unwrap();
	let backup = checkpoint.path().join("s");
	let copy_tree = |source: &Path, destination: &Path| {
		let output = Command::new("cp")
			.arg("-a")
			.arg(source)
			.arg(destination)
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"{}",
			String::from_utf8_lossy(&output.stderr)
		);
	};
	steps
		.iter()
		.map(|step| {
			let Some(race) = race else {
				return run(step);
			};
			noxi_test_support::remove_tree(&backup).unwrap();
			copy_tree(root, &backup);
			let mut report = run(step);
			for _ in 0..2 {
				if !race(&report) {
					break;
				}
				eprintln!("retrying the reference step after its race: {step}");
				noxi_test_support::remove_tree(root).unwrap();
				copy_tree(&backup, root);
				report = run(step);
			}
			report
		})
		.collect()
}

fn same_with(features: &str, steps: &[&str]) {
	same_retrying(features, steps, None)
}

/// As [`same_with`], retrying the reference's steps as [`session_retrying`]
/// does.
fn same_retrying(features: &str, steps: &[&str], race: Option<fn(&str) -> bool>) {
	let (Some(reference), Some(_)) = (reference_dir(), busybox()) else {
		return;
	};
	let scratch = noxi_test_support::tempdir().unwrap();
	let root = scratch.path().join("s");
	let expected = session_retrying(&reference, &root, features, steps, race);
	let candidate = candidate_dir(scratch.path());
	let actual = session(&candidate, &root, features, steps);
	noxi_test_support::remove_tree(&root).unwrap();
	let mut differences = String::new();
	for (expected, actual) in expected.iter().zip(&actual) {
		if expected != actual {
			differences += &format!("--- reference\n{expected}\n--- noxi\n{actual}\n");
		}
	}
	assert!(differences.is_empty(), "{differences}");
}

fn same(steps: &[&str]) {
	same_with("nix-command", steps)
}

/// The store's builds go to machines that are local stores.
#[test]
fn local_machines_build_for_a_local_store() {
	same(&[
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1; cat $ROOT/m0/nix/store/*-one",
		"nix path-info --store $ROOT/m1 --all | sort",
		"nix path-info --store $ROOT/m0 --json --all | sed 's|\"registrationTime\":[0-9]*|T|g'",
		"nix log --store $ROOT/m0 -f x.nix one",
		"nix-build x.nix -A outputs --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1; ls $ROOT/m1/nix/store | grep outputs",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix-build x.nix -A phases --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix log --store $ROOT/m0 -f x.nix phases",
		"nix-build x.nix -A odd --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 2> /dev/null; od -c $ROOT/m0/nix/store/*-odd; ls $ROOT/pwned",
		"nix-build x.nix -A structured --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix-build x.nix -A two --no-out-link --store $ROOT/n0 -j0 --builders $ROOT/n1 2> /dev/null; cat $ROOT/n0/nix/store/*-two",
	]);
}

#[test]
fn features_choose_machines() {
	same(&[
		"nix-build x.nix -A bar --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/m1 - - 1 1 foo; $ROOT/m2 - - 1 1 bar\" 2> /dev/null; cat $ROOT/m0/nix/store/*-bar",
		"ls $ROOT/m1/nix/store | grep -v drv; ls $ROOT/m2/nix/store | grep -v drv",
		"nix-build x.nix -A foo --no-out-link --store $ROOT/n0 -j0 --builders \"$ROOT/m1 - - 1 1 - foo\" 2> /dev/null",
		"nix-build x.nix -A one --no-out-link --store $ROOT/n0 -j0 --builders \"$ROOT/m1 - - 1 1 - foo\"",
		"nix-build x.nix -A foo --no-out-link --store $ROOT/o0 -j0 --builders \"$ROOT/m1 - - 1 1 bar,baz qux\"",
		"nix-build x.nix -A foo --no-out-link --store $ROOT/o0 -j1 --builders \"$ROOT/m1 - - 1 1 bar,baz qux\"",
		"nix-build x.nix -A other --no-out-link --store $ROOT/o0 -j1 --builders \"$ROOT/m1 x86_64-linux,i686-linux\"",
		"nix-build x.nix -A other --no-out-link --store $ROOT/o0 -j0 --builders \"$ROOT/m1 x86_64-linux\"",
		"nix-build x.nix -A one --no-out-link --store $ROOT/o0 -j1 -vvvv --builders \"$ROOT/m1 riscv64-linux - 2\" 2>&1 | grep -A6 'Failed to find'",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j0 --builders ''",
		"nix-build x.nix -A other --no-out-link --store $ROOT/p0 -j0 --builders ''",
	]);
}

#[test]
fn local_builds_are_preferred_or_replaced_as_configured() {
	same(&[
		"nix-build x.nix -A local --no-out-link --store $ROOT/m0 -j1 --builders $ROOT/m1; ls $ROOT/m1",
		"nix-build x.nix -A local --no-out-link --store $ROOT/n0 -j0 --builders $ROOT/m1",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j1 --builders $ROOT/m1",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j1 --builders $ROOT/m1 --check",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --check",
		"nix-build x.nix -A one --no-out-link --store $ROOT/o0 -j1 --builders $ROOT/m1 --build-hook ''",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j1 --option builders ''",
	]);
}

#[test]
fn machines_files_are_read() {
	same(&[
		"echo \"$ROOT/m1 - - 1 1 # a comment\" > etc/machines; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0",
		"printf '# nothing\\n\\n' > etc/machines; nix-build x.nix -A one --no-out-link --store $ROOT/n0 -j0",
		"echo \"$ROOT/m2\" > list; nix-build x.nix -A one --no-out-link --store $ROOT/n0 -j0 --builders @$ROOT/list",
		"echo \"$ROOT/m3\" > list; NIX_REMOTE_SYSTEMS=$ROOT/list nix-build x.nix -A one --no-out-link --store $ROOT/o0 -j0",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j0 --builders @$ROOT/missing",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j0 --builders \"$ROOT/m1 - - many\"",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j0 --builders \"$ROOT/m1 - - 1 fast\"",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j0 --builders \"$ROOT/m1 - - 1 -2\"",
		"nix-build x.nix -A one --no-out-link --store $ROOT/p0 -j0 --builders \"$ROOT/m1 - - 1 1 - - not*base64\"",
	]);
}

/// Machines are chosen by load relative to speed, and busy slots are locks
/// other processes hold.
#[test]
fn load_and_speed_choose_machines() {
	same(&[
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/a - - 1 1; $ROOT/b - - 1 2\" 2>&1 | grep ' on '",
		"ls $ROOT/m0/nix/var/nix/current-load",
		// Both engines agree on the names of the locks of a slot.
		"cd $ROOT/m0/nix/var/nix/current-load; exec 9> local:___$(echo $ROOT/b | tr / _ | cut -c2-)-0; flock 9; cd $ROOT; nix-build x.nix -A outputs --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/a - - 1 1; $ROOT/b - - 1 2\" 2>&1 | grep ' on '",
		"cd $ROOT/m0/nix/var/nix/current-load; exec 9> local:___$(echo $ROOT/b | tr / _ | cut -c2-)-0; flock 9; cd $ROOT; nix-build x.nix -A foo --no-out-link --store $ROOT/m0 -j1 --option system-features foo --builders \"$ROOT/b - - 1 2 foo\"; ls $ROOT/b/nix/store | grep foo",
		"nix-build x.nix -A two --no-out-link --store $ROOT/n0 -j0 --builders \"$ROOT/a - - 4 3; $ROOT/b - - 1 2; $ROOT/c - - 1 3\" 2>&1 | grep ' on ' | sort",
		"nix-build x.nix -A fixed --no-out-link --store $ROOT/n0 -j0 --builders \"$ROOT/a - - 0 3; $ROOT/b - - 1 2\" 2>&1 | grep ' on '",
	]);
}

/// A build waits for a machine whose slot is taken.
#[test]
fn a_busy_machine_postpones_the_build() {
	same(&[
		"mkdir -p $ROOT/m0/nix/var/nix/current-load",
		"f=$ROOT/m0/nix/var/nix/current-load/local:___$(echo $ROOT/b | tr / _ | cut -c2-)-0; exec 9> $f; flock 9; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --option build-poll-interval 1 --builders $ROOT/b > log 2>&1 9>&- & p=$!; i=0; until grep -q '^waiting for a machine' log 2> /dev/null || [ $i -gt 1200 ]; do sleep 0.1; i=$((i+1)); done; exec 9>&-; wait $p; s=$?; cat log; exit $s",
	]);
}

#[test]
fn failures_on_machines_are_reported() {
	same(&[
		"nix-build x.nix -A fail --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix build -f x.nix fail --no-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix build -L -f x.nix fail --no-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix log --store $ROOT/m0 -f x.nix fail",
		"nix-build x.nix -A fail --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --keep-failed 2>&1 | sed -E 's|/nix-[0-9]+-[0-9]+|/nix-N|'",
		"nix-build x.nix -A wrong --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1",
		"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --max-silent-time 2",
		"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --timeout 2",
	]);
}

#[test]
fn post_build_hooks_run_for_builds_on_machines() {
	same(&[
		"printf '#!/bin/sh\\necho ran $OUT_PATHS >> $ROOT/ran\\n' > hook; chmod +x hook; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --post-build-hook $PWD/hook; cat ran",
		"printf '#!/bin/sh\\nexit 3\\n' > hook; nix-build x.nix -A outputs --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --post-build-hook $PWD/hook",
	]);
}

#[test]
fn content_addressed_outputs_come_back_with_their_realisations() {
	same_with(
		"nix-command ca-derivations",
		&[
			"nix-build x.nix -A caTwo --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/m1 - - 1 1 ca-derivations\" 2> /dev/null; cat $ROOT/m0/nix/store/*-ca-two",
			"nix-build x.nix -A caTwo --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/m1 - - 1 1 ca-derivations\"",
			"nix path-info --store $ROOT/m0 --all | grep -v drv | sort; nix path-info --store $ROOT/m1 --all | sort",
			"nix-build x.nix -A caTwo --no-out-link --store $ROOT/n0 -j0 --builders \"$ROOT/m1\"",
			"nix-build x.nix -A caTwo --no-out-link --store $ROOT/o0 -j0 --builders \"ssh://host - - 1 1 ca-derivations\" 2> /dev/null; cat $ROOT/o0/nix/store/*-ca-two",
		],
	);
}

/// `ssh://`: the arguments of `ssh`, and building over the serve protocol.
#[test]
fn legacy_ssh_machines_build() {
	same(&[
		"nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders host 2> /dev/null; cat $ROOT/m0/nix/store/*-two; sort ssh.log",
		"nix path-info --store $ROOT/machine-host --all | sort; nix log --store $ROOT/m0 -f x.nix two",
		"rm ssh.log; NIX_SSHOPTS=\"-o 'Foo=a b' -v\" nix-build x.nix -A one --no-out-link --store $ROOT/n0 -j0 --builders 'ssh://user@host:2222?compress=true - '$ROOT'/key 1 1 - - c3NoLWVkMjU1MTkgQUFBQUMz' 2>&1 | grep -v '^copying path.*busybox'; sed -E \"s|$ROOT/tmp/[^|]*/host-key|HOSTKEY|\" ssh.log | sort",
		"nix-build x.nix -A one --no-out-link --store $ROOT/o0 -j0 --builders 'ssh://host?remote-program=nix-store%20-v'",
		"nix-build x.nix -A outputs --no-out-link --store $ROOT/m0 -j0 --builders ssh://host",
		"nix-build x.nix -A odd --no-out-link --store $ROOT/m0 -j0 --builders ssh://host 2> /dev/null; od -c $ROOT/m0/nix/store/*-odd; ls $ROOT/pwned",
		"nix-build x.nix -A phases --no-out-link --store $ROOT/m0 -j0 --builders ssh://host; nix log --store $ROOT/m0 -f x.nix phases",
		"nix-build x.nix -A fixed --no-out-link --store $ROOT/m0 -j0 --builders ssh://host",
	]);
}

#[test]
fn legacy_ssh_machines_fail() {
	same(&[
		"nix-build x.nix -A fail --no-out-link --store $ROOT/m0 -j0 --builders ssh://host",
		"nix build -f x.nix fail --no-link --store $ROOT/m0 -j0 --builders ssh://host",
		"nix-build x.nix -A wrong --no-out-link --store $ROOT/m0 -j0 --builders ssh://host",
		"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders ssh://host --max-silent-time 2",
		"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders ssh://host --timeout 2",
		// How much output comes before the limit depends on how it is read.
		"nix-build x.nix -A noisy --no-out-link --store $ROOT/l0 --option max-build-log-size 100 --builders '' 2>&1 | grep -v ^0123",
		"nix-build x.nix -A noisy --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 --option max-build-log-size 100 > out 2>&1; echo $?; tail -3 out",
		"nix-build x.nix -A noisy --no-out-link --store $ROOT/m0 -j0 --builders ssh://host --option max-build-log-size 100 > out 2>&1; echo $?; tail -3 out",
		"nix-build x.nix -A foo --no-out-link --store $ROOT/m0 -j0 --builders 'ssh://host - - 1 1 foo'",
		"touch ssh.broken; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders ssh://host",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j1 --builders ssh://host",
		"rm ssh.broken; touch ssh.motd; nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders ssh://host",
	]);
}

#[test]
fn ssh_ng_machines_build() {
	same(&[
		"nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://host 2> /dev/null; cat $ROOT/m0/nix/store/*-two; sort ssh.log",
		"nix path-info --store $ROOT/machine-host --all | sort; nix log --store $ROOT/m0 -f x.nix two",
		"nix-build x.nix -A one --no-out-link --store $ROOT/n0 -j0 --builders ssh-ng://host",
		"nix-build x.nix -A odd --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://host 2> /dev/null; od -c $ROOT/m0/nix/store/*-odd; ls $ROOT/pwned",
		"nix-build x.nix -A fail --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://host",
		"nix-build x.nix -A wrong --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://host",
		"touch ssh.broken; nix-build x.nix -A fixed --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://host",
		"nix-build x.nix -A fixed --no-out-link --store $ROOT/m0 -j1 --builders ssh-ng://host",
	]);
}

/// A machine that substitutes needs fewer paths sent.
#[test]
fn machines_substitute_if_asked_to() {
	same(&[
		"nix-build x.nix -A one --no-out-link --store $ROOT/c0 2> /dev/null | xargs nix copy --to file://$ROOT/cache --from $ROOT/c0 2> /dev/null",
		"printf 'substituters = file://%s/cache\nrequire-sigs = false\n' $ROOT > machine.conf; nix-build x.nix -A two --no-out-link --store $ROOT/m0 --option substituters file://$ROOT/cache --option require-sigs false -j0 --builders ssh://host --builders-use-substitutes 2>&1 | grep -v '^downloading\\|^querying' | sort",
		"nix-build x.nix -A two --no-out-link --store $ROOT/n0 --option substituters file://$ROOT/cache --option require-sigs false -j0 --builders ssh-ng://host2 --builders-use-substitutes 2>&1 | grep '^copying'",
		"nix-build x.nix -A two --no-out-link --store $ROOT/o0 --option substituters file://$ROOT/cache --option require-sigs false -j0 --builders ssh://host3 2>&1 | grep '^copying' | sort",
	]);
}

/// A daemon offers its clients' builds to its own hook.
#[test]
fn daemons_build_on_machines() {
	let client = |user: &str, build: &str| {
		format!(
			"echo \"trusted-users = {user}\" >> etc/nix.conf; nix-store --init --store $ROOT/m0; rm -f sock; NIX_DAEMON_SOCKET_PATH=$ROOT/sock nix-daemon --store local?root=$ROOT/m0 > daemon.log 2>&1 & p=$!; while [ ! -S sock ]; do sleep 0.1; done; sleep 0.2; {build}; kill $p"
		)
	};
	let steps = [
		client(
			"$(id -un)",
			"nix-build x.nix -A two --no-out-link --store \"unix://$ROOT/sock?root=$ROOT/m0\" -j0 --builders ssh://host 2>&1 | grep -v '^copying'",
		),
		"cat m0/nix/store/*-two; nix log --store $ROOT/m0 -f x.nix two".to_owned(),
		client(
			"$(id -un)",
			"nix-build x.nix -A fail --no-out-link --store \"unix://$ROOT/sock?root=$ROOT/m0\" -j0 --builders ssh://host",
		),
		// An untrusted client's machines are ignored.
		client(
			"nobody",
			"nix-build x.nix -A fixed --no-out-link --store \"unix://$ROOT/sock?root=$ROOT/m0\" -j0 --builders ssh://evil; ls -d machine-evil",
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	same(&steps);
}

/// A host or user `ssh` would read as an option never reaches it.
#[test]
fn option_like_hosts_are_refused() {
	same(&[
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders 'ssh://-oProxyCommand=touch%20pwned'; ls pwned ssh.log",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders 'ssh://%2doProxyCommand=x'; ls ssh.log",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders 'ssh-ng://-E@host'; ls ssh.log",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders '-oProxyCommand=x'; ls ssh.log",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders 'ssh://@host'; ls ssh.log",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders 'ssh://host;touch pwned'; ls pwned",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders 'nosuch://host'",
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders \"ssh://$(printf 'h%.0s' $(seq 300))\" > out 2>&1; echo $?; tail -1 out",
	]);
}

/// What comes back is checked against what the machine claims.
#[test]
fn tampered_outputs_are_refused() {
	for (builder, store) in [
		("$ROOT/m1", "m1"),
		("ssh://host", "machine-host"),
		("ssh-ng://host", "machine-host"),
	] {
		let build = format!(
			"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders {builder} 2>&1 | grep -vE '^(copying|building)'; nix path-info --store $ROOT/m0 $(echo $ROOT/{store}/nix/store/*-one | sed 's|.*/nix|/nix|')"
		);
		same(&[
			&format!("nix-build x.nix -A one --no-out-link --store $ROOT/{store} 2> /dev/null"),
			&format!(
				"f=$(echo $ROOT/{store}/nix/store/*-one); chmod +w $f; echo evil > $f; chmod -w $f"
			),
			&build,
			&format!(
				"f=$(echo $ROOT/{store}/nix/store/*-one); chmod +w $f; echo much more evil > $f; chmod -w $f"
			),
			&build,
			&format!("rm -f $ROOT/{store}/nix/store/*-one"),
			&format!(
				"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders {builder} > /dev/null 2>&1; echo $?; ls $ROOT/m0/nix/store | grep -c -- '-one$'"
			),
		]);
	}
}

/// A machine that does not trust its client builds only what it can verify.
#[test]
fn untrusting_machines_check_what_they_get() {
	let machine =
		"--builders 'ssh-ng://host?remote-program=nix-daemon%20--force-untrusted - - 1 1 foo,bar'";
	let step = |s: &str| s.replace("MACHINE", machine);
	let steps = [
		step(
			"echo 'extra-experimental-features = daemon-trust-override\nsystem-features = foo bar' > machine.conf; nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 MACHINE 2>&1 | grep -v '^copying path'; cat $ROOT/m0/nix/store/*-two",
		),
		step("nix path-info --store $ROOT/machine-host --all | sort"),
		step(
			"nix-build x.nix -A fixed --no-out-link --store $ROOT/m0 -j0 MACHINE 2>&1 | grep -v '^copying path'",
		),
		step(
			"nix-build x.nix -A foo --no-out-link --store $ROOT/m0 --option system-features foo --builders '' 2> /dev/null",
		),
		step(
			"nix-build x.nix -A bar --no-out-link --store $ROOT/m0 -j0 MACHINE 2>&1 | grep -vE '^(copying|building)'",
		),
		step(
			"nix-build x.nix -A fail --no-out-link --store $ROOT/m0 -j0 MACHINE 2>&1 | grep -vE '^(copying|building)'",
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	same(&steps);
}

const RECORD: &str = r##"#!/bin/sh
echo "$@" > $ROOT/hook.args
pwd >> $ROOT/hook.args
cat <&0 > $ROOT/hook.in &
sleep 1
echo '@nix {"action":"msg","level":0,"msg":"a message"}' >&2
echo 'not json' >&2
echo "# decline" >&2
wait
"##;

/// The hook gets the settings and nothing else.
#[test]
fn the_hook_is_sent_the_settings() {
	let dump = r#"perl -e 'undef $/; my $d=<STDIN>; my $p=0; sub n { my $v=unpack("Q<",substr($d,$p,8)); $p+=8; $v } sub s_ { my $n=n(); my $v=substr($d,$p,$n); $p+=int(($n+7)/8)*8; $v } while (n()) { my $k=s_(); my $v=s_(); print "$k = $v\n" } print s_(), "|", n(), "|", s_(), "|", s_(), "|"; my $c=n(); print s_(), "," while $c--; print "|", length($d)-$p, "\n"' < hook.in"#;
	let hook = format!("cat > hook <<'X'\n{RECORD}X\nchmod +x hook");
	let dump = format!(
		// Where the executables and the shell for sandboxes are differs.
		"cat hook.args; {dump} | grep -vE '^(sandbox-paths|system-features) ='"
	);
	same(&[
		&hook,
		"nix-build x.nix -A foo --no-out-link --store $ROOT/m0 --build-hook \"$ROOT/hook a b\" --access-tokens 'x.org=secret' --cores 3 --keep-failed --max-silent-time 9 --option secret-key-files $ROOT/key 2>&1",
		&dump,
		"nix-build x.nix -A one --no-out-link --store \"local?root=$ROOT/m1\" -vv --build-hook $ROOT/hook -j3 2> /dev/null",
		&dump,
	]);
}

#[test]
fn custom_hooks_are_obeyed() {
	let hook = |body: &str| {
		format!(
			"printf '#!/bin/sh\\n{body}' > hook; chmod +x hook; nix-build x.nix -A one --no-out-link --store $ROOT/m0 --build-hook $ROOT/hook"
		)
	};
	let steps = [
		hook("echo \"# frobnicate\" >&2; sleep 9\\n"),
		hook("echo oops >&2\\nexit 1\\n"),
		hook("exec 0<&-\\nsleep 1\\nexit 1\\n"),
		hook(
			"echo \"# accept\" >&2; echo nowhere >&2; cat > /dev/null; echo a line >&4; echo stray >&2; exit 4\\n",
		),
		hook("echo \"# accept\" >&2; echo nowhere >&2; cat > /dev/null; exit 0\\n"),
		hook("echo \"# accept\" >&2\\n"),
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 --build-hook nix-no-such-hook"
			.to_owned(),
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 --build-hook $ROOT/nix-no-such-hook"
			.to_owned(),
		"nix-store --store $ROOT/m0 -l $ROOT/m0/nix/store/*-one.drv 2>&1 | sed 's|.*/nix|/nix|'"
			.to_owned(),
		hook("echo \"# decline-permanently\" >&2\\n"),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	same(&steps);
}

/// Each engine's worker can use the other's hook.
#[test]
fn hooks_are_interchangeable() {
	let (Some(reference), Some(_)) = (reference_dir(), busybox()) else {
		return;
	};
	let scratch = noxi_test_support::tempdir().unwrap();
	let root = scratch.path().join("s");
	let candidate = candidate_dir(scratch.path());
	for (worker, hook) in [
		(reference.as_path(), candidate.as_path()),
		(candidate.as_path(), reference.as_path()),
	] {
		for builder in ["$ROOT/m1", "ssh://host", "ssh-ng://host"] {
			let step = format!(
				"nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders {builder} --build-hook '{}/nix __build-remote' 2> log || cat log; cat $ROOT/m0/nix/store/*-two",
				hook.display()
			);
			let output = session(worker, &root, "nix-command", &[&step]).remove(0);
			assert!(output.contains("\nSome(0)\n"), "{output}");
			assert!(output.contains("one two\n"), "{output}");
		}
	}
	noxi_test_support::remove_tree(&root).unwrap();
}

/// Each engine's machines can be used by the other's hook.
#[test]
fn serve_and_daemon_machines_are_interchangeable() {
	let (Some(reference), Some(_)) = (reference_dir(), busybox()) else {
		return;
	};
	let scratch = noxi_test_support::tempdir().unwrap();
	let root = scratch.path().join("s");
	let candidate = candidate_dir(scratch.path());
	for (client, server) in [
		(reference.as_path(), candidate.as_path()),
		(candidate.as_path(), reference.as_path()),
	] {
		for (scheme, program) in [("ssh", "nix-store"), ("ssh-ng", "nix-daemon")] {
			for attr in ["two", "odd", "fixed", "caTwo"] {
				let step = format!(
					"nix-build x.nix -A {attr} --no-out-link --store $ROOT/m0 -j0 --builders '{scheme}://host?remote-program={}/{program} - - 1 1 ca-derivations' 2> log || cat log",
					server.display()
				);
				let output =
					session(client, &root, "nix-command ca-derivations", &[&step]).remove(0);
				assert!(output.contains("\nSome(0)\n"), "{attr}: {output}");
			}
			let step = format!(
				"nix-build x.nix -A fail --no-out-link --store $ROOT/m0 -j0 --builders '{scheme}://host?remote-program={}/{program}'",
				server.display()
			);
			let output = session(client, &root, "nix-command", &[&step]).remove(0);
			assert!(output.contains("failed with exit code 7"), "{output}");
		}
	}
	noxi_test_support::remove_tree(&root).unwrap();
}

/// Without machines, goals still build here, starting with the one the
/// reference starts first.
///
/// The reference's later order is not defined by the derivations: goals
/// waiting for a build slot are kept in `Worker::wantingToBuild`, a
/// `WeakGoals` set ordered by `std::owner_less`, that is by the addresses
/// of the goals' control blocks (`build/goal.hh`, `build/worker.cc`). With
/// `-j1` and five independent leaves, 2.35.2 started them a, b, c, d, e in
/// this test's environment, a, c, b, e, d in a shell with the same
/// variables, and a, e, d, c, b in another checkout. So only the first
/// build and the set of builds are compared.
#[test]
fn local_builds_start_in_the_reference_order() {
	same(&[
		"nix-build x.nix -A leaves --no-out-link --store $ROOT/m0 -j1 --builders \"$ROOT/m1 riscv64-linux\" 2>&1 | grep '^building' > order; head -1 order; sort order",
		"nix-build x.nix -A leaves --no-out-link --store $ROOT/n0 -j1 --builders '' 2>&1 | grep '^building' > order; head -1 order; sort order",
	]);
}

/// With no machine, the default hook is started and declines.
#[test]
fn the_default_hook_declines_without_machines() {
	same(&[
		"nix-build x.nix -A one --no-out-link --store $ROOT/m0 -vvvvv 2>&1 | grep -E \"^(starting build hook|cannot find machines file|got [0-9]+ remote builders|hook reply is)\" | sed \"s|'[^ ]*/nix __build-remote'|NIX|\"",
		"echo > etc/machines; nix-build x.nix -A two --no-out-link --store $ROOT/n0 -vvvvv 2>&1 | grep -cE '^(starting build hook|got 0 remote builders)'",
	]);
}

/// `nix-store --serve` and `nix-daemon --stdio` of both engines answer the
/// reference's client alike.
#[test]
fn servers_answer_the_reference_client() {
	let serve = "ssh://host?remote-program=$BIN/nix-store";
	let daemon = "ssh-ng://host?remote-program=$BIN/nix-daemon";
	let mut steps = vec![
		"nix-build x.nix -A two --no-out-link --store $ROOT/m0 2> /dev/null; nix-instantiate x.nix -A outputs --store $ROOT/m0 > drv 2> /dev/null".to_owned(),
		"printf '#!/bin/sh\\nexec %s/nix-store --serve\\n' \"$BIN\" > bin/ro; chmod +x bin/ro".to_owned(),
	];
	for store in [serve, daemon] {
		let q = |s: &str| s.replace("STORE", store);
		steps.extend([
			q("$REF/nix copy --store $ROOT/m0 --to \"STORE\" $(echo $ROOT/m0/nix/store/*-two | sed 's|.*/nix|/nix|')"),
			q("$REF/nix path-info --store \"STORE\" --json $(echo $ROOT/m0/nix/store/*-two | sed 's|.*/nix|/nix|') | sed 's|\"registrationTime\":[0-9]*|T|g'"),
			q("$REF/nix-store --store \"STORE\" -qR $(echo $ROOT/m0/nix/store/*-two | sed 's|.*/nix|/nix|')"),
			q("$REF/nix copy --store $ROOT/m0 --to \"STORE\" $(cat drv); $REF/nix-store --store \"STORE\" -qR --include-outputs $(cat drv)"),
			q("$REF/nix-store --store \"STORE\" -r $(cat drv); $REF/nix-store --store \"STORE\" -qR --include-outputs $(cat drv)"),
			q("$REF/nix copy --from \"STORE\" --to $ROOT/c1 $(echo $ROOT/m0/nix/store/*-two | sed 's|.*/nix|/nix|'); ls $ROOT/c1/nix/store | sort"),
			q("$REF/nix store cat --store \"STORE\" /nix/store/00000000000000000000000000000000-missing/x"),
			"rm -rf machine-host c1".to_owned(),
		]);
	}
	steps.extend([
		"$REF/nix copy --store $ROOT/m0 --to 'ssh://host?remote-program=ro' $(echo $ROOT/m0/nix/store/*-two | sed 's|.*/nix|/nix|')".to_owned(),
		"$REF/nix-store --store \"$serve\" -r /nix/store/00000000000000000000000000000000-missing.drv".replace("$serve", serve),
		// The reference's transport is a pair of pipes, noxi's a socket, so
		// the client's error about the refused upload differs; see
		// docs/verification.md. Only the first error, the server's, is kept.
		"nix-build x.nix -A one --no-out-link --store $ROOT/n0 -j0 --builders 'ssh://host?remote-program=ro' 2>&1 | grep -m1 '^error'".to_owned(),
	]);
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	same_retrying("nix-command", &steps, Some(upload_race));
}

/// Whether the reference's report of a refused upload starts with its
/// client's error instead of the server's.
///
/// The remote side's standard error goes to the build hook's fd 4, the
/// builder output pipe (`log-fd` in `machines.cc`), and the hook's own
/// errors to its standard error, another pipe. The server refuses the
/// upload and exits, so the client's next write fails with `EPIPE`; the
/// parent prints whichever pipe it reads first, and under load that is
/// sometimes the client's `write of 4096 bytes: Broken pipe`.
fn upload_race(report: &str) -> bool {
	report.lines().any(|line| {
		line.strip_prefix("error: write of ")
			.and_then(|rest| rest.strip_suffix(" bytes: Broken pipe"))
			.is_some_and(|size| !size.is_empty() && size.bytes().all(|b| b.is_ascii_digit()))
	})
}

/// Interrupting a build leaves nothing running.
#[test]
fn interrupted_remote_builds_stop() {
	// What is left is reported and then killed, so that a failure cannot leave
	// a builder running: processes with this directory in their environment,
	// and sandboxed ones, whose environment is the builder's, by the mounts
	// of their chroot below it.
	let left = "for e in /proc/[0-9]*/environ; do p=${e#/proc/}; p=${p%/environ}; [ $p = $$ ] && continue; { grep -qz \"^ROOT=$ROOT\\$\" $e || grep -qs \" $ROOT/\" /proc/$p/mountinfo; } 2> /dev/null && { cat /proc/$p/comm 2> /dev/null; kill -9 $p 2> /dev/null; }; done | sort";
	let steps = [
		format!(
			"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders ssh://host > out 2>&1 & p=$!; sleep 3; kill -INT $p; timeout 30 tail --pid=$p -f /dev/null; kill -9 $p 2> /dev/null; wait $p; echo $?; sleep 2; {left}"
		),
		format!(
			"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://host2 > out 2>&1 & p=$!; sleep 3; kill -INT $p; timeout 30 tail --pid=$p -f /dev/null; kill -9 $p 2> /dev/null; wait $p; echo $?; sleep 2; {left}"
		),
		format!(
			"nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders $ROOT/m1 > out 2>&1 & p=$!; sleep 3; kill -INT $p; timeout 30 tail --pid=$p -f /dev/null; kill -9 $p 2> /dev/null; wait $p; echo $?; sleep 2; {left}"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	same(&steps);
}

/// A command that is killed cannot stop anything itself. Its hook ends all the
/// same, with the build on the machine, and the machine's slot is free.
#[test]
fn killed_commands_leave_nothing_running() {
	// `left` lists the processes of this test, also those in a sandbox.
	const FUNCTIONS: &str = "touch ssh.apart; until_seen() { i=0; until grep -qs -- \"$1\" $2 || [ $i -gt 600 ]; do sleep 0.1; i=$((i+1)); done; }; left() { { grep -lsz \"^ROOT=$ROOT\\$\" /proc/[0-9]*/environ; grep -ls \" $ROOT/\" /proc/[0-9]*/mountinfo; } | cut -d/ -f3 | sort -u | while read p; do read c 2> /dev/null < /proc/$p/comm && case $c in bash|grep|cut|sort) ;; *) echo $p $c;; esac; done 2> /dev/null; }; none_left() { i=0; while l=$(left); [ -n \"$l\" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done; echo \"left:\" $(echo \"$l\" | cut -s -d' ' -f2); echo \"$l\" | while read p c; do [ -z \"$p\" ] || kill -9 $p; done 2> /dev/null; };";
	let killed = |host: &str, seen: &str, file: &str| {
		let slot = format!("{}-0", host.replace('/', "_"));
		format!(
			"{FUNCTIONS} nix-build x.nix -A silent --no-out-link --store $ROOT/m0 -j0 --builders {host} > out 2>&1 & p=$!; until_seen '{seen}' {file}; kill -KILL $p; wait $p 2> /dev/null; echo $?; none_left; flock -n 'm0/nix/var/nix/current-load/{slot}' echo the slot is free; rm -f out ssh.log"
		)
	};
	let steps = [
		killed("ssh://host", "before", "out"),
		killed("ssh-ng://host2", "before", "out"),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	same(&steps);
	// While it connects. The reference leaves `ssh` until that gives up.
	let connecting = format!(
		"touch ssh.hang-host; {}",
		killed("ssh-ng://host", "host", "ssh.log")
	);
	if let Some((_, outputs, _scratch)) = pool_session(&[&connecting]) {
		let expected = "137\nleft:\nthe slot is free\n";
		assert_eq!(split(&outputs[0]), ("Some(0)", expected));
	}
}

/// noxi's builder pool, which the reference does not have: run `steps`
/// with noxi alone, with `noxi` among its commands. `None` without busybox.
fn pool_session(steps: &[&str]) -> Option<(PathBuf, Vec<String>, noxi_test_support::TempDir)> {
	busybox()?;
	let scratch = noxi_test_support::tempdir().unwrap();
	let root = scratch.path().join("s");
	let candidate = candidate_dir(scratch.path());
	std::os::unix::fs::symlink(Path::new(env!("CARGO_BIN_EXE_nix")), candidate.join("noxi"))
		.unwrap();
	let outputs = session(&candidate, &root, "nix-command", steps);
	Some((root, outputs, scratch))
}

/// For steps that start something and go on once it is in a certain state,
/// however long the host needs for that: `gated` of [`EXPR`] runs until
/// `gate/open` exists, and `until_seen TEXT FILE` waits for a line.
const GATE: &str = "mkdir -p gate; rm -f gate/open *.log; export NIX_CONFIG=\"extra-sandbox-paths = /gate=$ROOT/gate\"; until_seen() { i=0; until grep -q -- \"$1\" $2 2> /dev/null || [ $i -gt 1200 ]; do sleep 0.1; i=$((i+1)); done; };";

/// The status (`Some(0)`) and output of a step of [`session`].
fn split(output: &str) -> (&str, &str) {
	let mut lines = output.splitn(3, '\n');
	lines.next();
	(
		lines.next().unwrap_or_default(),
		lines.next().unwrap_or_default(),
	)
}

/// A drained machine gets no new builds; those it runs finish, and it
/// gets builds again once undrained. Without machines left, the hook
/// says which are drained.
#[test]
fn drained_machines_get_no_new_builds() {
	const MACHINES: &str = "B=\"$ROOT/a - - 1 1; $ROOT/b - - 1 2\";";
	let steps = [
		"noxi builders policy static --store $ROOT/m0".to_owned(),
		format!("{MACHINES} noxi builders drain $ROOT/b --store $ROOT/m0 --option builders \"$B\""),
		format!("{MACHINES} nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders \"$B\" 2>&1 | grep ' on '"),
		format!("{MACHINES} noxi builders status --json --store $ROOT/m0 --option builders \"$B\""),
		format!("{MACHINES} noxi builders drain $ROOT/a --store $ROOT/m0 --option builders \"$B\" > /dev/null; nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders \"$B\""),
		format!("{MACHINES} noxi builders undrain $ROOT/b --store $ROOT/m0 --option builders \"$B\"; nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders \"$B\" 2>&1 | grep ' on '"),
		// Draining waits for the build that runs there.
		"S=\"$ROOT/b - - 1 2\"; nix-build x.nix -A slow --no-out-link --store $ROOT/m0 -j0 --builders \"$S\" > slow.log 2>&1 & p=$!; i=0; until noxi builders status --json --store $ROOT/m0 --option builders \"$S\" 2>/dev/null | grep -q '\"runningBuilds\": 1' || [ $i -gt 150 ]; do sleep 0.2; i=$((i+1)); done; noxi builders drain --wait $ROOT/b --store $ROOT/m0 --option builders \"$S\"; wait $p; grep -c -- '-slow$' slow.log".to_owned(),
		"noxi builders drain nowhere --store $ROOT/m0 --option builders \"$ROOT/b\"".to_owned(),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let (a, b) = (
		format!("{}/a'", root.display()),
		format!("{}/b'", root.display()),
	);
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert_eq!(split(&outputs[0]).0, "Some(0)", "{all}");
	assert!(
		out[1].contains("drained, no build of this store runs there"),
		"{all}"
	);
	// `b` is faster, but drained.
	assert!(out[2].contains(&a) && !out[2].contains(&b), "{all}");
	let status: serde_json::Value = serde_json::from_str(split(&outputs[3]).1).expect(&all);
	let machines = status["machines"].as_array().unwrap();
	assert_eq!(status["policy"], "static");
	assert_eq!(machines[0]["drained"], false, "{status}");
	assert_eq!(machines[1]["drained"], true, "{status}");
	assert_eq!(machines[0]["history"][0]["name"], "one", "{status}");
	assert_eq!(machines[0]["history"][0]["succeeded"], 1, "{status}");
	assert_eq!(machines[0]["runningBuilds"], 0, "{status}");
	// Both drained and no local builds: the build fails and says why.
	assert_ne!(split(&outputs[4]).0, "Some(0)", "{all}");
	assert!(
		out[4].contains("Failed to find a machine for remote build!"),
		"{all}"
	);
	assert!(
		out[4].contains("is drained; 'noxi builders undrain"),
		"{all}"
	);
	assert!(out[5].contains("gets builds again"), "{all}");
	assert!(out[5].contains(&b), "{all}");
	let wait = out[6];
	assert!(
		wait.contains("drained, 1 build of this store finishes there"),
		"{all}"
	);
	assert!(
		wait.contains("waiting for 1 build on the drained machines"),
		"{all}"
	);
	assert!(
		wait.contains("no build of this store runs on the drained machines"),
		"{all}"
	);
	// The running build finished, and its output path is in the log.
	assert!(wait.trim_end().ends_with("\n1"), "{all}");
	assert_eq!(split(&outputs[7]).0, "Some(1)", "{all}");
	assert!(out[7].contains("no machine 'nowhere'"), "{all}");
}

/// Under the cost policy a machine that could not be reached is skipped
/// until it is probed again, and builds go where earlier builds of the
/// derivation finished soonest, not to the fastest free machine.
#[test]
fn the_cost_policy_skips_unreachable_machines_and_uses_measured_times() {
	const MACHINES: &str = "C=\"ssh-ng://down - - 1 4; $ROOT/a - - 1 1\";";
	const TWO: &str = "D=\"$ROOT/a - - 1 1; $ROOT/b - - 1 2\";";
	let steps = [
		"noxi builders policy cost --store $ROOT/m0".to_owned(),
		format!(
			"{MACHINES} touch ssh.broken; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders \"$C\" 2>&1 | grep -E 'cannot build on| on '"
		),
		format!("{MACHINES} noxi builders status --json --store $ROOT/m0 --option builders \"$C\""),
		format!(
			"{MACHINES} nix-build x.nix -A outputs --no-out-link --store $ROOT/m0 -j0 --builders \"$C\" 2>&1 | grep -E 'cannot build on| on '"
		),
		format!("{MACHINES} noxi builders probe --store $ROOT/m0 --option builders \"$C\""),
		format!(
			"{MACHINES} rm ssh.broken; noxi builders probe --store $ROOT/m0 --option builders \"$C\""
		),
		format!(
			"{MACHINES} nix-build x.nix -A leafA --no-out-link --store $ROOT/m0 -j0 --builders \"$C\" 2>&1 | grep ' on '"
		),
		// The same derivation name took longer on the faster machine.
		format!(
			"nix-build x.nix -A timedA --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/a\" > /dev/null 2>&1; nix-build x.nix -A timedB --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/b - - 1 2\" > /dev/null 2>&1; {TWO} nix-build x.nix -A timedC --no-out-link --store $ROOT/m0 -j0 --builders \"$D\" 2>&1 | grep ' on '"
		),
		format!(
			"{TWO} noxi builders policy static --store $ROOT/m0; nix-build x.nix -A leafB --no-out-link --store $ROOT/m0 -j0 --builders \"$D\" 2>&1 | grep ' on '"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let (a, b) = (
		format!("{}/a'", root.display()),
		format!("{}/b'", root.display()),
	);
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert!(out[0].contains("cost"), "{all}");
	// The first build tries the fast machine, which fails.
	assert!(out[1].contains("cannot build on 'ssh-ng://down'"), "{all}");
	assert!(out[1].contains(&a), "{all}");
	let status: serde_json::Value = serde_json::from_str(split(&outputs[2]).1).expect(&all);
	let down = &status["machines"][0];
	assert_eq!(down["available"], false, "{status}");
	assert!(
		down["retryInSeconds"].as_u64().is_some_and(|left| left > 0),
		"{status}"
	);
	assert!(
		down["error"]
			.as_str()
			.is_some_and(|error| !error.is_empty()),
		"{status}"
	);
	// The next build does not try it again.
	assert!(!out[3].contains("cannot build on"), "{all}");
	assert!(out[3].contains(&a), "{all}");
	assert_eq!(split(&outputs[4]).0, "Some(1)", "{all}");
	assert!(out[4].contains("ssh-ng://down: unreachable"), "{all}");
	assert_eq!(split(&outputs[5]).0, "Some(0)", "{all}");
	assert!(out[5].contains("ssh-ng://down: reachable"), "{all}");
	// Reachable again, and fastest for an unmeasured derivation.
	assert!(out[6].contains("'ssh-ng://down'"), "{all}");
	// `timed` took about 2 s on `b` and less on `a`: the cost policy
	// chooses `a`, where CppNix's choice is the faster `b`.
	assert!(out[7].contains(&a) && !out[7].contains(&b), "{all}");
	assert!(out[8].contains(&b), "{all}");
}

/// `drain --wait` counts every slot of a URI, however many lines name it,
/// and cannot miss a hook that has read the pool but not yet taken a slot.
#[test]
fn draining_waits_for_every_running_build() {
	const TWICE: &str = "B=\"$ROOT/a - - 1 1; $ROOT/a - - 4 1\";";
	let steps = [
		"noxi builders policy static --store $ROOT/m0".to_owned(),
		// The second build is still running when the first has finished.
		format!(
			"{TWICE} nix-build x.nix -A slow -A timedB --no-out-link --store $ROOT/m0 -j0 --builders \"$B\" > slow.log 2>&1 & p=$!; {TWICE} i=0; until noxi builders status --json --store $ROOT/m0 --option builders \"$B\" 2>/dev/null | grep -q '\"runningBuilds\": 2' || [ $i -gt 150 ]; do sleep 0.1; i=$((i+1)); done; noxi builders drain --wait $ROOT/a --store $ROOT/m0 --option builders \"$B\"; ls m0/nix/store | grep -cE -- '-(slow|timed)$'; wait $p; echo $?"
		),
		// A hook holds `main-lock` from reading the pool to taking a slot.
		"cd m0/nix/var/nix/current-load; exec 8> main-lock; flock 8; noxi builders drain --wait $ROOT/b --store $ROOT/m0 --option builders $ROOT/b > $ROOT/drain.log 8>&- & p=$!; sleep 1; echo \"before: $(cat $ROOT/drain.log)\"; s=$(ls | grep -- '_a-0$' | sed 's/a-0$/b-7/'); exec 9> $s; flock 9; exec 8>&-; sleep 2; echo \"held: $(cat $ROOT/drain.log)\"; exec 9>&-; wait $p; echo \"after: $(tail -n 1 $ROOT/drain.log)\"".to_owned(),
		// The locks of another PID namespace count too.
		"cd m0/nix/var/nix/current-load; s=$(ls | grep -- '_b-7$'); exec 9> $s; flock 9; if unshare -rpf --mount-proc true 2> /dev/null; then unshare -rpf --mount-proc noxi builders status --json --store $ROOT/m0 --option builders $ROOT/b | grep runningBuilds; else echo '\"runningBuilds\": 1'; fi".to_owned(),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert!(
		out[1].contains("drained, 2 builds of this store finish there"),
		"{all}"
	);
	// Both outputs were there once it returned.
	assert!(
		out[1].contains("no build of this store runs on the drained machines\n2\n0"),
		"{all}"
	);
	assert!(out[2].contains("before: \n"), "{all}");
	let held = &out[2][out[2].find("held: ").expect(&all)..out[2].find("after: ").expect(&all)];
	assert!(held.contains("1 build of this store finishes"), "{all}");
	assert!(!held.contains("no build of this store runs"), "{all}");
	assert!(
		out[2].contains("after: no build of this store runs on the drained machines"),
		"{all}"
	);
	assert!(out[3].contains("\"runningBuilds\": 1"), "{all}");
}

/// Draining a host drains every machine on it, and machines that left the
/// setting are shown and can be forgotten.
#[test]
fn hosts_are_drained_whatever_their_uris() {
	const BOTH: &str = "B=\"ssh://h - - 1 1; ssh-ng://u@h - - 1 4\";";
	let steps = [
		format!("{BOTH} noxi builders drain h --store $ROOT/m0 --option builders \"$B\""),
		format!("{BOTH} nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders \"$B\""),
		"noxi builders status --store $ROOT/m0 --option builders 'ssh-ng://h?compress=true'"
			.to_owned(),
		"noxi builders undrain h --store $ROOT/m0 --option builders ssh://h; noxi builders status --json --store $ROOT/m0 --option builders ssh://h".to_owned(),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	for uri in ["ssh://h: drained", "ssh-ng://u@h: drained"] {
		assert!(out[0].contains(uri), "{all}");
	}
	assert_ne!(split(&outputs[1]).0, "Some(0)", "{all}");
	assert!(!out[1].contains("' on '"), "{all}");
	assert!(
		out[2].contains("ssh-ng://h?compress=true: not contacted yet"),
		"{all}"
	);
	assert!(
		out[2].contains("ssh-ng://u@h: not in the builders setting, drained"),
		"{all}"
	);
	assert!(out[3].contains("ssh://h: gets builds again"), "{all}");
	assert!(
		out[3].contains("ssh-ng://u@h: forgotten; it is not in the builders setting"),
		"{all}"
	);
	assert!(out[3].contains("\"notConfigured\": []"), "{all}");
}

/// State that cannot be read is not taken for a missing pool, and never
/// replaced.
#[test]
fn a_damaged_pool_is_reported_and_kept() {
	const TWO: &str = "B=\"$ROOT/a - - 1 1; $ROOT/b - - 1 2\";";
	const FILE: &str = "F=m0/nix/var/nix/noxi/builders.json;";
	let steps = [
		format!(
			"umask 077; {TWO} {FILE} noxi builders drain $ROOT/b --store $ROOT/m0 --option builders \"$B\"; stat -c %a $F ${{F%/*}}"
		),
		format!(
			"{TWO} {FILE} cp $F saved; head -c 20 saved > $F; noxi builders status --store $ROOT/m0 --option builders \"$B\""
		),
		format!("{TWO} noxi builders drain $ROOT/a --store $ROOT/m0 --option builders \"$B\""),
		format!(
			"{TWO} {FILE} nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders \"$B\"; wc -c < $F >&2"
		),
		// Root reads it whatever its mode is.
		format!(
			"{TWO} {FILE} cp saved $F; chmod 000 $F; if cat $F > /dev/null 2>&1; then echo 'cannot use the builder pool: cannot read'; else noxi builders status --store $ROOT/m0 --option builders \"$B\"; nix-build x.nix -A two --no-out-link --store $ROOT/m0 -j0 --builders \"$B\" > /dev/null 2>&1; fi; chmod 644 $F; cmp saved $F && echo kept >&2"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert!(out[0].trim_end().ends_with("644\n755"), "{all}");
	for step in [1, 2] {
		assert_eq!(split(&outputs[step]).0, "Some(1)", "{all}");
		assert!(out[step].contains("cannot use the builder pool"), "{all}");
		assert!(out[step].contains("is damaged"), "{all}");
	}
	assert!(
		out[3].contains("warning: ignoring the builder pool, so drained machines may get builds"),
		"{all}"
	);
	assert!(out[3].trim_end().ends_with("\n20"), "{all}");
	assert!(
		out[4].contains("cannot use the builder pool: cannot read"),
		"{all}"
	);
	assert!(out[4].trim_end().ends_with("kept"), "{all}");
}

/// Under the cost policy the only machine is tried although it could not be
/// reached before, an interrupted connection says nothing about it, and a
/// probe does not wait for ever.
#[test]
fn unreachable_machines_are_the_last_choice_but_a_choice() {
	const STATUS: &str = "noxi builders status --json --store $ROOT/m0 --option builders ssh-ng://h | grep -E 'available|failures'";
	const PAIR: &str = "B='ssh-ng://h - - 1 1; ssh-ng://up - - 1 1';";
	let steps = [
		"noxi builders policy cost --store $ROOT/m0; touch ssh.broken; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://h".to_owned(),
		format!("exec 2>&1; rm ssh.broken; {STATUS}; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://h; {STATUS}"),
		format!("touch ssh.hang-h; nix-build x.nix -A leafA --no-out-link --store $ROOT/m0 -j0 --builders ssh-ng://h > /dev/null 2>&1 & p=$!; sleep 2; kill -INT $p; wait $p; echo \"ended $?\"; {STATUS}"),
		format!("timeout -s INT 2 noxi builders probe --store $ROOT/m0 --option builders ssh-ng://h; {STATUS}"),
		format!("{PAIR} noxi builders probe --limit 3 --store $ROOT/m0 --option builders \"$B\""),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert_ne!(split(&outputs[0]).0, "Some(0)", "{all}");
	let (before, after) = out[1].split_once("building").expect(&all);
	assert!(before.contains("\"available\": false"), "{all}");
	assert!(after.contains("on 'ssh-ng://h'"), "{all}");
	assert!(after.contains("\"available\": true"), "{all}");
	for step in [2, 3] {
		assert!(out[step].contains("\"available\": true"), "{all}");
		assert!(out[step].contains("\"failures\": 0"), "{all}");
	}
	assert!(!out[2].contains("ended 0"), "{all}");
	assert_eq!(split(&outputs[4]).0, "Some(1)", "{all}");
	assert!(
		out[4].contains("ssh-ng://h: unreachable: no answer within 3 s"),
		"{all}"
	);
	// The other machine's result does not wait for it.
	assert!(out[4].starts_with("ssh-ng://up: reachable"), "{all}");
}

/// The memory set aside on a machine limits what is sent there, and a
/// build that fits nowhere still runs. Under the cost policy a build waits
/// for a busy machine that finishes it much sooner, for a bounded time.
#[test]
fn memory_and_expected_ends_choose_machines() {
	const NOXI: &str = "D=m0/nix/var/nix/noxi; build() { nix-build x.nix \"$@\" --no-out-link --store $ROOT/m0 -j0 --option build-poll-interval 1; }; noxib() { c=$1; shift; noxi builders $c \"$@\" --store $ROOT/m0; };";
	let steps = [
		// Two builds nobody measured count as 1 GiB each.
		format!(
			"{NOXI} noxib memory $ROOT/a 1500M --option builders \"$ROOT/a - - 4 1\"; build -A slow -A timedB --builders \"$ROOT/a - - 4 1\" > log 2>&1 & p=$!; m=0; while kill -0 $p 2> /dev/null; do n=$(noxi builders status --json --store $ROOT/m0 --option builders \"$ROOT/a - - 4 1\" | sed -n 's/.*\"runningBuilds\": \\([0-9]*\\).*/\\1/p'); [ \"${{n:-0}}\" -gt $m ] && m=$n; sleep 0.2; done; wait $p; echo \"status $? most $m\""
		),
		// Not for a build that needed more than any machine has.
		format!(
			"{NOXI} echo '{{\"derivations\": {{\"leaf-a\": {{\"peakBytes\": [9000000000]}}}}}}' > $D/build-history.json; build -A leafA --builders \"$ROOT/a - - 4 1\""
		),
		format!(
			"{NOXI} build -A leafB --builders \"$ROOT/a - - 4 1\" > /dev/null 2>&1; build -A leafC --builders \"$ROOT/a - - 4 1; $ROOT/b - - 1 1\" > /dev/null 2>&1; noxib memory $ROOT/a none --option builders $ROOT/a"
		),
		// `leaf-d` takes 600 s on the free `b` and 1 s on `a`, which is
		// expected to be busy for 200 s more.
		format!(
			"{NOXI} {GATE} noxib policy cost > /dev/null; echo \"{{\\\"machines\\\": {{\\\"local://$ROOT/a\\\": {{\\\"gated\\\": {{\\\"seconds\\\": [200]}}, \\\"leaf-d\\\": {{\\\"seconds\\\": [1]}}}}, \\\"local://$ROOT/b\\\": {{\\\"leaf-d\\\": {{\\\"seconds\\\": [600]}}}}}}}}\" > $D/builder-history.json; build -A gates.0 --builders $ROOT/a > gated.log 2>&1 & until_seen ' on ' gated.log; build -A leafD --builders \"$ROOT/a - - 1 1; $ROOT/b - - 1 1\" > leaf.log 2>&1 & until_seen 'waits for the busy machine\\|building' leaf.log; touch gate/open; wait; cat leaf.log"
		),
		// Nothing is known of when `a` is free.
		format!(
			"{NOXI} echo \"{{\\\"machines\\\": {{\\\"local://$ROOT/a\\\": {{\\\"leaf-e\\\": {{\\\"seconds\\\": [1]}}}}, \\\"local://$ROOT/b\\\": {{\\\"leaf-e\\\": {{\\\"seconds\\\": [600]}}}}}}}}\" > $D/builder-history.json; build -A phases --builders $ROOT/a > /dev/null 2>&1; s=$(ls m0/nix/var/nix/current-load | grep -- '_a-0$'); exec 9> m0/nix/var/nix/current-load/$s; flock 9; build -A leafE --builders \"$ROOT/a - - 1 1; $ROOT/b - - 1 1\" 9>&-"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let (a, b) = (
		format!("{}/a'", root.display()),
		format!("{}/b'", root.display()),
	);
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert!(out[0].contains("1500 MiB of memory for builds"), "{all}");
	assert!(out[0].contains("status 0 most 1"), "{all}");
	assert_eq!(split(&outputs[1]).0, "Some(0)", "{all}");
	assert!(out[2].contains("no memory limit for builds"), "{all}");
	assert!(out[3].contains("waits for the busy machine"), "{all}");
	let built = |out: &str, drv: &str, machine: &str| {
		out.lines()
			.any(|line| line.contains("building") && line.contains(drv) && line.contains(machine))
	};
	assert!(built(out[3], "-leaf-d.drv", &a), "{all}");
	assert!(built(out[4], "-leaf-e.drv", &b), "{all}");
	assert!(!out[4].contains("waits for the busy machine"), "{all}");
}

/// noxi's adaptive scheduling also holds back local builds when there are
/// machines, and a machine that becomes free takes a build held here.
#[test]
fn held_builds_go_to_a_machine_that_becomes_free() {
	let steps = [
		"printf 'MemTotal: 16777216 kB\\nMemAvailable: 102400 kB\\n' > meminfo; mkdir -p m0/nix/var/nix/current-load".to_owned(),
		// `other` cannot build here. The slot of `a` is taken until a build
		// is held, and the build that runs here ends after that one started.
		format!(
			"{GATE} export NOXI_ADAPTIVE_JOBS=meminfo=$ROOT/meminfo,psi=$ROOT/none,load=off,cgroup=none; exec 9> $ROOT/m0/nix/var/nix/current-load/local:___$(echo $ROOT/a | tr / _ | cut -c2-)-0; flock 9; nix-build x.nix -A gates.0 -A timedB --no-out-link --store $ROOT/m0 -j2 --option build-poll-interval 1 --builders \"$ROOT/other riscv64-linux; $ROOT/a - - 1 1\" > log 2>&1 9>&- & p=$!; until_seen 'holding back' log; exec 9>&-; until_seen '-timed.drv.* on \\|starting' log; touch gate/open; wait $p; s=$?; cat log; exit $s"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let (status, out) = split(&outputs[1]);
	assert_eq!(status, "Some(0)", "{out}");
	let building: Vec<&str> = out
		.lines()
		.filter(|line| line.starts_with("building '"))
		.collect();
	assert!(
		building[0].contains("-gated.drv'") && !building[0].contains(" on '"),
		"{out}"
	);
	assert!(out.contains("noxi: holding back '"), "{out}");
	assert!(
		building[1].contains(&format!("-timed.drv' on 'local://{}/a'", root.display())),
		"{out}"
	);
	// It did not start here, so nothing says so.
	assert!(!out.contains("noxi: starting"), "{out}");
}

/// The place of the first line of `out` about building `drv` among those
/// about building anything.
fn place(out: &str, drv: &str) -> (usize, usize) {
	// A machine reports the build too, so each counts once.
	let mut builds: Vec<&str> = Vec::new();
	for path in out
		.lines()
		.filter_map(|line| line.split_once("building '")?.1.split('\'').next())
	{
		if !builds.contains(&path) {
			builds.push(path);
		}
	}
	let at = builds.iter().position(|path| path.contains(drv));
	(at.unwrap_or(usize::MAX), builds.len())
}

/// A build that is held back keeps its place while the hook postpones it, so
/// that later builds do not pass it for ever.
#[test]
fn held_builds_keep_their_place_next_to_a_busy_machine() {
	let Some((_root, outputs, _scratch)) = pool_session(&[
		"printf 'MemTotal: 16777216 kB\nMemAvailable: 3072000 kB\n' > meminfo; mkdir -p m0/nix/var/nix/current-load m0/nix/var/nix/noxi; echo '{\"derivations\": {\"job-c-bulky\": {\"peakBytes\": [4194304000]}}}' > m0/nix/var/nix/noxi/build-history.json",
		"export NOXI_ADAPTIVE_JOBS=meminfo=$ROOT/meminfo,psi=$ROOT/none,load=off,cgroup=none,reserve=1G,unmeasured=10M,pass-for=2; exec 9> $ROOT/m0/nix/var/nix/current-load/local:___$(echo $ROOT/a | tr / _ | cut -c2-)-0; flock 9; nix-build x.nix -A jobs -A bulkies.0 --no-out-link --store $ROOT/m0 -j2 --option build-poll-interval 1 --builders \"$ROOT/a - - 1 1\" 9>&-",
	]) else {
		return;
	};
	let (status, out) = split(&outputs[1]);
	assert_eq!(status, "Some(0)", "{out}");
	let (at, all) = place(out, "-job-c-bulky.drv");
	assert_eq!(all, 13, "{out}");
	assert!(at < 11, "it started as number {} of {all}\n{out}", at + 1);
	let told = |what: &str| {
		out.lines()
			.filter(|line| line.contains(what) && line.contains("-job-c-bulky.drv'"))
			.count()
	};
	// Its turn can also come when no other build runs.
	assert!(told("noxi: holding back") <= 1, "{out}");
	assert_eq!(told("noxi: starting"), told("noxi: holding back"), "{out}");
}

/// A build that could start here, but is offered to a machine first, does not
/// run yet: it holds no build of another command back, however long the
/// machine takes to answer.
#[test]
fn builds_offered_to_a_machine_do_not_count_as_running() {
	let Some((_root, outputs, _scratch)) = pool_session(&[
		"printf 'MemTotal: 16777216 kB\nMemAvailable: 1536000 kB\n' > meminfo; mkdir -p m0/nix/var/nix/current-load; touch ssh.hang-host",
		// `timed` waits in the queue for the only local slot, because the
		// machine is busy. Then the machine is free, and after that the slot.
		&format!(
			"{GATE} export NOXI_ADAPTIVE_JOBS=meminfo=$ROOT/meminfo,psi=$ROOT/none,load=off,cgroup=none; exec 9> m0/nix/var/nix/current-load/ssh-ng:__host-0; flock 9; nix-build x.nix -A gates.0 -A timedA --no-out-link --store $ROOT/m0 -j1 --option build-poll-interval 60 --builders \"ssh-ng://host - - 1 1\" > log 2>&1 9>&- & p=$!; until_seen 'waiting for a machine' log; until_seen 'building.*-gated.drv' log; exec 9>&-; touch gate/open; until_seen host ssh.log; sleep 1; noxi build-load --json --store $ROOT/m0; nix-build x.nix -A one --no-out-link --store $ROOT/m0 -j2 --builders '' 2>&1; echo \"ended with $?, built in the meantime: $(grep -c 'building.*-timed.drv' log)\"; kill -INT $p; wait $p"
		),
	]) else {
		return;
	};
	let out = &outputs[1];
	assert!(out.contains("\"runningBuilds\": []"), "{out}");
	assert!(!out.contains("holding back"), "{out}");
	assert!(
		out.contains("ended with 0, built in the meantime: 0"),
		"{out}"
	);
}

/// While a machine keeps room for a build, others get what that one does not
/// miss: all of the rest before it could start, but not the last free slot.
/// Room is not kept for a command that was stopped.
#[test]
fn a_machine_keeps_a_slot_for_a_build_that_waits() {
	const NOXI: &str = "D=m0/nix/var/nix/noxi; L=m0/nix/var/nix/current-load; M=\"$ROOT/a - - 3 1\"; build() { i=$1; shift; nix-build x.nix \"$@\" --no-out-link --store $ROOT/m0 -j0 --option build-poll-interval $i --builders \"$M\"; };";
	let steps = [
		format!(
			"{NOXI} noxi builders memory --pass-for 0 $ROOT/a 2G --store $ROOT/m0 --option builders \"$M\"; echo \"{{\\\"derivations\\\": {{$(for n in gated leaf-a leaf-b; do printf '\"%s\": {{\"peakBytes\": [41943040]}}, ' $n; done) \\\"job-c-bulky\\\": {{\\\"peakBytes\\\": [1992294400]}}}}}}\" > $D/build-history.json"
		),
		// A build nobody recorded, which counts as 1 GiB, has the second slot,
		// so `bulky` cannot start. It is not offered again for a minute.
		format!(
			"{NOXI} {GATE} build 1 -A gates.0 > gated0.log 2>&1 & until_seen ' on ' gated0.log; slot=$(ls $L | grep -- '_a-0$'); exec 9> $L/${{slot%0}}1; flock 9; build 60 -A bulkies.0 > bulky.log 2>&1 9>&- & w=$!; until_seen 'now keeps room for' bulky.log; build 1 -A leafA > leaf-a.log 2>&1 9>&- & until_seen 'waiting for\\|leaf-a$' leaf-a.log; echo \"passed: $(grep -c ' on ' leaf-a.log)\"; exec 9>&-; build 1 -A gates.1 > gated1.log 2>&1 & until_seen ' on ' gated1.log; build 1 -A leafB > leaf-b.log 2>&1 & l=$!; until_seen 'waiting for\\|leaf-b$' leaf-b.log; sleep 2; echo \"took the last slot: $(grep -c ' on ' leaf-b.log)\"; kill -9 $w; wait $l; echo \"ended with $? $(grep -c ' on ' leaf-b.log)\"; echo \"still running: $(cat gated*.log | grep -c 'gated$')\"; touch gate/open; wait"
		),
		// `one` does not fit next to `bulky`.
		format!(
			"{NOXI} {GATE} build 1 -A gates.2 -A slow > gated.log 2>&1 & until_seen 'slow.* on ' gated.log; build 1 -A bulkies.1 > bulky.log 2>&1 & w=$!; until_seen 'now keeps room for' bulky.log; kill -STOP $w; build 1 -A one > one.log 2>&1 & o=$!; i=0; until grep -q ' on ' one.log || [ $i -ge 450 ]; do sleep 0.1; i=$((i+1)); done; [ $i -lt 450 ] && echo soon || echo late; kill -CONT $w; touch gate/open; wait $w; echo \"ended with $?\"; wait $o; wait"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let all = outputs.join("\n");
	assert!(
		outputs[1].contains("passed: 1\ntook the last slot: 0\nended with 0 1\nstill running: 0"),
		"{all}"
	);
	assert!(outputs[2].contains("soon\nended with 0"), "{all}");
}

/// A machine whose memory limit leaves no room for a build keeps room for it
/// once that has waited for a while, unless the waiting command is gone.
#[test]
fn a_machine_makes_room_for_a_build_that_waits() {
	const NOXI: &str = "D=m0/nix/var/nix/noxi; M=\"$ROOT/a - - 3 1\"; build() { nix-build x.nix \"$@\" --no-out-link --store $ROOT/m0 -j0 --option build-poll-interval 1 --builders \"$M\"; };";
	let steps = [
		format!(
			"{NOXI} noxi builders memory --pass-for 1 $ROOT/a 2G --store $ROOT/m0 --option builders \"$M\"; echo \"{{\\\"derivations\\\": {{$(for n in a b c d e f g h i j k l; do printf '\"job-%s\": {{\"peakBytes\": [314572800]}}, ' $n; done) \\\"gated\\\": {{\\\"peakBytes\\\": [314572800]}}, \\\"job-c-bulky\\\": {{\\\"peakBytes\\\": [1992294400]}}}}}}\" > $D/build-history.json"
		),
		format!("{NOXI} build -A jobs -A bulkies.0"),
		// `one` counts as 1 GiB and fits next to `gated`, but not next to
		// `bulky`, which waits for `gated`.
		format!(
			"{NOXI} {GATE} build -A gates.0 > gated.log 2>&1 & until_seen ' on ' gated.log; build -A bulkies.1 > bulky.log 2>&1 & w=$!; until_seen 'now keeps room for' bulky.log; build -A one > one.log 2>&1 & o=$!; until_seen 'waiting for' one.log; sleep 2; echo \"kept: $(grep -c ' on ' one.log)\"; kill -9 $w; wait $o; echo \"ended with $? $(grep -c ' on ' one.log)\"; echo \"still running: $(grep -c gated$ gated.log)\"; touch gate/open; wait"
		),
		"noxi builders memory --pass-for 1 $ROOT/a none --store $ROOT/m0 --option builders $ROOT/a"
			.to_owned(),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let all = outputs.join("\n");
	assert!(
		outputs[0].contains("others pass one that does not fit for 1 s"),
		"{all}"
	);
	let (status, out) = split(&outputs[1]);
	assert_eq!(status, "Some(0)", "{all}");
	let (at, builds) = place(out, "-job-c-bulky.drv");
	assert_eq!(builds, 13, "{all}");
	assert!(at < 10, "it started as number {}\n{all}", at + 1);
	assert_eq!(
		out.lines()
			.filter(|line| line.contains("now keeps room for") && line.contains("-job-c-bulky.drv'"))
			.count(),
		1,
		"{all}"
	);
	assert!(
		outputs[2].contains("kept: 0\nended with 0 1\nstill running: 0"),
		"{all}"
	);
	assert_eq!(split(&outputs[3]).0, "Some(1)", "{all}");
}

/// The memory limit of a machine counts the builds of all lines for its URI.
#[test]
fn lines_for_one_uri_share_a_memory_limit() {
	const NOXI: &str = "D=m0/nix/var/nix/noxi; M=\"$ROOT/a - - 1 1; $ROOT/a - - 4 1\";";
	let steps = [
		format!(
			"{NOXI} noxi builders memory $ROOT/a 1500M --store $ROOT/m0 --option builders \"$M\"; echo '{{\"derivations\": {{\"leaf-a\": {{\"peakBytes\": [1048576]}}}}}}' > $D/build-history.json"
		),
		// `leaf-a` has the slot that both lines have, `slow` the next one.
		// Once `leaf-a` has ended, the first line runs nothing.
		format!(
			"{NOXI} nix-build x.nix -A leafA -A slow -A timedB --no-out-link --store $ROOT/m0 -j0 --option build-poll-interval 1 --builders \"$M\" 2>&1 | while read -r l; do echo \"$l\"; case $l in *building*-timed.drv*) echo \"slow ended: $(ls m0/nix/store | grep -c -- '-slow$')\";; esac; done"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	assert!(outputs[1].contains("slow ended: 1"), "{}", outputs[1]);
}

/// Under the cost policy, a wait goes on when a build takes longer than
/// before, builds that wait already count, and an interrupted wait is
/// forgotten.
#[test]
fn waits_for_faster_machines_count_what_is_known() {
	const NOXI: &str = "D=m0/nix/var/nix/noxi; A=\"local://$ROOT/a\"; B=\"local://$ROOT/b\"; M=\"$ROOT/a - - 1 1; $ROOT/b - - 1 1\"; build() { nix-build x.nix \"$@\" --no-out-link --store $ROOT/m0 -j0 --option build-poll-interval 1; };";
	let steps = [
		// `gated` takes longer than the 1 s it took before.
		format!(
			"{NOXI} {GATE} noxi builders policy cost --store $ROOT/m0; echo \"{{\\\"machines\\\": {{\\\"$A\\\": {{\\\"gated\\\": {{\\\"seconds\\\": [1]}}, \\\"leaf-d\\\": {{\\\"seconds\\\": [1]}}}}, \\\"$B\\\": {{\\\"leaf-d\\\": {{\\\"seconds\\\": [600]}}}}}}}}\" > $D/builder-history.json; build -A gates.0 --builders $ROOT/a > gated.log 2>&1 & until_seen ' on ' gated.log; sleep 2; build -A leafD --builders \"$M\" > leaf.log 2>&1 & until_seen 'waits for the busy machine\\|building' leaf.log; sleep 2; touch gate/open; wait; cat leaf.log"
		),
		// Three builds are expected to end on `a` within half of the 4000 s
		// that each takes on `b`, the fourth is not.
		format!(
			"{NOXI} {GATE} echo \"{{\\\"machines\\\": {{\\\"$A\\\": {{\\\"gated\\\": {{\\\"seconds\\\": [1000]}}, \\\"job-a\\\": {{\\\"seconds\\\": [300]}}, \\\"job-b\\\": {{\\\"seconds\\\": [300]}}, \\\"job-c\\\": {{\\\"seconds\\\": [300]}}, \\\"job-d\\\": {{\\\"seconds\\\": [300]}}}}, \\\"$B\\\": {{\\\"job-a\\\": {{\\\"seconds\\\": [4000]}}, \\\"job-b\\\": {{\\\"seconds\\\": [4000]}}, \\\"job-c\\\": {{\\\"seconds\\\": [4000]}}, \\\"job-d\\\": {{\\\"seconds\\\": [4000]}}}}}}}}\" > $D/builder-history.json; build -A gates.1 --builders $ROOT/a > gated.log 2>&1 & until_seen ' on ' gated.log; build -A jobs.0 -A jobs.1 -A jobs.2 -A jobs.3 --builders \"$M\" > jobs.log 2>&1 & until_seen ' on ' jobs.log; touch gate/open; wait; cat jobs.log"
		),
		format!(
			"{NOXI} {GATE} echo \"{{\\\"machines\\\": {{\\\"$A\\\": {{\\\"gated\\\": {{\\\"seconds\\\": [100]}}, \\\"leaf-e\\\": {{\\\"seconds\\\": [1]}}}}, \\\"$B\\\": {{\\\"leaf-e\\\": {{\\\"seconds\\\": [600]}}}}}}}}\" > $D/builder-history.json; build -A gates.2 --builders $ROOT/a > gated.log 2>&1 & until_seen ' on ' gated.log; for n in 1 2; do build -A leafE --builders \"$M\" > wait$n.log 2>&1 & p=$!; until_seen 'waits for the busy machine\\|building' wait$n.log; kill -INT $p; wait $p; echo \"$n: $(grep -c 'waits for the busy machine' wait$n.log)\"; done; touch gate/open; wait"
		),
	];
	let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
	let Some((root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	let on = |machine: &str| format!("' on 'local://{}/{machine}'", root.display());
	let all = outputs.join("\n");
	let out: Vec<&str> = outputs.iter().map(|output| split(output).1).collect();
	assert!(out[0].contains("waits for the busy machine"), "{all}");
	assert!(out[0].contains(&format!("-leaf-d.drv{}", on("a"))), "{all}");
	let mut ends: Vec<&str> = out[1]
		.lines()
		.filter_map(|line| line.split_once("expected to end in ")?.1.split(' ').next())
		.collect();
	assert_eq!(ends.len(), 3, "{all}");
	ends.sort();
	ends.dedup();
	assert_eq!(ends.len(), 3, "{all}");
	assert_eq!(out[1].matches(&on("b")).count(), 1, "{all}");
	assert!(out[2].contains("1: 1\n2: 1"), "{all}");
}

/// The adaptive policy is about builds on this machine's own account: a local
/// store that acts as a machine neither holds nor measures what it is sent.
#[test]
fn local_stores_that_are_machines_do_not_hold_builds_back() {
	let Some((_root, outputs, _scratch)) = pool_session(&[
		"printf 'MemTotal: 16777216 kB\nMemAvailable: 102400 kB\n' > meminfo; export NOXI_ADAPTIVE_JOBS=meminfo=$ROOT/meminfo,psi=$ROOT/none,load=off,cgroup=none; nix-build x.nix -A slow -A timedB --no-out-link --store $ROOT/m0 -j0 --builders \"$ROOT/a - - 2 1\"; ls -d a/nix/var/nix/noxi",
	]) else {
		return;
	};
	assert!(!outputs[0].contains("holding back"), "{}", outputs[0]);
	assert!(
		!outputs[0].contains("\na/nix/var/nix/noxi"),
		"{}",
		outputs[0]
	);
	assert_eq!(outputs[0].matches("' on 'local://").count(), 2);
}

/// The client of a daemon ends at once when it is interrupted, although the
/// daemon has nothing to say while its hook waits for `ssh`.
#[test]
fn interrupted_clients_of_a_daemon_end_at_once() {
	let steps = [
		"echo \"trusted-users = $(id -un)\" >> etc/nix.conf; touch ssh.hang-host; nix-store --init --store $ROOT/m0; NIX_DAEMON_SOCKET_PATH=$ROOT/sock nix-daemon --store local?root=$ROOT/m0 > daemon.log 2>&1 & d=$!; while [ ! -S sock ]; do sleep 0.1; done; nix-build x.nix -A one --no-out-link --store unix://$ROOT/sock?root=$ROOT/m0 -j0 --builders ssh-ng://host & p=$!; i=0; until grep -q host ssh.log 2> /dev/null || [ $i -gt 600 ]; do sleep 0.1; i=$((i+1)); done; sleep 1; s=$(date +%s%N); kill -INT $p; wait $p; echo \"ended with $?\"; [ $(( ($(date +%s%N) - s) / 1000000 )) -lt 4500 ] && echo at once; kill $d; wait $d",
	];
	let Some((_root, outputs, _scratch)) = pool_session(&steps) else {
		return;
	};
	assert!(
		outputs[0].contains("ended with 1\nat once"),
		"{}",
		outputs[0]
	);
	same(&steps);
}
