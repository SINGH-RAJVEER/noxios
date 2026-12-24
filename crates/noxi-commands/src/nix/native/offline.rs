//! `noxi offline check`: whether a command of `noxi` works without a network,
//! found out by running it without one.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use nix_compat::nixcpp::settings::Settings;
use nix_compat::nixhash::{HashAlgo, NixHashDigester};
use nix_compat::store_path::{StorePath, store_dir};
use noxi_store::Store;
use noxi_store::liveness::RootKind;
use serde_json::{Value, json};

use super::super::command_store::{self, print_json};
use super::liveness::View;
use super::scratch::{self, Ended, Scratch};
use super::{Arguments, locations, plural};
use crate::cli::Failure;

pub(super) const USAGE: &str =
	"Usage: noxi offline check [--json] [--stage] [--execute] -- COMMAND [ARG...]

Run a command of noxi in a network namespace that holds only a loopback
interface, and show what it lacks. COMMAND is one of build, develop, eval,
flake check, flake metadata, flake show, print-dev-env, run and shell, written
as it is after `noxi`. Give --store before the `--`.

run, shell and develop stop once the program they would start is found. No
result links and lock files are written, and cached evaluations are not used.

A garbage collection may remove what a command found in the store. The report
names the store paths the command was seen to use, other than ones it made
itself from local files, and which of them no root keeps. If the command did
something whose needs cannot be told, such as a build on another machine, the
result is \"not proven\" and not \"ready\". Programs it ran, such as git, and
configuration files are not looked at, and programs can still reach services of
this host through sockets in the file system.

  --stage    if something is missing, or could be collected, run the command
             with the network, make what it used garbage collector roots, and
             check again
  --execute  also start the program, without a network
  --json     print JSON

The exit status is 0 if the command worked, 1 if it did not, and 2 if nothing
is proven: no network namespace could be made, or the command did something
whose needs are not known.";

/// The hidden command that runs a workflow and records its requests:
/// `RECORD offline|online prepare|execute ARG...`.
pub(super) const WORKFLOW: &str = "__noxi_offline_workflow";

const COMMANDS: &[&[&str]] = &[
	&["build"],
	&["develop"],
	&["env", "shell"],
	&["eval"],
	&["flake", "check"],
	&["flake", "metadata"],
	&["flake", "show"],
	&["print-dev-env"],
	&["run"],
	&["shell"],
];

/// The exit status if nothing could be proven.
const UNPROVEN: u8 = 2;

/// How many entries a list has without `--json`.
const SHORT: usize = 20;

pub(super) fn workflow(settings: Settings, args: Vec<String>) -> Result<ExitCode, Failure> {
	let [_, record, network, extent, rest @ ..] = args.as_slice() else {
		return Err(Failure::Usage("an incomplete offline workflow".into()));
	};
	let file = fs::OpenOptions::new().append(true).open(record)?;
	noxi_store::trace::start(file, network == "offline", extent == "prepare");
	noxi_store::trace::event(|| json!({"event": "start", "network": network_namespace()}));
	super::super::main(settings, rest.to_vec())
}

fn network_namespace() -> Option<String> {
	fs::read_link("/proc/self/ns/net")
		.ok()
		.map(|link| link.to_string_lossy().into_owned())
}

/// Give up the network: move to a namespace that has only a loopback
/// interface, and bring that up. This runs between fork and exec, so it must
/// not allocate.
fn leave_network(uid_map: &[u8], gid_map: &[u8]) -> io::Result<()> {
	fn write(path: &std::ffi::CStr, contents: &[u8]) -> io::Result<()> {
		// SAFETY: the path and the buffer outlive the calls.
		unsafe {
			let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
			if fd < 0 {
				return Err(io::Error::last_os_error());
			}
			let written = libc::write(fd, contents.as_ptr().cast(), contents.len());
			let error = io::Error::last_os_error();
			libc::close(fd);
			if written == contents.len() as isize {
				Ok(())
			} else {
				Err(error)
			}
		}
	}
	// SAFETY: plain system calls on constant arguments and zeroed plain data.
	unsafe {
		// Root needs no user namespace, in which it could not switch to the
		// build users.
		if libc::geteuid() == 0 {
			if libc::unshare(libc::CLONE_NEWNET) != 0 {
				return Err(io::Error::last_os_error());
			}
		} else {
			if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
				return Err(io::Error::last_os_error());
			}
			write(c"/proc/self/setgroups", b"deny")?;
			write(c"/proc/self/uid_map", uid_map)?;
			write(c"/proc/self/gid_map", gid_map)?;
		}
		let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
		if fd < 0 {
			return Err(io::Error::last_os_error());
		}
		let mut request: libc::ifreq = std::mem::zeroed();
		request.ifr_name[0] = b'l' as libc::c_char;
		request.ifr_name[1] = b'o' as libc::c_char;
		request.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
		let result = libc::ioctl(fd, libc::SIOCSIFFLAGS, &request);
		let error = io::Error::last_os_error();
		libc::close(fd);
		if result != 0 {
			return Err(error);
		}
	}
	Ok(())
}

/// A finished run of a workflow.
struct Run {
	succeeded: bool,
	status: String,
	errors: String,
	/// The requests in their order.
	events: Vec<Value>,
	/// The store paths it read and had not made itself.
	used: BTreeSet<String>,
	/// The builders this host ran.
	builders: Vec<Value>,
	/// The builds this process saw to their end, with what they used.
	builds: Vec<Value>,
	/// The derivations that another machine built.
	elsewhere: BTreeSet<String>,
	/// The store paths it asked about, which are there, and did not make.
	looked: BTreeSet<String>,
	/// What it had from the directory where the fetchers cache things.
	cache: BTreeMap<String, BTreeSet<String>>,
}

impl Run {
	fn events<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Value> {
		self.events
			.iter()
			.filter(move |event| event["event"] == name)
	}

	/// Whether it ended while it built something that needed no download.
	fn failed_building(&self) -> bool {
		!self.succeeded
			&& self.events.last().is_some_and(|event| {
				event["event"] == "realise"
					&& event["refused"] != true
					&& event["succeeded"] != true
					&& (event["mode"] != "normal" || !strings(&event["build"]).is_empty())
			})
	}

