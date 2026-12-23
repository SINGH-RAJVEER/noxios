//! Source positions with the part of the project they are in.

use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

use codemap::Span;
use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::SourceCode;
use crate::diagnostics;

/// Whose code a position is in.
///
/// The user's code is whatever is neither of the others, so a file is only
/// called a dependency or part of Nixpkgs on evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
	/// The user's own files and command line.
	User,
	/// Another source tree in the store, such as a flake input.
	Dependency,
	/// Packages and NixOS modules of a Nixpkgs tree.
	Nixpkgs,
	/// The library, the module system and the package builders of Nixpkgs,
	/// which run on behalf of other code.
	Framework,
}

/// A position in a source file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Location {
	pub file: String,
	pub line: usize,
	pub column: usize,
	pub origin: Origin,
	/// The expression at the position, on one line and shortened.
	pub expression: String,
	/// For a value followed into the expression at the position, the path of
	/// the attribute of it that the value is.
	#[serde(skip_serializing_if = "Option::is_none")]
	pub attribute: Option<String>,
	/// The source line, to show the expression in.
	#[serde(skip)]
	pub source_line: String,
	/// How many characters of the line the expression covers.
	#[serde(skip)]
	pub width: usize,
	#[serde(skip)]
	pub(super) span: SpanKey,
}

/// A span, comparable by position.
#[derive(Clone, Copy, Debug)]
pub(super) struct SpanKey(pub(super) Span);

impl PartialEq for SpanKey {
	fn eq(&self, other: &Self) -> bool {
		self.0 == other.0
	}
}

impl Eq for SpanKey {}

/// Directories of a Nixpkgs tree that act on behalf of other code.
const FRAMEWORK: &[&str] = &[
	"lib/",
	"nixos/lib/",
	"pkgs/build-support/",
	"pkgs/stdenv/",
	"pkgs/top-level/",
];

/// Files that identify a Nixpkgs `lib` directory together. A project's own
/// `lib` has no reason to hold all of them.
const LIBRARY: &[&str] = &["fixed-points.nix", "modules.nix", "trivial.nix"];

/// Resolves spans for one explanation.
pub(super) struct Files {
	pub(super) source: SourceCode,
	/// Every file the evaluation read, in order.
	pub(super) loaded: Vec<Arc<codemap::File>>,
	/// Whether each directory is the root of a Nixpkgs tree.
	nixpkgs: RefCell<FxHashMap<String, bool>>,
	store: String,
	/// The store path of the project itself, whose files are the user's.
	project: Option<String>,
}

impl Files {
	pub(super) fn new(source: SourceCode, loaded: Vec<Arc<codemap::File>>) -> Self {
		let store = format!("{}/", nix_compat::store_path::store_dir());
		let mut files = Self {
			source,
			loaded,
			nixpkgs: Default::default(),
			store,
			project: None,
		};
		files.project = files.project_root();
		files
	}

	/// A flake is evaluated from its copy in the store. The first store file
	/// an evaluation reads is that flake's own `flake.nix`, before those of
	/// its inputs.
	fn project_root(&self) -> Option<String> {
		let first = self
			.loaded
			.iter()
			.map(|file| file.name())
			.find(|name| name.starts_with(&self.store))?;
		let (root, rest) = first[self.store.len()..].split_once('/')?;
		(rest == "flake.nix" || rest.ends_with("/flake.nix"))
			.then(|| format!("{}{root}/", self.store))
	}

	fn is_nixpkgs(&self, root: &str) -> bool {
		if let Some(known) = self.nixpkgs.borrow().get(root) {
			return *known;
		}
		// A diverted store's files are not at the paths the evaluation names
		// them by, so the files it read count as well as those on disk.
		let known = LIBRARY.iter().all(|name| {
			let path = format!("{root}lib/{name}");
			self.loaded.iter().any(|file| file.name() == path) || Path::new(&path).exists()
		});
		self.nixpkgs.borrow_mut().insert(root.to_owned(), known);
		known
	}

