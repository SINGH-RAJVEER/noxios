//! Running a builder in a Linux sandbox, following CppNix's
//! `ChrootLinuxDerivationBuilder`: private user, PID, mount, IPC, UTS and
//! (except for fixed-output derivations) network namespaces, a chroot with
//! only the input closure, and output read from a pseudoterminal.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{BuildError, FailureStatus, Result};

/// The uid and gid the builder runs as inside its user namespace.
pub const SANDBOX_UID: u32 = 1000;
pub const SANDBOX_GID: u32 = 100;

/// One host path made visible in the chroot.
#[derive(Clone, Debug)]
pub struct Bind {
	/// Absolute path inside the sandbox.
	pub target: PathBuf,
	/// Path on the host.
	pub source: PathBuf,
	pub optional: bool,
}

/// A builder that is part of this program. It runs in the builder's process,
/// as the builder's user and in its sandbox, and passes messages to the log.
/// The process is a fork of a possibly threaded one, so it must not use
/// anything of the parent's that other threads lock, such as the store or the
/// logger.
pub type Builtin<'a> = &'a dyn Fn(&mut dyn FnMut(&str)) -> std::result::Result<(), String>;

/// A program that builds the derivation in place of its builder, as
/// CppNix's `ExternalDerivationBuilder` runs one: outside the sandbox,
/// with this process's environment, `program` as its own `argv[0]`, and
/// reporting itself that it started (`\2`) as the sandbox helper would.
#[derive(Clone, Debug)]
pub struct External {
	pub program: PathBuf,
	pub args: Vec<std::ffi::OsString>,
}

/// Everything the sandboxed child needs, prepared before forking.
pub struct SandboxSpec<'a> {
	pub chroot_root: PathBuf,
	/// Whether the builder runs in namespaces and the chroot. Without it
	/// (`sandbox = false`), it runs directly on the host in its own
	/// session, in `build_dir_in_sandbox`, as CppNix's unsandboxed builds do.
	pub chroot: bool,
	pub store_dir: PathBuf,
	pub binds: Vec<Bind>,
	/// Whether the build is cut off from the network (not a fixed-output
	/// derivation).
	pub sandboxed: bool,
	/// The host uid and gid of the build user the sandbox user maps to;
	/// `None` maps it to the calling user, as CppNix does without build
	/// users.
	pub build_user: Option<(u32, u32)>,
	/// The build user's supplementary groups, which an unsandboxed
	/// builder runs with.
	pub build_user_groups: Vec<u32>,
	pub kvm: bool,
	pub shm_size: String,
	pub allow_new_privileges: bool,
	/// Fail when the helper cannot drop supplementary groups
	/// (`require-drop-supplementary-groups`).
	pub require_drop_supplementary_groups: bool,
	pub filter_syscalls: bool,
	pub build_dir_in_sandbox: PathBuf,
	/// Where the builder starts, if not in `build_dir_in_sandbox`.
	pub working_dir: Option<PathBuf>,
	/// Run instead of `builder`.
	pub builtin: Option<Builtin<'a>>,
	/// Run instead of `builder`, without a chroot (`chroot` is false), in
	/// `build_dir_in_sandbox`.
	pub external: Option<External>,
	/// The derivation, as its path is printed in errors.
	pub drv_path: String,
	pub builder: Vec<u8>,
	pub args: Vec<Vec<u8>>,
	pub env: Vec<Vec<u8>>,
	pub max_silent_time: u64,
	pub timeout: u64,
	/// For a shell in the sandbox of a failed build: give the program its
	/// output's pseudoterminal as controlling terminal and standard input,
	/// and call this with the master again and again while it runs. Builds
	/// read from `/dev/null` and have no terminal.
	pub terminal: Option<&'a dyn Fn(RawFd)>,
}

/// How the builder process ended.
pub struct ExitStatus(pub libc::c_int);

impl ExitStatus {
	pub fn success(&self) -> bool {
		libc::WIFEXITED(self.0) && libc::WEXITSTATUS(self.0) == 0
	}

	/// The exit code, unless a signal ended the process.
	pub fn code(&self) -> Option<u8> {
		libc::WIFEXITED(self.0).then(|| libc::WEXITSTATUS(self.0) as u8)
	}

	/// CppNix's `statusToString`.
	pub fn describe(&self) -> String {
		let status = self.0;
		if libc::WIFEXITED(status) {
			if libc::WEXITSTATUS(status) == 0 {
				"succeeded".to_owned()
			} else {
				format!("failed with exit code {}", libc::WEXITSTATUS(status))
			}
		} else if libc::WIFSIGNALED(status) {
			let sig = libc::WTERMSIG(status);
			// SAFETY: strsignal returns a static or thread-local string.
			let description = unsafe { CStr::from_ptr(libc::strsignal(sig)) };
			format!(
				"failed due to signal {sig} ({})",
				description.to_string_lossy()
			)
		} else {
			"died abnormally".to_owned()
		}
	}
}

fn cstring(bytes: &[u8]) -> io::Result<CString> {
	CString::new(bytes)
		.map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "string contains a NUL byte"))
}

fn cpath(path: &Path) -> io::Result<CString> {
	cstring(path.as_os_str().as_bytes())
}

/// An error in the words of CppNix's `SysError`.
fn sys_error(what: &str, error: &io::Error) -> io::Error {
	let reason = match error.raw_os_error() {
		Some(code) => {
			// SAFETY: strerror returns a static or thread-local string.
			let text = unsafe { CStr::from_ptr(libc::strerror(code)) };
			text.to_string_lossy().into_owned()
		}
		None => error.to_string(),
	};
	io::Error::new(error.kind(), format!("{what}: {reason}"))
}

