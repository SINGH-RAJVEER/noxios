//! This module implements Nix attribute sets. They have flexible
//! backing implementations, as they are used in very versatile
//! use-cases that are all exposed the same way in the language
//! surface.
//!
//! Due to this, construction and management of attribute sets has
//! some peculiarities that are encapsulated within this module.
use std::borrow::Borrow;
use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
use std::hash::BuildHasher as _;
use std::iter::FromIterator;
use std::mem::ManuallyDrop;
use std::ops::Range;
use std::rc::Rc;
use std::sync::LazyLock;

use bstr::{BStr, ByteSlice};
use codemap::{CodeMap, Pos, Span};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde::de::{Deserializer, Error, Visitor};

use super::TotalDisplay;
use super::Value;
use super::string::NixString;
use super::thunk::ThunkSet;
use crate::CatchableErrorKind;
use crate::errors::{AddContext, ErrorKind};

/// Positions and validated key layouts shared by sets from one literal.
pub(crate) type AttrPositions = Rc<LiteralAttrs>;

#[derive(Debug)]
pub(crate) struct LiteralAttrs {
	positions: FxHashMap<NixString, Span>,
	layout: Option<Box<LiteralLayout>>,
}

#[derive(Debug)]
struct LiteralLayout {
	bindings: Box<[(NixString, usize)]>,
	spans: Box<[Span]>,
	index: OnceCell<Rc<hashbrown::HashTable<u32>>>,
	/// The spans in binding order, once a set derived from the literal copies
	/// them, unless one is too long to pack.
	packed: OnceCell<Option<PackedPositions>>,
}

impl LiteralLayout {
	fn packed(&self) -> Option<&PackedPositions> {
		self.packed
			.get_or_init(|| {
				let mut enclosing = *EMPTY_SPAN;
				let entries = self
					.bindings
					.iter()
					.map(|(_, offset)| PackedSpan::pack(Some(self.spans[*offset]), &mut enclosing))
					.collect::<Option<_>>()?;
				Some(PackedPositions { enclosing, entries })
			})
			.as_ref()
	}
}

/// Sets of up to this many bindings are searched for an interned name one
/// pointer after another, which reads no strings and needs no index.
const SCANNED: usize = 16;

fn binding_index<T>(bindings: &[(NixString, T)]) -> Rc<hashbrown::HashTable<u32>> {
	let mut index = hashbrown::HashTable::with_capacity(bindings.len());
	for (offset, (name, _)) in bindings.iter().enumerate() {
		index.insert_unique(name.content_hash(), offset as u32, |offset| {
			bindings[*offset as usize].0.content_hash()
		});
	}
	Rc::new(index)
}

fn sort_bindings(attrs: &mut Vec<(NixString, Value)>) {
	// Stable ordering retains the first key and the last value for duplicates,
	// matching collection into a hash map, including string contexts on keys.
	attrs.sort_by(|(a, _), (b, _)| a.cmp(b));
	attrs.dedup_by(|(a, value), (b, previous)| {
		if a == b {
			std::mem::swap(value, previous);
			true
		} else {
			false
		}
	});
}

type Binding = (NixString, Value);

/// The bindings of an operand of a merge. Those of a set nothing else owns are
/// moved into the result, which saves counting an owner up for the copy and
/// down for the original.
enum Operand {
	Owned(ManuallyDrop<Box<[Binding]>>),
	Shared(Rc<AttrsRep>),
}

impl Operand {
	/// The bindings of a flat, nonempty set, and its other fields.
	fn new(set: NixAttrs) -> (Self, Option<SetPositions>, Option<LookupIndex>) {
		match Rc::try_unwrap(set.into_rep()) {
			Ok(AttrsRep::Map {
				attrs, index, pos, ..
			}) => (
				Self::Owned(ManuallyDrop::new(attrs)),
				pos,
				index.into_inner(),
			),
			Ok(AttrsRep::KV { name, value }) => (Self::pair(name, value), None, None),
			Ok(_) => unreachable!("empty and layered updates are handled separately"),
			Err(rep) => match rep.as_ref() {
				AttrsRep::KV { name, value } => {
					(Self::pair(name.clone(), value.clone()), None, None)
				}
				_ => {
					let (pos, index) = (rep.positions().cloned(), rep.index().cloned());
					(Self::Shared(rep), pos, index)
				}
			},
		}
	}

	fn pair(name: Value, value: Value) -> Self {
		Self::Owned(ManuallyDrop::new(Box::new([
			(name_key().clone(), name),
			(value_key().clone(), value),
		])))
	}

	fn bindings(&self) -> &[Binding] {
		match self {
			Self::Owned(attrs) => attrs,
			Self::Shared(rep) => rep.bindings(),
		}
	}

	/// Append the bindings at `offsets` to `out`.
	///
	/// # Safety
	///
	/// Each binding may be passed to `take` or `skip` only once.
	unsafe fn take(&self, offsets: Range<usize>, out: &mut Vec<Binding>) {
		let bindings = &self.bindings()[offsets];
		if let Self::Shared(_) = self {
			out.extend_from_slice(bindings);
			return;
		}
		out.reserve(bindings.len());
		// SAFETY: there is room for the bindings. The caller uses each only
		// once and `free` does not drop them, so `out` is their only owner.
		unsafe {
			out.as_mut_ptr()
				.add(out.len())
				.copy_from_nonoverlapping(bindings.as_ptr(), bindings.len());
			out.set_len(out.len() + bindings.len());
		}
	}

	/// Release a binding that does not reach the result.
	///
	/// # Safety
	///
	/// As for [`Self::take`].
	unsafe fn skip(&mut self, offset: usize) {
		if let Self::Owned(attrs) = self {
			// SAFETY: the caller does not use the binding again.
			unsafe { std::ptr::drop_in_place(&mut attrs[offset]) };
		}
	}

	/// Free the storage once every binding was passed to `take` or `skip`.
	/// Without this call the storage leaks, but no binding is dropped twice.
	fn free(self) {
		if let Self::Owned(attrs) = self {
			let mut attrs = ManuallyDrop::into_inner(attrs).into_vec();
			// SAFETY: zero elements need no initialization.
			unsafe { attrs.set_len(0) };
		}
	}
}

/// The merge of two operands in lexical order, `right` taking precedence.
fn merge_bindings(
	mut left: Operand,
	right: Operand,
	// Called for every run of bindings pushed: whether it came from `right`,
	// and its offsets there.
	mut origin: impl FnMut(bool, Range<usize>),
) -> Vec<Binding> {
	let (lefts, rights) = (left.bindings().len(), right.bindings().len());
	let mut out = Vec::with_capacity(lefts + rights);
	// The bindings already merged. Both offsets only grow, and each step passes
	// the bindings it moves over to `take` or `skip`, so each is used once.
	let (mut l, mut r) = (0, 0);
	// With a few overrides of a large set, or a large set over a few names,
	// not every key of the large one may be compared.
	let search_left = lefts > rights.saturating_mul(8);
	let search_right = rights > lefts.saturating_mul(8);
	while l < lefts && r < rights {
		let (a, b) = (left.bindings(), right.bindings());
		match a[l].0.cmp(&b[r].0) {
			std::cmp::Ordering::Less => {
				let start = l;
				l += 1;
				let below = |(key, _): &Binding| key < &b[r].0;
				if search_left {
					l += a[l..].partition_point(below);
				} else {
					while a.get(l).is_some_and(below) {
						l += 1;
					}
				}
				// SAFETY: these bindings were not used before.
				unsafe { left.take(start..l, &mut out) };
				origin(false, start..l);
			}
			std::cmp::Ordering::Greater => {
				let start = r;
				r += 1;
				let below = |(key, _): &Binding| key < &a[l].0;
				if search_right {
					r += b[r..].partition_point(below);
				} else {
					while b.get(r).is_some_and(below) {
						r += 1;
					}
				}
				// SAFETY: as above.
				unsafe { right.take(start..r, &mut out) };
				origin(true, start..r);
			}
			std::cmp::Ordering::Equal => {
				// SAFETY: as above.
				unsafe {
					left.skip(l);
					right.take(r..r + 1, &mut out);
				}
				origin(true, r..r + 1);
				l += 1;
				r += 1;
			}
		}
	}
	if l < lefts {
		// SAFETY: as above.
		unsafe { left.take(l..lefts, &mut out) };
		origin(false, l..lefts);
	}
	if r < rights {
		// SAFETY: as above.
		unsafe { right.take(r..rights, &mut out) };
		origin(true, r..rights);
	}
	left.free();
	right.free();
	out
}

