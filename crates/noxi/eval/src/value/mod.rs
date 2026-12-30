//! This module implements the backing representation of runtime
//! values in the Nix language.
use bstr::{BString, ByteVec};
use codemap::Span;
use lexical_core::format::CXX_LITERAL;
use serde::Deserialize;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt::Display;
use std::io::Write;
use std::mem::MaybeUninit;
use std::num::{NonZeroI32, NonZeroUsize};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::LazyLock;

#[cfg(feature = "arbitrary")]
mod arbitrary;
mod attrs;
mod builtin;
mod function;
mod json;
pub(crate) use json::into_json_string;
mod list;
mod path;
pub(crate) mod print;
mod string;
mod thunk;

use crate::AddContext;
use crate::errors::{CatchableErrorKind, ErrorKind, Trace};
use crate::opcode::StackIdx;
use crate::vm::generators::{self, GenCo};
pub(crate) use attrs::AttrPositions;
pub use attrs::NixAttrs;
pub(crate) use attrs::cppnix_attribute_order;
pub(crate) use builtin::PendingBuiltin;
pub use builtin::{Builtin, BuiltinResult};
pub use function::{Closure, Lambda};
pub(crate) use function::{CodeContext, LambdaName, Leaf};
pub(crate) use function::{Formal, Formals};
pub use list::NixList;
pub use path::canon_path;
pub use print::{Ambiguous, AmbiguousUnshared, PrintOptions, ValuePrinter};
pub use string::{NixContext, NixContextElement, NixString};
pub use thunk::Thunk;
pub(crate) use thunk::{Aliases, Followed};

pub use self::thunk::ThunkSet;

/// The bytes a hash table with room for `capacity` entries requests.
#[cfg(feature = "eval-diagnostics")]
pub(crate) fn table_bytes<T>(capacity: usize) -> usize {
	let buckets = match capacity {
		0 => return 0,
		1..=3 => 4,
		4..=7 => 8,
		_ => (capacity * 8 / 7).next_power_of_two(),
	};
	(buckets * size_of::<T>()).next_multiple_of(16) + buckets + 16
}

#[warn(variant_size_differences)]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Value {
	Null,
	Bool(bool),
	Integer(i64),
	Float(f64),
	String(NixString),

	#[serde(skip)]
	Path(Box<PathBuf>),
	Attrs(NixAttrs),
	List(NixList),

	#[serde(skip)]
	Closure(Rc<Closure>), // must use Rc<Closure> here in order to get proper pointer equality

	#[serde(skip)]
	Builtin(Builtin),

	// Internal values that, while they technically exist at runtime,
	// are never returned to or created directly by users.
	#[serde(skip_deserializing)]
	Thunk(Thunk),

	// See [`compiler::compile_select_or()`] for explanation
	#[serde(skip)]
	AttrNotFound,

	// this can only occur in Chunk::Constants and nowhere else
	#[serde(skip)]
	Blueprint(Rc<Lambda>),

	#[serde(skip)]
	DeferredUpvalue(StackIdx),
	#[serde(skip)]
	UnresolvedPath(Box<PathBuf>),

	#[serde(skip)]
	FinaliseRequest(bool),

	#[serde(skip)]
	Catchable(Box<CatchableErrorKind>),
}

impl Clone for Value {
	fn clone(&self) -> Self {
		self.share()
	}
}

impl Value {
	/// Clone the value, inline unless it is a string or boxed. For the VM's
	/// most frequent copies; everything else uses `clone`.
	#[inline(always)]
	pub(crate) fn share(&self) -> Self {
		let mut clone = MaybeUninit::uninit();
		self.share_into(&mut clone);
		// SAFETY: `share_into` always writes a value.
		unsafe { clone.assume_init() }
	}

	/// Clone the value into `slot`, as [`share`](Self::share) does.
	///
	/// Cloning a shared value only counts another owner, so the value itself
	/// can be copied whole. Building a new one instead would store its tag and
	/// its pointer separately, and the next load of all 16 bytes, which usually
	/// follows at once, would stall until both stores have reached the cache.
	/// Returned values are split up in the same way when they are moved on, so
	/// values that go to memory are cloned right where they are kept.
	#[inline(always)]
	pub(crate) fn share_into(&self, slot: &mut MaybeUninit<Value>) {
		match self {
			Value::Null
			| Value::Bool(_)
			| Value::Integer(_)
			| Value::Float(_)
			| Value::AttrNotFound
			| Value::DeferredUpvalue(_)
			| Value::FinaliseRequest(_) => {}
			Value::Thunk(thunk) => std::mem::forget(thunk.clone()),
			Value::Attrs(attrs) => std::mem::forget(attrs.clone()),
			Value::List(list) => std::mem::forget(list.clone()),
			Value::Closure(closure) => std::mem::forget(closure.clone()),
			Value::Builtin(builtin) => std::mem::forget(builtin.clone()),
			Value::Blueprint(lambda) => std::mem::forget(lambda.clone()),
			Value::String(_) | Value::Path(_) | Value::UnresolvedPath(_) | Value::Catchable(_) => {
				slot.write(self.clone_owned());
				return;
			}
		}
		// SAFETY: scalars own nothing. The other variants handled above hold
		// one counted pointer; the clone forgotten there is the owner that the
		// copy made here takes over. `slot` is borrowed exclusively, so it
		// does not overlap `self`.
		unsafe { std::ptr::copy_nonoverlapping(self, slot.as_mut_ptr(), 1) }
	}

