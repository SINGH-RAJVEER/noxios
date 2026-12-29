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

fn user() -> u32 {
	// SAFETY: `geteuid` has no preconditions.
	unsafe { libc::geteuid() }
}

/// The owner, group, mode, access list and user attributes of a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Access {
	/// Older journals do not say.
	#[serde(default)]
	pub owner: Option<u32>,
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
			owner: Some(metadata.uid()),
			group: metadata.gid(),
			mode: metadata.permissions().mode() & 0o7777,
			list,
			notes,
		}))
	}

	/// Give them to `file`, a new one. Only root can keep another user's file,
	/// and only root and members of the group can keep that. Anyone else becomes
	/// the owner, and without the group the rights of both groups shrink to what
	/// everyone had. The text returned says so.
	pub fn give(mut self, file: &File) -> io::Result<Option<String>> {
		let new = file.metadata()?;
		let refused = |given: io::Result<()>| match given {
			Err(e) if !is_root() && e.kind() == io::ErrorKind::PermissionDenied => Ok(true),
			given => given.map(|()| false),
		};
		let (user, now) = (new.uid(), new.gid());
		let left = self.owner.filter(|owner| *owner != user);
		let left = match left {
			Some(owner) => refused(fchown(file, Some(owner), None))?.then_some(owner),
			None => None,
		};
		let lost = now != self.group && refused(fchown(file, None, Some(self.group)))?;
		let old = self.mode;
		if left.is_some() {
			// It does not run as the new owner, who can read it already, and
			// can write it if everyone in a group could.
			self.mode = self.mode & !0o4000 | 0o400 | u32::from(self.mode & 0o022 != 0) << 7;
		}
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
		let mut notes = Vec::new();
		if let Some(owner) = left {
			notes.push(format!(
				"belongs to user {user} now, since only root can keep a file of another user; user {owner}, who had it before, can do with it what its group and everyone else can, and its mode is {:04o}",
				self.mode
			));
		}
		if lost {
			let mode = if self.mode == old {
				format!("its mode is still {old:04o}")
			} else {
				format!(
					"so that nobody can do more with it than before, its mode is {:04o}, and it was {old:04o}",
					self.mode
				)
			};
			notes.push(format!(
				"belongs to group {now} now, since only a member of group {} or root can keep that one; {mode}",
				self.group
			));
		}
		Ok((!notes.is_empty()).then(|| notes.join("; it ")))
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

/// What is known of a file or directory but not from its metadata.
fn attributes(name: &CStr) -> u64 {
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
	if done == 0 { found.stx_attributes } else { 0 }
}

/// Why this user may not do `what` with `name`, if so. That is also asked for
/// root, who cannot write to a read-only file system either.
fn denied(name: &CStr, what: libc::c_int) -> Option<io::Error> {
	// SAFETY: the name is NUL-terminated.
	let allowed = unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), what, libc::AT_EACCESS) };
	(allowed != 0).then(io::Error::last_os_error)
}

const FIXED: u64 = (libc::STATX_ATTR_IMMUTABLE | libc::STATX_ATTR_APPEND) as u64;

/// Why nothing can be put at `path`, or taken away there, or `None`. The next
/// directory above it that exists decides for one that does not, also when a
/// file is in its place that gives way to it.
fn closed(path: &Path) -> Option<String> {
	let dir = path.ancestors().skip(1).find(|dir| dir.is_dir())?;
	let name = CString::new(dir.as_os_str().as_bytes()).ok()?;
	if let Some(e) = denied(&name, libc::W_OK | libc::X_OK) {
		return Some(format!(
			"cannot be replaced, since nothing can be written in {}: {e}; get write permission on that directory first",
			dir.display()
		));
	}
	(attributes(&name) & FIXED != 0).then(|| {
		format!(
			"cannot be replaced, since {} is append-only; remove that attribute with chattr first",
			dir.display()
		)
	})
}

/// Why the file at `path` cannot be replaced or removed by another one, or
/// `None` when it can. What is lost with it is for [`changes`] to say.
pub(super) fn obstacle(path: &Path) -> Option<String> {
	let Ok(metadata) = path.symlink_metadata() else {
		return closed(path);
	};
	let name = CString::new(path.as_os_str().as_bytes()).ok()?;
	let attributes = attributes(&name);
	if attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 != 0 {
		return Some("is a mount point; change the file that is mounted there".to_owned());
	}
	if attributes & FIXED != 0 {
		return Some(
			"is immutable or append-only; remove that attribute with chattr first".to_owned(),
		);
	}
	if let Some(closed) = closed(path) {
		return Some(closed);
	}
	let dir = path.parent()?.metadata().ok()?;
	let user = user();
	(dir.mode() & 0o1000 != 0 && !is_root() && dir.uid() != user && metadata.uid() != user).then(
		|| {
			format!(
				"belongs to user {}, and in a directory with the sticky bit only that user or root can replace it; do this as one of them",
				metadata.uid()
			)
		},
	)
}

/// Why saving a candidate does not replace the file at `path`, although it
/// could: another name of it would keep the old text, or its owner did not
/// want it to be written.
pub(super) fn objection(path: &Path) -> Option<String> {
	let metadata = path.symlink_metadata().ok()?;
	if !metadata.is_file() {
		return None;
	}
	if metadata.nlink() > 1 {
		return Some(
			"has another hard link, and replacing it would separate the two; use a symbolic link"
				.to_owned(),
		);
	}
	let name = CString::new(path.as_os_str().as_bytes()).ok()?;
	let e = denied(&name, libc::W_OK)?;
	let owner = metadata.uid();
	Some(if owner == user() {
		format!("cannot be written: {e}; make it writable first")
	} else {
		format!(
			"belongs to user {owner} and cannot be written: {e}; do this as that user, or let a group that you are in write it"
		)
	})
}

/// Whether this user can give a file to `group`.
fn is_member(group: u32) -> bool {
	// SAFETY: `getegid` has no preconditions, and without a buffer `getgroups`
	// only counts.
	let (own, count) = unsafe { (libc::getegid(), libc::getgroups(0, std::ptr::null_mut())) };
	let mut groups = vec![0; usize::try_from(count).unwrap_or(0)];
	// SAFETY: the buffer has room for `count` groups.
	let count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
	groups.truncate(usize::try_from(count).unwrap_or(0));
	own == group || groups.contains(&group)
}

/// What replacing the file at `path` would change about it besides its text,
/// for saying so before it is done.
pub(super) fn changes(path: &Path) -> Vec<String> {
	let Some(metadata) = path.symlink_metadata().ok().filter(fs::Metadata::is_file) else {
		return Vec::new();
	};
	let mut notes = Vec::new();
	if metadata.nlink() > 1 {
		notes.push(
			"has another hard link, which would keep the earlier version and be separated from it"
				.to_owned(),
		);
	}
	if !is_root() {
		if metadata.uid() != user() {
			notes.push(format!(
				"belongs to user {}, and would belong to user {}",
				metadata.uid(),
				user()
			));
		}
		if !is_member(metadata.gid()) {
			notes.push(format!(
				"belongs to group {}, and would belong to another one, with fewer rights for both",
				metadata.gid()
			));
		}
	}
	notes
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
				owner: None,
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
