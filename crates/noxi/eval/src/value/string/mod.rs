//! This module implements Nix language strings.
//!
//! See [`NixString`] for more information about the internals of string values

use bstr::{BStr, BString, ByteSlice, Chars};
use rustc_hash::FxHasher;
use std::alloc::dealloc;
use std::alloc::{Layout, alloc, handle_alloc_error};
use std::borrow::{Borrow, Cow};
use std::cell::RefCell;
use std::fmt::{self, Debug, Display};
use std::hash::{Hash, Hasher};
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::ptr::NonNull;
use std::rc::Rc;
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde::de::{Deserializer, Visitor};

mod context;

pub use context::{NixContext, NixContextElement};

/// The start of every string allocation; the bytes of the string follow it.
///
/// A [`NixString`] is a thin pointer to this header, so the length lives in the
/// allocation. Rust would rather keep it in the pointer, hence the manual
/// layout below.
#[repr(C)]
struct Header {
	/// The number of owners of a counted string. Interned strings live forever
	/// and keep the hash of their bytes here instead.
	word: AtomicUsize,
	/// The string context, if any, which is never empty. It is shared, since a
	/// string usually passes its context on unchanged.
	context: Option<Rc<NixContext>>,
	/// The number of bytes in the string.
	length: usize,
}

/// Pointer tag of the strings in this thread's interner. Two of them are equal
/// only if they are the same string: [`NixString`] is neither `Send` nor
/// `Sync`, so strings of different interners never meet.
const INTERNED: usize = 1;

/// Pointer tag of the other strings that are never freed.
const LEAKED: usize = 2;

const TAGS: usize = INTERNED | LEAKED;

/// Every allocation has room for this many bytes, and zeros fill what a shorter
/// string leaves of them, so that comparisons can read them as one integer.
const PREFIX: usize = size_of::<u64>();

const _: () = assert!(align_of::<Header>() > TAGS && size_of::<Header>().is_multiple_of(PREFIX));

/// Process-wide setting for reclaiming context-free string storage.
///
/// Enabled unless `NOXI_RECLAIM_STRINGS=0` restores the original policy, which
/// shares uninterned context-free strings by pointer and never frees them.
/// Read once. The decision only affects *new* allocations: every pointer
/// records its own ownership mode in its tag. Interned strings are never
/// counted and stay immortal.
fn string_reclaim_enabled() -> bool {
	// 0: unread, 1: disabled, 2: enabled
	static MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
	match MODE.load(Ordering::Relaxed) {
		1 => false,
		2 => true,
		_ => {
			let enabled = std::env::var_os("NOXI_RECLAIM_STRINGS").is_none_or(|v| v != "0");
			MODE.store(if enabled { 2 } else { 1 }, Ordering::Relaxed);
			enabled
		}
	}
}

impl Header {
	/// The layout of a string of `length` bytes.
	fn layout(length: usize) -> Layout {
		size_of::<Header>()
			.checked_add(length.max(PREFIX))
			.and_then(|size| Layout::from_size_align(size, align_of::<Header>()).ok())
			.expect("string length overflow")
	}

	/// Allocate a string of `length` bytes. `fill` has to initialize all of the
	/// bytes at the pointer it receives.
	fn allocate(
		length: usize,
		word: usize,
		context: Option<Rc<NixContext>>,
		fill: impl FnOnce(*mut u8),
	) -> NonNull<Header> {
		let layout = Self::layout(length);
		// SAFETY: the layout is not empty, it has room for the header, `PREFIX`
		// bytes and the `length` bytes `fill` writes after the header.
		unsafe {
			let Some(header) = NonNull::new(alloc(layout).cast::<Header>()) else {
				handle_alloc_error(layout)
			};
			header.write(Header {
				word: AtomicUsize::new(word),
				context,
				length,
			});
			let data = header.add(1).cast::<u8>().as_ptr();
			data.cast::<u64>().write(0);
			fill(data);
			header
		}
	}
}