thread_local! {
	// Interned names belong to one thread. These are leaked, as every interned
	// string is, so that iterators can lend them for any lifetime.
	static KV_NAMES: [&'static NixString; 2] =
		["name", "value"].map(|name| &*Box::leak(Box::new(name.into())));
}

/// The first key of a [`AttrsRep::KV`] set.
fn name_key() -> &'static NixString {
	KV_NAMES.with(|names| names[0])
}

/// The second key of a [`AttrsRep::KV`] set.
fn value_key() -> &'static NixString {
	KV_NAMES.with(|names| names[1])
}

#[cfg(test)]
mod tests;

type LookupIndex = Rc<hashbrown::HashTable<u32>>;

/// Where the attributes of a set were defined.
#[derive(Clone, Debug)]
pub(super) enum SetPositions {
	/// By name, for sets from literals and builtins.
	Named(AttrPositions),

	/// By binding offset, for sets without a literal's shared positions, such
	/// as those `//` merged: each binding keeps the position it had in its
	/// operand, without a map built per update.
	Packed(Rc<PackedPositions>),

	/// Like `Packed`, for sets with a position too long to pack.
	Wide(Rc<[Option<Span>]>),
}

/// The position of a binding, or its absence, in 5 bytes rather than 12.
/// Positions mostly cover a name, so their length nearly always fits a byte.
#[derive(Clone, Copy, Debug)]
#[repr(C, packed)]
struct PackedSpan {
	low: Pos,
	/// The length of the span, or `ABSENT`.
	len: u8,
}

/// Codemap can only reconstruct a span from a range containing it. Keep
/// that range with the entries, even across merges from different files.
#[derive(Debug)]
pub(super) struct PackedPositions {
	enclosing: Span,
	entries: Box<[PackedSpan]>,
}

// A valid starting position even for a list whose first entries are absent.
static EMPTY_SPAN: LazyLock<Span> =
	LazyLock::new(|| CodeMap::new().add_file(String::new(), String::new()).span);

impl PackedSpan {
	const ABSENT: u8 = u8::MAX;

	/// Pack a position if its length fits, extending the enclosing range.
	fn pack(span: Option<Span>, enclosing: &mut Span) -> Option<Self> {
		let Some(span) = span else {
			return Some(Self {
				low: enclosing.low(),
				len: Self::ABSENT,
			});
		};
		let len = u8::try_from(span.len())
			.ok()
			.filter(|len| *len != Self::ABSENT)?;
		*enclosing = enclosing.merge(span);
		Some(Self {
			low: span.low(),
			len,
		})
	}

	fn unpack(self, enclosing: Span) -> Option<Span> {
		if self.len == Self::ABSENT {
			return None;
		}
		let start = self.low - enclosing.low();
		Some(enclosing.subspan(start, start + u64::from(self.len)))
	}
}

/// Positions collected in binding order, packed until one is too long.
struct PositionList {
	packed: Vec<PackedSpan>,
	enclosing: Span,
	/// Every position so far, once one could not be packed.
	wide: Option<Vec<Option<Span>>>,
}

thread_local! {
	/// The buffer of a finished list for the next one to fill.
	static SPARE_POSITIONS: Cell<Vec<PackedSpan>> = const { Cell::new(Vec::new()) };
}

impl PositionList {
	fn with_capacity(capacity: usize) -> Self {
		let mut packed = SPARE_POSITIONS.take();
		packed.reserve(capacity);
		Self {
			packed,
			enclosing: *EMPTY_SPAN,
			wide: None,
		}
	}

	fn push(&mut self, span: Option<Span>) {
		if let Some(wide) = &mut self.wide {
			wide.push(span);
			return;
		}
		if let Some(packed) = PackedSpan::pack(span, &mut self.enclosing) {
			self.packed.push(packed);
			return;
		}
		let mut wide = Vec::with_capacity(self.packed.capacity());
		wide.extend(
			std::mem::take(&mut self.packed)
				.into_iter()
				.map(|packed| packed.unpack(self.enclosing)),
		);
		wide.push(span);
		self.wide = Some(wide);
	}

	/// Include the source range even if a later long position widens this list.
	fn extend_packed(&mut self, source: &PackedPositions, offsets: Range<usize>) {
		let spans = &source.entries[offsets];
		if let Some(wide) = &mut self.wide {
			wide.extend(spans.iter().map(|span| span.unpack(source.enclosing)));
		} else {
			self.enclosing = self.enclosing.merge(source.enclosing);
			self.packed.extend_from_slice(spans);
		}
	}

	/// The positions by binding offset, unless every one is absent.
	fn finish(mut self) -> Option<SetPositions> {
		if let Some(wide) = self.wide {
			// Only a present position is too long to pack.
			return Some(SetPositions::Wide(wide.into()));
		}
		let positions = self
			.packed
			.iter()
			.any(|span| span.len != PackedSpan::ABSENT)
			.then(|| {
				SetPositions::Packed(Rc::new(PackedPositions {
					enclosing: self.enclosing,
					entries: self.packed.as_slice().into(),
				}))
			});
		if self.packed.capacity() <= 1 << 12 {
			self.packed.clear();
			SPARE_POSITIONS.set(self.packed);
		}
		positions
	}
}

/// Box `attrs` without keeping much unused capacity. The allocator shrinks a
/// block in place while at least half of it is used, so a merge of sets with
/// many names in common would hold on to the rest of its block.
fn into_exact(mut attrs: Vec<(NixString, Value)>) -> Box<[(NixString, Value)]> {
	if attrs.capacity() - attrs.len() > attrs.capacity() / 8 {
		let mut exact = Vec::with_capacity(attrs.len());
		exact.append(&mut attrs);
		return exact.into_boxed_slice();
	}
	attrs.into_boxed_slice()
}

impl SetPositions {
	/// Append the positions of the bindings at `offsets`. `len` is the number
	/// of bindings in the set, and `name` gives the name of one.
	fn extend_into<'a>(
		&self,
		offsets: Range<usize>,
		len: usize,
		name: impl Fn(usize) -> &'a NixString,
		out: &mut PositionList,
	) {
		match self {
			SetPositions::Packed(pos) => out.extend_packed(pos, offsets),
			SetPositions::Wide(pos) => pos[offsets].iter().for_each(|span| out.push(*span)),
			SetPositions::Named(pos) => {
				if let Some(layout) = pos.layout.as_ref().filter(|l| l.bindings.len() == len) {
					if let Some(packed) = layout.packed() {
						return out.extend_packed(packed, offsets);
					}
					for (_, offset) in &layout.bindings[offsets] {
						out.push(Some(layout.spans[*offset]));
					}
					return;
				}
				for offset in offsets {
					out.push(pos.positions.get(name(offset).as_bstr()).copied());
				}
			}
		}
	}
}

#[derive(Clone, Debug, Deserialize, Default)]
pub(super) enum AttrsRep {
	#[default]
	Empty,

	Map {
		/// Unique bindings in lexical order; lookup tables store only 32-bit offsets.
		attrs: Box<[(NixString, Value)]>,

		#[serde(skip)]
		index: OnceCell<Rc<hashbrown::HashTable<u32>>>,

		#[serde(skip)]
		lookups: Cell<u8>,

		#[serde(skip)]
		pos: Option<SetPositions>,
	},

	/// Warning: this represents a **two**-attribute attrset, with
	/// attribute names "name" and "value", like `{name="foo";
	/// value="bar";}`, *not* `{foo="bar";}`!
	KV { name: Value, value: Value },

	/// A wide `Map` set updated by a much smaller `Map` set, without copying
	/// the wide set's bindings: `top` takes precedence over `base`. Both are
	/// flat, and `top` has under a quarter as many bindings as `base`.
	Layered {
		base: NixAttrs,
		top: NixAttrs,
		/// The number of distinct names in both, counted on first use;
		/// `usize::MAX` until then.
		len: Cell<usize>,
	},
}

