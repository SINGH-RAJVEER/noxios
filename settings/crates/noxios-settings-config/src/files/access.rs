//! Who may read and write a file that takes the place of another one: the same
//! users as before, or fewer, and never more.

use std::fs::{File, Metadata, Permissions};
use std::io::{Error, ErrorKind};
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown};
use std::path::Path;

use anyhow::anyhow;

use super::{Fault, fault};

pub(super) const LIST: &std::ffi::CStr = c"system.posix_acl_access";

/// Gives `new` the owner, access lists, and mode of `old`.
///
/// Only root and members of the group of `old` can keep that group. For
/// everybody else the replacement gets another one, and the rights of both
/// groups shrink to what everyone had. The text returned says so.
pub(super) fn like(old: &File, new: &File, target: &Path) -> Result<Option<String>, Fault> {
	let read = |file: &File| -> Result<Metadata, Fault> {
		file.metadata()
			.map_err(|error| fault(error, "reading", target))
	};
	let (wanted, now) = (read(old)?, read(new)?);
	let regrouped = if wanted.uid() != now.uid() {
		fchown(new, Some(wanted.uid()), Some(wanted.gid())).map_err(|error| {
			Fault::Refused(anyhow::Error::new(error).context(format!(
				"{} belongs to user {} and group {}, which its replacement could not keep; make this change as that user",
				target.display(),
				wanted.uid(),
				wanted.gid()
			)))
		})?;
		false
	} else if wanted.gid() != now.gid() {
		match fchown(new, None, Some(wanted.gid())) {
			Ok(()) => false,
			Err(error) if error.kind() == ErrorKind::PermissionDenied => true,
			Err(error) => return Err(fault(error, "keeping the group of", target)),
		}
	} else {
		false
	};
	let keeping = |error| fault(error, "keeping the access lists and attributes of", target);
	let mut mode = wanted.mode() & 0o7777;
	let mut list = attribute(old, LIST).map_err(keeping)?;
	if regrouped {
		// Members of the old group count as everyone now, and members of the
		// new one did before.
		mode = narrowed(mode, list.as_mut()).ok_or_else(|| {
			Fault::Refused(anyhow!(
				"{} belongs to group {}, which its replacement could not keep, and its access list cannot be read; make this change as a member of that group",
				target.display(),
				wanted.gid()
			))
		})?;
	}
	match &list {
		Some(list) => set(new, LIST, list).map_err(keeping)?,
		// One that the directory gives every new file would let others in.
		None => clear(new, LIST).map_err(keeping)?,
	}
	notes(old, new).map_err(keeping)?;
	new.set_permissions(Permissions::from_mode(mode))
		.map_err(|error| fault(error, "keeping the mode of", target))?;
	Ok(regrouped.then(|| {
		format!(
			"{} belongs to group {} now: only a member of group {} or root can keep that one. So that nobody can do more with it than before, its mode is {mode:04o}; it was {:04o}.",
			target.display(),
			now.gid(),
			wanted.gid(),
			wanted.mode() & 0o7777
		)
	}))
}

/// `mode` for a file whose group changes, and its access list with it. `None`
/// when the list is not one that is known.
pub(super) fn narrowed(mode: u32, list: Option<&mut Vec<u8>>) -> Option<u32> {
	// The replacement does not run or pass on anything for the new group.
	let mode = mode & !0o2000;
	let Some(list) = list else {
		let both = (mode >> 3) & mode & 0o7;
		return Some(mode & !0o77 | both << 3 | both);
	};
	// A version, then for each entry a tag, rights, and an id. See acl(5).
	const GROUP_OBJ: u16 = 0x04;
	const GROUP: u16 = 0x08;
	const MASK: u16 = 0x10;
	const OTHER: u16 = 0x20;
	let (version, entries) = list.split_at_mut_checked(4)?;
	if version != 2_u32.to_le_bytes() || !entries.len().is_multiple_of(8) {
		return None;
	}
	let (entries, _) = entries.as_chunks_mut::<8>();
	let tag = |entry: &[u8; 8]| u16::from_le_bytes([entry[0], entry[1]]);
	let all = |tags: &[u16]| {
		entries
			.iter()
			.filter(|entry| tags.contains(&tag(entry)))
			.fold(0o7, |rights, entry| rights & entry[2])
	};
	let others = all(&[GROUP_OBJ, MASK, OTHER]);
	// A member of the new group that is also in a named one had only the
	// rights of that.
	let group = others & all(&[GROUP]);
	for entry in entries {
		match tag(entry) {
			GROUP_OBJ => entry[2] = group,
			OTHER => entry[2] = others,
			_ => {}
		}
	}
	Some(mode & !0o7 | u32::from(others))
}

