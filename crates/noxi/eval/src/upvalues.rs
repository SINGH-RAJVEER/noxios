//! This module encapsulates some logic for upvalue handling, which is
//! relevant to both thunks (delayed computations for lazy-evaluation)
//! as well as closures (lambdas that capture variables from the
//! surrounding scope).
//!
//! The upvalues of a scope are whatever data are needed at runtime
//! in order to resolve each free variable in the scope to a value.
//! "Upvalue" is a term taken from Lua.

use std::{
	mem::MaybeUninit,
	ops::{Deref, Index},
	rc::Rc,
	slice,
};

use crate::{
	Value,
	opcode::{Position, UpvalueIdx},
	value::{Closure, NixString},
};

/// The operand that precedes the capture list of a thunk or closure: how many
/// captures follow, how wide each is, and whether the `with` scopes are
/// captured too.
///
/// All entries of a list have the same width, the narrowest of one, two and
/// four bytes that holds each [`Position`]. The VM reads a list for every thunk
/// it creates, so entries must not need decoding, and one byte suffices for
/// nearly every list.
#[derive(Clone, Copy)]
pub(crate) struct CaptureHeader(u64);

impl CaptureHeader {
	pub(crate) fn new(positions: &[Position], captures_with: bool) -> Self {
		let largest = positions.iter().map(|position| position.0).max();
		let width_log2 = match largest.unwrap_or_default() {
			0..=0xff => 0,
			0x100..=0xffff => 1,
			_ => 2,
		};
		Self(((positions.len() as u64) << 3) | (width_log2 << 1) | u64::from(captures_with))
	}

	#[inline(always)]
	pub(crate) fn from_raw(raw: u64) -> Self {
		Self(raw)
	}

	#[inline(always)]
	pub(crate) fn into_raw(self) -> u64 {
		self.0
	}

	#[inline(always)]
	pub(crate) fn count(self) -> usize {
		(self.0 >> 3) as usize
	}

	#[inline(always)]
	pub(crate) fn captures_with(self) -> bool {
		self.0 & 1 == 1
	}

	/// The bytes of one entry.
	#[inline(always)]
	pub(crate) fn width(self) -> usize {
		1 << ((self.0 >> 1) & 0b11)
	}

	/// The bytes of the list.
	#[inline(always)]
	pub(crate) fn size(self) -> usize {
		self.count() * self.width()
	}

	/// The entry at `index` of `list`, the bytes after this operand.
	#[inline(always)]
	pub(crate) fn position(self, list: &[u8], index: usize) -> Position {
		if self.width() == 1 {
			return Position(list[index].into());
		}
		self.wide_position(list, index)
	}

	#[inline(never)]
	fn wide_position(self, list: &[u8], index: usize) -> Position {
		let mut raw = [0; 8];
		let width = self.width();
		raw[..width].copy_from_slice(&list[index * width..][..width]);
		Position(u64::from_le_bytes(raw))
	}
}

/// Structure for carrying upvalues of an UpvalueCarrier.  The
/// implementation of this struct encapsulates the logic for
/// capturing and accessing upvalues.
///
/// Nix's `with` cannot be used to shadow an enclosing binding --
/// like Rust's `use xyz::*` construct, but unlike Javascript's
/// `with (xyz)`.  This means that Nix has two kinds of identifiers,
/// which can be distinguished at compile time:
///
/// - Static identifiers, which are bound in some enclosing scope by
///   `let`, `name:` or `{name}:`
/// - Dynamic identifiers, which are not bound in any enclosing
///   scope
#[derive(Clone, Debug)]
pub struct Upvalues(Captures);

/// `Keyed` fills all 24 bytes, so the compiler places its `Value` first and
/// encodes this tag in the tag of that value, at offset 0. The other variants
/// fit after it. A suspended thunk state, which holds `Upvalues`, stores its
/// own variant in the same byte and stays at 32 bytes. An explicit tag would
/// take another word. The assertions here and on the thunk state check this.
#[derive(Clone, Debug)]
enum Captures {
	Single(Value),
	/// The value and the attribute name of a suspended mapped attribute. The
	/// name is not stored as a `Value`, so it cannot be indexed: a thunk turns
	/// this into `Static` with [`Upvalues::into_frame`] when it is forced.
	Keyed {
		value: Value,
		key: NixString,
	},
	Static(Box<[Value]>),
	Dynamic(Box<DynamicCaptures>),
}

const _: () = assert!(std::mem::size_of::<Upvalues>() == 24);
const _: () = assert!(std::mem::size_of::<FrameUpvalues>() == 24);

#[derive(Clone, Debug)]
struct DynamicCaptures {
	static_upvalues: Box<[Value]>,
	/// The upvalues of dynamic identifiers, if any exist.  This
	/// consists of the value passed to each enclosing `with val;`,
	/// from outermost to innermost. Thunks and closures created in the same
	/// `with` scopes share it.
	with_stack: Rc<[Value]>,
}

