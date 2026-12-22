//! The files an analysis reads: the file asked about and the files it
//! imports, each parsed once with the evaluator's own parser.
//!
//! Imported files are read from disk once per process and kept for its
//! lifetime, so their trees can be shared by every request of a language
//! server. The file asked about may be an unsaved editor buffer, which lives
//! only as long as the request.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use noxi_eval::syntax::{self, Tree};

pub type FileId = u32;

/// Byte offsets of line starts, for converting between offsets, 1-based
/// line and column numbers and the UTF-16 positions of the language server
/// protocol.
#[derive(Debug)]
pub struct LineIndex {
	starts: Vec<usize>,
	len: usize,
}

impl LineIndex {
	pub fn new(src: &str) -> Self {
		let mut starts = vec![0];
		starts.extend(src.match_indices('\n').map(|(i, _)| i + 1));
		Self {
			starts,
			len: src.len(),
		}
	}

	/// The 0-based line and the byte column of `offset`.
	pub fn line_byte(&self, offset: usize) -> (usize, usize) {
		let offset = offset.min(self.len);
		let line = self.starts.partition_point(|&s| s <= offset) - 1;
		(line, offset - self.starts[line])
	}

	fn line_text<'s>(&self, src: &'s str, line: usize) -> &'s str {
		let start = self.starts[line];
		let end = self.starts.get(line + 1).map_or(self.len, |&e| e);
		&src[start..end]
	}

	/// 1-based line and 1-based character column, as compilers print them.
	pub fn line_col(&self, src: &str, offset: usize) -> (usize, usize) {
		let (line, byte) = self.line_byte(offset);
		let text = self.line_text(src, line);
		let column = text[..byte.min(text.len())].chars().count();
		(line + 1, column + 1)
	}

	/// The offset of a 1-based line and character column, if it is in the
	/// file. A column past the end of the line is the end of the line.
	pub fn offset_of_line_col(&self, src: &str, line: usize, column: usize) -> Option<usize> {
		let line = line.checked_sub(1)?;
		if line >= self.starts.len() {
			return None;
		}
		let text = self.line_text(src, line);
		let byte = text
			.char_indices()
			.nth(column.saturating_sub(1))
			.map_or(text.trim_end_matches('\n').len(), |(i, _)| i);
		Some(self.starts[line] + byte)
	}

	/// The protocol position (0-based line, UTF-16 column) of `offset`.
	pub fn lsp_position(&self, src: &str, offset: usize) -> (u32, u32) {
		let (line, byte) = self.line_byte(offset);
		let text = self.line_text(src, line);
		let column: usize = text[..byte.min(text.len())]
			.chars()
			.map(char::len_utf16)
			.sum();
		(line as u32, column as u32)
	}

	/// The offset of a protocol position; a column past the end of its line
	/// is the end of the line.
	pub fn lsp_offset(&self, src: &str, line: u32, column: u32) -> usize {
		let line = line as usize;
		if line >= self.starts.len() {
			return self.len;
		}
		let text = self.line_text(src, line);
		let mut units = 0;
		for (i, c) in text.char_indices() {
			if units >= column as usize || c == '\n' {
				return self.starts[line] + i;
			}
			units += c.len_utf16();
		}
		self.starts[line] + text.len()
	}
}

/// One file of an analysis.
#[derive(Clone)]
pub struct File<'a> {
	pub path: Option<PathBuf>,
	pub src: &'a str,
	/// `None` when the file has syntax errors.
	pub tree: Option<&'a Tree<'a>>,
	pub lines: Rc<LineIndex>,
}

impl File<'_> {
	pub fn line_col(&self, offset: usize) -> (usize, usize) {
		self.lines.line_col(self.src, offset)
	}

	pub fn display(&self) -> String {
		self.path
			.as_ref()
			.map_or_else(|| "«string»".to_owned(), |p| p.display().to_string())
	}

	/// The directory relative paths in the file are resolved against.
	pub fn dir(&self) -> Option<&Path> {
		self.path.as_deref().and_then(Path::parent)
	}
}

struct Cached {
	src: &'static str,
	tree: Option<&'static Tree<'static>>,
	lines: Rc<LineIndex>,
	modified: Option<std::time::SystemTime>,
}