	/// The part of [`share`](Self::share) for values that may own their
	/// allocation alone.
	#[inline(never)]
	fn clone_owned(&self) -> Self {
		match self {
			Value::String(string) => {
				let clone = string.clone();
				if clone.ptr_eq(string) {
					std::mem::forget(clone);
					// SAFETY: the forgotten clone is an owner of the same
					// allocation, which the copy takes over.
					return unsafe { std::ptr::read(self) };
				}
				Value::String(clone)
			}
			Value::Path(path) => Value::Path(path.clone()),
			Value::UnresolvedPath(path) => Value::UnresolvedPath(path.clone()),
			Value::Catchable(kind) => Value::Catchable(kind.clone()),
			_ => unreachable!("only strings and boxed values are cloned here"),
		}
	}
}

impl From<CatchableErrorKind> for Value {
	#[inline]
	fn from(c: CatchableErrorKind) -> Value {
		Value::Catchable(Box::new(c))
	}
}

impl<V> From<Result<V, CatchableErrorKind>> for Value
where
	Value: From<V>,
{
	#[inline]
	fn from(v: Result<V, CatchableErrorKind>) -> Value {
		match v {
			Ok(v) => v.into(),
			Err(e) => Value::Catchable(Box::new(e)),
		}
	}
}

static WRITE_FLOAT_OPTIONS: LazyLock<lexical_core::WriteFloatOptions> = LazyLock::new(|| {
	lexical_core::WriteFloatOptionsBuilder::new()
		.trim_floats(true)
		.round_mode(lexical_core::write_float_options::RoundMode::Round)
		.positive_exponent_break(Some(NonZeroI32::new(5).unwrap()))
		.negative_exponent_break(Some(NonZeroI32::new(-4).unwrap()))
		.max_significant_digits(Some(NonZeroUsize::new(6).unwrap()))
		.build()
		.unwrap()
});

// Helper macros to generate the to_*/as_* macros while accounting for
// thunks.

/// Generate an `as_*` method returning a reference to the expected
/// type, or a type error. This only works for types that implement
/// `Copy`, as returning a reference to an inner thunk value is not
/// possible.
///
/// Generate an `as_*/to_*` accessor method that returns either the
/// expected type, or a type error.
macro_rules! gen_cast {
	( $name:ident, $type:ty, $expected:expr, $variant:pat, $result:expr ) => {
		pub fn $name(&self) -> Result<$type, ErrorKind> {
			match self {
				$variant => Ok($result),
				Value::Thunk(thunk) => Self::$name(&thunk.value()),
				other => Err(type_error($expected, &other)),
			}
		}
	};
}

/// Generate an `as_*_mut/to_*_mut` accessor method that returns either the
/// expected type, or a type error.
macro_rules! gen_cast_mut {
	( $name:ident, $type:ty, $expected:expr, $variant:ident) => {
		pub fn $name(&mut self) -> Result<&mut $type, ErrorKind> {
			match self {
				Value::$variant(x) => Ok(x),
				other => Err(type_error($expected, &other)),
			}
		}
	};
}

/// Generate an `is_*` type-checking method.
macro_rules! gen_is {
	( $name:ident, $variant:pat ) => {
		#[inline]
		pub fn $name(&self) -> bool {
			match self {
				$variant => true,
				Value::Thunk(thunk) => Self::$name(&thunk.value()),
				_ => false,
			}
		}
	};
}

/// Describes what input types are allowed when coercing a `Value` to a string
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CoercionKind {
	/// If false only coerce already "stringly" types like strings and paths, but
	/// also coerce sets that have a `__toString` attribute. In noxi, this is
	/// usually called a weak coercion. Equivalent to passing `false` as the
	/// `coerceMore` argument of `EvalState::coerceToString` in C++ Nix.
	///
	/// If true coerce all value types included by a weak coercion, but also
	/// coerce `null`, booleans, integers, floats and lists of coercible types.
	/// Consequently, we call this a strong coercion. Equivalent to passing
	/// `true` as `coerceMore` in C++ Nix.
	pub strong: bool,

	/// If `import_paths` is `true`, paths are imported into the store and their
	/// store path is the result of the coercion (equivalent to the
	/// `copyToStore` argument of `EvalState::coerceToString` in C++ Nix).
	pub import_paths: bool,
}

impl From<CoercionKind> for u8 {
	fn from(k: CoercionKind) -> u8 {
		k.strong as u8 | ((k.import_paths as u8) << 1)
	}
}

impl From<u8> for CoercionKind {
	fn from(byte: u8) -> Self {
		CoercionKind {
			strong: byte & 0x01 != 0,
			import_paths: byte & 0x02 != 0,
		}
	}
}

impl<T> From<T> for Value
where
	T: Into<NixString>,
{
	fn from(t: T) -> Self {
		Self::String(t.into())
	}
}

/// Controls what kind of by-pointer equality comparison is allowed.
///
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PointerEquality {
	/// Pointer equality not allowed at all.
	ForbidAll,

	/// Pointer equality comparisons only allowed for nested values.
	AllowNested,

	/// Pointer equality comparisons are allowed in all contexts.
	AllowAll,
}

impl Value {
	/// Construct a [`Value::Attrs`] from a [`NixAttrs`].
	pub fn attrs(attrs: NixAttrs) -> Self {
		Self::Attrs(attrs)
	}

