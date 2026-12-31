//! The lists against a model: every block in use, by address. A block may not
//! overlap another one, and it has to keep the bytes its user wrote.
//!
//! Only one thread of a process can own the lists, so one test does it all.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::sync::{Mutex, mpsc};

use super::{Allocator, lists};

/// Marsaglia's xorshift: the same sequence for the same seed.
struct Random(u64);

impl Random {
	fn below(&mut self, limit: usize) -> usize {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		(self.0 >> 16) as usize % limit
	}

	/// Mostly small blocks, with sizes on both sides of the largest listed one.
	fn size(&mut self) -> usize {
		match self.below(8) {
			0 => 1 + self.below(20_000),
			1 | 2 => 900 + self.below(250),
			_ => 1 + self.below(200),
		}
	}

	fn layout(&mut self) -> Layout {
		let align = match self.below(8) {
			0 => 1 << self.below(13),
			_ => 1 << self.below(4),
		};
		Layout::from_size_align(self.size(), align).unwrap()
	}
}

/// Whether the lists serve this thread.
fn listed() -> bool {
	lists::contains(std::ptr::from_mut(&mut *Box::new(1u64)).cast())
}

/// Where each block in use starts and ends.
static MODEL: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());

/// A block in use, filled with a pattern of its own.
struct Block {
	ptr: *mut u8,
	layout: Layout,
	seed: u8,
}

// SAFETY: it is the only user of its block.
unsafe impl Send for Block {}

impl Block {
	fn new(random: &mut Random) -> Self {
		let layout = random.layout();
		let zeroed = random.below(4) == 0;
		// SAFETY: the layout is not empty.
		let ptr = unsafe {
			if zeroed {
				Allocator.alloc_zeroed(layout)
			} else {
				Allocator.alloc(layout)
			}
		};
		assert!(!ptr.is_null());
		let mut block = Self {
			ptr,
			layout,
			seed: random.below(256) as u8,
		};
		if zeroed {
			assert!(
				block.bytes().iter().all(|byte| *byte == 0),
				"{layout:?} is not zeroed"
			);
		}
		block.enter();
		block.fill();
		block
	}

	fn bytes(&mut self) -> &mut [u8] {
		// SAFETY: the block has this size, and its bytes are written before
		// they are read, by the allocator or by `fill`.
		unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
	}

	fn pattern(seed: u8, at: usize) -> u8 {
		seed.wrapping_add((at as u8).wrapping_mul(31))
	}

	fn fill(&mut self) {
		let (ptr, seed) = (self.ptr, self.seed);
		for at in 0..self.layout.size() {
			// SAFETY: this is inside of the block.
			unsafe { ptr.add(at).write(Self::pattern(seed, at)) };
		}
	}

	fn check(&mut self, length: usize) {
		let (seed, layout) = (self.seed, self.layout);
		for (at, byte) in self.bytes()[..length].iter().enumerate() {
			assert_eq!(
				*byte,
				Self::pattern(seed, at),
				"byte {at} of {layout:?} changed"
			);
		}
	}

	/// Add the block to the model.
	fn enter(&self) {
		let start = self.ptr.addr();
		let end = start + self.layout.size();
		assert_eq!(start % self.layout.align(), 0, "{:?}", self.layout);
		let mut model = MODEL.lock().unwrap();
		if let Some((_, before)) = model.range(..end).next_back() {
			assert!(*before <= start, "{:?} overlaps another block", self.layout);
		}
		model.insert(start, end);
	}

	fn leave(&self) {
		assert!(MODEL.lock().unwrap().remove(&self.ptr.addr()).is_some());
	}

	fn resize(&mut self, random: &mut Random) {
		let size = match random.below(3) {
			0 => self.layout.size() + random.below(16),
			1 => self.layout.size() * 2,
			_ => random.size(),
		};
		self.leave();
		let old = self.layout;
		// SAFETY: the block is in use with this layout, and the size is not 0.
		self.ptr = unsafe { Allocator.realloc(self.ptr, old, size) };
		assert!(!self.ptr.is_null());
		self.layout = Layout::from_size_align(size, old.align()).unwrap();
		self.enter();
		self.check(size.min(old.size()));
		self.fill();
	}

	fn free(mut self) {
		self.check(self.layout.size());
		self.leave();
		// SAFETY: the block is in use with this layout, and this is its last use.
		unsafe { Allocator.dealloc(self.ptr, self.layout) };
	}
}