/// Whether `right` may be layered over `left` without copying `left`.
fn layers_over(left: usize, right: usize) -> bool {
	left > right.saturating_mul(4)
}

impl AttrsRep {
	fn select(&self, key: &BStr) -> Option<&Value> {
		match self {
			AttrsRep::Empty => None,

			AttrsRep::KV { name, value } => match &**key {
				b"name" => Some(name),
				b"value" => Some(value),
				_ => None,
			},

			AttrsRep::Map { attrs, .. } => self.offset(key).map(|offset| &attrs[offset].1),

			AttrsRep::Layered { base, top, .. } => top.0.select(key).or_else(|| base.0.select(key)),
		}
	}

	/// The number of distinct names in a `Layered` set.
	fn layered_len(&self) -> usize {
		let AttrsRep::Layered { base, top, len } = self else {
			return 0;
		};
		if len.get() == usize::MAX {
			let bindings = base.0.bindings();
			let (mut start, mut shared) = (0, 0);
			for (key, _) in top.0.bindings() {
				start += bindings[start..].partition_point(|(name, _)| name < key);
				if bindings.get(start).is_some_and(|(name, _)| name == key) {
					shared += 1;
					start += 1;
				}
			}
			len.set(bindings.len() + top.len() - shared);
		}
		len.get()
	}

	/// The bindings of a flat `Map`, in order.
	fn bindings(&self) -> &[(NixString, Value)] {
		match self {
			AttrsRep::Map { attrs, .. } => attrs,
			_ => &[],
		}
	}

	/// [`select`](Self::select) by a string, which is faster if it is interned.
	#[inline]
	fn select_name(&self, key: &NixString) -> Option<&Value> {
		match self {
			AttrsRep::Map { attrs, .. } => self.offset_of(key).map(|offset| &attrs[offset].1),
			AttrsRep::Layered { base, top, .. } => {
				top.0.select_name(key).or_else(|| base.0.select_name(key))
			}
			_ => self.select(key.as_bstr()),
		}
	}

	/// The offset of `key` among the bindings of a `Map`.
	#[inline]
	fn offset_of(&self, key: &NixString) -> Option<usize> {
		let attrs = self.bindings();
		if attrs.len() <= SCANNED && key.is_interned() {
			let mut all_interned = true;
			for (offset, (name, _)) in attrs.iter().enumerate() {
				if name.ptr_eq(key) {
					return Some(offset);
				}
				all_interned &= name.is_interned();
			}
			if all_interned {
				return None;
			}
		}
		self.search(
			|name| name == key,
			|name| name.cmp(key),
			|| key.content_hash(),
		)
	}

	/// The offset of `key` among the bindings of a `Map`.
	fn offset(&self, key: &BStr) -> Option<usize> {
		self.search(
			|name| name.as_bstr() == key,
			|name| name.as_bstr().cmp(key),
			|| rustc_hash::FxBuildHasher.hash_one(key),
		)
	}

	/// The offset of the binding of a `Map` whose name is equal to a key, given
	/// how names compare with the key and the hash of its bytes.
	#[inline]
	fn search(
		&self,
		equal: impl Fn(&NixString) -> bool,
		compare: impl Fn(&NixString) -> std::cmp::Ordering,
		hash: impl FnOnce() -> u64,
	) -> Option<usize> {
		let AttrsRep::Map {
			attrs,
			index,
			lookups,
			pos,
		} = self
		else {
			return None;
		};
		if attrs.len() < 4 {
			return attrs.iter().position(|(name, _)| equal(name));
		}
		if u32::try_from(attrs.len()).is_err() {
			return attrs.binary_search_by(|(name, _)| compare(name)).ok();
		}
		// An update often produces a wide set from which just one or two
		// bindings are selected. Binary search avoids building a full hash
		// index in that case. Literal layouts share their indexes across
		// instances, so preserve their immediate initialization.
		if index.get().is_none()
			&& !matches!(pos, Some(SetPositions::Named(pos)) if pos.layout.is_some())
			&& lookups.get() < 4
		{
			lookups.set(lookups.get() + 1);
			return attrs.binary_search_by(|(name, _)| compare(name)).ok();
		}
		let index = index.get_or_init(|| {
			// Cached positions cover every name in a literal layout. Equal
			// lengths therefore identify the same sorted binding offsets.
			if let Some(SetPositions::Named(pos)) = pos
				&& let Some(layout) = &pos.layout
				&& layout.bindings.len() == attrs.len()
			{
				return layout
					.index
					.get_or_init(|| binding_index(&layout.bindings))
					.clone();
			}
			binding_index(attrs)
		});
		index
			.find(hash(), |offset| equal(&attrs[*offset as usize].0))
			.map(|offset| *offset as usize)
	}

	/// The position of the binding at `offset`.
	fn position_at(&self, offset: usize) -> Option<Span> {
		match self {
			AttrsRep::Map {
				attrs,
				pos: Some(SetPositions::Named(pos)),
				..
			} => {
				if let Some(layout) = &pos.layout
					&& layout.bindings.len() == attrs.len()
				{
					// Literal layouts retain source-order spans and a sorted
					// permutation, so merging need not hash every binding name.
					return Some(layout.spans[layout.bindings[offset].1]);
				}
				pos.positions.get(attrs[offset].0.as_bstr()).copied()
			}
			AttrsRep::Map {
				pos: Some(SetPositions::Packed(pos)),
				..
			} => pos.entries[offset].unpack(pos.enclosing),
			AttrsRep::Map {
				pos: Some(SetPositions::Wide(pos)),
				..
			} => pos[offset],
			_ => None,
		}
	}

	/// The positions of a flat set.
	fn positions(&self) -> Option<&SetPositions> {
		match self {
			AttrsRep::Map { pos, .. } => pos.as_ref(),
			_ => None,
		}
	}

	/// The lookup index of a flat set, if one was built.
	fn index(&self) -> Option<&Rc<hashbrown::HashTable<u32>>> {
		match self {
			AttrsRep::Map { index, .. } => index.get(),
			_ => None,
		}
	}

	fn contains(&self, key: &BStr) -> bool {
		match self {
			AttrsRep::Empty => false,
			AttrsRep::KV { .. } => key == "name" || key == "value",
			AttrsRep::Map { .. } | AttrsRep::Layered { .. } => self.select(key).is_some(),
		}
	}
}

#[repr(transparent)]
#[derive(Clone, Debug, Default)]
pub struct NixAttrs(pub(super) ManuallyDrop<Rc<AttrsRep>>);

thread_local! {
	/// Whether a set is being released, and the sets found in it meanwhile.
	static ATTR_DROP_QUEUE: std::cell::RefCell<(bool, Vec<Rc<AttrsRep>>)> = const { std::cell::RefCell::new((false, Vec::new())) };
}

/// Release a set nothing else owns. Releasing a forced linked list must not
/// recurse through every tail, so the outermost release takes the sets nested
/// ones leave in the queue.
#[inline(never)]
fn release_attrs(rep: Rc<AttrsRep>) {
	let mut rep = Some(rep);
	let _ = ATTR_DROP_QUEUE.try_with(|queue| {
		{
			let mut queue = queue.borrow_mut();
			if queue.0 {
				queue.1.extend(rep.take());
				return;
			}
			queue.0 = true;
		}
		while let Some(item) = rep.take() {
			drop(item);
			rep = queue.borrow_mut().1.pop();
		}
		queue.borrow_mut().0 = false;
	});
}

impl Drop for NixAttrs {
	#[inline]
	fn drop(&mut self) {
		// SAFETY: the field is not used again.
		let rep = unsafe { ManuallyDrop::take(&mut self.0) };
		if Rc::strong_count(&rep) == 1 && !matches!(*rep, AttrsRep::Empty) {
			release_attrs(rep);
		}
	}
}

impl From<AttrsRep> for NixAttrs {
	fn from(rep: AttrsRep) -> Self {
		NixAttrs(ManuallyDrop::new(Rc::new(rep)))
	}
}

