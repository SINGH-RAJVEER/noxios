//! noxi's adaptive scheduling of local builds (`NOXI_ADAPTIVE_JOBS`), with
//! real builds of derivations that wait for each other and allocate memory.
//!
//! The pressure sources are files of the test, which it changes while the
//! builds run, so that the machine's own state does not decide the result;
//! one test reads the real `/proc` sources. Builds are unsandboxed in a
//! store below a temporary directory, so that builders see the files that
//! order them. The busybox comes from `NOXI_TEST_BUSYBOX`, else
//! `target/test-busybox`; without it the tests print a notice and return.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

fn busybox() -> Option<PathBuf> {
	let dir = std::env::var_os("NOXI_TEST_BUSYBOX")
		.map(PathBuf::from)
		.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-busybox"));
	let dir = fs::canonicalize(&dir)
		.ok()
		.filter(|dir| dir.join("bin/busybox").exists());
	if dir.is_none() {
		eprintln!("skipping: no busybox");
	}
	dir
}

const MIB: u64 = 1024 * 1024;

struct Fixture {
	dir: noxi_test_support::TempDir,
}

impl Fixture {
	fn new() -> Option<Self> {
		let busybox = busybox()?;
		let dir = noxi_test_support::tempdir().unwrap();
		fs::create_dir_all(dir.path().join("etc")).unwrap();
		fs::create_dir_all(dir.path().join("bin")).unwrap();
		fs::write(
			dir.path().join("etc/nix.conf"),
			"experimental-features = nix-command\nsandbox = false\nbuild-users-group =\nsubstituters =\nmax-jobs = 2\n",
		)
		.unwrap();
		std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nix"), dir.path().join("bin/noxi")).unwrap();
		let d = dir.path().display();
		let bb = busybox.display();
		// `a-first` waits for `release`; the others record whether it had
		// finished when they started.
		let wait = format!(
			"touch {d}/first-started; i=0; while [ ! -e {d}/release ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done; touch {d}/first-done; echo > $out"
		);
		let order = |file: &str| {
			format!(
				"if [ -e {d}/first-done ]; then echo after > {d}/{file}; else echo during > {d}/{file}; fi"
			)
		};
		let expr = format!(
			r#"let
	mk = name: script: derivation {{ inherit name; system = "x86_64-linux"; builder = "{bb}/bin/sh"; PATH = "{bb}/bin"; args = [ "-c" script ]; }};
in {{
	first = mk "a-first" "{wait}";
	second = mk "second" "{second}; echo > $out";
	alloc = mk "alloc" "dd if=/dev/zero of=/dev/null bs=64M count=1 2> /dev/null; echo > $out";
	alloc2 = mk "alloc" "{alloc2}; dd if=/dev/zero of=/dev/null bs=64M count=1 2> /dev/null; echo 2 > $out";
}}
"#,
			second = order("order"),
			alloc2 = order("order2"),
		);
		fs::write(dir.path().join("x.nix"), expr).unwrap();
		Some(Self { dir })
	}

	fn path(&self, name: &str) -> PathBuf {
		self.dir.path().join(name)
	}

	fn command(&self, program: &Path, adaptive: &str) -> Command {
		let mut command = Command::new(program);
		command
			.current_dir(self.dir.path())
			.env_clear()
			.env("HOME", self.path("home"))
			.env("PATH", "/run/current-system/sw/bin:/usr/bin:/bin")
			.env("NIX_STORE_DIR", self.path("store"))
			.env("NIX_STATE_DIR", self.path("var"))
			.env("NIX_LOG_DIR", self.path("log"))
			.env("NIX_CONF_DIR", self.path("etc"))
			.env("NIX_REMOTE", "")
			.env("NOXI_ADAPTIVE_JOBS", adaptive);
		command
	}

	/// `nix-build` of `attrs`, running in the background.
	fn build(&self, adaptive: &str, attrs: &[&str]) -> Child {
		let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_nix-build")), adaptive);
		command.arg("x.nix").arg("--no-out-link");
		for attr in attrs {
			command.args(["-A", attr]);
		}
		command
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.spawn()
			.unwrap()
	}

	fn noxi(&self, adaptive: &str, args: &[&str]) -> Output {
		self.command(&self.path("bin/noxi"), adaptive)
			.args(args)
			.output()
			.unwrap()
	}

	/// Wait up to a minute for the file `name`.
	#[track_caller]
	fn wait_for(&self, name: &str, build: &mut Child) {
		let deadline = Instant::now() + Duration::from_secs(60);
		while !self.path(name).exists() {
			if Instant::now() > deadline || build.try_wait().unwrap().is_some() {
				let _ = build.kill();
				let output = build.wait_with_output_ref();
				panic!("{name} did not appear\n{output}");
			}
			std::thread::sleep(Duration::from_millis(50));
		}
	}

