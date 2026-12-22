//! `noxi build-replay` in the sandboxes of builds that really failed.
mod common;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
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
	let record = failed.kept()[0].join("noxi-replay.json");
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
	// It finds what it left the first time.
	assert!(
		again["output"]
			.as_str()
			.unwrap()
			.contains("mkdir: can't create directory"),
		"{again}"
	);
	assert_eq!(again["exitCode"], 7);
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
	let record_file = failed.kept()[0].join("noxi-replay.json");
	let json: Value = serde_json::from_slice(&fs::read(record_file).unwrap()).unwrap();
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

#[test]
fn a_record_is_trusted_only_as_its_build_left_it() {
	use std::os::unix::fs::PermissionsExt;
	let failed = Failed::new("");
	fails(failed.fixture.noxi(&[
		"build",
		"--no-link",
		"--keep-failed",
		"--file",
		failed.file.to_str().unwrap(),
	]));
	let kept = failed.kept()[0].clone();
	// What the failed build wrote to its outputs is only for its user.
	let outputs = fs::metadata(kept.join("outputs")).unwrap();
	assert_eq!(outputs.permissions().mode() & 0o077, 0);
	let real: Value =
		serde_json::from_slice(&fs::read(kept.join("noxi-replay.json")).unwrap()).unwrap();
	fs::write(failed.fixture.path("home/secret"), "planted-secret\n").unwrap();
	let builds = failed.fixture.path("root/nix/var/nix/builds");
	let plant = |name: &str, change: &dyn Fn(&mut Value)| {
		let directory = builds.join(name);
		fs::create_dir_all(directory.join("build")).unwrap();
		let mut record = real.clone();
		change(&mut record);
		fs::write(directory.join("noxi-replay.json"), record.to_string()).unwrap();
		directory
	};
	let home = failed.fixture.path("home");
	let future = plant("nix-future", &|record| {
		record["time"] = 4_000_000_000u64.into();
		record["network"] = true.into();
		record["binds"].as_array_mut().unwrap().push(
			serde_json::json!({"optional": false, "present": true, "source": home, "target": "/x"}),
		);
	});
	// The newest record is the real one, as the planted one claims a time to come.
	let replay = parse(&failed.replay(&["--json", "--command", "sh", "-c", "cat /x/secret; true"]));
	assert!(
		!replay["output"]
			.as_str()
			.unwrap()
			.contains("planted-secret"),
		"{replay}"
	);
	assert_eq!(replay["failedAt"], real["time"], "{replay}");
	let refused = |directory: &Path| {
		fails(failed.fixture.noxi(&[
			"build-replay",
			directory.to_str().unwrap(),
			"--command",
			"true",
		]))
	};
	assert!(refused(&future).contains("in the future"));
	let network = plant("nix-network", &|record| record["network"] = true.into());
	assert!(
		refused(&network).contains("network"),
		"{}",
		refused(&network)
	);
	let mounted = plant("nix-mounted", &|record| {
		record["binds"].as_array_mut().unwrap().push(
			serde_json::json!({"optional": false, "present": true, "source": home, "target": "/x"}),
		);
	});
	assert!(
		refused(&mounted).contains("sandbox-paths"),
		"{}",
		refused(&mounted)
	);
	let writable = plant("nix-writable", &|_| {});
	fs::set_permissions(
		writable.join("noxi-replay.json"),
		fs::Permissions::from_mode(0o666),
	)
	.unwrap();
	assert!(
		refused(&writable).contains("others can write"),
		"{}",
		refused(&writable)
	);
	let replay = parse(&failed.fixture.noxi(&[
		"build-replay",
		plant("nix-copy", &|_| {}).to_str().unwrap(),
		"--json",
		"--command",
		"true",
	]));
	assert_eq!(
		replay["exitCode"], 0,
		"a copy its user made is still theirs"
	);
}
