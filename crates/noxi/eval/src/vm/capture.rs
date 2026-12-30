//! Snapshots of the frame stack for [`explain`](crate::explain).
//!
//! The frame stack already holds the whole chain of values and calls that led
//! to a failure, so an explanation needs no bookkeeping while the evaluation
//! runs. These functions copy the stack where an error is raised, which is
//! never on the path of a successful evaluation, and only if a recording was
//! started on this thread.

use codemap::Span;

use super::{BytecodeFrame, Frame, FrameTrace, Running, TraceEntry, VM};
use crate::explain::{self, Capture, Captured, Code};
use crate::opcode::UpvalueIdx;

/// The innermost frames kept of an error `builtins.tryEval` will discard. It
/// is needed only if the failed value is read again outside the `tryEval`.
const DISCARDED_FRAMES: usize = 64;

/// The most values kept of one frame's part of the stack.
const MAX_LOCALS: usize = 1024;

impl BytecodeFrame {
	/// The span of the instruction the frame is suspended at.
	fn waiting_at(&self) -> Span {
		self.chunk()
			.get_span(crate::opcode::CodeIdx(self.offset().saturating_sub(1)))
	}
}

fn builtin(trace: &FrameTrace) -> Option<(&'static str, Option<Span>)> {
	match trace {
		FrameTrace::Builtin {
			name, call_site, ..
		} => Some((name, *call_site)),
		_ => None,
	}
}

fn call(trace: &TraceEntry<'_>) -> Option<Captured> {
	match trace {
		TraceEntry::Call {
			lambda, call_site, ..
		} => Some(Captured::Call {
			name: lambda.name.as_deref().map(str::to_owned),
			function: lambda.span,
			call_site: *call_site,
		}),
		_ => None,
	}
}

