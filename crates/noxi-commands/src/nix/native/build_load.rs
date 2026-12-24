//! `noxi build-load`: what the adaptive scheduling of local builds reads
//! now, whether it would start another build, and the memory and time
//! earlier builds of each derivation took.

use std::collections::BTreeSet;
use std::process::ExitCode;
use std::time::Duration;

use noxi_build::adaptive::{self, Estimate, History, Monitor, Policy, Readings};
use noxi_build::running::Registry;
use serde_json::{Value, json};

use super::Arguments;
use crate::cli::Failure;

pub(super) const USAGE: &str = "Usage: noxi build-load [--json] [--history]

Show the readings the adaptive scheduling of local builds uses: memory
pressure, available memory and load, the builds that run on the store with
the scheduling enabled, whether another one that was never measured would
start next to running ones, and what earlier builds of each derivation
needed.

The scheduling is enabled by the environment variable NOXI_ADAPTIVE_JOBS of
the process that builds: a command, or the daemon for builds through it.
Without it, max-jobs alone limits the builds.

  --history  list the measured derivations
  --json     print everything as JSON";

const MIB: u64 = 1024 * 1024;

fn mib(bytes: u64) -> String {
	format!("{} MiB", bytes / MIB)
}

fn result_json<T: Clone + Into<Value>>(result: &Result<T, String>) -> Value {
	match result {
		Ok(value) => value.clone().into(),
		Err(error) => json!({ "error": error }),
	}
}