#[derive(Default)]
struct InternerInner {
	/// Each interned string with the order in which it was first interned.
	map: hashbrown::HashTable<(NixString, u32)>,
	/// Whether each string gets an allocation of its own all the same: see
	/// [`NixString::share_short`].
	separate: bool,
}

/// The hash of a string's bytes, as `BStr` and `[u8]` keys hash.
fn hash(contents: &[u8]) -> u64 {
	let mut hasher = FxHasher::default();
	contents.hash(&mut hasher);
	hasher.finish()
}

impl InternerInner {
	pub fn intern(&mut self, contents: &[u8]) -> NixString {
		let hashed = hash(contents);
		if let Some((string, _)) = self.map.find(hashed, |(s, _)| s.as_bytes() == contents) {
			if self.separate {
				return NixString::new_inner(contents, None);
			}
			return string.clone();
		}

		// Interned strings are never counted: they stay immortal and shared by pointer.
		let string = NixString::new_interned(contents, hashed);
		let order = u32::try_from(self.map.len()).unwrap_or(u32::MAX);
		self.map
			.insert_unique(hashed, (string.clone(), order), |(entry, _)| {
				entry.content_hash()
			});
		if self.separate {
			return NixString::new_inner(contents, None);
		}
		string
	}

	fn order(&self, contents: &[u8]) -> Option<u32> {
		self.map
			.find(hash(contents), |(s, _)| s.as_bytes() == contents)
			.map(|(_, order)| *order)
	}
}

#[derive(Default)]
struct Interner(RefCell<InternerInner>);

impl Interner {
	pub fn intern(&self, s: &[u8]) -> NixString {
		self.0.borrow_mut().intern(s)
	}

	fn order(&self, s: &[u8]) -> Option<u32> {
		self.0.borrow().order(s)
	}
}

thread_local! {
	static INTERNER: Interner = Interner::default();
}

/// Nix string values
///
/// # Internals
///
/// To keep values small and to avoid indirections, a [`NixString`] is a single
/// *thin* pointer to an allocation with a [`Header`] and the bytes of the
/// string, which need not be UTF-8. The string may have a
/// [context][NixContext].
///
/// The low bits of the pointer say who owns the allocation: without a tag it is
/// counted and freed by its last owner, with one it lives forever. Copying and
/// dropping a tagged string, as most attribute names are, touches no memory.
pub struct NixString(NonNull<Header>);

impl Drop for NixString {
	#[inline]
	fn drop(&mut self) {
		if self.tags() == 0 {
			self.release();
		}
	}
}

impl Clone for NixString {
	#[inline]
	fn clone(&self) -> Self {
		if self.tags() == 0 {
			let old = self.header().word.fetch_add(1, Ordering::Relaxed);
			if old > isize::MAX as usize {
				std::process::abort();
			}
		}
		Self(self.0)
	}
}

impl Debug for NixString {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if let Some(ctx) = self.context() {
			f.debug_struct("NixString")
				.field("context", ctx)
				.field("data", &self.as_bstr())
				.finish()
		} else {
			write!(f, "{:?}", self.as_bstr())
		}
	}
}

impl PartialEq for NixString {
	#[inline]
	fn eq(&self, other: &Self) -> bool {
		if self.0 == other.0 {
			return true;
		}
		if self.is_interned() && other.is_interned() {
			debug_assert_ne!(self.as_bytes(), other.as_bytes());
			return false;
		}
		self.as_bytes() == other.as_bytes()
	}
}

impl Eq for NixString {}

impl PartialEq<&[u8]> for NixString {
	fn eq(&self, other: &&[u8]) -> bool {
		**self == **other
	}
}

impl PartialEq<&str> for NixString {
	fn eq(&self, other: &&str) -> bool {
		**self == other.as_bytes()
	}
}

impl PartialOrd for NixString {
	fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(other))
	}
}

impl Ord for NixString {
	fn cmp(&self, other: &Self) -> std::cmp::Ordering {
		if self.0 == other.0 {
			return std::cmp::Ordering::Equal;
		}
		// Zeros fill the prefix of a short string, and no byte sorts before
		// them, so different prefixes already have the order of the strings.
		let (left, right) = (self.prefix(), other.prefix());
		if left != right {
			return left.cmp(&right);
		}
		self.as_bytes().cmp(other.as_bytes())
	}
}

