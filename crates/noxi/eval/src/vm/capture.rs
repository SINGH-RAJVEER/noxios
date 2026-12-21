//! Snapshots of the frame stack for [`explain`](crate::explain).
//!
//! The frame stack already holds the whole chain of values and calls that led
//! to a failure, so an explanation needs no bookkeeping while the evaluation
//! runs. These functions copy the stack where an error is raised, which is
//! never on the path of a successful evaluation, and only if a recording was
//! started on this thread.

use codemap::Span;

use super::{BytecodeFrame, Frame, FrameTrace, VM};
use crate::Value;
use crate::explain::{self, Capture, Captured};
use crate::opcode::UpvalueIdx;
use crate::value::NixAttrs;

/// The innermost frames kept of an error `builtins.tryEval` will discard. It
/// is needed only if the failed value is read again outside the `tryEval`.
const DISCARDED_FRAMES: usize = 64;

/// The most values in scope of the failing code that are looked at.
const MAX_SCOPE: usize = 256;

impl BytecodeFrame {
	/// The span of the instruction the frame is suspended at.
	fn waiting_at(&self) -> Span {
		self.chunk()
			.get_span(crate::opcode::CodeIdx(self.ip.0.saturating_sub(1)))
	}
}

fn builtin(trace: &FrameTrace) -> Option<(&'static str, Option<Span>)> {
	match trace {
		FrameTrace::Builtin {
			name, call_site, ..
		} => Some((name, *call_site)),
		FrameTrace::Scoped { parent, .. } => builtin(parent),
		_ => None,
	}
}

fn call(trace: &FrameTrace) -> Option<Captured> {
	match trace {
		FrameTrace::Lambda {
			lambda, call_site, ..
		} => Some(Captured::Call {
			name: lambda.name.as_deref().map(str::to_owned),
			function: lambda.span,
			call_site: *call_site,
		}),
		FrameTrace::Scoped { parent, .. } => call(parent),
		_ => None,
	}
}

/// The set `value` was computed to be, if it was.
fn computed_set(value: &Value) -> Option<NixAttrs> {
	match value {
		Value::Attrs(attrs) => Some(attrs.clone()),
		Value::Thunk(thunk) => computed_set(&thunk.value_if_evaluated()?),
		_ => None,
	}
}

impl<IO> VM<'_, IO> {
	/// Record the frame stack for an error nothing can catch, along with the
	/// sets the failing code could use, whose attributes have positions.
	/// `frame` is the running frame, if that is not on the frame stack.
	#[cold]
	#[inline(never)]
	pub(super) fn capture_fatal(
		&self,
		frame: Option<&BytecodeFrame>,
		running: Option<&FrameTrace>,
	) {
		if !explain::recording() {
			return;
		}
		let in_code = frame.is_some();
		let frame = frame.or_else(|| {
			self.frames.iter().rev().find_map(|frame| match frame {
				Frame::BytecodeFrame { bytecode_frame, .. } => Some(bytecode_frame),
				_ => None,
			})
		});
		let scope = frame.map_or_else(Vec::new, |frame| {
			(0..frame.upvalues.len())
				.map(|index| &frame.upvalues[UpvalueIdx(index)])
				.chain(self.stack.get(frame.stack_offset..).unwrap_or_default())
				.take(MAX_SCOPE)
				.filter_map(computed_set)
				.collect()
		});
		let span = frame.map(BytecodeFrame::waiting_at);
		self.record(span, running, None, scope, true, in_code);
	}

	/// Record the frame stack for a catchable error at `span`, or where the
	/// running frame is if no span is at hand. `running` is that frame's
	/// trace if it is newer than the VM's copy. `earlier` is the record of
	/// the same error from when it was first raised, if `tryEval` remembered
	/// it.
	#[cold]
	#[inline(never)]
	pub(super) fn capture(
		&self,
		span: Option<Span>,
		running: Option<&FrameTrace>,
		earlier: Option<u32>,
	) -> Option<u32> {
		if !explain::recording() {
			return None;
		}
		self.record(span, running, earlier, vec![], false, false)
	}

	fn record(
		&self,
		span: Option<Span>,
		running: Option<&FrameTrace>,
		earlier: Option<u32>,
		scope: Vec<NixAttrs>,
		fatal: bool,
		in_code: bool,
	) -> Option<u32> {
		let skipped = if fatal || self.try_eval_frames.is_empty() {
			0
		} else {
			self.frames.len().saturating_sub(DISCARDED_FRAMES)
		};
		let mut frames = Vec::new();
		for (index, frame) in self.frames.iter().enumerate().skip(skipped) {
			match frame {
				Frame::Force {
					thunk,
					span,
					forced_at,
					..
				} => frames.push((
					index,
					Captured::Force {
						written: *span,
						forced_at: *forced_at,
						deferred: thunk.is_some(),
						id: thunk.as_ref().map(|thunk| thunk.as_ptr() as usize),
					},
				)),
				Frame::BytecodeFrame {
					span,
					bytecode_frame,
				} => {
					if let Some(call) = call(&bytecode_frame.trace) {
						frames.push((index, call));
					} else if matches!(
						index.checked_sub(1).map(|below| &self.frames[below]),
						Some(Frame::Generator { .. })
					) {
						// A builtin, or the `force` generator, entered the code of
						// a deferred value itself.
						let forced_at = self.frames[index - 1].span();
						frames.push((
							index,
							Captured::Force {
								written: *span,
								forced_at: Some(forced_at),
								deferred: true,
								id: None,
							},
						));
					}
					frames.push((index, Captured::At(bytecode_frame.waiting_at())));
				}
				Frame::Builtin { trace, .. } | Frame::Generator { trace, .. } => {
					if let Some((name, call_site)) = builtin(trace) {
						frames.push((index, Captured::Builtin { name, call_site }));
					}
				}
				Frame::ErrorContext { .. } => {
					frames.push((index, Captured::Context { text: None }));
				}
				Frame::ContextMessage { .. } => {}
			}
		}
		let index = self.frames.len();
		let running = running.or_else(|| (index <= self.current.0).then_some(&self.current.1));
		// Whether the innermost generator entered the code that failed, rather
		// than failed itself. A fatal error comes with the frame of its code.
		let entered = match self.frames.last() {
			Some(Frame::Generator { name, .. }) => in_code || !fatal && *name == "force",
			_ => false,
		};
		if entered && running.is_none_or(|trace| matches!(trace, FrameTrace::None)) {
			// That code runs at the span it was entered with.
			frames.push((
				index,
				Captured::Force {
					written: self.reasonable_span,
					forced_at: self.frames.last().map(Frame::span),
					deferred: true,
					id: None,
				},
			));
		}
		if let Some(trace) = running {
			if let Some(call) = call(trace) {
				frames.push((index, call));
			}
			if let Some((name, call_site)) = builtin(trace) {
				frames.push((index, Captured::Builtin { name, call_site }));
			}
		}
		explain::record(Capture {
			frames,
			skipped,
			span: span.unwrap_or(self.reasonable_span),
			repeated: None,
			scope,
			earlier,
			fatal,
		})
	}
}