/// A thunk transfers its captures to the frame that evaluates it, and so does
/// a function that was called as soon as another one returned it. Closures keep
/// sharing their captures across calls.
#[derive(Debug)]
pub enum FrameUpvalues {
	Owned(Upvalues),
	Shared(Rc<Closure>),
}

impl From<Upvalues> for FrameUpvalues {
	fn from(upvalues: Upvalues) -> Self {
		Self::Owned(upvalues)
	}
}

impl From<Rc<Closure>> for FrameUpvalues {
	fn from(closure: Rc<Closure>) -> Self {
		Self::Shared(closure)
	}
}

impl Deref for FrameUpvalues {
	type Target = Upvalues;

	fn deref(&self) -> &Self::Target {
		match self {
			Self::Owned(upvalues) => upvalues,
			Self::Shared(closure) => &closure.upvalues,
		}
	}
}

/// The capture counts whose buffers [`CapturePool`] keeps: two up to and
/// including `POOLED_COUNTS + 1`.
const POOLED_COUNTS: usize = 8;

/// The buffers kept for each capture count.
const POOL_DEPTH: usize = 32;

/// Static capture buffers of frames that have returned, kept for the next
/// captures of the same count. Most captures belong to a thunk forced soon
/// after it is built, so a buffer is usually reused before the pool fills.
#[derive(Default)]
pub(crate) struct CapturePool {
	free: [Vec<Box<[MaybeUninit<Value>]>>; POOLED_COUNTS],
}

impl CapturePool {
	/// An uninitialised buffer for `count` captures.
	#[inline]
	pub(crate) fn take(&mut self, count: usize) -> Box<[MaybeUninit<Value>]> {
		if let Some(free) = self.free.get_mut(count.wrapping_sub(2))
			&& let Some(buffer) = free.pop()
		{
			#[cfg(feature = "eval-diagnostics")]
			Self::count("reused", count);
			return buffer;
		}
		#[cfg(feature = "eval-diagnostics")]
		Self::count("allocated", count);
		Box::new_uninit_slice(count)
	}

	#[cfg(feature = "eval-diagnostics")]
	fn count(event: &str, count: usize) {
		let limit = POOLED_COUNTS + 2;
		let more = if count >= limit { "+" } else { "" };
		crate::perf_counters::grouped(
			crate::perf_counters::Group::CapturePool,
			format!("{event}/{}{more}", count.min(limit)),
		);
	}

	/// Keep the static capture buffer of `upvalues`, owned by a frame that
	/// has returned, unless the pool for its count is full.
	#[inline]
	pub(crate) fn give(&mut self, upvalues: Upvalues) {
		#[cfg(feature = "eval-diagnostics")]
		if let Captures::Static(values) = &upvalues.0
			&& !values.is_empty()
		{
			let kept = self
				.free
				.get(values.len().wrapping_sub(2))
				.is_some_and(|free| free.len() < POOL_DEPTH);
			Self::count(if kept { "kept" } else { "freed" }, values.len());
		}
		if let Captures::Static(values) = upvalues.0
			&& let Some(free) = self.free.get_mut(values.len().wrapping_sub(2))
			&& free.len() < POOL_DEPTH
		{
			let values = Box::into_raw(values);
			// SAFETY: the pointer owns initialised values, which are dropped
			// once here. `MaybeUninit<Value>` has the layout of `Value` and
			// needs no drop, so the box keeps only the allocation. If a drop
			// unwinds, the allocation leaks.
			free.push(unsafe {
				std::ptr::drop_in_place(values);
				Box::from_raw(values as *mut [MaybeUninit<Value>])
			});
		}
	}
}

impl Upvalues {
	/// Captures held in a buffer from [`CapturePool::take`], each slot filled.
	#[inline]
	pub(crate) fn from_static(values: Box<[Value]>) -> Self {
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::capture_created(values.len(), 0, false);
		Self(Captures::Static(values))
	}

	/// Upvalues are never added after construction, so the count only
	/// matters to callers constructing them whole.
	pub fn with_capacity(_count: usize) -> Self {
		Self(Captures::Static(Box::default()))
	}

	pub(crate) fn from_single(value: Value) -> Self {
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::capture_created(1, 0, false);
		Self(Captures::Single(value))
	}

	/// The captures of a mapped attribute, `value` in slot 0 and `key` in slot
	/// 1, without a buffer. The slots exist only after [`Self::into_frame`].
	#[inline]
	pub(crate) fn from_keyed(key: NixString, value: Value) -> Self {
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::capture_created(2, 0, false);
		Self(Captures::Keyed { value, key })
	}

