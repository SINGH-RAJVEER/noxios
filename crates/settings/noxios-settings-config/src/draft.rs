//! The staged copy of a configuration that edits go to.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A copy of the configuration made by `noxi system candidate new`. While
/// [`Config::draft`](crate::Config::draft) holds one, every path the
/// configuration gives leads into the copy, so what edits the configuration
/// edits the copy. The original changes only when the copy is published.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
	/// The candidate's id.
	pub id: String,
	/// The configuration directory that was selected.
	pub live: PathBuf,
	/// Where that really is, when it is a link or the files in it are links.
	/// What is built and activated is named by this, since a flake reference
	/// cannot be a link.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub real: Option<PathBuf>,
	/// The same directory in the copy.
	pub staged: PathBuf,
}

impl Draft {
	/// `path` in the copy. `None` when the copy does not contain it.
	#[must_use]
	pub fn staged_path(&self, path: &Path) -> Option<PathBuf> {
		let relative = path
			.strip_prefix(&self.live)
			.map(Path::to_path_buf)
			.or_else(|_| {
				let live = self.live.canonicalize().map_err(drop)?;
				path.strip_prefix(live).map(Path::to_path_buf).map_err(drop)
			})
			.or_else(|()| {
				let real = self.real.as_deref().ok_or(())?;
				path.strip_prefix(real).map(Path::to_path_buf).map_err(drop)
			})
			.ok()?;
		Some(self.staged.join(relative))
	}

	/// The original of a path in the copy. Other paths stay as they are.
	#[must_use]
	pub fn live_path(&self, path: &Path) -> PathBuf {
		path.strip_prefix(&self.staged)
			.map_or_else(|_| path.to_path_buf(), |relative| self.live.join(relative))
	}

	/// The configuration's directory for a message: the name the user knows,
	/// and what it really is when that is something else.
	#[must_use]
	pub fn place(&self) -> String {
		let live = self.live.display();
		match &self.real {
			Some(real) => format!("{live} ({})", real.display()),
			None => live.to_string(),
		}
	}

	/// `text` with the copy's paths replaced by what they really are in the
	/// original, for commands.
	#[must_use]
	pub fn real_text(&self, text: &str) -> String {
		self.replaced(text, self.real.as_ref().unwrap_or(&self.live))
	}

	/// `text` with the copy's paths replaced by the originals', for display.
	#[must_use]
	pub fn live_text(&self, text: &str) -> String {
		self.replaced(text, &self.live)
	}

	fn replaced(&self, text: &str, by: &Path) -> String {
		let by = by.to_string_lossy();
		// Commands name it without a slash at the end.
		let staged: PathBuf = self.staged.components().collect();
		// The state directory can be behind a link as well.
		match staged.canonicalize() {
			Ok(real) if real != staged => text.replace(real.to_string_lossy().as_ref(), &by),
			_ => text.to_owned(),
		}
		.replace(staged.to_string_lossy().as_ref(), &by)
	}
}