impl<K, V> FromIterator<(K, V)> for NixAttrs
where
	NixString: From<K>,
	Value: From<V>,
{
	fn from_iter<T>(iter: T) -> NixAttrs
	where
		T: IntoIterator<Item = (K, V)>,
	{
		let mut attrs: Vec<(NixString, Value)> = iter
			.into_iter()
			.map(|(k, v)| (k.into(), v.into()))
			.collect();
		sort_bindings(&mut attrs);
		NixAttrs::from_sorted(attrs, None)
	}
}

impl From<BTreeMap<NixString, Value>> for NixAttrs {
	fn from(map: BTreeMap<NixString, Value>) -> Self {
		Self::from_sorted(map.into_iter().collect(), None)
	}
}

impl From<FxHashMap<NixString, Value>> for NixAttrs {
	fn from(map: FxHashMap<NixString, Value>) -> Self {
		let mut attrs: Vec<_> = map.into_iter().collect();
		attrs.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
		Self::from_sorted(attrs, None)
	}
}

impl TotalDisplay for NixAttrs {
	fn total_fmt(&self, f: &mut std::fmt::Formatter<'_>, set: &mut ThunkSet) -> std::fmt::Result {
		if self.is_derivation() {
			write!(f, "«derivation")?;
			// We cant use the default TotalDisplay implementation, because nix doesn't put quotes
			// around the path here.
			if let Some(Value::Thunk(p)) = self.select("drvPath")
				&& p.is_forced()
				&& let Ok(drv) = p.value().to_contextful_str()
			{
				write!(f, " {}", drv.to_str_lossy())?;
			};
			return write!(f, "»");
		}

		f.write_str("{ ")?;

		for (name, value) in self.iter_sorted() {
			write!(f, "{} = ", name.ident_str())?;
			value.total_fmt(f, set)?;
			f.write_str("; ")?;
		}

		f.write_str("}")
	}
}

impl<'de> Deserialize<'de> for NixAttrs {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: Deserializer<'de>,
	{
		struct MapVisitor;

		impl<'de> Visitor<'de> for MapVisitor {
			type Value = NixAttrs;

			fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
				formatter.write_str("a valid Nix attribute set")
			}

			fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
			where
				A: serde::de::MapAccess<'de>,
			{
				let mut stack_array = Vec::with_capacity(map.size_hint().unwrap_or(0) * 2);

				while let Some((key, value)) = map.next_entry()? {
					stack_array.push(key);
					stack_array.push(value);
				}

				Ok(NixAttrs::construct(stack_array.len() / 2, stack_array, &[])
					.map_err(A::Error::custom)?
					.expect("Catchable values are unreachable here"))
			}
		}

		deserializer.deserialize_map(MapVisitor)
	}
}

impl NixAttrs {
	fn into_rep(self) -> Rc<AttrsRep> {
		let mut set = ManuallyDrop::new(self);
		// SAFETY: neither the field nor its set, which is not dropped, is used
		// again.
		unsafe { ManuallyDrop::take(&mut set.0) }
	}

	pub fn empty() -> Self {
		AttrsRep::Empty.into()
	}

	/// Compare two attribute sets by pointer equality. Only makes
	/// sense for some attribute set representations, i.e. returning
	/// `false` does not mean that the two attribute sets do not have
	/// equal *content*.
	pub fn ptr_eq(&self, other: &Self) -> bool {
		Rc::ptr_eq(&self.0, &other.0)
	}

	/// The identity of the shared set, for detecting repeated values. Every
	/// `Empty` set has one identity, like CppNix's `Bindings::emptyBindings`.
	pub fn as_ptr(&self) -> *const () {
		static EMPTY: u8 = 0;
		match self.0.as_ref() {
			AttrsRep::Empty => std::ptr::from_ref(&EMPTY).cast(),
			_ => Rc::as_ptr(&self.0).cast(),
		}
	}

	/// An empty set with an identity of its own, as CppNix builds from a
	/// nonzero capacity that no binding fills.
	fn distinct_empty() -> Self {
		AttrsRep::Map {
			attrs: Box::new([]),
			index: OnceCell::new(),
			lookups: Cell::new(0),
			pos: None,
		}
		.into()
	}

	/// Return an attribute set containing the merge of the two
	/// provided sets. Keys from the `other` set have precedence.
	pub fn update(self, other: Self) -> Self {
		if self.is_empty() {
			return other;
		}
		if other.is_empty() {
			return self;
		}
		if matches!(
			(self.0.as_ref(), other.0.as_ref()),
			(AttrsRep::KV { .. }, AttrsRep::KV { .. })
		) {
			return other;
		}
		match (self.0.as_ref(), other.0.as_ref()) {
			(AttrsRep::Map { attrs: left, .. }, AttrsRep::Map { attrs: right, .. })
				if !right.is_empty() && layers_over(left.len(), right.len()) =>
			{
				return Self::layered(self, other);
			}
			(AttrsRep::Layered { .. }, AttrsRep::Map { .. } | AttrsRep::KV { .. }) => {
				// Layers stay one deep: the new top merges the old one with
				// `other`, while it stays small enough.
				let (base, top) = self.into_layers();
				let top = top.update_flat(other);
				if layers_over(base.len(), top.len()) {
					return Self::layered(base, top);
				}
				return base.update_flat(top);
			}
			(_, AttrsRep::Layered { .. }) => return self.update(other.flatten()),
			_ => {}
		}
		self.update_flat(other)
	}

	/// Layer `top` over the flat, much wider `base`.
	fn layered(base: NixAttrs, top: NixAttrs) -> NixAttrs {
		AttrsRep::Layered {
			base,
			top,
			len: Cell::new(usize::MAX),
		}
		.into()
	}

	/// The base and top of a layered set, which own its bindings.
	#[cfg(feature = "eval-cycle-collection")]
	pub(crate) fn layers(&self) -> Option<(&NixAttrs, &NixAttrs)> {
		match self.0.as_ref() {
			AttrsRep::Layered { base, top, .. } => Some((base, top)),
			_ => None,
		}
	}

	/// The base and top of a layered set, moved out if nothing else owns it.
	fn into_layers(self) -> (NixAttrs, NixAttrs) {
		match Rc::unwrap_or_clone(self.into_rep()) {
			AttrsRep::Layered { base, top, .. } => (base, top),
			_ => unreachable!("only layered sets have layers"),
		}
	}

	/// This set with any layers merged into one flat set.
	fn flatten(self) -> NixAttrs {
		if !matches!(self.0.as_ref(), AttrsRep::Layered { .. }) {
			return self;
		}
		let (base, top) = self.into_layers();
		base.update_flat(top)
	}

	/// Merge two sets that are neither empty nor layered into one flat set.
	fn update_flat(self, other: Self) -> Self {
		let (lefts, rights) = (self.len(), other.len());
		// Named positions of a set that lacks a name of its literal go by name.
		// They are resolved first, since merging moves the bindings.
		let (left_spans, right_spans) = (self.offset_positions(), other.offset_positions());
		let (left, left_pos, left_index) = Operand::new(self);
		let (right, right_pos, right_index) = Operand::new(other);
		let (left_pos, right_pos) = (left_spans.or(left_pos), right_spans.or(right_pos));
		// Each binding keeps the position it has in the operand it came from.
		let mut spans = (left_pos.is_some() || right_pos.is_some())
			.then(|| PositionList::with_capacity(lefts + rights));
		let attrs = merge_bindings(left, right, |from_right, offsets| {
			let Some(spans) = &mut spans else { return };
			let (pos, len) = if from_right {
				(&right_pos, rights)
			} else {
				(&left_pos, lefts)
			};
			match pos {
				Some(pos) => pos.extend_into(
					offsets,
					len,
					|_| unreachable!("positions by name were resolved"),
					spans,
				),
				None => offsets.for_each(|_| spans.push(None)),
			}
		});
		// As many bindings as an operand has means the same names at the same
		// offsets, so its lookup index applies here too. On the right, each
		// binding also has the position it has there.
		let index = right_index
			.filter(|_| rights == attrs.len())
			.or_else(|| left_index.filter(|_| lefts == attrs.len()))
			.map(OnceCell::from)
			.unwrap_or_default();
		let pos = if attrs.len() == rights {
			right_pos
		} else {
			spans.and_then(PositionList::finish)
		};
		AttrsRep::Map {
			attrs: into_exact(attrs),
			index,
			lookups: Cell::new(0),
			pos,
		}
		.into()
	}