/// Copies user attributes. Others, such as security labels, follow from the
/// directory.
fn notes(old: &File, new: &File) -> std::io::Result<()> {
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
		if name.starts_with(b"user.")
			&& let Ok(name) = std::ffi::CStr::from_bytes_with_nul(name)
			&& let Some(value) = attribute(old, name)?
		{
			set(new, name, &value)?;
		}
	}
	Ok(())
}

fn sized(size: isize) -> std::io::Result<usize> {
	usize::try_from(size).map_err(|_| Error::last_os_error())
}

pub(super) fn attribute(file: &File, name: &std::ffi::CStr) -> std::io::Result<Option<Vec<u8>>> {
	let mut value = vec![0_u8; 64 * 1024];
	// SAFETY: the descriptor is open, `name` ends with a zero byte, and the
	// buffer has the length given.
	let size = sized(unsafe {
		libc::fgetxattr(
			file.as_raw_fd(),
			name.as_ptr(),
			value.as_mut_ptr().cast(),
			value.len(),
		)
	});
	match size {
		Ok(size) => {
			value.truncate(size);
			Ok(Some(value))
		}
		Err(error) if none(&error) => Ok(None),
		Err(error) => Err(error),
	}
}

fn none(error: &Error) -> bool {
	matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP))
}

fn set(file: &File, name: &std::ffi::CStr, value: &[u8]) -> std::io::Result<()> {
	// SAFETY: as in `attribute`.
	let done = unsafe {
		libc::fsetxattr(
			file.as_raw_fd(),
			name.as_ptr(),
			value.as_ptr().cast(),
			value.len(),
			0,
		)
	};
	if done == 0 {
		Ok(())
	} else {
		Err(Error::last_os_error())
	}
}

fn clear(file: &File, name: &std::ffi::CStr) -> std::io::Result<()> {
	// SAFETY: as in `attribute`.
	if unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) } == 0 {
		return Ok(());
	}
	let error = Error::last_os_error();
	if none(&error) { Ok(()) } else { Err(error) }
}

/// Whether something is mounted at the file itself. Nothing can be renamed to
/// such a name. Kernels before 5.8 do not say, and the rename fails there.
pub(super) fn is_mount(file: &File) -> bool {
	// SAFETY: all fields are integers, for which zero is a value.
	let mut found: libc::statx = unsafe { std::mem::zeroed() };
	// SAFETY: the descriptor is open, the name ends with a zero byte, and
	// `found` has room for the result.
	let done = unsafe {
		libc::statx(
			file.as_raw_fd(),
			c"".as_ptr(),
			libc::AT_EMPTY_PATH,
			0,
			&raw mut found,
		)
	};
	let mount = u64::try_from(libc::STATX_ATTR_MOUNT_ROOT).unwrap_or(0);
	done == 0 && found.stx_attributes & mount != 0
}

/// Whether this user may not create files in `dir`, which exists.
pub(super) fn is_closed(dir: &Path) -> bool {
	let Ok(name) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
		return false;
	};
	// SAFETY: the name ends with a zero byte.
	let done = unsafe {
		libc::faccessat(
			libc::AT_FDCWD,
			name.as_ptr(),
			libc::W_OK | libc::X_OK,
			libc::AT_EACCESS,
		)
	};
	done != 0 && Error::last_os_error().raw_os_error() == Some(libc::EACCES)
}
