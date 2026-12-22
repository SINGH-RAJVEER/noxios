//! Searching a database.

use std::path::Path;

use regex::bytes::Regex;
use serde::Serialize;

use crate::Error;
use crate::database::Reader;
use crate::files::FileNode;

#[derive(Debug, Clone, Default)]
pub struct Query {
	/// A literal part of the file path, or a regular expression with `regex`.
	pub pattern: String,
	pub regex: bool,
	/// The match must end the path and start after a `/`.
	pub whole_name: bool,
	/// The match must start at the root of the store path.
	pub at_root: bool,
	/// Any of `r` (file), `x` (executable), `d` (directory), `s` (symlink);
	/// all of them when empty.
	pub types: Vec<char>,
}

impl Query {
	fn expression(&self) -> Result<Regex, Error> {
		let body = if self.regex {
			self.pattern.clone()
		} else {
			regex::escape(&self.pattern)
		};
		let start = match (self.at_root, self.whole_name) {
			(true, _) => "^",
			(false, true) => "/",
			(false, false) => "",
		};
		// A whole name given with its leading slash needs no second one.
		let start = if start == "/" && self.pattern.starts_with('/') {
			""
		} else {
			start
		};
		let end = if self.whole_name { "$" } else { "" };
		Ok(Regex::new(&format!("{start}(?:{body}){end}"))?)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Match {
	/// The nixpkgs attribute, or the one whose closure holds the store path.
	pub attribute: String,
	pub output: String,
	/// False when `attribute` only depends on the store path.
	pub direct: bool,
	pub path: String,
	pub store_path: String,
	pub kind: char,
	pub size: u64,
}

/// Every file of the database at `database` that `query` matches, sorted.
pub fn search(database: &Path, query: &Query) -> Result<Vec<Match>, Error> {
	let expression = query.expression()?;
	let failed =
		|error: crate::database::Error| Error::Database(format!("{}: {error}", database.display()));
	let entries = Reader::open(database)
		.map_err(failed)?
		.query(&expression)
		.run()
		.map_err(failed)?;
	let mut matches = Vec::new();
	for entry in entries {
		let (store_path, file) = entry.map_err(failed)?;
		let (kind, size) = match file.node {
			FileNode::Regular { size, executable } => (if executable { 'x' } else { 'r' }, size),
			FileNode::Directory { size, .. } => ('d', size),
			FileNode::Symlink { .. } => ('s', 0),
		};
		if !query.types.is_empty() && !query.types.contains(&kind) {
			continue;
		}
		let origin = store_path.origin().into_owned();
		matches.push(Match {
			attribute: origin.attr,
			output: origin.output,
			direct: origin.toplevel,
			path: String::from_utf8_lossy(&file.path).into_owned(),
			store_path: store_path.as_str().into_owned(),
			kind,
			size,
		});
	}
	matches.sort();
	Ok(matches)
}
