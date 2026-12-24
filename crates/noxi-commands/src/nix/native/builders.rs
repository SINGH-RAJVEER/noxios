//! `noxi builders`: the pool of remote builders that the build hook uses,
//! with machines from the `builders` setting and noxi's state about them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nix_compat::nixcpp::machines::Machine;
use nix_compat::nixcpp::settings::Settings;
use nix_compat::nixcpp::store_reference::{StoreReference, Variant};
use nix_compat::nixcpp::url::Authority;
use noxi_build::adaptive;
use noxi_build::interrupt;
use noxi_build::settings::BuildSettings;
use noxi_build::state_file::plain_text;
use serde_json::{Value, json};

use super::Arguments;
use crate::builder_pool::{self, History, Policy, Pool, Running};
use crate::cli::Failure;

pub(super) const STATUS_USAGE: &str = "Usage: noxi builders status [--json] [--history]

Show the machines of the builders setting with what the build hook knows
about them: whether they are drained, whether the last connection worked,
the memory builds may use there and how many builds of this store run on
them now. Machines it knows that are no longer configured are listed too.
The state is kept in the state directory of the store (see --store).

  --history  list how long earlier builds took on each machine
  --json     print everything as JSON";

pub(super) const DRAIN_USAGE: &str = "Usage: noxi builders drain [--wait] MACHINE...

Give the machines no new builds of this store; builds running on them
finish. With --wait, return once none runs any more. The build hook then
builds on other machines, or locally if it may. MACHINE is a store URI of
the builders setting, or a host, which means every configured machine on it.
Builds that other computers or stores send to the machines are not seen.";

pub(super) const UNDRAIN_USAGE: &str = "Usage: noxi builders undrain MACHINE...

Give drained machines builds again. A machine that is no longer in the
builders setting is forgotten.";

pub(super) const PROBE_USAGE: &str =
	"Usage: noxi builders probe [--json] [--limit SECONDS] [MACHINE...]

Connect to the machines, all of them without operands, at the same time, and
record whether they can be reached. A machine that does not answer within
the limit, 15 seconds unless --limit gives another, counts as unreachable.
Exits with 1 if one cannot be reached.";

pub(super) const MEMORY_USAGE: &str =
	"Usage: noxi builders memory [--pass-for SECONDS] MACHINE [SIZE|none]

Show or set the memory that builds sent to the machine may need together,
with an optional K, M or G suffix. The build hook then counts each build
with the peak its derivation reached in local builds measured with
NOXI_ADAPTIVE_JOBS, or 1G if there is none, and sends the machine no further
build that does not fit. 'none' removes the limit. Later builds that fit may
pass one that does not, but once it has waited for the time --pass-for gives,
60 seconds by default, the machine gets only builds that leave room for it.";

pub(super) const POLICY_USAGE: &str = "Usage: noxi builders policy [static|cost]

Show or select how the build hook chooses a machine. 'static' is CppNix's
choice by load relative to speed. 'cost' chooses the machine that is
expected to finish the build soonest, from the time the derivation took on
each machine before, waits for a busy one if that is expected to take less
than half the time, and uses a machine that could not be reached only if
nothing else is left, for a while or until a probe reaches it.";

/// The store's state directory and the configured machines.
fn context(args: &Arguments) -> Result<(PathBuf, Vec<Machine>), Failure> {
	let opened = super::super::command_store::open(&args.parsed)?;
	let (_, state_dir) = super::locations(&opened);
	let settings = &args.parsed.settings;
	let build = BuildSettings::from_settings(settings);
	let mut warnings = Vec::new();
	let machines = Machine::parse_config(
		&BTreeSet::from([build.system.clone()]),
		settings.get("builders").unwrap_or_default(),
		&std::env::current_dir()?,
		&mut warnings,
	)
	.map_err(|e| Failure::Error(e.to_string()))?;
	for warning in warnings {
		nix_compat::log::logger::warn(&warning);
	}
	Ok((state_dir, machines))
}

