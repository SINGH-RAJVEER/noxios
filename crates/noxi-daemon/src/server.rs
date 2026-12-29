//! Accepting connections, following CppNix 2.35.2's `daemonLoop` and
//! `authPeer`: each connection is authorised by its peer credentials and
//! handled in a forked child process, so a client's temporary roots and
//! store handle end with its connection.

use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use nix_compat::log::VerbosityLevel;
use nix_compat::log::logger;

use crate::connection::{Trust, process_monitored_connection};
use crate::error::{Error, Result};
use crate::settings::DaemonSettings;

/// The client's credentials, from `SO_PEERCRED`.
#[derive(Clone, Copy, Debug)]
pub struct PeerInfo {
	pub pid: libc::pid_t,
	pub uid: libc::uid_t,
	pub gid: libc::gid_t,
}

pub fn peer_info(stream: &UnixStream) -> Result<PeerInfo> {
	let mut cred = libc::ucred {
		pid: 0,
		uid: 0,
		gid: 0,
	};
	let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
	// SAFETY: `cred` has room for a `ucred` and `len` says so.
	let ret = unsafe {
		libc::getsockopt(
			stream.as_raw_fd(),
			libc::SOL_SOCKET,
			libc::SO_PEERCRED,
			(&raw mut cred).cast(),
			&mut len,
		)
	};
	if ret == -1 {
		return Err(std::io::Error::last_os_error().into());
	}
	Ok(PeerInfo {
		pid: cred.pid,
		uid: cred.uid,
		gid: cred.gid,
	})
}

fn user_name(uid: libc::uid_t) -> Option<String> {
	let mut buf = vec![0 as libc::c_char; 16384];
	let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
	let mut result = std::ptr::null_mut();
	// SAFETY: the buffers outlive the call.
	unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
	(!result.is_null()).then(|| {
		unsafe { CStr::from_ptr(pwd.pw_name) }
			.to_string_lossy()
			.into_owned()
	})
}

/// A group's name and members.
fn group(gid: Option<libc::gid_t>, name: Option<&str>) -> Option<(String, Vec<String>)> {
	let mut buf = vec![0 as libc::c_char; 65536];
	let mut grp: libc::group = unsafe { std::mem::zeroed() };
	let mut result = std::ptr::null_mut();
	// SAFETY: the buffers outlive the call.
	unsafe {
		match (gid, name) {
			(Some(gid), _) => {
				libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut result)
			}
			(None, Some(name)) => {
				let name = std::ffi::CString::new(name).ok()?;
				libc::getgrnam_r(
					name.as_ptr(),
					&mut grp,
					buf.as_mut_ptr(),
					buf.len(),
					&mut result,
				)
			}
			(None, None) => return None,
		};
	}
	if result.is_null() {
		return None;
	}
	let group_name = unsafe { CStr::from_ptr(grp.gr_name) }
		.to_string_lossy()
		.into_owned();
	let mut members = Vec::new();
	let mut member = grp.gr_mem;
	// SAFETY: `gr_mem` is a NULL-terminated array of strings in `buf`.
	unsafe {
		while !member.is_null() && !(*member).is_null() {
			members.push(CStr::from_ptr(*member).to_string_lossy().into_owned());
			member = member.add(1);
		}
	}
	Some((group_name, members))
}

/// `matchUser`: `*`, the user's name, or `@group` for the user's primary
/// group or a group that lists the user.
fn match_user(user: Option<&str>, group_name: Option<&str>, entries: &[String]) -> bool {
	for entry in entries {
		if entry == "*" || Some(entry.as_str()) == user {
			return true;
		}
		if let Some(wanted) = entry.strip_prefix('@') {
			if Some(wanted) == group_name {
				return true;
			}
			if let (Some(user), Some((_, members))) = (user, group(None, Some(wanted)))
				&& members.iter().any(|m| m == user)
			{
				return true;
			}
		}
	}
	false
}