	/// Whose code the file named `name` is.
	pub(super) fn origin(&self, name: &str) -> Origin {
		for marker in ["lib/", "nixos/", "pkgs/"] {
			for (at, _) in name.match_indices(marker) {
				if at > 0 && !name[..at].ends_with('/') {
					continue;
				}
				let (root, rest) = name.split_at(at);
				if !root.is_empty() && self.is_nixpkgs(root) {
					return if FRAMEWORK.iter().any(|part| rest.starts_with(part)) {
						Origin::Framework
					} else {
						Origin::Nixpkgs
					};
				}
			}
		}
		if name.starts_with(&self.store)
			&& self
				.project
				.as_ref()
				.is_none_or(|project| !name.starts_with(project))
		{
			return Origin::Dependency;
		}
		Origin::User
	}

	/// The position of `span`. `None` for code no file holds: the command's
	/// own driver and expressions built into the evaluator.
	pub(super) fn locate(&self, span: Span) -> Option<Location> {
		let position = diagnostics::position(&self.source, span)?;
		let span = self.source.original_span(span);
		let file = self.source.get_file(span);
		if file.name().starts_with("«nix-internal»/") {
			return None;
		}
		let text = self.source.source_slice(span).to_owned();
		let line = diagnostics::lines(file.source())
			.get(position.line.wrapping_sub(1))
			.map(|(_, line)| (*line).to_owned())
			.unwrap_or_default();
		let covered = text.lines().next().unwrap_or_default().chars().count();
		Some(Location {
			origin: self.origin(file.name()),
			file: position.origin,
			line: position.line,
			column: position.column,
			expression: shorten(&text),
			attribute: None,
			source_line: line,
			width: covered.max(1),
			span: SpanKey(span),
		})
	}
}

/// The longest expression shown in full.
const SHOWN: usize = 60;

/// `text` on one line, cut if it is long.
pub(super) fn shorten(text: &str) -> String {
	let mut line = String::new();
	for word in text.split_whitespace() {
		if !line.is_empty() {
			line.push(' ');
		}
		line.push_str(word);
		if line.chars().count() > SHOWN {
			let cut: String = line.chars().take(SHOWN - 1).collect();
			return format!("{}…", cut.trim_end());
		}
	}
	line
}

/// The last component of a file's path, for a message that names it.
pub(super) fn file_name(path: &str) -> &str {
	path.rsplit('/').next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn files(names: &[&str]) -> Files {
		let source = SourceCode::default();
		let loaded = names
			.iter()
			.map(|name| source.add_file((*name).into(), "null".into()))
			.collect();
		Files::new(source, loaded)
	}

	#[test]
	fn tells_the_library_from_a_project_with_its_own_lib() {
		let files = files(&[
			"/src/nixpkgs/lib/fixed-points.nix",
			"/src/nixpkgs/lib/modules.nix",
			"/src/nixpkgs/lib/trivial.nix",
			"/home/me/config/lib/modules.nix",
		]);
		let origin = |name| files.origin(name);
		assert_eq!(origin("/src/nixpkgs/lib/lists.nix"), Origin::Framework);
		assert_eq!(
			origin("/src/nixpkgs/nixos/modules/services/web.nix"),
			Origin::Nixpkgs
		);
		assert_eq!(
			origin("/src/nixpkgs/pkgs/stdenv/generic/default.nix"),
			Origin::Framework
		);
		assert_eq!(origin("/home/me/config/lib/modules.nix"), Origin::User);
		assert_eq!(origin("«string»"), Origin::User);
	}

	#[test]
	fn a_flake_in_the_store_is_the_users_and_its_inputs_are_not() {
		let store = nix_compat::store_path::store_dir();
		let flake = format!("{store}/aaaa-source/flake.nix");
		let input = format!("{store}/bbbb-source/flake.nix");
		let files = files(&[&flake, &input]);
		assert_eq!(
			files.origin(&format!("{store}/aaaa-source/modules/a.nix")),
			Origin::User
		);
		assert_eq!(files.origin(&input), Origin::Dependency);
	}
}
