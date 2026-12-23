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

	// Another directory that has the name now.
	let moved = failed.fixture.path("moved");
	fs::rename(&kept, &moved).unwrap();
	fs::create_dir(&kept).unwrap();
	let error = failed.refused(&moved);
	assert!(
		error.contains("is not the one of the failed build"),
		"{error}"
	);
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
