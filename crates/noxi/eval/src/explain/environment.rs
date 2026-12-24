//! The values that the code of a recorded frame could use, by the source
//! position of the name that uses them.
//!
//! The compiler gives every name a slot of the frame, and the instruction
//! that reads the slot keeps the position of the name. That decides what a
//! name stood for when the evaluation failed, where the source alone cannot:
//! which call an argument belongs to, which of the sets of `with` a name came
//! from, and where an attribute of a computed set was written.

use std::rc::Rc;

use codemap::Span;

use super::context::ready;
use super::syntax;
use super::{Capture, Captured, Code};
use crate::chunk::Chunk;
use crate::opcode::{CodeIdx, ConstantIdx, Op, OpArg, Position};
use crate::syntax::ast::{self, AstNode};
use crate::value::Lambda;
use crate::{SourceCode, Value};

/// Where the code of a frame reads a name from.
#[derive(Clone, Debug)]
enum Slot {
	Local(usize),
	Capture(usize),
	/// The innermost set of a `with` that has it.
	With,
	/// Part of the code, as builtins are.
	Constant(Value),
}

/// The instructions of `chunk`, with the positions of their operands.
fn operations(chunk: &Chunk) -> impl Iterator<Item = (usize, Op)> + '_ {
	let mut at = 0;
	let end = chunk.last_op().map_or(0, |(_, last)| last + 1);
	std::iter::from_fn(move || {
		if at >= end {
			return None;
		}
		let start = at;
		let op: Op = chunk.code[at].into();
		at += 1;
		match op.arg_type() {
			OpArg::None => {}
			OpArg::Fixed => at += 2,
			OpArg::Uvarint => at += chunk.read_uvarint(at).1,
			OpArg::Custom => match op {
				Op::CoerceToString => at += 1,
				_ => {
					at += chunk.read_uvarint(at).1;
					let (data, size) = chunk.read_uvarint(at);
					at += size;
					for _ in 0..data >> 1 {
						at += chunk.read_uvarint(at).1;
					}
				}
			},
		}
		Some((start, op))
	})
}

/// The code a closure or thunk is made from by the instruction at `at`, and
/// where its captures are read from.
fn nested(chunk: &Chunk, at: usize) -> Option<(&Rc<Lambda>, Vec<Position>)> {
	let mut at = at + 1;
	let (constant, size) = chunk.read_uvarint(at);
	at += size;
	let (data, size) = chunk.read_uvarint(at);
	at += size;
	let positions = (0..data >> 1)
		.map(|_| {
			let (position, size) = chunk.read_uvarint(at);
			at += size;
			Position(position)
		})
		.collect();
	match chunk.get_constant(ConstantIdx(constant as usize))? {
		Value::Blueprint(lambda) => Some((lambda, positions)),
		_ => None,
	}
}

fn slot_at(position: Position) -> Option<Slot> {
	position
		.runtime_stack_index()
		.or(position.runtime_deferred_local())
		.map(|index| Slot::Local(index.0))
		.or_else(|| {
			position
				.runtime_upvalue_index()
				.map(|index| Slot::Capture(index.0))
		})
}

/// The deepest nesting of code that is searched.
const MAX_NESTING: usize = 64;

