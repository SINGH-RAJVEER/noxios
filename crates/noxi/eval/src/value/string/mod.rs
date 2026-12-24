//! This module implements Nix language strings.
//!
//! See [`NixString`] for more information about the internals of string values

use bstr::{BStr, BString, ByteSlice, Chars};
#[cfg(feature = "no_leak")]
use rustc_hash::FxHashSet;
use rustc_hash::FxHasher;
use std::alloc::dealloc;
use std::alloc::{Layout, alloc, handle_alloc_error};
use std::borrow::{Borrow, Cow};
use std::cell::RefCell;
use std::ffi::c_void;
use std::fmt::{self, Debug, Display};
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde::de::{Deserializer, Visitor};

mod context;

pub use context::{NixContext, NixContextElement};

/// This type is never instantiated, but serves to document the memory layout of the actual heap
/// allocation for Nix strings.
#[allow(dead_code)]
struct NixStringInner {
	/// The string context, if any.  Note that this is boxed to take advantage of the null pointer
	/// niche, otherwise this field ends up being very large:
	///
	/// ```notrust
	/// >> std::mem::size_of::<Option<HashSet<String>>>()
	/// 48
	///
	/// >> std::mem::size_of::<Option<Box<HashSet<String>>>>()
	/// 8
	/// ```
	context: Option<Box<NixContext>>,
	/// The length of the data, stored *inline in the allocation*. The top bit is
	/// [`COUNTED_FLAG`]: when set, the allocation is preceded by an [`AtomicUsize`]
	/// reference count (see [`NixStringInner::refcount`]) and is reclaimed once the last
	/// owner drops. When clear, the allocation follows the historical ownership rules:
	/// context-free strings are shared by pointer and never freed.
	length: usize,
	/// The actual data for the string itself. Will always be `length` bytes long
	data: [u8],
}

/// Length-word flag marking a reference-counted allocation. Allocation sizes never
/// exceed `isize::MAX`, so the top bit of a real length is always clear.
const COUNTED_FLAG: usize = 1 << (usize::BITS - 1);

/// Process-wide setting for reclaiming context-free string storage.
///
/// Enabled unless `NOXI_RECLAIM_STRINGS=0` restores the original policy, which
/// shares uninterned context-free strings by pointer and never frees them.
/// Read once. The decision only affects *new*
/// allocations: every allocation records its own ownership mode in its length word,
/// so strings created under either mode stay valid regardless of when the setting
/// was first read. Interned strings are never counted and stay immortal.
#[cfg(not(feature = "no_leak"))]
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

/// With `no_leak`, every string is uniquely owned already.
#[cfg(feature = "no_leak")]
fn string_reclaim_enabled() -> bool {
	false
}

#[allow(clippy::zst_offset)]
impl NixStringInner {
	/// Construct a [`Layout`] for a nix string allocation with the given length.
	///
	/// Returns a tuple of:
	/// 1. The layout itself.
	/// 2. The offset of [`Self::length`] within the allocation, assuming the allocation starts at 0
	/// 3. The offset of the data array within the allocation, assuming the allocation starts at 0
	fn layout(len: usize) -> (Layout, usize, usize) {
		let layout = Layout::new::<Option<Box<NixContext>>>();
		let (layout, len_offset) = layout.extend(Layout::new::<usize>()).unwrap();
		let (layout, data_offset) = layout.extend(Layout::array::<u8>(len).unwrap()).unwrap();
		(layout, len_offset, data_offset)
	}