fn load(state_dir: &Path) -> Result<Option<Pool>, Failure> {
	Pool::load(state_dir).map_err(|error| {
		Failure::Error(format!(
			"cannot use the builder pool: {error}; the pool starts afresh, without drained machines, once the file is removed"
		))
	})
}

/// Whether an operand names the machine `reference`: its URI, with or
/// without parameters, or its host, with or without the user and port.
fn names(reference: &StoreReference, name: &str) -> bool {
	if reference.render(true) == name || reference.render(false) == name {
		return true;
	}
	let Variant::Specified { authority, .. } = &reference.variant else {
		return false;
	};
	if authority.is_empty() {
		return false;
	}
	let without_user = authority
		.rsplit_once('@')
		.map_or(&**authority, |(_, host)| host);
	authority == name
		|| without_user == name
		|| Authority::parse(authority).is_ok_and(|authority| authority.host == name)
}

/// The URIs of the machines the operands name, each once: every configured
/// machine an operand matches and, if `pool` is given, every machine it
/// knows that is not configured any more.
fn find(
	machines: &[Machine],
	pool: Option<&Pool>,
	operands: &[String],
) -> Result<Vec<String>, Failure> {
	let mut known: Vec<StoreReference> = machines.iter().map(|m| m.store_uri.clone()).collect();
	for uri in pool.into_iter().flat_map(|pool| pool.machines.keys()) {
		known.extend(StoreReference::parse(
			uri,
			&Default::default(),
			Path::new("/"),
			&mut Vec::new(),
		));
	}
	let mut found: Vec<String> = Vec::new();
	for name in operands {
		let matching: Vec<String> = known
			.iter()
			.filter(|reference| names(reference, name))
			.map(|reference| reference.render(true))
			.collect();
		if matching.is_empty() {
			return Err(Failure::Error(format!(
				"no machine '{name}' in the builders setting; 'noxi builders status' lists them"
			)));
		}
		for uri in matching {
			if !found.contains(&uri) {
				found.push(uri);
			}
		}
	}
	Ok(found)
}

fn configured(machines: &[Machine]) -> Vec<String> {
	let mut uris: Vec<String> = Vec::new();
	for machine in machines {
		let uri = machine.store_uri.render(true);
		if !uris.contains(&uri) {
			uris.push(uri);
		}
	}
	uris
}

fn change(error: String) -> Failure {
	Failure::Error(format!("cannot change the builder pool: {error}"))
}

fn builds(count: usize) -> String {
	match count {
		1 => "1 build".to_owned(),
		count => format!("{count} builds"),
	}
}

const MIB: u64 = 1024 * 1024;

