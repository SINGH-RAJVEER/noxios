//! The global allocator: mimalloc, called without its alignment checks when
//! the request does not need them.
//!
//! `mimalloc::MiMalloc` passes every request to `mi_malloc_aligned`, which
//! checks the alignment and the head of the free list before it allocates.
//! mimalloc's blocks are multiples of a word and start on a word boundary, so
//! `mi_malloc` already satisfies alignments up to one word, which covers
//! nearly everything the evaluator allocates.

use std::alloc::{GlobalAlloc, Layout};
use std::ffi::c_void;

use libmimalloc_sys::{mi_free, mi_malloc, mi_realloc, mi_zalloc};

pub(crate) struct Allocator;

const WORD: usize = std::mem::align_of::<usize>();

// SAFETY: requests aligned to at most a word go to mimalloc's plain functions,
// whose blocks are word-aligned; the rest go to its aligned ones. Both kinds
// of block can be passed to `mi_free` and `mi_realloc`.
unsafe impl GlobalAlloc for Allocator {
	#[inline]
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		if layout.align() <= WORD {
			unsafe { mi_malloc(layout.size()).cast() }
		} else {
			unsafe { mimalloc::MiMalloc.alloc(layout) }
		}
	}

	#[inline]
	unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
		if layout.align() <= WORD {
			unsafe { mi_zalloc(layout.size()).cast() }
		} else {
			unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) }
		}
	}

	#[inline]
	unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
		unsafe { mi_free(ptr.cast::<c_void>()) };
	}

	#[inline]
	unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
		if layout.align() <= WORD {
			unsafe { mi_realloc(ptr.cast::<c_void>(), new_size).cast() }
		} else {
			unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) }
		}
	}
}
