//! Temporary directories that only the user can read, and runs of commands
//! that use them. Both end with this process, also if a signal ends it: a
//! copy of a flake or a record of an evaluation can hold secrets. What a
//! killed process left is removed by the next one that needs a directory.
use std::fs;
use std::io::{self, Read, Write};
use std::ops::Deref;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

/// What to end and remove if a signal ends this process.
struct Live {
	directories: Vec<PathBuf>,
	children: Vec<u32>,
	/// What was done for good, to say if a signal ends the process.
	done: Option<String>,
}

static LIVE: Mutex<Live> = Mutex::new(Live {
	directories: Vec::new(),
	children: Vec::new(),
	done: None,
});

fn live() -> MutexGuard<'static, Live> {
	LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

/// While this lives, a signal does not end the process. What is done
/// meanwhile is done as a whole, and nothing is created after the temporary
/// directories were removed. It must be dropped before a [`Scratch`] is
/// created or dropped and before [`output`] is called.
pub(super) struct Hold(MutexGuard<'static, Live>);

pub(super) fn hold() -> Hold {
	Hold(live())
}

impl Hold {
	/// Something that stays was done, and is said if a signal waits.
	pub(super) fn done(&mut self, what: String) {
		self.0.done = Some(what);
	}
}

/// The names of the directories begin with this.
const PREFIX: &str = "noxi-inputs-";

/// Whether `path` is a temporary directory of this or another process.
pub(super) fn is_temporary(path: &Path) -> bool {
	path.file_name()
		.is_some_and(|name| name.to_string_lossy().starts_with(PREFIX))
		&& path
			.parent()
			.and_then(|parent| fs::canonicalize(parent).ok())
			.is_some_and(|parent| {
				fs::canonicalize(std::env::temp_dir()).is_ok_and(|temporary| temporary == parent)
			})
}

/// Lock a directory for as long as the returned file is open. `None` if
/// another process has the lock, or if there are no locks here.
fn try_lock(directory: &Path) -> Option<fs::File> {
	let file = fs::File::open(directory).ok()?;
	// SAFETY: flock only takes the descriptor, which is open.
	let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
	(result == 0).then_some(file)
}

/// Remove a directory. A child of a child can still write to it, and a
/// directory in it can be read-only.
fn remove(directory: &Path) -> io::Result<()> {
	fn open_all(directory: &Path) {
		let _ = fs::set_permissions(directory, fs::Permissions::from_mode(0o700));
		for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
			if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
				open_all(&entry.path());
			}
		}
	}
	let mut result = Ok(());
	for attempt in 0..5 {
		if attempt > 0 {
			std::thread::sleep(Duration::from_millis(20 << attempt));
			open_all(directory);
		}
		result = match fs::remove_dir_all(directory) {
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
			result => result,
		};
		if result.is_ok() {
			break;
		}
	}
	result
}

/// Remove the directories of processes that were killed: those that nobody
/// has locked, although they are older than `new`.
pub(super) fn sweep(temporary: &Path, new: Duration) {
	for entry in fs::read_dir(temporary).into_iter().flatten().flatten() {
		// SAFETY: geteuid has no conditions.
		let mine =
			|found: &fs::Metadata| found.is_dir() && found.uid() == unsafe { libc::geteuid() };
		let old = entry.file_name().to_string_lossy().starts_with(PREFIX)
			&& entry.metadata().is_ok_and(|found| {
				mine(&found)
					&& found
						.modified()
						.is_ok_and(|then| then.elapsed().is_ok_and(|age| age > new))
			});
		if old && let Some(_lock) = try_lock(&entry.path()) {
			let _ = remove(&entry.path());
		}
	}
}

/// Where the signal handler writes the number of the signal.
static SIGNALS: AtomicI32 = AtomicI32::new(-1);

const ENDING: [libc::c_int; 4] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT];

extern "C" fn note_signal(signal: libc::c_int) {
	let byte = signal as u8;
	// SAFETY: write is async-signal-safe, and `byte` outlives the call.
	unsafe {
		libc::write(
			SIGNALS.load(Ordering::Relaxed),
			std::ptr::from_ref(&byte).cast(),
			1,
		);
	}
}

