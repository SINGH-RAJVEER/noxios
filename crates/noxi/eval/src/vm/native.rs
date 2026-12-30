//! Operations on evaluated operands that do not need to suspend.
//!
//! Unsupported operands and failures use the generator path, retaining its
//! forcing order and error frames.

use std::cmp::Ordering;
use std::rc::Rc;

use bstr::ByteSlice;

use crate::value::{PointerEquality, canon_path};
use crate::{CoercionKind, Value, arithmetic_op};

pub(crate) fn equal(a: &Value, b: &Value, ptr_eq: PointerEquality) -> Option<bool> {
	Some(match (a, b) {
		(Value::Thunk(_) | Value::List(_) | Value::Attrs(_) | Value::Catchable(_), _)
		| (_, Value::Thunk(_) | Value::List(_) | Value::Attrs(_) | Value::Catchable(_)) => return None,
		(Value::Null, Value::Null) => true,
		(Value::Bool(a), Value::Bool(b)) => a == b,
		(Value::Integer(a), Value::Integer(b)) => a == b,
		(Value::Integer(a), Value::Float(b)) => *a as f64 == *b,
		(Value::Float(a), Value::Integer(b)) => *a == *b as f64,
		(Value::Float(a), Value::Float(b)) => a == b,
		(Value::String(a), Value::String(b)) => a == b,
		(Value::Path(a), Value::Path(b)) => a == b,
		(Value::Closure(a), Value::Closure(b)) => {
			ptr_eq >= PointerEquality::AllowNested && Rc::ptr_eq(a, b)
		}
		_ => false,
	})
}

/// The most levels compared on the native stack.
const EQUALITY_DEPTH: usize = 64;

/// Compare lists, sets and evaluated thunks as `Value::nix_eq` does, unless a
/// thunk must be forced or an error raised first. That is left to `nix_eq`,
/// which starts over: nothing was forced here. `budget` is the recursion
/// budget, beyond which it fails.
pub(crate) fn equal_evaluated(
	a: &Value,
	b: &Value,
	ptr_eq: PointerEquality,
	budget: usize,
) -> Option<bool> {
	let mut reads = 0;
	let equal = equal_nested(a, b, ptr_eq, false, budget.min(EQUALITY_DEPTH), &mut reads)?;
	// Without an answer, `nix_eq` reads and counts the thunks again.
	#[cfg(feature = "eval-diagnostics")]
	for _ in 0..reads {
		crate::perf_counters::thunk_force(false);
	}
	Some(equal)
}

fn equal_nested(
	a: &Value,
	b: &Value,
	ptr_eq: PointerEquality,
	same_cell: bool,
	levels: usize,
	reads: &mut usize,
) -> Option<bool> {
	let levels = levels.checked_sub(1)?;
	// CppNix compares the identity of value cells, not that of a closure or
	// container returned by two different thunks.
	let same_cell = same_cell
		|| (ptr_eq >= PointerEquality::AllowNested
			&& matches!((a, b), (Value::Thunk(a), Value::Thunk(b)) if a.ptr_eq(b)));
	let direct = !a.is_thunk() && !b.is_thunk();
	let (a_ref, b_ref);
	let a = match a {
		Value::Thunk(thunk) if thunk.is_forced() => {
			*reads += 1;
			a_ref = thunk.value();
			&*a_ref
		}
		a => a,
	};
	let b = match b {
		Value::Thunk(thunk) if thunk.is_forced() => {
			*reads += 1;
			b_ref = thunk.value();
			&*b_ref
		}
		b => b,
	};
	if matches!(a, Value::Thunk(_) | Value::Catchable(_))
		|| matches!(b, Value::Thunk(_) | Value::Catchable(_))
	{
		return None;
	}
	if same_cell {
		return Some(true);
	}
	let nested = ptr_eq.max(PointerEquality::AllowNested);
	match (a, b) {
		(Value::List(a), Value::List(b)) => {
			let shared = a.ptr_eq(b);
			if ptr_eq >= PointerEquality::AllowNested && direct && shared {
				return Some(true);
			}
			if a.len() != b.len() {
				return Some(false);
			}
			for (a, b) in a.iter().zip(b) {
				if !equal_nested(a, b, nested, shared, levels, reads)? {
					return Some(false);
				}
			}
			Some(true)
		}
		(Value::Attrs(a), Value::Attrs(b)) => {
			let shared = a.ptr_eq(b);
			if ptr_eq >= PointerEquality::AllowNested && direct && shared {
				return Some(true);
			}
			// Derivations are compared by `outPath`.
			if let (Some(a_type), Some(b_type)) = (a.select("type"), b.select("type"))
				&& is_derivation_type(a_type, reads)? & is_derivation_type(b_type, reads)?
			{
				return match (
					evaluated(a.select("outPath")?, reads)?,
					evaluated(b.select("outPath")?, reads)?,
				) {
					(Value::String(a), Value::String(b)) => Some(a == b),
					_ => None,
				};
			}
			if a.len() != b.len() {
				return Some(false);
			}
			for ((a_name, a), (b_name, b)) in a.iter_sorted().zip(b.iter_sorted()) {
				if levels == 0 {
					return None;
				}
				if a_name != b_name || !equal_nested(a, b, nested, shared, levels, reads)? {
					return Some(false);
				}
			}
			Some(true)
		}
		(Value::List(_) | Value::Attrs(_), _) | (_, Value::List(_) | Value::Attrs(_)) => {
			Some(false)
		}
		(Value::Closure(_), Value::Closure(_)) if !direct => Some(false),
		_ => equal(a, b, ptr_eq),
	}
}

