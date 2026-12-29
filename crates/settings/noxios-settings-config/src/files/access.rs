//! Who may read and write a file that takes the place of another one: the same
//! users as before, or fewer, and never more.

use std::ffi::CString;
use std::fs::{File, Metadata, Permissions};
use std::io::Error;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, fchown};
use std::path::Path;

use anyhow::anyhow;

use super::{Fault, fault};

pub(super) const LIST: &std::ffi::CStr = c"system.posix_acl_access";

/// Gives `new` the owner, access lists, and mode of `old`.
///
/// Only root can keep another user's file, and only root and members of its
/// group can keep that. For everybody else the replacement is their own, and
/// without the group the rights of both groups shrink to what everyone had.
/// The text returned says so.
pub(super) fn like(old: &File, new: &File, target: &Path) -> Result<Option<String>, Fault> {
	let owner = old
		.metadata()
		.map_err(|error| fault(error, "reading", target))?
		.uid();
	like_of(owner, old, new, target)
}

/// [`like`] for a file that belongs to `owner`.
pub(super) fn like_of(
	owner: u32,
	old: &File,
	new: &File,
	target: &Path,
) -> Result<Option<String>, Fault> {
	let read = |file: &File| -> Result<Metadata, Fault> {
		file.metadata()
			.map_err(|error| fault(error, "reading", target))
	};
	let (wanted, now) = (read(old)?, read(new)?);
	let given = |owner, group| match fchown(new, owner, group) {
		Ok(()) => Ok(true),
		// An id that a user namespace does not have cannot be given either.
		Err(error) if matches!(error.raw_os_error(), Some(libc::EPERM | libc::EINVAL)) => Ok(false),
		Err(error) => Err(fault(error, "keeping the owner and group of", target)),
	};
	let reowned = owner != now.uid() && !given(Some(owner), None)?;
	let regrouped = wanted.gid() != now.gid() && !given(None, Some(wanted.gid()))?;
	let keeping = |error| fault(error, "keeping the access lists and attributes of", target);
	let mut mode = wanted.mode() & 0o7777;
	if reowned {
		// It does not run as the new owner, who could read and write it.
		mode = mode & !0o4000 | 0o600;
	}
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
	let was = wanted.mode() & 0o7777;
	let (narrowed, changed) = if mode == was {
		let same = format!("Its mode is still {mode:04o}.");
		(same.clone(), same)
	} else {
		let change = format!("ts mode is {mode:04o}; it was {was:04o}.");
		(
			format!("So that nobody can do more with it than before, i{change}"),
			format!("I{change}"),
		)
	};
	let mut notes = Vec::new();
	if reowned {
		notes.push(format!(
			"{} belongs to user {} now: only root can keep the file of another user. User {}, who had it before, can do with it what its group and everyone else can. {changed}",
			target.display(),
			now.uid(),
			owner
		));
	}
	if regrouped {
		notes.push(format!(
			"{} belongs to group {} now: only a member of group {} or root can keep that one. {narrowed}",
			target.display(),
			now.gid(),
			wanted.gid()
		));
	}
	Ok((!notes.is_empty()).then(|| notes.join(" ")))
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

/// Whether something is mounted at the file itself, and whether it is immutable
/// or append-only. Nothing can be renamed to such a name. Kernels before 5.8 do
/// not say that of a mount, and the rename fails there.
fn attributes(path: &Path) -> (bool, bool) {
	let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
		return (false, false);
	};
	// SAFETY: all fields are integers, for which zero is a value.
	let mut found: libc::statx = unsafe { std::mem::zeroed() };
	// SAFETY: the name ends with a zero byte, and `found` has room for the
	// result.
	let done = unsafe {
		libc::statx(
			libc::AT_FDCWD,
			name.as_ptr(),
			libc::AT_SYMLINK_NOFOLLOW,
			0,
			&raw mut found,
		)
	};
	let has = |attribute: libc::c_int| {
		done == 0 && found.stx_attributes & u64::try_from(attribute).unwrap_or(0) != 0
	};
	(
		has(libc::STATX_ATTR_MOUNT_ROOT),
		has(libc::STATX_ATTR_IMMUTABLE) || has(libc::STATX_ATTR_APPEND),
	)
}

/// Why this user may not create files in `dir`, which exists.
fn denied(dir: &Path) -> Option<Error> {
	let name = CString::new(dir.as_os_str().as_bytes()).ok()?;
	// SAFETY: the name ends with a zero byte.
	let done = unsafe {
		libc::faccessat(
			libc::AT_FDCWD,
			name.as_ptr(),
			libc::W_OK | libc::X_OK,
			libc::AT_EACCESS,
		)
	};
	(done != 0).then(Error::last_os_error)
}

/// The user this process acts as.
pub(super) fn user() -> u32 {
	// SAFETY: it has no preconditions.
	unsafe { libc::geteuid() }
}

/// Why nothing can take the place of `target` in `dir`, or be taken away from
/// there, whatever it holds. Says it of `target`, without naming it.
pub(super) fn obstacle(target: &Path, dir: &Path) -> Option<String> {
	let (mounted, fixed) = attributes(target);
	if mounted {
		return Some("is a mount point, and a file is replaced by a new one, which a mount does not allow; change the file that is mounted there, or mount its directory instead".into());
	}
	if fixed {
		return Some("is immutable or append-only; remove that attribute with chattr first".into());
	}
	if let Some(error) = denied(dir) {
		return Some(match error.raw_os_error() {
			Some(libc::EROFS) => format!(
				"cannot be replaced, because {} is on a read-only file system",
				dir.display()
			),
			Some(libc::EPERM) => format!(
				"cannot be replaced, because {} is immutable; remove that attribute with chattr first",
				dir.display()
			),
			_ => format!(
				"cannot be replaced, because you may not create files in {}, and a change is written to a new file there first; give yourself write permission on that directory, or make this change as a user who has it",
				dir.display()
			),
		});
	}
	if attributes(dir).1 {
		return Some(format!(
			"cannot be replaced, because {} is append-only; remove that attribute with chattr first",
			dir.display()
		));
	}
	let (owner, dir) = (target.symlink_metadata().ok()?.uid(), dir.metadata().ok()?);
	(dir.mode() & 0o1000 != 0 && user() != 0 && dir.uid() != user() && owner != user()).then(|| {
		format!(
			"belongs to user {owner}, and in a directory with the sticky bit only that user or root can replace it; make this change as one of them"
		)
	})
}