pub(super) fn status(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	let pool = load(&state_dir)?;
	let policy = pool.as_ref().map(|pool| pool.policy);
	let now = builder_pool::now();
	let uris = configured(&machines);
	let (running, unknown) = match builder_pool::running(&state_dir, &uris, || ()) {
		Ok((running, ())) => (Some(running), None),
		Err(error) => (None, Some(error)),
	};
	let history = if args.has("history") || args.has("json") {
		History::load(&state_dir)
	} else {
		History::default()
	};
	let state_json = |uri: &str| {
		let state = pool
			.as_ref()
			.map(|pool| pool.machine(uri))
			.unwrap_or_default();
		json!({
			"uri": uri,
			"drained": state.drained,
			"drainedAt": state.drained_at,
			"memoryBytes": state.memory,
			"passForSeconds": state.memory.map(|_| state.pass_for.unwrap_or(builder_pool::PASS_FOR)),
			"available": state.available,
			"checkedAt": state.checked_at,
			"failures": state.failures,
			"error": state.error,
			"latencyMs": state.latency_ms,
			// Only the cost policy leaves the machine out meanwhile.
			"retryInSeconds": state.backoff(now).filter(|_| policy == Some(Policy::Cost)),
		})
	};
	let builds_json = |uri: &str| -> Value {
		let names = history.0.get(uri).into_iter().flatten();
		names
			.map(|(name, builds)| {
				json!({
					"name": name,
					"succeeded": builds.succeeded,
					"failed": builds.failed,
					"meanSeconds": builds.mean(),
				})
			})
			.collect()
	};
	let rows: Vec<Value> = machines
		.iter()
		.map(|machine| {
			let uri = machine.store_uri.render(true);
			let running = running.as_ref().and_then(|running| {
				let at = uris.iter().position(|known| *known == uri)?;
				Some(&running[at])
			});
			let mut row = state_json(&uri);
			for (key, value) in [
				("systems", json!(machine.system_types)),
				("maxJobs", json!(machine.max_jobs)),
				("speedFactor", json!(machine.speed_factor)),
				("supportedFeatures", json!(machine.supported_features)),
				("mandatoryFeatures", json!(machine.mandatory_features)),
				("runningBuilds", json!(running.map(Vec::len))),
				(
					"running",
					json!(running.map(|running| {
						running
							.iter()
							.map(|build| json!({ "name": build.name, "memoryBytes": build.memory }))
							.collect::<Vec<_>>()
					})),
				),
				("history", builds_json(&uri)),
			] {
				row[key] = value;
			}
			row
		})
		.collect();
	let others: Vec<Value> = pool
		.iter()
		.flat_map(|pool| pool.machines.keys())
		.filter(|uri| !uris.contains(uri))
		.map(|uri| state_json(uri))
		.collect();
	if args.has("json") {
		let document = json!({
			"stateFile": builder_pool::path(&state_dir),
			"pool": pool.is_some(),
			"policy": policy.map(Policy::name),
			"machines": rows,
			"notConfigured": others,
			"runningBuildsUnknown": unknown,
		});
		println!("{}", serde_json::to_string_pretty(&document).unwrap());
		return Ok(ExitCode::SUCCESS);
	}
	match policy {
		None => println!(
			"No builder pool is set up for this store: machines are chosen as CppNix chooses them, and nothing is recorded. 'noxi builders policy static' or 'cost' sets one up."
		),
		Some(policy) => println!(
			"Policy: {} ({})",
			policy.name(),
			builder_pool::path(&state_dir).display()
		),
	}
	if machines.is_empty() {
		println!("The builders setting names no machines.");
	}
	if let Some(error) = &unknown {
		println!("Whether builds run on the machines is unknown: {error}");
	}
	for row in &rows {
		let uri = row["uri"].as_str().unwrap_or_default();
		let mut state = describe(row);
		if let Some(count) = row["runningBuilds"].as_u64() {
			state.push(format!("{} running", builds(count as usize)));
		}
		state.push(format!("max-jobs {}", row["maxJobs"]));
		if let Some(bytes) = row["memoryBytes"].as_u64() {
			state.push(format!("{} MiB of memory for builds", bytes / MIB));
		}
		println!("{uri}: {}", state.join(", "));
		if !args.has("history") {
			continue;
		}
		for build in row["history"].as_array().into_iter().flatten() {
			println!(
				"  {}: {} succeeded, {} failed{}",
				build["name"].as_str().unwrap_or_default(),
				build["succeeded"],
				build["failed"],
				build["meanSeconds"]
					.as_f64()
					.map_or(String::new(), |mean| format!(", {mean:.1} s on average"))
			);
		}
	}
	for row in &others {
		println!(
			"{}: not in the builders setting, {}",
			row["uri"].as_str().unwrap_or_default(),
			describe(row).join(", ")
		);
	}
	Ok(ExitCode::SUCCESS)
}

