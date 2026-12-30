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
use std::hash::{BuildHasher as _, Hasher as _};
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
	names: Names,
	/// The place of each of `names` in the literal.
	order: Box<[usize]>,
	spans: Box<[Span]>,
	/// The spans in binding order, once a set derived from the literal copies
	/// them, unless one is too long to pack.
	packed: OnceCell<Option<PackedPositions>>,
}

impl LiteralLayout {
	/// The sorted names of `entries`, the names and values of the literal in
	/// source order, if they are the names of this layout. A name with a
	/// string context keeps it.
	#[inline]
	fn names_of(&self, entries: &[Value]) -> Option<Names> {
		let names = &self.names.names;
		if entries.len() != names.len() * 2 {
			return None;
		}
		let mut contexts = false;
		for (key, offset) in names.iter().zip(&self.order) {
			let Value::String(name) = &entries[offset * 2] else {
				return None;
			};
			if !name.ptr_eq(key) {
				if name != key {
					return None;
				}
				contexts |= name.has_context();
			}
		}
		if !contexts {
			return Some(self.names.clone());
		}
		let mut names = NameBuffer::with_capacity(self.order.len());
		for offset in &self.order {
			if let Value::String(name) = &entries[offset * 2] {
				names.0.push(name.clone());
			}
		}
		Some(names.finish())
	}

	fn packed(&self) -> Option<&PackedPositions> {
		self.packed
			.get_or_init(|| {
				let mut enclosing = *EMPTY_SPAN;
				let entries = self
					.order
					.iter()
					.map(|offset| PackedSpan::pack(Some(self.spans[*offset]), &mut enclosing))
					.collect::<Option<_>>()?;
				Some(PackedPositions { enclosing, entries })
			})
			.as_ref()
	}
}

/// Sets of up to this many bindings are searched for an interned name one
/// pointer after another, which reads no strings and needs no index.
const SCANNED: usize = 16;

/// The names of a flat set in lexical order. Sets rarely have names no other
/// set has, so equal lists share one, and with it one lookup index.
#[derive(Debug)]
pub(super) struct NameList {
	names: Box<[NixString]>,
	/// Whether every name is interned.
	interned: bool,
	/// Offsets by the hash of each name, built once lookups are frequent.
	index: OnceCell<hashbrown::HashTable<u32>>,
	/// Lookups before the index was built.
	lookups: Cell<u8>,
}

type Names = Rc<NameList>;

impl NameList {
	/// Append the names at `offsets` to `out`.
	#[inline]
	fn extend_into(&self, offsets: Range<usize>, out: &mut Vec<NixString>) {
		let names = &self.names[offsets];
		if !self.interned {
			out.extend_from_slice(names);
			return;
		}
		out.reserve(names.len());
		// SAFETY: an interned string is never freed and has no count of its
		// owners, so its clone is a plain copy. `out` has room for them.
		unsafe {
			out.as_mut_ptr()
				.add(out.len())
				.copy_from_nonoverlapping(names.as_ptr(), names.len());
			out.set_len(out.len() + names.len());
		}
	}

	fn build_index(&self) -> hashbrown::HashTable<u32> {
		let names = &self.names;
		let mut index = hashbrown::HashTable::with_capacity(names.len());
		for (offset, name) in names.iter().enumerate() {
			index.insert_unique(name.content_hash(), offset as u32, |offset| {
				names[*offset as usize].content_hash()
			});
		}
		index
	}
}

/// Recent allocations by the hash of their contents, for equal ones to share.
/// The module system builds the same few sets from different values over and
/// over. A new entry takes the slot of another with the same hash bits.
struct Recent<T>(Vec<Option<Entry<T>>>);

enum Entry<T> {
	/// A small allocation, kept so that sets which live briefly one after
	/// another also share it.
	Kept(Rc<T>),
	/// A large one, which goes away with its last set.
	Large(std::rc::Weak<T>),
}

/// The most bindings of a set whose names and positions are kept.
const KEPT: usize = 64;

/// Lists of more bindings than this are hashed by a sample of their entries,
/// as a match is compared in full. Their buffers are not kept for reuse.
const WHOLE: usize = 1 << 12;

impl<T> Entry<T> {
	fn new(value: &Rc<T>, bindings: usize) -> Self {
		if bindings <= KEPT {
			Entry::Kept(value.clone())
		} else {
			Entry::Large(Rc::downgrade(value))
		}
	}

	fn get(&self) -> Option<Rc<T>> {
		match self {
			Entry::Kept(value) => Some(value.clone()),
			Entry::Large(value) => value.upgrade(),
		}
	}
}

impl<T> Recent<T> {
	const SLOTS: usize = 1 << 14;

	const fn new() -> Self {
		Self(Vec::new())
	}

	/// The recent allocation with this hash that `matches`.
	#[inline]
	fn find(&self, hash: u64, matches: impl FnOnce(&T) -> bool) -> Option<Rc<T>> {
		let recent = self.0.get(hash as usize % Self::SLOTS)?.as_ref()?;
		match recent {
			Entry::Kept(value) => matches(value).then(|| value.clone()),
			Entry::Large(value) => value.upgrade().filter(|value| matches(value)),
		}
	}

