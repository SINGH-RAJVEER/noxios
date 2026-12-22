//! `noxi env up` and `noxi env task`: run the tasks and processes of a devenv
//! project.
//!
//! devenv's Nix modules describe both as one task graph, a JSON file named by
//! `DEVENV_TASK_FILE` in the development shell. This runs that graph in the
//! foreground, inside the shell, with the dependency, readiness, restart and
//! shutdown meanings of devenv's options. It is not devenv's runtime.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cli::Failure;

const PREFIX: &str = "devenv:processes:";
const ENTER_SHELL: &str = "devenv:enterShell";
const TICK: Duration = Duration::from_millis(50);

static SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn interrupt(_signal: libc::c_int) {
	SIGNALS.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum When {
	Started,
	Ready,
	Succeeded,
	Completed,
}

struct Probe {
	exec: Option<String>,
	http: Option<(String, u16, String)>,
	delay: Duration,
	period: Duration,
	probe_timeout: Duration,
	deadline: Option<Duration>,
	successes: u64,
	failures: u64,
}

struct Restart {
	on: String,
	max: Option<u64>,
	window: Option<Duration>,
}

struct Task {
	name: String,
	process: bool,
	command: Option<String>,
	status: Option<String>,
	env: Vec<(String, String)>,
	cwd: Option<String>,
	input: Option<String>,
	probe: Option<Probe>,
	restart: Restart,
	signal: i32,
	grace: Duration,
	auto_start: bool,
	after: Vec<String>,
	before: Vec<String>,
	wanted_by: Vec<String>,
	/// Options this supervisor cannot honour: the task is refused if selected.
	refused: Vec<&'static str>,
	ignored: Vec<&'static str>,
}

#[derive(Default)]
struct Health {
	next: Option<Instant>,
	running: Option<(Child, Instant)>,
	good: u64,
	bad: u64,
	was_ready: bool,
}

enum State {
	Pending,
	/// Waiting before a restart.
	Backoff(Instant),
	Running {
		child: Child,
		since: Instant,
		ready: bool,
		health: Health,
	},
	Done(bool),
	Blocked,
}

struct Node {
	task: Task,
	/// Indexes of the tasks this one waits for.
	needs: Vec<(usize, When)>,
	state: State,
	started: bool,
	restarts: VecDeque<Instant>,
}

fn strings(value: &Value) -> Vec<String> {
	value
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.map(str::to_owned)
		.collect()
}

fn seconds(value: &Value, default: u64) -> Duration {
	Duration::from_secs(value.as_u64().unwrap_or(default))
}

fn parse(value: &Value) -> Result<Task, String> {
	let name = value["name"].as_str().ok_or("a task has no name")?;
	let process = value["type"] == "process";
	let options = &value["process"];
	let mut refused = Vec::new();
	let mut ignored = Vec::new();
	let ready = &options["ready"];
	let mut probe = None;
	if process && ready.is_object() {
		if ready["notify"] == true {
			refused.push("ready.notify");
		}
		let get = &ready["http"]["get"];
		let http = if get.is_object() {
			if get["scheme"]
				.as_str()
				.is_some_and(|scheme| scheme != "http")
			{
				refused.push("ready.http.get.scheme other than http");
			}
			let port = get["port"]
				.as_u64()
				.and_then(|port| u16::try_from(port).ok())
				.ok_or_else(|| format!("task '{name}': invalid readiness port"))?;
			Some((
				get["host"].as_str().unwrap_or("127.0.0.1").to_owned(),
				port,
				get["path"].as_str().unwrap_or("/").to_owned(),
			))
		} else {
			None
		};
		let exec = ready["exec"].as_str().map(str::to_owned);
		if exec.is_some() || http.is_some() {
			probe = Some(Probe {
				exec,
				http,
				delay: seconds(&ready["initial_delay"], 0),
				period: seconds(&ready["period"], 10).max(TICK),
				probe_timeout: seconds(&ready["probe_timeout"], 1).max(TICK),
				deadline: ready["timeout"].as_u64().map(Duration::from_secs),
				successes: ready["success_threshold"].as_u64().unwrap_or(1).max(1),
				failures: ready["failure_threshold"].as_u64().unwrap_or(3).max(1),
			});
		}
	}
	if process {
		if options["listen"]
			.as_array()
			.is_some_and(|list| !list.is_empty())
		{
			refused.push("listen");
		}
		if options["linux"]["capabilities"]
			.as_array()
			.is_some_and(|list| !list.is_empty())
		{
			refused.push("linux.capabilities");
		}
		if options["watch"]["paths"]
			.as_array()
			.is_some_and(|list| !list.is_empty())
		{
			ignored.push("watch");
		}
		if options["watchdog"].is_object() {
			ignored.push("watchdog");
		}
	}
	if value["exec_if_modified"]
		.as_array()
		.is_some_and(|list| !list.is_empty())
	{
		ignored.push("execIfModified");
	}
	let restart = &options["restart"];
	Ok(Task {
		name: name.to_owned(),
		process,
		command: value["command"].as_str().map(str::to_owned),
		status: value["status"].as_str().map(str::to_owned),
		env: value["env"]
			.as_object()
			.into_iter()
			.flatten()
			.filter_map(|(key, value)| Some((key.clone(), value.as_str()?.to_owned())))
			.collect(),
		cwd: value["cwd"].as_str().map(str::to_owned),
		input: value["input"]
			.as_object()
			.filter(|input| !input.is_empty())
			.map(|_| value["input"].to_string()),
		probe,
		restart: Restart {
			on: restart["on"].as_str().unwrap_or("on_failure").to_owned(),
			// An absent limit means five; an explicit null means no limit.
			max: match restart.get("max") {
				Some(Value::Null) => None,
				Some(max) => max.as_u64(),
				None => Some(5),
			},
			window: restart["window"].as_u64().map(Duration::from_secs),
		},
		signal: options["shutdown"]["signal"]
			.as_i64()
			.and_then(|signal| i32::try_from(signal).ok())
			.unwrap_or(libc::SIGTERM),
		grace: seconds(&options["shutdown"]["grace"], 5),
		auto_start: options["start"]["enable"] != false,
		after: strings(&value["after"]),
		before: strings(&value["before"]),
		wanted_by: strings(&value["wanted_by"]),
		refused,
		ignored,
	})
}

/// `name@when`, with devenv's default for the kind of task waited for.
fn dependency(spec: &str, tasks: &BTreeMap<String, Task>) -> Result<(String, When), String> {
	let (name, suffix) = match spec.rsplit_once('@') {
		Some((name, suffix)) => (name, Some(suffix)),
		None => (spec, None),
	};
	let task = tasks
		.get(name)
		.ok_or_else(|| format!("unknown task '{name}' in a dependency"))?;
	let when = match suffix {
		Some("started") => When::Started,
		Some("ready") => When::Ready,
		Some("succeeded") => When::Succeeded,
		Some("completed") => When::Completed,
		Some(other) => return Err(format!("unknown dependency suffix '@{other}' in '{spec}'")),
		None if task.process => When::Ready,
		None => When::Succeeded,
	};
	Ok((name.to_owned(), when))
}

/// The selected tasks and everything they need, in an order that starts
/// dependencies first.
fn plan(tasks: BTreeMap<String, Task>, roots: Vec<String>) -> Result<Vec<Node>, String> {
	let mut edges: BTreeMap<String, Vec<(String, When)>> = BTreeMap::new();
	for task in tasks.values() {
		for spec in &task.after {
			let edge = dependency(spec, &tasks)?;
			edges.entry(task.name.clone()).or_default().push(edge);
		}
		for spec in &task.before {
			// `before = [ "b@suffix" ]` on a: b waits for a, as `after` would say.
			let (other, suffix) = match spec.rsplit_once('@') {
				Some((other, suffix)) => (other, format!("@{suffix}")),
				None => (spec.as_str(), String::new()),
			};
			if !tasks.contains_key(other) {
				return Err(format!("unknown task '{other}' in a dependency"));
			}
			let edge = dependency(&format!("{}{suffix}", task.name), &tasks)?;
			edges.entry(other.to_owned()).or_default().push(edge);
		}
	}

	let mut selected = BTreeSet::new();
	let mut queue = roots;
	while let Some(name) = queue.pop() {
		if !selected.insert(name.clone()) {
			continue;
		}
		queue.extend(
			edges
				.get(&name)
				.into_iter()
				.flatten()
				.map(|(name, _)| name.clone()),
		);
		queue.extend(
			tasks
				.values()
				.filter(|task| task.wanted_by.contains(&name))
				.map(|task| task.name.clone()),
		);
	}

	let mut order: Vec<String> = Vec::new();
	let mut placed = BTreeSet::new();
	while order.len() < selected.len() {
		let before = order.len();
		for name in &selected {
			if !placed.contains(name)
				&& edges
					.get(name)
					.into_iter()
					.flatten()
					.all(|(need, _)| placed.contains(need))
			{
				placed.insert(name.clone());
				order.push(name.clone());
			}
		}
		if order.len() == before {
			let cycle: Vec<_> = selected.difference(&placed).map(String::as_str).collect();
			return Err(format!("dependency cycle between: {}", cycle.join(", ")));
		}
	}

	let index: BTreeMap<&str, usize> = order
		.iter()
		.enumerate()
		.map(|(index, name)| (name.as_str(), index))
		.collect();
	let mut tasks = tasks;
	order
		.iter()
		.map(|name| {
			let task = tasks.remove(name).expect("selected tasks exist");
			if !task.refused.is_empty() {
				return Err(format!(
					"task '{name}' uses {}, which noxi does not support",
					task.refused.join(" and ")
				));
			}
			let needs = edges
				.get(name)
				.into_iter()
				.flatten()
				.map(|(need, when)| (index[need.as_str()], *when))
				.collect();
			Ok(Node {
				task,
				needs,
				state: State::Pending,
				started: false,
				restarts: VecDeque::new(),
			})
		})
		.collect()
}

fn label(name: &str) -> &str {
	name.strip_prefix(PREFIX).unwrap_or(name)
}

struct Session {
	root: PathBuf,
	scratch: tempfile::TempDir,
	/// Variables exported by finished tasks.
	exported: BTreeMap<String, String>,
	/// Output readers that are still copying.
	readers: Arc<AtomicUsize>,
}

impl Session {
	fn command(&self, task: &Task, program: &str) -> Command {
		let mut command = Command::new(program);
		command
			.envs(&self.exported)
			.envs(task.env.iter().map(|(key, value)| (key, value)))
			.current_dir(match &task.cwd {
				Some(cwd) => self.root.join(cwd),
				None => self.root.clone(),
			})
			.stdin(Stdio::null());
		if let Some(input) = &task.input {
			command.env("DEVENV_TASK_INPUT", input);
		}
		command
	}

	fn exports_file(&self, task: &Task) -> PathBuf {
		self.scratch.path().join(task.name.replace(['/', ':'], "_"))
	}

	fn copy(&self, name: &str, stream: impl Read + Send + 'static) {
		let name = label(name).to_owned();
		let readers = self.readers.clone();
		readers.fetch_add(1, Ordering::SeqCst);
		std::thread::spawn(move || {
			let mut reader = BufReader::new(stream);
			let mut line = Vec::new();
			while matches!(reader.read_until(b'\n', &mut line), Ok(1..)) {
				if line.last() == Some(&b'\n') {
					line.pop();
				}
				let mut out = std::io::stdout().lock();
				let _ = write!(out, "{name} | ");
				let _ = out.write_all(&line);
				let _ = writeln!(out);
				let _ = out.flush();
				line.clear();
			}
			readers.fetch_sub(1, Ordering::SeqCst);
		});
	}

	fn spawn(&self, task: &Task, program: &str) -> std::io::Result<Child> {
		let mut child = self
			.command(task, program)
			.env("DEVENV_TASK_EXPORTS_FILE", self.exports_file(task))
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.process_group(0)
			.spawn()?;
		self.copy(&task.name, child.stdout.take().expect("piped"));
		self.copy(&task.name, child.stderr.take().expect("piped"));
		Ok(child)
	}

	/// Reads `name\0base64(value)\0` pairs, devenv's task exports format.
	fn collect_exports(&mut self, task: &Task) {
		let Ok(bytes) = std::fs::read(self.exports_file(task)) else {
			return;
		};
		let mut fields = bytes.split(|&byte| byte == 0);
		while let (Some(name), Some(value)) = (fields.next(), fields.next()) {
			let value = data_encoding::BASE64
				.decode(value)
				.ok()
				.and_then(|value| String::from_utf8(value).ok());
			if let (Ok(name), Some(value)) = (std::str::from_utf8(name), value) {
				self.exported.insert(name.to_owned(), value);
			}
		}
	}
}

fn signal_group(child: &Child, signal: i32) {
	// SAFETY: the child leads its own process group and has not been reaped
	// unless the caller only wants to remove what it left behind.
	unsafe { libc::kill(-(child.id() as libc::pid_t), signal) };
}

fn http_ready(host: &str, port: u16, path: &str, timeout: Duration) -> bool {
	let attempt = || -> std::io::Result<bool> {
		let address = (host, port)
			.to_socket_addrs()?
			.next()
			.ok_or(std::io::ErrorKind::NotFound)?;
		let mut stream = TcpStream::connect_timeout(&address, timeout)?;
		stream.set_read_timeout(Some(timeout))?;
		stream.set_write_timeout(Some(timeout))?;
		write!(
			stream,
			"GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
		)?;
		let mut status = String::new();
		BufReader::new(stream).take(128).read_line(&mut status)?;
		Ok(status
			.split_whitespace()
			.nth(1)
			.and_then(|code| code.parse::<u16>().ok())
			.is_some_and(|code| (200..400).contains(&code)))
	};
	attempt().unwrap_or(false)
}

/// Runs one step of a readiness probe and returns a finished result.
fn check(session: &Session, task: &Task, health: &mut Health) -> Option<bool> {
	let probe = task.probe.as_ref()?;
	let now = Instant::now();
	if let Some((child, deadline)) = &mut health.running {
		let result = match child.try_wait() {
			Ok(Some(status)) => Some(status.success()),
			Ok(None) if now < *deadline => return None,
			_ => Some(false),
		};
		signal_group(child, libc::SIGKILL);
		let _ = child.wait();
		health.running = None;
		return result;
	}
	if health.next.is_some_and(|next| now < next) {
		return None;
	}
	health.next = Some(now + probe.period);
	if let Some(exec) = &probe.exec {
		let child = session
			.command(task, "bash")
			.args(["-c", exec])
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.process_group(0)
			.spawn();
		return match child {
			Ok(child) => {
				health.running = Some((child, now + probe.probe_timeout));
				None
			}
			Err(_) => Some(false),
		};
	}
	probe
		.http
		.as_ref()
		.map(|(host, port, path)| http_ready(host, *port, path, probe.probe_timeout))
}

fn satisfied(node: &Node, when: When) -> bool {
	match when {
		When::Started => node.started,
		When::Ready => match &node.state {
			State::Running { ready, .. } => *ready && node.task.process,
			State::Done(success) => *success,
			_ => false,
		},
		When::Succeeded => matches!(node.state, State::Done(true)),
		When::Completed => matches!(node.state, State::Done(_)),
	}
}

fn impossible(node: &Node, when: When) -> bool {
	match when {
		When::Started => !node.started && matches!(node.state, State::Done(_) | State::Blocked),
		When::Ready | When::Succeeded => {
			matches!(node.state, State::Done(false) | State::Blocked)
		}
		When::Completed => matches!(node.state, State::Blocked),
	}
}

/// A failure ends the session unless every task waiting for this one only
/// wanted it to have finished.
fn fatal(nodes: &[Node], failed: usize) -> bool {
	let mut waiting = nodes
		.iter()
		.flat_map(|node| &node.needs)
		.filter(|(need, _)| *need == failed)
		.peekable();
	waiting.peek().is_none() || waiting.any(|(_, when)| *when != When::Completed)
}

/// Whether the restart policy starts the process again, recording the attempt.
fn restart(node: &mut Node, success: bool) -> Option<Instant> {
	let policy = &node.task.restart;
	let wanted = match policy.on.as_str() {
		"always" => true,
		"never" => false,
		_ => !success,
	};
	if !node.task.process || !wanted {
		return None;
	}
	let now = Instant::now();
	if let Some(window) = policy.window {
		node.restarts.retain(|at| now - *at < window);
	}
	if policy
		.max
		.is_some_and(|max| node.restarts.len() as u64 >= max)
	{
		return None;
	}
	node.restarts.push_back(now);
	let delay = Duration::from_millis(200) * node.restarts.len().min(25) as u32;
	Some(now + delay)
}

/// Stops everything still running, dependents before what they depend on.
fn shutdown(nodes: &mut [Node]) {
	let signals = SIGNALS.load(Ordering::Relaxed);
	for index in (0..nodes.len()).rev() {
		let node = &mut nodes[index];
		let State::Running { child, health, .. } = &mut node.state else {
			continue;
		};
		if let Some((probe, _)) = &mut health.running {
			signal_group(probe, libc::SIGKILL);
			let _ = probe.wait();
		}
		eprintln!("noxi env: stopping {}", label(&node.task.name));
		signal_group(child, node.task.signal);
		let deadline = Instant::now() + node.task.grace;
		while matches!(child.try_wait(), Ok(None))
			&& Instant::now() < deadline
			// A second interrupt skips the grace period.
			&& SIGNALS.load(Ordering::Relaxed) <= signals.max(1)
		{
			std::thread::sleep(TICK);
		}
		signal_group(child, libc::SIGKILL);
		let _ = child.wait();
		node.state = State::Done(true);
	}
}

/// Runs the plan until nothing is left to run, a fatal failure or a signal.
fn supervise(session: &mut Session, nodes: &mut [Node]) -> ExitCode {
	let mut failed = false;
	loop {
		if SIGNALS.load(Ordering::Relaxed) > 0 {
			eprintln!("noxi env: interrupted");
			shutdown(nodes);
			return ExitCode::from(130);
		}
		let mut abort = false;
		for index in 0..nodes.len() {
			match nodes[index].state {
				State::Pending => {
					let needs = &nodes[index].needs;
					if needs
						.iter()
						.any(|&(need, when)| impossible(&nodes[need], when))
					{
						eprintln!(
							"noxi env: {} is blocked by a failed dependency",
							label(&nodes[index].task.name)
						);
						nodes[index].state = State::Blocked;
						continue;
					}
					if !needs
						.iter()
						.all(|&(need, when)| satisfied(&nodes[need], when))
					{
						continue;
					}
				}
				State::Backoff(until) if Instant::now() >= until => {}
				State::Running { .. } => {
					abort |= observe(session, nodes, index, &mut failed);
					continue;
				}
				_ => continue,
			}
			abort |= start(session, nodes, index, &mut failed);
			if abort {
				break;
			}
		}
		if abort {
			shutdown(nodes);
			return ExitCode::FAILURE;
		}
		if nodes
			.iter()
			.all(|node| matches!(node.state, State::Done(_) | State::Blocked))
		{
			return if failed {
				ExitCode::FAILURE
			} else {
				ExitCode::SUCCESS
			};
		}
		std::thread::sleep(TICK);
	}
}

/// Starts a task. Returns whether the session has to end.
fn start(session: &mut Session, nodes: &mut [Node], index: usize, failed: &mut bool) -> bool {
	let node = &mut nodes[index];
	let name = label(&node.task.name).to_owned();
	let finished = |node: &mut Node, success| {
		node.started = true;
		node.state = State::Done(success);
	};
	// A status command that succeeds says the work is already done.
	if let Some(status) = &node.task.status
		&& session
			.command(&node.task, status)
			.status()
			.is_ok_and(|status| status.success())
	{
		finished(node, true);
		return false;
	}
	let Some(command) = node.task.command.clone() else {
		finished(node, true);
		return false;
	};
	let _ = std::fs::remove_file(session.exports_file(&node.task));
	match session.spawn(&node.task, &command) {
		Ok(child) => {
			let ready = node.task.process && node.task.probe.is_none();
			let since = Instant::now();
			let health = Health {
				next: node.task.probe.as_ref().map(|probe| since + probe.delay),
				..Health::default()
			};
			eprintln!("noxi env: started {name}");
			node.started = true;
			node.state = State::Running {
				child,
				since,
				ready,
				health,
			};
			false
		}
		Err(error) => {
			eprintln!("noxi env: cannot start {name}: {error}");
			*failed = true;
			finished(node, false);
			fatal(nodes, index)
		}
	}
}

/// Looks at a running task. Returns whether the session has to end.
fn observe(session: &mut Session, nodes: &mut [Node], index: usize, failed: &mut bool) -> bool {
	let node = &mut nodes[index];
	let name = label(&node.task.name).to_owned();
	let State::Running {
		child,
		since,
		ready,
		health,
	} = &mut node.state
	else {
		return false;
	};
	let mut exit = match child.try_wait() {
		Ok(Some(status)) => {
			eprintln!("noxi env: {name} exited with {status}");
			Some(status.success())
		}
		Ok(None) => None,
		Err(error) => {
			eprintln!("noxi env: cannot wait for {name}: {error}");
			Some(false)
		}
	};
	if exit.is_none() {
		if let Some(passed) = check(session, &node.task, health) {
			let probe = node.task.probe.as_ref().expect("a probe ran");
			if passed {
				health.good += 1;
				health.bad = 0;
				if !*ready && health.good >= probe.successes {
					*ready = true;
					health.was_ready = true;
					eprintln!("noxi env: {name} is ready");
				}
			} else {
				health.good = 0;
				health.bad += 1;
				if *ready && health.bad >= probe.failures {
					*ready = false;
					eprintln!("noxi env: {name} is no longer ready");
				}
			}
		}
		let overdue = node
			.task
			.probe
			.as_ref()
			.and_then(|probe| probe.deadline)
			.is_some_and(|deadline| !health.was_ready && since.elapsed() >= deadline);
		if overdue {
			eprintln!("noxi env: {name} did not become ready in time");
			exit = Some(false);
		}
	}
	let Some(success) = exit else {
		return false;
	};
	if let Some((probe, _)) = &mut health.running {
		signal_group(probe, libc::SIGKILL);
		let _ = probe.wait();
	}
	// A process must not leave descendants behind; a task may start a daemon.
	if node.task.process || !success {
		signal_group(child, libc::SIGKILL);
	}
	let _ = child.wait();
	if let Some(until) = restart(node, success) {
		eprintln!("noxi env: restarting {name}");
		node.state = State::Backoff(until);
		return false;
	}
	node.state = State::Done(success);
	if success {
		session.collect_exports(&nodes[index].task);
		false
	} else {
		eprintln!("noxi env: {name} failed");
		*failed = true;
		fatal(nodes, index)
	}
}

pub(in super::super) fn run(args: &[String]) -> Result<ExitCode, Failure> {
	let Some((mode, names)) = args.split_first() else {
		return Err(Failure::Usage("expected 'up' or 'task'".into()));
	};
	let variable = |name: &str| {
		std::env::var_os(name).ok_or_else(|| {
			Failure::Error(format!(
				"{name} is not set; the project's devenv modules did not provide a task graph"
			))
		})
	};
	let file = PathBuf::from(variable("DEVENV_TASK_FILE")?);
	let root = PathBuf::from(variable("DEVENV_ROOT")?);
	let graph: Value = std::fs::read(&file)
		.map_err(|error| error.to_string())
		.and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
		.map_err(|error| Failure::Error(format!("{}: {error}", file.display())))?;
	let mut tasks = BTreeMap::new();
	for value in graph.as_array().into_iter().flatten() {
		let task = parse(value)?;
		tasks.insert(task.name.clone(), task);
	}

	let mut roots: Vec<String> = match mode.as_str() {
		"up" if names.is_empty() => tasks
			.values()
			.filter(|task| task.process && task.auto_start)
			.map(|task| task.name.clone())
			.collect(),
		"up" => names.iter().map(|name| format!("{PREFIX}{name}")).collect(),
		"task" if !names.is_empty() => names.to_vec(),
		_ => return Err(Failure::Usage("expected 'up' or 'task NAME...'".into())),
	};
	if roots.is_empty() {
		return Err(Failure::Error("the project declares no processes".into()));
	}
	if let Some(unknown) = roots.iter().find(|name| !tasks.contains_key(*name)) {
		return Err(Failure::Error(format!(
			"the project has no {} '{}'",
			if mode == "up" { "process" } else { "task" },
			label(unknown)
		)));
	}
	// The setup that entering the shell performs comes first.
	if tasks.contains_key(ENTER_SHELL) {
		roots.push(ENTER_SHELL.into());
	}
	let mut nodes = plan(tasks, roots)?;
	for node in &nodes {
		for option in &node.task.ignored {
			eprintln!(
				"noxi env: warning: {option} of '{}' is not supported and is ignored",
				label(&node.task.name)
			);
		}
	}

	for name in ["DEVENV_DOTFILE", "DEVENV_STATE", "DEVENV_RUNTIME"] {
		if let Some(directory) = std::env::var_os(name) {
			std::fs::create_dir_all(directory)?;
		}
	}
	for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
		// SAFETY: the handler only adds to an atomic.
		unsafe { libc::signal(signal, interrupt as *const () as libc::sighandler_t) };
	}
	let mut session = Session {
		root,
		scratch: tempfile::tempdir()?,
		exported: BTreeMap::new(),
		readers: Arc::default(),
	};
	let code = supervise(&mut session, &mut nodes);
	let deadline = Instant::now() + Duration::from_millis(500);
	while session.readers.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
		std::thread::sleep(TICK);
	}
	Ok(code)
}
