//! The task runner behind `noxi env up` and `noxi env task`, through the real
//! executable and a hand-written devenv task graph.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn script(directory: &Path, name: &str, body: &str) -> String {
	let path = directory.join(name);
	std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
	std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
	path.to_str().unwrap().to_owned()
}

fn supervise(root: &Path, graph: &Value, args: &[&str]) -> Command {
	let file = root.join("tasks.json");
	std::fs::write(&file, graph.to_string()).unwrap();
	let mut command = Command::new(env!("CARGO_BIN_EXE_noxi"));
	command
		.args(["env", "__supervise"])
		.args(args)
		.env("DEVENV_TASK_FILE", file)
		.env("DEVENV_ROOT", root)
		.current_dir(root)
		.stdin(Stdio::null());
	command
}

fn run(root: &Path, graph: &Value, args: &[&str]) -> Output {
	supervise(root, graph, args).output().unwrap()
}

#[test]
fn starts_setup_then_processes_in_readiness_order() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	let setup = script(root, "setup", "echo setup >> order");
	let server = script(root, "server", "echo server >> order; touch up; sleep 1");
	let client = script(root, "client", "test -f up && echo client >> order");
	let graph = json!([
		{ "name": "db:setup", "type": "oneshot", "command": setup },
		{
			"name": "devenv:processes:server", "type": "process", "command": server,
			"after": ["db:setup"],
			"process": { "ready": { "exec": "test -f up", "period": 0 } },
		},
		{
			"name": "devenv:processes:client", "type": "process", "command": client,
			"after": ["devenv:processes:server"],
		},
	]);

	let output = run(root, &graph, &["up"]);
	assert!(output.status.success(), "{output:?}");
	assert_eq!(
		std::fs::read_to_string(root.join("order")).unwrap(),
		"setup\nserver\nclient\n"
	);
	let log = String::from_utf8_lossy(&output.stderr);
	assert!(log.contains("server is ready"), "{log}");
}

#[test]
fn a_failed_dependency_stops_the_run_and_cycles_are_refused() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	let fail = script(root, "fail", "echo broken; exit 3");
	let never = script(root, "never", "touch ran");
	let graph = json!([
		{ "name": "build", "type": "oneshot", "command": fail },
		{ "name": "test", "type": "oneshot", "command": never, "after": ["build"] },
	]);
	let output = run(root, &graph, &["task", "test"]);
	assert_eq!(output.status.code(), Some(1), "{output:?}");
	assert!(String::from_utf8_lossy(&output.stdout).contains("build | broken"));
	assert!(!root.join("ran").exists());

	let graph = json!([
		{ "name": "a", "type": "oneshot", "after": ["b"] },
		{ "name": "b", "type": "oneshot", "after": ["a"] },
	]);
	let output = run(root, &graph, &["task", "a"]);
	assert!(!output.status.success(), "{output:?}");
	assert!(String::from_utf8_lossy(&output.stderr).contains("dependency cycle"));
}

#[test]
fn an_interrupt_stops_the_process_group() {
	let directory = tempfile::tempdir().unwrap();
	let root = directory.path();
	let server = script(root, "server", "sleep 60 & echo $! > child; wait");
	let graph = json!([
		{ "name": "devenv:processes:server", "type": "process", "command": server },
	]);
	let mut supervisor = supervise(root, &graph, &["up"])
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();

	let deadline = Instant::now() + Duration::from_secs(20);
	let child = loop {
		let pid = std::fs::read_to_string(root.join("child")).unwrap_or_default();
		if pid.ends_with('\n') {
			break pid.trim().parse::<i32>().unwrap();
		}
		assert!(Instant::now() < deadline, "the process never started");
		std::thread::sleep(Duration::from_millis(20));
	};
	// SAFETY: signals the supervisor this test started.
	unsafe { libc::kill(supervisor.id() as i32, libc::SIGTERM) };
	assert_eq!(supervisor.wait().unwrap().code(), Some(130));
	// The killed grandchild is reaped by its new parent; wait for that.
	while std::fs::read_to_string(format!("/proc/{child}/stat"))
		.is_ok_and(|stat| !stat.contains(") Z "))
	{
		assert!(Instant::now() < deadline, "the descendant survived");
		std::thread::sleep(Duration::from_millis(20));
	}
}