	fn read(&self, name: &str) -> String {
		fs::read_to_string(self.path(name))
			.unwrap_or_default()
			.trim()
			.to_owned()
	}

	fn meminfo(&self, available_mib: u64) -> String {
		let path = self.path("meminfo");
		fs::write(
			&path,
			format!(
				"MemTotal:       16777216 kB\nMemFree:          100000 kB\nMemAvailable:   {} kB\n",
				available_mib * 1024
			),
		)
		.unwrap();
		path.display().to_string()
	}
}

trait Finish {
	fn wait_with_output_ref(&mut self) -> String;
}

impl Finish for Child {
	fn wait_with_output_ref(&mut self) -> String {
		use std::io::Read;
		let status = self.wait().unwrap();
		let (mut out, mut err) = (String::new(), String::new());
		if let Some(stdout) = &mut self.stdout {
			let _ = stdout.read_to_string(&mut out);
		}
		if let Some(stderr) = &mut self.stderr {
			let _ = stderr.read_to_string(&mut err);
		}
		format!("{status}\nstdout:\n{out}\nstderr:\n{err}")
	}
}

/// A build waits while memory is short, and starts once it is not, while
/// the build next to it still runs.
#[test]
fn builds_wait_while_memory_is_short_and_start_once_it_is_not() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	let meminfo = fixture.meminfo(100);
	let policy = format!(
		"meminfo={meminfo},psi={},load=off,cgroup=none,reserve=1G",
		fixture.path("no-psi").display()
	);
	let mut build = fixture.build(&policy, &["first", "second"]);
	fixture.wait_for("first-started", &mut build);
	std::thread::sleep(Duration::from_millis(1500));
	assert!(!fixture.path("order").exists(), "the second build started");
	fixture.meminfo(8192);
	fixture.wait_for("order", &mut build);
	assert_eq!(fixture.read("order"), "during");
	fs::write(fixture.path("release"), "").unwrap();
	let output = build.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert!(
		output.contains("noxi: holding back '")
			&& output.contains("-second.drv': 100 MiB of memory are available"),
		"{output}"
	);
	assert!(output.contains("after holding it back for"), "{output}");
	// The missing pressure file is reported once, and the other sources used.
	assert_eq!(
		output
			.lines()
			.filter(|line| line.contains("no-psi"))
			.count(),
		1,
		"{output}"
	);
}

/// Memory pressure, from the growth of the stall total, holds builds back.
#[test]
fn memory_pressure_holds_builds_back() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	let psi = fixture.path("psi");
	let stalling = Arc::new(AtomicBool::new(true));
	let writer = {
		let (psi, stalling) = (psi.clone(), stalling.clone());
		std::thread::spawn(move || {
			let mut total = 0u64;
			for _ in 0..1200 {
				// Stalled the whole time, as the kernel shows it: the first
				// reading has only the average, later ones the growth.
				let avg10 = if stalling.load(Ordering::Relaxed) {
					total += 100_000;
					100
				} else {
					0
				};
				let text = format!(
					"some avg10={avg10}.00 avg60=0.00 avg300=0.00 total={total}\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
				);
				let temporary = psi.with_extension("new");
				fs::write(&temporary, text).unwrap();
				fs::rename(&temporary, &psi).unwrap();
				std::thread::sleep(Duration::from_millis(100));
			}
		})
	};
	std::thread::sleep(Duration::from_millis(300));
	let policy = format!(
		"psi={},meminfo={},load=off,cgroup=none",
		psi.display(),
		fixture.meminfo(8192)
	);
	let mut build = fixture.build(&policy, &["first", "second"]);
	fixture.wait_for("first-started", &mut build);
	std::thread::sleep(Duration::from_millis(1500));
	assert!(!fixture.path("order").exists(), "the second build started");
	stalling.store(false, Ordering::Relaxed);
	fixture.wait_for("order", &mut build);
	assert_eq!(fixture.read("order"), "during");
	fs::write(fixture.path("release"), "").unwrap();
	let output = build.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert!(
		output.contains("memory pressure is 100.0%, above 10%"),
		"{output}"
	);
	drop(writer);
}