impl<IO> VM<'_, IO> {
	/// Record the frame stack for an error nothing can catch, along with the
	/// code of its frames and the values that code could use. `frame` is the
	/// running frame, if that is not on the frame stack.
	#[cold]
	#[inline(never)]
	pub(super) fn capture_fatal(&self, frame: Option<&BytecodeFrame>) {
		if !explain::recording() {
			return;
		}
		let span = frame
			.or_else(|| {
				self.frames.iter().rev().find_map(|frame| match frame {
					Frame::Bytecode(frame) => Some(frame),
					_ => None,
				})
			})
			.map(BytecodeFrame::waiting_at);
		self.record(span, frame, None, true, frame);
	}

	/// The code of `frame` and the values it can use, `end` being where the
	/// stack of the frame above starts. `running` is set for the innermost
	/// frame, whose `with` sets can still be on the VM's own stack of them.
	fn code(&self, frame: &BytecodeFrame, end: usize, running: bool) -> Box<Code> {
		let mut with = frame.upvalues.with_stack().to_vec();
		if running {
			with.extend(
				self.with_stack
					.iter()
					.filter_map(|index| self.stack.get(*index).cloned()),
			);
		}
		Box::new(Code {
			lambda: frame.lambda.clone(),
			captures: (0..frame.upvalues.len())
				.map(|index| frame.upvalues[UpvalueIdx(index)].clone())
				.collect(),
			with,
			locals: self
				.stack
				.get(frame.stack_offset.get()..end)
				.unwrap_or_default()
				.iter()
				.take(MAX_LOCALS)
				.cloned()
				.collect(),
		})
	}

	/// Record the frame stack for a catchable error at `span`, or where the
	/// running frame is if no span is at hand. `running` is that frame if it
	/// is bytecode. `earlier` is the record of
	/// the same error from when it was first raised, if `tryEval` remembered
	/// it.
	#[cold]
	#[inline(never)]
	pub(super) fn capture(
		&self,
		span: Option<Span>,
		running: Option<&BytecodeFrame>,
		earlier: Option<u32>,
	) -> Option<u32> {
		if !explain::recording() {
			return None;
		}
		self.record(span, running, earlier, false, None)
	}

	fn record(
		&self,
		span: Option<Span>,
		running: Option<&BytecodeFrame>,
		earlier: Option<u32>,
		fatal: bool,
		in_code: Option<&BytecodeFrame>,
	) -> Option<u32> {
		let skipped = if fatal || self.try_eval_frames.is_empty() {
			0
		} else {
			self.frames.len().saturating_sub(DISCARDED_FRAMES)
		};
		// The code entered by `force` generators, which know the values it is of.
		let mut entered = if fatal {
			explain::forcing().into_iter().peekable()
		} else {
			vec![].into_iter().peekable()
		};
		let mut known = |written: Span| {
			entered
				.next_if(|known| known.written == written)
				.map_or((None, vec![]), |known| (Some(known.id), known.aliases))
		};
		// Where the stack of the bytecode frame after each frame starts.
		let mut ends = vec![];
		if fatal {
			let mut end = in_code.map_or(self.stack.len(), |frame| frame.stack_offset.get());
			ends = vec![end; self.frames.len()];
			for (index, frame) in self.frames.iter().enumerate().rev() {
				ends[index] = end;
				if let Frame::Bytecode(frame) = frame {
					end = frame.stack_offset.get();
				}
			}
		}
		let last = self
			.frames
			.iter()
			.rposition(|frame| matches!(frame, Frame::Bytecode(_)))
			.filter(|_| in_code.is_none());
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
						// Only code knows which of its expressions asked. A
						// generator that has entered code itself goes by the
						// position of that code afterwards.
						forced_at: forced_at.filter(|_| {
							matches!(
								index.checked_sub(1).map(|below| &self.frames[below]),
								Some(Frame::Bytecode(_))
							)
						}),
						deferred: thunk.is_some(),
						id: thunk.as_ref().map(|thunk| thunk.as_ptr() as usize),
						aliases: vec![],
					},
				)),
				Frame::Bytecode(bytecode_frame) => {
					let below = self.frame_below(index);
					if let Some(call) = call(&bytecode_frame.own_trace(below)) {
						frames.push((index, call));
					} else if matches!(below, Some(Frame::Generator { .. })) {
						// A builtin, or the `force` generator, entered the code of
						// a deferred value itself.
						let written = self.entry_span(bytecode_frame, index);
						let (id, aliases) = known(written);
						frames.push((
							index,
							Captured::Force {
								written,
								forced_at: None,
								deferred: true,
								id,
								aliases,
							},
						));
					}
					frames.push((
						index,
						Captured::At {
							span: bytecode_frame.waiting_at(),
							code: fatal.then(|| {
								self.code(bytecode_frame, ends[index], last == Some(index))
							}),
						},
					));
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
		let running = self.running(running);
		// Whether the innermost generator entered the code that failed, rather
		// than failed itself. A fatal error comes with the frame of its code.
		let inside = match self.frames.last() {
			Some(Frame::Generator { name, .. }) => in_code.is_some() || !fatal && *name == "force",
			_ => false,
		};
		if inside
			&& running.as_ref().is_none_or(|running| match running {
				Running::Native(trace) => matches!(trace, FrameTrace::None),
				Running::Bytecode(frame) => {
					matches!(frame.own_trace(self.frames.last()), TraceEntry::Empty)
						&& frame.contexts().next().is_none()
				}
			}) {
			// That code runs at the span it was entered with.
			let (id, aliases) = known(self.reasonable_span);
			frames.push((
				index,
				Captured::Force {
					written: self.reasonable_span,
					forced_at: None,
					deferred: true,
					id,
					aliases,
				},
			));
		}
		match running {
			None => {}
			Some(Running::Native(trace)) => {
				if let Some((name, call_site)) = builtin(trace) {
					frames.push((index, Captured::Builtin { name, call_site }));
				}
			}
			Some(Running::Bytecode(frame)) => match frame.own_trace(self.frames.last()) {
				TraceEntry::FindFile(call_site) => frames.push((
					index,
					Captured::Builtin {
						name: "findFile",
						call_site: Some(call_site),
					},
				)),
				trace => frames.extend(call(&trace).map(|call| (index, call))),
			},
		}
		if let Some(frame) = in_code {
			frames.push((
				index,
				Captured::Running(self.code(frame, self.stack.len(), true)),
			));
		}
		explain::record(Capture {
			frames,
			skipped,
			span: span.unwrap_or(self.reasonable_span),
			repeated: None,
			trailing: vec![],
			earlier,
			fatal,
			in_code: in_code.is_some(),
		})
	}
}