	/// Deeply forces a value, traversing e.g. lists and attribute sets and forcing
	/// their contents, too.
	///
	/// This is a generator function.
	/// `path` holds CppNix's `forceValueDeep` trace frames for the element
	/// being forced, which the VM reads if forcing it fails.
	pub(super) async fn deep_force(
		self,
		co: GenCo,
		span: Span,
		path: Rc<RefCell<Vec<Trace>>>,
	) -> Result<Value, ErrorKind> {
		if let Some(v) = Self::deep_force_(self.clone(), co, span, path).await? {
			Ok(v)
		} else {
			Ok(self)
		}
	}

	/// Returns Some(v) or None to indicate the returned value is myself
	async fn deep_force_(
		myself: Value,
		co: GenCo,
		span: Span,
		path: Rc<RefCell<Vec<Trace>>>,
	) -> Result<Option<Value>, ErrorKind> {
		// This is a stack of values which still remain to be forced, each
		// with the trace frame for its position in the value. `None` ends
		// an element's frame once its contents are forced.
		let mut vals: Vec<Option<(Value, Option<Trace>)>> = vec![Some((myself, None))];

		let mut thunk_set: ThunkSet = Default::default();
		let mut visited_thunks = Vec::new();
		let budget = generators::request_recursion_budget(&co).await;

		loop {
			let v = match vals.pop() {
				None => return Ok(None),
				Some(None) => {
					path.borrow_mut().pop();
					continue;
				}
				Some(Some((v, frame))) => {
					if let Some(frame) = frame {
						path.borrow_mut().push(frame);
						vals.push(None);
					}
					v
				}
			};
			if path.borrow().len() >= budget {
				return Err(ErrorKind::At {
					message: "stack overflow; max-call-depth exceeded".into(),
					span: match &v {
						Value::Thunk(t) => t.determining_span(),
						_ => None,
					}
					.or_else(|| path.borrow().last().and_then(|t| t.span))
					.unwrap_or(span),
				});
			}

			// Get rid of any top-level thunks, and bail out of self-recursive
			// thunks.
			let value = if let Value::Thunk(t) = &v {
				if !thunk_set.insert(t) {
					continue;
				}
				visited_thunks.push(t.clone());
				Thunk::force_(t.clone(), &co, span).await?
			} else {
				v
			};

			match value {
				// Short-circuit on already evaluated values, or fail on internal values.
				Value::Null
				| Value::Bool(_)
				| Value::Integer(_)
				| Value::Float(_)
				| Value::String(_)
				| Value::Path(_)
				| Value::Closure(_)
				| Value::Builtin(_) => continue,

				Value::List(list) => {
					for (index, val) in list.into_iter().enumerate().rev() {
						let frame = Trace::new(
							None,
							format!("while evaluating list element at index {index}"),
						);
						vals.push(Some((val, Some(frame))));
					}
					continue;
				}

				Value::Attrs(attrs) => {
					let positions = attrs.clone();
					// In CppNix's order, which decides the attribute an error
					// is reported for.
					let mut entries: Vec<_> = attrs.into_iter_sorted().collect();
					entries.sort_by(|(a, _), (b, _)| {
						attrs::cppnix_attribute_order(a.as_bytes(), b.as_bytes())
					});
					for (name, val) in entries.into_iter().rev() {
						let frame = Trace::new(
							positions.get_attr_pos(&name),
							format!(
								"while evaluating the attribute '{}'",
								bstr::ByteSlice::to_str_lossy(name.as_bytes())
							),
						);
						vals.push(Some((val, Some(frame))));
					}
					continue;
				}

				Value::Thunk(_) => panic!("noxi bug: force_value() returned a thunk"),

				Value::Catchable(_) => return Ok(Some(value)),

				Value::AttrNotFound
				| Value::Blueprint(_)
				| Value::DeferredUpvalue(_)
				| Value::UnresolvedPath(_)
				| Value::FinaliseRequest(_) => panic!(
					"noxi bug: internal value left on stack: {}",
					value.type_of()
				),
			}
		}
	}

	pub async fn coerce_to_string(
		self,
		co: GenCo,
		kind: CoercionKind,
		span: Span,
	) -> Result<Value, ErrorKind> {
		self.coerce_to_string_(&co, kind, span).await
	}