	/// Add an allocation, and return the one it replaces for the caller to
	/// drop once the table is no longer borrowed.
	#[must_use]
	fn insert(&mut self, hash: u64, value: &Rc<T>, bindings: usize) -> Option<Entry<T>> {
		if self.0.is_empty() {
			self.0.resize_with(Self::SLOTS, Default::default);
		}
		self.0[hash as usize % Self::SLOTS].replace(Entry::new(value, bindings))
	}
}

thread_local! {
	static RECENT_NAMES: std::cell::RefCell<Recent<NameList>> =
		const { std::cell::RefCell::new(Recent::new()) };
	static RECENT_POSITIONS: std::cell::RefCell<Recent<PackedPositions>> =
		const { std::cell::RefCell::new(Recent::new()) };
	/// The buffer in which the names of the last set were collected.
	static SPARE_NAMES: Cell<Vec<NixString>> = const { Cell::new(Vec::new()) };
}

/// Names of one set, collected in lexical order.
struct NameBuffer(Vec<NixString>);

impl NameBuffer {
	fn with_capacity(capacity: usize) -> Self {
		let mut names = SPARE_NAMES.take();
		names.reserve(capacity);
		Self(names)
	}

	/// The list of these names, shared with recent sets that have the same.
	fn finish(self) -> Names {
		let mut names = self.0;
		// Names of attributes are nearly always interned, so equal lists have
		// equal addresses. Others only miss the chance to share.
		let mut hasher = rustc_hash::FxHasher::default();
		hasher.write_usize(names.len());
		let step = if names.len() > WHOLE { 16 } else { 1 };
		for name in names.iter().step_by(step) {
			hasher.write_usize(name.address());
		}
		let hash = hasher.finish();
		let same = |list: &NameList| {
			list.names.len() == names.len()
				&& list.names.iter().zip(&names).all(|(a, b)| a.ptr_eq(b))
		};
		let found = RECENT_NAMES.with_borrow(|recent| recent.find(hash, same));
		let list = found.unwrap_or_else(|| {
			let interned = names.iter().all(NixString::is_interned);
			let list = Rc::new(NameList {
				// A wide list takes the buffer, unless much of it is unused.
				names: if names.len() > WHOLE && names.capacity() - names.len() < names.len() / 8 {
					std::mem::take(&mut names).into_boxed_slice()
				} else {
					names.drain(..).collect()
				},
				interned,
				index: OnceCell::new(),
				lookups: Cell::new(0),
			});
			let len = list.names.len();
			drop(RECENT_NAMES.with_borrow_mut(|recent| recent.insert(hash, &list, len)));
			list
		});
		if names.capacity() <= WHOLE {
			names.clear();
			SPARE_NAMES.set(names);
		}
		list
	}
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

/// Which operand of a merge a run of bindings comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
	Left,
	Right,
	/// Names in both operands, whose bindings the right one overrides.
	Both,
}

/// How the bindings of two sets merge in lexical order, the right one taking
/// precedence. This depends only on their names.
struct MergeOrder {
	/// The lists of names merged. While these exist no other list can have
	/// their addresses.
	left: std::rc::Weak<NameList>,
	right: std::rc::Weak<NameList>,
	/// The names of the result.
	names: Entry<NameList>,
	/// The runs of bindings of the result. Together they cover each binding of
	/// either operand once, in order.
	runs: Box<[(Origin, u32)]>,
}

thread_local! {
	/// Recent merges by the addresses of their lists of names, since the same
	/// lists are merged over and over.
	static RECENT_MERGES: std::cell::RefCell<Vec<Option<Rc<MergeOrder>>>> =
		const { std::cell::RefCell::new(Vec::new()) };
}

impl MergeOrder {
	const SLOTS: usize = 1 << 14;

	/// Merges of more runs than this are not remembered.
	const MOST_RUNS: usize = 256;

	/// How sets with these names merge, and the names of the result.
	fn of(left: &Names, right: &Names) -> (Rc<Self>, Names) {
		let mut hasher = rustc_hash::FxHasher::default();
		hasher.write_usize(Rc::as_ptr(left).addr());
		hasher.write_usize(Rc::as_ptr(right).addr());
		let slot = hasher.finish() as usize % Self::SLOTS;
		let recent = RECENT_MERGES.with_borrow(|recent| {
			let order = recent.get(slot)?.as_ref()?;
			let same = std::ptr::eq(order.left.as_ptr(), Rc::as_ptr(left))
				&& std::ptr::eq(order.right.as_ptr(), Rc::as_ptr(right));
			Some((order.clone(), same.then(|| order.names.get())??))
		});
		if let Some(recent) = recent {
			return recent;
		}
		let runs = Self::compare(&left.names, &right.names);
		let names = Self::names(left, right, &runs);
		let order = Rc::new(Self {
			left: Rc::downgrade(left),
			right: Rc::downgrade(right),
			names: Entry::new(&names, names.names.len()),
			runs: runs.into_boxed_slice(),
		});
		if order.runs.len() <= Self::MOST_RUNS {
			let replaced = RECENT_MERGES.with_borrow_mut(|recent| {
				if recent.is_empty() {
					recent.resize_with(Self::SLOTS, Default::default);
				}
				recent[slot].replace(order.clone())
			});
			drop(replaced);
		}
		(order, names)
	}

