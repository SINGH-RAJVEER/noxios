//! Changing what is below a directory without ever going through a link.
//!
//! A directory of a configuration, or of its staged copy, can be a link by
//! now, or become one while a command runs. A path that goes through it names
//! something else, which is not the command's to change. So the directories
//! above a name are opened one after the other, each only if it is no link,
//! and the change is made in the last of them, wherever its path leads by
//! then.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// A path as the system calls take it that end in `at`.
pub(crate) struct At {
	dir: RawFd,
	name: io::Result<CString>,
}

impl At {
	fn new(dir: RawFd, name: &OsStr) -> Self {
		At {
			dir,
			name: CString::new(name.as_bytes()).map_err(io::Error::from),
		}
	}
}

impl From<&Path> for At {
	fn from(path: &Path) -> Self {
		At::new(libc::AT_FDCWD, path.as_os_str())
	}
}

impl From<&PathBuf> for At {
	fn from(path: &PathBuf) -> Self {
		path.as_path().into()
	}
}

impl From<&Spot> for At {
	/// Only for a call while the spot is there.
	fn from(spot: &Spot) -> Self {
		At {
			dir: spot.dir.as_raw_fd(),
			name: Ok(spot.name.clone()),
		}
	}
}

/// `renameat2`: with `RENAME_EXCHANGE` both paths trade places, and with
/// `RENAME_NOREPLACE` nothing may be at `to`. `None` when the file system
/// cannot do that.
pub(crate) fn rename_with(
	from: impl Into<At>,
	to: impl Into<At>,
	flags: libc::c_uint,
) -> io::Result<Option<()>> {
	let (from, to) = (from.into(), to.into());
	let (source, target) = (from.name?, to.name?);
	// SAFETY: both are NUL-terminated strings that outlive the call.
	let result = unsafe {
		libc::syscall(
			libc::SYS_renameat2,
			from.dir,
			source.as_ptr(),
			to.dir,
			target.as_ptr(),
			flags,
		)
	};
	if result == 0 {
		return Ok(Some(()));
	}
	let error = io::Error::last_os_error();
	match error.raw_os_error() {
		Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP) => Ok(None),
		_ => Err(error),
	}
}

/// Rename `from` to `to`, replacing a file or a link there.
pub(super) fn rename(from: impl Into<At>, to: impl Into<At>) -> io::Result<()> {
	let (from, to) = (from.into(), to.into());
	let (source, target) = (from.name?, to.name?);
	// SAFETY: both are NUL-terminated strings that outlive the call.
	done(unsafe { libc::renameat(from.dir, source.as_ptr(), to.dir, target.as_ptr()) }).map(drop)
}

fn done(result: libc::c_int) -> io::Result<libc::c_int> {
	if result < 0 {
		Err(io::Error::last_os_error())
	} else {
		Ok(result)
	}
}