fn check(ret: libc::c_int, what: impl FnOnce() -> String) -> io::Result<()> {
	if ret == -1 {
		return Err(sys_error(&what(), &io::Error::last_os_error()));
	}
	Ok(())
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
	let mut fds = [0; 2];
	// SAFETY: `fds` has room for two descriptors.
	check(
		unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
		|| "creating a pipe".to_owned(),
	)?;
	// SAFETY: pipe2 returned two new descriptors.
	Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Create the chroot skeleton: `root/tmp`, `root/etc`, and the store
/// directory, as CppNix's `setupBuildChroot` does.
pub fn setup_chroot(
	chroot_parent: &Path,
	store_dir: &Path,
	sandboxed: bool,
	build_gid: Option<u32>,
) -> io::Result<PathBuf> {
	noxi_store::delete_path(chroot_parent).map_err(io::Error::other)?;
	fs::DirBuilder::new().mode(0o700).create(chroot_parent)?;
	let root = chroot_parent.join("root");
	fs::DirBuilder::new().mode(0o750).create(&root)?;
	fs::set_permissions(&root, fs::Permissions::from_mode(0o750))?;
	if let Some(gid) = build_gid {
		std::os::unix::fs::chown(&root, Some(0), Some(gid))?;
	}
	let tmp = root.join("tmp");
	fs::create_dir_all(&tmp)?;
	fs::set_permissions(&tmp, fs::Permissions::from_mode(0o1777))?;
	fs::create_dir_all(root.join("etc"))?;
	if sandboxed {
		fs::write(
			root.join("etc/hosts"),
			"127.0.0.1 localhost\n::1 localhost\n",
		)?;
	}
	let chroot_store = root.join(store_dir.strip_prefix("/").unwrap_or(store_dir));
	fs::create_dir_all(&chroot_store)?;
	fs::set_permissions(&chroot_store, fs::Permissions::from_mode(0o1775))?;
	if let Some(gid) = build_gid {
		std::os::unix::fs::chown(&chroot_store, Some(0), Some(gid))?;
	}
	Ok(root)
}

/// Run the builder described by `spec`, passing its output to `log`.
/// Returns how it exited.
pub fn run(spec: &SandboxSpec<'_>, log: &mut dyn FnMut(&[u8])) -> Result<ExitStatus> {
	run_cancellable(spec, &mut || {}, log, &|| false)
}

/// Run a builder with cooperative cancellation in the parent. Killing the
/// PID-namespace init also kills its descendants; `Builder` reaps it.
/// `started` is called once the builder reports that its environment is
/// set up, before any of its output.
pub fn run_cancellable(
	spec: &SandboxSpec<'_>,
	started: &mut dyn FnMut(),
	log: &mut dyn FnMut(&[u8]),
	cancelled: &dyn Fn() -> bool,
) -> Result<ExitStatus> {
	// A sibling fork must not inherit this attempt's PID-pipe writer.
	// CLOEXEC alone is insufficient: parents wait for EOF before allowing
	// the builders to exec. Serialize that handshake, not the builds.
	static STARTUP: Mutex<()> = Mutex::new(());
	let startup = STARTUP.lock().unwrap_or_else(|error| error.into_inner());
	if cancelled() {
		return Err(BuildError::Cancelled);
	}
	// The pseudoterminal that carries the builder's output.
	// SAFETY: posix_openpt has no memory-safety preconditions.
	let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
	check(master, || "opening pseudoterminal master".to_owned())?;
	// SAFETY: posix_openpt returned a new descriptor.
	let master = unsafe { OwnedFd::from_raw_fd(master) };
	// SAFETY: `master` is a pseudoterminal master.
	check(unsafe { libc::unlockpt(master.as_raw_fd()) }, || {
		"unlocking pseudoterminal".to_owned()
	})?;
	let mut name = [0 as libc::c_char; 128];
	// SAFETY: `name` has the length passed.
	if unsafe { libc::ptsname_r(master.as_raw_fd(), name.as_mut_ptr(), name.len()) } != 0 {
		return Err(io::Error::last_os_error().into());
	}
	// SAFETY: ptsname_r wrote a NUL-terminated string.
	let slave_name = unsafe { CStr::from_ptr(name.as_ptr()) }.to_owned();
	// As CppNix does, give the build user the terminal it writes to.
	if let Some((uid, _)) = spec.build_user {
		// SAFETY: `slave_name` is a NUL-terminated path.
		check(unsafe { libc::chmod(slave_name.as_ptr(), 0o600) }, || {
			"changing mode of pseudoterminal slave".to_owned()
		})?;
		// SAFETY: as above.
		check(unsafe { libc::chown(slave_name.as_ptr(), uid, 0) }, || {
			"changing owner of pseudoterminal slave".to_owned()
		})?;
	}

	let (sync_read, sync_write) = pipe()?;
	let (pid_read, pid_write) = pipe()?;
	let child_plan = ChildPlan::new(spec)?;

	// SAFETY: the helper only runs code that does not rely on other threads.
	let helper = unsafe { libc::fork() };
	check(helper, || "forking the sandbox helper".to_owned())?;
	if helper == 0 {
		drop(pid_read);
		drop(sync_write);
		let code = helper_main(
			&slave_name,
			spec,
			sync_read.as_raw_fd(),
			pid_write.as_raw_fd(),
			&child_plan,
		);
		// SAFETY: exiting the forked helper without running destructors.
		unsafe { libc::_exit(code) };
	}
	drop(pid_write);
	drop(sync_read);

	let helper_status = wait_pid(helper)?;
	let mut pid_text = String::new();
	File::from(pid_read).read_to_string(&mut pid_text)?;
	let pid: libc::pid_t = match pid_text.trim().parse() {
		Ok(pid) if libc::WIFEXITED(helper_status) && libc::WEXITSTATUS(helper_status) == 0 => pid,
		_ => {
			let mut output = Vec::new();
			let _ = read_available(&master, &mut output);
			return Err(BuildError::Other(format!(
				"unable to start build process: {}{}",
				ExitStatus(helper_status).describe(),
				setup_error(&output)
			)));
		}
	};

	let builder = Builder(Some(pid));
	let mut sync_write = File::from(sync_write);
	let setup = (|| -> io::Result<()> {
		if !spec.chroot {
			return Ok(());
		}
		let proc = PathBuf::from(format!("/proc/{pid}"));
		// SAFETY: getuid and getgid cannot fail.
		let (uid, gid) = spec
			.build_user
			.unwrap_or_else(|| unsafe { (libc::getuid(), libc::getgid()) });
		fs::write(proc.join("uid_map"), format!("{SANDBOX_UID} {uid} 1"))?;
		fs::write(proc.join("setgroups"), "deny")?;
		fs::write(proc.join("gid_map"), format!("{SANDBOX_GID} {gid} 1"))?;
		fs::write(
			spec.chroot_root.join("etc/passwd"),
			format!(
				"root:x:0:0:Nix build user:{0}:/noshell\nnixbld:x:{SANDBOX_UID}:{SANDBOX_GID}:Nix build user:{0}:/noshell\nnobody:x:65534:65534:Nobody:/:/noshell\n",
				spec.build_dir_in_sandbox.display()
			),
		)?;
		fs::write(
			spec.chroot_root.join("etc/group"),
			format!("root:x:0:\nnixbld:!:{SANDBOX_GID}:\nnogroup:x:65534:\n"),
		)?;
		Ok(())
	})();
	let ok = setup.is_ok();
	let _ = sync_write.write_all(if ok { b"1\n" } else { b"0\n" });
	drop(sync_write);
	if let Err(e) = setup {
		return Err(BuildError::Other(format!(
			"setting up the build user namespace: {e}"
		)));
	}

	// Read setup messages until the child reports it is ready.
	let mut reader = PtyReader::new(master);
	let mut messages = Vec::new();
	let image = loop {
		match reader.read_line()? {
			Some(line) if line.first() == Some(&2) => {
				let kb = std::str::from_utf8(&line[1..]).ok();
				break kb.and_then(|kb| kb.trim().parse::<u64>().ok());
			}
			Some(line) if line.first() == Some(&1) => {
				let rest = reader.read_rest()?;
				let status = builder.wait()?;
				return Err(BuildError::Other(format!(
					"\n… while setting up the build environment\n\nerror: {}{}",
					String::from_utf8_lossy(&rest).trim_end(),
					if libc::WIFEXITED(status) {
						String::new()
					} else {
						format!(" ({})", ExitStatus(status).describe())
					}
				)));
			}
			Some(line) => {
				let line = String::from_utf8_lossy(&line).into_owned();
				tracing::debug!("sandbox setup: {line}");
				messages.push(line);
			}
			// `processSandboxSetupMessages`: `readLine` fails at the end of
			// the output, and the error names the messages read so far.
			None => {
				let status = builder.wait()?;
				return Err(BuildError::Other(format!(
					"\n… while waiting for the build environment for '{}' to initialize ({}, previous messages: {})\n\nerror: unexpected EOF reading a line",
					spec.drv_path,
					ExitStatus(status).describe(),
					messages.join("|")
				)));
			}
		}
	};

	// Forward the builder's output until it closes the terminal.
	drop(startup);
	started();
	crate::adaptive::builder_started(pid, image.map(|kb| kb.saturating_mul(1024)));
	let start = Instant::now();
	let mut last_output = Instant::now();
	let mut timed_out = None;
	loop {
		if cancelled() {
			return Err(BuildError::Cancelled);
		}
		if let Some(terminal) = spec.terminal {
			terminal(reader.fd.as_raw_fd());
		}
		let wait = Some(
			poll_timeout(spec, start, last_output)
				.unwrap_or(Duration::from_millis(100))
				.min(Duration::from_millis(100)),
		);
		match reader.poll(wait)? {
			Poll::Data(data) => {
				last_output = Instant::now();
				log(&data);
			}
			Poll::Eof => break,
			Poll::Timeout => {
				if spec.timeout != 0 && start.elapsed() >= Duration::from_secs(spec.timeout) {
					timed_out = Some(format!("timed out after {} seconds", spec.timeout));
				} else if spec.max_silent_time != 0
					&& last_output.elapsed() >= Duration::from_secs(spec.max_silent_time)
				{
					timed_out = Some(format!("timed out after {} seconds", spec.max_silent_time));
				} else {
					continue;
				}
				break;
			}
		}
	}
	if let Some(message) = timed_out {
		drop(builder);
		return Err(BuildError::failed(FailureStatus::TimedOut, message));
	}
	// `unprepareBuild`: with the log closed the builder is presumed to have
	// terminated, but it may only have closed its end of the terminal, so
	// it is killed, with its process group or PID namespace, to be sure.
	// A program can close its output before it exits: GNU coreutils close
	// standard output and error in an `atexit` handler, and bash runs the
	// last command of `-c` in its own process. Killed in that window, a
	// successful builder fails with signal 9, as CppNix's sometimes do
	// under load. So the builder first gets a moment to exit by itself;
	// one that keeps running is killed as before.
	let mut builder = builder;
	let pid = builder.0.take().expect("builder is running");
	// The time limit holds here too, as it does for a builder that is
	// killed at once.
	let grace = match spec.timeout {
		0 => EXIT_GRACE,
		timeout => EXIT_GRACE.min(Duration::from_secs(timeout).saturating_sub(start.elapsed())),
	};
	let stopped = !exits_within(pid, grace, cancelled) && cancelled();
	// SAFETY: signalling our own child and its process group. An exited
	// builder stays a zombie until it is reaped, so its PID is not reused.
	unsafe {
		libc::kill(-pid, libc::SIGKILL);
		libc::kill(pid, libc::SIGKILL);
	}
	let (status, max_rss) = wait_pid_usage(pid)?;
	crate::adaptive::builder_exited(max_rss);
	if stopped {
		return Err(BuildError::Cancelled);
	}
	Ok(ExitStatus(status))
}

/// How long a builder whose log has closed has to exit by itself before
/// it is killed.
const EXIT_GRACE: Duration = Duration::from_millis(500);

/// Whether the child `pid` exits within `grace`, or before the build is
/// cancelled. It is not reaped.
fn exits_within(pid: libc::pid_t, grace: Duration, cancelled: &dyn Fn() -> bool) -> bool {
	let deadline = Instant::now() + grace;
	let mut look = Instant::now() + Duration::from_millis(100);
	let mut pause = Duration::from_micros(100);
	loop {
		// SAFETY: `info` is plain data that waitid fills in.
		let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
		// SAFETY: `info` is writable; WNOWAIT leaves the child waitable.
		let ret = unsafe {
			libc::waitid(
				libc::P_PID,
				pid as libc::id_t,
				&mut info,
				libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
			)
		};
		// SAFETY: waitid filled in a SIGCHLD record or left it zeroed.
		if ret == 0 && unsafe { info.si_pid() } == pid {
			return true;
		}
		if ret == -1 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
			return false;
		}
		if Instant::now() >= deadline {
			return false;
		}
		if Instant::now() >= look {
			if cancelled() {
				return false;
			}
			look = Instant::now() + Duration::from_millis(100);
		}
		std::thread::sleep(pause);
		pause = (pause * 2).min(Duration::from_millis(10));
	}
}

