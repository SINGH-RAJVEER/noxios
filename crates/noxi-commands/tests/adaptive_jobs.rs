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

/// A policy that reads only the available memory, from the file `meminfo`
/// of `dir`.
fn short_memory(dir: &Path) -> String {
	let d = dir.display();
	format!("meminfo={d}/meminfo,psi={d}/no-psi,load=off,cgroup=none,reserve=1G")
}

/// Replace a pressure file whole, so that nobody reads half of it.
fn write_psi(path: &Path, avg10: f64, total: u64) {
	let temporary = path.with_extension("new");
	fs::write(
		&temporary,
		format!(
			"some avg10={avg10:.2} avg60=0.00 avg300=0.00 total={total}\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n"
		),
	)
	.unwrap();
	fs::rename(&temporary, path).unwrap();
}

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
			"echo $NIX_BUILD_CORES > {d}/first-cores; touch {d}/first-started; i=0; while [ ! -e {d}/release ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done; touch {d}/first-done; echo > $out"
		);
		let order = |file: &str| {
			format!(
				"echo $NIX_BUILD_CORES > {d}/{file}-cores; if [ -e {d}/first-done ]; then echo after > {d}/{file}; else echo during > {d}/{file}; fi"
			)
		};
		// What a builder has to set to call Nix itself.
		let env = format!(
			"HOME={d}/home NIX_STORE_DIR={d}/store NIX_STATE_DIR={d}/var NIX_LOG_DIR={d}/log NIX_CONF_DIR={d}/etc NIX_REMOTE= NOXI_ADAPTIVE_JOBS={}",
			short_memory(dir.path())
		);
		let expr = format!(
			r#"let
	mk = name: script: derivation {{ inherit name; system = "x86_64-linux"; builder = "{bb}/bin/sh"; PATH = "{bb}/bin"; args = [ "-c" script ]; }};
in rec {{
	first = mk "a-first" "{wait}";
	second = mk "second" "{second}; echo > $out";
	other = mk "other" "touch {d}/other-started; i=0; while [ ! -e {d}/release-other ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done; echo > $out";
	other2 = mk "other2" "touch {d}/other2-started; i=0; while [ ! -e {d}/release ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done; echo > $out";
	last = mk "z-last" "{last}; echo > $out";
	alloc = mk "alloc" "dd if=/dev/zero of=/dev/null bs=64M count=1 2> /dev/null; echo > $out";
	alloc2 = mk "alloc" "{alloc2}; dd if=/dev/zero of=/dev/null bs=64M count=1 2> /dev/null; echo 2 > $out";
	# Needs more than there is, says a history the test writes.
	big = mk "big" "{big}; echo > $out";
	# Calls a build that runs while it waits for it.
	outer = mk "outer" "export {env}; {nix_build} {d}/x.nix -A inner --no-out-link && echo > $out";
	inner = mk "inner" "sleep 1; echo > $out";
	recursive = derivation {{
		name = "recursive";
		system = "x86_64-linux";
		builder = "{bb}/bin/sh";
		PATH = "{bin}:{bb}/bin";
		requiredSystemFeatures = [ "recursive-nix" ];
		leaf = builtins.unsafeDiscardOutputDependency inner.drvPath;
		args = [ "-c" "nix-store -r $leaf && echo > $out" ];
	}};
	# The evaluation needs much more memory than the builder.
	evaluated = builtins.seq
		(builtins.stringLength (builtins.foldl' (s: _: s + s) "0123456789abcdef" (builtins.genList (x: x) 23)))
		(mk "evaluated" "sleep 1; echo > $out");
}}
"#,
			big = order("order-big"),
			last = order("order-last"),
			nix_build = env!("CARGO_BIN_EXE_nix-build"),
			bin = Path::new(env!("CARGO_BIN_EXE_nix"))
				.parent()
				.unwrap()
				.display(),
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
			.env("NIX_REMOTE", "");
		if !adaptive.is_empty() {
			command.env("NOXI_ADAPTIVE_JOBS", adaptive);
		}
		command
	}

	/// `nix-build` of `attrs`, running in the background.
	fn build(&self, adaptive: &str, attrs: &[&str]) -> Child {
		self.build_with(adaptive, attrs, &[], "")
	}

	fn build_with(&self, adaptive: &str, attrs: &[&str], options: &[&str], remote: &str) -> Child {
		let mut command = self.command(Path::new(env!("CARGO_BIN_EXE_nix-build")), adaptive);
		command.args(options).env("NIX_REMOTE", remote);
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

	/// What the pressure file says: the ten-second average and the total.
	fn psi(&self, avg10: f64, total: u64) {
		write_psi(&self.path("psi"), avg10, total);
	}

	/// A policy that reads only the pressure file, next to enough memory.
	fn pressure(&self) -> String {
		format!(
			"psi={},meminfo={},load=off,cgroup=none",
			self.path("psi").display(),
			self.meminfo(8192)
		)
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

/// Memory pressure holds builds back, also while the kernel does not get to
/// update what it shows: the writer pauses for longer than the scheduler
/// needs between two readings.
#[test]
fn memory_pressure_holds_builds_back() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.psi(0.0, 0);
	let (stalling, paused, done) = (
		Arc::new(AtomicBool::new(true)),
		Arc::new(AtomicBool::new(false)),
		Arc::new(AtomicBool::new(false)),
	);
	let writer = {
		let psi = fixture.path("psi");
		let (stalling, paused, done) = (stalling.clone(), paused.clone(), done.clone());
		std::thread::spawn(move || {
			let mut total = 0u64;
			while !done.load(Ordering::Relaxed) {
				if !paused.load(Ordering::Relaxed) {
					// Stalled the whole time, as the kernel shows it.
					let stalled = stalling.load(Ordering::Relaxed);
					total += if stalled { 100_000 } else { 0 };
					write_psi(&psi, if stalled { 100.0 } else { 0.0 }, total);
				}
				std::thread::sleep(Duration::from_millis(20));
			}
		})
	};
	std::thread::sleep(Duration::from_millis(300));
	let policy = fixture.pressure();
	let mut build = fixture.build(&policy, &["first", "second"]);
	fixture.wait_for("first-started", &mut build);
	for _ in 0..2 {
		std::thread::sleep(Duration::from_millis(300));
		paused.store(true, Ordering::Relaxed);
		std::thread::sleep(Duration::from_millis(600));
		paused.store(false, Ordering::Relaxed);
	}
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
	done.store(true, Ordering::Relaxed);
	writer.join().unwrap();
}

/// The ten-second average counts where the growth of the total says nothing:
/// while a stall has gaps, and after a time in which all local slots were
/// taken, so that nothing was read.
#[test]
fn pressure_that_is_not_continuous_holds_builds_back() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	// A gap lasts for the whole time here.
	fixture.psi(44.0, 5_000_000);
	let policy = fixture.pressure();
	let mut build = fixture.build(&policy, &["first", "second"]);
	fixture.wait_for("first-started", &mut build);
	std::thread::sleep(Duration::from_millis(1000));
	assert!(!fixture.path("order").exists(), "the second build started");
	fixture.psi(0.0, 5_000_000);
	fixture.wait_for("order", &mut build);
	assert_eq!(fixture.read("order"), "during");

	// Both slots are taken for five seconds without a stall, then all wait
	// for 0.4 s: 8% of that time, but 33% on average.
	let mut full = fixture.build(&policy, &["last", "other", "other2"]);
	fixture.wait_for("other-started", &mut full);
	fixture.wait_for("other2-started", &mut full);
	std::thread::sleep(Duration::from_secs(5));
	fixture.psi(33.0, 5_400_000);
	fs::write(fixture.path("release-other"), "").unwrap();
	std::thread::sleep(Duration::from_millis(1000));
	assert!(
		!fixture.path("order-last").exists(),
		"the last build started"
	);
	fixture.psi(0.0, 5_400_000);
	fixture.wait_for("order-last", &mut full);
	assert_eq!(fixture.read("order-last"), "during");
	fs::write(fixture.path("release"), "").unwrap();
	for build in [&mut build, &mut full] {
		let output = build.wait_with_output_ref();
		assert!(output.starts_with("exit status: 0"), "{output}");
	}
}

/// Reasons that alternate are reported once each.
#[test]
fn each_kind_of_reason_is_reported_once() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.meminfo(100);
	fixture.psi(0.0, 0);
	let policy = format!(
		"psi={d}/psi,meminfo={d}/meminfo,load=off,cgroup=none",
		d = fixture.dir.path().display()
	);
	let mut build = fixture.build(&policy, &["first", "second"]);
	fixture.wait_for("first-started", &mut build);
	for round in 1..=6 {
		fixture.psi(
			if round % 2 == 0 { 0.0 } else { 90.0 },
			u64::div_ceil(round, 2) * 10_000_000,
		);
		std::thread::sleep(Duration::from_millis(500));
	}
	fs::write(fixture.path("release"), "").unwrap();
	let output = build.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert_eq!(output.matches("holding back").count(), 2, "{output}");
}

/// A stopped process that holds a lock of the policy's files costs some
/// seconds once, and noxi says what it waits for.
#[test]
fn held_locks_do_not_stop_builds() {
	use noxi_store::lock::{LockType, lock_file, open_lock_file};
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.meminfo(8192);
	let policy = short_memory(fixture.dir.path());
	fs::create_dir_all(fixture.path("var/noxi")).unwrap();
	let locks: Vec<fs::File> = ["running.lock", "build-history.lock"]
		.iter()
		.map(|name| {
			let path = fixture.path("var/noxi").join(name);
			let lock = open_lock_file(&path, true).unwrap().unwrap();
			assert!(lock_file(&lock, LockType::Write, false).unwrap());
			lock
		})
		.collect();
	fs::write(fixture.path("release"), "").unwrap();
	let started = Instant::now();
	let output = fixture
		.build(&policy, &["first", "second", "alloc", "big"])
		.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert!(started.elapsed() < Duration::from_secs(60), "{output}");
	for line in [
		"noxi: waiting for another process that holds",
		"builds of other commands on this store are not counted: another process holds",
		"what builds need is not recorded: another process holds",
	] {
		assert_eq!(output.matches(line).count(), 1, "{output}");
	}
	drop(locks);
}

/// A build that is held back keeps its place, and the time it was held, while
/// another process holds the lock of its output.
#[test]
fn a_locked_output_does_not_lose_the_place() {
	use noxi_store::lock::{LockType, lock_file, open_lock_file};
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.meminfo(100);
	let policy = short_memory(fixture.dir.path());
	let tool = |name: &str, args: &[&str]| {
		let program = Path::new(env!("CARGO_BIN_EXE_nix")).with_file_name(name);
		let output = fixture.command(&program, "").args(args).output().unwrap();
		assert!(output.status.success(), "{output:?}");
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	};
	let drv = tool("nix-instantiate", &["x.nix", "-A", "second"]);
	let out = tool("nix-store", &["--query", "--outputs", &drv]);

	let program = Path::new(env!("CARGO_BIN_EXE_nix-build"));
	let mut build = fixture
		.command(program, &policy)
		.args(["--option", "build-poll-interval", "1", "--no-out-link"])
		.args(["x.nix", "-A", "first", "-A", "second"])
		.stdout(Stdio::null())
		.stderr(fs::File::create(fixture.path("stderr")).unwrap())
		.spawn()
		.unwrap();
	let log = || fs::read_to_string(fixture.path("stderr")).unwrap();
	let deadline = Instant::now() + Duration::from_secs(60);
	while !log().contains("noxi: holding back") {
		assert!(Instant::now() < deadline, "{}", log());
		std::thread::sleep(Duration::from_millis(20));
	}
	// A held build has no lock. It tries this one every second.
	let lock = open_lock_file(Path::new(&format!("{out}.lock")), true)
		.unwrap()
		.unwrap();
	while !lock_file(&lock, LockType::Write, false).unwrap() {
		assert!(Instant::now() < deadline, "{}", log());
		std::thread::sleep(Duration::from_millis(1));
	}
	std::thread::sleep(Duration::from_secs(3));
	drop(lock);
	std::thread::sleep(Duration::from_millis(1500));
	fs::write(fixture.path("release"), "").unwrap();
	assert!(build.wait().unwrap().success(), "{}", log());
	let log = log();
	assert_eq!(log.matches("noxi: holding back").count(), 1, "{log}");
	let held: f64 = log
		.split_once("after holding it back for ")
		.and_then(|(_, rest)| rest.split(' ').next()?.parse().ok())
		.unwrap_or_else(|| panic!("{log}"));
	assert!(held >= 4.5, "{log}");
}

/// Whether another build starts is unknown if the running builds are, unless
/// the readings alone hold it.
#[test]
fn unknown_running_builds_make_the_decision_unknown() {
	use std::os::unix::fs::PermissionsExt;
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.meminfo(8192);
	let policy = short_memory(fixture.dir.path());
	fs::create_dir_all(fixture.path("var/noxi")).unwrap();
	let lock = fixture.path("var/noxi/running.lock");
	fs::write(&lock, "").unwrap();
	fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap();
	if fs::File::open(&lock).is_ok() {
		eprintln!("skipping: root reads every file");
		return;
	}
	let report = |args: &[&str]| {
		let output = fixture.noxi(&policy, args);
		assert!(output.status.success());
		String::from_utf8_lossy(&output.stdout).into_owned()
	};
	let another = || -> Value {
		serde_json::from_str::<Value>(&report(&["build-load", "--json"])).unwrap()["anotherBuild"]
			.clone()
	};
	assert_eq!(
		another(),
		serde_json::json!({ "starts": null, "reason": null })
	);
	let text = report(&["build-load"]);
	assert!(
		text.contains("Whether another build would start next to running ones is unknown"),
		"{text}"
	);
	fixture.meminfo(100);
	let another = another();
	assert_eq!(another["starts"], false, "{another}");
	assert!(
		another["reason"]
			.as_str()
			.unwrap()
			.contains("what the running builds will still take is unknown"),
		"{another}"
	);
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
		"meminfo={},psi={},load=off,cgroup=none,reserve=1G,unmeasured=0",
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

/// A build that does not fit is passed by a later one that does, but only
/// for `pass-for` seconds.
#[test]
fn a_build_that_fits_passes_one_that_does_not_for_a_while() {
	for (pass_for, order) in [(60, "during"), (0, "after")] {
		let Some(fixture) = Fixture::new() else {
			return;
		};
		fixture.meminfo(2048);
		fs::create_dir_all(fixture.path("var/noxi")).unwrap();
		fs::write(
			fixture.path("var/noxi/build-history.json"),
			format!(
				"{{\"version\": 1, \"derivations\": {{\"big\": {{\"builds\": 1, \"peakBytes\": [{}]}}}}}}",
				4096 * MIB
			),
		)
		.unwrap();
		let policy = format!(
			"{},unmeasured=64M,pass-for={pass_for}",
			short_memory(fixture.dir.path())
		);
		let mut build = fixture.build(&policy, &["first", "big", "second"]);
		fixture.wait_for("first-started", &mut build);
		if order == "during" {
			fixture.wait_for("order", &mut build);
		} else {
			std::thread::sleep(Duration::from_millis(1500));
		}
		assert!(!fixture.path("order-big").exists(), "the big build started");
		fs::write(fixture.path("release"), "").unwrap();
		let output = build.wait_with_output_ref();
		assert!(output.starts_with("exit status: 0"), "{output}");
		assert_eq!(fixture.read("order"), order, "{output}");
		// It runs alone although it does not fit then either.
		assert_eq!(fixture.read("order-big"), "after", "{output}");
		assert!(
			output.contains("-big.drv': 2048 MiB of memory are available")
				&& output.contains("'big' needed 4096 MiB before"),
			"{output}"
		);
	}
}

/// The builds of other commands and of other clients of a daemon count, but
/// a command does not wait for them without end.
#[test]
fn builds_of_other_commands_on_the_store_count() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.meminfo(100);
	let policy = short_memory(fixture.dir.path());
	std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_nix"), fixture.path("bin/nix-daemon")).unwrap();
	// The clients do not set the variable, their daemon does.
	let socket = fixture.path("socket");
	let mut daemon = fixture
		.command(&fixture.path("bin/nix-daemon"), &policy)
		.env("NIX_DAEMON_SOCKET_PATH", &socket)
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();
	let remote = format!("unix://{}", socket.display());
	fixture.wait_for("socket", &mut daemon);
	let mut first = fixture.build_with("", &["first"], &[], &remote);
	fixture.wait_for("first-started", &mut first);
	let mut second = fixture.build_with("", &["second"], &[], &remote);
	std::thread::sleep(Duration::from_millis(1500));
	assert!(!fixture.path("order").exists(), "the second build started");
	let report = fixture.noxi(&policy, &["build-load", "--json"]);
	let json: Value = serde_json::from_slice(&report.stdout).unwrap();
	assert_eq!(json["runningBuilds"][0]["name"], "a-first", "{json}");
	assert_eq!(json["runningBuilds"][1], Value::Null, "{json}");
	assert_eq!(json["anotherBuild"]["starts"], false, "{json}");

	// A command next to the daemon waits as well, for a second here.
	let mut third = fixture.build(&format!("{policy},others-wait=1"), &["big"]);
	fixture.wait_for("order-big", &mut third);
	assert_eq!(fixture.read("order-big"), "during");
	let output = third.wait_with_output_ref();
	assert!(
		output.contains("; one build of another command runs on this store")
			&& output.contains("after holding it back for"),
		"{output}"
	);
	assert!(!fixture.path("order").exists(), "the second build started");

	// A command that finds the outputs made by another one stops waiting.
	let mut held = fixture.build_with(
		&policy,
		&["inner"],
		&["--option", "build-poll-interval", "1"],
		"",
	);
	std::thread::sleep(Duration::from_millis(1000));
	assert!(held.try_wait().unwrap().is_none(), "the held build started");
	let other = fixture.build("", &["inner"]).wait_with_output_ref();
	assert!(other.starts_with("exit status: 0"), "{other}");
	let output = held.wait_with_output_ref();
	assert!(output.starts_with("exit status: 0"), "{output}");
	assert!(output.contains("holding back"), "{output}");
	assert!(!output.contains("building '"), "{output}");
	assert!(!fixture.path("first-done").exists());

	fs::write(fixture.path("release"), "").unwrap();
	for build in [&mut first, &mut second] {
		let output = build.wait_with_output_ref();
		assert!(output.starts_with("exit status: 0"), "{output}");
	}
	assert_eq!(fixture.read("order"), "after");
	let _ = daemon.kill();
	let _ = daemon.wait();
}

/// A build that a running builder waits for is not held back for that
/// builder's sake, whether it calls Nix itself or through recursive Nix.
#[test]
fn builds_called_by_a_builder_do_not_wait_for_it() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	fixture.meminfo(100);
	let policy = short_memory(fixture.dir.path());
	for (attr, options) in [
		("outer", &[][..]),
		(
			"recursive",
			&[
				"--extra-experimental-features",
				"recursive-nix",
				"--max-jobs",
				"1",
			],
		),
	] {
		if attr == "recursive" {
			let inner = fixture
				.command(Path::new("bash"), "")
				.args([
					"-c",
					"nix_store=$0; $nix_store --delete $NIX_STORE_DIR/*-inner",
				])
				.arg(Path::new(env!("CARGO_BIN_EXE_nix")).with_file_name("nix-store"))
				.output()
				.unwrap();
			assert!(
				inner.status.success(),
				"{}",
				String::from_utf8_lossy(&inner.stderr)
			);
		}
		let started = Instant::now();
		let output = fixture
			.build_with(&policy, &[attr], options, "")
			.wait_with_output_ref();
		assert!(output.starts_with("exit status: 0"), "{output}");
		// Not after `others-wait`, which is five minutes.
		assert!(started.elapsed() < Duration::from_secs(120), "{output}");
		assert!(!output.contains("holding back"), "{output}");
	}
}

