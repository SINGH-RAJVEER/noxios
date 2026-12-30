//! Points of an evaluation that memory diagnostics can name, absent without
//! `eval-memory-marks`.
//!
//! Two builds cannot be aligned by time or by allocations, since diagnostics
//! change both. They create the same attribute sets in the same order, so the
//! number of sets created so far names the same point in each. The other marks
//! are the elements of the list that the outermost JSON conversion returns.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

static SETS_CREATED: AtomicU64 = AtomicU64::new(0);
static ROOTS_FINISHED: AtomicU64 = AtomicU64::new(0);
static JSON_DEPTH: AtomicU64 = AtomicU64::new(0);
static SOURCE_BYTES: AtomicU64 = AtomicU64::new(0);
static ROOT_HOOK: OnceLock<fn(u64)> = OnceLock::new();

/// The attribute sets created so far.
pub fn sets_created() -> u64 {
	SETS_CREATED.load(Relaxed)
}

/// The elements of the outermost JSON list finished so far.
pub fn roots_finished() -> u64 {
	ROOTS_FINISHED.load(Relaxed)
}

/// The bytes of source text kept for positions.
pub fn source_bytes() -> u64 {
	SOURCE_BYTES.load(Relaxed)
}

/// Call `hook` with the number of finished elements after each one.
pub fn on_root_finished(hook: fn(u64)) {
	let _ = ROOT_HOOK.set(hook);
}

pub(crate) fn source_added(bytes: usize) {
	SOURCE_BYTES.fetch_add(bytes as u64, Relaxed);
}

pub(crate) fn set_created() {
	let _created = SETS_CREATED.fetch_add(1, Relaxed) + 1;
	#[cfg(feature = "eval-diagnostics")]
	census::at(_created);
}

/// One conversion to JSON. Conversions nest while values are forced.
pub(crate) struct JsonRun {
	outermost: bool,
}

impl JsonRun {
	pub(crate) fn new() -> Self {
		Self {
			outermost: JSON_DEPTH.fetch_add(1, Relaxed) == 0,
		}
	}

	/// A value at the end of a path has been converted. `depth` is what is left
	/// of the path, so an element of the root leaves nothing.
	pub(crate) fn finished(&self, depth: usize) {
		if !self.outermost || depth != 0 {
			return;
		}
		let roots = ROOTS_FINISHED.fetch_add(1, Relaxed) + 1;
		if let Some(hook) = ROOT_HOOK.get() {
			hook(roots);
		}
		#[cfg(feature = "eval-diagnostics")]
		census::write(&format!("root-{roots}"));
	}
}

impl Drop for JsonRun {
	fn drop(&mut self) {
		JSON_DEPTH.fetch_sub(1, Relaxed);
	}
}

/// Ownership censuses during evaluation, written beside the diagnostic report.
/// `NOXI_EVAL_OWNERSHIP_CENSUS_AT` lists counts of created sets.
#[cfg(feature = "eval-diagnostics")]
mod census {
	use std::sync::LazyLock;

	static AT: LazyLock<Vec<u64>> = LazyLock::new(|| {
		std::env::var("NOXI_EVAL_OWNERSHIP_CENSUS_AT")
			.unwrap_or_default()
			.split(',')
			.filter_map(|count| count.trim().parse().ok())
			.collect()
	});

	pub(super) fn at(created: u64) {
		if AT.contains(&created) {
			write(&format!("set-{created}"));
		}
	}

	pub(super) fn write(label: &str) {
		let Some(mut path) = std::env::var_os("NOXI_EVAL_DIAGNOSTICS") else {
			return;
		};
		let Some(mut census) = crate::value::Thunk::ownership_census() else {
			return;
		};
		census["sets_created"] = super::sets_created().into();
		census["source_bytes"] = super::source_bytes().into();
		path.push(format!(".{label}.json"));
		if let Err(error) = std::fs::write(&path, census.to_string()) {
			eprintln!("cannot write {}: {error}", path.display());
		}
	}
}