/// Reap `pid`, returning its status and the largest resident set, in
/// bytes, of it or of a descendant it waited for.
fn wait_pid_usage(pid: libc::pid_t) -> io::Result<(libc::c_int, u64)> {
	let mut status = 0;
	loop {
		// SAFETY: `usage` is plain data that wait4 fills in.
		let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
		// SAFETY: `status` and `usage` are writable.
		let ret = unsafe { libc::wait4(pid, &mut status, libc::__WALL, &mut usage) };
		if ret == pid {
			// Linux reports `ru_maxrss` in kilobytes.
			return Ok((status, usage.ru_maxrss.max(0) as u64 * 1024));
		}
		let error = io::Error::last_os_error();
		if error.raw_os_error() != Some(libc::EINTR) {
			return Err(error);
		}
	}
}

/// The started builder. Dropping it before [`Builder::wait`] kills and
/// reaps it, so no error return leaves it running.
struct Builder(Option<libc::pid_t>);

impl Builder {
	fn wait(mut self) -> io::Result<libc::c_int> {
		wait_pid(self.0.take().expect("not yet waited for"))
	}
}

impl Drop for Builder {
	fn drop(&mut self) {
		if let Some(pid) = self.0.take() {
			kill_and_wait(pid);
		}
	}
}

fn poll_timeout(spec: &SandboxSpec<'_>, start: Instant, last_output: Instant) -> Option<Duration> {
	let mut timeout: Option<Duration> = None;
	if spec.max_silent_time != 0 {
		timeout =
			Some(Duration::from_secs(spec.max_silent_time).saturating_sub(last_output.elapsed()));
	}
	if spec.timeout != 0 {
		let left = Duration::from_secs(spec.timeout).saturating_sub(start.elapsed());
		timeout = Some(timeout.map_or(left, |t| t.min(left)));
	}
	timeout
}

fn setup_error(output: &[u8]) -> String {
	match output.iter().position(|&b| b == 1) {
		Some(pos) => format!(": {}", String::from_utf8_lossy(&output[pos + 1..]).trim()),
		None => String::new(),
	}
}

fn read_available(fd: &OwnedFd, out: &mut Vec<u8>) -> io::Result<()> {
	let mut reader = PtyReader::new(fd.try_clone()?);
	while let Poll::Data(data) = reader.poll(Some(Duration::from_millis(10)))? {
		out.extend_from_slice(&data);
	}
	Ok(())
}

fn kill_and_wait(pid: libc::pid_t) {
	// SAFETY: signalling and reaping our own child.
	unsafe {
		// Unsandboxed builders lead their own session and process group.
		libc::kill(-pid, libc::SIGKILL);
		libc::kill(pid, libc::SIGKILL);
	}
	let _ = wait_pid(pid);
}

fn wait_pid(pid: libc::pid_t) -> io::Result<libc::c_int> {
	let mut status = 0;
	loop {
		// SAFETY: `status` is writable.
		let ret = unsafe { libc::waitpid(pid, &mut status, libc::__WALL) };
		if ret == pid {
			return Ok(status);
		}
		let error = io::Error::last_os_error();
		if error.raw_os_error() != Some(libc::EINTR) {
			return Err(error);
		}
	}
}

enum Poll {
	Data(Vec<u8>),
	Eof,
	Timeout,
}

struct PtyReader {
	fd: OwnedFd,
	pending: Vec<u8>,
}

impl PtyReader {
	fn new(fd: OwnedFd) -> Self {
		Self {
			fd,
			pending: Vec::new(),
		}
	}

