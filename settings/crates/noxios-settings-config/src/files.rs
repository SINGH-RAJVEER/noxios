//! Writes that leave a file with its old text or its new one, never with less.
//!
//! Everything that changes a file of the user goes through [`write`]: the new
//! text is written and synced beside the file and then takes its name in one
//! step, so a full disk or a kill at any point costs nothing. A change to
//! several files takes a [`Backup`] of each first. Putting one back is a
//! rename as well, which needs no disk space.

use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{ErrorKind, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use tempfile::{NamedTempFile, TempPath};

/// Starts the name of every file that only exists during a write. The process
/// id follows, so that what a killed process left can be told apart. The name
/// has no `.nix` at its end, so nothing imports it.
const PREFIX: &str = ".noxios-settings-write-";
/// Ends the name of a backup that could not be put back.
const KEPT: &str = ".noxios-settings-before";

/// Why a file was not written.
enum Fault {
	/// It cannot be replaced by this user, whatever the text is.
	Refused(anyhow::Error),
	Failed(anyhow::Error),
}

impl From<Fault> for anyhow::Error {
	fn from(fault: Fault) -> Self {
		match fault {
			Fault::Refused(error) | Fault::Failed(error) => error,
		}
	}
}

/// An I/O error, sorted by whether a retry with other text could help.
fn fault(error: std::io::Error, doing: &str, path: &Path) -> Fault {
	let refused = matches!(
		error.kind(),
		ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
	);
	let error = anyhow::Error::new(error).context(format!("{doing} {}", path.display()));
	if refused {
		Fault::Refused(error)
	} else {
		Fault::Failed(error)
	}
}

/// Replaces the text of `path` in one step. A link keeps pointing at the file
/// it names, and a file that exists keeps its owner, mode, and access lists.
/// Missing directories are created.
///
/// # Errors
///
/// `path` is as it was. A file that cannot be replaced and keep those is
/// refused.
pub fn write(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
	replace(path, bytes.as_ref(), 0o666)
}

/// [`write`] for a file that only its owner reads, unless it exists already.
///
/// # Errors
///
/// As for [`write`].
pub fn write_private(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
	replace(path, bytes.as_ref(), 0o600)
}

fn replace(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
	let target = resolved(path);
	let old = replaceable(&target)?;
	let dir = parent(&target)?;
	let created = Created::make(dir)?;
	let file = whole(dir, &target, bytes, old.as_ref(), mode)?;
	file.persist(&target)
		.map_err(|error| error.error)
		.with_context(|| format!("replacing {}", target.display()))?;
	created.keep();
	sync(dir);
	Ok(())
}

/// The file `path` names, through links whose last target may not exist yet.
#[must_use]
pub fn resolved(path: &Path) -> PathBuf {
	let mut path = path.to_path_buf();
	// The kernel gives up after 40 links too.
	for _ in 0..40 {
		let Ok(target) = fs::read_link(&path) else {
			break;
		};
		path = path.parent().unwrap_or(Path::new("/")).join(target);
	}
	path
}

fn parent(path: &Path) -> Result<&Path> {
	path.parent()
		.map(|dir| {
			if dir.as_os_str().is_empty() {
				Path::new(".")
			} else {
				dir
			}
		})
		.with_context(|| format!("{} has no parent directory", path.display()))
}

/// What is at `target`, when a new file may take its place. Writing to the
/// file itself has to be allowed too, so a read-only file stays one.
fn replaceable(target: &Path) -> Result<Option<File>, Fault> {
	let refuse = |why: &str| Err(Fault::Refused(anyhow!("{} {why}", target.display())));
	let metadata = match fs::metadata(target) {
		Ok(metadata) => metadata,
		Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(fault(error, "reading", target)),
	};
	if !metadata.is_file() {
		return refuse("is not a regular file");
	}
	if metadata.nlink() > 1 {
		return refuse(
			"has another hard link, and replacing it would separate the two; use a symbolic link",
		);
	}
	OpenOptions::new()
		.read(true)
		.write(true)
		.open(target)
		.map(Some)
		.map_err(|error| fault(error, "writing", target))
}

/// Writes `bytes` to a new file in `dir`, as the replacement of `target`.
fn whole(
	dir: &Path,
	target: &Path,
	bytes: &[u8],
	old: Option<&File>,
	mode: u32,
) -> Result<NamedTempFile, Fault> {
	sweep(dir);
	let mut file = tempfile::Builder::new()
		.prefix(&format!("{PREFIX}{}-", std::process::id()))
		// A private file must not be readable while it is written.
		.permissions(Permissions::from_mode(if old.is_some() {
			0o600
		} else {
			mode
		}))
		.tempfile_in(dir)
		.map_err(|error| fault(error, "writing in", dir))?;
	file.write_all(bytes)
		.map_err(|error| fault(error, "writing", target))?;
	if let Some(old) = old {
		like(old, file.as_file(), target)?;
	}
	file.as_file()
		.sync_all()
		.map_err(|error| fault(error, "writing", target))?;
	Ok(file)
}

/// Gives `new` the owner, access lists, and mode of `old`.
fn like(old: &File, new: &File, target: &Path) -> Result<(), Fault> {
	let read = |file: &File| -> Result<Metadata, Fault> {
		file.metadata()
			.map_err(|error| fault(error, "reading", target))
	};
	let (wanted, now) = (read(old)?, read(new)?);
	if (wanted.uid(), wanted.gid()) != (now.uid(), now.gid()) {
		std::os::unix::fs::fchown(new, Some(wanted.uid()), Some(wanted.gid())).map_err(|error| {
			Fault::Refused(anyhow::Error::new(error).context(format!(
				"{} belongs to user {} and group {}, which its replacement could not keep; make this change as that user",
				target.display(),
				wanted.uid(),
				wanted.gid()
			)))
		})?;
	}
	#[cfg(target_os = "linux")]
	attributes(old, new)
		.map_err(|error| fault(error, "keeping the access lists and attributes of", target))?;
	new.set_permissions(Permissions::from_mode(wanted.mode() & 0o7777))
		.map_err(|error| fault(error, "keeping the mode of", target))
}

/// Copies access lists and user attributes. Others, such as security labels,
/// follow from the directory.
#[cfg(target_os = "linux")]
fn attributes(old: &File, new: &File) -> std::io::Result<()> {
	use std::ffi::CStr;

	let sized = |size: isize| usize::try_from(size).map_err(|_| std::io::Error::last_os_error());
	let mut names = vec![0_u8; 64 * 1024];
	// SAFETY: the descriptor is open, and the buffer has the length given.
	let size =
		sized(unsafe { libc::flistxattr(old.as_raw_fd(), names.as_mut_ptr().cast(), names.len()) });
	let size = match size {
		Ok(size) => size,
		Err(error) if error.raw_os_error() == Some(libc::ENOTSUP) => return Ok(()),
		Err(error) => return Err(error),
	};
	for name in names[..size].split_inclusive(|byte| *byte == 0) {
		let Ok(name) = CStr::from_bytes_with_nul(name) else {
			continue;
		};
		let text = name.to_bytes();
		if text != b"system.posix_acl_access" && !text.starts_with(b"user.") {
			continue;
		}
		let mut value = vec![0_u8; 64 * 1024];
		// SAFETY: as above, and `name` ends with a zero byte.
		let size = sized(unsafe {
			libc::fgetxattr(
				old.as_raw_fd(),
				name.as_ptr(),
				value.as_mut_ptr().cast(),
				value.len(),
			)
		})?;
		// SAFETY: as above, and `value` holds `size` bytes.
		let set = unsafe {
			libc::fsetxattr(
				new.as_raw_fd(),
				name.as_ptr(),
				value.as_ptr().cast(),
				size,
				0,
			)
		};
		if set != 0 {
			return Err(std::io::Error::last_os_error());
		}
	}
	Ok(())
}

/// Makes the rename itself survive a power failure. The file is whole either
/// way, so a filesystem that cannot do this is no error.
fn sync(dir: &Path) {
	let _ = File::open(dir).and_then(|dir| dir.sync_all());
}

/// Removes what processes that were killed left in `dir`, but not what
/// [`keep`] made read-only.
fn sweep(dir: &Path) {
	for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
		if entry
			.metadata()
			.is_ok_and(|metadata| metadata.mode() & 0o200 == 0)
		{
			continue;
		}
		let name = entry.file_name();
		let process = name
			.to_str()
			.and_then(|name| name.strip_prefix(PREFIX)?.split('-').next())
			.and_then(|process| process.parse::<libc::pid_t>().ok());
		let Some(process) = process.filter(|process| *process > 0) else {
			continue;
		};
		// SAFETY: signal 0 only asks whether the process exists.
		let gone = unsafe { libc::kill(process, 0) } != 0
			&& std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
		if gone {
			let _ = fs::remove_file(entry.path());
		}
	}
}