	/// Coerce a `Value` to a string. See `CoercionKind` for a rundown of what
	/// input types are accepted under what circumstances.
	pub async fn coerce_to_string_(
		self,
		co: &GenCo,
		kind: CoercionKind,
		span: Span,
	) -> Result<Value, ErrorKind> {
		if let Some(value) = crate::vm::native::coerce(&self, kind) {
			return Ok(value);
		}
		enum Item {
			// A value and how many coercions enclose it.
			Value(Value, usize),
			WithSeparator(Value, usize),
			Space,
		}

		// Asked for only once a coercion nests, because most do not.
		let mut budget = None;
		let mut out = BString::default();
		let mut out_context: NixContext = NixContext::new();

		let mut worklist = vec![Item::Value(self, 0)];
		while let Some(item) = worklist.pop() {
			if let Item::Value(_, depth @ 1..) | Item::WithSeparator(_, depth @ 1..) = &item {
				let budget = match budget {
					Some(budget) => budget,
					// Strong coercions run inside a builtin call, which takes a
					// level of its own; interpolation does not.
					None => *budget.insert(
						generators::request_recursion_budget(co).await + usize::from(!kind.strong),
					),
				};
				if *depth > budget {
					return Err(ErrorKind::At {
						message: "stack overflow; max-call-depth exceeded".into(),
						span,
					});
				}
			}
			let (value, depth) = match item {
				Item::Space => {
					out.push(b' ');
					continue;
				}
				Item::Value(value, depth) => (value.force(co, span).await?, depth),
				Item::WithSeparator(value, depth) => {
					let value = value.force(co, span).await?;

					// Separate non-final list elements with a space, except when the element is
					// an empty list. Queue the space so nested values are fully coerced before
					// the separator is emitted.
					if !matches!(&value, Value::List(list) if list.is_empty()) {
						worklist.push(Item::Space);
					}
					(value, depth)
				}
			};

			match (value, kind) {
				// coercions that are always done
				(Value::String(mut s), _) => {
					if let Some(ctx) = s.take_context() {
						out_context.extend(*ctx);
					}

					out.push_str(s);
				}

				// TODO(sterni): Think about proper encoding handling here. This needs
				// general consideration anyways, since one current discrepancy between
				// C++ Nix and noxi is that the former's strings are arbitrary byte
				// sequences without NUL bytes, whereas noxi only allows valid
				// Unicode. See also b/189.
				(
					Value::Path(p),
					CoercionKind {
						import_paths: true, ..
					},
				) => {
					let imported = generators::request_path_import(co, *p).await;
					// When we import a path from the evaluator, we must attach
					// its original path as its context.
					out_context = out_context.append(NixContextElement::Plain(
						imported.to_string_lossy().to_string(),
					));
					out.push_str(imported.as_os_str().as_encoded_bytes());
				}
				(
					Value::Path(p),
					CoercionKind {
						import_paths: false,
						..
					},
				) => {
					out.push_str(p.as_os_str().as_encoded_bytes());
				}

				// Attribute sets can be converted to strings if they either have an
				// `__toString` attribute which holds a function that receives the
				// set itself or an `outPath` attribute which should be a string.
				// `__toString` is preferred.
				(Value::Attrs(attrs), kind) => {
					if let Some(to_string) = attrs.select("__toString") {
						let callable = to_string.clone().force(co, span).await?;

						// Leave the attribute set on the stack as an argument
						// to the function call.
						generators::request_stack_push(co, Value::Attrs(attrs.clone())).await;

						// Call the callable ...
						let result = generators::request_call(co, callable).await;

						// Recurse on the result, as attribute set coercion
						// actually works recursively, e.g. you can even return
						// /another/ set with a __toString attr.
						worklist.push(Item::Value(result, depth + 1));
					} else if let Some(out_path) = attrs.select("outPath") {
						worklist.push(Item::Value(out_path.clone(), depth + 1));
					} else {
						return Err(ErrorKind::NotCoercibleToString {
							from: "set",
							kind,
							value: Some(Box::new(Value::Attrs(attrs.clone()))),
						});
					}
				}

				// strong coercions
				(Value::Null, CoercionKind { strong: true, .. })
				| (Value::Bool(false), CoercionKind { strong: true, .. }) => {
					// empty string
				}
				(Value::Bool(true), CoercionKind { strong: true, .. }) => {
					out.push_str("1");
				}
				(Value::Integer(i), CoercionKind { strong: true, .. }) => {
					write!(&mut out, "{i}").unwrap();
				}
				(Value::Float(f), CoercionKind { strong: true, .. }) => {
					// contrary to normal Display, coercing a float to a string will
					// result in unconditional 6 decimal places
					write!(&mut out, "{f:.6}").unwrap();
				}

				// Lists are coerced by coercing their elements and interspersing spaces
				(Value::List(list), CoercionKind { strong: true, .. }) => {
					let len = list.len();
					for (i, value) in list.into_iter().enumerate().rev() {
						if i < len - 1 {
							worklist.push(Item::WithSeparator(value, depth + 1))
						} else {
							worklist.push(Item::Value(value, depth + 1))
						}
					}
				}

				(Value::Thunk(_), _) => panic!("noxi bug: force returned unforced thunk"),

				val @ (Value::Closure(_), _)
				| val @ (Value::Builtin(_), _)
				| val @ (Value::Null, _)
				| val @ (Value::Bool(_), _)
				| val @ (Value::Integer(_), _)
				| val @ (Value::Float(_), _)
				| val @ (Value::List(_), _) => {
					return Err(ErrorKind::NotCoercibleToString {
						from: val.0.type_of(),
						kind,
						value: Some(Box::new(val.0.clone())),
					});
				}

				(c @ Value::Catchable(_), _) => return Ok(c),

				(Value::AttrNotFound, _)
				| (Value::Blueprint(_), _)
				| (Value::DeferredUpvalue(_), _)
				| (Value::UnresolvedPath(_), _)
				| (Value::FinaliseRequest(_), _) => {
					panic!("noxi bug: .coerce_to_string() called on internal value")
				}
			}
		}
		Ok(Value::String(NixString::from_bytes_with_context(
			out_context,
			out.as_ref(),
		)))
	}

	pub(crate) async fn nix_eq_owned_genco(
		self,
		other: Value,
		co: GenCo,
		ptr_eq: PointerEquality,
		span: Span,
	) -> Result<Value, ErrorKind> {
		self.nix_eq(other, &co, ptr_eq, span).await
	}