/// The slot of `lambda` that the name at `name` is read from. `None` if the
/// name is not in its code, or stands for a value of code nested in it.
/// `with` tells whether the sets of the `with` expressions entered by the
/// code of `lambda` itself are known.
fn slot(
	source: &SourceCode,
	lambda: &Lambda,
	name: Span,
	with: bool,
	depth: usize,
) -> Option<Slot> {
	if depth > MAX_NESTING {
		return None;
	}
	let chunk = &lambda.chunk;
	let mut entered = false;
	for (at, op) in operations(chunk) {
		let here = || source.original_span(chunk.get_span(CodeIdx(at))) == name;
		match op {
			Op::PushWith => entered = true,
			Op::GetLocal if here() => {
				return Some(Slot::Local(chunk.read_uvarint(at + 1).0 as usize));
			}
			Op::GetUpvalue if here() => {
				return Some(Slot::Capture(chunk.read_uvarint(at + 1).0 as usize));
			}
			Op::ResolveWith if here() => {
				return (with || !entered).then_some(Slot::With);
			}
			Op::Constant if here() => {
				let constant =
					chunk.get_constant(ConstantIdx(chunk.read_uvarint(at + 1).0 as usize));
				if let Some(
					value @ (Value::Builtin(_) | Value::Attrs(_) | Value::Bool(_) | Value::Null),
				) = constant
				{
					return Some(Slot::Constant(value.clone()));
				}
			}
			Op::Closure | Op::ThunkClosure | Op::ThunkSuspended => {
				let Some((inner, positions)) = nested(chunk, at) else {
					continue;
				};
				match slot(source, inner, name, false, depth + 1) {
					Some(Slot::Capture(index)) => return slot_at(*positions.get(index)?),
					Some(Slot::With) => return (with || !entered).then_some(Slot::With),
					Some(Slot::Constant(value)) => return Some(Slot::Constant(value)),
					Some(Slot::Local(_)) => return None,
					None => {}
				}
			}
			_ => {}
		}
	}
	None
}

/// The attribute that the code of `inherit (set) name;` selects.
pub(super) fn inherited_name(lambda: &Lambda) -> Option<String> {
	let chunk = &lambda.chunk;
	let mut constant = None;
	let mut name = None;
	for (at, op) in operations(chunk) {
		match op {
			Op::Constant => {
				constant =
					match chunk.get_constant(ConstantIdx(chunk.read_uvarint(at + 1).0 as usize)) {
						Some(Value::String(name)) => name.as_str().ok().map(str::to_owned),
						_ => None,
					};
			}
			Op::AttrsSelect => name = constant.take(),
			_ => {}
		}
	}
	name
}

/// The slots of `outer` that each capture of `inner`, which is code nested in
/// it, comes from. A capture of a value made in between has none.
fn captured_slots(outer: &Lambda, inner: &Rc<Lambda>, depth: usize) -> Option<Vec<Option<Slot>>> {
	if depth > MAX_NESTING {
		return None;
	}
	for (at, op) in operations(&outer.chunk) {
		if !matches!(op, Op::Closure | Op::ThunkClosure | Op::ThunkSuspended) {
			continue;
		}
		let Some((code, positions)) = nested(&outer.chunk, at) else {
			continue;
		};
		let of = |index: usize| positions.get(index).copied().and_then(slot_at);
		if Rc::ptr_eq(code, inner) {
			return Some((0..positions.len()).map(of).collect());
		}
		if let Some(slots) = captured_slots(code, inner, depth + 1) {
			return Some(
				slots
					.into_iter()
					.map(|slot| match slot? {
						Slot::Capture(index) => of(index),
						_ => None,
					})
					.collect(),
			);
		}
	}
	None
}

/// How two values of one name compare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Likeness {
	/// One value, not a copy of it.
	Same,
	/// Equal, of a kind that does not tell one from another.
	Equal,
	Different,
}