	/// Whether its last error is `error`, as far as the output shows. A source
	/// it went on without is only in a warning before that.
	fn ended_with(&self, error: &str) -> bool {
		let mut ending = Vec::new();
		for line in self.errors.lines().rev() {
			ending.push(line.trim());
			if line.trim_start().starts_with("error:") {
				break;
			}
		}
		// With `--execute` the output went to the terminal.
		self.errors.is_empty() || ending.iter().any(|line| line.contains(&last_line(error)))
	}

	/// The derivations that were built, or that a daemon, which does not say,
	/// was to build.
	fn built(&self) -> BTreeSet<String> {
		// The outputs may turn out wrong after the builder succeeded, and a
		// build may end without one, as another process made the outputs.
		let mut run: BTreeSet<&str> = self
			.builders
			.iter()
			.filter_map(|builder| builder["drvPath"].as_str())
			.collect();
		run.extend(self.elsewhere.iter().map(String::as_str));
		self.builds
			.iter()
			.filter(|build| build["succeeded"] == true)
			.filter_map(|build| build["drvPath"].as_str())
			.filter(|drv| run.contains(drv))
			.map(str::to_owned)
			.chain(
				self.events("realise")
					.filter(|event| event["refused"] != true && event["here"] != true)
					.flat_map(|event| strings(&event["build"])),
			)
			.collect()
	}

	/// The builders that failed.
	fn failed_builders(&self) -> impl Iterator<Item = &Value> {
		self.builders
			.iter()
			.filter(|builder| builder["succeeded"] != true)
	}

	/// The sources that were read from outside the store and the user's
	/// files, which is where the evaluator caches what it fetched.
	fn cached(&self, real_store: &Path) -> BTreeSet<String> {
		self.events("source")
			.filter(|event| event["local"] != true)
			.filter(|event| {
				event["root"].as_str().is_some_and(|root| {
					!Path::new(root).starts_with(real_store)
						&& !Path::new(root).starts_with(store_dir())
				})
			})
			.filter_map(|event| event["name"].as_str().map(str::to_owned))
			.collect()
	}
}

fn strings(value: &Value) -> Vec<String> {
	value
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|item| item.as_str().map(str::to_owned))
		.collect()
}

/// Why a run could not be made.
enum Refused {
	/// There is no namespace to run it in.
	Namespace(String),
	Failure(Failure),
}

impl<E: Into<Failure>> From<E> for Refused {
	fn from(error: E) -> Self {
		Self::Failure(error.into())
	}
}

fn run(command: &[String], offline: bool, execute: bool) -> Result<Run, Refused> {
	// The record names the installables, sources and errors of the command.
	let directory = Scratch::new()?;
	let record = directory.file("record")?;
	let mut child = Command::new(std::env::current_exe()?);
	child
		.arg(WORKFLOW)
		.arg(&record)
		.arg(if offline { "offline" } else { "online" })
		.arg(if execute { "execute" } else { "prepare" })
		.args(command);
	if execute {
		// The report is alone on the standard output.
		child.stdout(io::stderr());
	} else {
		// Files for a shell that is not started go with this directory.
		child
			.env("TMPDIR", &*directory)
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped());
	}
	if offline {
		// SAFETY: both calls only read this process's identity.
		let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
		let (uids, gids) = (format!("{uid} {uid} 1"), format!("{gid} {gid} 1"));
		// SAFETY: the closure only makes system calls on memory it owns.
		unsafe {
			child.pre_exec(move || leave_network(uids.as_bytes(), gids.as_bytes()));
		}
	}
	let output = match scratch::output(&mut child, None) {
		Ok(Ended::Output(output)) => output,
		Ok(Ended::TimedOut) => unreachable!("there is no limit"),
		Err(error) if offline => return Err(Refused::Namespace(error.to_string())),
		Err(error) => return Err(error.into()),
	};
	let recorded = fs::read_to_string(&record)?
		.lines()
		.map(serde_json::from_str)
		.collect::<Result<Vec<Value>, _>>()
		.map_err(|e| Failure::Error(format!("reading the record of the command: {e}")))?;
	let mut events = Vec::new();
	let mut used = BTreeSet::new();
	let (mut builders, mut builds) = (Vec::new(), Vec::new());
	let (mut looked, mut elsewhere) = (BTreeSet::new(), BTreeSet::new());
	let mut cache: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
	for mut event in recorded {
		let text = |name: &str| event[name].as_str().map(str::to_owned);
		// Only requests stay in `events`: the last of them is what a command
		// that failed ended at.
		match event["event"].as_str() {
			Some("used") => used.extend(text("path")),
			Some("looked") => looked.extend(text("path")),
			Some("made") => {
				looked.remove(event["path"].as_str().unwrap_or_default());
			}
			Some("elsewhere") => elsewhere.extend(text("drvPath")),
			Some("cache") => {
				if let (Some(directory), Some(name)) = (text("directory"), text("name")) {
					cache.entry(directory).or_default().insert(name);
				}
			}
			Some("builder") => builders.push(event),
			Some("build") => builds.push(event),
			// How a request ended goes with the request.
			Some("realised") => {
				if let Some(request) = events.iter_mut().rev().find(|request: &&mut Value| {
					request["event"] == "realise" && request["id"] == event["id"]
				}) {
					for name in ["succeeded", "outputs"] {
						request[name] = event[name].take();
					}
				}
			}
			_ => events.push(event),
		}
	}
	let run = Run {
		succeeded: output.status.success(),
		status: output.status.to_string(),
		errors: String::from_utf8_lossy(&output.stderr)
			.trim_end()
			.to_owned(),
		events,
		used,
		builders,
		builds,
		elsewhere,
		looked,
		cache,
	};
	if offline {
		// Do not take the namespace on trust.
		let inside = run
			.events("start")
			.next()
			.and_then(|event| event["network"].as_str());
		if inside.is_none() || inside == network_namespace().as_deref() {
			return Err(Refused::Namespace(
				"the command did not report a network namespace of its own".into(),
			));
		}
	}
	Ok(run)
}

