//! The global allocator: mimalloc, and [`lists`] for the small blocks of the
//! thread that evaluates.
//!
//! `mimalloc::MiMalloc` passes every request to `mi_malloc_aligned`, which
//! checks the alignment and the head of the free list before it allocates.
//! mimalloc's blocks are multiples of a word and start on a word boundary, so
//! `mi_malloc` already satisfies alignments up to one word, which covers
//! nearly everything the evaluator allocates.
//!
//! The address of a block says which of the two it came from, and every
//! operation on it asks that first. So blocks can be freed and resized on any
//! thread, and a small request may go to either.

use std::alloc::{GlobalAlloc, Layout};
use std::ffi::c_void;

use libmimalloc_sys::{mi_free, mi_malloc, mi_realloc, mi_zalloc};

mod lists;
#[cfg(test)]
mod tests;

pub(crate) use lists::claim;

pub(crate) struct Allocator;

const WORD: usize = std::mem::align_of::<usize>();

/// The size of the block that holds an allocation of `size` bytes at `ptr`.
///
/// # Safety
///
/// [`Allocator`] has to have made the allocation, or `ptr` has to be null.
#[cfg(feature = "eval-allocation-diagnostics")]
pub(crate) unsafe fn block_size(ptr: *mut u8, size: usize) -> usize {
	unsafe extern "C" {
		fn mi_usable_size(block: *const c_void) -> usize;
	}
	if lists::contains(ptr) {
		lists::block_size(size)
	} else {
		// SAFETY: it is a block of mimalloc's.
		unsafe { mi_usable_size(ptr.cast()) }
	}
}

// SAFETY: a block of the lists fits its layout, belongs to one user at a time
// and only goes back to the lists. All other blocks are mimalloc's: requests
// aligned to at most a word go to its plain functions, whose blocks are
// word-aligned; the rest go to its aligned ones. Both kinds of block can be
// passed to `mi_free` and `mi_realloc`.
unsafe impl GlobalAlloc for Allocator {
	#[inline]
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		let block = lists::allocate(layout);
		if !block.is_null() {
			return block;
		}
		if layout.align() <= WORD {
			unsafe { mi_malloc(layout.size()).cast() }
		} else {
			unsafe { mimalloc::MiMalloc.alloc(layout) }
		}
	}

	#[inline]
	unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
		let block = lists::allocate(layout);
		if !block.is_null() {
			// SAFETY: the block is new and at least as large as the layout.
			unsafe { block.write_bytes(0, layout.size()) };
			return block;
		}
		if layout.align() <= WORD {
			unsafe { mi_zalloc(layout.size()).cast() }
		} else {
			unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) }
		}
	}

	#[inline]
	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		if lists::contains(ptr) {
			// SAFETY: the block is from the lists, and the caller passes the
			// layout it has now and gives it up.
			unsafe { lists::free(ptr, layout) };
		} else {
			// SAFETY: every other block is mimalloc's.
			unsafe { mi_free(ptr.cast::<c_void>()) };
		}
	}

	#[inline]
	unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
		if lists::contains(ptr) {
			if lists::keeps(layout, new_size) {
				return ptr;
			}
			// SAFETY: the caller promises that the new size suits the alignment.
			let new_layout = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
			// SAFETY: the new size is not 0, as the caller promises. Both blocks
			// hold the bytes copied, and the old one stays in use until then. It
			// is only given up if there is a new one.
			unsafe {
				let new = self.alloc(new_layout);
				if !new.is_null() {
					new.copy_from_nonoverlapping(ptr, layout.size().min(new_size));
					lists::free(ptr, layout);
				}
				return new;
			}
		}
		if layout.align() <= WORD {
			unsafe { mi_realloc(ptr.cast::<c_void>(), new_size).cast() }
		} else {
			unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) }
		}
	}
}
