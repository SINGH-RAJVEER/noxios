//! This module implements Nix lists.
use std::ops::Index;
use std::rc::Rc;

use serde::Deserialize;

use super::TotalDisplay;
use super::Value;
use super::thunk::ThunkSet;

#[repr(transparent)]
#[derive(Clone, Debug, Deserialize)]
pub struct NixList(Rc<Vec<Value>>);

impl TotalDisplay for NixList {
	fn total_fmt(&self, f: &mut std::fmt::Formatter<'_>, set: &mut ThunkSet) -> std::fmt::Result {
		f.write_str("[ ")?;

		for v in self {
			v.total_fmt(f, set)?;
			f.write_str(" ")?;
		}

		f.write_str("]")
	}
}

impl From<Vec<Value>> for NixList {
	fn from(vs: Vec<Value>) -> Self {
		Self(Rc::new(vs))
	}
}

impl NixList {
	pub fn len(&self) -> usize {
		self.0.len()
	}

	pub fn get(&self, i: usize) -> Option<&Value> {
		self.0.get(i)
	}

	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	pub fn construct(count: usize, stack_slice: Vec<Value>) -> Self {
		debug_assert!(
			count == stack_slice.len(),
			"NixList::construct called with count == {}, but slice.len() == {}",
			count,
			stack_slice.len(),
		);

		NixList(Rc::new(stack_slice))
	}

	pub fn iter(&self) -> std::slice::Iter<'_, Value> {
		self.0.iter()
	}

	pub fn ptr_eq(&self, other: &Self) -> bool {
		Rc::ptr_eq(&self.0, &other.0)
	}

	#[cfg(feature = "eval-cycle-collection")]
	pub(super) fn is_uniquely_owned(&self) -> bool {
		Rc::strong_count(&self.0) == 1
	}

	#[cfg(feature = "eval-diagnostics")]
	pub(super) fn shared_storage(&self) -> &Rc<Vec<Value>> {
		&self.0
	}

	/// The elements of this list followed by those of `other`, as a new list.
	pub(crate) fn concat(self, other: Self) -> Self {
		let mut elements = match Rc::try_unwrap(self.0) {
			Ok(mut elements) => {
				elements.reserve(other.len());
				elements
			}
			Err(shared) => {
				let mut elements = Vec::with_capacity(shared.len() + other.len());
				elements.extend_from_slice(&shared);
				elements
			}
		};
		match Rc::try_unwrap(other.0) {
			Ok(mut others) => elements.append(&mut others),
			Err(shared) => elements.extend_from_slice(&shared),
		}
		elements.into()
	}

	pub fn into_inner(self) -> Vec<Value> {
		Rc::try_unwrap(self.0).unwrap_or_else(|rc| (*rc).clone())
	}
}

impl IntoIterator for NixList {
	type Item = Value;
	type IntoIter = std::vec::IntoIter<Value>;

	fn into_iter(self) -> Self::IntoIter {
		self.into_inner().into_iter()
	}
}

impl<'a> IntoIterator for &'a NixList {
	type Item = &'a Value;
	type IntoIter = std::slice::Iter<'a, Value>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.iter()
	}
}

impl Index<usize> for NixList {
	type Output = Value;

	fn index(&self, index: usize) -> &Self::Output {
		&self.0[index]
	}
}