	fn poll(&mut self, timeout: Option<Duration>) -> io::Result<Poll> {
		if !self.pending.is_empty() {
			return Ok(Poll::Data(std::mem::take(&mut self.pending)));
		}
		let mut pfd = libc::pollfd {
			fd: self.fd.as_raw_fd(),
			events: libc::POLLIN,
			revents: 0,
		};
		let ms = timeout
			.map(|t| t.as_millis().min(i32::MAX as u128) as i32)
			.unwrap_or(-1);
		loop {
			// SAFETY: one valid pollfd.
			let ret = unsafe { libc::poll(&mut pfd, 1, ms) };
			if ret == 0 {
				return Ok(Poll::Timeout);
			}
			if ret > 0 {
				break;
			}
			let error = io::Error::last_os_error();
			if error.raw_os_error() != Some(libc::EINTR) {
				return Err(error);
			}
		}
		let mut buf = vec![0u8; 65536];
		loop {
			// SAFETY: `buf` has `buf.len()` writable bytes.
			let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
			if n > 0 {
				buf.truncate(n as usize);
				return Ok(Poll::Data(buf));
			}
			if n == 0 {
				return Ok(Poll::Eof);
			}
			let error = io::Error::last_os_error();
			match error.raw_os_error() {
				Some(libc::EINTR) => continue,
				// Linux reports EIO once every slave descriptor is closed.
				Some(libc::EIO) => return Ok(Poll::Eof),
				_ => return Err(error),
			}
		}
	}

	fn read_line(&mut self) -> io::Result<Option<Vec<u8>>> {
		loop {
			if let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
				let line: Vec<u8> = self.pending.drain(..=pos).collect();
				return Ok(Some(line[..line.len() - 1].to_vec()));
			}
			let mut pending = std::mem::take(&mut self.pending);
			match self.poll(None)? {
				Poll::Data(data) => {
					pending.extend_from_slice(&data);
					self.pending = pending;
				}
				// As `readLine` does, a line the output ends in the middle
				// of is lost.
				Poll::Eof | Poll::Timeout => return Ok(None),
			}
		}
	}

	fn read_rest(&mut self) -> io::Result<Vec<u8>> {
		let mut out = std::mem::take(&mut self.pending);
		while let Poll::Data(data) = self.poll(Some(Duration::from_secs(5)))? {
			out.extend_from_slice(&data);
		}
		Ok(out)
	}
}

/// Strings for the child, converted before forking.
struct ChildPlan {
	root: CString,
	store_in_root: CString,
	build_dir: CString,
	builder: CString,
	argv: Vec<CString>,
	envp: Vec<CString>,
	/// For a builtin builder: where the process's initial environment is in
	/// memory, and the variables it keeps.
	environment: Option<(std::ops::Range<usize>, Vec<(CString, CString)>)>,
}

impl ChildPlan {
	fn new(spec: &SandboxSpec<'_>) -> io::Result<Self> {
		let store_rel = spec.store_dir.strip_prefix("/").unwrap_or(&spec.store_dir);
		let base_name = spec
			.builder
			.rsplit(|&b| b == b'/')
			.next()
			.unwrap_or(&spec.builder)
			.to_vec();
		let mut argv = vec![cstring(&base_name)?];
		for arg in &spec.args {
			argv.push(cstring(arg)?);
		}
		let mut builder = cstring(&spec.builder)?;
		if let Some(external) = &spec.external {
			builder = cpath(&external.program)?;
			argv = vec![builder.clone()];
			for arg in &external.args {
				argv.push(cstring(arg.as_bytes())?);
			}
		}
		Ok(Self {
			root: cpath(&spec.chroot_root)?,
			store_in_root: cpath(&spec.chroot_root.join(store_rel))?,
			build_dir: cpath(
				spec.working_dir
					.as_ref()
					.unwrap_or(&spec.build_dir_in_sandbox),
			)?,
			builder,
			argv,
			envp: spec
				.env
				.iter()
				.map(|e| cstring(e))
				.collect::<io::Result<_>>()?,
			environment: match spec.builtin {
				Some(_) => Some((initial_environment()?, kept_environment()?)),
				None => None,
			},
		})
	}
}

/// Where `/proc/self/environ` reads from, which a forked process shares.
fn initial_environment() -> io::Result<std::ops::Range<usize>> {
	let stat = fs::read_to_string("/proc/self/stat")?;
	// The fields after the parenthesised command, which is the second one.
	let fields: Vec<&str> = stat
		.rsplit_once(')')
		.map_or("", |(_, rest)| rest)
		.split_whitespace()
		.collect();
	// `env_start` and `env_end` are fields 50 and 51.
	let field = |number: usize| fields.get(number - 3).and_then(|f| f.parse().ok());
	match (field(50), field(51)) {
		(Some(start), Some(end)) if start != 0 && start <= end => Ok(start..end),
		_ => Err(io::Error::other(
			"cannot find the environment in '/proc/self/stat'",
		)),
	}
}

/// The proxy variables, which downloads use and the reference's curl too.
fn kept_environment() -> io::Result<Vec<(CString, CString)>> {
	[
		"http_proxy",
		"https_proxy",
		"all_proxy",
		"no_proxy",
		"HTTP_PROXY",
		"HTTPS_PROXY",
		"ALL_PROXY",
		"NO_PROXY",
	]
	.into_iter()
	.filter_map(|name| Some((name, std::env::var_os(name)?)))
	.map(|(name, value)| Ok((cstring(name.as_bytes())?, cstring(value.as_bytes())?)))
	.collect()
}

/// Leave a builtin builder nothing of the parent's privileges and
/// environment: an exec would drop the capabilities it has in its user
/// namespace and replace its memory.
fn shed_parent(plan: &ChildPlan) -> io::Result<()> {
	#[repr(C)]
	struct Header {
		version: u32,
		pid: libc::c_int,
	}
	const LINUX_CAPABILITY_VERSION_3: u32 = 0x20080522;
	let header = Header {
		version: LINUX_CAPABILITY_VERSION_3,
		pid: 0,
	};
	let none = [0u32; 6];
	// SAFETY: a capability header and two sets of three words.
	check(
		unsafe { libc::syscall(libc::SYS_capset, &header, none.as_ptr()) } as libc::c_int,
		|| "dropping capabilities".to_owned(),
	)?;
	if let Some((initial, kept)) = &plan.environment {
		// SAFETY: this process has one thread, and nothing uses the old
		// environment once `environ` is cleared. The block is part of the
		// initial stack, which is writable and private to this process.
		unsafe {
			libc::clearenv();
			std::ptr::write_bytes(initial.start as *mut u8, 0, initial.len());
			for (name, value) in kept {
				libc::setenv(name.as_ptr(), value.as_ptr(), 1);
			}
		}
	}
	Ok(())
}

fn write_stderr(mut text: &[u8]) {
	while !text.is_empty() {
		// SAFETY: writing to our standard error.
		let n = unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
		if n > 0 {
			text = &text[n as usize..];
		} else if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
			return;
		}
	}
}

/// Run `builtin` in the builder's process and return its exit status.
fn run_builtin(builtin: Builtin<'_>) -> i32 {
	let mut log = |message: &str| write_stderr(message.as_bytes());
	let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| builtin(&mut log)));
	match result {
		Ok(Ok(())) => 0,
		Ok(Err(message)) => {
			let text = nix_compat::log::format_error(&message);
			write_stderr(format!("{text}\n").as_bytes());
			1
		}
		Err(_) => 1,
	}
}