macro_rules! from_bytes {
	($($source:ty),* $(,)?) => {$(
		impl From<$source> for NixString {
			fn from(value: $source) -> Self {
				Self::new(value.as_ref(), None)
			}
		}
	)*};
}

from_bytes!(
	Box<BStr>,
	BString,
	&BStr,
	&[u8],
	Vec<u8>,
	Box<[u8]>,
	&str,
	String,
);

impl From<Box<str>> for NixString {
	fn from(value: Box<str>) -> Self {
		Self::new(value.as_bytes(), None)
	}
}

impl<'a> From<&'a NixString> for &'a BStr {
	fn from(s: &'a NixString) -> Self {
		s.as_bstr()
	}
}

// No impl From<NixString> for String, that one quotes.

impl From<NixString> for BString {
	fn from(s: NixString) -> Self {
		s.as_bstr().to_owned()
	}
}

impl AsRef<[u8]> for NixString {
	fn as_ref(&self) -> &[u8] {
		self.as_bytes()
	}
}

impl Borrow<BStr> for NixString {
	fn borrow(&self) -> &BStr {
		self.as_bstr()
	}
}

impl Hash for NixString {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.as_bstr().hash(state)
	}
}

impl<'de> Deserialize<'de> for NixString {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: Deserializer<'de>,
	{
		struct StringVisitor;

		impl Visitor<'_> for StringVisitor {
			type Value = NixString;

			fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
				formatter.write_str("a valid Nix string")
			}

			fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(v.into())
			}

			fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
			where
				E: serde::de::Error,
			{
				Ok(v.into())
			}
		}

		deserializer.deserialize_string(StringVisitor)
	}
}

impl Deref for NixString {
	type Target = BStr;

	fn deref(&self) -> &Self::Target {
		self.as_bstr()
	}
}

#[cfg(feature = "arbitrary")]
mod arbitrary {
	use super::*;
	use proptest::prelude::{Arbitrary, any_with};
	use proptest::strategy::{BoxedStrategy, Strategy};

	impl Arbitrary for NixString {
		type Parameters = <String as Arbitrary>::Parameters;

		type Strategy = BoxedStrategy<Self>;

		fn arbitrary_with(args: Self::Parameters) -> Self::Strategy {
			any_with::<String>(args).prop_map(Self::from).boxed()
		}
	}
}

/// Set non-scientifically. TODO(aspen): think more about what this should be
const INTERN_THRESHOLD: usize = 32;

impl NixString {
	#[inline]
	fn tags(&self) -> usize {
		self.0.addr().get() & TAGS
	}

	/// Whether this is the interner's own string for its bytes.
	#[inline]
	pub(crate) fn is_interned(&self) -> bool {
		self.0.addr().get() & INTERNED != 0
	}

