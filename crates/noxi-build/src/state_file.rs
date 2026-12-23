//! The files noxi keeps in a store's state directory, `STATE_DIR/noxi`, for
//! its own extensions: JSON documents that are changed under a lock file and
//! replaced whole. Their modes do not depend on the caller's umask: everyone
//! may read the documents, only their owner may change or lock them.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use noxi_store::lock::{LockType, lock_file, open_lock_file};
use serde_json::Value;

/// How long a change waits for another process that holds a lock.
pub const LOCK_WAIT: Duration = Duration::from_secs(30);

/// The directory of noxi's own state in a store's state directory.
pub fn noxi_dir(state_dir: &Path) -> PathBuf {
	state_dir.join("noxi")
}

/// Create `dir`, writable by its owner only, whatever the umask is. Its
/// parents are created as usual.
pub fn create_dir(dir: &Path) -> io::Result<()> {
	if dir.is_dir() {
		return Ok(());
	}
	if let Some(parent) = dir.parent() {
		fs::create_dir_all(parent)?;
	}
	match fs::DirBuilder::new().mode(0o755).create(dir) {
		Ok(()) => fs::set_permissions(dir, fs::Permissions::from_mode(0o755)),
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
		Err(error) => Err(error),
	}
}

/// Read the JSON object at `path`: `None` if there is no such file, an
/// error if it cannot be read or is not an object.
pub fn read(path: &Path) -> Result<Option<Value>, String> {
	let bytes = match fs::read(path) {
		Ok(bytes) => bytes,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(error) => return Err(format!("cannot read '{}': {error}", path.display())),
	};
	match serde_json::from_slice::<Value>(&bytes) {
		Ok(value) if value.is_object() => Ok(Some(value)),
		Ok(_) => Err(format!("'{}' is damaged: not an object", path.display())),
		Err(error) => Err(format!("'{}' is damaged: {error}", path.display())),
	}
}

/// Take a lock, waiting at most `wait` for processes that hold it. `false`
/// if it was not free by then or the command was interrupted.
pub fn lock_within(file: &fs::File, kind: LockType, wait: Duration) -> io::Result<bool> {
	let deadline = Instant::now() + wait;
	loop {
		if lock_file(file, kind, false)? {
			return Ok(true);
		}
		if Instant::now() >= deadline || crate::interrupt::interrupted() {
			return Ok(false);
		}
		std::thread::sleep(Duration::from_millis(10));
	}
}

/// What [`update`] does with a file that is not a JSON object.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Damaged {
	/// Start afresh: the file holds only measurements.
	Replace,
	/// Fail, and leave the file as it is.
	Refuse,
}

/// Change the JSON object at `path` under its lock file and replace it
/// whole, so that other processes see one version or the other. `change`
/// gets `None` if there is no file yet.
pub fn update(
	path: &Path,
	damaged: Damaged,
	change: impl FnOnce(Option<Value>) -> Value,
) -> Result<(), String> {
	let failed = |error: io::Error| format!("cannot write '{}': {error}", path.display());
	create_dir(path.parent().unwrap_or(Path::new("."))).map_err(failed)?;
	let lock_path = path.with_extension("lock");
	let lock = open_lock_file(&lock_path, true)
		.map_err(failed)?
		.ok_or_else(|| format!("cannot open '{}'", lock_path.display()))?;
	if !lock_within(&lock, LockType::Write, LOCK_WAIT).map_err(failed)? {
		return Err(format!(
			"another process holds '{}'; nothing was changed",
			lock_path.display()
		));
	}
	let value = match read(path) {
		Ok(value) => value,
		// A file that cannot even be read is never replaced.
		Err(error) if damaged == Damaged::Refuse || fs::read(path).is_err() => return Err(error),
		Err(_) => None,
	};
	let value = change(value);
	let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
	let write = || -> io::Result<()> {
		let mut file = fs::OpenOptions::new()
			.write(true)
			.create(true)
			.truncate(true)
			.mode(0o644)
			.open(&temporary)?;
		file.set_permissions(fs::Permissions::from_mode(0o644))?;
		file.write_all(serde_json::to_string_pretty(&value)?.as_bytes())?;
		file.write_all(b"\n")?;
		// A state that must not be lost is on the disk before it replaces
		// the old one.
		if damaged == Damaged::Refuse {
			file.sync_data()?;
		}
		fs::rename(&temporary, path)
	};
	write().map_err(|error| {
		let _ = fs::remove_file(&temporary);
		failed(error)
	})
}

/// `text` without terminal escape sequences and control characters, and not
/// longer than 500 characters: messages of other programs that are stored
/// and shown later.
pub fn plain_text(text: &str) -> String {
	let mut out = String::new();
	let mut chars = text.chars().peekable();
	while let Some(c) = chars.next() {
		match c {
			'\x1b' => match chars.next() {
				// A control sequence ends with a letter or one of `@[\]^_`{|}~`.
				Some('[') => while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
				// Operating system commands and other strings end with BEL or
				// ESC `\`.
				Some(']' | 'P' | 'X' | '^' | '_') => {
					while let Some(c) = chars.next() {
						if c == '\x07' || c == '\x1b' && chars.next_if_eq(&'\\').is_some() {
							break;
						}
					}
				}
				_ => {}
			},
			c if c.is_whitespace() => {
				if !out.ends_with(' ') && !out.is_empty() {
					out.push(' ');
				}
			}
			c if c.is_control() => {}
			c => out.push(c),
		}
	}
	let out = out.trim_end();
	match out.char_indices().nth(500) {
		Some((end, _)) => format!("{}...", &out[..end]),
		None => out.to_owned(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn files_that_cannot_be_used_are_told_from_missing_ones() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("noxi/x.json");
		assert_eq!(read(&path), Ok(None));
		update(&path, Damaged::Refuse, |old| {
			assert_eq!(old, None);
			json!({ "a": 1 })
		})
		.unwrap();
		let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
		assert_eq!(mode(&path), 0o644);
		assert_eq!(mode(path.parent().unwrap()), 0o755);
		for text in ["", "{\"a\": ", "[1]"] {
			fs::write(&path, text).unwrap();
			assert!(read(&path).unwrap_err().contains("is damaged"));
			assert!(update(&path, Damaged::Refuse, |_| unreachable!()).is_err());
			assert_eq!(fs::read_to_string(&path).unwrap(), text);
		}
		update(&path, Damaged::Replace, |old| {
			assert_eq!(old, None);
			json!({ "b": 2 })
		})
		.unwrap();
		assert_eq!(read(&path), Ok(Some(json!({ "b": 2 }))));
	}

	#[test]
	fn messages_are_shown_without_escape_sequences() {
		assert_eq!(
			plain_text("\x1b]0;title\x07\x1b[31;1mno\troute\x1b[0m\r\nto host\x08\n"),
			"no route to host"
		);
		assert_eq!(plain_text(&"x".repeat(600)).len(), 503);
	}
}