/// The helper process: take the terminal as stderr, then create the
/// builder in new namespaces as a sibling (CLONE_PARENT).
fn helper_main(
	slave: &CStr,
	spec: &SandboxSpec<'_>,
	sync_read: RawFd,
	pid_write: RawFd,
	plan: &ChildPlan,
) -> i32 {
	let result = (|| -> io::Result<libc::pid_t> {
		open_slave(slave)?;
		// Drop the caller's supplementary groups before the new user
		// namespace makes it impossible, as CppNix's sandbox helper does.
		// SAFETY: setgroups with an empty list reads no memory.
		if spec.chroot && unsafe { libc::setgroups(0, std::ptr::null()) } == -1 {
			let error = io::Error::last_os_error();
			if error.raw_os_error() != Some(libc::EPERM) {
				return Err(io::Error::other(format!("setgroups failed: {error}")));
			}
			if spec.require_drop_supplementary_groups {
				return Err(io::Error::other(
					"setgroups failed. Set the require-drop-supplementary-groups option to false to skip this step.",
				));
			}
		}
		let mut flags = libc::CLONE_NEWPID
			| libc::CLONE_NEWNS
			| libc::CLONE_NEWIPC
			| libc::CLONE_NEWUTS
			| libc::CLONE_PARENT
			| libc::CLONE_NEWUSER
			| libc::SIGCHLD;
		if spec.sandboxed {
			flags |= libc::CLONE_NEWNET;
		}
		if !spec.chroot {
			flags = libc::CLONE_PARENT | libc::SIGCHLD;
		}
		// SAFETY: a raw clone without a new stack behaves like fork; the
		// child only runs `child_main` and then exits or execs.
		let pid = unsafe {
			libc::syscall(
				libc::SYS_clone,
				flags as libc::c_ulong,
				0usize,
				0usize,
				0usize,
				0usize,
			)
		};
		if pid == -1 {
			return Err(io::Error::last_os_error());
		}
		if pid == 0 {
			// CLOEXEC keeps this open until exec, and the parent reads the
			// PID pipe to EOF before letting the builder exec.
			// SAFETY: the builder never uses the helper's end of the pipe.
			unsafe { libc::close(pid_write) };
			let code = child_main(sync_read, spec, plan);
			// SAFETY: the builder failed before exec.
			unsafe { libc::_exit(code) };
		}
		Ok(pid as libc::pid_t)
	})();
	match result {
		Ok(pid) => {
			let text = format!("{pid}\n");
			// SAFETY: writing to our pipe.
			unsafe { libc::write(pid_write, text.as_ptr().cast(), text.len()) };
			0
		}
		Err(e) => {
			report_child_error(&e.to_string());
			1
		}
	}
}

fn open_slave(slave: &CStr) -> io::Result<()> {
	// SAFETY: `slave` is NUL-terminated.
	let fd = unsafe {
		libc::open(
			slave.as_ptr(),
			libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
		)
	};
	check(fd, || "opening pseudoterminal slave".to_owned())?;
	// SAFETY: `term` is filled by tcgetattr.
	let mut term: libc::termios = unsafe { std::mem::zeroed() };
	// SAFETY: `fd` is a terminal and `term` is writable.
	check(unsafe { libc::tcgetattr(fd, &mut term) }, || {
		"getting pseudoterminal attributes".to_owned()
	})?;
	// SAFETY: `term` is a valid termios.
	unsafe { libc::cfmakeraw(&mut term) };
	// SAFETY: `fd` is a terminal.
	check(unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) }, || {
		"putting pseudoterminal into raw mode".to_owned()
	})?;
	// SAFETY: both descriptors are open.
	check(unsafe { libc::dup2(fd, libc::STDERR_FILENO) }, || {
		"cannot pipe standard error into log file".to_owned()
	})?;
	// SAFETY: `fd` is ours and stderr keeps a duplicate.
	unsafe { libc::close(fd) };
	Ok(())
}

/// Send a setup failure to the parent: `\1`, then the message.
fn report_child_error(message: &str) {
	let text = format!("\x01\n{message}\n");
	// SAFETY: writing to stderr.
	unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
}

fn child_main(sync_read: RawFd, spec: &SandboxSpec<'_>, plan: &ChildPlan) -> i32 {
	match child_setup(sync_read, spec, plan) {
		Ok(()) => {
			if let Some(builtin) = spec.builtin {
				return run_builtin(builtin);
			}
			// This process ignores SIGPIPE, as Rust programs do, and an
			// ignored signal stays ignored across exec. The builder starts
			// with the default actions and no signal blocked. CppNix's
			// builders do too, except for signals its caller ignored.
			restore_signals();
			if spec.external.is_some() {
				// SAFETY: the argument array is a NUL-terminated pointer
				// list that outlives the call; the environment is ours.
				unsafe {
					let mut argv: Vec<*const libc::c_char> =
						plan.argv.iter().map(|a| a.as_ptr()).collect();
					argv.push(std::ptr::null());
					libc::execv(plan.builder.as_ptr(), argv.as_ptr());
				}
				// Before the program could report that it started, so this
				// is a setup error, as `SysError("executing %s")` is.
				let error = sys_error(
					&format!("executing \"{}\"", plan.builder.to_string_lossy()),
					&io::Error::last_os_error(),
				);
				report_child_error(&error.to_string());
				return 1;
			}
			// SAFETY: the argument and environment arrays are NUL-terminated
			// pointer lists that outlive the call.
			unsafe {
				let mut argv: Vec<*const libc::c_char> =
					plan.argv.iter().map(|a| a.as_ptr()).collect();
				argv.push(std::ptr::null());
				let mut envp: Vec<*const libc::c_char> =
					plan.envp.iter().map(|e| e.as_ptr()).collect();
				envp.push(std::ptr::null());
				libc::execve(plan.builder.as_ptr(), argv.as_ptr(), envp.as_ptr());
			}
			let error = io::Error::last_os_error();
			let text = format!("executing '{}': {error}\n", plan.builder.to_string_lossy());
			// SAFETY: writing to stderr.
			unsafe { libc::write(libc::STDERR_FILENO, text.as_ptr().cast(), text.len()) };
			1
		}
		Err(e) => {
			report_child_error(&e.to_string());
			1
		}
	}
}

