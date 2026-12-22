//! Stopping an analysis whose answer is no longer wanted: the language
//! server's request was cancelled, or the document changed again.
//!
//! An interrupted analysis finishes quickly with a meaningless result, which
//! the server throws away.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// One flag for the process: only the language server sets it, and it runs
/// one analysis at a time.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub fn set(interrupted: bool) {
	INTERRUPTED.store(interrupted, Relaxed);
}

pub fn requested() -> bool {
	INTERRUPTED.load(Relaxed)
}