	/// Compare two Nix values for equality, forcing nested parts of the structure
	/// as needed.
	///
	/// This comparison needs to be invoked for nested values (e.g. in lists and
	/// attribute sets) as well, which is done by suspending and asking the VM to
	/// perform the nested comparison.
	///
	/// The `top_level` parameter controls whether this invocation is the top-level
	/// comparison, or a nested value comparison.
	pub(crate) async fn nix_eq(
		self,
		other: Value,
		co: &GenCo,
		ptr_eq: PointerEquality,
		span: Span,
	) -> Result<Value, ErrorKind> {
		if let Some(equal) = crate::vm::native::equal(&self, &other, ptr_eq) {
			return Ok(Value::Bool(equal));
		}
		// this is a stack of ((v1,v2),peq) triples to be compared;
		// after each triple is popped off of the stack, v1 is
		// compared to v2 using peq-mode PointerEquality
		let budget = generators::request_recursion_budget(co).await;
		let mut vals = vec![((self, other), ptr_eq, false, 0usize)];

		loop {
			let ((a, b), ptr_eq, same_cell, depth) = if let Some(abp) = vals.pop() {
				abp
			} else {
				// stack is empty, so comparison has succeeded
				return Ok(Value::Bool(true));
			};
			if depth >= budget {
				return Err(ErrorKind::At {
					message: "stack overflow; max-call-depth exceeded".into(),
					span,
				});
			}
			// CppNix compares the identity of Value cells, not the identity
			// of a closure or container returned by two different thunks.
			let same_cell = same_cell
				|| (ptr_eq >= PointerEquality::AllowNested
					&& matches!((&a, &b), (Value::Thunk(a), Value::Thunk(b)) if a.ptr_eq(b)));
			let direct_values = !matches!(&a, Value::Thunk(_)) && !matches!(&b, Value::Thunk(_));
			let a = match a {
				Value::Thunk(thunk) => Thunk::force_(thunk, co, span).await?,

				_ => a,
			};

			let b = b.force(co, span).await?;

			debug_assert!(!matches!(a, Value::Thunk(_)));
			debug_assert!(!matches!(b, Value::Thunk(_)));
			if a.is_catchable() {
				return Ok(a);
			}
			if b.is_catchable() {
				return Ok(b);
			}
			// Even a shared cell must be forced before the identity shortcut.
			if same_cell {
				continue;
			}

			let result = match (a, b) {
				// Trivial comparisons
				(c @ Value::Catchable(_), _) => return Ok(c),
				(_, c @ Value::Catchable(_)) => return Ok(c),
				(Value::Null, Value::Null) => true,
				(Value::Bool(b1), Value::Bool(b2)) => b1 == b2,
				(Value::String(s1), Value::String(s2)) => s1 == s2,
				(Value::Path(p1), Value::Path(p2)) => p1 == p2,

				// Numerical comparisons (they work between float & int)
				(Value::Integer(i1), Value::Integer(i2)) => i1 == i2,
				(Value::Integer(i), Value::Float(f)) => i as f64 == f,
				(Value::Float(f1), Value::Float(f2)) => f1 == f2,
				(Value::Float(f), Value::Integer(i)) => i as f64 == f,

				// List comparisons
				(Value::List(l1), Value::List(l2)) => {
					let shared_entries = l1.ptr_eq(&l2);
					if ptr_eq >= PointerEquality::AllowNested && direct_values && shared_entries {
						continue;
					}

					if l1.len() != l2.len() {
						return Ok(Value::Bool(false));
					}

					vals.extend(l1.into_iter().rev().zip(l2.into_iter().rev()).map(|pair| {
						(
							pair,
							std::cmp::max(ptr_eq, PointerEquality::AllowNested),
							shared_entries,
							depth + 1,
						)
					}));
					continue;
				}

				(_, Value::List(_)) | (Value::List(_), _) => return Ok(Value::Bool(false)),

				// Attribute set comparisons
				(Value::Attrs(a1), Value::Attrs(a2)) => {
					let shared_entries = a1.ptr_eq(&a2);
					if ptr_eq >= PointerEquality::AllowNested && direct_values && shared_entries {
						continue;
					}

					// Special-case for derivation comparisons: If both attribute sets
					// have `type = derivation`, compare them by `outPath`.
					#[allow(clippy::single_match)] // might need more match arms later
					match (a1.select("type"), a2.select("type")) {
						(Some(v1), Some(v2)) => {
							let s1 = v1.clone().force(co, span).await?;
							if s1.is_catchable() {
								return Ok(s1);
							}
							let s2 = v2.clone().force(co, span).await?;
							if s2.is_catchable() {
								return Ok(s2);
							}
							let s1 = s1.to_str();
							let s2 = s2.to_str();

							if let (Ok(s1), Ok(s2)) = (s1, s2)
								&& s1 == "derivation"
								&& s2 == "derivation"
							{
								// TODO(tazjin): are the outPaths really required,
								// or should it fall through?
								let out1 = a1
									.select_required("outPath")
									.context("comparing derivations")?
									.clone();

								let out2 = a2
									.select_required("outPath")
									.context("comparing derivations")?
									.clone();

								let out1 = out1.clone().force(co, span).await?;
								let out2 = out2.clone().force(co, span).await?;

								if out1.is_catchable() {
									return Ok(out1);
								}

								if out2.is_catchable() {
									return Ok(out2);
								}

								let result =
									out1.to_contextful_str()? == out2.to_contextful_str()?;
								if !result {
									return Ok(Value::Bool(false));
								} else {
									continue;
								}
							}
						}
						_ => {}
					};

					if a1.len() != a2.len() {
						return Ok(Value::Bool(false));
					}

					// note that it is important to be careful here with the
					// order we push the keys and values in order to properly
					// compare attrsets containing `throw` elements.
					let iter1 = a1.into_iter_sorted().rev();
					let iter2 = a2.into_iter_sorted().rev();
					for ((k1, v1), (k2, v2)) in iter1.zip(iter2) {
						vals.push((
							(v1, v2),
							std::cmp::max(ptr_eq, PointerEquality::AllowNested),
							shared_entries,
							depth + 1,
						));
						vals.push((
							(k1.into(), k2.into()),
							std::cmp::max(ptr_eq, PointerEquality::AllowNested),
							false,
							depth + 1,
						));
					}
					continue;
				}

				(Value::Attrs(_), _) | (_, Value::Attrs(_)) => return Ok(Value::Bool(false)),

				(Value::Closure(c1), Value::Closure(c2))
					if ptr_eq >= PointerEquality::AllowNested
						&& direct_values
						&& Rc::ptr_eq(&c1, &c2) =>
				{
					continue;
				}

				// Everything else is either incomparable (e.g. internal types) or
				// false.
				_ => return Ok(Value::Bool(false)),
			};
			if !result {
				return Ok(Value::Bool(false));
			}
		}
	}