	/// The positions of this set by offset, if it has them by name only.
	fn offset_positions(&self) -> Option<SetPositions> {
		let AttrsRep::Map {
			attrs,
			pos: Some(pos @ SetPositions::Named(named)),
			..
		} = self.0.as_ref()
		else {
			return None;
		};
		if matches!(&named.layout, Some(layout) if layout.bindings.len() == attrs.len()) {
			return None;
		}
		let mut spans = PositionList::with_capacity(attrs.len());
		pos.extend_into(0..attrs.len(), attrs.len(), |i| &attrs[i].0, &mut spans);
		spans.finish()
	}

	/// Return the number of key-value entries in an attrset.
	pub fn len(&self) -> usize {
		match self.0.as_ref() {
			AttrsRep::Map { attrs, .. } => attrs.len(),
			AttrsRep::Empty => 0,
			AttrsRep::KV { .. } => 2,
			AttrsRep::Layered { .. } => self.0.layered_len(),
		}
	}

	pub fn is_empty(&self) -> bool {
		match self.0.as_ref() {
			AttrsRep::Map { attrs, .. } => attrs.is_empty(),
			AttrsRep::Empty => true,
			AttrsRep::KV { .. } | AttrsRep::Layered { .. } => false,
		}
	}

	/// Select a value from an attribute set by key.
	pub fn select<K>(&self, key: &K) -> Option<&Value>
	where
		K: Borrow<BStr> + ?Sized,
	{
		self.0.select(key.borrow())
	}

	/// [`select`](Self::select) by a string. This compares no bytes in a small
	/// set if the string is interned, as attribute names in source code are.
	#[inline]
	pub fn select_name(&self, key: &NixString) -> Option<&Value> {
		self.0.select_name(key)
	}

	/// Select a required value from an attribute set by key, return
	/// an `AttributeNotFound` error if it is missing.
	pub fn select_required<K>(&self, key: &K) -> Result<&Value, ErrorKind>
	where
		K: Borrow<BStr> + ?Sized,
	{
		self.select(key)
			.ok_or_else(|| ErrorKind::AttributeNotFound {
				name: key.borrow().to_string(),
				suggestions: vec![],
			})
	}

	pub fn contains<'a, K: 'a>(&self, key: K) -> bool
	where
		&'a BStr: From<K>,
	{
		self.0.contains(key.into())
	}

