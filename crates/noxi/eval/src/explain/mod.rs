//! Explanations of a finished evaluation: why a deferred value was needed and
//! failed, which values form an infinite recursion, and where a string's
//! store dependencies came from.
//!
//! Nothing here runs unless a [`Recording`] was started on the thread. A
//! recording costs a successful evaluation nothing: it copies the VM's frame
//! stack where an error is raised, which is off the ordinary path, and every
//! name and source position is worked out afterwards from that copy and the
//! syntax tree. Following string contexts does watch the running evaluation,
//! through the VM's existing observer interface, so it is requested
//! separately with [`Recording::with_contexts`].

mod context;
mod failure;
mod files;
mod origins;
mod syntax;

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use codemap::Span;

use crate::errors::{Error, ErrorKind};
use crate::value::NixAttrs;
use crate::{SourceCode, Value};

pub(crate) use context::ContextObserver;
pub use context::{ContextReport, Dependency, Dropped, Hop, Source};
pub use failure::{Cause, Cycle, Failure, FileSteps, Link, Step, StepKind};
pub use files::{Location, Origin};
pub use origins::Operand;

/// The recorded errors kept. `builtins.tryEval` can discard any number of
/// them in a large evaluation, and only the last ones can be the failure.
const MAX_CAPTURES: usize = 4096;

/// One entry of the VM's frame stack, outermost first.
#[derive(Clone, Debug)]
pub(crate) enum Captured {
	/// A value being computed.
	Force {
		/// The expression, where it was suspended.
		written: Span,
		/// The expression that needed it, if it is not that of the frame below.
		forced_at: Option<Span>,
		/// Whether the value was deferred, rather than a part of the
		/// surrounding expression that is computed at once.
		deferred: bool,
		/// The identity of the thunk, to recognise a cycle.
		id: Option<usize>,
	},
	/// A function being called.
	Call {
		name: Option<String>,
		function: Option<Span>,
		call_site: Option<Span>,
	},
	/// What the code of the entry before is waiting for.
	At(Span),
	Builtin {
		name: &'static str,
		call_site: Option<Span>,
	},
	/// `builtins.addErrorContext`, with its message once it was computed.
	Context { text: Option<String> },
}

/// The number of a [`Capture`], as an error carries it. Three bytes fill the
/// padding of [`CatchableTrace`](crate::errors::CatchableTrace), so that an
/// error is no larger for it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CaptureId([u8; 3]);

const _: () = assert!(MAX_CAPTURES < 1 << 24);

impl CaptureId {
	pub(crate) fn get(self) -> Option<u32> {
		let [low, middle, high] = self.0;
		u32::from_le_bytes([low, middle, high, 0]).checked_sub(1)
	}
}

impl From<Option<u32>> for CaptureId {
	fn from(id: Option<u32>) -> Self {
		let [low, middle, high, _] = id.map_or(0, |id| id + 1).to_le_bytes();
		Self([low, middle, high])
	}
}

/// The frame stack where an error was raised.
#[derive(Clone, Debug)]
pub(crate) struct Capture {
	/// Entries with the index of the VM frame each came from.
	pub(crate) frames: Vec<(usize, Captured)>,
	/// Outer frames left out.
	pub(crate) skipped: usize,
	pub(crate) span: Span,
	/// The thunk whose value needed itself, for an infinite recursion.
	pub(crate) repeated: Option<usize>,
	/// The computed sets the failing code could use.
	pub(crate) scope: Vec<NixAttrs>,
	/// The record of the same error from when `tryEval` first caught it.
	pub(crate) earlier: Option<u32>,
	pub(crate) fatal: bool,
}

#[derive(Default)]
struct State {
	source: Option<SourceCode>,
	files: Vec<Arc<codemap::File>>,
	captures: Vec<Capture>,
	/// The last error that nothing could catch, which ends the evaluation.
	fatal: Option<u32>,
	repeated: Option<usize>,
	follow_contexts: bool,
	contexts: Option<ContextObserver>,
}

thread_local! {
	static RECORDING: Cell<bool> = const { Cell::new(false) };
	static STATE: RefCell<State> = RefCell::default();
}