	/// The positions of the result, where each binding keeps the one it has in
	/// the operand it comes from. Operands are given with their lengths.
	fn positions(
		&self,
		(left, lefts): (&Option<SetPositions>, usize),
		(right, rights): (&Option<SetPositions>, usize),
		len: usize,
	) -> Option<SetPositions> {
		if left.is_none() && right.is_none() {
			return None;
		}
		let mut spans = PositionList::with_capacity(len);
		let (mut l, mut r) = (0, 0);
		for (origin, len) in &self.runs {
			let len = *len as usize;
			let (pos, offsets, of) = if *origin == Origin::Left {
				(left, l..l + len, lefts)
			} else {
				(right, r..r + len, rights)
			};
			match pos {
				Some(pos) => pos.extend_into(
					offsets,
					of,
					|_| unreachable!("positions by name were resolved"),
					&mut spans,
				),
				None => offsets.for_each(|_| spans.push(None)),
			}
			if *origin != Origin::Right {
				l += len;
			}
			if *origin != Origin::Left {
				r += len;
			}
		}
		spans.finish()
	}

	/// The names that `runs` of two lists produce.
	fn names(left: &Names, right: &Names, runs: &[(Origin, u32)]) -> Names {
		if runs.iter().all(|(origin, _)| *origin != Origin::Left) {
			return right.clone();
		}
		let mut names = NameBuffer::with_capacity(runs.iter().map(|(_, len)| *len as usize).sum());
		let (mut l, mut r) = (0, 0);
		for (origin, len) in runs {
			let len = *len as usize;
			if *origin == Origin::Left {
				left.extend_into(l..l + len, &mut names.0);
				l += len;
				continue;
			}
			right.extend_into(r..r + len, &mut names.0);
			r += len;
			if *origin == Origin::Both {
				l += len;
			}
		}
		names.finish()
	}

	/// The runs of two sorted lists of names.
	#[inline(never)]
	fn compare(a: &[NixString], b: &[NixString]) -> Vec<(Origin, u32)> {
		let (lefts, rights) = (a.len(), b.len());
		let mut runs = Vec::new();
		let mut push = |origin: Origin, len: usize| {
			let len = u32::try_from(len).expect("fewer than 2^32 attributes");
			runs.push((origin, len));
		};
		// With a few overrides of a large set, or a large set over a few names,
		// not every key of the large one may be compared.
		let search_left = lefts > rights.saturating_mul(8);
		let search_right = rights > lefts.saturating_mul(8);
		let (mut l, mut r) = (0, 0);
		while l < lefts && r < rights {
			let (left, right) = (&a[l], &b[r]);
			if left.ptr_eq(right) {
				let same = |(a, b): &(&NixString, &NixString)| a.ptr_eq(b);
				let run = a[l..].iter().zip(&b[r..]).take_while(same).count();
				push(Origin::Both, run);
				l += run;
				r += run;
				continue;
			}
			match left.cmp(right) {
				std::cmp::Ordering::Less => {
					let run = Self::run_before(&a[l..], right, search_left);
					push(Origin::Left, run);
					l += run;
				}
				std::cmp::Ordering::Greater => {
					let run = Self::run_before(&b[r..], left, search_right);
					push(Origin::Right, run);
					r += run;
				}
				std::cmp::Ordering::Equal => {
					push(Origin::Both, 1);
					l += 1;
					r += 1;
				}
			}
		}
		if l < lefts {
			push(Origin::Left, lefts - l);
		}
		if r < rights {
			push(Origin::Right, rights - r);
		}
		runs
	}

	/// How many of `names` come before `end`, where the first one does.
	#[inline(always)]
	fn run_before(names: &[NixString], end: &NixString, search: bool) -> usize {
		let rest = &names[1..];
		let before = |name: &NixString| name < end;
		1 + if search {
			rest.partition_point(before)
		} else {
			rest.iter()
				.position(|name| !before(name))
				.unwrap_or(rest.len())
		}
	}
}

/// The values of an operand of a merge. Those of a set nothing else owns are
/// moved into the result, which saves counting an owner up for the copy and
/// down for the original.
struct Operand {
	values: OperandValues,
	/// The number of values already taken or skipped.
	at: usize,
}

enum OperandValues {
	/// Storage whose length was set to zero, and the number of values in it.
	/// It frees no value itself, so those not used when a panic unwinds leak.
	Owned(Vec<Value>, usize),
	Shared(Rc<AttrsRep>),
}

impl Operand {
	/// The values of a flat, nonempty set, and its positions.
	fn new(set: NixAttrs) -> (Self, Option<SetPositions>) {
		match Rc::try_unwrap(set.into_rep()) {
			Ok(AttrsRep::Map { values, pos, .. }) => (Self::owned(values.into_vec()), pos),
			Ok(AttrsRep::KV { name, value }) => (Self::pair(name, value), None),
			Ok(_) => unreachable!("empty and layered updates are handled separately"),
			Err(rep) => match rep.as_ref() {
				AttrsRep::KV { name, value } => (Self::pair(name.clone(), value.clone()), None),
				AttrsRep::Map { pos, .. } => {
					let pos = pos.clone();
					let values = OperandValues::Shared(rep);
					(Self { values, at: 0 }, pos)
				}
				_ => unreachable!("empty and layered updates are handled separately"),
			},
		}
	}