/// Directories that did not exist, outermost first.
fn missing(dir: &Path) -> Vec<PathBuf> {
	let mut missing: Vec<PathBuf> = dir
		.ancestors()
		.take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
		.map(Path::to_path_buf)
		.collect();
	missing.reverse();
	missing
}

fn remove_empty(dirs: &[PathBuf]) {
	for dir in dirs.iter().rev() {
		let _ = fs::remove_dir(dir);
	}
}

/// Directories made for one file, removed again when it is not written.
struct Created(Vec<PathBuf>);

impl Created {
	fn make(dir: &Path) -> Result<Self> {
		let created = Self(missing(dir));
		fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		Ok(created)
	}

	fn keep(mut self) {
		self.0.clear();
	}
}

impl Drop for Created {
	fn drop(&mut self) {
		remove_empty(&self.0);
	}
}

/// What a file held before a change to several files.
#[derive(Debug)]
pub struct Backup {
	target: PathBuf,
	before: Before,
}

#[derive(Debug)]
enum Before {
	/// There was no file, nor these directories.
	Missing(Vec<PathBuf>),
	Text(TempPath),
	/// [`write`] refuses this file, so it stays as it is.
	Fixed,
}

impl Backup {
	/// Copies `path` beside itself. The copy goes away with this value.
	///
	/// # Errors
	///
	/// Fails when there is no room for it or `path` cannot be replaced, so
	/// that the change can be refused before it starts.
	pub fn take(path: &Path) -> Result<Self> {
		Self::copy(path, None).map_err(Into::into)
	}