	/// Construct an iterator over all the key-value pairs in the attribute set.
	#[allow(clippy::needless_lifetimes)]
	pub fn iter<'a>(&'a self) -> Iter<KeyValue<'a>> {
		Iter(match &self.0.as_ref() {
			AttrsRep::Map { attrs, .. } => KeyValue::Map(attrs.iter()),
			AttrsRep::Empty => KeyValue::Empty,

			AttrsRep::KV { name, value } => KeyValue::KV {
				name,
				value,
				at: IterKV::default(),
			},

			rep @ AttrsRep::Layered { base, top, .. } => KeyValue::Layered {
				base: base.0.bindings().iter(),
				top: top.0.bindings().iter(),
				remaining: rep.layered_len(),
			},
		})
	}

	/// Same as iter(), but marks call sites which rely on the
	/// iteration being lexicographic.
	pub fn iter_sorted(&self) -> Iter<KeyValue<'_>> {
		self.iter()
	}

	/// [`iter_sorted`](Self::iter_sorted) with the position of each binding,
	/// as [`get_attr_pos`](Self::get_attr_pos) finds it.
	pub fn iter_with_positions(&self) -> impl Iterator<Item = (&NixString, &Value, Option<Span>)> {
		self.iter().enumerate().map(|(offset, (key, value))| {
			let position = match self.0.as_ref() {
				rep @ AttrsRep::Map { .. } => rep.position_at(offset),
				_ => self.get_attr_pos(key),
			};
			(key, value, position)
		})
	}

	/// Same as [IntoIterator::into_iter], marking lexicographic iteration.
	pub fn into_iter_sorted(self) -> OwnedAttrsIterator {
		self.into_iter()
	}

	/// Construct an iterator over all keys in the attribute set.
	pub fn keys(&self) -> Keys<'_> {
		Keys(match self.0.as_ref() {
			AttrsRep::Empty => KeysInner::Empty,
			AttrsRep::KV { .. } => KeysInner::KV(IterKV::default()),
			AttrsRep::Map { attrs, .. } => KeysInner::Map(attrs.iter()),
			AttrsRep::Layered { .. } => KeysInner::Layered(self.iter()),
		})
	}

	/// Same as [Self::keys], marking lexicographic iteration.
	pub fn keys_sorted(&self) -> Keys<'_> {
		self.keys()
	}

	/// Implement construction logic of an attribute set, to encapsulate
	/// logic about attribute set optimisations inside of this module.
	pub fn construct(
		count: usize,
		stack_slice: Vec<Value>,
		spans: &[Span],
	) -> Result<Result<Self, CatchableErrorKind>, ErrorKind> {
		Self::construct_with_positions(count, stack_slice, spans, None)
	}

	/// [`construct`](Self::construct) a set from a literal, sharing the
	/// positions in `cache` with earlier sets from it that had the same.
	pub(crate) fn construct_with_positions(
		count: usize,
		mut stack_slice: Vec<Value>,
		spans: &[Span],
		cache: Option<&OnceCell<AttrPositions>>,
	) -> Result<Result<Self, CatchableErrorKind>, ErrorKind> {
		debug_assert!(
			stack_slice.len() == count * 2,
			"construct_attrs called with count == {}, but slice.len() == {}",
			count,
			stack_slice.len(),
		);
		// FUTUREWORK: this invariant will be true once we fully
		// implement span collection from everywhere e.g. inherit (from),
		// formals, etc.
		//
		// debug_assert!(
		//     spans.len() == count || spans.is_empty(),
		//     "construct_attrs called with count == {}, but spans.len() == {}",
		//     count,
		//     spans.len(),
		// );

		// Optimisation: Empty attribute set
		if count == 0 {
			return Ok(Ok(AttrsRep::Empty.into()));
		}

		// Optimisation: KV pattern
		if count == 2
			&& spans.is_empty()
			&& let Some(kv) = attempt_optimise_kv(&mut stack_slice)
		{
			return Ok(Ok(kv));
		}

		if let Some(cached) = cache.and_then(OnceCell::get)
			&& let Some(layout) = &cached.layout
			&& layout.bindings.len() == count
			&& layout.spans.as_ref() == spans
			&& layout.bindings.iter().all(
				|(key, offset)| matches!(&stack_slice[offset * 2], Value::String(name) if name == key),
			) {
			// This exact key layout already passed duplicate/name validation.
			// Its cached permutation constructs the sorted bindings directly.
			let attrs = layout
				.bindings
				.iter()
				.map(|(_, offset)| {
					let Value::String(key) =
						std::mem::replace(&mut stack_slice[offset * 2], Value::Null)
					else {
						unreachable!("validated literal key");
					};
					let value = std::mem::replace(&mut stack_slice[offset * 2 + 1], Value::Null);
					(key, value)
				})
				.collect();
			return Ok(Ok(Self::from_sorted(attrs, Some(cached.clone()))));
		}

		let cache_layout = spans.len() == count && cache.is_some_and(|cache| cache.get().is_none());
		let mut layout_keys = cache_layout.then(|| Vec::with_capacity(count));
		let layout_spans = cache_layout.then(|| spans.to_vec().into_boxed_slice());
		let mut attrs_map = Vec::with_capacity(count);
		let mut seen = (count > 8)
			.then(|| FxHashSet::with_capacity_and_hasher(count, rustc_hash::FxBuildHasher));
		let mut attrs_pos = Vec::with_capacity(spans.len());
		let mut spans = spans.iter().rev().copied();

		for offset in (0..count).rev() {
			let value = stack_slice.pop().unwrap();
			let key = stack_slice.pop().unwrap();
			let span = spans.next();

			match key {
				Value::String(ks) => {
					if let Some(message) = ks.context_not_allowed() {
						return Err(ErrorKind::EvalError(message)
							.trace(span, "while evaluating the name of a dynamic attribute"));
					}
					if let Some(keys) = &mut layout_keys {
						keys.push((ks.clone(), offset));
					}
					set_attr(&mut attrs_map, &mut seen, ks, value, &mut attrs_pos, span)?
				}

				Value::Null => {
					// This is in fact valid, but leads to the value
					// being ignored and nothing being set, i.e. `{
					// ${null} = 1; } => { }`.
					continue;
				}

				Value::Catchable(err) => return Ok(Err(*err)),

				// CppNix's `forceStringNoCtx` of a dynamic attribute's name.
				other => {
					let error = ErrorKind::TypeError {
						expected: "string",
						actual: other.type_of(),
						value: Some(Box::new(other)),
					}
					.trace(span, "while evaluating the name of a dynamic attribute");
					return Err(match span {
						Some(span) => ErrorKind::PositionedAt {
							span,
							underlying: Box::new(error),
						},
						None => error,
					});
				}
			}
		}

		let pos = if attrs_pos.is_empty() {
			None
		} else if let Some(cached) = cache.and_then(OnceCell::get)
			&& cached.positions.len() == attrs_pos.len()
			&& attrs_pos
				.iter()
				.all(|(key, span)| cached.positions.get(key) == Some(span))
		{
			Some(cached.clone())
		} else if let Some(cache) = cache.filter(|cache| cache.get().is_none()) {
			let layout = layout_keys
				.filter(|keys| keys.len() == count)
				.map(|mut keys| {
					keys.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
					Box::new(LiteralLayout {
						bindings: keys.into_boxed_slice(),
						spans: layout_spans.expect("cached literal spans"),
						index: OnceCell::new(),
						packed: OnceCell::new(),
					})
				});
			let pos: AttrPositions = Rc::new(LiteralAttrs {
				positions: attrs_pos.into_iter().collect(),
				layout,
			});
			let _ = cache.set(pos.clone());
			Some(pos)
		} else {
			// Nothing can share these positions, so a map of them by name
			// would only repeat the bindings.
			attrs_map.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
			attrs_pos.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
			let mut positions = attrs_pos.into_iter().peekable();
			let mut spans = PositionList::with_capacity(attrs_map.len());
			for (name, _) in &attrs_map {
				let position = positions.next_if(|(key, _)| key == name);
				spans.push(position.map(|(_, span)| span));
			}
			return Ok(Ok(Self::from_sorted_spans(attrs_map, Some(spans))));
		};

		// Dynamic names that are all `null` leave a set of its own.
		if attrs_map.is_empty() {
			return Ok(Ok(Self::distinct_empty()));
		}
		attrs_map.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
		Ok(Ok(Self::from_sorted(attrs_map, pos)))
	}

	/// Construct a set from the names and values of a literal at the end of
	/// `stack`, and remove them. `cache` belongs to the chunk of the literal, as
	/// `spans` do; see [`construct_with_positions`](Self::construct_with_positions).
	pub(crate) fn construct_from_stack(
		count: usize,
		stack: &mut Vec<Value>,
		spans: &[Span],
		cache: &OnceCell<AttrPositions>,
	) -> Result<Result<Self, CatchableErrorKind>, ErrorKind> {
		let start = stack.len() - count * 2;
		let entries = &stack[start..];
		if let Some(cached) = cache.get()
			&& let Some(layout) = &cached.layout
			&& layout.bindings.len() == count
			&& layout.bindings.iter().all(
				|(key, offset)| matches!(&entries[offset * 2], Value::String(name) if name == key),
			) {
			debug_assert_eq!(layout.spans.as_ref(), spans);
			let mut attrs = Vec::with_capacity(count);
			for (_, offset) in &layout.bindings {
				let [key, value] = [offset * 2, offset * 2 + 1]
					.map(|entry| std::mem::replace(&mut stack[start + entry], Value::Null));
				let Value::String(key) = key else {
					unreachable!("validated literal key");
				};
				attrs.push((key, value));
			}
			// Only `null`s are left there, which need no drop.
			debug_assert!(stack[start..].iter().all(|v| matches!(v, Value::Null)));
			// SAFETY: the length shrinks, and `count * 2` elements are initialized.
			unsafe { stack.set_len(start) };
			return Ok(Ok(Self::from_sorted(attrs, Some(cached.clone()))));
		}
		Self::construct_with_positions(count, stack.split_off(start), spans, Some(cache))
	}

	/// Construct an optimized "KV"-style attribute set given the value for the
	/// `"name"` key, and the value for the `"value"` key
	pub(crate) fn from_kv(name: Value, value: Value) -> Self {
		AttrsRep::KV { name, value }.into()
	}

	/// Calculate the intersection of the attribute sets.
	/// The right side value is used when the keys match.
	pub(crate) fn intersect(&self, other: &Self) -> NixAttrs {
		if self.is_empty() || other.is_empty() {
			return Self::empty();
		}
		// Each binding keeps the position it has on the right, as in CppNix.
		let positions = other.any_positions();
		let mut attrs = Vec::with_capacity(self.len().min(other.len()));
		let mut spans = PositionList::with_capacity(if positions { attrs.capacity() } else { 0 });
		if self.len() < other.len() {
			for key in self.keys() {
				if let Some((value, span)) = other.select_with_position(key) {
					attrs.push((key.clone(), value.clone()));
					if positions {
						spans.push(span);
					}
				}
			}
		} else {
			other.each_with_position(|key, value, span| {
				if self.select_name(key).is_some() {
					attrs.push((key.clone(), value.clone()));
					if positions {
						spans.push(span);
					}
				}
			});
		}
		if attrs.is_empty() {
			return Self::distinct_empty();
		}
		Self::from_sorted_spans(attrs, positions.then_some(spans))
	}

	/// Visit the bindings in lexical order with their positions, read by
	/// offset rather than looked up again by name.
	fn each_with_position(&self, mut visit: impl FnMut(&NixString, &Value, Option<Span>)) {
		match self.0.as_ref() {
			rep @ AttrsRep::Map { attrs, .. } => {
				for (offset, (key, value)) in attrs.iter().enumerate() {
					visit(key, value, rep.position_at(offset));
				}
			}
			AttrsRep::Layered { base, top, .. } => {
				let (low, high) = (base.0.as_ref(), top.0.as_ref());
				let (lows, highs) = (low.bindings(), high.bindings());
				let (mut i, mut j) = (0, 0);
				while i < lows.len() || j < highs.len() {
					let order = match (lows.get(i), highs.get(j)) {
						(Some(lower), Some(higher)) => lower.0.cmp(&higher.0),
						(Some(_), None) => std::cmp::Ordering::Less,
						_ => std::cmp::Ordering::Greater,
					};
					// A name in `top` has its position there.
					match order {
						std::cmp::Ordering::Less => {
							visit(&lows[i].0, &lows[i].1, low.position_at(i));
							i += 1;
						}
						std::cmp::Ordering::Greater => {
							visit(&highs[j].0, &highs[j].1, high.position_at(j));
							j += 1;
						}
						std::cmp::Ordering::Equal => {
							visit(&highs[j].0, &highs[j].1, high.position_at(j));
							i += 1;
							j += 1;
						}
					}
				}
			}
			_ => {
				for (key, value) in self.iter() {
					visit(key, value, None);
				}
			}
		}
	}

	/// The value of `key` and its position, read by offset.
	fn select_with_position(&self, key: &NixString) -> Option<(&Value, Option<Span>)> {
		match self.0.as_ref() {
			rep @ AttrsRep::Map { attrs, .. } => rep
				.offset_of(key)
				.map(|offset| (&attrs[offset].1, rep.position_at(offset))),
			AttrsRep::Layered { base, top, .. } => top
				.select_with_position(key)
				.or_else(|| base.select_with_position(key)),
			_ => self.select_name(key).map(|value| (value, None)),
		}
	}

	/// Whether any binding of this set may have a position.
	fn any_positions(&self) -> bool {
		match self.0.as_ref() {
			AttrsRep::Layered { base, top, .. } => base.any_positions() || top.any_positions(),
			rep => rep.positions().is_some(),
		}
	}

	/// A set of unique bindings in lexical order, with the position of each
	/// at the same offset in `spans`.
	fn from_sorted_spans(attrs: Vec<(NixString, Value)>, spans: Option<PositionList>) -> Self {
		match spans.and_then(PositionList::finish) {
			Some(pos) => AttrsRep::Map {
				attrs: into_exact(attrs),
				index: OnceCell::new(),
				lookups: Cell::new(0),
				pos: Some(pos),
			}
			.into(),
			None => Self::from_sorted(attrs, None),
		}
	}

	/// A set of unique bindings in lexical order, each with its position.
	fn from_sorted_positioned(bindings: Vec<(NixString, Value, Option<Span>)>) -> Self {
		let mut attrs = Vec::with_capacity(bindings.len());
		let mut spans = PositionList::with_capacity(bindings.len());
		for (key, value, span) in bindings {
			attrs.push((key, value));
			spans.push(span);
		}
		Self::from_sorted_spans(attrs, Some(spans))
	}

	/// Returns whether this attr set is a derivation.
	pub fn is_derivation(&self) -> bool {
		let Some(Value::String(kind)) = self.select("type") else {
			return false;
		};
		*kind == "derivation"
	}

	/// An attribute set whose attributes have the given positions.
	pub(crate) fn from_iter_with_pos(
		iter: impl IntoIterator<Item = (NixString, Value, Option<Span>)>,
	) -> NixAttrs {
		let mut bindings: Vec<_> = iter.into_iter().collect();
		// Like `sort_bindings`, duplicates keep the first key and the last
		// value, with the last position that is present.
		bindings.sort_by(|(a, ..), (b, ..)| a.cmp(b));
		bindings.dedup_by(|later, kept| {
			if later.0 != kept.0 {
				return false;
			}
			std::mem::swap(&mut later.1, &mut kept.1);
			kept.2 = later.2.or(kept.2);
			true
		});
		Self::from_sorted_positioned(bindings)
	}

	/// The names of this set, in order, each bound to `f` of its name and
	/// value. The result shares this set's lookup index; it has no positions.
	pub(crate) fn map_values(&self, mut f: impl FnMut(&NixString, &Value) -> Value) -> NixAttrs {
		if self.is_empty() {
			return Self::empty();
		}
		let attrs: Vec<_> = self
			.iter()
			.map(|(key, value)| (key.clone(), f(key, value)))
			.collect();
		let index = match self.0.as_ref() {
			AttrsRep::Map { index, .. } => index.clone(),
			_ => OnceCell::new(),
		};
		AttrsRep::Map {
			attrs: attrs.into_boxed_slice(),
			index,
			lookups: Cell::new(0),
			pos: None,
		}
		.into()
	}

	/// The bindings of this set whose names satisfy `keep`, with their
	/// positions. Like CppNix's `removeAttrs`, a nonempty set filtered to
	/// nothing is a new empty set.
	pub(crate) fn filter_names(&self, mut keep: impl FnMut(&NixString) -> bool) -> NixAttrs {
		let positions = self.any_positions();
		let mut attrs = Vec::with_capacity(self.len());
		let mut spans = PositionList::with_capacity(if positions { self.len() } else { 0 });
		self.each_with_position(|key, value, span| {
			if keep(key) {
				attrs.push((key.clone(), value.clone()));
				if positions {
					spans.push(span);
				}
			}
		});
		if attrs.is_empty() && !self.is_empty() {
			return Self::distinct_empty();
		}
		Self::from_sorted_spans(attrs, positions.then_some(spans))
	}

	/// A set of `bindings` in any order where the first binding of a name
	/// takes precedence, as in `builtins.listToAttrs`, each with the position
	/// given beside it.
	pub(crate) fn from_first_bindings(
		mut bindings: Vec<(NixString, Value, Option<Span>)>,
	) -> NixAttrs {
		// Stable sorting keeps duplicates in list order; lists built from
		// existing sets are often sorted already, which this detects.
		bindings.sort_by(|(a, ..), (b, ..)| a.cmp(b));
		bindings.dedup_by(|(a, ..), (b, ..)| a == b);
		Self::from_sorted_positioned(bindings)
	}

	/// Build a compact set from unique bindings already in lexical order.
	/// No bindings give the shared empty set.
	fn from_sorted(attrs: Vec<(NixString, Value)>, pos: Option<AttrPositions>) -> Self {
		if attrs.is_empty() {
			return Self::empty();
		}
		let index = pos
			.as_ref()
			.and_then(|pos| pos.layout.as_ref())
			.filter(|layout| attrs.len() > SCANNED && layout.bindings.len() == attrs.len())
			.and_then(|layout| layout.index.get())
			.cloned()
			.map(OnceCell::from)
			.unwrap_or_default();
		AttrsRep::Map {
			attrs: into_exact(attrs),
			index,
			lookups: Cell::new(0),
			pos: pos.map(SetPositions::Named),
		}
		.into()
	}

	pub fn get_attr_pos<K>(&self, key: &K) -> Option<Span>
	where
		K: Borrow<BStr> + ?Sized,
	{
		match self.0.as_ref() {
			AttrsRep::Map {
				pos: Some(SetPositions::Named(pos)),
				..
			} => pos.positions.get(key.borrow()).copied(),
			rep @ AttrsRep::Map { pos: Some(_), .. } => rep.position_at(rep.offset(key.borrow())?),
			// A name in `top` has its position there, even when it has none.
			AttrsRep::Layered { base, top, .. } => {
				if top.contains(key.borrow()) {
					top.get_attr_pos(key)
				} else {
					base.get_attr_pos(key)
				}
			}
			_ => None,
		}
	}
}