	/// Returns the [`Layout`] for an *already-allocated* nix string, loading the length from the
	/// pointer.
	///
	/// Returns a tuple of:
	/// 1. The layout itself.
	/// 2. The offset of [`Self::length`] within the allocation, assuming the allocation starts at 0
	/// 3. The offset of the data array within the allocation, assuming the allocation starts at 0
	///
	/// # Safety
	///
	/// This function must only be called on a pointer that has been properly initialized with
	/// [`Self::alloc`]. The data buffer may not necessarily be initialized
	unsafe fn layout_of(this: NonNull<c_void>) -> (Layout, usize, usize) {
		unsafe {
			let layout = Layout::new::<Option<Box<NixContext>>>();
			let (_, len_offset) = layout.extend(Layout::new::<usize>()).unwrap();
			// SAFETY: Layouts are linear, so even though we haven't involved data at all yet, we know
			// the len_offset is a valid offset into the second field of the allocation
			let len = *(this.as_ptr().add(len_offset) as *const usize) & !COUNTED_FLAG;
			Self::layout(len)
		}
	}

	/// Layout of a counted allocation: an [`AtomicUsize`] reference count followed by
	/// the regular string layout. Returns the combined layout and the offset of the
	/// string pointer (the context field) from the start of the allocation.
	fn counted_layout(len: usize) -> (Layout, usize) {
		Layout::new::<AtomicUsize>()
			.extend(Self::layout(len).0)
			.unwrap()
	}

	/// Allocate an *uninitialized* nix string with the given length. Writes the length to the
	/// length value in the pointer, but leaves both context and data uninitialized
	///
	/// When `counted` is true, the allocation is prefixed by a reference count
	/// initialized to one, and the length word carries [`COUNTED_FLAG`].
	///
	/// This function is safe to call (as constructing pointers of any sort of validity is always
	/// safe in Rust) but it is unsafe to use the resulting pointer to do anything other than
	///
	/// 1. Read the length
	/// 2. Write the context
	/// 3. Write the data
	///
	/// until the string is fully initialized
	fn alloc(len: usize, counted: bool) -> NonNull<c_void> {
		assert!(len & COUNTED_FLAG == 0, "string length overflow");
		let (layout, len_offset, _data_offset) = Self::layout(len);
		debug_assert_ne!(layout.size(), 0);
		let (alloc_layout, prefix) = if counted {
			Self::counted_layout(len)
		} else {
			(layout, 0)
		};
		unsafe {
			// SAFETY: Layout has non-zero size, since the layout of the context and the
			// layout of the len both have non-zero size
			let base = alloc(alloc_layout);
			if base.is_null() {
				handle_alloc_error(alloc_layout);
			}
			if counted {
				// SAFETY: the counted layout starts with an aligned AtomicUsize
				(base as *mut AtomicUsize).write(AtomicUsize::new(1));
			}
			// SAFETY: `prefix` is in bounds of the allocation and the result is non-null
			let this = NonNull::new_unchecked(base.add(prefix) as *mut c_void);
			// SAFETY: We've allocated with a layout that causes the len_offset to be in-bounds
			// and writeable, and if the allocation succeeded it won't wrap
			((this.as_ptr() as *mut u8).add(len_offset) as *mut usize).write(if counted {
				len | COUNTED_FLAG
			} else {
				len
			});
			debug_assert_eq!(Self::len(this), len);
			debug_assert_eq!(Self::is_counted(this), counted);
			this
		}
	}