pub(super) fn likeness(a: &Value, b: &Value) -> Likeness {
	if let (Value::Thunk(a), Value::Thunk(b)) = (a, b)
		&& a.as_ptr() == b.as_ptr()
	{
		return Likeness::Same;
	}
	let (Some(a), Some(b)) = (ready(a), ready(b)) else {
		return Likeness::Different;
	};
	let same = |same: bool| {
		if same {
			Likeness::Same
		} else {
			Likeness::Different
		}
	};
	let equal = |equal: bool| {
		if equal {
			Likeness::Equal
		} else {
			Likeness::Different
		}
	};
	match (&a, &b) {
		(Value::Null, Value::Null) => Likeness::Equal,
		(Value::Bool(a), Value::Bool(b)) => equal(a == b),
		(Value::Integer(a), Value::Integer(b)) => equal(a == b),
		(Value::Float(a), Value::Float(b)) => equal(a.to_bits() == b.to_bits()),
		(Value::Path(a), Value::Path(b)) => equal(a == b),
		(Value::String(a), Value::String(b)) => equal(a.as_bytes() == b.as_bytes()),
		(Value::Attrs(a), Value::Attrs(b)) if a.is_empty() && b.is_empty() => Likeness::Equal,
		(Value::Attrs(a), Value::Attrs(b)) => same(a.ptr_eq(b)),
		(Value::List(a), Value::List(b)) if a.is_empty() && b.is_empty() => Likeness::Equal,
		(Value::List(a), Value::List(b)) => same(a.ptr_eq(b)),
		(Value::Closure(a), Value::Closure(b)) => same(Rc::ptr_eq(a, b)),
		(Value::Builtin(a), Value::Builtin(b)) => equal(a.name() == b.name()),
		_ => Likeness::Different,
	}
}

/// The call that a frame runs.
#[derive(Clone, Copy, Debug)]
pub(super) struct Call {
	pub(super) function: Span,
	/// The application in the source, unless a builtin made the call.
	pub(super) site: Option<Span>,
	/// The frame whose code is waiting for the call.
	pub(super) caller: Option<usize>,
}

/// A recorded frame of code.
pub(super) struct Frame<'a> {
	code: &'a Code,
	pub(super) call: Option<Call>,
	/// The identity of the deferred value it computes.
	id: Option<usize>,
	/// Whether it computes a part of the expression of the frame below, made
	/// by that frame just before.
	part: bool,
	/// Whether it is the frame that failed, whose own `with` sets are known.
	running: bool,
	/// Where it waits for the frame above.
	waiting: Option<Span>,
}

/// A value found in the environment of a frame.
#[derive(Clone, Debug)]
pub(super) struct Found {
	pub(super) value: Value,
	/// For an attribute of a set, where that set got it.
	pub(super) position: Option<Span>,
}

/// The recorded frames of code, outermost first.
#[derive(Default)]
pub(super) struct Environment<'a> {
	/// `None` without frames.
	source: Option<&'a SourceCode>,
	pub(super) frames: Vec<Frame<'a>>,
}

impl<'a> Environment<'a> {
	pub(super) fn new(capture: &'a Capture, source: &'a SourceCode) -> Self {
		let mut frames: Vec<Frame<'a>> = vec![];
		// The entry that says what the next code is.
		let mut entry: Option<(usize, &Captured)> = None;
		// The index of the frame of the last code.
		let mut below: Option<usize> = None;
		for (index, captured) in &capture.frames {
			let (code, waiting) = match captured {
				Captured::At {
					code: Some(code),
					span,
				} => (code, Some(*span)),
				Captured::Running(code) => (code, None),
				Captured::Force { .. } | Captured::Call { .. } => {
					entry = Some((*index, captured));
					continue;
				}
				_ => continue,
			};
			let synthetic = frames
				.last()
				.is_some_and(|frame| frame.code.lambda.synthetic_call);
			let mut frame = Frame {
				code,
				call: None,
				id: None,
				part: false,
				running: waiting.is_none(),
				waiting,
			};
			match entry.take() {
				Some((
					of,
					Captured::Call {
						function,
						call_site,
						..
					},
				)) if of == *index => {
					frame.call = function.map(|function| Call {
						function: source.original_span(function),
						// A generated call stands for one a builtin makes.
						site: call_site.filter(|_| !synthetic),
						caller: frames
							.len()
							.checked_sub(1)
							.filter(|_| below.is_some_and(|below| below + 1 == *index))
							.filter(|_| call_site.is_some())
							.filter(|&caller| frames[caller].waiting == *call_site),
					});
				}
				// The frame of a direct force is the one below its code.
				Some((of, Captured::Force { deferred, id, .. }))
					if of == *index || of + 1 == *index =>
				{
					frame.id = *id;
					frame.part = !deferred;
				}
				_ => {}
			}
			frames.push(frame);
			below = Some(*index);
		}
		// Without code of its own, the error came from the last code there is.
		if let Some(last) = frames.last_mut() {
			last.running = true;
		}
		Self {
			source: Some(source),
			frames,
		}
	}

