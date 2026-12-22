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
use std::collections::VecDeque;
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

/// The caught errors whose records are kept, the most recent ones.
/// `builtins.tryEval` can discard any number of errors in a large
/// evaluation, and the failure is usually one of the last.
const MAX_CAPTURES: usize = 4096;

/// The highest number a record can have, which three bytes hold.
const MAX_ID: u32 = (1 << 24) - 2;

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
	/// The most recent records of catchable errors.
	captures: VecDeque<Capture>,
	/// The number of the first entry of `captures`. Numbers only grow, so a
	/// record that was dropped is never mistaken for a later one.
	first: u32,
	/// Catchable errors that got no number, all numbers being used.
	unnumbered: bool,
	/// The record of the last error that nothing could catch, which ends the
	/// evaluation.
	fatal: Option<Capture>,
	repeated: Option<usize>,
	/// Whether to follow string contexts, and for the derivation at which
	/// `.drv` path, if the value is one.
	follow_contexts: Option<Option<String>>,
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
		if capture.fatal {
			state.fatal = Some(capture);
			return None;
		}
		let id = state.first + state.captures.len() as u32;
		if id > MAX_ID {
			state.unnumbered = true;
			return None;
		}
		if state.captures.len() == MAX_CAPTURES {
			state.captures.pop_front();
			state.first += 1;
		}
		state.captures.push_back(capture);
		Some(id)
	})
	.flatten()
}

impl State {
	/// The record numbered `id`, if it is still kept.
	fn capture(&self, id: u32) -> Option<&Capture> {
		self.captures.get(id.checked_sub(self.first)? as usize)
	}

	fn capture_mut(&mut self, id: u32) -> Option<&mut Capture> {
		self.captures.get_mut(id.checked_sub(self.first)? as usize)
	}

	/// Why the record of a catchable error numbered `id` is missing.
	fn missing(&self, id: Option<u32>) -> String {
		match id {
			Some(_) => format!(
				"the chain of this error was not kept: more than {MAX_CAPTURES} errors were caught after it"
			),
			None if self.unnumbered => format!(
				"the chain of this error was not kept: more than {} errors were caught before it",
				MAX_ID + 1
			),
			None => "the evaluator recorded no chain for this error".into(),
		}
	}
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
		let capture = match failure {
			Some(id) => id.and_then(|id| state.capture_mut(id)),
			None => state.fatal.as_mut(),
		};
		if let Some(capture) = capture {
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
	with_state(|state| state.follow_contexts.clone().map(ContextObserver::new)).flatten()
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
	/// `target` is the `.drv` path of the derivation the report will be
	/// about, if it is not a string.
	pub fn with_contexts(target: Option<String>) -> Self {
		let recording = Self::start();
		with_state(|state| state.follow_contexts = Some(target));
		recording
	}

	fn finish(self) -> State {
		STATE.take()
	}

	/// Explain an error of the recorded evaluation.
	pub fn explain(self, error: &Error) -> Failure {
		let state = self.finish();
		let inner = error.innermost();
		let (capture, missing) = match &inner.kind {
			ErrorKind::CatchableError(kind) => {
				let id = kind.trace().and_then(|info| info.capture.get());
				let capture = id.and_then(|id| state.capture(id)).cloned();
				let missing = capture.is_none().then(|| state.missing(id));
				(capture, missing)
			}
			_ => (state.fatal.clone(), None),
		};
		let earlier = capture
			.as_ref()
			.and_then(|capture| capture.earlier)
			.and_then(|id| state.capture(id))
			.cloned();
		failure::explain(error, capture, earlier, missing, state.files)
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
