//! Interrupting a command, CppNix's `_isInterrupted` and the signal handler
//! thread of `initNix`.
//!
//! SIGINT, SIGTERM and SIGHUP set a flag that running builds check, so they
//! stop their builders, and the build hooks this process started are
//! signalled in turn, which cancels their builds on other machines. The
//! command then ends with `error: interrupted by the user`. A command that
//! does not notice within a few seconds is ended with that error.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::Duration;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// The write end of the pipe the handler wakes the watcher with.
static WAKE: AtomicI32 = AtomicI32::new(-1);
/// The read end of a pipe whose write end is closed once the command is
/// interrupted, so a loop waiting in `poll` wakes up.
static NOTIFY: AtomicI32 = AtomicI32::new(-1);
/// The write end of that pipe.
static NOTIFY_WRITE: AtomicI32 = AtomicI32::new(-1);
/// The process groups of the running build hooks.
static GROUPS: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

/// The message CppNix ends an interrupted command with.
pub const MESSAGE: &str = "interrupted by the user";

/// Whether the command was interrupted.
pub fn interrupted() -> bool {
	INTERRUPTED.load(Ordering::Relaxed)
}

/// A descriptor that becomes readable (at end of file) when the command is
/// interrupted, for a loop that waits in `poll`, as CppNix's accept loop is
/// woken to call `checkInterrupt`. `None` before `install`.
pub fn descriptor() -> Option<std::os::fd::RawFd> {
	Some(NOTIFY.load(Ordering::Relaxed)).filter(|fd| *fd != -1)
}

extern "C" fn handle(_signal: libc::c_int) {
	INTERRUPTED.store(true, Ordering::Relaxed);
	let fd = WAKE.load(Ordering::Relaxed);
	if fd != -1 {
		// SAFETY: write is async-signal-safe; the byte only wakes the watcher.
		unsafe { libc::write(fd, [0u8].as_ptr().cast(), 1) };
	}
}

/// Handle the signals that interrupt a command. Signals ignored by the
/// parent, as a background job's SIGINT is, are handled too, as in CppNix.
/// A handler is reset by `exec`, so builders and other programs this
/// process starts keep the default actions.
pub fn install() {
	let mut fds = [0; 2];
	// SAFETY: `fds` has room for both descriptors.
	if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
		return;
	}
	WAKE.store(fds[1], Ordering::Relaxed);
	let read = fds[0];
	let mut notify = [0; 2];
	// SAFETY: `notify` has room for both descriptors.
	if unsafe { libc::pipe2(notify.as_mut_ptr(), libc::O_CLOEXEC) } == -1 {
		return;
	}
	NOTIFY.store(notify[0], Ordering::Relaxed);
	NOTIFY_WRITE.store(notify[1], Ordering::Relaxed);
	let spawned = std::thread::Builder::new()
		.name("interrupt".into())
		.spawn(move || {
			let mut byte = [0u8];
			// SAFETY: reading the pipe this thread owns.
			while unsafe { libc::read(read, byte.as_mut_ptr().cast(), 1) } == -1 {}
			// `triggerInterrupt` runs the interrupt callbacks: the progress
			// bar shows that the command is shutting down, and waiting loops
			// wake up.
			nix_compat::log::logger::interrupted();
			close(&NOTIFY_WRITE);
			signal_hooks(libc::SIGTERM);
			std::thread::sleep(Duration::from_secs(5));
			// The command did not end by itself.
			signal_hooks(libc::SIGKILL);
			nix_compat::log::logger::stop();
			let _ = std::io::Write::write_all(
				&mut std::io::stderr(),
				format!("error: {MESSAGE}\n").as_bytes(),
			);
			std::process::exit(1);
		});
	if spawned.is_err() {
		return;
	}
	for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
		// SAFETY: the handler only stores to atomics and writes to a pipe.
		unsafe {
			let mut action: libc::sigaction = std::mem::zeroed();
			action.sa_sigaction = handle as extern "C" fn(libc::c_int) as usize;
			libc::sigemptyset(&mut action.sa_mask);
			libc::sigaction(signal, &action, std::ptr::null_mut());
		}
	}
}

/// Close the descriptor in `slot` once, whoever comes first.
fn close(slot: &AtomicI32) {
	let fd = slot.swap(-1, Ordering::Relaxed);
	if fd != -1 {
		// SAFETY: the slot owned the descriptor and no longer names it.
		unsafe { libc::close(fd) };
	}
}

/// Give up the pipes of the parent in a process forked without `exec`, which
/// has no watcher. With a copy of them it would keep the parent's waiting
/// loops asleep, and a signal to it would interrupt the parent. The flag that
/// its own signals set still works.
pub fn forked() {
	close(&WAKE);
	close(&NOTIFY);
	close(&NOTIFY_WRITE);
}

fn signal_hooks(signal: libc::c_int) {
	for group in GROUPS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
		// SAFETY: signalling a process group this process started.
		unsafe { libc::kill(-group, signal) };
	}
}

/// A build hook's process group, signalled if the command is interrupted.
pub(crate) fn register(group: libc::pid_t) {
	GROUPS.lock().unwrap_or_else(|e| e.into_inner()).push(group);
	if interrupted() {
		// SAFETY: as in `signal_hooks`.
		unsafe { libc::kill(-group, libc::SIGTERM) };
	}
}

pub(crate) fn unregister(group: libc::pid_t) {
	GROUPS
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.retain(|other| *other != group);
}