fn child_setup(sync_read: RawFd, spec: &SandboxSpec<'_>, plan: &ChildPlan) -> io::Result<()> {
	// commonChildInit: a new session, stdout to the terminal, stdin from
	// /dev/null.
	// SAFETY: plain process-state syscalls.
	unsafe {
		check(libc::setsid(), || "creating a new session".to_owned())?;
		check(libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO), || {
			"cannot dup stderr into stdout".to_owned()
		})?;
		let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
		check(null, || "cannot open '/dev/null'".to_owned())?;
		check(libc::dup2(null, libc::STDIN_FILENO), || {
			"cannot dup null device into stdin".to_owned()
		})?;
		libc::close(null);
	}

	// Wait for the parent to write our uid and gid maps.
	let mut buf = [0u8; 2];
	// SAFETY: `buf` is writable.
	let n = unsafe { libc::read(sync_read, buf.as_mut_ptr().cast(), 2) };
	if n < 1 || buf[0] != b'1' {
		return Err(io::Error::other("user namespace initialisation failed"));
	}
	// SAFETY: closing our copy of the pipe.
	unsafe { libc::close(sync_read) };

	if spec.chroot {
		enter_chroot(spec, plan)?;
	}

	// SAFETY: plain process-state syscalls.
	unsafe {
		check(libc::chdir(plan.build_dir.as_ptr()), || {
			format!("changing into '{}'", plan.build_dir.to_string_lossy())
		})?;
		close_extra_fds();
		let limit = libc::rlimit {
			rlim_cur: 0,
			rlim_max: libc::RLIM_INFINITY,
		};
		libc::setrlimit(libc::RLIMIT_CORE, &limit);
		libc::umask(0o022);
		if spec.chroot {
			check(libc::setgid(SANDBOX_GID), || "setgid failed".to_owned())?;
			check(libc::setuid(SANDBOX_UID), || "setuid failed".to_owned())?;
		} else if let Some((uid, gid)) = spec.build_user {
			check(
				libc::setgroups(
					spec.build_user_groups.len(),
					spec.build_user_groups.as_ptr(),
				),
				|| "cannot set supplementary groups of build user".to_owned(),
			)?;
			check(libc::setgid(gid), || "setgid failed".to_owned())?;
			check(libc::setuid(uid), || "setuid failed".to_owned())?;
		}
	}
	die_with_parent()?;
	if spec.builtin.is_some() {
		shed_parent(plan)?;
	}
	// An external builder reports that it started itself.
	if spec.external.is_none() {
		// With the most memory this process, a copy of noxi, had resident:
		// the kernel counts it for the program it executes too.
		// SAFETY: `usage` is plain data that getrusage fills in.
		let image = unsafe {
			let mut usage: libc::rusage = std::mem::zeroed();
			libc::getrusage(libc::RUSAGE_SELF, &mut usage);
			usage.ru_maxrss
		};
		write_stderr(format!("\x02{image}\n").as_bytes());
	}
	if spec.terminal.is_some() {
		crate::replay::attach_terminal()?;
	}
	Ok(())
}

/// Have the kernel kill this process when noxi ends, however that happens, as
/// CppNix's `dieWithParent` does. The hang-up of the terminal does not do it:
/// the first process of a PID namespace ignores that, and it takes the rest of
/// the namespace along. A change of user clears the setting, so this comes
/// after it. The parent is the thread in [`run_cancellable`], which waits for
/// this process.
fn die_with_parent() -> io::Result<()> {
	// SAFETY: plain system calls on constants and a local.
	unsafe {
		check(
			libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong),
			|| "setting the death signal".to_owned(),
		)?;
		// It may have ended before that. Its end of the terminal is closed then.
		let mut terminal = libc::pollfd {
			fd: libc::STDERR_FILENO,
			events: 0,
			revents: 0,
		};
		if libc::poll(&mut terminal, 1, 0) == 1 && terminal.revents & libc::POLLHUP != 0 {
			libc::_exit(1);
		}
	}
	Ok(())
}

/// Give every signal its default action and unblock all of them, for the
/// program this process is about to execute.
fn restore_signals() {
	// SAFETY: sigaction and sigprocmask are async-signal-safe; for a
	// signal that cannot be changed the call only fails.
	unsafe {
		let mut action: libc::sigaction = std::mem::zeroed();
		action.sa_sigaction = libc::SIG_DFL;
		libc::sigemptyset(&mut action.sa_mask);
		for signal in 1..=libc::SIGRTMAX() {
			if signal != libc::SIGKILL && signal != libc::SIGSTOP {
				libc::sigaction(signal, &action, std::ptr::null_mut());
			}
		}
		let mut set: libc::sigset_t = std::mem::zeroed();
		libc::sigemptyset(&mut set);
		libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
	}
}

fn close_extra_fds() {
	// SAFETY: closing every descriptor above stderr.
	unsafe {
		if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32) == 0 {
			return;
		}
		for fd in 3..1024 {
			libc::close(fd);
		}
	}
}

fn mount(
	source: Option<&CStr>,
	target: &CStr,
	fstype: Option<&CStr>,
	flags: libc::c_ulong,
	data: Option<&CStr>,
) -> io::Result<()> {
	// SAFETY: all pointers are NUL-terminated strings or null.
	let ret = unsafe {
		libc::mount(
			source.map_or(std::ptr::null(), CStr::as_ptr),
			target.as_ptr(),
			fstype.map_or(std::ptr::null(), CStr::as_ptr),
			flags,
			data.map_or(std::ptr::null(), |d| d.as_ptr().cast()),
		)
	};
	if ret == -1 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

fn enter_chroot(spec: &SandboxSpec<'_>, plan: &ChildPlan) -> io::Result<()> {
	if spec.sandboxed {
		bring_up_loopback()?;
	}
	// SAFETY: fixed strings with their lengths.
	unsafe {
		check(libc::sethostname(c"localhost".as_ptr(), 10), || {
			"cannot set host name".to_owned()
		})?;
		check(libc::setdomainname(c"(none)".as_ptr(), 7), || {
			"cannot set domain name".to_owned()
		})?;
	}

	mount(None, c"/", None, libc::MS_PRIVATE | libc::MS_REC, None)
		.map_err(|e| sys_error("unable to make '/' private", &e))?;
	mount(Some(&plan.root), &plan.root, None, libc::MS_BIND, None).map_err(|e| {
		sys_error(
			&format!("unable to bind mount {}", quoted(&spec.chroot_root)),
			&e,
		)
	})?;
	mount(
		Some(&plan.store_in_root),
		&plan.store_in_root,
		None,
		libc::MS_BIND,
		None,
	)
	.map_err(|e| {
		let store = quoted(plan.store_in_root.to_string_lossy().as_ref());
		sys_error(
			&format!("unable to bind mount the Nix store at {store}"),
			&e,
		)
	})?;
	mount(None, &plan.store_in_root, None, libc::MS_SHARED, None).map_err(|e| {
		let store = quoted(plan.store_in_root.to_string_lossy().as_ref());
		sys_error(&format!("unable to make {store} shared"), &e)
	})?;

	let root = &spec.chroot_root;
	let mut binds = ChrootBinds::default();
	for bind in &spec.binds {
		binds.set(bind.clone());
	}
	if !binds.contains(Path::new("/dev")) {
		fs::create_dir_all(root.join("dev/shm"))?;
		fs::create_dir_all(root.join("dev/pts"))?;
		let mut devices = vec!["/dev/full"];
		if spec.kvm && Path::new("/dev/kvm").exists() {
			devices.push("/dev/kvm");
		}
		devices.extend([
			"/dev/null",
			"/dev/random",
			"/dev/tty",
			"/dev/urandom",
			"/dev/zero",
		]);
		for device in devices {
			binds.add(Bind {
				target: PathBuf::from(device),
				source: fs::canonicalize(device).unwrap_or_else(|_| PathBuf::from(device)),
				optional: false,
			});
		}
		std::os::unix::fs::symlink("/proc/self/fd", root.join("dev/fd"))?;
		std::os::unix::fs::symlink("/proc/self/fd/0", root.join("dev/stdin"))?;
		std::os::unix::fs::symlink("/proc/self/fd/1", root.join("dev/stdout"))?;
		std::os::unix::fs::symlink("/proc/self/fd/2", root.join("dev/stderr"))?;
	}

	if !spec.sandboxed {
		fs::write(
			root.join("etc/nsswitch.conf"),
			"hosts: files dns\nservices: files\n",
		)?;
		for path in ["/etc/resolv.conf", "/etc/services", "/etc/hosts"] {
			if Path::new(path).exists() {
				binds.add(Bind {
					target: PathBuf::from(path),
					source: fs::canonicalize(path)?,
					optional: false,
				});
			}
		}
	}

	// Opened after the root became a mount of its own, so that mounts end
	// up on it.
	let root_fd = open_at(
		libc::AT_FDCWD,
		&plan.root,
		libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
		0,
	)
	.map_err(|e| sys_error(&format!("opening directory {}", quoted(root)), &e))?;
	for bind in binds.iter() {
		// Backwards compatibility, as in CppNix.
		if bind.source == Path::new("/proc") {
			continue;
		}
		do_bind(&root_fd, root, bind)?;
	}

	let proc = cpath(&root.join("proc"))?;
	fs::create_dir_all(root.join("proc"))?;
	mount(Some(c"none"), &proc, Some(c"proc"), 0, None)
		.map_err(|e| sys_error("mounting /proc", &e))?;

	if Path::new("/dev/shm").exists() {
		let shm = cpath(&root.join("dev/shm"))?;
		let data = cstring(format!("size={}", spec.shm_size).as_bytes())?;
		mount(Some(c"none"), &shm, Some(c"tmpfs"), 0, Some(&data))
			.map_err(|e| sys_error("mounting /dev/shm", &e))?;
	}

	if Path::new("/dev/pts/ptmx").exists()
		&& fs::symlink_metadata(root.join("dev/ptmx")).is_err()
		&& !binds.contains(Path::new("/dev/pts"))
	{
		let pts = cpath(&root.join("dev/pts"))?;
		match mount(
			Some(c"none"),
			&pts,
			Some(c"devpts"),
			0,
			Some(c"newinstance,mode=0620"),
		) {
			Ok(()) => {
				std::os::unix::fs::symlink("/dev/pts/ptmx", root.join("dev/ptmx"))?;
				let _ = fs::set_permissions(
					root.join("dev/pts/ptmx"),
					fs::Permissions::from_mode(0o666),
				);
			}
			Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
				do_bind(
					&root_fd,
					root,
					&Bind {
						target: "/dev/pts".into(),
						source: "/dev/pts".into(),
						optional: false,
					},
				)?;
				do_bind(
					&root_fd,
					root,
					&Bind {
						target: "/dev/ptmx".into(),
						source: "/dev/ptmx".into(),
						optional: false,
					},
				)?;
			}
			Err(e) => return Err(sys_error("mounting /dev/pts", &e)),
		}
	}

	fs::set_permissions(root.join("etc"), fs::Permissions::from_mode(0o555))?;

	// SAFETY: namespace and root changes for this process only.
	unsafe {
		check(libc::unshare(libc::CLONE_NEWNS), || {
			"unsharing mount namespace".to_owned()
		})?;
		check(libc::chdir(plan.root.as_ptr()), || {
			"cannot change directory to the chroot".to_owned()
		})?;
		check(libc::mkdir(c"real-root".as_ptr(), 0o500), || {
			"cannot create real-root directory".to_owned()
		})?;
		check(
			libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c"real-root".as_ptr())
				as libc::c_int,
			|| "cannot pivot old root directory onto the chroot".to_owned(),
		)?;
		check(libc::chroot(c".".as_ptr()), || {
			"cannot change root directory".to_owned()
		})?;
		check(
			libc::umount2(c"real-root".as_ptr(), libc::MNT_DETACH),
			|| "cannot unmount real root filesystem".to_owned(),
		)?;
		check(libc::rmdir(c"real-root".as_ptr()), || {
			"cannot remove real-root directory".to_owned()
		})?;
		if !spec.allow_new_privileges {
			check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), || {
				"failed to set PR_SET_NO_NEW_PRIVS".to_owned()
			})?;
		}
	}
	if spec.filter_syscalls {
		crate::seccomp::install()?;
	}
	Ok(())
}