/// Whether errors of this thread are recorded.
#[inline]
pub(crate) fn recording() -> bool {
	RECORDING.with(Cell::get)
}

fn with_state<T>(update: impl FnOnce(&mut State) -> T) -> Option<T> {
	recording().then(|| STATE.with_borrow_mut(update))
}

pub(crate) fn record(mut capture: Capture) -> Option<u32> {
	with_state(|state| {
		capture.repeated = state.repeated.take();
		// The final failure is always kept, in place of one that was caught.
		if state.captures.len() >= MAX_CAPTURES {
			if !capture.fatal {
				return None;
			}
			state.captures.pop();
		}
		let id = state.captures.len() as u32;
		if capture.fatal {
			state.fatal = Some(id);
		}
		state.captures.push(capture);
		Some(id)
	})
	.flatten()
}

/// Note the thunk that needed its own value, just before the error is made.
#[cold]
pub(crate) fn repeated_force(thunk: usize) {
	with_state(|state| state.repeated = Some(thunk));
}

/// Fill in the message of the `addErrorContext` frame at `index`. `failure`
/// is the record a catchable error carries, or `None` for a fatal error.
#[cold]
pub(crate) fn context_message(failure: Option<Option<u32>>, index: usize, message: &str) {
	with_state(|state| {
		let Some(id) = failure.unwrap_or(state.fatal) else {
			return;
		};
		if let Some(capture) = state.captures.get_mut(id as usize) {
			for (frame, captured) in &mut capture.frames {
				if *frame == index
					&& let Captured::Context { text } = captured
				{
					*text = Some(message.to_owned());
				}
			}
		}
	});
}

pub(crate) fn record_source(source: &SourceCode) {
	with_state(|state| state.source = Some(source.clone()));
}

pub(crate) fn record_file(file: &Arc<codemap::File>) {
	with_state(|state| state.files.push(file.clone()));
}

/// The observer that follows string contexts, if this recording asked for it.
pub(crate) fn context_observer() -> Option<ContextObserver> {
	with_state(|state| state.follow_contexts.then(ContextObserver::default)).flatten()
}

pub(crate) fn record_contexts(observer: ContextObserver) {
	with_state(|state| state.contexts = Some(observer));
}

impl Value {
	/// The record of the frame stack a failed value carries.
	pub(crate) fn captured_failure(&self) -> Option<u32> {
		match self {
			Value::Catchable(kind) => kind.trace().and_then(|info| info.capture.get()),
			_ => None,
		}
	}
}

/// Records the evaluations of this thread until it is dropped or asked for an
/// explanation.
pub struct Recording(());

impl Recording {
	/// Record the frame stack of errors.
	pub fn start() -> Self {
		STATE.with_borrow_mut(|state| *state = State::default());
		RECORDING.set(true);
		Self(())
	}

	/// Also follow the string contexts of the evaluation, which makes it
	/// several times slower.
	pub fn with_contexts() -> Self {
		let recording = Self::start();
		with_state(|state| state.follow_contexts = true);
		recording
	}

	fn finish(self) -> State {
		STATE.take()
	}

	/// Explain an error of the recorded evaluation.
	pub fn explain(self, error: &Error) -> Failure {
		let state = self.finish();
		let inner = error.innermost();
		let capture = match &inner.kind {
			ErrorKind::CatchableError(kind) => kind.trace().and_then(|info| info.capture.get()),
			_ => state.fatal,
		};
		let capture = capture
			.and_then(|id| state.captures.get(id as usize))
			.cloned();
		let earlier = capture
			.as_ref()
			.and_then(|capture| capture.earlier)
			.and_then(|id| state.captures.get(id as usize))
			.cloned();
		failure::explain(error, capture, earlier, state.files)
	}

	/// Explain the store dependencies of a value of the recorded evaluation.
	/// `None` if the recording did not follow contexts.
	pub fn dependencies(self, value: &Value) -> Option<ContextReport> {
		let state = self.finish();
		Some(context::report(
			&state.source?,
			state.contexts?,
			value,
			state.files,
		))
	}
}

impl Drop for Recording {
	fn drop(&mut self) {
		RECORDING.set(false);
		STATE.take();
	}
}