/// The command to run for the one that was given: with the store of the
/// check, and without effects on the project.
fn prepare(args: &Arguments) -> Result<Vec<String>, Failure> {
	let given = &args.parsed.operands;
	let words = COMMANDS
		.iter()
		.find(|words| given.len() >= words.len() && words.iter().zip(given).all(|(a, b)| a == b))
		.ok_or_else(|| {
			Failure::Usage(format!(
				"give one of these commands after '--': {}",
				COMMANDS
					.iter()
					.map(|words| words.join(" "))
					.collect::<Vec<_>>()
					.join(", ")
			))
		})?
		.len();
	let has = |flags: &[&str]| given.iter().any(|arg| flags.contains(&arg.as_str()));
	if has(&["--store"]) {
		return Err(Failure::Usage("give --store before the '--'".into()));
	}
	if has(&["--eval-store"]) {
		return Err(Failure::Usage(
			"a command with '--eval-store' cannot be checked: what it needs in that store is not looked at or made a root".into(),
		));
	}
	let mut command = given[..words].to_vec();
	let mut add = |items: &[&str]| command.extend(items.iter().map(|item| (*item).to_owned()));
	add(&["--option", "eval-cache", "false"]);
	if let Some(store) = args.parsed.value("store") {
		add(&["--store", store]);
	}
	if given[0] == "build" && !has(&["--no-link", "--out-link", "-o", "--profile"]) {
		add(&["--no-link"]);
	}
	if !has(&["--no-write-lock-file", "--output-lock-file"]) {
		add(&["--no-write-lock-file"]);
	}
	command.extend_from_slice(&given[words..]);
	Ok(command)
}

/// Something a run lacked.
#[derive(Clone, PartialEq)]
struct Missing {
	kind: &'static str,
	name: String,
	detail: String,
	/// Whether the command is known to need it.
	needed: bool,
}

fn store_path(text: &str) -> Option<StorePath> {
	StorePath::from_absolute_path(text.as_bytes()).ok()
}

/// The outputs that `request`, one of the recorded `event`, is for. The path
/// is nothing if it is not known.
fn requested_outputs(
	store: &dyn Store,
	event: &Value,
	request: &Value,
) -> Result<Vec<(String, Option<StorePath>)>, Failure> {
	if let Some(path) = request["path"].as_str() {
		return Ok(vec![(path.to_owned(), store_path(path))]);
	}
	let Some(drv) = request["drvPath"].as_str().and_then(store_path) else {
		return Ok(Vec::new());
	};
	let wanted = strings(&request["outputs"]);
	// The process that made them knows best, as it may have had the
	// derivation from another store.
	if let Some(outputs) = event["outputs"].as_object() {
		let of = format!("{}^", drv.to_absolute_path());
		return Ok(outputs
			.iter()
			.filter(|(name, _)| name.starts_with(&of))
			.map(|(name, path)| (name.clone(), path.as_str().and_then(store_path)))
			.collect());
	}
	if !store.is_valid_path(&drv)? {
		let wanted = if wanted.is_empty() {
			vec!["*".to_owned()]
		} else {
			wanted
		};
		return Ok(wanted
			.into_iter()
			.map(|name| (format!("{}^{name}", drv.to_absolute_path()), None))
			.collect());
	}
	Ok(store
		.deep_query_partial_derivation_output_map(&drv)?
		.into_iter()
		.filter(|(name, _)| wanted.is_empty() || wanted.contains(name))
		.map(|(name, path)| (format!("{}^{name}", drv.to_absolute_path()), path))
		.collect())
}

/// The sources `run` could not get. It needed the one it ended at; it went on
/// without the others.
fn failed_sources(run: &Run) -> Vec<Missing> {
	let mut missing: Vec<Missing> = Vec::new();
	let failed: Vec<_> = run
		.events
		.iter()
		.enumerate()
		// A network does not help with files of this host, or with a source
		// that is there and is another one than was asked for.
		.filter(|(_, event)| {
			event["event"] == "source" && event["onHost"] != true && event["rejected"] != true
		})
		.filter_map(|(index, event)| {
			Some((
				index + 1 == run.events.len(),
				event,
				event["error"].as_str()?,
			))
		})
		.collect();
	for (index, (last, event, error)) in failed.iter().enumerate() {
		let name = event["name"].as_str().unwrap_or_default();
		// The failure of an input repeats the one of the file it needed.
		if failed[index + 1..]
			.iter()
			.any(|(_, _, later)| later.contains(error))
		{
			continue;
		}
		let entry = Missing {
			kind: if event["file"] == true {
				"metadata"
			} else {
				"input"
			},
			name: name.to_owned(),
			detail: last_line(error),
			needed: *last && !run.succeeded && run.ended_with(error),
		};
		if !missing.contains(&entry) {
			missing.push(entry);
		}
	}
	missing
}

/// What `run` lacked, from its requests. A command that worked, or went on to
/// something else, did not need it.
fn missing(store: &dyn Store, run: &Run) -> Result<Vec<Missing>, Failure> {
	let mut missing = failed_sources(run);
	for (index, event) in run.events.iter().enumerate() {
		if event["event"] != "realise" {
			continue;
		}
		let needed = index + 1 == run.events.len() && !run.succeeded && event["succeeded"] != true;
		// What was to be downloaded and is not there. Without a refusal the
		// rest was built here, and a failure of that is not for want of it.
		let mut lacks = event["refused"] == true || !strings(&event["unknown"]).is_empty();
		if !lacks {
			for path in strings(&event["substitute"]) {
				lacks |= match store_path(&path) {
					Some(path) => !store.is_valid_path(&path)?,
					None => false,
				};
			}
		}
		if !lacks {
			continue;
		}
		for request in ["paths", "inputs"]
			.iter()
			.flat_map(|of| event[*of].as_array().into_iter().flatten())
		{
			for (name, path) in requested_outputs(store, event, request)? {
				let valid = match &path {
					Some(path) => store.is_valid_path(path)?,
					None => false,
				};
				if !valid {
					missing.push(Missing {
						kind: "output",
						name: path.map_or(name, |path| path.to_absolute_path()),
						detail: "not in the store".into(),
						needed,
					});
				}
			}
		}
		for drv in strings(&event["sources"]) {
			let Some(path) = store_path(&drv) else {
				continue;
			};
			let source = super::fod::source_of(store, &path)?;
			missing.push(Missing {
				kind: "source",
				name: drv,
				detail: source,
				// A binary cache nobody could ask may have the outputs.
				needed: false,
			});
		}
		for path in strings(&event["unknown"]) {
			if !missing.iter().any(|entry| entry.name == path) {
				missing.push(Missing {
					kind: "path",
					name: path,
					detail: "not in the store, and neither a derivation nor a binary cache that could be asked provides it".into(),
					needed,
				});
			}
		}
	}
	let mut seen = BTreeSet::new();
	missing.retain(|entry| seen.insert((entry.kind, entry.name.clone())));
	Ok(missing)
}

