//! Small blocks for the thread that evaluates: one free list for each size.
//!
//! mimalloc has to read the record of a block's page to free it. Rust passes
//! the size of a block when it frees it, so a list for each size needs no
//! records: freeing pushes the block, and allocating pops the one freed last,
//! which is likely still in the cache.
//!
//! The blocks come from one range of addresses, reserved once, so a pointer
//! tells by itself whether its block belongs here. Only the thread that called
//! [`claim`] takes blocks from the range. Any thread may free them: the others
//! push them onto shared stacks, from which the owner takes them back before it
//! uses new memory. A block keeps its size for good, and the range never
//! shrinks, so it holds at most the sum of the peaks of all sizes.

use std::alloc::Layout;
use std::cell::Cell;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

/// Sizes are rounded up to a multiple of this, which is also the largest
/// alignment served here.
const GRAIN: usize = size_of::<Block>();

/// The largest size served here.
const LARGEST: usize = 1024;

const CLASSES: usize = LARGEST / GRAIN + 1;

/// The addresses reserved. They cost no memory until they are used.
const RANGE: usize = 64 << 30;

/// How much of the range becomes usable at a time.
const STEP: usize = 4 << 20;

const _: () = assert!(RANGE.is_multiple_of(STEP) && STEP.is_multiple_of(GRAIN));

/// A free block. It is as large as its class says, but at least this large.
struct Block {
	next: *mut Block,
}

struct Lists {
	free: [Cell<*mut Block>; CLASSES],
	/// The usable memory that was never handed out.
	next: Cell<*mut u8>,
	end: Cell<*mut u8>,
	/// Whether this thread takes blocks from the range. The lists of all other
	/// threads stay empty.
	owner: Cell<bool>,
}

thread_local! {
	// Without a destructor and with a constant start, the lists can be used
	// while the thread starts and ends.
	static LISTS: Lists = const {
		Lists {
			free: [const { Cell::new(null_mut()) }; CLASSES],
			next: Cell::new(null_mut()),
			end: Cell::new(null_mut()),
			owner: Cell::new(false),
		}
	};
}

/// Where the range starts. Until it is reserved, this is so high that no
/// address of a process is in the range.
static START: AtomicUsize = AtomicUsize::new(1 << 63);

/// For each class, the blocks that other threads freed. They only push, and
/// the owner takes a whole stack at once, so a block cannot leave and return
/// between two steps of a push.
static RETURNED: [AtomicPtr<Block>; CLASSES] = [const { AtomicPtr::new(null_mut()) }; CLASSES];

/// Serve the small blocks of this thread from the lists, unless a thread
/// already does. The first one keeps them until the process ends.
pub(crate) fn claim() {
	static CLAIMED: AtomicBool = AtomicBool::new(false);
	if CLAIMED.load(Ordering::Relaxed) || CLAIMED.swap(true, Ordering::Relaxed) {
		return;
	}
	// SAFETY: a new private mapping, at an address the kernel chooses.
	let start = unsafe {
		libc::mmap(
			null_mut(),
			RANGE,
			libc::PROT_NONE,
			libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
			-1,
			0,
		)
	};
	// Without the addresses, as under a limit, mimalloc keeps serving all.
	if start == libc::MAP_FAILED {
		return;
	}
	START.store(start.addr(), Ordering::Relaxed);
	LISTS.with(|lists| {
		lists.next.set(start.cast());
		lists.end.set(start.cast());
		lists.owner.set(true);
	});
}

/// Whether the block at `ptr` came from [`allocate`].
///
/// A thread that was handed such a block also sees the start of the range,
/// which was written before the block existed.
#[inline]
pub(super) fn contains(ptr: *mut u8) -> bool {
	ptr.addr().wrapping_sub(START.load(Ordering::Relaxed)) < RANGE
}

#[inline]
fn class(size: usize) -> usize {
	size.div_ceil(GRAIN)
}