	/// These captures with every static one in an indexable slot, as bytecode
	/// needs them. Captures leaving a suspended thunk must pass through here.
	#[inline]
	pub(crate) fn into_frame(self) -> Self {
		match self.0 {
			Captures::Keyed { value, key } => {
				#[cfg(feature = "eval-diagnostics")]
				crate::perf_counters::allocation(
					"keyed_capture_buffer",
					std::mem::size_of::<[Value; 2]>(),
				);
				Self(Captures::Static(Box::new([value, Value::String(key)])))
			}
			captures => Self(captures),
		}
	}

	/// Construct an [Upvalues] instance from the raw static and with stacks.
	pub fn from_raw_parts(
		mut static_upvalues: Vec<Value>,
		with_stack: Option<Rc<[Value]>>,
	) -> Self {
		if static_upvalues.len() == 1 && with_stack.is_none() {
			return Self::from_single(static_upvalues.pop().expect("one static capture"));
		}
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::capture_created(
			static_upvalues.len(),
			with_stack.as_ref().map_or(0, |stack| stack.len()),
			!static_upvalues.is_empty(),
		);
		let static_upvalues = static_upvalues.into_boxed_slice();
		Self(match with_stack {
			Some(with_stack) => Captures::Dynamic(Box::new(DynamicCaptures {
				static_upvalues,
				with_stack,
			})),
			None => Captures::Static(static_upvalues),
		})
	}

	/// Get the number of static upvalues that can be indexed. The name held by
	/// a mapped attribute that is still suspended is not one of them.
	pub fn len(&self) -> usize {
		self.static_upvalues().len()
	}

	#[inline]
	pub(crate) fn static_upvalues(&self) -> &[Value] {
		match &self.0 {
			Captures::Single(value) | Captures::Keyed { value, .. } => slice::from_ref(value),
			Captures::Static(values) => values,
			Captures::Dynamic(captures) => &captures.static_upvalues,
		}
	}

	/// Retrieve a single value from the `with_stack`. Returns `None`
	/// if the stack doesn't exist or the value isn't in range.
	pub fn get_from_with_stack(&self, index: usize) -> Option<Value> {
		self.with_stack().get(index).cloned()
	}

	pub fn with_stack(&self) -> &[Value] {
		self.shared_with_stack().map(Rc::as_ref).unwrap_or_default()
	}

	/// The `with` stack, to share with upvalues captured in the same scopes.
	pub fn shared_with_stack(&self) -> Option<&Rc<[Value]>> {
		match &self.0 {
			Captures::Dynamic(captures) => Some(&captures.with_stack),
			_ => None,
		}
	}

	pub fn with_stack_len(&self) -> usize {
		self.with_stack().len()
	}

	pub fn into_static_upvalues(self) -> Vec<Value> {
		match self.0 {
			Captures::Single(value) => vec![value],
			Captures::Keyed { value, key } => vec![value, Value::String(key)],
			Captures::Static(values) => values.into_vec(),
			Captures::Dynamic(captures) => captures.static_upvalues.into_vec(),
		}
	}

	/// Resolve deferred upvalues from the provided stack slice,
	/// mutating them in the internal upvalue slots.
	pub fn resolve_deferred_upvalues(&mut self, stack: &[Value]) {
		let upvalues: &mut [Value] = match &mut self.0 {
			Captures::Single(value) | Captures::Keyed { value, .. } => slice::from_mut(value),
			Captures::Static(values) => values,
			Captures::Dynamic(captures) => &mut captures.static_upvalues,
		};
		for upvalue in upvalues {
			if let Value::DeferredUpvalue(update_from_idx) = upvalue {
				*upvalue = stack[update_from_idx.0].clone();
			}
		}
	}
}

impl Index<UpvalueIdx> for Upvalues {
	type Output = Value;

	fn index(&self, index: UpvalueIdx) -> &Self::Output {
		&self.static_upvalues()[index.0]
	}
}

#[cfg(test)]
mod tests {
	use super::CaptureHeader;
	use crate::opcode::{Position, StackIdx, UpvalueIdx};

	#[test]
	fn capture_lists_use_the_narrowest_width() {
		for (index, width) in [(0, 1), (63, 1), (64, 2), (16_383, 2), (16_384, 4)] {
			let positions = [
				Position::stack_index(StackIdx(1)),
				Position::upvalue_index(UpvalueIdx(index)),
			];
			let header = CaptureHeader::new(&positions, index == 64);
			let header = CaptureHeader::from_raw(header.into_raw());
			assert_eq!(header.count(), 2);
			assert_eq!(header.width(), width);
			assert_eq!(header.size(), 2 * width);
			assert_eq!(header.captures_with(), index == 64);

			let list: Vec<u8> = positions
				.iter()
				.flat_map(|position| position.0.to_le_bytes()[..width].to_vec())
				.collect();
			for (index, position) in positions.iter().enumerate() {
				assert_eq!(header.position(&list, index).0, position.0);
			}
		}
	}
}