fn last_line(error: &str) -> String {
	let line = error
		.trim_end()
		.rsplit('\n')
		.next()
		.unwrap_or_default()
		.trim();
	line.strip_prefix("error: ").unwrap_or(line).to_owned()
}

/// The inputs in the lock file of the flake the run is about that are not
/// available either. The run ended at the first it needed.
fn locked_inputs(run: &Run, command: &[String], found: &mut Vec<Missing>) -> Result<(), Refused> {
	let subdirectory = command
		.iter()
		.find_map(|arg| arg.split_once("dir=").map(|(_, rest)| rest))
		.and_then(|rest| rest.split(['&', '#']).next())
		.unwrap_or("");
	let Some(lock) = run.events("source").find_map(|event| {
		let root = Path::new(event["root"].as_str()?);
		fs::read_to_string(root.join(subdirectory).join("flake.lock")).ok()
	}) else {
		return Ok(());
	};
	let Ok(lock) = serde_json::from_str::<Value>(&lock) else {
		return Ok(());
	};
	let mut nodes = Vec::new();
	for (name, node) in lock["nodes"].as_object().into_iter().flatten() {
		let Some(locked) = node["locked"].as_object() else {
			continue;
		};
		if node.get("parent").is_some() {
			// Part of another input.
			continue;
		}
		let mut locked = locked.clone();
		locked.remove("dir");
		nodes.push((name.clone(), Value::Object(locked).to_string()));
	}
	// Each input is a process of its own, as a failed fetch ends one.
	for group in nodes.chunks(8) {
		let results: Vec<_> = std::thread::scope(|scope| {
			let probes: Vec<_> = group
				.iter()
				.map(|(_, locked)| {
					scope.spawn(move || {
						let expression = format!(
							"builtins.seq (builtins.fetchTree (builtins.fromJSON {})) true",
							crate::instantiate::nix_string_literal(locked)
						);
						self::run(
							&[
								"eval".into(),
								"--impure".into(),
								"--expr".into(),
								expression,
							],
							true,
							false,
						)
						.map_err(|refused| match refused {
							Refused::Namespace(error) => error,
							Refused::Failure(_) => "the input could not be looked at".into(),
						})
					})
				})
				.collect();
			probes
				.into_iter()
				.map(|probe| probe.join().expect("a probe does not panic"))
				.collect()
		});
		for ((name, _), result) in group.iter().zip(results) {
			let probe = result.map_err(Refused::Namespace)?;
			if probe.succeeded {
				continue;
			}
			let failed = probe
				.events("source")
				.filter(|event| event["error"].is_string())
				.last();
			let url = failed
				.and_then(|event| event["name"].as_str())
				.unwrap_or_default();
			let reason = failed
				.and_then(|event| event["error"].as_str())
				.unwrap_or(&probe.errors);
			// The input the run ended at is one of these.
			if let Some(known) = found
				.iter_mut()
				.find(|entry| entry.kind == "input" && same_input(&entry.name, url))
			{
				known.detail = format!("locked as '{name}': {}", known.detail);
				continue;
			}
			found.push(Missing {
				kind: "input",
				name: url.to_owned(),
				detail: format!("locked as '{name}': {}", last_line(reason)),
				needed: false,
			});
		}
	}
	Ok(())
}

/// Whether two URLs of inputs differ only in attributes a lock file adds.
fn same_input(a: &str, b: &str) -> bool {
	let base = |url: &str| {
		let (path, query) = url.split_once('?').unwrap_or((url, ""));
		let mut query: Vec<String> = query
			.split('&')
			.filter(|item| !item.starts_with("narHash=") && !item.starts_with("lastModified="))
			.map(str::to_owned)
			.collect();
		query.sort();
		(path.to_owned(), query)
	};
	base(a) == base(b)
}

/// The store paths a command used and would not make again itself.
#[derive(Default)]
struct Needs {
	paths: BTreeSet<StorePath>,
	/// What it read in the store directory of this host although the store of
	/// the check does not have it.
	outside: BTreeSet<StorePath>,
	/// What it did that does not show which store paths it needs.
	unknown: BTreeSet<String>,
}

