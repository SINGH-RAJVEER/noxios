//! Ends some work at each of its system calls, for tests of what it leaves.
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// Says to the test binary that it is the process to end, and where.
const HELD: &str = "NOXI_TEST_HELD";

/// `false` if the thread is gone, because a signal ended its process.
fn trace(request: impl TryInto<u32>, thread: libc::pid_t, data: libc::c_long) -> bool {
	let request = request.try_into().ok().expect("a request") as _;
	// SAFETY: these requests only use the numbers they get.
	let result = unsafe { libc::ptrace(request, thread, 0 as libc::c_long, data) };
	let error = std::io::Error::last_os_error();
	assert!(
		result != -1 || error.raw_os_error() == Some(libc::ESRCH),
		"{error}"
	);
	result != -1
}

/// The next change of the thread: the signal it stopped with, or `None` if it
/// is gone.
fn wait(thread: libc::pid_t) -> Option<libc::c_int> {
	let mut status = 0;
	// SAFETY: `status` is a place for the result.
	let found = unsafe { libc::waitpid(thread, &mut status, libc::__WALL) };
	(found == thread && libc::WIFSTOPPED(status)).then(|| libc::WSTOPSIG(status))
}

/// Do `work` in the test `name`, which calls this function, in a process of
/// its own, and send `signal` when it is held before or after its call number
/// `at`. `false` if there are fewer.
fn end_at(name: &str, directory: &Path, signal: libc::c_int, at: usize) -> bool {
	let temporary = directory.join("tmp");
	fs::create_dir(&temporary).unwrap();
	let ready = temporary.with_extension("ready");
	let mut child = Command::new(std::env::current_exe().unwrap())
		.args(["--exact", "--nocapture", name])
		.env(HELD, directory)
		.env("TMPDIR", &temporary)
		.stdin(Stdio::piped())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.spawn()
		.unwrap();
	let thread: libc::pid_t = loop {
		if let Some(line) = fs::read_to_string(&ready)
			.ok()
			.and_then(|text| Some(text.strip_suffix('\n')?.to_owned()))
		{
			break line.parse().unwrap();
		}
		assert!(child.try_wait().unwrap().is_none(), "{name} is no test");
		std::thread::sleep(Duration::from_millis(1));
	};
	let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_EXITKILL;
	assert!(trace(libc::PTRACE_SEIZE, thread, options.into()));
	assert!(trace(libc::PTRACE_INTERRUPT, thread, 0));
	wait(thread).expect("the thread waits to begin");
	child.stdin.take().unwrap().write_all(b"\n").unwrap();
	let mut calls = 0;
	let mut sent = false;
	let mut pass = 0;
	loop {
		let step = if sent {
			libc::PTRACE_CONT
		} else {
			libc::PTRACE_SYSCALL
		};
		if !trace(step, thread, pass.into()) {
			assert!(sent, "it ended before the signal");
			while wait(thread).is_some() {}
			break;
		}
		pass = match wait(thread) {
			None => break,
			// A system call begins or ends.
			Some(stop) if stop == libc::SIGTRAP | 0x80 => {
				if calls == at && !sent {
					sent = true;
					// SAFETY: kill only sends a signal.
					unsafe { libc::kill(child.id() as libc::pid_t, signal) };
					if signal == libc::SIGKILL {
						wait(thread);
						break;
					}
					// Time for the other thread to do what it can now.
					std::thread::sleep(Duration::from_millis(5));
				}
				calls += 1;
				0
			}
			Some(libc::SIGTRAP) => 0,
			Some(signal) => signal,
		};
	}
	child.wait().unwrap();
	fs::remove_file(ready).unwrap();
	sent
}

/// For each system call of `work`: make its files with `prepare`, let it run
/// in another process that gets `signal` at that call, and look at what is
/// left with `check`. All get a directory. TMPDIR is `tmp` in it. `work`
/// calls the function it gets when the part to look at begins.
pub(super) fn at_each_call(
	name: &str,
	signal: libc::c_int,
	prepare: impl Fn(&Path) + Sync,
	work: impl FnOnce(&Path, &dyn Fn()),
	check: impl Fn(&Path) + Sync,
) {
	if let Some(directory) = std::env::var_os(HELD) {
		let directory = Path::new(&directory);
		work(directory, &|| {
			// SAFETY: gettid has no conditions.
			let thread = unsafe { libc::gettid() };
			fs::write(directory.join("tmp.ready"), format!("{thread}\n")).unwrap();
			std::io::stdin().read_exact(&mut [0]).unwrap();
		});
		// SAFETY: this ends the process, without what the test harness does.
		unsafe { libc::_exit(0) };
	}
	let (_, name) = name.split_once("::").expect("a path of a test");
	let (next, done) = (AtomicUsize::new(0), AtomicBool::new(false));
	std::thread::scope(|scope| {
		for _ in 0..8 {
			scope.spawn(|| {
				while !done.load(Ordering::Relaxed) {
					let at = next.fetch_add(1, Ordering::Relaxed);
					let directory = tempfile::tempdir().unwrap();
					prepare(directory.path());
					if !end_at(name, directory.path(), signal, at) {
						done.store(true, Ordering::Relaxed);
					}
					check(directory.path());
				}
			});
		}
	});
	assert!(next.into_inner() > 30, "the calls were not seen");
}