	/// [`Self::take`] for a file that may turn out not to be changed. One that
	/// [`write`] would refuse needs no copy.
	///
	/// # Errors
	///
	/// Fails when there is no room for the copy.
	pub fn take_if_writable(path: &Path) -> Result<Self> {
		match Self::copy(path, None) {
			Err(Fault::Refused(_)) => Ok(Self {
				target: resolved(path),
				before: Before::Fixed,
			}),
			other => other.map_err(Into::into),
		}
	}

	/// [`Self::take`] with the copy in `dir`, for a file whose directory is
	/// read while the change runs.
	///
	/// # Errors
	///
	/// As for [`Self::take`].
	pub fn take_in(path: &Path, dir: &Path) -> Result<Self> {
		fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		Self::copy(path, Some(dir)).map_err(Into::into)
	}

	fn copy(path: &Path, dir: Option<&Path>) -> Result<Self, Fault> {
		let target = resolved(path);
		let beside = parent(&target).map_err(Fault::Refused)?;
		let before = match replaceable(&target)? {
			None => Before::Missing(missing(beside)),
			Some(old) => {
				let bytes = fs::read(&target).map_err(|error| fault(error, "reading", &target))?;
				let copy = whole(dir.unwrap_or(beside), &target, &bytes, Some(&old), 0o600)?;
				Before::Text(copy.into_temp_path())
			}
		};
		Ok(Self { target, before })
	}

	/// Puts the file back as it was.
	///
	/// # Errors
	///
	/// The message says where the old text is.
	pub fn restore(self) -> Result<()> {
		let target = &self.target;
		let copy = match self.before {
			Before::Fixed => return Ok(()),
			Before::Missing(dirs) => {
				match fs::remove_file(target) {
					Err(error) if error.kind() != ErrorKind::NotFound => {
						return Err(error).with_context(|| {
							format!(
								"{}, which this change created, could not be removed",
								target.display()
							)
						});
					}
					_ => {}
				}
				remove_empty(&dirs);
				return Ok(());
			}
			Before::Text(copy) => copy,
		};
		if fs::read(target).is_ok_and(|now| fs::read(&copy).is_ok_and(|before| before == now)) {
			return Ok(());
		}
		let dir = parent(target)?;
		let failed = match copy.persist(target) {
			Ok(()) => {
				sync(dir);
				return Ok(());
			}
			Err(failed) => failed,
		};
		let (copy, mut error) = (failed.path, anyhow::Error::new(failed.error));
		if error
			.downcast_ref::<std::io::Error>()
			.is_some_and(|error| error.kind() == ErrorKind::CrossesDevices)
		{
			let written = fs::read(&copy)
				.map_err(Into::into)
				.and_then(|bytes| write(target, bytes));
			match written {
				Ok(()) => return Ok(()),
				Err(failed) => error = failed,
			}
		}
		bail!(
			"{} could not be put back ({error:#}); its text from before this change is in {}",
			target.display(),
			keep(copy, target)?.display()
		)
	}
}