	pub fn type_of(&self) -> &'static str {
		match self {
			Value::Null => "null",
			Value::Bool(_) => "bool",
			Value::Integer(_) => "int",
			Value::Float(_) => "float",
			Value::String(_) => "string",
			Value::Path(_) => "path",
			Value::Attrs(_) => "set",
			Value::List(_) => "list",
			Value::Closure(_) | Value::Builtin(_) => "lambda",

			// Internal types. Note: These are only elaborated here
			// because it makes debugging easier. If a user ever sees
			// any of these strings, it's a bug.
			Value::Thunk(_) => "internal[thunk]",
			Value::AttrNotFound => "internal[attr_not_found]",
			Value::Blueprint(_) => "internal[blueprint]",
			Value::DeferredUpvalue(_) => "internal[deferred_upvalue]",
			Value::UnresolvedPath(_) => "internal[unresolved_path]",
			Value::FinaliseRequest(_) => "internal[finaliser_sentinel]",
			Value::Catchable(_) => "internal[catchable]",
		}
	}

	gen_cast!(as_bool, bool, "bool", Value::Bool(b), *b);
	gen_cast!(as_int, i64, "int", Value::Integer(x), *x);
	gen_cast!(as_float, f64, "float", Value::Float(x), *x);

	/// Cast the current value into a **context-less** string.
	/// If you wanted to cast it into a potentially contextful string,
	/// you have to explicitly use `to_contextful_str`.
	/// Contextful strings are special, they should not be obtained
	/// everytime you want a string.
	pub fn to_str(&self) -> Result<NixString, ErrorKind> {
		match self {
			Value::String(s) if !s.has_context() => Ok((*s).clone()),
			Value::Thunk(thunk) => Self::to_str(&thunk.value()),
			other => Err(type_error("contextless strings", other)),
		}
	}

	gen_cast!(
		to_contextful_str,
		NixString,
		"contextful string",
		Value::String(s),
		(*s).clone()
	);
	gen_cast!(to_path, Box<PathBuf>, "path", Value::Path(p), p.clone());
	gen_cast!(to_attrs, NixAttrs, "set", Value::Attrs(a), a.clone());
	gen_cast!(to_list, NixList, "list", Value::List(l), l.clone());
	gen_cast!(
		as_closure,
		Rc<Closure>,
		"lambda",
		Value::Closure(c),
		c.clone()
	);

	gen_cast_mut!(as_list_mut, NixList, "list", List);

	gen_is!(is_path, Value::Path(_));
	gen_is!(is_number, Value::Integer(_) | Value::Float(_));
	gen_is!(is_bool, Value::Bool(_));
	gen_is!(is_attrs, Value::Attrs(_));
	gen_is!(is_catchable, Value::Catchable(_));

	/// Returns `true` if the value is a [`Thunk`].
	///
	/// [`Thunk`]: Value::Thunk
	pub fn is_thunk(&self) -> bool {
		matches!(self, Self::Thunk(..))
	}

	/// Compare `self` against other using (fallible) Nix ordering semantics.
	///
	/// The function is intended to be used from within other generator
	/// functions or `gen!` blocks.
	pub async fn nix_cmp_ordering(
		self,
		other: Self,
		co: GenCo,
		span: Span,
	) -> Result<Result<Ordering, CatchableErrorKind>, ErrorKind> {
		Self::nix_cmp_ordering_(self, other, &co, span).await
	}

	/// [`Value::nix_cmp_ordering`] for callers that compare several times.
	pub async fn nix_cmp_ordering_ref(
		self,
		other: Self,
		co: &GenCo,
		span: Span,
	) -> Result<Result<Ordering, CatchableErrorKind>, ErrorKind> {
		Self::nix_cmp_ordering_(self, other, co, span).await
	}

	async fn nix_cmp_ordering_(
		myself: Self,
		other: Self,
		co: &GenCo,
		span: Span,
	) -> Result<Result<Ordering, CatchableErrorKind>, ErrorKind> {
		if let Some(ordering) = crate::vm::native::compare(&myself, &other) {
			return Ok(Ok(ordering));
		}
		// this is a stack of ((v1,v2),peq) triples to be compared;
		// after each triple is popped off of the stack, v1 is
		// compared to v2 using peq-mode PointerEquality
		let mut vals = vec![((myself, other), PointerEquality::ForbidAll)];
		let mut in_list = false;

		loop {
			let ((mut a, mut b), ptr_eq) = if let Some(abp) = vals.pop() {
				abp
			} else {
				// stack is empty, so they are equal
				return Ok(Ok(Ordering::Equal));
			};
			if ptr_eq == PointerEquality::AllowAll {
				if a.clone()
					.nix_eq(b.clone(), co, PointerEquality::AllowAll, span)
					.await?
					.as_bool()?
				{
					continue;
				}
				a = a.force(co, span).await?;
				b = b.force(co, span).await?;
			}
			let result = match (a, b) {
				(Value::Catchable(c), _) => return Ok(Err(*c)),
				(_, Value::Catchable(c)) => return Ok(Err(*c)),
				// same types
				(Value::Integer(i1), Value::Integer(i2)) => i1.cmp(&i2),
				(Value::Float(f1), Value::Float(f2)) => f1.total_cmp(&f2),
				(Value::String(s1), Value::String(s2)) => s1.cmp(&s2),
				(Value::Path(p1), Value::Path(p2)) => p1
					.as_os_str()
					.as_encoded_bytes()
					.cmp(p2.as_os_str().as_encoded_bytes()),
				(Value::List(l1), Value::List(l2)) => {
					in_list = true;
					let max = l1.len().max(l2.len());
					for j in 0..max {
						let i = max - 1 - j;
						if i >= l2.len() {
							vals.push(((1.into(), 0.into()), PointerEquality::ForbidAll));
						} else if i >= l1.len() {
							vals.push(((0.into(), 1.into()), PointerEquality::ForbidAll));
						} else {
							vals.push(((l1[i].clone(), l2[i].clone()), PointerEquality::AllowAll));
						}
					}
					continue;
				}

				// different types
				(Value::Integer(i1), Value::Float(f2)) => (i1 as f64).total_cmp(&f2),
				(Value::Float(f1), Value::Integer(i2)) => f1.total_cmp(&(i2 as f64)),

				// unsupported types
				(lhs, rhs) => {
					let error = ErrorKind::Incomparable {
						lhs: lhs.type_of(),
						rhs: rhs.type_of(),
						values: Box::new((lhs, rhs)),
					};
					return if in_list {
						Err(error).trace(None, "while comparing two list elements")
					} else {
						Err(error)
					};
				}
			};
			if result != Ordering::Equal {
				return Ok(Ok(result));
			}
		}
	}

	// TODO(amjoseph): de-asyncify this (when called directly by the VM)
	pub async fn force(self, co: &GenCo, span: Span) -> Result<Value, ErrorKind> {
		if let Value::Thunk(thunk) = self {
			// TODO(amjoseph): use #[tailcall::mutual]
			return Thunk::force_(thunk, co, span).await;
		}
		Ok(self)
	}

	// need two flavors, because async
	pub async fn force_owned_genco(self, co: GenCo, span: Span) -> Result<Value, ErrorKind> {
		if let Value::Thunk(thunk) = self {
			// TODO(amjoseph): use #[tailcall::mutual]
			return Thunk::force_(thunk, &co, span).await;
		}
		Ok(self)
	}

	/// Explain a value in a human-readable way, e.g. by presenting
	/// the docstrings of functions if present.
	pub fn explain(&self) -> String {
		match self {
			Value::Null => "the 'null' value".into(),
			Value::Bool(b) => format!("the boolean value '{b}'"),
			Value::Integer(i) => format!("the integer '{i}'"),
			Value::Float(f) => format!("the float '{f}'"),
			Value::String(s) if s.has_context() => format!("the contextful string '{s}'"),
			Value::String(s) => format!("the contextless string '{s}'"),
			Value::Path(p) => format!("the path '{}'", p.to_string_lossy()),
			Value::Attrs(attrs) => format!("a {}-item attribute set", attrs.len()),
			Value::List(list) => format!("a {}-item list", list.len()),

			Value::Closure(f) => {
				if let Some(name) = &f.lambda.name {
					format!("the user-defined Nix function '{name}'")
				} else {
					"a user-defined Nix function".to_string()
				}
			}

			Value::Builtin(b) => {
				let mut out = format!("the builtin function '{}'", b.name());
				if let Some(docs) = b.documentation() {
					out.push_str("\n\n");
					out.push_str(docs);
				}
				out
			}

			// TODO: handle suspended thunks with a different explanation instead of panicking
			Value::Thunk(t) => t.value().explain(),

			Value::Catchable(_) => "a catchable failure".into(),

			Value::AttrNotFound
			| Value::Blueprint(_)
			| Value::DeferredUpvalue(_)
			| Value::UnresolvedPath(_)
			| Value::FinaliseRequest(_) => "an internal noxi evaluator value".into(),
		}
	}

	/// Constructs a thunk that will be evaluated lazily at runtime. This lets
	/// users of noxi implement their own lazy builtins and so on.
	pub fn suspended_native_thunk(native: Box<dyn Fn() -> Result<Value, ErrorKind>>) -> Self {
		Value::Thunk(Thunk::new_suspended_native(native))
	}
}

