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
			.ok()?;
		Some(self.staged.join(relative))
	}

	/// The original of a path in the copy. Other paths stay as they are.
	#[must_use]
	pub fn live_path(&self, path: &Path) -> PathBuf {
		path.strip_prefix(&self.staged)
			.map_or_else(|_| path.to_path_buf(), |relative| self.live.join(relative))
	}

	/// `text` with the copy's paths replaced by the originals', for display.
	#[must_use]
	pub fn live_text(&self, text: &str) -> String {
		text.replace(
			self.staged.to_string_lossy().as_ref(),
			self.live.to_string_lossy().as_ref(),
		)
	}
}