	/// The frame that failed.
	pub(super) fn innermost(&self) -> Option<usize> {
		self.frames.len().checked_sub(1)
	}

	/// The slot that the code of `frame` reads the name at `span` from. The
	/// position is that in the original source.
	fn slot(&self, frame: usize, span: Span) -> Option<Slot> {
		let known = &self.frames[frame];
		slot(self.source?, &known.code.lambda, span, known.running, 0)
	}

	fn read(&self, frame: usize, slot: &Slot) -> Option<Value> {
		let code = self.frames[frame].code;
		let value = match slot {
			Slot::Local(index) => code.locals.get(*index)?,
			Slot::Capture(index) => code.captures.get(*index)?,
			Slot::Constant(value) => value,
			Slot::With => return None,
		};
		(!matches!(
			value,
			Value::DeferredUpvalue(_) | Value::FinaliseRequest(_) | Value::AttrNotFound
		))
		.then(|| value.clone())
	}

	/// Whether the name at `span` in the code of `frame` stands for a builtin
	/// value.
	pub(super) fn is_builtin(&self, frame: usize, span: Span) -> bool {
		matches!(self.slot(frame, span), Some(Slot::Constant(_)))
	}

	/// What the name `text` at `span` stood for in `frame`, or in the code
	/// that made what the frame computes, if it is written there.
	pub(super) fn name(&self, frame: usize, span: Span, text: &str) -> Option<Found> {
		let (mut frame, mut slot) = (frame, self.slot(frame, span));
		while slot.is_none() {
			frame = self.maker(frame, false)?;
			slot = self.slot(frame, span);
		}
		match slot? {
			Slot::With => self.namespace(frame, span, text).map(|(_, found, _)| found),
			slot => Some(Found {
				value: self.read(frame, &slot)?,
				position: None,
			}),
		}
	}

	/// Whether the name at `span` in the code of `frame` was looked up in the
	/// sets of `with`, and if so, in how many of them outwards until one had
	/// it, with what that one has, and that set.
	pub(super) fn namespace(
		&self,
		frame: usize,
		span: Span,
		text: &str,
	) -> Option<(usize, Found, Value)> {
		let known = &self.frames[frame];
		let Slot::With = self.slot(frame, span)? else {
			return None;
		};
		for (outwards, whole) in known.code.with.iter().rev().enumerate() {
			let Value::Attrs(set) = ready(whole)? else {
				return None;
			};
			if let Some(value) = set.select(text) {
				return Some((
					outwards,
					Found {
						value: value.clone(),
						position: set.get_attr_pos(text),
					},
					whole.clone(),
				));
			}
		}
		None
	}

	/// The value that the name at `span`, which both frames use, has in `of`,
	/// compared to that in `frame`.
	pub(super) fn compare(&self, frame: usize, of: usize, span: Span) -> Option<Likeness> {
		let value = |frame: usize| self.read(frame, &self.slot(frame, span)?);
		Some(likeness(&value(frame)?, &value(of)?))
	}

	/// The value that the name at `span` has in `of`, compared to `value`.
	pub(super) fn compare_with(&self, value: &Value, of: usize, span: Span) -> Option<Likeness> {
		Some(likeness(value, &self.read(of, &self.slot(of, span)?)?))
	}

	/// The argument of the call of `frame`.
	pub(super) fn parameter(&self, frame: usize) -> Option<Value> {
		self.frames[frame].code.locals.first().cloned()
	}

	/// The set passed to the call of `frame`, for a function that takes one
	/// apart.
	pub(super) fn argument(&self, frame: usize) -> Option<crate::value::NixAttrs> {
		let code = self.frames[frame].code;
		code.lambda.formals.as_ref()?;
		match ready(code.locals.first()?)? {
			Value::Attrs(set) => Some(set),
			_ => None,
		}
	}