	fn pair(name: Value, value: Value) -> Self {
		Self::owned(vec![name, value])
	}

	fn owned(mut values: Vec<Value>) -> Self {
		let len = values.len();
		// SAFETY: zero elements need no initialization.
		unsafe { values.set_len(0) };
		let values = OperandValues::Owned(values, len);
		Self { values, at: 0 }
	}

	/// Append the next `len` values to `out`.
	#[inline]
	fn take(&mut self, len: usize, out: &mut Vec<Value>) {
		let start = self.at;
		self.at += len;
		out.reserve(len);
		match &self.values {
			OperandValues::Shared(rep) => {
				let values = &rep.values()[start..self.at];
				for (value, slot) in values.iter().zip(out.spare_capacity_mut()) {
					value.share_into(slot);
				}
				// SAFETY: `out` has room for them, so each was cloned.
				unsafe { out.set_len(out.len() + len) };
			}
			OperandValues::Owned(values, total) => {
				assert!(self.at <= *total);
				// SAFETY: these values exist, `out` has room for them, and
				// `at` only grows, so nothing uses them here again.
				unsafe {
					out.as_mut_ptr()
						.add(out.len())
						.copy_from_nonoverlapping(values.as_ptr().add(start), len);
					out.set_len(out.len() + len);
				}
			}
		}
	}

	/// Pass over the next `len` values, which do not reach the result.
	#[inline]
	fn skip(&mut self, len: usize) {
		let start = self.at;
		self.at += len;
		if let OperandValues::Owned(values, total) = &mut self.values {
			assert!(self.at <= *total);
			// SAFETY: as for `take`.
			unsafe {
				let skipped = values.as_mut_ptr().add(start);
				std::ptr::slice_from_raw_parts_mut(skipped, len).drop_in_place();
			}
		}
	}
}

