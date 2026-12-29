//! Writes to several files that happen completely or not at all.
//!
//! Each file is copied beside itself before the first write, so going back
//! needs no disk space.

use std::path::PathBuf;

use anyhow::Result;
use noxios_settings_config::files::{self, Backup};

/// The files one change touched, with what they held before it.
#[derive(Default)]
pub(crate) struct FileEdits {
	files: Vec<Touched>,
}

struct Touched {
	path: PathBuf,
	before: Option<Vec<u8>>,
	backup: Backup,
	moment: u64,
}

impl FileEdits {
	/// Runs `write`, which may change `paths` and no other file.
	pub(crate) fn step<T>(
		&mut self,
		paths: &[PathBuf],
		write: impl FnOnce() -> Result<T>,
	) -> Result<T> {
		for path in paths {
			let now = files::read(path)?;
			match self.files.iter().find(|file| &file.path == path) {
				Some(file) => anyhow::ensure!(
					files::written_since(path, file.moment).unwrap_or_else(|| file.before.clone())
						== now,
					"{} changed while this change was applied; run it again",
					path.display()
				),
				None => self.files.push(Touched {
					path: path.clone(),
					before: now,
					moment: files::moment(),
					backup: Backup::take_if_writable(path)?,
				}),
			}
		}
		write()
	}

	/// Puts every file back, and returns `error` with what became of them. A
	/// file somebody else changed since keeps that edit.
	pub(crate) fn undo(self, error: anyhow::Error) -> anyhow::Error {
		let mut problems = Vec::new();
		for file in self.files.into_iter().rev() {
			if let Err(error) = file.backup.restore() {
				problems.push(format!("{error:#}"));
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
				files::write(&ours, Some(b"old"), "written")?;
				files::write(&theirs, Some(b"old pins"), "written")?;
				files::write(&new, None, "written")
			})
			.unwrap();
		std::fs::write(&theirs, "edited").unwrap();
		let error = edits
			.step(std::slice::from_ref(&theirs), || Ok(()))
			.unwrap_err();
		let said = format!("{:#}", edits.undo(error));
		let kept = dir.path().join("theirs.noxios-settings-before");
		assert!(said.contains(&kept.display().to_string()), "{said}");
		assert_eq!(std::fs::read_to_string(kept).unwrap(), "old pins");
		assert!(said.contains("run it again"), "{said}");
		assert_eq!(std::fs::read_to_string(&ours).unwrap(), "old");
		assert_eq!(std::fs::read_to_string(&theirs).unwrap(), "edited");
		assert!(!new.exists());
	}
}
