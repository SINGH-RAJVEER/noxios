//! Which package and output of a nixpkgs holds a file.
//!
//! The database format and its search come from
//! [nix-index](https://github.com/nix-community/nix-index) (BSD-3-Clause, see
//! `LICENSE.nix-index` and `PROVENANCE.md`), so a database made by either tool
//! can be read by the other. Building one and recording what it was made from
//! are noxi's.

// The copied modules keep upstream's API, some of which only its binaries use.
#[allow(dead_code)]
mod database;
#[allow(dead_code)]
mod files;
#[allow(dead_code)]
mod frcode;
#[allow(dead_code)]
mod package;

mod build;
mod query;

pub use build::{BuildReport, Package, build};
pub use query::{Match, Query, search};

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The database inside an index directory, under nix-index's own name.
pub const DATABASE: &str = "files";
const INFO: &str = "info.json";

#[derive(Debug, thiserror::Error)]
pub enum Error {
	#[error("{context}: {source}")]
	Io {
		context: String,
		source: std::io::Error,
	},
	#[error("invalid pattern: {0}")]
	Pattern(#[from] regex::Error),
	#[error("{0}")]
	Database(String),
	#[error("{0}")]
	Cache(String),
}

impl Error {
	fn io(context: impl Into<String>, source: std::io::Error) -> Self {
		Self::Io {
			context: context.into(),
			source,
		}
	}
}

/// What an index was made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
	/// The NAR hash of the nixpkgs source.
	pub source: String,
	/// How that source was named when the index was built.
	pub described: String,
	pub system: String,
	pub caches: Vec<String>,
	/// Store paths whose file listing is in the index.
	pub indexed: u64,
	/// Store paths no cache has a listing for. Their files are not searched.
	pub unlisted: u64,
}

impl IndexInfo {
	pub fn read(directory: &Path) -> Result<Option<Self>, Error> {
		let path = directory.join(INFO);
		let text = match std::fs::read_to_string(&path) {
			Ok(text) => text,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
			Err(error) => return Err(Error::io(format!("reading {}", path.display()), error)),
		};
		serde_json::from_str(&text)
			.map(Some)
			.map_err(|error| Error::Database(format!("{}: {error}", path.display())))
	}

	fn write(&self, directory: &Path) -> Result<(), Error> {
		let path = directory.join(INFO);
		let text = serde_json::to_string_pretty(self).expect("serializable");
		std::fs::write(&path, text + "\n")
			.map_err(|error| Error::io(format!("writing {}", path.display()), error))
	}
}

/// `$XDG_CACHE_HOME/noxi/locate`, or `~/.cache/noxi/locate`.
pub fn cache_root() -> Option<PathBuf> {
	let base = std::env::var_os("XDG_CACHE_HOME")
		.map(PathBuf::from)
		.filter(|path| path.is_absolute())
		.or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
	Some(base.join("noxi/locate"))
}

/// The directory of the index of one source and platform under `root`.
pub fn index_directory(root: &Path, source: &str, system: &str) -> PathBuf {
	let name: String = source
		.chars()
		.map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
		.collect();
	root.join(format!("{name}-{system}"))
}