/// What the pool knows of a machine, in words.
fn describe(row: &Value) -> Vec<String> {
	let mut state = Vec::new();
	if row["drained"] == true {
		state.push("drained".to_owned());
	}
	state.push(match row["available"].as_bool() {
		Some(true) => format!(
			"reachable when last contacted ({} ms)",
			row["latencyMs"].as_u64().unwrap_or(0)
		),
		Some(false) => format!(
			"unreachable when last contacted: {}{}",
			row["error"].as_str().unwrap_or("unknown error"),
			row["retryInSeconds"]
				.as_u64()
				.map_or(String::new(), |left| {
					format!(", used only if nothing else is left for {left} s")
				})
		),
		None => "not contacted yet".to_owned(),
	});
	state
}

pub(super) fn drain(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	if args.parsed.operands.is_empty() {
		return Err(Failure::Usage(
			"builders drain needs at least one machine".into(),
		));
	}
	load(&state_dir)?;
	let uris = find(&machines, None, &args.parsed.operands)?;
	let counted = builder_pool::set_drained(&state_dir, &uris, true).map_err(change)?;
	match &counted {
		Ok(running) => {
			for (uri, running) in uris.iter().zip(running) {
				match running.len() {
					0 => println!("{uri}: drained, no build of this store runs there"),
					1 => println!("{uri}: drained, 1 build of this store finishes there"),
					count => println!("{uri}: drained, {count} builds of this store finish there"),
				}
			}
		}
		Err(_) => {
			for uri in &uris {
				println!("{uri}: drained; whether builds run there is unknown");
			}
		}
	}
	let unknown = |error: String| {
		Failure::Error(format!(
			"whether builds still run on the drained machines is unknown: {error}"
		))
	};
	let mut running = counted.map_err(unknown)?;
	if !args.has("wait") {
		return Ok(ExitCode::SUCCESS);
	}
	let mut announced = None;
	loop {
		let left = running.iter().map(Vec::len).sum::<usize>();
		if left == 0 {
			break;
		}
		if announced != Some(left) {
			println!("waiting for {} on the drained machines", builds(left));
			announced = Some(left);
		}
		for _ in 0..5 {
			if interrupt::interrupted() {
				return Err(Failure::Error(interrupt::MESSAGE.to_owned()));
			}
			std::thread::sleep(Duration::from_millis(100));
		}
		// Whether they are still drained is read while no hook can take a
		// slot, so what is said below held at one moment.
		let (now, pool): (Vec<Running>, _) =
			builder_pool::running(&state_dir, &uris, || Pool::load(&state_dir)).map_err(unknown)?;
		let pool = pool.map_err(unknown)?;
		if let Some(uri) = uris
			.iter()
			.find(|uri| !pool.as_ref().is_some_and(|pool| pool.machine(uri).drained))
		{
			return Err(Failure::Error(format!(
				"'{uri}' is no longer drained, so it may get new builds"
			)));
		}
		running = now;
	}
	println!("no build of this store runs on the drained machines");
	Ok(ExitCode::SUCCESS)
}

pub(super) fn undrain(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	if args.parsed.operands.is_empty() {
		return Err(Failure::Usage(
			"builders undrain needs at least one machine".into(),
		));
	}
	let pool = load(&state_dir)?;
	let uris = find(&machines, pool.as_ref(), &args.parsed.operands)?;
	let known = configured(&machines);
	let (kept, gone): (Vec<String>, Vec<String>) =
		uris.into_iter().partition(|uri| known.contains(uri));
	if !kept.is_empty() {
		let _ = builder_pool::set_drained(&state_dir, &kept, false).map_err(change)?;
	}
	if !gone.is_empty() {
		builder_pool::forget(&state_dir, &gone).map_err(change)?;
	}
	for uri in kept {
		println!("{uri}: gets builds again");
	}
	for uri in gone {
		println!("{uri}: forgotten; it is not in the builders setting");
	}
	Ok(ExitCode::SUCCESS)
}