/// Keeps `copy`, the only one left of the text of `target`, under a name that
/// nothing cleans up. Where no file can be renamed it keeps the name it has,
/// and is made read-only so that [`sweep`] leaves it alone.
fn keep(mut copy: TempPath, target: &Path) -> Result<PathBuf> {
	let name = target.file_name().unwrap_or_default();
	for number in 1..100 {
		let mut name = name.to_os_string();
		name.push(KEPT);
		if number > 1 {
			name.push(format!("-{number}"));
		}
		let kept = copy.with_file_name(name);
		copy = match copy.persist_noclobber(&kept) {
			Ok(()) => return Ok(kept),
			Err(failed) if failed.error.kind() == ErrorKind::AlreadyExists => failed.path,
			Err(failed) => {
				copy = failed.path;
				break;
			}
		};
	}
	let kept = copy.keep().map_err(|failed| failed.error)?;
	let mode = fs::metadata(&kept)?.mode() & 0o555;
	fs::set_permissions(&kept, Permissions::from_mode(mode))
		.with_context(|| format!("keeping {}", kept.display()))?;
	Ok(kept)
}

/// Runs `write`, which may change `paths` and no other file, and puts all of
/// them back when it fails.
///
/// # Errors
///
/// The error of `write`, with the files that could not be put back.
pub fn together<T>(paths: &[PathBuf], write: impl FnOnce() -> Result<T>) -> Result<T> {
	let backups = paths
		.iter()
		.map(|path| Backup::take_if_writable(path))
		.collect::<Result<Vec<_>>>()?;
	write().map_err(|error| restored(backups, error))
}

/// Puts `backups` back, the last one first, and adds to `error` which ones
/// could not be.
#[must_use]
pub fn restored(backups: Vec<Backup>, error: anyhow::Error) -> anyhow::Error {
	let problems: Vec<String> = backups
		.into_iter()
		.rev()
		.filter_map(|backup| backup.restore().err())
		.map(|error| format!("{error:#}"))
		.collect();
	if problems.is_empty() {
		error
	} else {
		error.context(problems.join("\n"))
	}
}

#[cfg(test)]
mod tests {
	use std::os::unix::fs::symlink;

	use super::*;

	fn entries(dir: &Path) -> Vec<String> {
		let mut names: Vec<String> = fs::read_dir(dir)
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.collect();
		names.sort();
		names
	}

	#[test]
	fn a_replaced_file_keeps_its_links_mode_and_attributes() {
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::create_dir(at("real")).unwrap();
		fs::write(at("real/home.nix"), "old").unwrap();
		fs::set_permissions(at("real/home.nix"), Permissions::from_mode(0o640)).unwrap();
		symlink("real/home.nix", at("inner")).unwrap();
		symlink(at("inner"), at("home.nix")).unwrap();
		let file = File::open(at("real/home.nix")).unwrap();
		// SAFETY: the descriptor is open and both strings end with a zero byte.
		let marked = unsafe {
			libc::fsetxattr(
				file.as_raw_fd(),
				c"user.note".as_ptr(),
				c"kept".as_ptr().cast(),
				4,
				0,
			)
		} == 0;
		write(&at("home.nix"), "new").unwrap();
		assert_eq!(fs::read_to_string(at("real/home.nix")).unwrap(), "new");
		assert!(at("home.nix").symlink_metadata().unwrap().is_symlink());
		assert!(at("inner").symlink_metadata().unwrap().is_symlink());
		let metadata = fs::metadata(at("home.nix")).unwrap();
		assert_eq!(metadata.mode() & 0o7777, 0o640);
		if marked {
			let mut value = [0_u8; 8];
			let file = File::open(at("home.nix")).unwrap();
			// SAFETY: as above, and the buffer has the length given.
			let size = unsafe {
				libc::fgetxattr(
					file.as_raw_fd(),
					c"user.note".as_ptr(),
					value.as_mut_ptr().cast(),
					value.len(),
				)
			};
			assert_eq!((size, &value[..4]), (4, &b"kept"[..]));
		}

		// A link to a file that does not exist yet creates that file.
		symlink("real/later.nix", at("later.nix")).unwrap();
		write(&at("later.nix"), "made").unwrap();
		assert_eq!(fs::read_to_string(at("real/later.nix")).unwrap(), "made");
		assert_eq!(entries(&at("real")), ["home.nix", "later.nix"]);
	}