/// A build that starts next to another gets fewer cores, never more than
/// `cores`, and is the same derivation with the same output. Without the
/// variable nothing changes and nothing is written.
#[test]
fn builds_that_start_next_to_others_get_fewer_cores() {
	let mut outputs = Vec::new();
	for (policy, options, share) in [
		(Some(""), &[][..], true),
		(Some(",cores=off"), &[], false),
		(Some(""), &["--cores", "1"], false),
		(None, &[], false),
	] {
		let Some(fixture) = Fixture::new() else {
			return;
		};
		fixture.meminfo(8192);
		let policy = policy.map_or(String::new(), |more| {
			short_memory(fixture.dir.path()) + more
		});
		let mut build = fixture.build_with(&policy, &["first", "second"], options, "");
		fixture.wait_for("first-started", &mut build);
		fixture.wait_for("order", &mut build);
		fs::write(fixture.path("release"), "").unwrap();
		let output = build.wait_with_output_ref();
		assert!(output.starts_with("exit status: 0"), "{output}");
		let cores = |file: &str| fixture.read(file).parse::<u32>().unwrap();
		let alone = cores("first-cores");
		if !options.is_empty() {
			assert_eq!(alone, 1);
		}
		let expected = if share { (alone / 2).max(1) } else { alone };
		assert_eq!(cores("order-cores"), expected, "{output}");
		if policy.is_empty() {
			assert!(!output.contains("noxi:"), "{output}");
			assert!(!fixture.path("var/noxi").exists());
		}
		// The derivation is what evaluation makes of it without the
		// variable; its path names the output's.
		let drv = fixture
			.command(
				&Path::new(env!("CARGO_BIN_EXE_nix")).with_file_name("nix-instantiate"),
				"",
			)
			.args(["x.nix", "-A", "second"])
			.output()
			.unwrap();
		let drv = String::from_utf8_lossy(&drv.stdout).trim().to_owned();
		assert!(output.contains(&format!("building '{drv}'")), "{output}");
		outputs.push(output);
	}
	assert_eq!(outputs.len(), 4);
}

/// The peak of a build is its own, not that of the evaluation the command
/// did before it.
#[test]
fn the_memory_of_the_evaluation_is_not_the_builds() {
	let Some(fixture) = Fixture::new() else {
		return;
	};
	let output = fixture.noxi("1", &["build", "-f", "x.nix", "evaluated", "--no-link"]);
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	let json: Value =
		serde_json::from_slice(&fixture.noxi("1", &["build-load", "--json"]).stdout).unwrap();
	let entry = &json["history"][0];
	assert_eq!(entry["name"], "evaluated", "{json}");
	assert!(entry["peakBytes"].as_u64().unwrap() < 32 * MIB, "{json}");
}