pub(super) fn run(args: Arguments) -> Result<ExitCode, Failure> {
	if !args.parsed.operands.is_empty() {
		return Err(Failure::Usage("build-load takes no operands".into()));
	}
	let opened = super::super::command_store::open(&args.parsed)?;
	let (_, state_dir) = super::locations(&opened);
	let variable = std::env::var(adaptive::VARIABLE).ok();
	let (policy, enabled, error) = match adaptive::parse(variable.as_deref().unwrap_or("")) {
		Ok(Some(policy)) => (policy, true, None),
		Ok(None) => (Policy::default(), false, None),
		Err(error) => (Policy::default(), false, Some(error)),
	};
	let mut monitor = Monitor::new(policy);
	// The second reading measures the stall since the first.
	monitor.read();
	std::thread::sleep(Duration::from_millis(300));
	let readings = monitor.read();
	let reserve = monitor.reserve(&readings);
	let running = Registry::lock(&state_dir, false, Duration::from_secs(5)).and_then(|registry| {
		registry.map_or_else(
			|| Ok(Vec::new()),
			|registry| registry.others(&BTreeSet::new()),
		)
	});
	let committed = running.as_ref().ok().map(|running| {
		running
			.iter()
			.fold(0, |sum: u64, build| sum.saturating_add(build.outstanding()))
	});
	let hold = monitor.hold(
		&readings,
		"a build",
		Estimate::Assumed(monitor.policy.unmeasured),
		committed,
	);
	let history = History::load(&state_dir);
	let mut measured: Vec<_> = history.derivations.iter().collect();
	measured.sort_by(|(a, x), (b, y)| y.peak().cmp(&x.peak()).then_with(|| a.cmp(b)));
	let static_only = readings.nothing_readable();
	// What the running builds still take could hold it, if the readings alone
	// do not.
	let starts = if static_only {
		Some(true)
	} else if hold.is_some() {
		Some(false)
	} else {
		running.is_ok().then_some(true)
	};

	if args.has("json") {
		let policy = &monitor.policy;
		let document = json!({
			"variable": variable,
			"enabled": enabled,
			"error": error,
			"policy": {
				"memoryPressure": policy.memory_pressure,
				"load": policy.load,
				"reserveBytes": reserve,
				"unmeasuredBytes": policy.unmeasured,
				"cores": policy.cores,
				"passForSeconds": policy.pass_for.as_secs(),
				"othersWaitSeconds": policy.others_wait.as_secs(),
			},
			"readings": readings_json(&readings),
			"staticLimitsOnly": static_only,
			"unreadable": readings.unreadable(),
			"runningBuilds": match &running {
				Ok(running) => running.iter().map(|build| json!({
					"name": build.name,
					"expectedBytes": build.estimate,
					"usedBytes": build.used,
					"cores": build.cores,
				})).collect::<Vec<_>>().into(),
				Err(error) => json!({ "error": error }),
			},
			"anotherBuild": {
				"starts": starts,
				"reason": if static_only { None } else { hold.clone() },
			},
			"historyFile": History::path(&state_dir),
			"history": measured.iter().map(|(name, entry)| json!({
				"name": name,
				"builds": entry.builds,
				"peakBytes": entry.peak(),
				"atMostBytes": entry.at_most,
				"meanSeconds": entry.mean_seconds(),
				"updated": entry.updated,
				"source": entry.source,
			})).collect::<Vec<_>>(),
		});
		println!("{}", serde_json::to_string_pretty(&document).unwrap());
		return Ok(if error.is_some() {
			ExitCode::FAILURE
		} else {
			ExitCode::SUCCESS
		});
	}

	match (&error, enabled) {
		(Some(error), _) => println!(
			"Adaptive scheduling: {} is invalid ({error}); builds use the static max-jobs limit",
			adaptive::VARIABLE
		),
		(None, true) => println!(
			"Adaptive scheduling: enabled in this process ({}={})",
			adaptive::VARIABLE,
			variable.as_deref().unwrap_or_default()
		),
		(None, false) => println!(
			"Adaptive scheduling: not enabled in this process; set {}=1 to enable it (builds through a daemon use the daemon's environment). The default policy would read:",
			adaptive::VARIABLE
		),
	}
	for (path, share) in &readings.stalls {
		if let Ok(share) = share {
			println!(
				"Memory pressure: {share:.1}% ({}), limit {}%",
				path.display(),
				monitor.policy.memory_pressure
			);
		}
	}
	if let Ok((available, total)) = &readings.memory {
		println!(
			"Available memory: {} of {}, {} kept free",
			mib(*available),
			mib(*total),
			mib(reserve)
		);
	}
	if let Some(Ok(headroom)) = &readings.cgroup_headroom {
		println!(
			"Below the closest limit of the cgroup and its parents: {}",
			mib(*headroom)
		);
	}
	if let (Some(Ok(load)), Some(factor)) = (&readings.load, monitor.policy.load) {
		println!(
			"Load average: {load:.2} for {} CPUs, limit {:.2}",
			readings.cpus,
			factor * readings.cpus as f64
		);
	}
	match &running {
		Ok(running) => {
			println!(
				"Builds on this store that are scheduled this way: {}",
				running.len()
			);
			for build in running {
				println!(
					"  {}: expected to need {}, uses {}, {} cores",
					build.name,
					mib(build.estimate),
					mib(build.used),
					build.cores
				);
			}
		}
		Err(error) => println!("The builds that run on this store are unknown: {error}"),
	}
	for problem in readings.unreadable() {
		println!("Not available: {problem}");
	}
	if static_only {
		println!("No pressure source can be read; builds use the static max-jobs limit.");
	} else {
		match (&hold, starts) {
			(Some(reason), _) => {
				println!("Another build would be held back while others run: {reason}.")
			}
			(None, Some(_)) => println!("Another build would start next to running ones now."),
			(None, None) => println!(
				"Whether another build would start next to running ones is unknown: the readings would let it, but what the running builds still take is not known."
			),
		}
	}
	if args.has("history") {
		if measured.is_empty() {
			println!("No build has been measured in {}.", state_dir.display());
		}
		for (name, entry) in &measured {
			println!(
				"{name}: peak {}, {:.1} s on average, {} {}",
				match (entry.peak(), entry.at_most) {
					(Some(peak), _) => mib(peak),
					(None, Some(bytes)) => format!("at most {}", mib(bytes)),
					(None, None) => "unknown".to_owned(),
				},
				entry.mean_seconds().unwrap_or(0.0),
				entry.builds,
				if entry.builds == 1 { "build" } else { "builds" }
			);
		}
	}
	Ok(if error.is_some() {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	})
}

fn readings_json(readings: &Readings) -> Value {
	json!({
		"memoryPressure": readings.stalls.iter().map(|(path, share)| json!({
			"source": path,
			"percent": result_json(share),
		})).collect::<Vec<_>>(),
		"memory": match &readings.memory {
			Ok((available, total)) => json!({ "availableBytes": available, "totalBytes": total }),
			Err(error) => json!({ "error": error }),
		},
		"cgroup": readings.cgroup.as_ref().map(|cgroup| {
			result_json(&cgroup.as_ref().map(|dir| dir.display().to_string()).map_err(Clone::clone))
		}),
		"cgroupHeadroomBytes": readings.cgroup_headroom.as_ref().map(result_json),
		"load": readings.load.as_ref().map(result_json),
		"cpus": readings.cpus,
	})
}