thread_local! {
	/// Files read from disk, parsed once for the life of the process.
	static DISK: RefCell<HashMap<PathBuf, Cached>> = RefCell::default();
}

/// Parse `src`, which must live for the rest of the process.
pub fn parse_static(src: &'static str) -> Option<&'static Tree<'static>> {
	syntax::parse(src).map(|tree| &*Box::leak(Box::new(tree)))
}

/// Whether the source has syntax errors, without the evaluator's check that
/// both parsers agree, which panics on a disagreement.
pub fn parses(src: &str) -> bool {
	rnix::Root::parse(src).errors().is_empty()
}

/// Parse `src` with the compact parser if rnix accepts it.
pub fn parse(src: &str) -> Option<Tree<'_>> {
	if !parses(src) {
		return None;
	}
	std::panic::catch_unwind(|| syntax::parse(src))
		.ok()
		.flatten()
}

fn read_cached(path: &Path) -> Option<File<'static>> {
	let modified = std::fs::metadata(path).ok()?.modified().ok();
	let found = DISK.with(|disk| {
		let disk = disk.borrow();
		let cached = disk.get(path)?;
		(cached.modified == modified).then(|| File {
			path: Some(path.to_owned()),
			src: cached.src,
			tree: cached.tree,
			lines: cached.lines.clone(),
		})
	});
	if found.is_some() {
		return found;
	}
	let text = std::fs::read_to_string(path).ok()?;
	let src: &'static str = Box::leak(text.into_boxed_str());
	let tree = if parses(src) {
		std::panic::catch_unwind(|| parse_static(src))
			.ok()
			.flatten()
	} else {
		None
	};
	let lines = Rc::new(LineIndex::new(src));
	DISK.with(|disk| {
		disk.borrow_mut().insert(
			path.to_owned(),
			Cached {
				src,
				tree,
				lines: lines.clone(),
				modified,
			},
		)
	});
	Some(File {
		path: Some(path.to_owned()),
		src,
		tree,
		lines,
	})
}

/// The file `import` reads for `path`: `default.nix` of a directory.
pub fn import_target(path: &Path) -> PathBuf {
	if path.is_dir() {
		path.join("default.nix")
	} else {
		path.to_owned()
	}
}

/// The files of one analysis.
pub struct Db<'a> {
	files: RefCell<Vec<File<'a>>>,
	by_path: RefCell<HashMap<PathBuf, FileId>>,
	by_tree: RefCell<HashMap<usize, FileId>>,
}

impl Default for Db<'_> {
	fn default() -> Self {
		Self::new()
	}
}

impl<'a> Db<'a> {
	pub fn new() -> Self {
		Self {
			files: RefCell::default(),
			by_path: RefCell::default(),
			by_tree: RefCell::default(),
		}
	}

	fn push(&self, file: File<'a>) -> FileId {
		let mut files = self.files.borrow_mut();
		let id = files.len() as FileId;
		if let Some(path) = &file.path {
			self.by_path.borrow_mut().insert(path.clone(), id);
		}
		if let Some(tree) = file.tree {
			self.by_tree
				.borrow_mut()
				.insert(tree as *const Tree as usize, id);
		}
		files.push(file);
		id
	}

	/// Add the file asked about, which may differ from the file on disk.
	pub fn add(&self, path: Option<PathBuf>, src: &'a str, tree: Option<&'a Tree<'a>>) -> FileId {
		self.push(File {
			path,
			src,
			tree,
			lines: Rc::new(LineIndex::new(src)),
		})
	}

	/// Read and parse a file from disk, once per analysis.
	pub fn load(&self, path: &Path) -> Option<FileId> {
		let path = import_target(path);
		if let Some(&id) = self.by_path.borrow().get(&path) {
			return Some(id);
		}
		let file = read_cached(&path)?;
		Some(self.push(file))
	}

	pub fn file(&self, id: FileId) -> File<'a> {
		self.files.borrow()[id as usize].clone()
	}

	pub fn file_of(&self, tree: &Tree<'_>) -> Option<FileId> {
		self.by_tree
			.borrow()
			.get(&(tree as *const Tree as usize))
			.copied()
	}
}