/// The size of the block that serves a request for `size` bytes.
#[cfg(feature = "eval-allocation-diagnostics")]
pub(super) fn block_size(size: usize) -> usize {
	class(size) * GRAIN
}

/// Whether requests of this layout may be served here.
#[inline]
fn fits(layout: Layout) -> bool {
	layout.size() <= LARGEST && layout.align() <= GRAIN
}

/// A block for `layout`, or null if mimalloc has to serve the request.
#[inline]
pub(super) fn allocate(layout: Layout) -> *mut u8 {
	if !fits(layout) {
		return null_mut();
	}
	let class = class(layout.size());
	LISTS.with(|lists| {
		let block = lists.free[class].get();
		if block.is_null() {
			return lists.refill(class);
		}
		// SAFETY: a listed block is free, and `free` wrote its link.
		lists.free[class].set(unsafe { (*block).next });
		block.cast()
	})
}

impl Lists {
	/// A block of a class whose list is empty.
	#[inline(never)]
	fn refill(&self, class: usize) -> *mut u8 {
		if !self.owner.get() {
			return null_mut();
		}
		if !RETURNED[class].load(Ordering::Relaxed).is_null() {
			// Acquire what the other threads wrote, their links included.
			let block = RETURNED[class].swap(null_mut(), Ordering::Acquire);
			// SAFETY: only this thread takes blocks away, so the stack still
			// was not empty, and all of its blocks are free.
			self.free[class].set(unsafe { (*block).next });
			return block.cast();
		}
		let size = class * GRAIN;
		if self.end.get().addr() - self.next.get().addr() < size && !self.grow() {
			return null_mut();
		}
		let block = self.next.get();
		self.next.set(block.wrapping_add(size));
		block
	}

	/// Make the next step of the range usable. The rest of the step before it
	/// is continued, since both are adjacent.
	#[cold]
	fn grow(&self) -> bool {
		let end = self.end.get();
		if end.addr() - START.load(Ordering::Relaxed) == RANGE {
			return false;
		}
		// SAFETY: these pages belong to the range, and nothing uses them yet.
		let done =
			unsafe { libc::mprotect(end.cast(), STEP, libc::PROT_READ | libc::PROT_WRITE) } == 0;
		if done {
			self.end.set(end.wrapping_add(STEP));
		}
		done
	}
}

/// Free a block.
///
/// # Safety
///
/// `ptr` has to be a block in use for which [`contains`] holds, and `layout`
/// has to be the one it was allocated for or reallocated to.
#[inline]
pub(super) unsafe fn free(ptr: *mut u8, layout: Layout) {
	let class = class(layout.size());
	let block = ptr.cast::<Block>();
	LISTS.with(|lists| {
		if lists.owner.get() {
			// SAFETY: the block is large enough for a link and aligned for it,
			// and its user has given it up.
			unsafe { (*block).next = lists.free[class].get() };
			lists.free[class].set(block);
		} else {
			// SAFETY: as above.
			unsafe { give_back(block, class) };
		}
	});
}

/// Free a block on a thread that is not the owner.
///
/// # Safety
///
/// As for [`free`], with the class of the block.
#[cold]
unsafe fn give_back(block: *mut Block, class: usize) {
	let stack = &RETURNED[class];
	let mut top = stack.load(Ordering::Relaxed);
	loop {
		// SAFETY: the block belongs to this thread until the exchange succeeds.
		unsafe { (*block).next = top };
		// Release the link and the user's last writes to the owner.
		match stack.compare_exchange_weak(top, block, Ordering::Release, Ordering::Relaxed) {
			Ok(_) => return,
			Err(now) => top = now,
		}
	}
}

/// Whether a block for `layout` can stay where it is for `size` bytes.
#[inline]
pub(super) fn keeps(layout: Layout, size: usize) -> bool {
	class(layout.size()) == class(size)
}

/// How much of the range this thread, the owner, has handed out.
#[cfg(test)]
pub(super) fn used() -> usize {
	LISTS.with(|lists| lists.next.get().addr()) - START.load(Ordering::Relaxed)
}