fn open_at(dir: RawFd, name: &CStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<File> {
	// SAFETY: the name is a NUL-terminated string that outlives the call.
	let fd = done(unsafe {
		libc::openat(
			dir,
			name.as_ptr(),
			flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
			mode,
		)
	})?;
	// SAFETY: the descriptor is new and nothing else has it.
	Ok(unsafe { File::from_raw_fd(fd) })
}

/// The type bits of what `name` is in `dir`; `None` for nothing.
fn kind_at(dir: RawFd, name: &CStr) -> io::Result<Option<libc::mode_t>> {
	let mut found = std::mem::MaybeUninit::<libc::stat>::uninit();
	// SAFETY: the name is a NUL-terminated string and `found` has room for the
	// result.
	let result = done(unsafe {
		libc::fstatat(
			dir,
			name.as_ptr(),
			found.as_mut_ptr(),
			libc::AT_SYMLINK_NOFOLLOW,
		)
	});
	match result {
		// SAFETY: the call succeeded, so `found` was written.
		Ok(_) => Ok(Some(unsafe { found.assume_init() }.st_mode & libc::S_IFMT)),
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(e) => Err(e),
	}
}

/// A name in a directory that was reached without going through a link.
pub(super) struct Spot {
	dir: File,
	name: CString,
}

impl Spot {
	/// `name` below `root`. It is an error if a directory above it is not
	/// there, and another one, which does not count as that, if it is a link.
	pub fn at(root: &Path, name: impl AsRef<Path>) -> io::Result<Self> {
		Self::find(root, name.as_ref(), false)
	}

	/// The same, after creating the directories above it that are missing.
	pub fn making(root: &Path, name: impl AsRef<Path>) -> io::Result<Self> {
		Self::find(root, name.as_ref(), true)
	}

	fn find(root: &Path, name: &Path, create: bool) -> io::Result<Self> {
		const DIRECTORY: libc::c_int = libc::O_PATH | libc::O_DIRECTORY;
		let mut names = Vec::new();
		for component in name.components() {
			let Component::Normal(component) = component else {
				return Err(io::Error::new(
					io::ErrorKind::InvalidInput,
					format!("{} is not a name below a directory", name.display()),
				));
			};
			names.push(CString::new(component.as_bytes())?);
		}
		let last = names.pop().ok_or(io::ErrorKind::InvalidInput)?;
		// The root itself can be reached through links.
		let mut dir = fs::OpenOptions::new()
			.read(true)
			.custom_flags(DIRECTORY)
			.open(root)?;
		let mut path = root.to_owned();
		for name in names {
			path.push(OsStr::from_bytes(name.to_bytes()));
			let fd = dir.as_raw_fd();
			let open = || open_at(fd, &name, DIRECTORY, 0);
			let found = match open() {
				Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
					// SAFETY: the name is a NUL-terminated string that outlives
					// the call.
					match done(unsafe { libc::mkdirat(fd, name.as_ptr(), 0o777) }) {
						Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
						_ => open(),
					}
				}
				found => found,
			};
			dir = match found {
				Ok(found) => found,
				Err(e) => {
					return Err(if kind_at(fd, &name)? == Some(libc::S_IFLNK) {
						through(&path)
					} else {
						e
					});
				}
			};
		}
		Ok(Spot { dir, name: last })
	}

	/// A path that names this place while the spot is there, wherever the
	/// directory is by then.
	pub fn path(&self) -> io::Result<PathBuf> {
		let dir = PathBuf::from(format!("/proc/self/fd/{}", self.dir.as_raw_fd()));
		if fs::metadata(&dir)?.ino() != self.dir.metadata()?.ino() {
			return Err(io::ErrorKind::Unsupported.into());
		}
		Ok(dir.join(OsStr::from_bytes(self.name.to_bytes())))
	}

	/// The type bits of what is there; `None` for nothing.
	pub fn kind(&self) -> io::Result<Option<libc::mode_t>> {
		kind_at(self.dir.as_raw_fd(), &self.name)
	}

	/// Create a directory, or leave the one that is there.
	pub fn create_dir(&self) -> io::Result<()> {
		match self.create_new_dir() {
			Err(e)
				if e.kind() == io::ErrorKind::AlreadyExists
					&& self.kind()? == Some(libc::S_IFDIR) =>
			{
				Ok(())
			}
			created => created,
		}
	}

	pub fn create_new_dir(&self) -> io::Result<()> {
		// SAFETY: the name is a NUL-terminated string that outlives the call.
		done(unsafe { libc::mkdirat(self.dir.as_raw_fd(), self.name.as_ptr(), 0o777) }).map(drop)
	}

	/// The directory that is there, to change its owner and mode.
	pub fn open_dir(&self) -> io::Result<File> {
		open_at(
			self.dir.as_raw_fd(),
			&self.name,
			libc::O_RDONLY | libc::O_DIRECTORY,
			0,
		)
	}

	/// Remove an empty directory.
	pub fn remove_dir(&self) -> io::Result<()> {
		self.unlink(libc::AT_REMOVEDIR)
	}

	fn unlink(&self, flags: libc::c_int) -> io::Result<()> {
		// SAFETY: the name is a NUL-terminated string that outlives the call.
		done(unsafe { libc::unlinkat(self.dir.as_raw_fd(), self.name.as_ptr(), flags) }).map(drop)
	}

	/// Create a link to `target` where nothing is.
	pub fn symlink(&self, target: &Path) -> io::Result<()> {
		let target = CString::new(target.as_os_str().as_bytes())?;
		// SAFETY: both are NUL-terminated strings that outlive the call.
		done(unsafe { libc::symlinkat(target.as_ptr(), self.dir.as_raw_fd(), self.name.as_ptr()) })
			.map(drop)
	}

	/// Create a file where nothing is, which only its owner can read for now.
	pub fn create(&self) -> io::Result<File> {
		open_at(
			self.dir.as_raw_fd(),
			&self.name,
			libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
			0o600,
		)
	}

	/// Remove whatever is there. A directory is first moved to `scratch`, a
	/// directory on the same file system that is nobody else's.
	pub fn clear(&self, scratch: &Path) -> io::Result<()> {
		match self.kind()? {
			None => Ok(()),
			Some(libc::S_IFDIR) => {
				let gone = tempfile::Builder::new()
					.permissions(Permissions::from_mode(0o700))
					.tempdir_in(scratch)?;
				rename(self, &gone.path().join("gone"))?;
				gone.close()
			}
			Some(_) => self.unlink(0),
		}
	}
}