	#[test]
	fn what_cannot_be_replaced_safely_is_refused() {
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::write(at("one"), "old").unwrap();
		fs::hard_link(at("one"), at("two")).unwrap();
		let said = format!("{:#}", write(&at("one"), "new").unwrap_err());
		assert!(said.contains("hard link"), "{said}");
		fs::remove_file(at("two")).unwrap();
		fs::set_permissions(at("one"), Permissions::from_mode(0o444)).unwrap();
		// Root may write to a read-only file.
		if OpenOptions::new().write(true).open(at("one")).is_err() {
			let said = format!("{:#}", write(&at("one"), "new").unwrap_err());
			assert!(said.contains("ermission denied"), "{said}");
			assert_eq!(fs::read_to_string(at("one")).unwrap(), "old");
			// It cannot change, so a change around it needs no copy.
			assert!(Backup::take(&at("one")).is_err());
			Backup::take_if_writable(&at("one"))
				.unwrap()
				.restore()
				.unwrap();
		}
		assert_eq!(entries(dir.path()), ["one"]);
	}

	#[test]
	fn a_failed_change_leaves_no_file_or_directory_behind() {
		let dir = tempfile::tempdir().unwrap();
		let at = |name: &str| dir.path().join(name);
		fs::write(at("main"), "old").unwrap();
		let paths = [at("main"), at("new/deep/module")];
		let error = together(&paths, || -> Result<()> {
			write(&paths[0], "new")?;
			write(&paths[1], "new")?;
			bail!("the last step")
		})
		.unwrap_err();
		assert_eq!(format!("{error:#}"), "the last step");
		assert_eq!(fs::read_to_string(at("main")).unwrap(), "old");
		assert_eq!(entries(dir.path()), ["main"]);

		// A write that fails takes its own directories back.
		fs::write(at("file"), "").unwrap();
		assert!(write(&at("file/below"), "x").is_err());
		assert_eq!(entries(dir.path()), ["file", "main"]);
	}

	#[test]
	fn a_text_that_cannot_be_put_back_is_kept_and_named() {
		let dir = tempfile::tempdir().unwrap();
		let main = dir.path().join("home.nix");
		// The second time, the name of the first is taken.
		for (text, name) in [("old", "before"), ("older", "before-2")] {
			fs::write(&main, text).unwrap();
			let backup = Backup::take(&main).unwrap();
			// A directory in its place cannot be replaced by a file.
			fs::remove_file(&main).unwrap();
			fs::create_dir(&main).unwrap();
			let said = format!("{:#}", backup.restore().unwrap_err());
			fs::remove_dir(&main).unwrap();
			let kept = dir.path().join(format!("home.nix.noxios-settings-{name}"));
			assert!(
				said.ends_with(&format!("is in {}", kept.display())),
				"{said}"
			);
			assert_eq!(fs::read_to_string(kept).unwrap(), text);
		}
	}

	#[test]
	fn what_a_killed_process_left_is_removed_by_the_next_write() {
		let dir = tempfile::tempdir().unwrap();
		let mut child = std::process::Command::new("true").spawn().unwrap();
		let dead = format!("{PREFIX}{}-abc", child.id());
		child.wait().unwrap();
		let alive = format!("{PREFIX}{}-abc", std::process::id());
		for name in [&dead, &alive] {
			fs::write(dir.path().join(name), "").unwrap();
		}
		// One that was kept because it could not be renamed is no leftover.
		let kept = format!("{dead}-kept");
		fs::write(dir.path().join(&kept), "old").unwrap();
		fs::set_permissions(dir.path().join(&kept), Permissions::from_mode(0o444)).unwrap();
		write(&dir.path().join("home.nix"), "new").unwrap();
		let mut left = [alive.as_str(), kept.as_str(), "home.nix"];
		left.sort_unstable();
		assert_eq!(entries(dir.path()), left);
	}
}