/// What `run` used: what it had realised, what its builds that are repeated
/// each time need, the sources it read that are not files of the user, and
/// what it read or only looked at in the store.
fn needed(
	store: &dyn Store,
	real_store: &Path,
	command: &[String],
	run: &Run,
) -> Result<Needs, Failure> {
	let used: BTreeSet<StorePath> = run
		.used
		.iter()
		.filter_map(|path| store_path(path))
		.collect();
	let mut needed = used.clone();
	let mut unknown = BTreeSet::new();
	// What it went on without is not needed.
	let mut without = BTreeSet::new();
	for event in run.events("realise") {
		for request in event["paths"].as_array().into_iter().flatten() {
			for (name, path) in requested_outputs(store, event, request)? {
				match path {
					Some(path) if event["succeeded"] == true => {
						needed.insert(path);
					}
					Some(path) => {
						if !needed.contains(&path) {
							without.insert(path.clone());
						}
						needed.insert(path);
					}
					None if event["succeeded"] == true => {
						unknown
							.insert(format!("it realised {name}, whose store path is not known"));
					}
					None => {}
				}
			}
			// A derivation given by its path is not made again.
			if let Some(drv) = request["drvPath"].as_str()
				&& command.iter().any(|arg| arg.contains(drv))
			{
				needed.extend(store_path(drv));
			}
		}
	}
	for event in run.events("source") {
		if event["local"] == true {
			continue;
		}
		let root = event["root"].as_str().map(Path::new);
		let name = root
			.and_then(|root| {
				root.strip_prefix(real_store)
					.or_else(|_| root.strip_prefix(store_dir()))
					.ok()
			})
			.and_then(|rest| rest.iter().next());
		if let Some(path) = name
			.and_then(OsStr::to_str)
			.and_then(|name| StorePath::from_bytes(name.as_bytes()).ok())
		{
			needed.insert(path);
		}
	}
	// A normal build is not repeated once its outputs are there. A check, a
	// repair and the build of an impure derivation are, with their inputs.
	let mut accounted = BTreeSet::new();
	let mut each_time = BTreeSet::new();
	for build in &run.builds {
		let drv = build["drvPath"].as_str().unwrap_or_default();
		let paths = |name: &str| {
			strings(&build[name])
				.into_iter()
				.filter_map(|path| store_path(&path))
				.collect::<Vec<_>>()
		};
		accounted.extend(store_path(drv));
		accounted.extend(paths("outputs"));
		accounted.extend(paths("inputs"));
		if run.elsewhere.contains(drv) {
			unknown.insert(format!(
				"it had {drv} built on another machine, which has a network of its own"
			));
		}
		if build["mode"] == "normal" && build["impure"] != true {
			continue;
		}
		if build["impure"] == true {
			each_time.extend(paths("outputs"));
		}
		if build["recursive"] == true {
			unknown.insert(format!(
				"it builds {drv} each time, whose builder calls Nix, and what it asks for is not recorded"
			));
		}
		needed.extend(paths("inputs"));
	}
	for path in &each_time {
		needed.remove(path);
	}
	for event in run.events("realise") {
		for path in ["build", "substitute"]
			.iter()
			.flat_map(|name| strings(&event[*name]))
			.filter_map(|path| store_path(&path))
		{
			if path.name().ends_with(".drv") && store.is_valid_path(&path)? {
				accounted.extend(
					store
						.deep_query_partial_derivation_output_map(&path)?
						.into_values()
						.flatten(),
				);
			}
			accounted.insert(path);
		}
	}
	let mut found = Needs {
		unknown,
		..Needs::default()
	};
	for path in needed {
		if store.is_valid_path(&path)? {
			found.paths.insert(path);
		} else if real_store != Path::new(store_dir())
			&& Path::new(&path.to_absolute_path()).exists()
			&& !without.contains(&path)
		{
			found.outside.insert(path);
		} else if !without.contains(&path) {
			found.unknown.insert(format!(
				"it used {}, which the store of the check does not have",
				path.to_absolute_path()
			));
		}
	}
	// Whatever else it asked the store about may matter as well. References
	// of the rest are kept with that.
	accounted.extend(found.paths.iter().cloned());
	let mut known = BTreeSet::new();
	for path in accounted {
		if store.is_valid_path(&path)? {
			known.insert(path);
		}
	}
	let known = store.compute_closure(&known)?;
	for path in run.looked.iter().filter_map(|path| store_path(path)) {
		if !known.contains(&path) && store.is_valid_path(&path)? {
			found.paths.insert(path);
		}
	}
	Ok(found)
}

/// Where the roots of a command are.
fn roots_directory(args: &Arguments) -> Result<PathBuf, Failure> {
	let mut digester = NixHashDigester::new(HashAlgo::Sha256);
	let uri = crate::store::store_uri(args.parsed.value("store"), &args.parsed.settings);
	let directory = std::env::current_dir()?;
	for part in [uri.as_str(), &directory.to_string_lossy()]
		.into_iter()
		.chain(args.parsed.operands.iter().map(String::as_str))
	{
		digester.update(part.as_bytes());
		digester.update([0]);
	}
	let digest = digester.finalize();
	let hash: String = digest.digest_as_bytes()[..6]
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect();
	let mut name = String::new();
	for c in args.parsed.operands.join(" ").chars().take(40) {
		if c.is_ascii_alphanumeric() || c == '.' {
			name.push(c);
		} else if !name.ends_with('-') {
			name.push('-');
		}
	}
	Ok(noxi_store::profiles::create_nix_state_dir()?
		.join("offline")
		.join(format!("{}-{hash}", name.trim_matches(['-', '.']))))
}

/// Make `paths` roots in `directory`, and give up the ones it had before.
fn root(
	store: &dyn Store,
	directory: &Path,
	command: &str,
	paths: &BTreeSet<StorePath>,
) -> Result<(), Failure> {
	fs::create_dir_all(directory)?;
	fs::write(
		directory.join("command"),
		format!("{command}\nin {}\n", std::env::current_dir()?.display()),
	)?;
	let mut links = BTreeSet::new();
	for path in paths {
		let link = directory.join(path.to_string());
		store.add_perm_root(path, &link)?;
		links.insert(link);
	}
	for entry in fs::read_dir(directory)? {
		let path = entry?.path();
		if !links.contains(&path)
			&& fs::read_link(&path).is_ok_and(|to| to.starts_with(store_dir()))
		{
			fs::remove_file(path)?;
		}
	}
	Ok(())
}

/// The needed paths that no root keeps for longer than a process runs, with
/// what limits that answer, or why it is not known.
fn unrooted(
	args: &Arguments,
	needed: &BTreeSet<StorePath>,
) -> Result<(BTreeSet<StorePath>, Option<String>), String> {
	let view = View::open(args).map_err(|failure| match failure {
		Failure::Error(message) | Failure::Usage(message) => message,
		_ => "the roots of the store cannot be listed".into(),
	})?;
	let alive = view.graph.surely_alive(
		view.roots
			.iter()
			.filter(|root| {
				!matches!(
					root.kind,
					RootKind::Process { .. } | RootKind::Temporary { .. }
				)
			})
			.map(|root| &root.path),
	);
	let unrooted = needed
		.iter()
		.filter(|path| {
			view.graph
				.node(path)
				.is_none_or(|node| !alive.contains(node))
		})
		.cloned()
		.collect();
	Ok((unrooted, view.keep_note()))
}