	/// Whether both are the same allocation.
	#[inline]
	pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
		self.0 == other.0
	}

	#[inline]
	fn header_ptr(&self) -> NonNull<Header> {
		// SAFETY: the address of an allocation is not zero without its tag.
		self.0
			.map_addr(|addr| unsafe { NonZeroUsize::new_unchecked(addr.get() & !TAGS) })
	}

	#[inline]
	fn header(&self) -> &Header {
		// SAFETY: every string points at an initialized header, which lives at
		// least as long as this owner. It is only written to through
		// `header_mut`.
		unsafe { self.header_ptr().as_ref() }
	}

	/// The header of a string without other owners.
	fn header_mut(&mut self) -> &mut Header {
		debug_assert!(self.is_unique());
		// SAFETY: as for `header`, and no other owner can read it meanwhile.
		unsafe { self.header_ptr().as_mut() }
	}

	fn tagged(header: NonNull<Header>, tag: usize) -> Self {
		Self(header.map_addr(|addr| addr | tag))
	}

	/// The first bytes as an integer that orders like them.
	#[inline]
	fn prefix(&self) -> u64 {
		// SAFETY: `Header::allocate` initializes `PREFIX` bytes after the header,
		// which has the alignment of an integer and a size that keeps it.
		u64::from_be(unsafe { self.header_ptr().add(1).cast::<u64>().read() })
	}

	/// The hash of the bytes, which interned strings have at hand.
	#[inline]
	pub(crate) fn content_hash(&self) -> u64 {
		if self.is_interned() {
			return self.header().word.load(Ordering::Relaxed) as u64;
		}
		hash(self.as_bytes())
	}

	/// Give up one owner of a counted string.
	#[inline(never)]
	fn release(&mut self) {
		if self.header().word.fetch_sub(1, Ordering::Release) != 1 {
			return;
		}
		std::sync::atomic::fence(Ordering::Acquire);
		let header = self.header_ptr();
		// SAFETY: this was the last owner of the allocation, which
		// `Header::allocate` made with the layout for this length.
		unsafe {
			let layout = Header::layout(header.as_ref().length);
			header.drop_in_place();
			dealloc(header.as_ptr().cast(), layout);
		}
	}

	fn new(contents: &[u8], context: Option<Rc<NixContext>>) -> Self {
		debug_assert!(
			!context.as_deref().is_some_and(NixContext::is_empty),
			"BUG: initialized with empty context"
		);

		if contents.len() <= INTERN_THRESHOLD && context.is_none() {
			return INTERNER.with(|i| i.intern(contents));
		}

		Self::new_inner(contents, context)
	}

	/// The concatenation of `parts`, which have `length` bytes together.
	pub(crate) fn from_parts<'a>(
		parts: impl Iterator<Item = &'a [u8]>,
		length: usize,
		context: Option<Rc<NixContext>>,
	) -> Self {
		let fill = |data: *mut u8| {
			let mut end = 0;
			for part in parts {
				assert!(part.len() <= length - end, "BUG: parts exceed their length");
				// SAFETY: the callers below provide `length` bytes, and the
				// assertion keeps the part within them.
				unsafe {
					data.add(end)
						.copy_from_nonoverlapping(part.as_ptr(), part.len())
				};
				end += part.len();
			}
			assert_eq!(end, length, "BUG: parts fall short of their length");
		};
		if length <= INTERN_THRESHOLD && context.is_none() {
			let mut buffer = [0; INTERN_THRESHOLD];
			fill(buffer.as_mut_ptr());
			return Self::new(&buffer[..length], None);
		}
		Self::new_filled(length, context, string_reclaim_enabled(), fill)
	}

	/// The position of `contents` in this thread's order of first interning,
	/// or `None` for contents never interned. Attribute names are interned
	/// when they are parsed or created, so this approximates the creation
	/// order of CppNix's symbol table.
	pub fn intern_order(contents: &[u8]) -> Option<u32> {
		INTERNER.with(|i| i.order(contents))
	}

	fn new_inner(contents: &[u8], context: Option<Rc<NixContext>>) -> Self {
		Self::new_allocation(contents, context, string_reclaim_enabled())
	}

	/// Allocate a string with an explicit ownership mode. `counted` allocations
	/// are reference counted and reclaimed; others are never freed. Strings with
	/// context are always counted.
	fn new_allocation(contents: &[u8], context: Option<Rc<NixContext>>, counted: bool) -> Self {
		Self::new_filled(contents.len(), context, counted, |data| {
			// SAFETY: `data` has room for the bytes, in a new allocation.
			unsafe { data.copy_from_nonoverlapping(contents.as_ptr(), contents.len()) }
		})
	}

	fn new_filled(
		length: usize,
		context: Option<Rc<NixContext>>,
		counted: bool,
		fill: impl FnOnce(*mut u8),
	) -> Self {
		Self::record_allocation(length, context.is_some());
		let counted = counted || context.is_some();
		let header = Header::allocate(length, 1, context, fill);
		Self::tagged(header, if counted { 0 } else { LEAKED })
	}

	/// Allocate a string for the interner, given the hash of its bytes.
	fn new_interned(contents: &[u8], hash: u64) -> Self {
		Self::record_allocation(contents.len(), false);
		let header = Header::allocate(contents.len(), hash as usize, None, |data| {
			// SAFETY: `data` has room for the bytes, in a new allocation.
			unsafe { data.copy_from_nonoverlapping(contents.as_ptr(), contents.len()) }
		});
		Self::tagged(header, INTERNED)
	}

	#[cfg_attr(not(feature = "eval-diagnostics"), allow(unused_variables))]
	fn record_allocation(length: usize, has_context: bool) {
		#[cfg(feature = "eval-diagnostics")]
		if !has_context {
			crate::perf_counters::allocation(
				"string_allocated_without_context",
				Header::layout(length).size(),
			);
		}
	}

	pub fn new_inherit_context_from<T>(other: &NixString, new_contents: T) -> Self
	where
		NixString: From<T>,
	{
		Self::from(new_contents).with_context(other.header().context.clone())
	}

	pub fn new_context_from<T>(context: NixContext, contents: T) -> Self
	where
		NixString: From<T>,
	{
		Self::from(contents).with_context(Self::shared_context(context))
	}

	/// This string with `context` in place of its own.
	fn with_context(mut self, context: Option<Rc<NixContext>>) -> Self {
		if self.is_unique() {
			self.header_mut().context = context;
			return self;
		}
		Self::new(self.as_bytes(), context)
	}

	fn shared_context(context: NixContext) -> Option<Rc<NixContext>> {
		(!context.is_empty()).then(|| Rc::new(context))
	}

	/// Construct a string from bytes with the supplied dependency context.
	pub(crate) fn from_bytes_with_context(context: NixContext, contents: &[u8]) -> Self {
		Self::new(contents, Self::shared_context(context))
	}

	/// The union of the contexts of `strings`. It is shared with the first
	/// string that has a context if the others add nothing to it.
	pub(crate) fn union_context<'a>(
		strings: impl Iterator<Item = &'a NixString>,
	) -> Option<Rc<NixContext>> {
		let mut union: Option<Rc<NixContext>> = None;
		for context in strings.filter_map(|string| string.header().context.as_ref()) {
			match &mut union {
				None => union = Some(context.clone()),
				Some(union) => {
					if !Rc::ptr_eq(union, context) && !union.includes(context) {
						Rc::make_mut(union).merge(context);
					}
				}
			}
		}
		union
	}

	pub fn as_bstr(&self) -> &BStr {
		BStr::new(self.as_bytes())
	}

	/// Whether equal short strings made by this thread share an allocation,
	/// as they do at first. Without that, the address of a string tells which
	/// operation made it. They compare and order the same either way.
	pub(crate) fn share_short(share: bool) {
		INTERNER.with(|interner| interner.0.borrow_mut().separate = !share);
	}

	/// The address of the allocation. A string without context is shared
	/// rather than copied, so while it is alive this identifies it.
	pub(crate) fn address(&self) -> usize {
		self.header_ptr().addr().get()
	}

	#[inline]
	pub fn as_bytes(&self) -> &[u8] {
		let header = self.header_ptr();
		// SAFETY: `length` initialized bytes follow the header, and they are not
		// written to while the string has an owner.
		unsafe {
			slice::from_raw_parts(header.add(1).cast::<u8>().as_ptr(), header.as_ref().length)
		}
	}

	/// Returns a &str if the NixString is a valid UTF-8 string.
	pub fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
		std::str::from_utf8(self.as_bytes())
	}

	/// Return a displayable representation of the string as an
	/// identifier.
	///
	/// This is used when printing out strings used as e.g. attribute
	/// set keys, as those are only escaped in the presence of special
	/// characters.
	pub fn ident_str(&self) -> Cow<'_, str> {
		let escaped = match self.to_str_lossy() {
			Cow::Borrowed(s) => nix_escape_string(s),
			Cow::Owned(s) => nix_escape_string(&s).into_owned().into(),
		};
		match escaped {
			// A borrowed string is unchanged and can be returned as
			// is.
			Cow::Borrowed(_) => {
				if is_valid_nix_identifier(&escaped) && !is_keyword(&escaped) {
					escaped
				} else {
					Cow::Owned(format!("\"{escaped}\""))
				}
			}

			// An owned string has escapes, and needs the outer quotes
			// for display.
			Cow::Owned(s) => Cow::Owned(format!("\"{s}\"")),
		}
	}

	pub fn concat(&self, other: &Self) -> Self {
		Self::from_parts(
			[self.as_bytes(), other.as_bytes()].into_iter(),
			self.len() + other.len(),
			Self::union_context([self, other].into_iter()),
		)
	}

	#[inline]
	pub(crate) fn context(&self) -> Option<&NixContext> {
		self.header().context.as_deref()
	}

	/// Whether this handle is the only owner of its allocation.
	fn is_unique(&self) -> bool {
		self.tags() == 0 && self.header().word.load(Ordering::Acquire) == 1
	}

	/// Mutable access to the context, if there is one. What other owners of the
	/// string or of the context see stays as it is.
	pub(crate) fn context_mut(&mut self) -> Option<&mut NixContext> {
		self.context()?;
		if !self.is_unique() {
			*self = Self::new_inner(self.as_bytes(), self.header().context.clone());
		}
		self.header_mut().context.as_mut().map(Rc::make_mut)
	}

	/// Iterates over all context elements.
	/// See [context::NixContext::iter_plain], [context::NixContext::iter_derivation], [context::NixContext::iter_single_outputs].
	pub fn iter_context(&self) -> impl Iterator<Item = &NixContext> {
		self.context().into_iter()
	}

	/// Iterates over "plain" context elements, e.g. sources imported
	/// in the store without more information, i.e. `toFile` or coerced imported paths.
	/// It yields paths to the store.
	pub fn iter_ctx_plain(&self) -> impl Iterator<Item = &str> {
		self.iter_context().flat_map(|context| context.iter_plain())
	}

	/// Iterates over "full derivations" context elements, e.g. something
	/// referring to their `drvPath`, i.e. their full sources and binary closure.
	/// It yields derivation paths.
	pub fn iter_ctx_derivation(&self) -> impl Iterator<Item = &str> {
		self.iter_context()
			.flat_map(|context| context.iter_derivation())
	}

	/// Iterates over "single" context elements, e.g. single derived paths,
	/// or also known as the single output of a given derivation.
	/// The first element of the tuple is the output name
	/// and the second element is the derivation path.
	pub fn iter_ctx_single_outputs(&self) -> impl Iterator<Item = (&str, &str)> {
		self.iter_context()
			.flat_map(|context| context.iter_single_outputs())
	}

	/// CppNix's `forceStringNoCtx` failure for a string with context: the
	/// error names the context element its sorted context lists first.
	pub fn context_not_allowed(&self) -> Option<String> {
		self.context()?;
		let first = self
			.iter_context()
			.flat_map(|context| context.iter())
			.map(|element| match element {
				NixContextElement::Plain(path) => ((0, path.as_str(), ""), path.clone()),
				NixContextElement::Derivation(drv) => {
					((1, drv.as_str(), ""), format!("{drv} (deep)"))
				}
				NixContextElement::Single { name, derivation } => (
					(2, derivation.as_str(), name.as_str()),
					format!("{derivation}^{name}"),
				),
			})
			.min_by(|a, b| a.0.cmp(&b.0))?;
		Some(format!(
			"the string '{}' is not allowed to refer to a store path (such as '{}')",
			self.to_str_lossy(),
			first.1
		))
	}

	/// The allocations of a counted string, each with its address, for the
	/// ownership census. Interned strings are never freed and not included.
	#[cfg(feature = "eval-diagnostics")]
	pub(crate) fn storage(&self, visit: &mut dyn FnMut(usize, &'static str, usize)) {
		if self.is_interned() {
			return;
		}
		let kind = match self.context() {
			Some(_) => "string_with_context",
			None => "string",
		};
		visit(self.address(), kind, Header::layout(self.len()).size());
		if let Some(context) = &self.header().context {
			let address = Rc::as_ptr(context).addr();
			let [table, texts] = context.storage();
			visit(address, "context", 16 + size_of::<NixContext>());
			visit(address + 1, "context_table", table);
			visit(address + 2, "context_texts", texts);
		}
	}

	/// The strings in this thread's interner, their bytes and those of its
	/// table.
	#[cfg(feature = "eval-diagnostics")]
	pub(crate) fn interner_storage() -> [usize; 3] {
		INTERNER.with(|interner| {
			let interner = interner.0.borrow();
			let strings = interner.map.iter();
			let bytes = strings.map(|(name, _)| Header::layout(name.len()).size());
			[
				interner.map.len(),
				bytes.sum(),
				interner.map.allocation_size(),
			]
		})
	}

	/// Returns whether this Nix string possess a context or not.
	pub fn has_context(&self) -> bool {
		self.context().is_some()
	}

	/// This clears the context of the string, returning
	/// the removed dependency tracking information.
	pub fn take_context(&mut self) -> Option<Box<NixContext>> {
		self.context()?;
		#[cfg(feature = "eval-diagnostics")]
		crate::perf_counters::allocation(
			"string_cleared_context",
			Header::layout(self.len()).size(),
		);
		let context = if self.is_unique() {
			self.header_mut().context.take()
		} else {
			let context = self.header().context.clone();
			*self = Self::new_allocation(self.as_bytes(), None, true);
			context
		};
		context.map(|context| Box::new(Rc::unwrap_or_clone(context)))
	}

	/// This clears the context of that string, losing
	/// all dependency tracking information.
	pub fn clear_context(&mut self) {
		let _ = self.take_context();
	}

	pub fn chars(&self) -> Chars<'_> {
		self.as_bstr().chars()
	}
}