/// Send `signal` to the children, which can have builds to end, and kill
/// those that do not end soon. The caller has locked the list of them, so
/// none is reaped and each number still belongs to its child.
fn end(children: &[u32], signal: libc::c_int) {
	let send = |signal| {
		for child in children {
			// SAFETY: kill only sends a signal.
			unsafe { libc::kill(*child as libc::pid_t, signal) };
		}
	};
	let ended = |child: &u32| {
		// SAFETY: `info` is plain data that waitid fills in. WNOWAIT leaves
		// the child to be reaped.
		unsafe {
			let mut info: libc::siginfo_t = std::mem::zeroed();
			let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
			libc::waitid(libc::P_PID, *child, &mut info, options) != 0 || info.si_pid() != 0
		}
	};
	send(signal);
	let start = Instant::now();
	while !children.iter().all(ended) && start.elapsed() < Duration::from_secs(1) {
		std::thread::sleep(Duration::from_millis(5));
	}
	send(libc::SIGKILL);
	while !children.iter().all(ended) && start.elapsed() < Duration::from_secs(5) {
		std::thread::sleep(Duration::from_millis(5));
	}
}

/// Clean up when a signal arrives, and then let it do what it does. A signal
/// that this process ignores stays ignored.
fn watch_signals() -> io::Result<()> {
	let mut ends: [RawFd; 2] = [-1; 2];
	// SAFETY: `ends` has room for both descriptors.
	if unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
		return Err(io::Error::last_os_error());
	}
	SIGNALS.store(ends[1], Ordering::Relaxed);
	let read = ends[0];
	std::thread::Builder::new()
		.name("cleanup".into())
		.spawn(move || {
			let mut byte = 0u8;
			// SAFETY: `byte` has room for the one byte that is read.
			while unsafe { libc::read(read, std::ptr::from_mut(&mut byte).cast(), 1) } != 1 {}
			let signal = libc::c_int::from(byte);
			// Kept until the process is gone, so that nothing is created after
			// this and no child is started.
			let live = live();
			end(&live.children, signal);
			let mut said = Vec::new();
			for directory in &live.directories {
				if let Err(error) = remove(directory) {
					said.push(format!(
						"the temporary directory '{}' could not be removed: {error}",
						directory.display()
					));
				}
			}
			said.extend(live.done.clone());
			for line in said {
				// Nobody may be there to read it.
				let _ = writeln!(io::stderr(), "{}", super::plain(&line));
			}
			// SAFETY: this puts the default action back and ends the process
			// with the signal it got.
			unsafe {
				libc::signal(signal, libc::SIG_DFL);
				libc::kill(libc::getpid(), signal);
			}
			std::thread::sleep(Duration::from_secs(1));
			// SAFETY: the signal did not end the process, as in a container
			// whose first process this is.
			unsafe { libc::_exit(128 + signal) };
		})?;
	for signal in ENDING {
		// SAFETY: both structures are plain data that sigaction fills in and
		// reads, and the handler is async-signal-safe.
		unsafe {
			let mut action: libc::sigaction = std::mem::zeroed();
			libc::sigaction(signal, std::ptr::null(), &mut action);
			if action.sa_sigaction == libc::SIG_IGN {
				continue;
			}
			action.sa_sigaction = note_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
			action.sa_flags = libc::SA_RESTART;
			libc::sigemptyset(&mut action.sa_mask);
			libc::sigaction(signal, &action, std::ptr::null_mut());
		}
	}
	Ok(())
}

/// A temporary directory that only the user can enter.
pub(super) struct Scratch {
	directory: tempfile::TempDir,
	/// It says that this process uses the directory.
	_lock: Option<fs::File>,
}

impl Scratch {
	pub(super) fn new() -> io::Result<Self> {
		static WATCH: Once = Once::new();
		let mut watching = Ok(());
		WATCH.call_once(|| watching = watch_signals());
		watching?;
		static SWEEP: Once = Once::new();
		SWEEP.call_once(|| sweep(&std::env::temp_dir(), Duration::from_secs(60)));
		// Registered under the lock, so that a signal finds it.
		let mut live = live();
		let directory = tempfile::Builder::new()
			.prefix(PREFIX)
			.permissions(fs::Permissions::from_mode(0o700))
			.tempdir()?;
		live.directories.push(directory.path().to_owned());
		Ok(Self {
			_lock: try_lock(directory.path()),
			directory,
		})
	}