/// What `--stage` did.
struct Staged {
	built: BTreeSet<String>,
	substituted: BTreeSet<String>,
	downloaded: BTreeSet<String>,
	directory: PathBuf,
	roots: usize,
	/// Whether a daemon did the building, which only its plan tells.
	planned: bool,
}

/// The outcome of a check.
struct Report {
	run: Run,
	missing: Vec<Missing>,
	needed: BTreeSet<StorePath>,
	/// What it read in the host's store, which is not the one of the check.
	outside: BTreeSet<StorePath>,
	/// Why neither that it works nor that it does not is proven.
	unproven: Vec<String>,
	unrooted: Result<BTreeSet<StorePath>, String>,
	keep_note: Option<String>,
	/// What was read from the fetchers' cache.
	cached: BTreeSet<String>,
	/// Where that is.
	cache: BTreeSet<String>,
}

impl Report {
	fn needed_missing(&self) -> bool {
		self.missing.iter().any(|entry| entry.needed)
	}

	fn result(&self) -> &'static str {
		if !self.unproven.is_empty() {
			"unproven"
		} else if self.run.succeeded {
			"ready"
		} else {
			"not-ready"
		}
	}

	/// Find out which of the needed paths no root keeps.
	fn look_at_roots(&mut self, args: &Arguments) {
		if !self.needed.is_empty() {
			self.unrooted = unrooted(args, &self.needed).map(|(unrooted, note)| {
				self.keep_note = note;
				unrooted
			});
		}
	}
}

fn examine(args: &Arguments, command: &[String]) -> Result<Report, Refused> {
	let run = run(command, true, args.has("execute"))?;
	let opened = command_store::open(&args.parsed)?;
	let store = opened.store.as_ref();
	let real_store = locations(&opened).0;
	let mut report = Report {
		missing: Vec::new(),
		needed: BTreeSet::new(),
		outside: BTreeSet::new(),
		unproven: Vec::new(),
		unrooted: Ok(BTreeSet::new()),
		keep_note: None,
		cached: run.cached(&real_store),
		cache: run.cache.keys().cloned().collect(),
		run,
	};
	report
		.cached
		.extend(report.run.cache.values().flatten().cloned());
	if report.run.succeeded {
		report.missing = missing(store, &report.run)?;
		// What an output it did without is built from matters to nobody.
		report.missing.retain(|entry| entry.kind != "source");
		let needs = needed(store, &real_store, command, &report.run)?;
		report.needed = needs.paths;
		report.outside = needs.outside;
		report.unproven = needs.unknown.into_iter().collect();
		report.look_at_roots(args);
	} else {
		report.unproven = report
			.run
			.events("realise")
			.filter_map(|event| event["unprovable"].as_str().map(str::to_owned))
			.collect();
		report.missing = missing(store, &report.run)?;
		if report
			.missing
			.iter()
			.any(|entry| entry.kind == "input" && entry.needed)
		{
			locked_inputs(&report.run, command, &mut report.missing)?;
		}
	}
	Ok(report)
}

pub(super) fn check(args: Arguments) -> Result<ExitCode, Failure> {
	let command = prepare(&args)?;
	let shown = format!("noxi {}", args.parsed.operands.join(" "));
	let unproven = |error: String, before: &[Missing], staged: Option<&Staged>| {
		if args.has("json") {
			let mut value =
				json!({"command": args.parsed.operands, "result": "unproven", "reason": error});
			if let Some(staged) = staged {
				value["staged"] = staged.json(before);
			}
			print_json(&args.parsed, &value)?;
		} else {
			if let Some(staged) = staged {
				staged.show(&shown);
			}
			say!("not proven: `{shown}` was not run without a network");
			say!("  it could not be started in a network namespace: {error}");
		}
		Ok(ExitCode::from(UNPROVEN))
	};
	let mut report = match examine(&args, &command) {
		Ok(report) => report,
		Err(Refused::Namespace(error)) => return unproven(error, &[], None),
		Err(Refused::Failure(failure)) => return Err(failure),
	};
	let mut staged = None;
	let mut before = Vec::new();
	let lasting = |report: &Report| {
		report.result() == "ready"
			&& report.missing.is_empty()
			&& report.unrooted.as_ref().is_ok_and(BTreeSet::is_empty)
	};
	if args.has("stage") && !lasting(&report) {
		before = std::mem::take(&mut report.missing);
		if !args.has("json") {
			warn_line!("running `{shown}` with the network");
		}
		let online = match run(&command, false, false) {
			Ok(run) => run,
			Err(Refused::Namespace(error)) => return Err(Failure::Error(error)),
			Err(Refused::Failure(failure)) => return Err(failure),
		};
		if !online.succeeded {
			return Err(Failure::Error(format!(
				"`{shown}` fails with the network{}, so nothing was rooted ({}):\n{}",
				if report.run.succeeded { "" } else { " too" },
				online.status,
				online.errors
			)));
		}
		let opened = command_store::open(&args.parsed)?;
		let store = opened.store.as_ref();
		let mut paths = needed(store, &locations(&opened).0, &command, &online)?.paths;
		let directory = roots_directory(&args)?;
		root(store, &directory, &shown, &paths)?;
		let built = online.built();
		let made = staged.insert(Staged {
			substituted: substituted(store, &online, &built)?,
			built,
			downloaded: online
				.events("request")
				.filter(|event| matches!(event["status"].as_u64(), Some(200..=299)))
				.filter_map(|event| event["url"].as_str().map(str::to_owned))
				.collect(),
			directory,
			roots: paths.len(),
			planned: online.events("realise").any(|event| event["here"] != true),
		});
		drop(opened);
		report = match examine(&args, &command) {
			Ok(report) => report,
			Err(Refused::Namespace(error)) => return unproven(error, &before, Some(made)),
			Err(Refused::Failure(failure)) => return Err(failure),
		};
		// With everything there it may have taken another way.
		if report.run.succeeded
			&& report
				.unrooted
				.as_ref()
				.is_ok_and(|paths| !paths.is_empty())
		{
			paths.extend(report.needed.iter().cloned());
			let opened = command_store::open(&args.parsed)?;
			root(opened.store.as_ref(), &made.directory, &shown, &paths)?;
			made.roots = paths.len();
			drop(opened);
			report.look_at_roots(&args);
		}
	}
	if args.has("json") {
		print_json(
			&args.parsed,
			&to_json(&args, &report, &before, staged.as_ref()),
		)?;
	} else {
		show(&args, &shown, &report, staged.as_ref());
	}
	Ok(match report.result() {
		"ready" => ExitCode::SUCCESS,
		"unproven" => ExitCode::from(UNPROVEN),
		_ => ExitCode::FAILURE,
	})
}