thread_local! {
	// Interned names belong to one thread. These are leaked, as every interned
	// string is, so that iterators can lend them for any lifetime.
	static KV_NAMES: [&'static NixString; 2] =
		["name", "value"].map(|name| &*Box::leak(Box::new(name.into())));

	/// Both names, for uses that need a [`AttrsRep::KV`] set's as a list.
	static KV_LIST: Names = {
		let mut names = NameBuffer::with_capacity(2);
		names.0.extend([name_key().clone(), value_key().clone()]);
		names.finish()
	};
}

fn kv_list() -> Names {
	KV_LIST.with(Rc::clone)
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

	/// The memory of `spans`, to hash and compare them.
	fn bytes(spans: &[Self]) -> &[u8] {
		const { assert!(size_of::<Pos>() + 1 == size_of::<PackedSpan>()) };
		// SAFETY: the type has no padding, as asserted: it is packed, and a
		// `Pos` is a single integer. Any byte is a valid `u8`.
		unsafe { std::slice::from_raw_parts(spans.as_ptr().cast(), size_of_val(spans)) }
	}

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
				let bytes = PackedSpan::bytes(&self.packed);
				let mut hasher = rustc_hash::FxHasher::default();
				if self.packed.len() > WHOLE {
					bytes
						.chunks(64)
						.step_by(16)
						.for_each(|part| hasher.write(part));
				} else {
					hasher.write(bytes);
				}
				let hash = hasher.finish();
				let same = |positions: &PackedPositions| {
					positions.enclosing == self.enclosing
						&& PackedSpan::bytes(&positions.entries) == bytes
				};
				let found = RECENT_POSITIONS.with_borrow(|recent| recent.find(hash, same));
				SetPositions::Packed(found.unwrap_or_else(|| {
					let made = Rc::new(PackedPositions {
						enclosing: self.enclosing,
						entries: self.packed.as_slice().into(),
					});
					let len = made.entries.len();
					drop(
						RECENT_POSITIONS.with_borrow_mut(|recent| recent.insert(hash, &made, len)),
					);
					made
				}))
			});
		if self.packed.capacity() <= WHOLE {
			self.packed.clear();
			SPARE_POSITIONS.set(self.packed);
		}
		positions
	}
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
				if let Some(layout) = pos.layout.as_ref().filter(|l| l.order.len() == len) {
					if let Some(packed) = layout.packed() {
						return out.extend_packed(packed, offsets);
					}
					for offset in &layout.order[offsets] {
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

#[derive(Clone, Debug, Default)]
pub(super) enum AttrsRep {
	#[default]
	Empty,

	Map {
		/// Unique names in lexical order.
		names: Names,
		/// The value of each name, at the same offset.
		values: Box<[Value]>,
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

/// The least number of bindings of a set whose origin diagnostics record.
#[cfg(feature = "eval-diagnostics")]
const WIDE: usize = 4096;

#[cfg(feature = "eval-diagnostics")]
thread_local! {
	/// How each wide set was made, by the address of its bindings. A new set
	/// at the address of a freed one replaces its entry.
	static ORIGINS: std::cell::RefCell<FxHashMap<usize, String>> = Default::default();
}

impl NixAttrs {
	/// Record how a flat set was made, if it is wide.
	#[cfg(feature = "eval-diagnostics")]
	fn from_origin(self, origin: impl FnOnce() -> String) -> Self {
		let values = self.0.values();
		if values.len() >= WIDE {
			let address = values.as_ptr().addr();
			ORIGINS.with_borrow_mut(|origins| origins.insert(address, origin()));
		}
		self
	}
}

/// What the ownership census reports about a flat set besides its values.
#[cfg(feature = "eval-diagnostics")]
pub(super) struct SetCensus {
	/// Equal for sets with the same names, as far as interning tells.
	pub(super) names: u64,
	/// How a wide set was made and which tables it has.
	pub(super) wide: Option<String>,
}

#[cfg(feature = "eval-diagnostics")]
impl AttrsRep {
	/// Visit the allocations of this set, except for its header and the values
	/// themselves. Those that sets share have an address.
	pub(super) fn census(
		&self,
		visit: &mut dyn FnMut(Option<usize>, &'static str, usize),
	) -> Option<SetCensus> {
		let AttrsRep::Map { names, values, pos } = self else {
			return None;
		};
		let kind = match values.len() {
			0 => "bindings_0",
			1 => "bindings_1",
			2..=4 => "bindings_2-4",
			5..=16 => "bindings_5-16",
			17..=64 => "bindings_17-64",
			65..=4095 => "bindings_65-4095",
			_ => "bindings_4096+",
		};
		visit(None, kind, std::mem::size_of_val::<[Value]>(values));
		let address = Rc::as_ptr(names).addr();
		let header = 16 + std::mem::size_of::<NameList>();
		visit(Some(address), "names_header", header);
		let bytes = std::mem::size_of_val::<[NixString]>(&names.names);
		visit(Some(address + 1), "names", bytes);
		let index = names.index.get();
		if let Some(index) = index {
			let kind = if values.len() < WIDE {
				"index_below_4096"
			} else {
				"index_4096+"
			};
			visit(Some(address + 2), kind, index.allocation_size());
		}
		let position = match pos {
			None => "none",
			Some(SetPositions::Packed(pos)) => {
				let address = Rc::as_ptr(pos).addr();
				let header = 16 + std::mem::size_of::<PackedPositions>();
				visit(Some(address), "positions_header", header);
				let kind = if values.len() < WIDE {
					"positions_below_4096"
				} else {
					"positions_4096+"
				};
				visit(
					Some(address + 1),
					kind,
					std::mem::size_of_val::<[PackedSpan]>(&pos.entries),
				);
				"packed"
			}
			Some(SetPositions::Wide(pos)) => {
				visit(
					Some(Rc::as_ptr(pos).cast::<()>().addr()),
					"positions_unpacked",
					16 + std::mem::size_of_val::<[Option<Span>]>(pos),
				);
				"unpacked"
			}
			Some(SetPositions::Named(pos)) => {
				let address = Rc::as_ptr(pos).addr();
				let mut parts = vec![
					16 + std::mem::size_of::<LiteralAttrs>(),
					super::table_bytes::<(NixString, Span)>(pos.positions.capacity()),
				];
				if let Some(layout) = &pos.layout {
					parts.push(std::mem::size_of::<LiteralLayout>());
					parts.push(std::mem::size_of_val::<[usize]>(&layout.order));
					parts.push(std::mem::size_of_val::<[Span]>(&layout.spans));
				}
				for (part, bytes) in parts.into_iter().enumerate() {
					visit(Some(address + part), "literal_layout", bytes);
				}
				"named"
			}
		};
		let mut hasher = rustc_hash::FxHasher::default();
		for name in &names.names {
			hasher.write_usize(name.address());
		}
		let wide = (values.len() >= WIDE).then(|| {
			let address = values.as_ptr().addr();
			let origin = ORIGINS.with_borrow(|origins| origins.get(&address).cloned());
			format!(
				"{} index={} positions={position}",
				origin.as_deref().unwrap_or("other"),
				index.is_some(),
			)
		});
		Some(SetCensus {
			names: hasher.finish(),
			wide,
		})
	}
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

			AttrsRep::Map { values, .. } => self.offset(key).map(|offset| &values[offset]),

			AttrsRep::Layered { base, top, .. } => top.0.select(key).or_else(|| base.0.select(key)),
		}
	}

	/// The number of distinct names in a `Layered` set.
	fn layered_len(&self) -> usize {
		let AttrsRep::Layered { base, top, len } = self else {
			return 0;
		};
		if len.get() == usize::MAX {
			let names = base.0.names();
			let (mut start, mut shared) = (0, 0);
			for key in top.0.names() {
				start += names[start..].partition_point(|name| name < key);
				if names.get(start).is_some_and(|name| name == key) {
					shared += 1;
					start += 1;
				}
			}
			len.set(names.len() + top.len() - shared);
		}
		len.get()
	}

	/// The names of a flat `Map`, in order.
	#[inline]
	fn names(&self) -> &[NixString] {
		match self {
			AttrsRep::Map { names, .. } => &names.names,
			_ => &[],
		}
	}

	/// The values of a flat `Map`, in the order of its names.
	#[inline]
	fn values(&self) -> &[Value] {
		match self {
			AttrsRep::Map { values, .. } => values,
			_ => &[],
		}
	}

	/// The bindings of a flat `Map`, in order.
	pub(super) fn bindings(&self) -> FlatIter<'_> {
		FlatIter {
			names: self.names().iter(),
			values: self.values().iter(),
		}
	}

	/// [`select`](Self::select) by a string, which is faster if it is interned.
	#[inline]
	fn select_name(&self, key: &NixString) -> Option<&Value> {
		match self {
			AttrsRep::Map { values, .. } => self.offset_of(key).map(|offset| &values[offset]),
			AttrsRep::Layered { base, top, .. } => {
				top.0.select_name(key).or_else(|| base.0.select_name(key))
			}
			_ => self.select(key.as_bstr()),
		}
	}

	/// The offset of `key` among the bindings of a `Map`.
	#[inline]
	fn offset_of(&self, key: &NixString) -> Option<usize> {
		let names = self.names();
		if names.len() <= SCANNED && key.is_interned() {
			let mut all_interned = true;
			for (offset, name) in names.iter().enumerate() {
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
		let AttrsRep::Map { names: list, .. } = self else {
			return None;
		};
		let names = &*list.names;
		if names.len() < 4 {
			return names.iter().position(equal);
		}
		if u32::try_from(names.len()).is_err() {
			return names.binary_search_by(compare).ok();
		}
		// An update often produces a wide set from which just one or two
		// bindings are selected. Binary search avoids building a full hash
		// index in that case.
		let index = match list.index.get() {
			Some(index) => index,
			None if list.lookups.get() < 4 => {
				list.lookups.set(list.lookups.get() + 1);
				return names.binary_search_by(compare).ok();
			}
			None => list.index.get_or_init(|| list.build_index()),
		};
		index
			.find(hash(), |offset| equal(&names[*offset as usize]))
			.map(|offset| *offset as usize)
	}

	/// The position of the binding at `offset`.
	fn position_at(&self, offset: usize) -> Option<Span> {
		match self {
			AttrsRep::Map {
				names,
				pos: Some(SetPositions::Named(pos)),
				..
			} => {
				if let Some(layout) = &pos.layout
					&& layout.order.len() == names.names.len()
				{
					// Literal layouts retain source-order spans and a sorted
					// permutation, so merging need not hash every binding name.
					return Some(layout.spans[layout.order[offset]]);
				}
				pos.positions.get(names.names[offset].as_bstr()).copied()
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
		#[cfg(feature = "eval-memory-marks")]
		crate::memory_marks::set_created();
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
			names: NameBuffer::with_capacity(0).finish(),
			values: Box::new([]),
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
			(AttrsRep::Map { values: left, .. }, AttrsRep::Map { values: right, .. })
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

	/// The names of a set that is neither empty nor layered.
	fn name_list(&self) -> Names {
		match self.0.as_ref() {
			AttrsRep::Map { names, .. } => names.clone(),
			AttrsRep::KV { .. } => kv_list(),
			_ => unreachable!("empty and layered updates are handled separately"),
		}
	}

	/// Merge two sets that are neither empty nor layered into one flat set.
	fn update_flat(self, other: Self) -> Self {
		let (lefts, rights) = (self.len(), other.len());
		let (order, names) = MergeOrder::of(&self.name_list(), &other.name_list());
		let len = names.names.len();
		// As many bindings as the right operand has means the same names at the
		// same offsets, each with the position it has there.
		let covered = len == rights;
		// Named positions of a set that lacks a name of its literal go by name.
		// They are resolved first, since merging moves the bindings.
		let (left_spans, right_spans) = if covered {
			(None, None)
		} else {
			(self.offset_positions(), other.offset_positions())
		};
		let (mut left, left_pos) = Operand::new(self);
		let (mut right, right_pos) = Operand::new(other);
		let mut values = Vec::with_capacity(len);
		for (origin, len) in &order.runs {
			let len = *len as usize;
			match origin {
				Origin::Left => left.take(len, &mut values),
				Origin::Right => right.take(len, &mut values),
				Origin::Both => {
					left.skip(len);
					right.take(len, &mut values);
				}
			}
		}
		let pos = if covered {
			right_pos
		} else {
			let left_pos = left_spans.or(left_pos);
			let right_pos = right_spans.or(right_pos);
			order.positions((&left_pos, lefts), (&right_pos, rights), len)
		};
		let values = values.into_boxed_slice();
		let set = NixAttrs::from(AttrsRep::Map { names, values, pos });
		#[cfg(feature = "eval-diagnostics")]
		let set = set.from_origin(|| {
			let shape = |len: usize, other: usize| match () {
				_ if layers_over(len, other) => "wide",
				_ if layers_over(other, len) => "small",
				_ => "similar",
			};
			format!("{} // {}", shape(lefts, rights), shape(rights, lefts))
		});
		set
	}

	/// The positions of this set by offset, if it has them by name only.
	fn offset_positions(&self) -> Option<SetPositions> {
		let AttrsRep::Map {
			names,
			pos: Some(pos @ SetPositions::Named(named)),
			..
		} = self.0.as_ref()
		else {
			return None;
		};
		if matches!(&named.layout, Some(layout) if layout.order.len() == names.names.len()) {
			return None;
		}
		let names = &names.names;
		let mut spans = PositionList::with_capacity(names.len());
		pos.extend_into(0..names.len(), names.len(), |i| &names[i], &mut spans);
		spans.finish()
	}

	/// Return the number of key-value entries in an attrset.
	pub fn len(&self) -> usize {
		match self.0.as_ref() {
			AttrsRep::Map { values, .. } => values.len(),
			AttrsRep::Empty => 0,
			AttrsRep::KV { .. } => 2,
			AttrsRep::Layered { .. } => self.0.layered_len(),
		}
	}

	pub fn is_empty(&self) -> bool {
		match self.0.as_ref() {
			AttrsRep::Map { values, .. } => values.is_empty(),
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
			AttrsRep::Map { names, values, .. } => {
				KeyValue::Map(names.names.iter().zip(values.iter()))
			}
			AttrsRep::Empty => KeyValue::Empty,

			AttrsRep::KV { name, value } => KeyValue::KV {
				name,
				value,
				at: IterKV::default(),
			},

			rep @ AttrsRep::Layered { base, top, .. } => KeyValue::Layered {
				base: base.0.bindings(),
				top: top.0.bindings(),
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
			AttrsRep::Map { names, .. } => KeysInner::Map(names.names.iter()),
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
			&& layout.spans.as_ref() == spans
			&& let Some(names) = layout.names_of(&stack_slice)
		{
			// This exact key layout already passed duplicate/name validation.
			// Its cached permutation constructs the sorted bindings directly.
			let values = layout
				.order
				.iter()
				.map(|offset| std::mem::replace(&mut stack_slice[offset * 2 + 1], Value::Null))
				.collect();
			return Ok(Ok(Self::from_literal(names, values, cached)));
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
					let order = keys.iter().map(|(_, offset)| *offset).collect();
					let mut names = NameBuffer::with_capacity(count);
					names.0.extend(keys.into_iter().map(|(name, _)| name));
					Box::new(LiteralLayout {
						names: names.finish(),
						order,
						spans: layout_spans.expect("cached literal spans"),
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
		if let Some(cached) = cache.get()
			&& let Some(layout) = &cached.layout
			&& let Some(names) = layout.names_of(&stack[start..])
		{
			debug_assert_eq!(layout.spans.as_ref(), spans);
			let mut values = Vec::with_capacity(count);
			for offset in &layout.order {
				let entry = start + offset * 2 + 1;
				values.push(std::mem::replace(&mut stack[entry], Value::Null));
			}
			// The names left there are dropped, and `null`s need no drop.
			stack.truncate(start);
			return Ok(Ok(Self::from_literal(names, values, cached)));
		}
		Self::construct_with_positions(count, stack.split_off(start), spans, Some(cache))
	}

	/// A set of the literal that `cached` belongs to.
	fn from_literal(names: Names, values: Vec<Value>, cached: &AttrPositions) -> Self {
		AttrsRep::Map {
			names,
			values: values.into_boxed_slice(),
			pos: Some(SetPositions::Named(cached.clone())),
		}
		.into()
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
			rep @ AttrsRep::Map { .. } => {
				for (offset, (key, value)) in rep.bindings().enumerate() {
					visit(key, value, rep.position_at(offset));
				}
			}
			AttrsRep::Layered { base, top, .. } => {
				let (low, high) = (base.0.as_ref(), top.0.as_ref());
				let (lows, highs) = (low.names(), high.names());
				let (low_values, high_values) = (low.values(), high.values());
				let (mut i, mut j) = (0, 0);
				while i < lows.len() || j < highs.len() {
					let order = match (lows.get(i), highs.get(j)) {
						(Some(lower), Some(higher)) => lower.cmp(higher),
						(Some(_), None) => std::cmp::Ordering::Less,
						_ => std::cmp::Ordering::Greater,
					};
					// A name in `top` has its position there.
					match order {
						std::cmp::Ordering::Less => {
							visit(&lows[i], &low_values[i], low.position_at(i));
							i += 1;
						}
						std::cmp::Ordering::Greater => {
							visit(&highs[j], &high_values[j], high.position_at(j));
							j += 1;
						}
						std::cmp::Ordering::Equal => {
							visit(&highs[j], &high_values[j], high.position_at(j));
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
			rep @ AttrsRep::Map { values, .. } => rep
				.offset_of(key)
				.map(|offset| (&values[offset], rep.position_at(offset))),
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
			Some(pos) => {
				let (names, values) = split_bindings(attrs);
				let pos = Some(pos);
				let set = NixAttrs::from(AttrsRep::Map { names, values, pos });
				#[cfg(feature = "eval-diagnostics")]
				let set = set.from_origin(|| "filtered or collected".to_owned());
				set
			}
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
	/// value. The result shares this set's names; it has no positions.
	pub(crate) fn map_values(&self, mut f: impl FnMut(&NixString, &Value) -> Value) -> NixAttrs {
		if self.is_empty() {
			return Self::empty();
		}
		let values = match self.0.as_ref() {
			AttrsRep::Map { names, values, .. } => {
				let names = names.names.iter();
				names
					.zip(values)
					.map(|(key, value)| f(key, value))
					.collect()
			}
			_ => self.iter().map(|(key, value)| f(key, value)).collect(),
		};
		let names = match self.0.as_ref() {
			AttrsRep::Map { names, .. } => names.clone(),
			AttrsRep::KV { .. } => kv_list(),
			_ => {
				let mut names = NameBuffer::with_capacity(self.len());
				names.0.extend(self.keys().cloned());
				names.finish()
			}
		};
		let pos = None;
		let set = NixAttrs::from(AttrsRep::Map { names, values, pos });
		#[cfg(feature = "eval-diagnostics")]
		let set = set.from_origin(|| "mapped".to_owned());
		set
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
		let (names, values) = split_bindings(attrs);
		let pos = pos.map(SetPositions::Named);
		let set = NixAttrs::from(AttrsRep::Map { names, values, pos });
		#[cfg(feature = "eval-diagnostics")]
		let set = set.from_origin(|| "literal or without positions".to_owned());
		set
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

/// The names and values of unique bindings in lexical order.
fn split_bindings(bindings: Vec<(NixString, Value)>) -> (Names, Box<[Value]>) {
	let mut names = NameBuffer::with_capacity(bindings.len());
	let mut values = Vec::with_capacity(bindings.len());
	for (name, value) in bindings {
		names.0.push(name);
		values.push(value);
	}
	(names.finish(), values.into_boxed_slice())
}

impl IntoIterator for NixAttrs {
	type Item = (NixString, Value);
	type IntoIter = OwnedAttrsIterator;

	fn into_iter(self) -> Self::IntoIter {
		match Rc::unwrap_or_clone(self.into_rep()) {
			AttrsRep::Empty => OwnedAttrsIterator::empty(),
			AttrsRep::KV { name, value } => OwnedAttrsIterator::new(kv_list(), vec![name, value]),
			AttrsRep::Map { names, values, .. } => {
				OwnedAttrsIterator::new(names, values.into_vec())
			}
			rep @ AttrsRep::Layered { .. } => {
				let set = NixAttrs::from(rep);
				let mut names = NameBuffer::with_capacity(set.len());
				let mut values = Vec::with_capacity(set.len());
				for (name, value) in set.iter() {
					names.0.push(name.clone());
					values.push(value.clone());
				}
				OwnedAttrsIterator::new(names.finish(), values)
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

/// The bindings of a flat set.
pub struct FlatIter<'a> {
	names: std::slice::Iter<'a, NixString>,
	values: std::slice::Iter<'a, Value>,
}

impl<'a> FlatIter<'a> {
	/// The name of the next binding.
	fn name(&self) -> Option<&'a NixString> {
		self.names.as_slice().first()
	}
}

impl<'a> Iterator for FlatIter<'a> {
	type Item = (&'a NixString, &'a Value);

	fn next(&mut self) -> Option<Self::Item> {
		Some((self.names.next()?, self.values.next()?))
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

	Map(std::iter::Zip<std::slice::Iter<'a, NixString>, std::slice::Iter<'a, Value>>),

	/// The bindings of `base` and `top` merged by name, `top` taking
	/// precedence.
	Layered {
		base: FlatIter<'a>,
		top: FlatIter<'a>,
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
			KeyValue::Map(inner) => inner.next(),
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
				let next = match (base.name(), top.name()) {
					(Some(low), Some(high)) => match low.cmp(high) {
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
				next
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
	Map(std::slice::Iter<'a, NixString>),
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
			KeysInner::Map(m) => m.next(),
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

/// An iterator over the bindings of a set, which owns its values.
pub struct OwnedAttrsIterator {
	/// The names of a set, unless it is empty.
	names: Option<Names>,
	/// The offsets of the bindings left.
	left: Range<usize>,
	values: std::vec::IntoIter<Value>,
}

impl OwnedAttrsIterator {
	fn new(names: Names, values: Vec<Value>) -> Self {
		Self {
			left: 0..values.len(),
			names: Some(names),
			values: values.into_iter(),
		}
	}

	fn empty() -> Self {
		Self {
			names: None,
			left: 0..0,
			values: Vec::new().into_iter(),
		}
	}

	fn name(&self, offset: usize) -> Option<NixString> {
		Some(self.names.as_ref()?.names[offset].clone())
	}
}

impl Iterator for OwnedAttrsIterator {
	type Item = (NixString, Value);

	fn size_hint(&self) -> (usize, Option<usize>) {
		self.values.size_hint()
	}

	fn next(&mut self) -> Option<Self::Item> {
		let value = self.values.next()?;
		let offset = self.left.next()?;
		Some((self.name(offset)?, value))
	}
}

impl ExactSizeIterator for OwnedAttrsIterator {}

impl DoubleEndedIterator for OwnedAttrsIterator {
	fn next_back(&mut self) -> Option<Self::Item> {
		let value = self.values.next_back()?;
		let offset = self.left.next_back()?;
		Some((self.name(offset)?, value))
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
