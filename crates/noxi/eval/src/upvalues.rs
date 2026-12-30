//! This module encapsulates some logic for upvalue handling, which is
//! relevant to both thunks (delayed computations for lazy-evaluation)
//! as well as closures (lambdas that capture variables from the
//! surrounding scope).
//!
//! The upvalues of a scope are whatever data are needed at runtime
//! in order to resolve each free variable in the scope to a value.
//! "Upvalue" is a term taken from Lua.

use std::{
	ops::{Deref, Index},
	rc::Rc,
	slice,
};

use crate::{Value, opcode::UpvalueIdx, value::NixString};

/// Wrapper type to assist with assembling [Upvalues].
/// The first bit is used to signify that data for a `with` scope is
/// being used, the other 63 bits define the upvalue count.
pub struct UpvalueData(u64);

impl UpvalueData {
	#[inline]
	pub fn new(count: usize, captures_with: bool) -> Self {
		debug_assert!(
			count < (i64::MAX as usize),
			"upvalue count exceeds storage size"
		);

		let raw = ((count as u64) << 1) | (if captures_with { 1 } else { 0 });
		Self(raw)
	}

	#[inline]
	pub fn from_raw(value: u64) -> Self {
		Self(value)
	}

	#[inline]
	pub fn count(&self) -> usize {
		(self.0 as usize) >> 1
	}

	#[inline]
	pub fn captures_with(&self) -> bool {
		self.0 & 0b1 == 1
	}

	#[inline]
	pub fn into_raw(self) -> u64 {
		self.0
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

/// A thunk transfers its captures to the frame that evaluates it. Closures
/// keep sharing their captures across calls.
#[derive(Debug)]
pub enum FrameUpvalues {
	Owned(Upvalues),
	Shared(Rc<Upvalues>),
}

impl From<Upvalues> for FrameUpvalues {
	fn from(upvalues: Upvalues) -> Self {
		Self::Owned(upvalues)
	}
}

impl From<Rc<Upvalues>> for FrameUpvalues {
	fn from(upvalues: Rc<Upvalues>) -> Self {
		Self::Shared(upvalues)
	}
}

impl Deref for FrameUpvalues {
	type Target = Upvalues;

	fn deref(&self) -> &Self::Target {
		match self {
			Self::Owned(upvalues) => upvalues,
			Self::Shared(upvalues) => upvalues,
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
	free: [Vec<Box<[Value]>>; POOLED_COUNTS],
}

impl CapturePool {
	/// A buffer of `count` captures, each `Value::Null`, if one is kept.
	#[inline]
	pub(crate) fn take(&mut self, count: usize) -> Option<Box<[Value]>> {
		self.free.get_mut(count.wrapping_sub(2))?.pop()
	}

	/// Keep the static capture buffer of `upvalues`, owned by a frame that
	/// has returned, unless the pool for its count is full.
	#[inline]
	pub(crate) fn give(&mut self, upvalues: Upvalues) {
		if let Captures::Static(mut values) = upvalues.0
			&& let Some(free) = self.free.get_mut(values.len().wrapping_sub(2))
			&& free.len() < POOL_DEPTH
		{
			values.fill(Value::Null);
			free.push(values);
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

	fn static_upvalues(&self) -> &[Value] {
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
	use super::UpvalueData;
	#[test]
	fn test_upvalue() {
		assert_eq!(
			std::mem::size_of::<UpvalueData>(),
			std::mem::size_of::<usize>(),
			"The size of the UpvalueData should match the size of usize/u64."
		);
		let value = UpvalueData::new(456, false);
		assert!(!value.captures_with());
		assert_eq!(value.count(), 456);

		let value = UpvalueData::from_raw(value.into_raw());
		assert!(!value.captures_with());
		assert_eq!(value.count(), 456);

		let value = UpvalueData::new(1024, true);
		assert!(value.captures_with());
		assert_eq!(value.count(), 1024);

		let value = UpvalueData::from_raw(value.into_raw());
		assert!(value.captures_with());
		assert_eq!(value.count(), 1024);
	}
}
