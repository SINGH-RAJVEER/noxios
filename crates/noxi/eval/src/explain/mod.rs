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
mod environment;
mod failure;
mod files;
mod modules;
mod origins;
mod syntax;

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use codemap::Span;

use crate::errors::{Error, ErrorKind};
use crate::value::{Lambda, NixString};
use crate::{SourceCode, Value};

pub(crate) use context::ContextObserver;
pub use context::{ContextReport, Dependency, Dropped, Hop, Others, Source};
pub use failure::{
	Candidates, Cause, Cycle, Failure, FileSteps, Link, Step, StepKind, WithoutValue,
};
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
		/// The expression that needed it, if that is known apart from what the
		/// code of the frame below waits for.
		forced_at: Option<Span>,
		/// Whether the value was deferred, rather than a part of the
		/// surrounding expression that is computed at once.
		deferred: bool,
		/// The identity of the thunk, to recognise a cycle.
		id: Option<usize>,
		/// The values that turned out to be this one, outermost first, and
		/// wait for it without a frame of their own.
		aliases: Vec<Alias>,
	},
	/// A function being called.
	Call {
		name: Option<String>,
		function: Option<Span>,
		call_site: Option<Span>,
	},
	/// What the code of the entry before is waiting for.
	At {
		span: Span,
		/// Kept for a fatal error only.
		code: Option<Box<Code>>,
	},
	/// The code that failed, if it was running then.
	Running(Box<Code>),
	Builtin {
		name: &'static str,
		call_site: Option<Span>,
	},
	/// `builtins.addErrorContext`, with its message once it was computed.
	Context { text: Option<String> },
}

/// A value whose code returned another value that was not computed yet.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Alias {
	pub(crate) id: usize,
	/// Where it was written, if its code was seen to run.
	pub(crate) written: Option<Span>,
}

/// A deferred value whose code a `force` generator entered.
#[derive(Clone, Debug)]
pub(crate) struct Entered {
	pub(crate) id: usize,
	pub(crate) written: Span,
	pub(crate) aliases: Vec<Alias>,
}

/// The code of a frame, with the values it can use.
#[derive(Clone, Debug)]
pub(crate) struct Code {
	pub(crate) lambda: Rc<Lambda>,
	pub(crate) captures: Vec<Value>,
	/// The sets of the `with` expressions around it, outermost first.
	pub(crate) with: Vec<Value>,
	/// Its part of the stack.
	pub(crate) locals: Vec<Value>,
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
	/// The values that led from the last frame to that thunk without a frame
	/// of their own.
	pub(crate) trailing: Vec<Alias>,
	/// The record of the same error from when `tryEval` first caught it.
	pub(crate) earlier: Option<u32>,
	pub(crate) fatal: bool,
	/// Whether an instruction of the running code failed, so that the position
	/// of the error is its own. An operator or builtin that has computed a
	/// value itself can give the error the position of that value instead.
	pub(crate) in_code: bool,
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
	repeated: Option<(usize, Vec<Alias>)>,
	/// The code that `force` generators are waiting for, outermost first.
	forcing: Vec<Entered>,
	/// The values found to be the thunk with this identity, which is forced
	/// next.
	aliases: Option<(usize, Vec<Alias>)>,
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
		if let Some((repeated, trailing)) = state.repeated.take() {
			capture.repeated = Some(repeated);
			capture.trailing = trailing;
		}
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
	/// The values found to be `thunk`.
	fn aliases_of(&mut self, thunk: usize) -> Vec<Alias> {
		self.aliases
			.take()
			.filter(|(of, _)| *of == thunk)
			.map(|(_, aliases)| aliases)
			.unwrap_or_default()
	}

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
	with_state(|state| {
		let aliases = state.aliases_of(thunk);
		state.repeated = Some((thunk, aliases));
	});
}

// The evaluator forces a value that only stands for another one, such as `b`
// in `b = c;`, by giving its place to the other one. The functions below note
// that, as no frame does. They are called only while recording, and what they
// note lasts only as long as the values are being computed.

/// The code of `thunk`, written at `written`, runs for a `force` generator.
#[cold]
pub(crate) fn entered(thunk: usize, written: Span) {
	with_state(|state| {
		let aliases = state.aliases_of(thunk);
		state.forcing.push(Entered {
			id: thunk,
			written,
			aliases,
		});
	});
}

/// The code entered last returned, with another thunk if `thunk` is set.
#[cold]
pub(crate) fn returned(thunk: bool) {
	with_state(|state| {
		let Some(entered) = state.forcing.pop() else {
			return;
		};
		state.aliases = thunk.then(|| {
			let mut aliases = entered.aliases;
			aliases.push(Alias {
				id: entered.id,
				written: Some(entered.written),
			});
			(entered.id, aliases)
		});
	});
}

/// The code of `thunk`, which had a frame of its own, returned another thunk.
#[cold]
pub(crate) fn named(thunk: usize, written: Span) {
	with_state(|state| {
		let alias = Alias {
			id: thunk,
			written: Some(written),
		};
		state.aliases = Some((thunk, vec![alias]));
	});
}

/// `thunk` stands for `other`, which is forced next.
#[cold]
pub(crate) fn forwarded(thunk: usize, other: usize) {
	with_state(|state| {
		let mut aliases = state.aliases_of(thunk);
		if aliases.last().is_none_or(|last| last.id != thunk) {
			aliases.push(Alias {
				id: thunk,
				written: None,
			});
		}
		state.aliases = Some((other, aliases));
	});
}

/// The code `force` generators are waiting for, outermost first.
pub(crate) fn forcing() -> Vec<Entered> {
	with_state(|state| state.forcing.clone()).unwrap_or_default()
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
		NixString::share_short(false);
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
		let _trees = syntax::KeptTrees::new();
		failure::explain(error, capture, earlier, missing, state.files)
	}

	/// Explain the store dependencies of a value of the recorded evaluation.
	/// `None` if the recording did not follow contexts.
	pub fn dependencies(self, value: &Value) -> Option<ContextReport> {
		let state = self.finish();
		let _trees = syntax::KeptTrees::new();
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
		NixString::share_short(true);
		STATE.take();
	}
}