/// Not one of the errors that say that nothing is there.
fn through(link: &Path) -> io::Error {
	io::Error::other(format!(
		"{} is a link, and nothing is changed through it",
		link.display()
	))
}

/// Remove `name` below `root` if it is a directory that has only directories
/// in it. What cannot be removed stays.
pub(super) fn remove_empty(root: &Path, name: &Path) {
	let Ok(spot) = Spot::at(root, name) else {
		return;
	};
	if !matches!(spot.kind(), Ok(Some(libc::S_IFDIR))) {
		return;
	}
	// The path is only good for reading.
	for entry in fs::read_dir(root.join(name))
		.into_iter()
		.flatten()
		.flatten()
	{
		remove_empty(root, &name.join(entry.file_name()));
	}
	let _ = spot.remove_dir();
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::symlink;

	use super::*;

	#[test]
	fn nothing_is_reached_through_a_link() {
		let dir = tempfile::tempdir().unwrap();
		let (root, out) = (dir.path().join("root"), dir.path().join("out"));
		fs::create_dir_all(root.join("real/deep")).unwrap();
		fs::create_dir_all(out.join("sub/empty")).unwrap();
		fs::write(out.join("sub/x"), "mine").unwrap();
		symlink(&out, root.join("absolute")).unwrap();
		symlink("../out", root.join("relative")).unwrap();
		symlink("real", root.join("within")).unwrap();
		symlink(&out, root.join("real/deep/nested")).unwrap();
		symlink("nowhere", root.join("dangling")).unwrap();
		for link in [
			"absolute",
			"relative",
			"within",
			"real/deep/nested",
			"dangling",
		] {
			for name in ["x", "sub/x", "new/x"] {
				let name = format!("{link}/{name}");
				for found in [Spot::at(&root, &name), Spot::making(&root, &name)] {
					let Err(e) = found else {
						panic!("{name} was reached");
					};
					assert!(e.to_string().contains(" is a link"), "{name}: {e}");
					assert!(!super::super::is_missing(&e), "{name}");
				}
			}
			remove_empty(&root, Path::new(link));
			remove_empty(&root, &Path::new(link).join("sub/empty"));
			assert!(root.join(link).is_symlink());
		}
		assert!(out.join("sub/empty").is_dir());
		assert!(!out.join("new").exists());
		for name in ["../out/x", "/etc", "", "real/../../out/x"] {
			assert!(Spot::making(&root, name).is_err(), "{name}");
		}

		// What is missing, or in the way, is told apart from that.
		let e = Spot::at(&root, "none/x").err().unwrap();
		assert_eq!(e.kind(), io::ErrorKind::NotFound);
		fs::write(root.join("file"), "").unwrap();
		let e = Spot::making(&root, "file/x").err().unwrap();
		assert_eq!(e.kind(), io::ErrorKind::NotADirectory);
	}

	#[test]
	fn a_directory_that_is_replaced_later_is_still_the_one_that_was_found() {
		let dir = tempfile::tempdir().unwrap();
		let (root, out) = (dir.path().join("root"), dir.path().join("out"));
		fs::create_dir_all(root.join("mods")).unwrap();
		fs::create_dir_all(out.join("old")).unwrap();
		fs::write(out.join("a"), "mine").unwrap();
		let spots = ["a", "b", "old", "dir"].map(|name| {
			let name = Path::new("mods").join(name);
			Spot::at(&root, name).unwrap()
		});
		fs::rename(root.join("mods"), root.join("moved")).unwrap();
		symlink(&out, root.join("mods")).unwrap();
		let [a, b, old, new] = spots;
		fs::write(b.path().unwrap(), "new").unwrap();
		assert_eq!(fs::read_to_string(root.join("moved/b")).unwrap(), "new");
		b.clear(dir.path()).unwrap();
		io::Write::write_all(&mut a.create().unwrap(), b"new").unwrap();
		b.symlink(Path::new("a")).unwrap();
		assert!(old.remove_dir().is_err());
		new.create_dir().unwrap();
		a.clear(dir.path()).unwrap();
		new.clear(dir.path()).unwrap();
		assert_eq!(fs::read_to_string(out.join("a")).unwrap(), "mine");
		assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
		assert!(root.join("moved/b").is_symlink());
		assert_eq!(fs::read_dir(root.join("moved")).unwrap().count(), 1);
	}
}