/// The processes the thread `task` of this process started that still run,
/// and theirs.
fn descendants(task: libc::pid_t) -> Vec<libc::pid_t> {
	let children = |path: String| -> Vec<libc::pid_t> {
		std::fs::read_to_string(path)
			.unwrap_or_default()
			.split_whitespace()
			.filter_map(|pid| pid.parse().ok())
			.collect()
	};
	let mut found = children(format!("/proc/self/task/{task}/children"));
	let mut next = 0;
	while let Some(pid) = found.get(next).copied() {
		next += 1;
		for entry in std::fs::read_dir(format!("/proc/{pid}/task"))
			.into_iter()
			.flatten()
			.flatten()
		{
			found.extend(children(format!("{}/children", entry.path().display())));
		}
	}
	found
}

/// Connect to a machine in a thread of its own, which sends its number and
/// the result. Returns the thread's id for [`descendants`].
fn connect(
	index: usize,
	reference: StoreReference,
	settings: Settings,
	results: mpsc::Sender<(usize, Result<Duration, String>)>,
) -> Option<libc::pid_t> {
	let (id, started) = mpsc::channel();
	std::thread::Builder::new()
		.name("probe".into())
		.spawn(move || {
			// SAFETY: gettid has no preconditions.
			let _ = id.send(unsafe { libc::syscall(libc::SYS_gettid) } as libc::pid_t);
			let begin = Instant::now();
			let result = crate::machine::open(&reference, &settings)
				.and_then(|peer| peer.connect().map_err(|e| e.to_string()))
				.map(|()| begin.elapsed());
			let _ = results.send((index, result));
		})
		.ok()?;
	started.recv().ok()
}

pub(super) fn probe(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	let limit = match args.own.get("limit").and_then(|values| values.first()) {
		None => 15,
		Some(value) => value
			.parse::<u64>()
			.ok()
			.filter(|limit| (1..=86400).contains(limit))
			.ok_or_else(|| Failure::Usage(format!("'{value}' is not a number of seconds")))?,
	};
	if load(&state_dir)?.is_none() {
		builder_pool::set_policy(&state_dir, Policy::Static).map_err(change)?;
	}
	let uris = if args.parsed.operands.is_empty() {
		configured(&machines)
	} else {
		find(&machines, None, &args.parsed.operands)?
	};
	let (sender, receiver) = mpsc::channel();
	let mut tasks = Vec::new();
	for (index, uri) in uris.iter().enumerate() {
		let machine = machines
			.iter()
			.find(|machine| machine.store_uri.render(true) == *uri)
			.expect("found among the machines");
		tasks.push(connect(
			index,
			crate::machine::complete_reference(machine),
			args.parsed.settings.clone(),
			sender.clone(),
		));
	}
	let deadline = Instant::now() + Duration::from_secs(limit);
	let mut results: Vec<Option<Value>> = vec![None; uris.len()];
	let mut finish = |index: usize, result: Result<Duration, String>| {
		let uri = &uris[index];
		let result = result.map_err(|error| plain_text(&error));
		builder_pool::record_connection(
			&state_dir,
			uri,
			result.as_ref().copied().map_err(String::as_str),
		);
		let row = match result {
			Ok(latency) => {
				let latency = latency.as_millis() as u64;
				if !args.has("json") {
					println!("{uri}: reachable ({latency} ms)");
				}
				json!({ "uri": uri, "available": true, "latencyMs": latency })
			}
			Err(error) => {
				if !args.has("json") {
					println!("{uri}: unreachable: {error}");
				}
				json!({ "uri": uri, "available": false, "error": error })
			}
		};
		results[index] = Some(row);
	};
	let mut left: BTreeSet<usize> = (0..uris.len()).collect();
	// The threads that wait for an answer end with their `ssh`.
	let give_up = |left: &BTreeSet<usize>| {
		for task in left.iter().filter_map(|index| tasks[*index]) {
			for pid in descendants(task) {
				// SAFETY: signalling a process this one started.
				unsafe { libc::kill(pid, libc::SIGTERM) };
			}
		}
	};
	while !left.is_empty() && Instant::now() < deadline {
		let answer = receiver.recv_timeout(Duration::from_millis(100));
		// An interruption ends `ssh` too, which says nothing about the
		// machine.
		if interrupt::interrupted()
			|| matches!(answer, Ok((_, Err(_)))) && builder_pool::interrupted_meanwhile()
		{
			give_up(&left);
			return Err(Failure::Error(interrupt::MESSAGE.to_owned()));
		}
		if let Ok((index, result)) = answer {
			left.remove(&index);
			finish(index, result);
		}
	}
	give_up(&left);
	for index in &left {
		finish(*index, Err(format!("no answer within {limit} s")));
	}
	let results: Vec<Value> = results.into_iter().flatten().collect();
	if args.has("json") {
		println!("{}", serde_json::to_string_pretty(&results).unwrap());
	}
	Ok(
		if results.iter().all(|result| result["available"] == true) {
			ExitCode::SUCCESS
		} else {
			ExitCode::FAILURE
		},
	)
}