	/// Whether the allocation at the given pointer is reference counted.
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`]
	unsafe fn is_counted(this: NonNull<c_void>) -> bool {
		unsafe {
			let (_, len_offset, _) = Self::layout(0);
			*(this.as_ptr().add(len_offset) as *const usize) & COUNTED_FLAG != 0
		}
	}

	/// The reference count of a counted allocation.
	///
	/// # Safety
	///
	/// `this` must be a live allocation from [`Self::alloc`] with `counted == true`.
	unsafe fn refcount<'a>(this: NonNull<c_void>) -> &'a AtomicUsize {
		unsafe {
			debug_assert!(Self::is_counted(this));
			let (_, prefix) = Self::counted_layout(0);
			// SAFETY: counted allocations place an initialized AtomicUsize `prefix` bytes
			// before the string pointer, and it lives as long as the allocation
			&*((this.as_ptr() as *const u8).sub(prefix) as *const AtomicUsize)
		}
	}

	/// Deallocate the Nix string at the given pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`]
	unsafe fn dealloc(this: NonNull<c_void>) {
		unsafe {
			let len = Self::len(this);
			Self::context_ptr(this).drop_in_place();
			if Self::is_counted(this) {
				let (layout, prefix) = Self::counted_layout(len);
				// SAFETY: counted allocations start `prefix` bytes before the string pointer
				dealloc((this.as_ptr() as *mut u8).sub(prefix), layout)
			} else {
				let (layout, _, _) = Self::layout(len);
				// SAFETY: okay because of the safety guarantees of this method
				dealloc(this.as_ptr() as *mut u8, layout)
			}
		}
	}

	/// Return the length of the Nix string at the given pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`]
	unsafe fn len(this: NonNull<c_void>) -> usize {
		unsafe {
			let (_, len_offset, _) = Self::layout_of(this);
			// SAFETY: As long as the safety guarantees of this method are upheld, we've allocated with
			// a layout that causes the len_offset to be in-bounds and writeable, and if the allocation
			// succeeded it won't wrap
			*(this.as_ptr().add(len_offset) as *const usize) & !COUNTED_FLAG
		}
	}

	/// Return a pointer to the context value within the given Nix string pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`]
	unsafe fn context_ptr(this: NonNull<c_void>) -> *mut Option<Box<NixContext>> {
		// SAFETY: The context is the first field in the layout of the allocation
		this.as_ptr() as *mut Option<Box<NixContext>>
	}

	/// Construct a shared reference to the context value within the given Nix string pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`], and where the context has been properly initialized (by writing to the
	/// pointer returned from [`Self::context_ptr`]).
	///
	/// Also, all the normal Rust rules about pointer-to-reference conversion apply. See
	/// [`NonNull::as_ref`] for more.
	unsafe fn context_ref<'a>(this: NonNull<c_void>) -> &'a Option<Box<NixContext>> {
		unsafe { Self::context_ptr(this).as_ref().unwrap() }
	}

	/// Construct a mutable reference to the context value within the given Nix string pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`], and where the context has been properly initialized (by writing to the
	/// pointer returned from [`Self::context_ptr`]).
	///
	/// Also, all the normal Rust rules about pointer-to-reference conversion apply. See
	/// [`NonNull::as_mut`] for more.
	unsafe fn context_mut<'a>(this: NonNull<c_void>) -> &'a mut Option<Box<NixContext>> {
		unsafe { Self::context_ptr(this).as_mut().unwrap() }
	}

	/// Return a pointer to the data array within the given Nix string pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`]
	unsafe fn data_ptr(this: NonNull<c_void>) -> *mut u8 {
		unsafe {
			let (_, _, data_offset) = Self::layout_of(this);
			// SAFETY: data is the third field in the layout of the allocation
			this.as_ptr().add(data_offset) as *mut u8
		}
	}

	/// Construct a shared reference to the data slice within the given Nix string pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`], and where the data array has been properly initialized (by writing to the
	/// pointer returned from [`Self::data_ptr`]).
	///
	/// Also, all the normal Rust rules about pointer-to-reference conversion apply. See
	/// [`slice::from_raw_parts`] for more.
	unsafe fn data_slice<'a>(this: NonNull<c_void>) -> &'a [u8] {
		unsafe {
			let len = Self::len(this);
			let data = Self::data_ptr(this);
			slice::from_raw_parts(data, len)
		}
	}

	/// Construct a mutable reference to the data slice within the given Nix string pointer
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`], and where the data array has been properly initialized (by writing to the
	/// pointer returned from [`Self::data_ptr`]).
	///
	/// Also, all the normal Rust rules about pointer-to-reference conversion apply. See
	/// [`slice::from_raw_parts_mut`] for more.
	#[allow(dead_code)]
	unsafe fn data_slice_mut<'a>(this: NonNull<c_void>) -> &'a mut [u8] {
		unsafe {
			let len = Self::len(this);
			let data = Self::data_ptr(this);
			slice::from_raw_parts_mut(data, len)
		}
	}

	/// Clone the Nix string pointed to by this pointer, and return a pointer to a new Nix string
	/// containing the same data and context.
	///
	/// # Safety
	///
	/// This function must only be called with a pointer that has been properly initialized with
	/// [`Self::alloc`], and where the context has been properly initialized (by writing to the
	/// pointer returned from [`Self::context_ptr`]), and the data array has been properly
	/// initialized (by writing to the pointer returned from [`Self::data_ptr`]).
	///
	/// The copy keeps the source's ownership mode; a counted copy starts with a reference
	/// count of one.
	unsafe fn clone(this: NonNull<c_void>) -> NonNull<c_void> {
		unsafe {
			let len = Self::len(this);
			let new = Self::alloc(len, Self::is_counted(this));
			Self::context_ptr(new).write(Self::context_ref(this).clone());
			ptr::copy_nonoverlapping(Self::data_ptr(this), Self::data_ptr(new), len);
			new
		}
	}
}

#[derive(Default)]
struct InternerInner {
	/// Each interned string with the order in which it was first interned.
	map: hashbrown::HashTable<(NonNull<c_void>, u32)>,
	/// Whether each string gets an allocation of its own all the same: see
	/// [`NixString::share_short`].
	separate: bool,
	#[cfg(feature = "no_leak")]
	#[allow(clippy::disallowed_types)] // Not using the default hasher
	interned_strings: FxHashSet<NonNull<c_void>>,
}

unsafe impl Send for InternerInner {}

fn hash<T>(s: T) -> u64
where
	T: Hash,
{
	let mut hasher = FxHasher::default();
	s.hash(&mut hasher);
	hasher.finish()
}

impl InternerInner {
	pub fn intern(&mut self, contents: &[u8]) -> NixString {
		let hashed = hash(contents);
		if let Some((s, _)) = self.map.find(hashed, |(m, _)| NixString(*m) == contents) {
			if self.separate {
				return NixString::new_inner(contents, None);
			}
			return NixString(*s);
		}

		// Interned strings are never counted: they stay immortal and shared by pointer.
		let string = NixString::new_allocation(contents, None, false);
		let order = u32::try_from(self.map.len()).unwrap_or(u32::MAX);
		self.map
			.insert_unique(hashed, (string.0, order), |(entry, _)| {
				// SAFETY: Table entries point to initialized, permanently allocated strings.
				hash(unsafe { NixStringInner::data_slice(*entry) })
			});
		#[cfg(feature = "no_leak")]
		self.interned_strings.insert(string.0);
		if self.separate {
			return NixString::new_inner(contents, None);
		}
		string
	}

	fn order(&self, contents: &[u8]) -> Option<u32> {
		self.map
			.find(hash(contents), |(m, _)| NixString(*m) == contents)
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

	#[cfg(feature = "no_leak")]
	pub fn is_interned_string(&self, string: &NixString) -> bool {
		self.0.borrow().interned_strings.contains(&string.0)
	}
}

thread_local! {
	static INTERNER: Interner = Interner::default();
}

/// Nix string values
///
/// # Internals
///
/// For performance reasons (to keep allocations small, and to avoid indirections), [`NixString`] is
/// represented as a single *thin* pointer to a packed data structure containing the
/// the string data (which is a raw byte array, to match the Nix
/// string semantics that allow any array of bytes to be represented by a string) and optionally a [context][NixContext].
///
/// This memory representation is documented in [`NixStringInner`], but since Rust prefers to deal
/// with slices via *fat pointers* (pointers that include the length in the *pointer*, not in the
/// heap allocation), we have to do mostly manual layout management and allocation for this
/// representation. See the documentation for the methods of [`NixStringInner`] for more information
pub struct NixString(NonNull<c_void>);

unsafe impl Send for NixString {}
unsafe impl Sync for NixString {}

impl Drop for NixString {
	#[cfg(not(feature = "no_leak"))]
	fn drop(&mut self) {
		// SAFETY: every NixString points at a fully initialized allocation
		if unsafe { NixStringInner::is_counted(self.0) } {
			// Counted strings are reclaimed by the last owner, as in `Arc`. Strings with
			// context are counted too but always uniquely owned (see `Clone`).
			// SAFETY: counted allocations carry a live reference count
			if unsafe { NixStringInner::refcount(self.0) }.fetch_sub(1, Ordering::Release) != 1 {
				return;
			}
			std::sync::atomic::fence(Ordering::Acquire);
			// SAFETY: this was the last owner of the allocation
			unsafe {
				NixStringInner::dealloc(self.0);
			}
		} else if self.has_context() {
			// SAFETY: There's no way to construct a NixString that doesn't leave the allocation correct
			// according to the rules of dealloc
			unsafe {
				NixStringInner::dealloc(self.0);
			}
		}
	}

	#[cfg(feature = "no_leak")]
	fn drop(&mut self) {
		if INTERNER.with(|i| i.is_interned_string(self)) {
			return;
		}

		// SAFETY: There's no way to construct a NixString that doesn't leave the allocation correct
		// according to the rules of dealloc
		unsafe {
			NixStringInner::dealloc(self.0);
		}
	}
}

impl Clone for NixString {
	fn clone(&self) -> Self {
		if cfg!(feature = "no_leak") || self.has_context() {
			// SAFETY: There's no way to construct a NixString that doesn't leave the allocation correct
			// according to the rules of clone
			unsafe { Self(NixStringInner::clone(self.0)) }
		} else if unsafe { NixStringInner::is_counted(self.0) } {
			// SAFETY: counted allocations carry a live reference count, and this owner
			// keeps it alive for the duration of the increment
			let old = unsafe { NixStringInner::refcount(self.0) }.fetch_add(1, Ordering::Relaxed);
			if old > isize::MAX as usize {
				std::process::abort();
			}
			Self(self.0)
		} else {
			// SAFETY:
			//
			// - Context-free NixStrings are never mutated while shared
			// - Uncounted context-free NixStrings are never freed
			Self(self.0)
		}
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
	fn eq(&self, other: &Self) -> bool {
		self.0 == other.0 || self.as_bstr() == other.as_bstr()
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
		self.as_bstr().cmp(other.as_bstr())
	}
}

impl From<Box<BStr>> for NixString {
	fn from(value: Box<BStr>) -> Self {
		Self::new(&value, None)
	}
}

impl From<BString> for NixString {
	fn from(value: BString) -> Self {
		Self::new(&value, None)
	}
}

impl From<&BStr> for NixString {
	fn from(value: &BStr) -> Self {
		value.to_owned().into()
	}
}

impl From<&[u8]> for NixString {
	fn from(value: &[u8]) -> Self {
		Self::from(value.to_owned())
	}
}

impl From<Vec<u8>> for NixString {
	fn from(value: Vec<u8>) -> Self {
		value.into_boxed_slice().into()
	}
}

impl From<Box<[u8]>> for NixString {
	fn from(value: Box<[u8]>) -> Self {
		Self::new(&value, None)
	}
}

impl From<&str> for NixString {
	fn from(s: &str) -> Self {
		s.as_bytes().into()
	}
}

impl From<String> for NixString {
	fn from(s: String) -> Self {
		s.into_bytes().into()
	}
}

impl From<Box<str>> for NixString {
	fn from(s: Box<str>) -> Self {
		s.into_boxed_bytes().into()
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
	fn new(contents: &[u8], context: Option<Box<NixContext>>) -> Self {
		debug_assert!(
			!context.as_deref().is_some_and(NixContext::is_empty),
			"BUG: initialized with empty context"
		);

		if !cfg!(feature = "no_leak") /* It's only safe to intern if we leak strings, since there's
                                       * nothing yet preventing interned strings from getting freed
                                       * (and then used by other copies) otherwise
                                       */
            && contents.len() <= INTERN_THRESHOLD
            && context.is_none()
		{
			return INTERNER.with(|i| i.intern(contents));
		}

		Self::new_inner(contents, context)
	}

	/// The position of `contents` in this thread's order of first interning,
	/// or `None` for contents never interned. Attribute names are interned
	/// when they are parsed or created, so this approximates the creation
	/// order of CppNix's symbol table.
	pub fn intern_order(contents: &[u8]) -> Option<u32> {
		INTERNER.with(|i| i.order(contents))
	}

	fn new_inner(contents: &[u8], context: Option<Box<NixContext>>) -> Self {
		Self::new_allocation(contents, context, string_reclaim_enabled())
	}

	/// Allocate a string with an explicit ownership mode. `counted` allocations are
	/// reference counted and reclaimed; uncounted ones keep the historical behaviour.
	fn new_allocation(contents: &[u8], context: Option<Box<NixContext>>, counted: bool) -> Self {
		#[cfg(all(feature = "eval-diagnostics", not(feature = "no_leak")))]
		if context.is_none() {
			crate::perf_counters::allocation(
				"string_allocated_without_context",
				if counted {
					NixStringInner::counted_layout(contents.len()).0.size()
				} else {
					NixStringInner::layout(contents.len()).0.size()
				},
			);
		}
		// SAFETY: We're always fully initializing a NixString here:
		//
		// 1. NixStringInner::alloc sets up the len for us
		// 2. We set the context, using ptr::write to make sure that the uninitialized memory isn't
		//    read or dropped
		// 3. We set the data, using copy_from_nonoverlapping to make sure that the uninitialized
		//    memory isn't read or dropped
		//
		// Only *then* can we construct a NixString
		unsafe {
			let inner = NixStringInner::alloc(contents.len(), counted);
			NixStringInner::context_ptr(inner).write(context);
			NixStringInner::data_ptr(inner)
				.copy_from_nonoverlapping(contents.as_ptr(), contents.len());
			Self(inner)
		}
	}

	pub fn new_inherit_context_from<T>(other: &NixString, new_contents: T) -> Self
	where
		NixString: From<T>,
	{
		Self::new(
			Self::from(new_contents).as_ref(),
			other.context().map(|c| Box::new(c.clone())),
		)
	}

	pub fn new_context_from<T>(context: NixContext, contents: T) -> Self
	where
		NixString: From<T>,
	{
		Self::from_bytes_with_context(context, Self::from(contents).as_bytes())
	}

	/// Construct a string from bytes with the supplied dependency context.
	pub(crate) fn from_bytes_with_context(context: NixContext, contents: &[u8]) -> Self {
		Self::new(
			contents,
			if context.is_empty() {
				None
			} else {
				Some(Box::new(context))
			},
		)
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
		self.0.as_ptr() as usize
	}

	pub fn as_bytes(&self) -> &[u8] {
		// SAFETY: There's no way to construct an uninitialized NixString (see the SAFETY comment in
		// `new`)
		unsafe { NixStringInner::data_slice(self.0) }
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
		let mut s = self.to_vec();
		s.extend(&(***other));

		let context = [self.context(), other.context()]
			.into_iter()
			.flatten()
			.fold(NixContext::new(), |mut acc_ctx, new_ctx| {
				// TODO: consume new_ctx?
				acc_ctx.extend(new_ctx.iter().cloned());
				acc_ctx
			});
		Self::from_bytes_with_context(context, &s)
	}

	pub(crate) fn context(&self) -> Option<&NixContext> {
		// SAFETY: There's no way to construct an uninitialized or invalid NixString (see the SAFETY
		// comment in `new`).
		//
		// Also, we're using the same lifetime and mutability as self, to fit the
		// pointer-to-reference conversion rules
		let context = unsafe { NixStringInner::context_ref(self.0).as_deref() };

		debug_assert!(
			!context.is_some_and(NixContext::is_empty),
			"BUG: empty context"
		);

		context
	}

	/// Whether this handle is the only owner of its allocation.
	fn is_unique(&self) -> bool {
		// SAFETY: every NixString points at a fully initialized allocation, and counted
		// allocations carry a live reference count
		unsafe {
			NixStringInner::is_counted(self.0)
				&& NixStringInner::refcount(self.0).load(Ordering::Acquire) == 1
		}
	}

	/// Mutable access to the context slot.
	///
	/// With string reclamation enabled, a context-free string that shares its allocation
	/// (a counted string with other owners, or an interned string) is first replaced by a
	/// uniquely owned copy, so writing a context never becomes visible through aliases or
	/// the interner. Strings with context are always uniquely owned already.
	pub(crate) fn context_mut(&mut self) -> &mut Option<Box<NixContext>> {
		if string_reclaim_enabled() && !self.has_context() && !self.is_unique() {
			*self = Self::new_allocation(self.as_bytes(), None, true);
		}
		self.context_slot_mut()
	}

	/// Mutable access to the context slot without copy-on-write. Callers may only
	/// remove a context through it, never install one.
	fn context_slot_mut(&mut self) -> &mut Option<Box<NixContext>> {
		// SAFETY: There's no way to construct an uninitialized or invalid NixString (see the SAFETY
		// comment in `new`).
		//
		// Also, we're using the same lifetime and mutability as self, to fit the
		// pointer-to-reference conversion rules
		let context = unsafe { NixStringInner::context_mut(self.0) };

		debug_assert!(
			!context.as_deref().is_some_and(NixContext::is_empty),
			"BUG: empty context"
		);

		context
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

	/// Returns whether this Nix string possess a context or not.
	pub fn has_context(&self) -> bool {
		self.context().is_some()
	}

	/// This clears the context of the string, returning
	/// the removed dependency tracking information.
	pub fn take_context(&mut self) -> Option<Box<NixContext>> {
		// Removing a context never needs a private copy: a string with context is
		// uniquely owned. A context-free allocation may be shared across threads, so
		// its slot is never written, not even with `None`.
		let context = if self.has_context() {
			self.context_slot_mut().take()
		} else {
			None
		};
		#[cfg(all(feature = "eval-diagnostics", not(feature = "no_leak")))]
		if context.is_some() {
			crate::perf_counters::allocation(
				"string_cleared_context",
				NixStringInner::layout(self.len()).0.size(),
			);
		}
		context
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

	#[cfg(not(feature = "no_leak"))]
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

	#[cfg(not(feature = "no_leak"))]
	fn refcount(s: &NixString) -> usize {
		unsafe { NixStringInner::refcount(s.0) }.load(Ordering::Relaxed)
	}

	#[cfg(not(feature = "no_leak"))]
	fn plain_context() -> Box<NixContext> {
		Box::new(NixContextElement::Plain("/nix/store/x".into()).into())
	}

	#[cfg(not(feature = "no_leak"))]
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

	#[cfg(not(feature = "no_leak"))]
	#[test]
	fn interned_strings_are_never_counted() {
		let mut interner = InternerInner::default();
		let s = interner.intern(b"short");
		assert!(!unsafe { NixStringInner::is_counted(s.0) });
		assert_eq!(s.clone().0, s.0);
	}

	#[cfg(not(feature = "no_leak"))]
	#[test]
	fn counted_context_strings_clone_deeply() {
		let s = NixString::new_allocation(b"with context", Some(plain_context()), true);
		let copy = s.clone();
		assert_ne!(copy.0, s.0);
		assert_eq!(refcount(&copy), 1);
		assert!(copy.has_context());
		assert_eq!(copy, s);
	}

	#[cfg(not(feature = "no_leak"))]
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
