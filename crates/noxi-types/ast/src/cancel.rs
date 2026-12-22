// ==============================================================================
// Caller-supplied cancellation
// ==============================================================================
//
// The syntax pipeline and inference poll a hook. A hook may return `true` to
// stop cooperatively or panic to unwind (e.g. salsa's
// `unwind_if_revision_cancelled`). Neither holds locks across poll points,
// so unwinding is safe.
//
// The syntax pipeline polls in its comment walks, per lowered expression,
// and between phases. rnix's parse can't be interrupted.

use std::sync::Arc;

/// Cancellation hook. Returns `true` when work should stop.
#[derive(Clone)]
pub struct CancelCheck(Arc<dyn Fn() -> bool + Send + Sync>);

impl CancelCheck {
	pub fn new(f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
		Self(Arc::new(f))
	}

	pub fn is_cancelled(&self) -> bool {
		(self.0)()
	}
}

impl std::fmt::Debug for CancelCheck {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("CancelCheck")
	}
}

/// The syntax pipeline was stopped by its cancel hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cancelled;

/// Units of work (tokens, expressions) between polls of the hook.
const POLL_INTERVAL: u32 = 1024;

/// Polls an optional hook every `POLL_INTERVAL` ticks. Once it fired, every
/// tick reports cancellation without polling again.
#[derive(Default)]
pub(crate) struct Poller {
	hook: Option<CancelCheck>,
	ticks: u32,
	fired: bool,
}

impl Poller {
	pub(crate) fn new(hook: CancelCheck) -> Self {
		Self {
			hook: Some(hook),
			..Self::default()
		}
	}

	/// Counts one unit of work. `true` once cancelled.
	pub(crate) fn tick(&mut self) -> bool {
		self.ticks = self.ticks.wrapping_add(1);
		if self.ticks.is_multiple_of(POLL_INTERVAL) {
			return self.poll();
		}
		self.fired
	}

	/// Polls now, at a phase boundary. `true` once cancelled.
	pub(crate) fn poll(&mut self) -> bool {
		if self.fired {
			return true;
		}
		self.fired = self.hook.as_ref().is_some_and(CancelCheck::is_cancelled);
		self.fired
	}

	/// [`Self::poll`] as a `Result`, for `?` between phases.
	pub(crate) fn check(&mut self) -> Result<(), Cancelled> {
		match self.poll() {
			true => Err(Cancelled),
			false => Ok(()),
		}
	}
}
