//! Writes to several files that happen completely or not at all.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The files one change touched, with what they held before it.
#[derive(Default)]
pub(crate) struct FileEdits {
	files: Vec<Touched>,
}

struct Touched {
	path: PathBuf,
	before: Option<Vec<u8>>,
	/// What this change left in the file. Anything else is someone's edit.
	written: Option<Vec<u8>>,
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
	match std::fs::read(path) {
		Ok(bytes) => Ok(Some(bytes)),
		Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
	}
}

impl FileEdits {
	/// Runs `write`, which may change `paths` and no other file.
	pub(crate) fn step<T>(
		&mut self,
		paths: &[PathBuf],
		write: impl FnOnce() -> Result<T>,
	) -> Result<T> {
		for path in paths {
			let now = read(path)?;
			match self.files.iter().find(|file| &file.path == path) {
				Some(file) => anyhow::ensure!(
					file.written == now,
					"{} changed while this change was applied; run it again",
					path.display()
				),
				None => self.files.push(Touched {
					path: path.clone(),
					before: now.clone(),
					written: now,
				}),
			}
		}
		let result = write();
		for file in &mut self.files {
			if paths.contains(&file.path)
				&& let Ok(now) = read(&file.path)
			{
				file.written = now;
			}
		}
		result
	}

	/// Puts every file back, and returns `error` with what became of them. A
	/// file somebody else changed since keeps that edit.
	pub(crate) fn undo(self, error: anyhow::Error) -> anyhow::Error {
		let mut problems = Vec::new();
		for file in self.files.iter().rev() {
			let now = read(&file.path);
			if matches!(&now, Ok(now) if *now == file.before) {
				continue;
			}
			let held = || {
				file.before
					.as_deref()
					.map(|bytes| {
						format!(
							"; before this change it held:\n{}",
							String::from_utf8_lossy(bytes)
						)
					})
					.unwrap_or_default()
			};
			if !matches!(&now, Ok(now) if *now == file.written) {
				problems.push(format!(
					"{} was changed by something else meanwhile and stays as it is now{}",
					file.path.display(),
					held()
				));
				continue;
			}
			let restored = match &file.before {
				Some(bytes) => std::fs::write(&file.path, bytes),
				None => std::fs::remove_file(&file.path),
			};
			if let Err(error) = restored {
				problems.push(format!(
					"{} could not be put back ({error}){}",
					file.path.display(),
					held()
				));
			}
		}
		if problems.is_empty() {
			error.context("nothing was changed")
		} else {
			error.context(problems.join("\n"))
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn undoing_keeps_an_edit_made_meanwhile_and_says_what_was_there() {
		let dir = tempfile::tempdir().unwrap();
		let [ours, theirs, new] = ["ours", "theirs", "new"].map(|name| dir.path().join(name));
		std::fs::write(&ours, "old").unwrap();
		std::fs::write(&theirs, "old pins").unwrap();
		let mut edits = FileEdits::default();
		edits
			.step(&[ours.clone(), theirs.clone(), new.clone()], || {
				for path in [&ours, &theirs, &new] {
					std::fs::write(path, "written")?;
				}
				Ok(())
			})
			.unwrap();
		std::fs::write(&theirs, "edited").unwrap();
		let error = edits
			.step(std::slice::from_ref(&theirs), || Ok(()))
			.unwrap_err();
		let said = format!("{:#}", edits.undo(error));
		assert!(said.contains("old pins"), "{said}");
		assert!(said.contains("run it again"), "{said}");
		assert_eq!(std::fs::read_to_string(&ours).unwrap(), "old");
		assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "edited");
		assert!(!new.exists());
	}
}