fn nix_escape_char(ch: char, next: Option<&char>) -> Option<&'static str> {
	match (ch, next) {
		('\\', _) => Some("\\\\"),
		('"', _) => Some("\\\""),
		('\n', _) => Some("\\n"),
		('\t', _) => Some("\\t"),
		('\r', _) => Some("\\r"),
		('$', Some('{')) => Some("\\$"),
		_ => None,
	}
}

/// Return true if this string is a keyword -- character strings
/// which lexically match the "identifier" production but are not
/// parsed as identifiers.  See also cppnix commit
/// b72bc4a972fe568744d98b89d63adcd504cb586c.
fn is_keyword(s: &str) -> bool {
	matches!(
		s,
		"if" | "then" | "else" | "assert" | "with" | "let" | "in" | "rec" | "inherit"
	)
}

/// Return true if this string can be used as an identifier in Nix.
fn is_valid_nix_identifier(s: &str) -> bool {
	// adapted from rnix-parser's tokenizer.rs
	let mut chars = s.chars();
	match chars.next() {
		Some('a'..='z' | 'A'..='Z' | '_') => (),
		_ => return false,
	}
	for c in chars {
		match c {
			'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' | '\'' => (),
			_ => return false,
		}
	}
	true
}

/// Escape a Nix string for display, as most user-visible representation
/// are escaped strings.
///
/// Note that this does not add the outer pair of surrounding quotes.
fn nix_escape_string(input: &str) -> Cow<'_, str> {
	let mut iter = input.char_indices().peekable();

	while let Some((i, c)) = iter.next() {
		if let Some(esc) = nix_escape_char(c, iter.peek().map(|(_, c)| c)) {
			let mut escaped = String::with_capacity(input.len());
			escaped.push_str(&input[..i]);
			escaped.push_str(esc);

			// In theory we calculate how many bytes it takes to represent `esc`
			// in UTF-8 and use that for the offset. It is, however, safe to
			// assume that to be 1, as all characters that can be escaped in a
			// Nix string are ASCII.
			let mut inner_iter = input[i + 1..].chars().peekable();
			while let Some(c) = inner_iter.next() {
				match nix_escape_char(c, inner_iter.peek()) {
					Some(esc) => escaped.push_str(esc),
					None => escaped.push(c),
				}
			}

			return Cow::Owned(escaped);
		}
	}

	Cow::Borrowed(input)
}

