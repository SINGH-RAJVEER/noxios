//! `noxi builders`: the pool of remote builders that the build hook uses,
//! with machines from the `builders` setting and noxi's state about them.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use nix_compat::nixcpp::machines::Machine;
use noxi_build::settings::BuildSettings;
use serde_json::{Value, json};

use super::Arguments;
use crate::builder_pool::{self, Policy, Pool};
use crate::cli::Failure;

pub(super) const STATUS_USAGE: &str = "Usage: noxi builders status [--json]

Show the machines of the builders setting with what the build hook knows
about them: whether they are drained, whether the last connection worked,
how many builds run on them now, and how long earlier builds took there.
The state is kept in the state directory of the store (see --store).";

pub(super) const DRAIN_USAGE: &str = "Usage: noxi builders drain [--wait] MACHINE...

Give the machines no new builds; builds running on them finish. With
--wait, return once none runs any more. The build hook then builds on other
machines, or locally if it may.";

pub(super) const UNDRAIN_USAGE: &str = "Usage: noxi builders undrain MACHINE...

Give drained machines builds again.";

pub(super) const PROBE_USAGE: &str = "Usage: noxi builders probe [--json] [MACHINE...]

Connect to the machines, all of them without operands, and record whether
they can be reached. Exits with 1 if one cannot.";

pub(super) const POLICY_USAGE: &str = "Usage: noxi builders policy [static|cost]

Show or select how the build hook chooses a machine. 'static' is CppNix's
choice by load relative to speed. 'cost' chooses the machine that is
expected to finish the build soonest, from the time the derivation took on
each machine before, and skips machines that could not be reached for a
while, until they are probed again.";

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

/// The configured machine an operand names: its URI, with or without
/// parameters, or its host.
fn find<'a>(machines: &'a [Machine], name: &str) -> Result<&'a Machine, Failure> {
	machines
		.iter()
		.find(|machine| {
			machine.store_uri.render(true) == name
				|| machine.store_uri.render(false) == name
				|| matches!(
					&machine.store_uri.variant,
					nix_compat::nixcpp::store_reference::Variant::Specified { authority, .. } if authority == name
				)
		})
		.ok_or_else(|| {
			Failure::Error(format!(
				"no machine '{name}' in the builders setting; 'noxi builders status' lists them"
			))
		})
}

fn io(error: std::io::Error) -> Failure {
	Failure::Error(format!("cannot change the builder pool: {error}"))
}

fn busy(state_dir: &Path, machine: &Machine) -> Option<u32> {
	builder_pool::busy_slots(
		&state_dir.join("current-load"),
		&machine.store_uri.render(true),
		machine.max_jobs,
	)
}