fn bring_up_loopback() -> io::Result<()> {
	// SAFETY: a socket used only for the interface ioctl.
	unsafe {
		let fd = libc::socket(libc::PF_INET, libc::SOCK_DGRAM, libc::IPPROTO_IP);
		check(fd, || "cannot open IP socket".to_owned())?;
		let mut ifr: libc::ifreq = std::mem::zeroed();
		for (i, b) in b"lo".iter().enumerate() {
			ifr.ifr_name[i] = *b as libc::c_char;
		}
		ifr.ifr_ifru.ifru_flags =
			(libc::IFF_UP | libc::IFF_LOOPBACK | libc::IFF_RUNNING) as libc::c_short;
		let ret = libc::ioctl(fd, libc::SIOCSIFFLAGS, &ifr);
		libc::close(fd);
		check(ret, || "cannot set loopback interface flags".to_owned())
	}
}

/// The host paths visible in the chroot, ordered by their targets as CppNix's
/// `PathsInChroot` is: targets are compared by their components, of which a
/// trailing slash and `.` are some.
#[derive(Clone, Default)]
pub struct ChrootBinds(BTreeMap<(bool, Vec<Vec<u8>>), Bind>);

impl ChrootBinds {
	fn key(target: &Path) -> (bool, Vec<Vec<u8>>) {
		let bytes = target.as_os_str().as_bytes();
		let absolute = bytes.starts_with(b"/");
		(absolute, components(relative(bytes)))
	}

	/// Add `bind` unless its target is present.
	pub fn add(&mut self, bind: Bind) {
		self.0.entry(Self::key(&bind.target)).or_insert(bind);
	}

	/// Add `bind`, replacing one with the same target.
	pub fn set(&mut self, bind: Bind) {
		self.0.insert(Self::key(&bind.target), bind);
	}

	pub fn remove(&mut self, target: &Path) {
		self.0.remove(&Self::key(target));
	}

	pub fn contains(&self, target: &Path) -> bool {
		self.0.contains_key(&Self::key(target))
	}

	pub fn iter(&self) -> impl Iterator<Item = &Bind> {
		self.0.values()
	}
}

/// `std::filesystem::path::relative_path`.
fn relative(path: &[u8]) -> &[u8] {
	let start = path.iter().position(|&b| b != b'/').unwrap_or(path.len());
	&path[start..]
}

/// The components of a relative path as `std::filesystem::path` iterates over
/// them; a trailing slash is an empty last one.
fn components(path: &[u8]) -> Vec<Vec<u8>> {
	let mut out: Vec<Vec<u8>> = path
		.split(|&b| b == b'/')
		.filter(|c| !c.is_empty())
		.map(<[u8]>::to_vec)
		.collect();
	if path.ends_with(b"/") && !out.is_empty() {
		out.push(Vec::new());
	}
	out
}

/// `std::filesystem::path`'s `parent_path` and `filename` of a relative path.
fn split_filename(path: &[u8]) -> (&[u8], &[u8]) {
	match path.iter().rposition(|&b| b == b'/') {
		None => (b"", path),
		Some(slash) => {
			let end = path[..slash]
				.iter()
				.rposition(|&b| b != b'/')
				.map_or(0, |last| last + 1);
			(&path[..end], &path[slash + 1..])
		}
	}
}

fn quoted(path: impl AsRef<OsStr>) -> String {
	format!("\"{}\"", path.as_ref().to_string_lossy())
}

