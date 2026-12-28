//! Who may read and write a file that takes the place of another one: the same
//! users as before, or fewer, and never more.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// What an access list is called.
pub(super) const LIST: &CStr = c"system.posix_acl_access";

fn is_root() -> bool {
	// SAFETY: `geteuid` has no preconditions.
	unsafe { libc::geteuid() == 0 }
}

/// The group, mode, access list and user attributes of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Access {
	pub group: u32,
	pub mode: u32,
	pub list: Option<Vec<u8>>,
	pub notes: Vec<(String, Vec<u8>)>,
}

impl Access {
	/// Of the regular file at `path`, or `None` when there is none.
	pub fn of(path: &Path) -> io::Result<Option<Self>> {
		let metadata = match path.symlink_metadata() {
			Err(e) if super::is_missing(&e) => return Ok(None),
			metadata => metadata?,
		};
		if !metadata.is_file() {
			return Ok(None);
		}
		let (mut list, mut notes) = (None, Vec::new());
		for name in names(path)? {
			let is_list = name.as_c_str() == LIST;
			if (is_list || name.to_bytes().starts_with(b"user."))
				&& let Some(value) = attribute(path, &name)?
			{
				if is_list {
					list = Some(value);
				} else if let Ok(name) = name.into_string() {
					notes.push((name, value));
				}
			}
		}
		Ok(Some(Access {
			group: metadata.gid(),
			mode: metadata.permissions().mode() & 0o7777,
			list,
			notes,
		}))
	}

	/// Give them to `file`, a new one. Only root and members of the group can
	/// keep that. For anyone else `file` has another one, and the rights of
	/// both groups shrink to what everyone had. The text returned says so.
	pub fn give(mut self, file: &File) -> io::Result<Option<String>> {
		let now = file.metadata()?.gid();
		let lost = now != self.group
			&& match fchown(file, None, Some(self.group)) {
				Err(e) if !is_root() && e.kind() == io::ErrorKind::PermissionDenied => true,
				given => given.map(|()| false)?,
			};
		let old = self.mode;
		if lost {
			self.narrow()?;
		}
		match &self.list {
			Some(list) => set(file, LIST, list)?,
			// One that the directory gives every new file would let others in.
			None => clear(file, LIST)?,
		}
		for (name, value) in &self.notes {
			set(file, &CString::new(name.as_str())?, value)?;
		}
		file.set_permissions(fs::Permissions::from_mode(self.mode))?;
		Ok(lost.then(|| {
			format!(
				"belongs to group {now} now, since only a member of group {} or root can keep that one; so that nobody can do more with it than before, its mode is {:04o}, and it was {old:04o}",
				self.group, self.mode
			)
		}))
	}

	/// Leave no right to a group, or to everyone, that they did not have:
	/// members of the old group count as everyone now, and members of the new
	/// one did before.
	fn narrow(&mut self) -> io::Result<()> {
		// See acl(5). A list is a version, and for each entry a tag, rights,
		// and an id.
		const GROUP_OBJ: u16 = 0x04;
		const GROUP: u16 = 0x08;
		const MASK: u16 = 0x10;
		const OTHER: u16 = 0x20;
		// Nor does it run as the new group.
		self.mode &= !0o2000;
		let Some(list) = &mut self.list else {
			let both = (self.mode >> 3) & self.mode & 0o7;
			self.mode = self.mode & !0o77 | both << 3 | both;
			return Ok(());
		};
		let unknown = || io::Error::other("its access list cannot be read");
		let (version, entries) = list.split_at_mut_checked(4).ok_or_else(unknown)?;
		if version != 2_u32.to_le_bytes() || !entries.len().is_multiple_of(8) {
			return Err(unknown());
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
		self.mode = self.mode & !0o7 | u32::from(others);
		Ok(())
	}
}

/// Why the file at `path` cannot be replaced and stay what it is, or `None`
/// when it can. Whoever may not write to it may not replace it either.
pub(super) fn obstacle(path: &Path) -> Option<String> {
	let metadata = path.symlink_metadata().ok()?;
	if !metadata.is_file() {
		return None;
	}
	let name = CString::new(path.as_os_str().as_bytes()).ok()?;
	if metadata.nlink() > 1 {
		return Some(
			"has another hard link, and replacing it would separate the two; use a symbolic link"
				.to_owned(),
		);
	}
	// SAFETY: all fields are integers, for which zero is a value.
	let mut found: libc::statx = unsafe { std::mem::zeroed() };
	// SAFETY: the name is NUL-terminated and `found` has room for the result.
	let done = unsafe {
		libc::statx(
			libc::AT_FDCWD,
			name.as_ptr(),
			libc::AT_SYMLINK_NOFOLLOW,
			0,
			&raw mut found,
		)
	};
	if done == 0 && found.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0 {
		return Some("is a mount point; change the file that is mounted there".to_owned());
	}
	if is_root() {
		return None;
	}
	// SAFETY: as above.
	let user = unsafe { libc::geteuid() };
	if metadata.uid() != user {
		return Some(format!(
			"belongs to user {}, and only that user or root can replace it and keep it so",
			metadata.uid()
		));
	}
	// SAFETY: the name is NUL-terminated.
	let writable =
		unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), libc::W_OK, libc::AT_EACCESS) };
	(writable != 0).then(|| format!("cannot be written: {}", io::Error::last_os_error()))
}