	/// Create the empty file `name`, which only the user can read.
	pub(super) fn file(&self, name: &str) -> io::Result<PathBuf> {
		let path = self.join(name);
		let _hold = hold();
		fs::OpenOptions::new()
			.write(true)
			.create_new(true)
			.mode(0o600)
			.open(&path)?;
		Ok(path)
	}
}

impl Deref for Scratch {
	type Target = Path;
	fn deref(&self) -> &Path {
		self.directory.path()
	}
}

impl Drop for Scratch {
	fn drop(&mut self) {
		// Forgotten only once it is gone.
		let _ = remove(self);
		live().directories.retain(|path| **path != **self);
	}
}

/// How a command that was run ended.
pub(super) enum Ended {
	Output(Output),
	/// It took longer than its limit and was killed.
	TimedOut,
}

fn collect(stream: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
	std::thread::spawn(move || {
		let mut bytes = Vec::new();
		if let Some(mut stream) = stream {
			let _ = stream.read_to_end(&mut bytes);
		}
		bytes
	})
}

/// Run `command`, which is killed after `limit` and if this process ends.
pub(super) fn output(command: &mut Command, limit: Option<Duration>) -> io::Result<Ended> {
	let mut child: Child = {
		let mut live = live();
		let child = command.spawn()?;
		live.children.push(child.id());
		child
	};
	let (stdout, stderr) = (collect(child.stdout.take()), collect(child.stderr.take()));
	let start = Instant::now();
	let mut pause = Duration::from_millis(1);
	let mut timed_out = false;
	let status = loop {
		{
			let mut live = live();
			if let Some(status) = child.try_wait()? {
				live.children.retain(|id| *id != child.id());
				break status;
			}
		}
		if !timed_out && limit.is_some_and(|limit| start.elapsed() >= limit) {
			timed_out = true;
			child.kill()?;
		}
		std::thread::sleep(pause);
		pause = (pause * 2).min(Duration::from_millis(20));
	};
	if timed_out {
		// What it started can still hold the other ends of its streams.
		return Ok(Ended::TimedOut);
	}
	Ok(Ended::Output(Output {
		status,
		stdout: stdout.join().unwrap_or_default(),
		stderr: stderr.join().unwrap_or_default(),
	}))
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::process::Stdio;

	fn mode(path: &Path) -> u32 {
		fs::metadata(path).unwrap().permissions().mode() & 0o777
	}

	#[test]
	fn only_the_user_can_read_what_is_temporary() {
		let scratch = Scratch::new().unwrap();
		let file = scratch.file("record").unwrap();
		assert_eq!((mode(&scratch), mode(&file)), (0o700, 0o600));
		let path = scratch.to_owned();
		drop(scratch);
		assert!(!path.exists());
	}

	#[test]
	fn only_what_nobody_uses_is_swept() {
		let temporary = tempfile::tempdir().unwrap();
		let make = |name: &str| {
			let path = temporary.path().join(name);
			fs::create_dir(&path).unwrap();
			path
		};
		let (dead, live) = (make("noxi-inputs-a"), make("noxi-inputs-b"));
		let other = make("noxi-c");
		fs::create_dir(dead.join("sub")).unwrap();
		fs::write(dead.join("sub/file"), "").unwrap();
		fs::set_permissions(dead.join("sub"), fs::Permissions::from_mode(0o500)).unwrap();
		let _lock = try_lock(&live).unwrap();
		sweep(temporary.path(), Duration::from_secs(60));
		assert!(dead.exists());
		sweep(temporary.path(), Duration::ZERO);
		assert!(!dead.exists() && live.exists() && other.exists());
	}

	#[test]
	fn a_command_is_ended_at_its_limit() {
		let start = Instant::now();
		let ended = output(
			Command::new("sleep").arg("60").stdout(Stdio::piped()),
			Some(Duration::from_millis(50)),
		)
		.unwrap();
		assert!(matches!(ended, Ended::TimedOut));
		assert!(start.elapsed() < Duration::from_secs(30));
	}
}