impl Display for NixString {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("\"")?;
		f.write_str(&nix_escape_string(&self.to_str_lossy()))?;
		f.write_str("\"")
	}
}

#[cfg(all(test, feature = "arbitrary"))]
mod tests {
	use test_strategy::proptest;

	use super::*;

	use crate::properties::{eq_laws, hash_laws, ord_laws};

	#[test]
	fn size() {
		assert_eq!(std::mem::size_of::<NixString>(), 8);
	}

	#[test]
	fn interning_preserves_entries_across_table_growth() {
		let mut interner = InternerInner::default();
		let strings: Vec<_> = (0..128)
			.map(|i| {
				let bytes = format!("symbol-{i}");
				let interned = interner.intern(bytes.as_bytes());
				(bytes, interned)
			})
			.collect();

		for (bytes, original) in strings {
			assert_eq!(interner.intern(bytes.as_bytes()).0, original.0, "{bytes}");
		}
	}

	fn refcount(s: &NixString) -> usize {
		s.header().word.load(Ordering::Relaxed)
	}

	fn plain_context() -> Rc<NixContext> {
		Rc::new(NixContextElement::Plain("/nix/store/x".into()).into())
	}

	#[test]
	fn counted_strings_share_and_release_storage() {
		let bytes = b"a string longer than the interning threshold";
		let s = NixString::new_allocation(bytes, None, true);
		assert_eq!(refcount(&s), 1);
		let alias = s.clone();
		assert_eq!(alias.0, s.0);
		assert_eq!(refcount(&s), 2);
		drop(alias);
		assert_eq!(refcount(&s), 1);
		assert_eq!(s.as_bytes(), bytes);
	}