/// The value of an evaluated thunk or value that is not an error.
fn evaluated(value: &Value, reads: &mut usize) -> Option<Value> {
	let value = match value {
		Value::Thunk(thunk) if thunk.is_forced() => {
			*reads += 1;
			thunk.value().clone()
		}
		value => value.clone(),
	};
	(!matches!(value, Value::Thunk(_) | Value::Catchable(_))).then_some(value)
}

fn is_derivation_type(value: &Value, reads: &mut usize) -> Option<bool> {
	Some(
		evaluated(value, reads)?
			.to_str()
			.is_ok_and(|value| value == "derivation"),
	)
}

pub(crate) fn compare(a: &Value, b: &Value) -> Option<Ordering> {
	Some(match (a, b) {
		(Value::Integer(a), Value::Integer(b)) => a.cmp(b),
		(Value::Float(a), Value::Float(b)) => a.total_cmp(b),
		(Value::Integer(a), Value::Float(b)) => (*a as f64).total_cmp(b),
		(Value::Float(a), Value::Integer(b)) => a.total_cmp(&(*b as f64)),
		(Value::String(a), Value::String(b)) => a.cmp(b),
		(Value::Path(a), Value::Path(b)) => a
			.as_os_str()
			.as_encoded_bytes()
			.cmp(b.as_os_str().as_encoded_bytes()),
		_ => return None,
	})
}

pub(super) fn add(a: &Value, b: &Value) -> Option<Value> {
	match (a, b) {
		(Value::String(a), Value::String(b)) => Some(Value::String(a.concat(b))),
		(Value::Path(a), Value::String(b)) => {
			let suffix = b.to_os_str().ok()?;
			let mut path = a.as_os_str().to_os_string();
			path.push(suffix);
			Some(canon_path(path.into()).into())
		}
		(Value::Integer(_) | Value::Float(_), _) => arithmetic_op!(a, b, +).ok(),
		_ => None,
	}
}

pub(crate) fn coerce(value: &Value, kind: CoercionKind) -> Option<Value> {
	Some(match (value, kind) {
		(Value::String(s), _) => Value::String(s.clone()),
		(
			Value::Path(path),
			CoercionKind {
				import_paths: false,
				..
			},
		) => Value::from(path.as_os_str().as_encoded_bytes()),
		(Value::Null | Value::Bool(false), CoercionKind { strong: true, .. }) => Value::from(""),
		(Value::Bool(true), CoercionKind { strong: true, .. }) => Value::from("1"),
		(Value::Integer(i), CoercionKind { strong: true, .. }) => Value::from(i.to_string()),
		(Value::Float(f), CoercionKind { strong: true, .. }) => Value::from(format!("{f:.6}")),
		_ => return None,
	})
}