impl IntoIterator for NixAttrs {
	type Item = (NixString, Value);
	type IntoIter = OwnedAttrsIterator;

	fn into_iter(self) -> Self::IntoIter {
		match Rc::unwrap_or_clone(self.into_rep()) {
			AttrsRep::Empty => OwnedAttrsIterator(IntoIterRepr::Empty),
			AttrsRep::KV { name, value } => OwnedAttrsIterator(IntoIterRepr::Finite(
				vec![(name_key().clone(), name), (value_key().clone(), value)].into_iter(),
			)),
			AttrsRep::Map { attrs, .. } => {
				OwnedAttrsIterator(IntoIterRepr::Finite(attrs.into_vec().into_iter()))
			}
			rep @ AttrsRep::Layered { .. } => {
				let attrs: Vec<_> = NixAttrs::from(rep)
					.iter()
					.map(|(key, value)| (key.clone(), value.clone()))
					.collect();
				OwnedAttrsIterator(IntoIterRepr::Finite(attrs.into_iter()))
			}
		}
	}
}

/// In Nix, name/value attribute pairs are frequently constructed from
/// literals. This particular case should avoid allocation of a map,
/// additional heap values etc. and use the optimised `KV` variant
/// instead.
///
/// ```norust
/// `slice` is the top of the stack from which the attrset is being
/// constructed, e.g.
///
///   slice: [ "value" 5 "name" "foo" ]
///   index:   0       1 2      3
///   stack:   3       2 1      0
/// ```
fn attempt_optimise_kv(slice: &mut [Value]) -> Option<NixAttrs> {
	let (name_idx, value_idx) = {
		match (&slice[2], &slice[0]) {
			(Value::String(s1), Value::String(s2)) if (s1 == name_key() && s2 == value_key()) => {
				(3, 1)
			}
			(Value::String(s1), Value::String(s2)) if (s1 == value_key() && s2 == name_key()) => {
				(1, 3)
			}

			// Technically this branch lets type errors pass,
			// but they will be caught during normal attribute
			// set construction instead.
			_ => return None,
		}
	};

	Some(NixAttrs::from_kv(
		slice[name_idx].clone(),
		slice[value_idx].clone(),
	))
}