/// `authPeer`: whether the peer is trusted, and its user name.
pub fn auth_peer(peer: &PeerInfo, settings: &DaemonSettings) -> Result<(Trust, String)> {
	let user = user_name(peer.uid).unwrap_or_else(|| peer.uid.to_string());
	let group_name = group(Some(peer.gid), None)
		.map(|(name, _)| name)
		.unwrap_or_else(|| peer.gid.to_string());
	let trusted = match_user(Some(&user), Some(&group_name), &settings.trusted_users);
	if (!trusted && !match_user(Some(&user), Some(&group_name), &settings.allowed_users))
		|| settings.build_users_group.as_deref() == Some(group_name.as_str())
	{
		return Err(Error::Nix(format!(
			"user '{user}' is not allowed to connect to the Nix daemon"
		)));
	}
	Ok((
		if trusted {
			Trust::Trusted
		} else {
			Trust::NotTrusted
		},
		user,
	))
}

/// Handle one connection in this process.
pub fn handle_connection(
	stream: UnixStream,
	settings: &DaemonSettings,
	trust: Trust,
) -> Result<()> {
	let store = settings.open_store()?;
	// Buffered, so a request costs a few reads rather than one per field.
	let read = std::io::BufReader::new(stream.try_clone()?);
	let fd = stream.as_raw_fd();
	process_monitored_connection(read, stream, fd, &store, settings, trust)
}

/// Socket activation takes ownership of the matching descriptors starting at 3.
/// A present LISTEN_FDS requires LISTEN_PID to identify this process, as the
/// reference's `serveUnixSocket` requires.
pub fn listeners(socket: &Path) -> Result<Vec<UnixListener>> {
	if let Some(count) = std::env::var_os("LISTEN_FDS") {
		if std::env::var("LISTEN_PID").ok().as_deref()
			!= Some(std::process::id().to_string().as_str())
		{
			return Err(Error::Nix(
				"unexpected systemd environment variables".into(),
			));
		}
		let count: i32 = count
			.to_str()
			.and_then(|n| n.parse().ok())
			.filter(|n| *n >= 0 && *n <= i32::MAX - 3)
			.ok_or_else(|| Error::Nix("invalid LISTEN_FDS".into()))?;
		let names = std::env::var("LISTEN_FDNAMES").unwrap_or_default();
		let names: Vec<_> = names.split(':').filter(|s| !s.is_empty()).collect();
		let mut listeners = Vec::new();
		for i in 0..count {
			if names
				.get(i as usize)
				.is_some_and(|name| *name != "nix-daemon.socket")
			{
				continue;
			}
			let fd = 3 + i;
			if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
				return Err(std::io::Error::last_os_error().into());
			}
			// SAFETY: fcntl confirmed an open descriptor; the activation contract
			// transfers ownership of the matching listening socket to us.
			let listener = unsafe { UnixListener::from_raw_fd(fd) };
			listener.local_addr()?;
			listeners.push(listener);
		}
		return Ok(listeners);
	}
	if !socket.is_absolute() {
		return Err(Error::Nix("daemon socket must be an absolute path".into()));
	}
	if let Some(parent) = socket.parent() {
		std::fs::create_dir_all(parent)?;
	}
	// Replace stale socket files on restart, but never remove a regular file.
	if let Ok(metadata) = std::fs::symlink_metadata(socket) {
		use std::os::unix::fs::FileTypeExt;
		if metadata.file_type().is_socket() {
			std::fs::remove_file(socket)?;
		}
	}
	let listener = noxi_store::unix_socket::bind(socket)?;
	std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666))?;
	Ok(vec![listener])
}

/// Accept connections on `listener` forever, forking a child for each.
pub fn serve(listener: UnixListener, settings: &DaemonSettings) -> Result<()> {
	serve_listeners(vec![listener], settings)
}