pub(super) fn memory(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	let (name, size) = match args.parsed.operands.as_slice() {
		[name] => (name, None),
		[name, size] => (name, Some(size)),
		_ => {
			return Err(Failure::Usage(
				"builders memory takes a machine and a size".into(),
			));
		}
	};
	let pass_for = args
		.own
		.get("pass-for")
		.and_then(|values| values.first())
		.map(|value| {
			value.parse::<u64>().map_err(|_| {
				Failure::Usage(format!(
					"'{value}' is not a number of seconds for --pass-for"
				))
			})
		})
		.transpose()?;
	if pass_for.is_some() && size.is_none_or(|size| size == "none") {
		return Err(Failure::Usage(
			"--pass-for needs a memory limit: give the size as well".into(),
		));
	}
	let mut pool = load(&state_dir)?;
	let uris = find(&machines, None, std::slice::from_ref(name))?;
	if let Some(size) = size {
		let bytes = match size.as_str() {
			"none" => None,
			size => Some(
				adaptive::bytes(size)
					.filter(|bytes| *bytes > 0)
					.ok_or_else(|| {
						Failure::Usage(format!("'{size}' is not a size such as 8G, or 'none'"))
					})?,
			),
		};
		for uri in &uris {
			builder_pool::set_memory(&state_dir, uri, bytes, pass_for).map_err(change)?;
		}
		pool = load(&state_dir)?;
	}
	for uri in uris {
		let state = pool
			.as_ref()
			.map(|pool| pool.machine(&uri))
			.unwrap_or_default();
		println!(
			"{uri}: {}",
			state
				.memory
				.map_or("no memory limit for builds".into(), |bytes| format!(
					"{} MiB of memory for builds; others pass one that does not fit for {} s",
					bytes / MIB,
					state.pass_for.unwrap_or(builder_pool::PASS_FOR)
				))
		);
	}
	Ok(ExitCode::SUCCESS)
}

pub(super) fn policy(args: Arguments) -> Result<ExitCode, Failure> {
	let opened = super::super::command_store::open(&args.parsed)?;
	let (_, state_dir) = super::locations(&opened);
	let pool = load(&state_dir)?;
	match args.parsed.operands.as_slice() {
		[] => {
			match pool {
				Some(pool) => println!("{}", pool.policy.name()),
				None => println!("none (CppNix's choice, nothing recorded)"),
			}
			Ok(ExitCode::SUCCESS)
		}
		[name] => {
			let policy = Policy::parse(name).ok_or_else(|| {
				Failure::Usage(format!("unknown policy '{name}'; use 'static' or 'cost'"))
			})?;
			builder_pool::set_policy(&state_dir, policy).map_err(change)?;
			println!(
				"{} ({})",
				policy.name(),
				builder_pool::path(&state_dir).display()
			);
			Ok(ExitCode::SUCCESS)
		}
		_ => Err(Failure::Usage("builders policy takes one policy".into())),
	}
}
