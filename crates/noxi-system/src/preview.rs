//! `noxi system preview`: one report of what a configuration would change,
//! before anything is applied. It joins the changed flake inputs, the
//! expected builds with their causes, the downloads, the changed packages
//! and services, and the disk space. It registers no generation, activates
//! nothing and writes no snapshot record.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::changes::Changes;
use crate::engine::{Plan, plan_text};
use crate::flake::{self, LockDiff};
use crate::origin::Locks;
use crate::snapshot::SnapshotStore;

/// What `noxi system preview` takes besides the source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreviewOptions {
	/// Stop at the plan: what only a built system shows is then unknown.
	pub no_build: bool,
	/// The lock file the running system was built from.
	pub baseline_lock: Option<PathBuf>,
	/// Evaluate once for every changed input, to name the one behind each
	/// build.
	pub trace_inputs: bool,
}

/// The lock file of the running system.
#[derive(Clone, Debug, PartialEq)]
pub struct Baseline {
	/// Where it was found.
	pub origin: String,
	pub lock: Value,
}

/// Find the lock file `running` was built from: the one that was given, or
/// the copy in the snapshot journal's latest record of that system.
pub fn baseline(
	options: &PreviewOptions,
	journal: Option<&SnapshotStore>,
	running: Option<&Path>,
) -> Result<Baseline, String> {
	let parse = |origin: String, bytes: &[u8]| {
		serde_json::from_slice(bytes)
			.map(|lock| Baseline {
				origin: origin.clone(),
				lock,
			})
			.map_err(|e| format!("{origin} is not a lock file: {e}"))
	};
	if let Some(path) = &options.baseline_lock {
		let bytes = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
		return parse(path.display().to_string(), &bytes);
	}
	let running = running.ok_or("there is no running system")?;
	let journal = journal.ok_or("there is no snapshot journal")?;
	let records = journal.list().map_err(|e| e.to_string())?;
	let record = records
		.iter()
		.filter(|record| record.closure.as_deref() == Some(running) && record.lock.is_some())
		.max_by(|a, b| a.id.cmp(&b.id))
		.ok_or("no snapshot records the lock file of the running system")?;
	let bytes = journal.lock_bytes(record).map_err(|e| e.to_string())?;
	parse(format!("snapshot {}", record.id), &bytes)
}

/// The report.
#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
	pub baseline: Result<Baseline, String>,
	/// The lock file to build from; `None` without a local flake.
	pub lock: Option<Value>,
	pub plan: Option<Plan>,
	/// Why there are no changes to show otherwise.
	pub changes: Result<Changes, String>,
}

impl Preview {
	/// The two lock files, or why there are not two.
	pub fn locks(
		baseline: &Result<Baseline, String>,
		lock: Option<&Value>,
	) -> Result<Locks, String> {
		let new = lock
			.cloned()
			.ok_or("the configuration has no local lock file")?;
		let old = baseline.as_ref().map_err(Clone::clone)?.lock.clone();
		Ok(Locks { old, new })
	}

	fn inputs(&self) -> Result<LockDiff, String> {
		Self::locks(&self.baseline, self.lock.as_ref())
			.map(|locks| flake::diff_locks(&locks.old, &locks.new))
	}

	pub fn json(&self) -> Value {
		let inputs = self.inputs();
		json!({
			"inputs": {
				"baseline": self.baseline.as_ref().ok().map(|baseline| &baseline.origin),
				"unknown": inputs.as_ref().err(),
				"changes": inputs.as_ref().ok().map(flake::changes_json),
			},
			"changes": self.changes.as_ref().ok().map(Changes::json),
			"changes_unknown": self.changes.as_ref().err(),
		})
	}

	pub fn lines(&self) -> Vec<String> {
		let mut lines = Vec::new();
		match self.inputs() {
			Err(reason) => lines.push(format!("Inputs: not compared, {reason}")),
			Ok(diff) => {
				let origin = self
					.baseline
					.as_ref()
					.map_or("", |baseline| baseline.origin.as_str());
				if diff.changes.is_empty() {
					lines.push(format!("Inputs: no change since {origin}"));
				} else {
					lines.push(format!("Inputs, since {origin}:"));
					lines.extend(
						flake::change_lines(&diff)
							.into_iter()
							.map(|line| format!("  {line}")),
					);
				}
			}
		}
		if let Some(plan) = &self.plan {
			lines.push(format!("Work: {}", plan_text(&plan.missing, plan.fetches)));
			lines.extend(
				plan.explanation
					.lines(usize::MAX)
					.into_iter()
					.map(|line| format!("  {line}")),
			);
		}
		match &self.changes {
			Ok(changes) => lines.extend(changes.lines()),
			Err(reason) => lines.push(format!("Packages, services and disk: not known, {reason}")),
		}
		lines
	}
}