/// The store paths a binary cache provided: the ones that were to come from
/// one, are there now, and were not built instead.
fn substituted(
	store: &dyn Store,
	run: &Run,
	built: &BTreeSet<String>,
) -> Result<BTreeSet<String>, Failure> {
	let mut outputs = BTreeSet::new();
	for drv in built.iter().filter_map(|drv| store_path(drv)) {
		outputs.extend(
			store
				.query_partial_derivation_output_map(&drv)?
				.into_values()
				.flatten(),
		);
	}
	let mut provided = BTreeSet::new();
	for event in run
		.events("realise")
		.filter(|event| event["refused"] != true)
	{
		for text in strings(&event["substitute"]) {
			if let Some(path) = store_path(&text)
				&& !outputs.contains(&path)
				&& store.is_valid_path(&path)?
			{
				provided.insert(text);
			}
		}
	}
	Ok(provided)
}

fn list(items: impl ExactSizeIterator<Item = (String, Option<String>)>) {
	let count = items.len();
	for (item, detail) in items.take(SHORT) {
		say!("    {item}");
		if let Some(detail) = detail {
			say!("      {detail}");
		}
	}
	if count > SHORT {
		say!("    and {} more (--json lists them)", count - SHORT);
	}
}

fn list_missing<'a>(entries: impl ExactSizeIterator<Item = &'a Missing>) {
	list(entries.map(|entry| (entry.name.clone(), Some(entry.detail.clone()))));
}

fn list_paths(paths: &BTreeSet<StorePath>) {
	list(paths.iter().map(|path| (path.to_absolute_path(), None)));
}

fn missing_json(entries: &[Missing]) -> Vec<Value> {
	entries
		.iter()
		.map(|entry| {
			json!({
				"kind": entry.kind,
				"name": entry.name,
				"detail": entry.detail,
				"needed": if entry.needed { json!(true) } else { Value::Null },
			})
		})
		.collect()
}

impl Staged {
	fn show(&self, shown: &str) {
		say!("staged: ran `{shown}` with the network");
		say!(
			"  {}, {} and {}{}",
			plural(
				self.downloaded.len(),
				"HTTP download by the evaluation",
				"HTTP downloads by the evaluation"
			),
			plural(
				self.substituted.len(),
				"path from a binary cache",
				"paths from binary caches"
			),
			plural(self.built.len(), "build", "builds"),
			if self.planned {
				", as the daemon planned them"
			} else {
				""
			}
		);
		say!(
			"  made {} in {}; remove the directory to give them up",
			plural(self.roots, "root", "roots"),
			self.directory.display()
		);
	}

	fn json(&self, before: &[Missing]) -> Value {
		json!({
			"missingBefore": missing_json(before),
			"built": self.built,
			"substituted": self.substituted,
			"fromPlan": self.planned,
			"downloaded": self.downloaded,
			"roots": self.directory,
		})
	}
}

fn program(run: &Run) -> Option<&str> {
	run.events("program").last()?["program"].as_str()
}

/// Whether `run` got as far as its program, and that failed.
fn program_failed(args: &Arguments, run: &Run) -> bool {
	args.has("execute")
		&& !run.succeeded
		&& run
			.events
			.last()
			.is_some_and(|event| event["event"] == "program")
}

/// Why a command that failed may have failed, as far as the record tells.
fn verdict(args: &Arguments, report: &Report, staged: bool) -> String {
	let run = &report.run;
	let mut failed = run.failed_builders().peekable();
	let program = program_failed(args, run);
	let cause = if report.needed_missing() {
		"it lacks what is listed below"
	} else if run.failed_building() && failed.peek().is_some() {
		if failed.all(|builder| builder["privateNetwork"] == true) {
			"it ended while it built locally, and the builder that failed is kept from the network in either case"
		} else {
			"it ended while it built locally, in a builder that may use the network, and whether it needed one is not known"
		}
	} else if run.failed_building() {
		"it ended at a request to build something here, no builder of which is known to have failed, and whether that needed a network is not known"
	} else if program {
		"the program it started failed, and whether that needed a network is not known"
	} else if !report.missing.is_empty() {
		"it went on without what is listed below, and whether it failed for want of that is not known"
	} else {
		"none of its recorded requests failed for want of one"
	};
	if staged && program {
		// Staging stops before the program.
		format!("failed without a network: {cause}")
	} else if staged {
		format!("failed without a network, and worked with it just before: {cause}")
	} else if report.needed_missing() {
		format!("failed without a network: {cause}")
	} else {
		format!("failed without a network, but it may fail with one too: {cause}")
	}
}

fn show(args: &Arguments, shown: &str, report: &Report, staged: Option<&Staged>) {
	if let Some(staged) = staged {
		staged.show(shown);
	}
	if report.run.succeeded {
		show_ready(args, shown, report, staged.is_some());
		return;
	}
	if !report.unproven.is_empty() {
		say!("not proven: `{shown}` was not run to its end without a network, because");
		for reason in &report.unproven {
			say!("  {reason}");
		}
		return;
	}
	say!(
		"not ready: `{shown}` {}",
		verdict(args, report, staged.is_some())
	);
	for (kind, title) in [
		("input", "flake inputs and fetched sources"),
		("metadata", "metadata and files"),
		("output", "outputs"),
		("source", "sources"),
		("path", "store paths"),
	] {
		for needed in [true, false] {
			let entries: Vec<_> = report
				.missing
				.iter()
				.filter(|entry| entry.kind == kind && entry.needed == needed)
				.collect();
			if entries.is_empty() {
				continue;
			}
			if needed {
				say!("  missing {title}:");
			} else if kind == "source" {
				say!(
					"  sources to build outputs from, if no binary cache that could not be asked has those:"
				);
			} else {
				say!("  not available either, but it may not need them:");
			}
			list_missing(entries.into_iter());
		}
	}
	if report
		.missing
		.iter()
		.any(|entry| entry.needed && matches!(entry.kind, "input" | "metadata"))
	{
		say!("  the evaluation ended there, so what it would need after that is not known");
	}
	if !args.has("execute") {
		if report.needed_missing() {
			say!("  its error: {}", last_line(&report.run.errors));
		} else {
			say!("  its error, which is the only other evidence of the cause:");
			for line in report.run.errors.lines() {
				say!("    {line}");
			}
		}
	}
	match (staged, report.needed_missing()) {
		(Some(_), _) => {}
		(None, true) => {
			say!("  --stage runs it with the network and roots what it used, if it works there")
		}
		(None, false) => say!("  --stage shows whether it works with the network"),
	}
}