/// The peak memory of a build is recorded, and a later build of the same
/// derivation name waits until the memory it needed is there.
#[test]
fn measured_memory_holds_back_builds_that_need_it() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	let output = fixture.build("1", &["alloc"]).wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	let report = fixture.noxi("1", &["build-load", "--json", "--history"]);
	let json: Value = serde_json::from_slice(&report.stdout).unwrap_or_else(|_| {
		panic!("{}", String::from_utf8_lossy(&report.stderr));
	});
	assert_eq!(json["enabled"], true, "{json}");
	let alloc = json["history"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["name"] == "alloc")
		.unwrap_or_else(|| panic!("{json}"));
	let peak = alloc["peakBytes"].as_u64().unwrap();
	assert!((60 * MIB..512 * MIB).contains(&peak), "{json}");
	assert_eq!(alloc["builds"], 1);
	// The real sources of this machine can be read.
	assert!(
		json["readings"]["memory"]["availableBytes"]
			.as_u64()
			.unwrap()
			> 0,
		"{json}"
	);
	assert!(
		json["readings"]["memoryPressure"][0]["percent"].is_number(),
		"{json}"
	);
	let text = fixture.noxi("1", &["build-load", "--history"]);
	let text = String::from_utf8_lossy(&text.stdout);
	assert!(text.contains("Adaptive scheduling: enabled"), "{text}");
	assert!(text.contains("alloc: peak "), "{text}");

	// 40 MiB above the reserve: enough for a build nobody measured, not
	// for one that needed 64 MiB.
	let policy = format!(
		"meminfo={},psi={},load=off,cgroup=none,reserve=1G",
		fixture.meminfo(1024 + 40),
		fixture.path("no-psi").display()
	);
	let mut build = fixture.build(&policy, &["first", "alloc2"]);
	fixture.wait_for("first-started", &mut build);
	std::thread::sleep(Duration::from_millis(1500));
	assert!(
		!fixture.path("order2").exists(),
		"the measured build started"
	);
	fs::write(fixture.path("release"), "").unwrap();
	let output = build.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert_eq!(fixture.read("order2"), "after");
	assert!(output.contains("'alloc' needed "), "{output}");
	// It started once nothing else ran, which is reported too.
	assert!(output.contains("after holding it back for"), "{output}");
	let json: Value =
		serde_json::from_slice(&fixture.noxi("1", &["build-load", "--json"]).stdout).unwrap();
	let alloc = json["history"]
		.as_array()
		.unwrap()
		.iter()
		.find(|entry| entry["name"] == "alloc")
		.unwrap();
	assert_eq!(alloc["builds"], 2, "{json}");
}

/// Without readable sources, or with an invalid value, the static limit
/// applies, and noxi says so.
#[test]
fn unreadable_sources_fall_back_to_the_static_limit() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	let policy =
		"psi=/nonexistent/psi,meminfo=/nonexistent/meminfo,load=off,cgroup=/nonexistent/cgroup";
	let mut build = fixture.build(policy, &["first", "second"]);
	fixture.wait_for("first-started", &mut build);
	// Both run at once, as max-jobs allows.
	fixture.wait_for("order", &mut build);
	assert_eq!(fixture.read("order"), "during");
	fs::write(fixture.path("release"), "").unwrap();
	let output = build.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert!(
		output.contains("cannot read '/nonexistent/psi'"),
		"{output}"
	);
	assert!(
		output.contains("cannot read '/nonexistent/cgroup/memory.pressure'"),
		"{output}"
	);
	assert!(
		output.contains("no pressure source can be read; using the static max-jobs limit"),
		"{output}"
	);
	let report = fixture.noxi(policy, &["build-load", "--json"]);
	let json: Value = serde_json::from_slice(&report.stdout).unwrap();
	assert_eq!(json["staticLimitsOnly"], true, "{json}");
	assert_eq!(json["anotherBuild"]["starts"], true, "{json}");

	for file in ["first-started", "first-done", "release", "order"] {
		let _ = fs::remove_file(fixture.path(file));
	}
	fs::write(
		fixture.path("x.nix"),
		fs::read_to_string(fixture.path("x.nix"))
			.unwrap()
			.replace("\"a-first\"", "\"a-first-again\"")
			.replace("\"second\"", "\"second-again\""),
	)
	.unwrap();
	let mut build = fixture.build("speed=3", &["first", "second"]);
	fixture.wait_for("order", &mut build);
	assert_eq!(fixture.read("order"), "during");
	fs::write(fixture.path("release"), "").unwrap();
	let output = build.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert!(
		output.contains(
			"ignoring NOXI_ADAPTIVE_JOBS: unknown key 'speed'; using the static max-jobs limit"
		),
		"{output}"
	);
	let report = fixture.noxi("speed=3", &["build-load"]);
	assert_eq!(report.status.code(), Some(1));
	assert!(String::from_utf8_lossy(&report.stdout).contains("is invalid (unknown key 'speed')"));
}