	#[test]
	fn interned_strings_are_never_counted() {
		let mut interner = InternerInner::default();
		let s = interner.intern(b"short");
		assert!(s.is_interned());
		assert_eq!(s.content_hash(), hash(b"short"));
		assert_eq!(s.clone().0, s.0);
	}

	#[test]
	fn strings_with_context_share_until_one_changes() {
		let mut s = NixString::new_allocation(b"with context", Some(plain_context()), true);
		let mut copy = s.clone();
		assert_eq!(copy.0, s.0);
		assert_eq!(refcount(&copy), 2);
		copy.context_mut()
			.unwrap()
			.extend([NixContextElement::Plain("/nix/store/y".into())]);
		assert_eq!(copy.iter_ctx_plain().count(), 2);
		assert_eq!(s.iter_ctx_plain().count(), 1);
		let other = s.clone();
		assert_eq!(s.take_context().unwrap().iter_plain().count(), 1);
		assert!(!s.has_context());
		assert!(other.has_context());
		assert_eq!(copy, s);
	}

	#[proptest]
	fn order_is_that_of_the_bytes(a: Vec<u8>, b: Vec<u8>) {
		let (left, right) = (NixString::from(&a[..]), NixString::from(&b[..]));
		assert_eq!(left.cmp(&right), a.cmp(&b));
		assert_eq!(left == right, a == b);
	}

	#[test]
	fn zero_bytes_order_after_the_end_of_a_string() {
		let strings: Vec<NixString> = [&b""[..], b"\0", b"a", b"a\0", b"a\0\x01", b"a\x01"]
			.into_iter()
			.map(NixString::from)
			.collect();
		assert!(strings.is_sorted_by(|a, b| a < b));
	}

	#[test]
	fn counted_strings_stay_reclaimable_after_losing_context() {
		let mut s = NixString::new_allocation(b"with context", Some(plain_context()), true);
		assert!(s.take_context().is_some());
		let alias = s.clone();
		assert_eq!(alias.0, s.0);
		assert_eq!(refcount(&s), 2);
	}

	#[proptest]
	fn clone_strings(s: NixString) {
		drop(s.clone())
	}

	eq_laws!(NixString);
	hash_laws!(NixString);
	ord_laws!(NixString);
}