trait TotalDisplay {
	fn total_fmt(&self, f: &mut std::fmt::Formatter<'_>, set: &mut ThunkSet) -> std::fmt::Result;
}

impl Display for Value {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.total_fmt(f, &mut Default::default())
	}
}

/// Emulates the C++-Nix style formatting of floats, which diverges
/// significantly from Rust's native float formatting.
pub(crate) fn total_fmt_float<F: std::fmt::Write>(num: f64, mut f: F) -> std::fmt::Result {
	// libstdc++ preserves signs for zero and NaN. The lexical formatter
	// canonicalizes both, so handle these before formatting finite values.
	if num.is_nan() {
		return f.write_str(if num.is_sign_negative() {
			"-nan"
		} else {
			"nan"
		});
	}
	if num == 0.0 && num.is_sign_negative() {
		return f.write_str("-0");
	}
	let mut buf = [b'0'; lexical_core::BUFFER_SIZE];
	let written = lexical_core::write_with_options::<f64, { CXX_LITERAL }>(
		num,
		&mut buf,
		&WRITE_FLOAT_OPTIONS,
	);
	let text = std::str::from_utf8(written).expect("float formatting is ASCII");
	let (mantissa, exponent) = text
		.split_once('e')
		.map_or((text, None), |(m, e)| (m, Some(e)));
	let mantissa = if mantissa.contains('.') {
		mantissa.trim_end_matches('0').trim_end_matches('.')
	} else {
		mantissa
	};
	f.write_str(mantissa)?;
	if let Some(exponent) = exponent {
		// `defaultfloat` prints an explicit sign and at least two exponent
		// digits, for negative as well as positive exponents.
		let exponent: i32 = exponent.parse().expect("formatted exponent is an integer");
		write!(f, "e{exponent:+03}")?;
	}
	Ok(())
}