pub(super) fn status(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	let pool = Pool::load(&state_dir);
	let now = builder_pool::now();
	let rows: Vec<Value> = machines
		.iter()
		.map(|machine| {
			let uri = machine.store_uri.render(true);
			let state = pool
				.as_ref()
				.map(|pool| pool.machine(&uri))
				.unwrap_or_default();
			let history = pool
				.as_ref()
				.and_then(|pool| pool.history.get(&uri))
				.cloned()
				.unwrap_or_default();
			json!({
				"uri": uri,
				"systems": machine.system_types,
				"maxJobs": machine.max_jobs,
				"speedFactor": machine.speed_factor,
				"supportedFeatures": machine.supported_features,
				"mandatoryFeatures": machine.mandatory_features,
				"drained": state.drained,
				"drainedAt": state.drained_at,
				"available": state.available,
				"checkedAt": state.checked_at,
				"failures": state.failures,
				"error": state.error,
				"latencyMs": state.latency_ms,
				"retryInSeconds": state.backoff(now),
				"runningBuilds": busy(&state_dir, machine),
				"history": history.iter().map(|(name, builds)| json!({
					"name": name,
					"succeeded": builds.succeeded,
					"failed": builds.failed,
					"meanSeconds": builds.mean(),
				})).collect::<Vec<_>>(),
			})
		})
		.collect();
	let policy = pool.as_ref().map(|pool| pool.policy);
	if args.has("json") {
		let document = json!({
			"stateFile": builder_pool::path(&state_dir),
			"pool": pool.is_some(),
			"policy": policy.map(Policy::name),
			"machines": rows,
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
	for row in &rows {
		let uri = row["uri"].as_str().unwrap_or_default();
		let mut state = Vec::new();
		if row["drained"] == true {
			state.push("drained".to_owned());
		}
		match row["available"].as_bool() {
			Some(true) => state.push(format!(
				"reachable ({} ms)",
				row["latencyMs"].as_u64().unwrap_or(0)
			)),
			Some(false) => state.push(format!(
				"unreachable: {}{}",
				row["error"].as_str().unwrap_or("unknown error"),
				row["retryInSeconds"]
					.as_u64()
					.map_or(String::new(), |left| format!(", retried in {left} s"))
			)),
			None => state.push("not contacted yet".to_owned()),
		}
		match row["runningBuilds"].as_u64() {
			Some(running) => state.push(format!("{running} of {} slots busy", row["maxJobs"])),
			None => state.push("busy slots unknown (no /proc/locks)".to_owned()),
		}
		println!("{uri}: {}", state.join(", "));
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
	Ok(ExitCode::SUCCESS)
}

fn set_drained(args: Arguments, drained: bool) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	if args.parsed.operands.is_empty() {
		return Err(Failure::Usage(format!(
			"builders {} needs at least one machine",
			if drained { "drain" } else { "undrain" }
		)));
	}
	let chosen = args
		.parsed
		.operands
		.iter()
		.map(|name| find(&machines, name))
		.collect::<Result<Vec<_>, _>>()?;
	for machine in &chosen {
		let uri = machine.store_uri.render(true);
		builder_pool::set_drained(&state_dir, &uri, drained).map_err(io)?;
		let running = busy(&state_dir, machine);
		match (drained, running) {
			(true, Some(0)) => println!("{uri}: drained, no build runs there"),
			(true, Some(running)) => {
				println!("{uri}: drained, {running} running builds finish there")
			}
			(true, None) => println!("{uri}: drained; whether builds run there is unknown"),
			(false, _) => println!("{uri}: gets builds again"),
		}
	}
	if drained && args.has("wait") {
		for machine in &chosen {
			let mut announced = false;
			while let Some(running) = busy(&state_dir, machine).filter(|n| *n > 0) {
				if !announced {
					println!(
						"waiting for {running} builds on {}",
						machine.store_uri.render(true)
					);
					announced = true;
				}
				std::thread::sleep(Duration::from_millis(500));
			}
		}
		println!("no build runs on the drained machines");
	}
	Ok(ExitCode::SUCCESS)
}

pub(super) fn drain(args: Arguments) -> Result<ExitCode, Failure> {
	set_drained(args, true)
}

pub(super) fn undrain(args: Arguments) -> Result<ExitCode, Failure> {
	set_drained(args, false)
}

pub(super) fn probe(args: Arguments) -> Result<ExitCode, Failure> {
	let (state_dir, machines) = context(&args)?;
	let chosen: Vec<&Machine> = if args.parsed.operands.is_empty() {
		machines.iter().collect()
	} else {
		args.parsed
			.operands
			.iter()
			.map(|name| find(&machines, name))
			.collect::<Result<_, _>>()?
	};
	if Pool::load(&state_dir).is_none() {
		builder_pool::set_policy(&state_dir, Policy::Static).map_err(io)?;
	}
	let mut results = Vec::new();
	let mut all_reachable = true;
	for machine in chosen {
		let uri = machine.store_uri.render(true);
		let started = Instant::now();
		let connected = crate::machine::open(
			&crate::machine::complete_reference(machine),
			&args.parsed.settings,
		)
		.and_then(|peer| peer.connect().map_err(|e| e.to_string()));
		let elapsed = started.elapsed();
		builder_pool::record_connection(
			&state_dir,
			&uri,
			connected.as_ref().map(|_| elapsed).map_err(String::as_str),
		);
		all_reachable &= connected.is_ok();
		results.push(match connected {
			Ok(()) => {
				json!({ "uri": uri, "available": true, "latencyMs": elapsed.as_millis() as u64 })
			}
			Err(error) => json!({ "uri": uri, "available": false, "error": error }),
		});
	}
	if args.has("json") {
		println!("{}", serde_json::to_string_pretty(&results).unwrap());
	} else {
		for result in &results {
			match result["available"].as_bool() {
				Some(true) => println!(
					"{}: reachable ({} ms)",
					result["uri"].as_str().unwrap_or_default(),
					result["latencyMs"]
				),
				_ => println!(
					"{}: unreachable: {}",
					result["uri"].as_str().unwrap_or_default(),
					result["error"].as_str().unwrap_or_default()
				),
			}
		}
	}
	Ok(if all_reachable {
		ExitCode::SUCCESS
	} else {
		ExitCode::FAILURE
	})
}

pub(super) fn policy(args: Arguments) -> Result<ExitCode, Failure> {
	let opened = super::super::command_store::open(&args.parsed)?;
	let (_, state_dir) = super::locations(&opened);
	match args.parsed.operands.as_slice() {
		[] => {
			match Pool::load(&state_dir) {
				Some(pool) => println!("{}", pool.policy.name()),
				None => println!("none (CppNix's choice, nothing recorded)"),
			}
			Ok(ExitCode::SUCCESS)
		}
		[name] => {
			let policy = Policy::parse(name).ok_or_else(|| {
				Failure::Usage(format!("unknown policy '{name}'; use 'static' or 'cost'"))
			})?;
			builder_pool::set_policy(&state_dir, policy).map_err(io)?;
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