/// Allocate, resize and free at random, exchanging blocks with other threads.
fn work(seed: u64, rounds: usize, others: &[mpsc::SyncSender<Block>], own: &mpsc::Receiver<Block>) {
	let mut random = Random(seed);
	let mut blocks = Vec::new();
	for _ in 0..rounds {
		// Grow and shrink by turns, so that lists fill and run empty.
		let grow = if random.below(2000) < 1000 { 5 } else { 3 };
		match random.below(10) {
			choice if choice < grow => blocks.push(Block::new(&mut random)),
			5 | 6 if !blocks.is_empty() => {
				let at = random.below(blocks.len());
				blocks[at].resize(&mut random);
			}
			7 if !blocks.is_empty() => {
				let block = blocks.swap_remove(random.below(blocks.len()));
				if let Err(
					mpsc::TrySendError::Full(block) | mpsc::TrySendError::Disconnected(block),
				) = others[random.below(others.len())].try_send(block)
				{
					block.free();
				}
			}
			_ => {
				blocks.extend(own.try_iter());
				if blocks.len() > 400 || random.below(3) == 0 {
					let keep = random.below(blocks.len() + 1);
					blocks.drain(keep..).for_each(Block::free);
				} else if !blocks.is_empty() {
					blocks.swap_remove(random.below(blocks.len())).free();
				}
			}
		}
	}
	blocks.into_iter().for_each(Block::free);
}

fn exchange(threads: usize, rounds: usize) {
	let (senders, receivers): (Vec<_>, Vec<_>) =
		(0..threads).map(|_| mpsc::sync_channel(64)).unzip();
	std::thread::scope(|scope| {
		let mut receivers = receivers.into_iter();
		let own = receivers.next().unwrap();
		for (number, own) in receivers.enumerate() {
			let senders = senders.clone();
			scope.spawn(move || {
				work(0x9e37_79b9 + number as u64, rounds, &senders, &own);
				drop(senders);
				own.iter().for_each(Block::free);
			});
		}
		work(0x2545_f491, rounds, &senders, &own);
		drop(senders);
		own.iter().for_each(Block::free);
	});
}

/// Blocks that other threads free are used again instead of new memory.
fn reuse() {
	let layout = Layout::from_size_align(40, 8).unwrap();
	let mut used = 0;
	for round in 0..50 {
		let blocks: Vec<Block> = (0..2000)
			.map(|_| {
				// SAFETY: the layout is not empty.
				let ptr = unsafe { Allocator.alloc(layout) };
				assert!(lists::contains(ptr));
				let mut block = Block {
					ptr,
					layout,
					seed: round,
				};
				block.enter();
				block.fill();
				block
			})
			.collect();
		std::thread::spawn(|| blocks.into_iter().for_each(Block::free))
			.join()
			.unwrap();
		if round == 1 {
			used = lists::used();
		}
	}
	assert!(
		lists::used() < used + 64 * 1024,
		"{} after {used}",
		lists::used()
	);
}

/// A child process can allocate before it runs another program.
fn fork() {
	let mut command = std::process::Command::new(std::env::current_exe().unwrap());
	command.arg("--list").stdout(std::process::Stdio::null());
	// SAFETY: other threads may exist, but neither allocator needs them: the
	// lists belong to this thread, and mimalloc has a heap for each thread.
	unsafe {
		command.pre_exec(|| {
			let mut random = Random(7);
			let blocks: Vec<_> = (0..500).map(|_| vec![1u8; random.size()]).collect();
			assert!(listed());
			assert!(
				blocks
					.iter()
					.all(|block| block.iter().all(|byte| *byte == 1))
			);
			Ok(())
		});
	}
	assert!(command.status().unwrap().success());
}

/// Allocates and frees while its thread ends.
#[expect(clippy::vec_box, reason = "each box is a small block")]
struct AtExit(Vec<Box<u64>>);

impl Drop for AtExit {
	fn drop(&mut self) {
		self.0.extend((0..100).map(Box::new));
		assert!(
			self.0
				.iter()
				.skip(1)
				.enumerate()
				.all(|(at, value)| **value == at as u64)
		);
	}
}

thread_local! {
	static AT_EXIT: RefCell<AtExit> = const { RefCell::new(AtExit(Vec::new())) };
}

#[test]
fn blocks_match_a_model() {
	let left = std::thread::spawn(|| {
		lists::claim();
		assert!(listed(), "the lists are not in use");
		AT_EXIT.with_borrow_mut(|at_exit| at_exit.0.push(Box::new(0)));
		exchange(1, 200_000);
		exchange(5, 100_000);
		reuse();
		fork();
		let mut random = Random(11);
		(0..1000)
			.map(|_| Block::new(&mut random))
			.collect::<Vec<_>>()
	})
	.join()
	.unwrap();
	// The owner is gone, its blocks are not, and nobody can take its place.
	assert!(left.iter().any(|block| lists::contains(block.ptr)));
	lists::claim();
	assert!(!listed());
	let mut random = Random(13);
	for mut block in left {
		block.resize(&mut random);
		block.free();
	}
	assert!(MODEL.lock().unwrap().is_empty());
}