impl TotalDisplay for Value {
	fn total_fmt(&self, f: &mut std::fmt::Formatter<'_>, set: &mut ThunkSet) -> std::fmt::Result {
		match self {
			Value::Null => f.write_str("null"),
			Value::Bool(true) => f.write_str("true"),
			Value::Bool(false) => f.write_str("false"),
			Value::Integer(num) => write!(f, "{num}"),
			Value::String(s) => s.fmt(f),
			Value::Path(p) => p.display().fmt(f),
			Value::Attrs(attrs) => attrs.total_fmt(f, set),
			Value::List(list) => list.total_fmt(f, set),
			// TODO: fancy REPL display with position
			Value::Closure(_) => f.write_str("<LAMBDA>"),
			Value::Builtin(builtin) => builtin.fmt(f),

			// Nix prints floats with a maximum precision of 5 digits
			// only. Except when it decides to use scientific notation
			// (with a + after the `e`, and zero-padded to 0 digits)
			Value::Float(num) => total_fmt_float(*num, f),

			// internal types
			Value::AttrNotFound => f.write_str("internal[not found]"),
			Value::Blueprint(_) => f.write_str("internal[blueprint]"),
			Value::DeferredUpvalue(_) => f.write_str("internal[deferred_upvalue]"),
			Value::UnresolvedPath(_) => f.write_str("internal[unresolved_path]"),
			Value::FinaliseRequest(_) => f.write_str("internal[finaliser_sentinel]"),

			// Delegate thunk display to the type, as it must handle
			// the case of already evaluated or cyclic thunks.
			Value::Thunk(t) => t.total_fmt(f, set),
			Value::Catchable(_) => panic!("total_fmt() called on a CatchableErrorKind"),
		}
	}
}

impl From<bool> for Value {
	fn from(b: bool) -> Self {
		Value::Bool(b)
	}
}

impl From<i64> for Value {
	fn from(i: i64) -> Self {
		Self::Integer(i)
	}
}

impl From<f64> for Value {
	fn from(i: f64) -> Self {
		Self::Float(i)
	}
}

impl From<PathBuf> for Value {
	fn from(path: PathBuf) -> Self {
		Self::Path(Box::new(path))
	}
}

fn type_error(expected: &'static str, actual: &Value) -> ErrorKind {
	ErrorKind::TypeError {
		expected,
		actual: actual.type_of(),
		value: Some(Box::new(actual.clone())),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::mem::size_of;

	#[test]
	fn size() {
		assert_eq!(size_of::<Value>(), 16);
	}

	mod floats {
		use crate::value::total_fmt_float;

		#[test]
		fn format_float() {
			let ff = [
				(0f64, "0"),
				(-0.0, "-0"),
				(f64::NAN, "nan"),
				(-f64::NAN, "-nan"),
				(1.5 / i64::MAX as f64, "1.6263e-19"),
				(1e-7, "1e-07"),
				(1e-5, "1e-05"),
				(1.0f64, "1"),
				(-0.01, "-0.01"),
				(5e+22, "5e+22"),
				(1e6, "1e+06"),
				(-2E-2, "-0.02"),
				(6.626e-34, "6.626e-34"),
				(9_224_617.445_991_227, "9.22462e+06"),
			];
			for (n, expected) in ff.iter() {
				let mut buf = String::new();
				let res = total_fmt_float(*n, &mut buf);
				assert!(res.is_ok());
				assert_eq!(
					expected, &buf,
					"{} should be formatted as {}, but got {}",
					n, expected, buf
				);
			}
		}
	}
}