fn open_at(dir: RawFd, path: &CStr, flags: libc::c_int, mode: libc::c_uint) -> io::Result<OwnedFd> {
	// SAFETY: `path` is NUL-terminated.
	let fd = unsafe { libc::openat(dir, path.as_ptr(), flags | libc::O_CLOEXEC, mode) };
	if fd == -1 {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: openat returned a new descriptor.
	Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open the directory `path` in the chroot, creating missing components. No
/// symlink is followed and `..` cannot leave the chroot. The result is `None`
/// when `path` has no components, and otherwise says whether it denotes the
/// root.
fn create_dirs_and_open(root: &OwnedFd, path: &[u8]) -> io::Result<Option<(OwnedFd, bool)>> {
	const DIRECTORY: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW;
	let mut current: Option<OwnedFd> = None;
	let mut depth = 0usize;
	for component in components(path) {
		if component.is_empty() || component == b"." {
			continue;
		}
		if component == b".." {
			if depth == 0 {
				return Err(io::Error::other(format!(
					"sandbox path {} escapes the chroot",
					quoted(OsStr::from_bytes(path))
				)));
			}
			depth -= 1;
		} else {
			depth += 1;
		}
		let parent = current.as_ref().unwrap_or(root).as_raw_fd();
		let name = cstring(&component)?;
		let error = |e: io::Error| {
			sys_error(
				&format!(
					"creating directory component {} in the sandbox path {}",
					quoted(OsStr::from_bytes(&component)),
					quoted(OsStr::from_bytes(path))
				),
				&e,
			)
		};
		let next = match open_at(parent, &name, DIRECTORY, 0) {
			Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
				// SAFETY: `name` is NUL-terminated. EEXIST is an error: somebody
				// else is changing the chroot.
				if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o777) } == -1 {
					return Err(error(io::Error::last_os_error()));
				}
				open_at(parent, &name, DIRECTORY, 0)
			}
			result => result,
		};
		current = Some(next.map_err(error)?);
	}
	Ok(current.map(|fd| (fd, depth == 0)))
}

/// Attach a recursive copy of the mount at `source` to `target`.
fn bind_mount(source: &OwnedFd, target: &OwnedFd, names: (&Path, &Path)) -> io::Result<()> {
	const OPEN_TREE_CLONE: libc::c_uint = 1;
	const AT_RECURSIVE: libc::c_uint = 0x8000;
	const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
	const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;
	let (from, to) = (quoted(names.0), quoted(names.1));
	// SAFETY: open descriptors and NUL-terminated strings.
	let tree = unsafe {
		libc::syscall(
			libc::SYS_open_tree,
			source.as_raw_fd(),
			c"".as_ptr(),
			OPEN_TREE_CLONE
				| AT_RECURSIVE
				| (libc::O_CLOEXEC | libc::AT_EMPTY_PATH) as libc::c_uint,
		)
	};
	if tree == -1 {
		let error = io::Error::last_os_error();
		if error.raw_os_error() != Some(libc::ENOSYS) {
			return Err(sys_error(
				&format!("opening bind mount source {from}"),
				&error,
			));
		}
		let proc = |fd: &OwnedFd| cstring(format!("/proc/self/fd/{}", fd.as_raw_fd()).as_bytes());
		return mount(
			Some(&proc(source)?),
			&proc(target)?,
			Some(c""),
			libc::MS_BIND | libc::MS_REC,
			None,
		)
		.map_err(|e| sys_error(&format!("bind mount from {from} to {to} failed"), &e));
	}
	// SAFETY: open_tree returned a new descriptor.
	let tree = unsafe { OwnedFd::from_raw_fd(tree as RawFd) };
	// SAFETY: open descriptors and NUL-terminated strings.
	let moved = unsafe {
		libc::syscall(
			libc::SYS_move_mount,
			tree.as_raw_fd(),
			c"".as_ptr(),
			target.as_raw_fd(),
			c"".as_ptr(),
			MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH,
		)
	};
	if moved == -1 {
		return Err(sys_error(
			&format!("bind mount from {from} to {to} failed"),
			&io::Error::last_os_error(),
		));
	}
	Ok(())
}

/// CppNix's `doBind`: make `bind.source` appear at `bind.target` in the
/// chroot. Directories and files are bind-mounted and symlinks copied. Every
/// operation is relative to `root`, the chroot's directory, and follows no
/// symlink, because some of the components may be symlinks copied from the
/// host, or below a directory that others can write to.
fn do_bind(root: &OwnedFd, root_path: &Path, bind: &Bind) -> io::Result<()> {
	let target = relative(bind.target.as_os_str().as_bytes());
	let (parent, name) = split_filename(target);
	if target.is_empty() {
		return Err(io::Error::other(
			"invalid path to bind mount in the chroot: \"\"",
		));
	}
	if name == b"." || name == b".." {
		return Err(io::Error::other(format!(
			"sandbox path to bind mount in the chroot has an invalid filename: {}",
			quoted(OsStr::from_bytes(target))
		)));
	}
	let full = root_path.join(OsStr::from_bytes(target));
	let source = match open_at(
		libc::AT_FDCWD,
		&cpath(&bind.source)?,
		libc::O_PATH | libc::O_NOFOLLOW,
		0,
	) {
		Ok(fd) => fd,
		Err(e)
			if bind.optional && matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) =>
		{
			return Ok(());
		}
		Err(e) => {
			return Err(sys_error(
				&format!("getting attributes of path {}", quoted(&bind.source)),
				&e,
			));
		}
	};
	// SAFETY: `stat` is filled by fstat.
	let mut stat: libc::stat = unsafe { std::mem::zeroed() };
	// SAFETY: an open descriptor and a writable structure.
	check(
		unsafe { libc::fstat(source.as_raw_fd(), &mut stat) },
		|| format!("getting attributes of path {}", quoted(&bind.source)),
	)?;
	let kind = stat.st_mode & libc::S_IFMT;
	if kind == libc::S_IFDIR {
		return match create_dirs_and_open(root, target)? {
			Some((directory, false)) => bind_mount(&source, &directory, (&bind.source, &full)),
			_ => Err(io::Error::other(format!(
				"sandbox path {} escapes the chroot",
				quoted(&full)
			))),
		};
	}
	let name = cstring(name)?;
	let parent = create_dirs_and_open(root, parent)?;
	let parent = parent.as_ref().map_or(root, |(fd, _)| fd).as_raw_fd();
	if kind == libc::S_IFLNK {
		let mut buffer = vec![0u8; libc::PATH_MAX as usize];
		// SAFETY: an open O_PATH descriptor and a buffer of the length passed.
		let length = unsafe {
			libc::readlinkat(
				source.as_raw_fd(),
				c"".as_ptr(),
				buffer.as_mut_ptr().cast(),
				buffer.len(),
			)
		};
		check(length as libc::c_int, || {
			format!("reading symbolic link {}", quoted(&bind.source))
		})?;
		let link = cstring(&buffer[..length as usize])?;
		// SAFETY: NUL-terminated strings and an open directory.
		check(
			unsafe { libc::symlinkat(link.as_ptr(), parent, name.as_ptr()) },
			|| format!("creating symlink {}", quoted(&full)),
		)?;
		let time = |tv_sec, tv_nsec| libc::timespec { tv_sec, tv_nsec };
		let times = [
			time(stat.st_atime, stat.st_atime_nsec),
			time(stat.st_mtime, stat.st_mtime_nsec),
		];
		// SAFETY: two timespecs, a NUL-terminated string and an open directory.
		return check(
			unsafe {
				libc::utimensat(
					parent,
					name.as_ptr(),
					times.as_ptr(),
					libc::AT_SYMLINK_NOFOLLOW,
				)
			},
			|| format!("changing write time of {}", quoted(&full)),
		);
	}
	let file = open_at(
		parent,
		&name,
		libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW,
		0o666,
	)
	.map_err(|e| sys_error(&format!("creating regular file {}", quoted(&full)), &e))?;
	bind_mount(&source, &file, (&bind.source, &full))
}