fn show_ready(args: &Arguments, shown: &str, report: &Report, staged: bool) {
	if report.unproven.is_empty() {
		say!("ready: `{shown}` worked without a network");
	} else {
		say!(
			"not proven: `{shown}` worked without a network now, and whether it would again is not known, because"
		);
		list(
			report
				.unproven
				.iter()
				.map(|reason| (reason.clone(), None))
				.collect::<Vec<_>>()
				.into_iter(),
		);
	}
	say!("  it ran in a network namespace with only a loopback interface");
	if args.has("stage") && !staged {
		say!("  --stage had nothing to do and made no root");
	}
	let built = report.run.built();
	if !built.is_empty() {
		say!(
			"  it built {} there",
			plural(built.len(), "derivation", "derivations")
		);
	}
	match program(&report.run) {
		Some(program) if args.has("execute") => say!("  it started {program}"),
		Some(program) => say!(
			"  it did not start {program}; whether that needs a network is not known (--execute starts it)"
		),
		None => {}
	}
	if !report.missing.is_empty() {
		say!(
			"  it worked, but without these{}:",
			if staged {
				""
			} else {
				" (--stage tries to get them)"
			}
		);
		list_missing(report.missing.iter());
	}
	if !report.cached.is_empty() {
		say!(
			"  it had {} from the fetchers' cache{}, which no root keeps; without that it may need the network:",
			plural(report.cached.len(), "thing", "things"),
			report
				.cache
				.iter()
				.map(|directory| format!(" in {directory}"))
				.collect::<String>()
		);
		list(
			report
				.cached
				.iter()
				.map(|name| (name.clone(), None))
				.collect::<Vec<_>>()
				.into_iter(),
		);
	}
	match &report.unrooted {
		Ok(_) if report.needed.is_empty() => {
			say!(
				"  it was not seen to use a store path but ones it makes from its own expressions and files"
			)
		}
		Err(reason) => {
			say!(
				"  it was seen to use {}; whether a garbage collection would remove them is not known: {reason}",
				plural(report.needed.len(), "store path", "store paths")
			)
		}
		Ok(unrooted) if unrooted.is_empty() => say!(
			"  roots keep the {} it was seen to use from a garbage collection",
			plural(report.needed.len(), "store path", "store paths")
		),
		Ok(unrooted) => {
			say!(
				"  a garbage collection would remove {} it was seen to use{}:",
				plural(unrooted.len(), "store path", "store paths"),
				if args.has("stage") {
					""
				} else {
					" (--stage roots them)"
				}
			);
			list_paths(unrooted);
		}
	}
	if let Some(note) = &report.keep_note {
		say!("  {note}");
	}
	if !report.outside.is_empty() {
		say!(
			"  it also read {} in this host's {}, not in the store it used; what keeps them there was not looked at:",
			plural(report.outside.len(), "store path", "store paths"),
			store_dir()
		);
		list_paths(&report.outside);
	}
}

fn to_json(
	args: &Arguments,
	report: &Report,
	before: &[Missing],
	staged: Option<&Staged>,
) -> Value {
	let mut value = json!({
		"command": args.parsed.operands,
		"result": report.result(),
		"network": "namespace with only a loopback interface",
		"program": program(&report.run).map(|program| json!({
			"path": program,
			"started": args.has("execute"),
		})),
	});
	if report.run.succeeded {
		value["wentWithout"] = json!(missing_json(&report.missing));
		value["built"] = json!(report.run.built());
		let mut paths = BTreeMap::new();
		for path in &report.needed {
			paths.insert(
				path.to_absolute_path(),
				match &report.unrooted {
					Ok(unrooted) => json!({"rooted": !unrooted.contains(path)}),
					Err(_) => json!({"rooted": null}),
				},
			);
		}
		value["needs"] = json!(paths);
		value["fromHostStore"] = json!(
			report
				.outside
				.iter()
				.map(StorePath::to_absolute_path)
				.collect::<Vec<_>>()
		);
		value["fromFetcherCache"] = json!(report.cached);
		value["fetcherCache"] = json!(report.cache);
		if let Err(reason) = &report.unrooted {
			value["rootsUnknown"] = json!(reason);
		}
		if let Some(note) = &report.keep_note {
			value["rootsNote"] = json!(note);
		}
	} else {
		value["missing"] = json!(missing_json(&report.missing));
		value["failedBuilding"] = json!(report.run.failed_building());
		value["failedBuilders"] = json!(
			report
				.run
				.failed_builders()
				.map(|builder| json!({
					"drvPath": builder["drvPath"],
					"privateNetwork": builder["privateNetwork"],
				}))
				.collect::<Vec<_>>()
		);
		if report.unproven.is_empty() {
			value["reason"] = json!(verdict(args, report, staged.is_some()));
		}
		value["worksWithNetwork"] = if staged.is_some() && !program_failed(args, &report.run) {
			json!(true)
		} else {
			Value::Null
		};
		value["error"] = json!(report.run.errors);
	}
	if !report.unproven.is_empty() {
		value["reason"] = json!(report.unproven.join("; "));
	}
	if args.has("stage") {
		value["staged"] = staged.map_or(Value::Null, |staged| staged.json(before));
	}
	value
}