/// Set an attribute on an in-construction attribute set, while
/// checking against duplicate keys.
fn set_attr(
	attrs: &mut Vec<(NixString, Value)>,
	seen: &mut Option<FxHashSet<NixString>>,
	key: NixString,
	value: Value,
	pos: &mut Vec<(NixString, Span)>,
	span: Option<Span>,
) -> Result<(), ErrorKind> {
	let duplicate = match seen {
		Some(seen) => !seen.insert(key.clone()),
		None => attrs.iter().any(|(name, _)| *name == key),
	};
	if duplicate {
		if let (Some(original), Some(duplicate)) = (
			pos.iter()
				.find(|(name, _)| *name == key)
				.map(|(_, span)| *span),
			span,
		) {
			return Err(ErrorKind::DuplicateDefinition {
				key: key.to_str_lossy().into_owned(),
				original: if original.low() < duplicate.low() {
					original
				} else {
					duplicate
				},
				duplicate: if original.low() < duplicate.low() {
					duplicate
				} else {
					original
				},
				dynamic: true,
			});
		}
		return Err(ErrorKind::DuplicateAttrsKey {
			key: key.to_string(),
		});
	}
	if let Some(span) = span {
		pos.push((key.clone(), span));
	}
	attrs.push((key, value));
	Ok(())
}

/// Internal helper type to track the iteration status of an iterator
/// over the name/value representation.
#[derive(Debug, Default)]
pub enum IterKV {
	#[default]
	Name,
	Value,
	Done,
}

impl IterKV {
	fn next(&mut self) {
		match *self {
			Self::Name => *self = Self::Value,
			Self::Value => *self = Self::Done,
			Self::Done => {}
		}
	}
}

/// Iterator representation over the keys *and* values of an attribute
/// set.
pub enum KeyValue<'a> {
	Empty,

	KV {
		name: &'a Value,
		value: &'a Value,
		at: IterKV,
	},

	Map(std::slice::Iter<'a, (NixString, Value)>),

	/// The bindings of `base` and `top` merged by name, `top` taking
	/// precedence.
	Layered {
		base: std::slice::Iter<'a, (NixString, Value)>,
		top: std::slice::Iter<'a, (NixString, Value)>,
		remaining: usize,
	},
}

/// Iterator over a Nix attribute set.
// This wrapper type exists to make the inner "raw" iterator
// inaccessible.
#[repr(transparent)]
pub struct Iter<T>(T);

impl<'a> Iterator for Iter<KeyValue<'a>> {
	type Item = (&'a NixString, &'a Value);

	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.len();
		(len, Some(len))
	}

	fn next(&mut self) -> Option<Self::Item> {
		match &mut self.0 {
			KeyValue::Map(inner) => inner.next().map(|(key, value)| (key, value)),
			KeyValue::Empty => None,
			KeyValue::KV { name, value, at } => match at {
				IterKV::Name => {
					at.next();
					Some((name_key(), name))
				}

				IterKV::Value => {
					at.next();
					Some((value_key(), value))
				}

				IterKV::Done => None,
			},
			KeyValue::Layered {
				base,
				top,
				remaining,
			} => {
				let next = match (base.as_slice().first(), top.as_slice().first()) {
					(Some(low), Some(high)) => match low.0.cmp(&high.0) {
						std::cmp::Ordering::Less => base.next(),
						std::cmp::Ordering::Greater => top.next(),
						std::cmp::Ordering::Equal => {
							base.next();
							top.next()
						}
					},
					(Some(_), None) => base.next(),
					(None, _) => top.next(),
				};
				if next.is_some() {
					*remaining -= 1;
				}
				next.map(|(key, value)| (key, value))
			}
		}
	}
}

impl ExactSizeIterator for Iter<KeyValue<'_>> {
	fn len(&self) -> usize {
		match &self.0 {
			KeyValue::Empty => 0,
			KeyValue::KV { at, .. } => match at {
				IterKV::Name => 2,
				IterKV::Value => 1,
				IterKV::Done => 0,
			},
			KeyValue::Map(inner) => inner.len(),
			KeyValue::Layered { remaining, .. } => *remaining,
		}
	}
}

enum KeysInner<'a> {
	Empty,
	KV(IterKV),
	Map(std::slice::Iter<'a, (NixString, Value)>),
	Layered(Iter<KeyValue<'a>>),
}

pub struct Keys<'a>(KeysInner<'a>);

impl<'a> Iterator for Keys<'a> {
	type Item = &'a NixString;

	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.len();
		(len, Some(len))
	}

	fn next(&mut self) -> Option<Self::Item> {
		match &mut self.0 {
			KeysInner::Empty => None,
			KeysInner::KV(at @ IterKV::Name) => {
				at.next();
				Some(name_key())
			}
			KeysInner::KV(at @ IterKV::Value) => {
				at.next();
				Some(value_key())
			}
			KeysInner::KV(IterKV::Done) => None,
			KeysInner::Map(m) => m.next().map(|(key, _)| key),
			KeysInner::Layered(m) => m.next().map(|(key, _)| key),
		}
	}
}

impl<'a> IntoIterator for &'a NixAttrs {
	type Item = (&'a NixString, &'a Value);

	type IntoIter = Iter<KeyValue<'a>>;

	fn into_iter(self) -> Self::IntoIter {
		self.iter()
	}
}

impl ExactSizeIterator for Keys<'_> {
	fn len(&self) -> usize {
		match &self.0 {
			KeysInner::Empty => 0,
			KeysInner::KV(at) => match at {
				IterKV::Name => 2,
				IterKV::Value => 1,
				IterKV::Done => 0,
			},
			KeysInner::Map(m) => m.len(),
			KeysInner::Layered(m) => m.len(),
		}
	}
}

/// Internal representation of an owning attrset iterator
pub enum IntoIterRepr {
	Empty,
	Finite(std::vec::IntoIter<(NixString, Value)>),
}

/// Wrapper type which hides the internal implementation details from
/// users.
#[repr(transparent)]
pub struct OwnedAttrsIterator(IntoIterRepr);

impl Iterator for OwnedAttrsIterator {
	type Item = (NixString, Value);

	fn size_hint(&self) -> (usize, Option<usize>) {
		let len = self.len();
		(len, Some(len))
	}

	fn next(&mut self) -> Option<Self::Item> {
		match &mut self.0 {
			IntoIterRepr::Empty => None,
			IntoIterRepr::Finite(inner) => inner.next(),
		}
	}
}

impl ExactSizeIterator for OwnedAttrsIterator {
	fn len(&self) -> usize {
		match &self.0 {
			IntoIterRepr::Empty => 0,
			IntoIterRepr::Finite(inner) => inner.len(),
		}
	}
}

impl DoubleEndedIterator for OwnedAttrsIterator {
	fn next_back(&mut self) -> Option<Self::Item> {
		match &mut self.0 {
			IntoIterRepr::Empty => None,
			IntoIterRepr::Finite(inner) => inner.next_back(),
		}
	}
}

/// The names CppNix interns when it starts, in order. Its attribute sets
/// iterate in symbol order, so these come first, before other names.
const CPPNIX_STATIC_SYMBOLS: &[&[u8]] = &[
	b"outPath",
	b"drvPath",
	b"type",
	b"meta",
	b"name",
	b"value",
	b"system",
	b"__overrides",
	b"outputs",
	b"outputName",
	b"__ignoreNulls",
	b"file",
	b"line",
	b"column",
	b"__functor",
	b"__toString",
	b"right",
	b"wrong",
	b"__structuredAttrs",
	b"__json",
	b"allowedReferences",
	b"allowedRequisites",
	b"disallowedReferences",
	b"disallowedRequisites",
	b"maxSize",
	b"maxClosureSize",
	b"builder",
	b"args",
	b"__contentAddressed",
	b"__impure",
	b"outputHash",
	b"outputHashAlgo",
	b"outputHashMode",
	b"recurseForDerivations",
	b"description",
	b"self",
	b"startSet",
	b"operator",
	b"key",
	b"path",
	b"prefix",
	b"outputSpecified",
	b"__sub",
	b"__lessThan",
	b"__mul",
	b"__div",
	b"or",
	b"__findFile",
	b"__nixPath",
	b"body",
];

/// An approximation of the order CppNix iterates an attribute set in,
/// which decides which failing attribute it reports: names it interns at
/// startup first, in that order, then the others by name. CppNix orders
/// the others by when it first parsed them.
pub(crate) fn cppnix_attribute_order(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
	let rank = |name: &[u8]| {
		CPPNIX_STATIC_SYMBOLS
			.iter()
			.position(|symbol| *symbol == name)
			.unwrap_or(CPPNIX_STATIC_SYMBOLS.len())
	};
	rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
}