/// Serve all descriptors supplied by the service manager.
///
/// With `settings.idle_timeout` and socket-activated listeners, return once
/// no connection has arrived for that long and no worker is still running.
/// Return when the process is interrupted (SIGINT, SIGTERM or SIGHUP once
/// [`noxi_build::interrupt::install`] has run), as `daemonLoop` does when
/// `checkInterrupt` throws; the workers carry on in their own sessions.
pub fn serve_listeners(listeners: Vec<UnixListener>, settings: &DaemonSettings) -> Result<()> {
	let idle_timeout = match settings.idle_timeout {
		Some(timeout) if std::env::var_os("LISTEN_FDS").is_some() => Some(timeout),
		Some(_) => {
			// A self-bound socket would be left with nobody to accept on it.
			tracing::warn!("ignoring NOXI_DAEMON_IDLE_TIMEOUT: the daemon is not socket-activated");
			None
		}
		None => None,
	};
	let mut fds: Vec<libc::pollfd> = listeners
		.iter()
		.map(|listener| libc::pollfd {
			fd: listener.as_raw_fd(),
			events: libc::POLLIN,
			revents: 0,
		})
		.collect();
	let listening = fds.len();
	if let Some(fd) = noxi_build::interrupt::descriptor() {
		fds.push(libc::pollfd {
			fd,
			events: libc::POLLIN,
			revents: 0,
		});
	}
	let mut workers = 0usize;
	let mut last_activity = std::time::Instant::now();
	loop {
		if noxi_build::interrupt::interrupted() {
			return Ok(());
		}
		// Reap finished children so they don't become zombies.
		// SAFETY: waiting for our own children without blocking.
		while unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } > 0 {
			workers = workers.saturating_sub(1);
			last_activity = std::time::Instant::now();
		}
		// Only exit with no worker left: a service manager may stop the
		// whole unit once the main process is gone. The socket path is
		// deliberately left in place; the service manager keeps listening,
		// and a client that connects after this point waits in its backlog
		// until the next activation.
		if let Some(timeout) = idle_timeout
			&& workers == 0
			&& last_activity.elapsed() >= timeout
		{
			tracing::info!("exiting after {}s without connections", timeout.as_secs());
			return Ok(());
		}
		// A bounded poll also reaps workers when no new clients arrive.
		let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 1000) };
		if ready < 0 {
			let error = std::io::Error::last_os_error();
			if error.kind() == std::io::ErrorKind::Interrupted {
				continue;
			}
			return Err(error.into());
		}
		let Some(index) = fds[..listening].iter().position(|fd| fd.revents != 0) else {
			continue;
		};
		let (stream, _) = match listeners[index].accept() {
			Ok(conn) => conn,
			Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
			Err(e) => return Err(e.into()),
		};
		if noxi_build::interrupt::interrupted() {
			return Ok(());
		}
		last_activity = std::time::Instant::now();
		// As in the reference, a forced trust skips the peer credentials,
		// and a connection that cannot be authorised is dropped without
		// stopping the daemon.
		let authorised = match settings.force_trust {
			Some(trust) => Ok((trust, "<unknown>".to_owned(), None)),
			None => peer_info(&stream).and_then(|peer| {
				auth_peer(&peer, settings).map(|(trust, user)| (trust, user, Some(peer.pid)))
			}),
		};
		let (trust, user, pid) = match authorised {
			Ok(auth) => auth,
			Err(e) => {
				log_error(&format!("while processing connection: {e}"));
				continue;
			}
		};
		logger::log(
			VerbosityLevel::Info,
			&format!(
				"accepted connection from pid {}, user {user}{}",
				pid.map_or_else(|| "<unknown>".to_owned(), |pid| pid.to_string()),
				if trust == Trust::Trusted {
					" (trusted)"
				} else {
					""
				}
			),
		);
		// SAFETY: the child only handles the connection and exits.
		let pid = unsafe { libc::fork() };
		if pid == -1 {
			return Err(std::io::Error::last_os_error().into());
		}
		if pid == 0 {
			noxi_build::interrupt::forked();
			drop(listeners);
			// Each connection is an independent daemon worker, as in daemonLoop.
			if unsafe { libc::setsid() } == -1 {
				unsafe {
					libc::_exit(1);
				}
			}
			noxi_telemetry::diag::init_forked("noxi-daemon");
			let span = noxi_telemetry::diag::span_of(
				"noxi.daemon.connection",
				noxi_telemetry::diag::Kind::Server,
			);
			span.flag("noxi.client.trusted", trust == Trust::Trusted);
			let code = match handle_connection(stream, settings, trust) {
				Ok(()) => 0,
				Err(e) => {
					span.fail("connection");
					log_error(&format!("unexpected Nix daemon error: {e}"));
					1
				}
			};
			drop(span);
			noxi_telemetry::diag::finish();
			// SAFETY: leave the forked child without unwinding into the
			// parent's state.
			unsafe { libc::_exit(code) };
		}
		workers += 1;
	}
}

/// `logError` of a message, as the reference daemon prints its errors.
fn log_error(message: &str) {
	logger::log_error(&nix_compat::log::format_error(message), message);
}
