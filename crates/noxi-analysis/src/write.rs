//! Replacing a file by a rewritten version, all of it or nothing.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read as _, Result, Write as _};
use std::path::{Path, PathBuf};

/// A file next to the target that is removed unless it is renamed to it.
struct Temporary {
	path: PathBuf,
	kept: bool,
}

impl Drop for Temporary {
	fn drop(&mut self) {
		if !self.kept {
			let _ = std::fs::remove_file(&self.path);
		}
	}
}

/// Holds back the signals that a thread gets, so that Ctrl-C or `kill` stops
/// the program before or after a replacement and leaves no temporary file.
/// `SIGKILL` cannot be held back.
///
/// The system gives a signal to any thread that takes it, so every other
/// thread has to hold them too: see [`Held::released`].
pub struct Held {
	#[cfg(unix)]
	before: libc::sigset_t,
}

impl Held {
	pub fn new() -> Self {
		#[cfg(unix)]
		{
			// SAFETY: both sets are written before they are read, and the
			// mask of the thread is put back by `restore`.
			unsafe {
				let mut all = std::mem::zeroed();
				let mut before = std::mem::zeroed();
				libc::sigfillset(&raw mut all);
				libc::pthread_sigmask(libc::SIG_SETMASK, &raw const all, &raw mut before);
				Self { before }
			}
		}
		#[cfg(not(unix))]
		Self {}
	}

	fn restore(&self) {
		// SAFETY: `before` is the mask that `new` read.
		#[cfg(unix)]
		unsafe {
			libc::pthread_sigmask(
				libc::SIG_SETMASK,
				&raw const self.before,
				std::ptr::null_mut(),
			);
		}
	}

	/// Take signals in a thread that a thread holding them has started.
	pub fn released(&self) {
		self.restore();
	}
}

impl Default for Held {
	fn default() -> Self {
		Self::new()
	}
}

impl Drop for Held {
	fn drop(&mut self) {
		self.restore();
	}
}

fn create_beside(target: &Path) -> Result<(File, Temporary)> {
	let directory = target.parent().unwrap_or(Path::new("/"));
	let name = target.file_name().unwrap_or_default().to_string_lossy();
	for attempt in 0..100 {
		let path = directory.join(format!(".{name}.noxi-{}-{attempt}", std::process::id()));
		let mut options = OpenOptions::new();
		options.write(true).create_new(true);
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt as _;
			options.mode(0o600);
		}
		match options.open(&path) {
			Ok(file) => return Ok((file, Temporary { path, kept: false })),
			Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
			Err(error) => return Err(error),
		}
	}
	Err(Error::new(
		ErrorKind::AlreadyExists,
		"no free name for a temporary file",
	))
}

/// Replace the contents of `path`, which must still be `original`, by
/// `text`. Symbolic links stay and their target is replaced; the new file has
/// the owner and mode of the old one. If anything fails, the old file is
/// still there, unchanged.
pub fn replace(path: &Path, original: &str, text: &str) -> Result<()> {
	let target = path.canonicalize()?;
	// Dropped after the temporary file is removed or renamed.
	let _held = Held::new();
	// Renaming needs no permission to write the file itself. One that is
	// read-only stays as it is.
	let mut old = OpenOptions::new().read(true).write(true).open(&target)?;
	let metadata = old.metadata()?;
	let (mut file, mut temporary) = create_beside(&target)?;
	file.write_all(text.as_bytes())?;
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt as _;
		let new = file.metadata()?;
		if (new.uid(), new.gid()) != (metadata.uid(), metadata.gid()) {
			std::os::unix::fs::fchown(&file, Some(metadata.uid()), Some(metadata.gid()))
				.map_err(|error| Error::new(error.kind(), "cannot keep the owner of the file"))?;
		}
	}
	file.set_permissions(metadata.permissions())?;
	file.sync_all()?;
	let mut now = Vec::new();
	old.read_to_end(&mut now)?;
	// An editor may have written the file, or put another one in its place.
	if now != original.as_bytes() || !is_same(&target, &metadata)? {
		return Err(Error::other("it changed since it was read"));
	}
	std::fs::rename(&temporary.path, &target)?;
	temporary.kept = true;
	if let Some(directory) = target.parent() {
		// The new contents are in place; this only makes them last.
		let _ = File::open(directory).and_then(|directory| directory.sync_all());
	}
	Ok(())
}

#[cfg(unix)]
fn is_same(path: &Path, metadata: &std::fs::Metadata) -> Result<bool> {
	use std::os::unix::fs::MetadataExt as _;
	let now = std::fs::metadata(path)?;
	Ok((now.dev(), now.ino()) == (metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn is_same(path: &Path, metadata: &std::fs::Metadata) -> Result<bool> {
	Ok(std::fs::metadata(path)?.modified().ok() == metadata.modified().ok())
}