fn none(e: &io::Error) -> bool {
	matches!(e.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP))
}

fn sized(size: isize) -> io::Result<usize> {
	usize::try_from(size).map_err(|_| io::Error::last_os_error())
}

fn names(path: &Path) -> io::Result<Vec<CString>> {
	let path = CString::new(path.as_os_str().as_bytes())?;
	let mut names = vec![0_u8; 64 * 1024];
	// SAFETY: the path is NUL-terminated and the buffer has the given length.
	let size =
		sized(unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) });
	match size {
		Ok(size) => names.truncate(size),
		Err(e) if none(&e) => names.clear(),
		Err(e) => return Err(e),
	}
	Ok(names
		.split_inclusive(|byte| *byte == 0)
		.filter_map(|name| CStr::from_bytes_with_nul(name).ok())
		.map(CStr::to_owned)
		.collect())
}

pub(super) fn attribute(path: &Path, name: &CStr) -> io::Result<Option<Vec<u8>>> {
	let path = CString::new(path.as_os_str().as_bytes())?;
	let mut value = vec![0_u8; 64 * 1024];
	// SAFETY: both names are NUL-terminated, and the buffer has the given
	// length.
	let size = sized(unsafe {
		libc::lgetxattr(
			path.as_ptr(),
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
		Err(e) if none(&e) => Ok(None),
		Err(e) => Err(e),
	}
}

pub(super) fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
	// SAFETY: the descriptor is open, the name is NUL-terminated, and `value`
	// has the given length.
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
		Err(io::Error::last_os_error())
	}
}

fn clear(file: &File, name: &CStr) -> io::Result<()> {
	// SAFETY: the descriptor is open and the name is NUL-terminated.
	if unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) } == 0 {
		return Ok(());
	}
	let error = io::Error::last_os_error();
	if none(&error) { Ok(()) } else { Err(error) }
}

/// An access list with `entries` as tag, rights and id.
#[cfg(test)]
pub(super) fn list(entries: &[(u16, u8, u32)]) -> Vec<u8> {
	let mut list = 2_u32.to_le_bytes().to_vec();
	for (tag, rights, id) in entries {
		list.extend(tag.to_le_bytes());
		list.extend([*rights, 0]);
		list.extend(id.to_le_bytes());
	}
	list
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn another_group_lets_nobody_do_more() {
		let narrowed = |mode, entries: Option<&[(u16, u8, u32)]>| {
			let mut access = Access {
				group: 1,
				mode,
				list: entries.map(list),
				notes: Vec::new(),
			};
			access.narrow().unwrap();
			(access.mode, access.list)
		};
		for (mode, narrow) in [
			(0o664, 0o644),
			(0o640, 0o600),
			// Members of the old group are everyone now.
			(0o604, 0o600),
			(0o2775, 0o755),
		] {
			assert_eq!(narrowed(mode, None), (narrow, None), "{mode:o}");
		}
		let entries = |group, others| {
			[
				(1, 6, u32::MAX),
				(2, 6, 12),
				(4, group, u32::MAX),
				(8, 0, 34),
				(0x10, 6, u32::MAX),
				(0x20, others, u32::MAX),
			]
		};
		// The named user keeps the rights, and so does the mask.
		assert_eq!(
			narrowed(0o665, Some(&entries(6, 5))),
			(0o664, Some(list(&entries(0, 4))))
		);
	}
}