	/// The number of slots, from the first, that hold the parameters of the
	/// function `lambda`.
	fn parameters(lambda: &Lambda) -> usize {
		1 + lambda.formals.as_ref().map_or(0, |formals| {
			formals
				.arguments
				.iter()
				.map(|formal| 1 + usize::from(formal.has_default))
				.sum()
		})
	}

	/// Whether the thunk with the identity `thunk` in the slot `index` was
	/// made by the call of `frame`: a value of its own, rather than one that
	/// it was given, or that all calls of the function share.
	fn made_by(&self, frame: usize, index: usize, thunk: usize) -> bool {
		let known = &self.frames[frame];
		let code = known.code;
		let is = |value: &Value| matches!(value, Value::Thunk(other) if other.as_ptr() as usize == thunk);
		let given = known.call.is_some()
			&& match (&code.lambda.formals, self.argument(frame)) {
				// A parameter the argument does not have is a default, which
				// the call made.
				(Some(formals), Some(set)) => formals
					.arguments
					.iter()
					.any(|formal| set.select(&formal.name).is_some_and(is)),
				_ => code
					.locals
					.iter()
					.take(Self::parameters(&code.lambda))
					.any(is),
			};
		code.locals.get(index).is_some_and(is)
			&& !given
			&& !code.captures.iter().any(is)
			&& !code.lambda.chunk.constants.iter().any(is)
	}

	/// Whether the code of `frame` is outside of all functions in its file, so
	/// that it is evaluated only once.
	fn runs_once(&self, frame: usize) -> bool {
		let known = &self.frames[frame];
		known.call.is_none()
			&& self
				.source
				.and_then(|source| {
					syntax::with_tree(source, known.code.lambda.thunk_span(), |tree, at| {
						let mut node = Some(syntax::expression_at(tree, &at)?.any());
						while let Some(current) = node {
							if current.cast::<ast::Lambda>().is_some() {
								return Some(false);
							}
							node = current.parent();
						}
						Some(true)
					})
				})
				.unwrap_or(false)
	}

	/// The call whose code made the deferred value that `frame` computes, or
	/// the frame itself if it is a call. `None` unless that is certain:
	/// another call of the same function may have made it.
	pub(super) fn owner(&self, frame: usize) -> Option<usize> {
		let inner = &self.frames[frame];
		if inner.call.is_some() {
			return Some(frame);
		}
		if inner.part {
			return self.owner(frame.checked_sub(1)?);
		}
		self.maker(frame, true)
	}

	/// The frame whose code made what `frame` computes, or only a call. `None`
	/// unless that is certain.
	pub(super) fn maker(&self, frame: usize, only_call: bool) -> Option<usize> {
		let inner = &self.frames[frame];
		if inner.part && !only_call {
			return frame.checked_sub(1);
		}
		for call in (0..frame).rev() {
			let outer = &self.frames[call];
			if only_call && outer.call.is_none() {
				continue;
			}
			let Some(slots) = captured_slots(&outer.code.lambda, &inner.code.lambda, 0) else {
				continue;
			};
			let mut certain = self.runs_once(call)
				|| inner.id.is_some_and(|id| {
					(0..outer.code.locals.len()).any(|index| self.made_by(call, index, id))
				});
			let mut possible = true;
			for (index, slot) in slots.iter().enumerate() {
				let (Some(slot), Some(value)) = (slot, inner.code.captures.get(index)) else {
					continue;
				};
				let Some(other) = self.read(call, slot) else {
					continue;
				};
				match likeness(value, &other) {
					Likeness::Different => possible = false,
					Likeness::Same => {
						if let (Slot::Local(index), Value::Thunk(thunk)) = (slot, value) {
							certain |= self.made_by(call, *index, thunk.as_ptr() as usize);
						}
					}
					Likeness::Equal => {}
				}
			}
			if possible && certain {
				return Some(call);
			}
		}
		None
	}
}
