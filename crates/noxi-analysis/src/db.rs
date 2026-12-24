//! The files an analysis reads: the file asked about and the files it
//! imports, each parsed once with the evaluator's own parser.
//!
//! Imported files are parsed once and shared by every request of a language
//! server until they change on disk; the old version is freed when the last
//! analysis that uses it ends. A file open in the editor is read from its
//! buffer instead, by every document that imports it.

use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::{Duration, SystemTime};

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
	/// The path to show, as it was given or found.
	pub path: Option<PathBuf>,
	/// The directory relative paths in the file are resolved against: the one
	/// of the file a symbolic link leads to.
	pub base: Option<PathBuf>,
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
}

/// The arguments that the function a file starts with takes.
#[derive(Debug, PartialEq, Eq)]
pub struct Header {
	names: Vec<String>,
	/// It has `...`.
	open: bool,
}

impl Header {
	/// Whether the function takes an argument with this name.
	pub fn accepts(&self, name: &str) -> bool {
		self.open || self.names.iter().any(|accepted| accepted == name)
	}

	/// Read the arguments without parsing the file: `None` if it does not
	/// start with a set pattern, or with one that needs a parser.
	fn read(src: &str) -> Option<Self> {
		fn skip(mut rest: &str) -> Option<&str> {
			loop {
				rest = rest.trim_start_matches([' ', '\t', '\r', '\n']);
				rest = if rest.starts_with('#') {
					&rest[rest.find('\n')?..]
				} else if let Some(comment) = rest.strip_prefix("/*") {
					&comment[comment.find("*/")? + 2..]
				} else {
					return Some(rest);
				};
			}
		}
		fn name(rest: &str) -> Option<(&str, &str)> {
			let end =
				rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '\'' | '-')))?;
			(end > 0).then(|| rest.split_at(end))
		}
		/// What follows a default: a comma or brace outside all brackets ends
		/// it.
		fn default(rest: &str) -> Option<&str> {
			let mut depth = 0;
			let mut at = 0;
			loop {
				let after = &rest[at..];
				match after.chars().next()? {
					',' | '}' if depth == 0 => return Some(after),
					'(' | '[' | '{' => depth += 1,
					')' | ']' | '}' => depth -= 1,
					'"' => {
						let end = after[1..].find('"')?;
						if after[1..=end].contains(['\\', '$']) {
							return None;
						}
						at += end + 1;
					}
					'#' => at += after.find('\n')?,
					'/' if after.starts_with("/*") => at += after.find("*/")? + 1,
					// A comma can be part of a URI.
					':' if after.starts_with("://") => return None,
					'\'' if after.starts_with("''") => return None,
					_ => {}
				}
				at += rest[at..].chars().next()?.len_utf8();
			}
		}
		let mut header = Self {
			names: Vec::new(),
			open: false,
		};
		let mut rest = skip(src)?;
		let mut bound = false;
		if let Some((_, after)) = name(rest) {
			bound = true;
			rest = skip(skip(after)?.strip_prefix('@')?)?;
		}
		rest = skip(rest.strip_prefix('{')?)?;
		while !rest.starts_with('}') {
			if let Some(after) = rest.strip_prefix("...") {
				header.open = true;
				rest = skip(after)?;
				break;
			}
			let (accepted, after) = name(rest)?;
			header.names.push(accepted.to_owned());
			rest = skip(after)?;
			if rest.starts_with('?') {
				rest = default(rest)?;
			}
			match rest.strip_prefix(',') {
				Some(after) => rest = skip(after)?,
				None => break,
			}
		}
		rest = skip(rest.strip_prefix('}')?)?;
		if let (false, Some(after)) = (bound, rest.strip_prefix('@')) {
			rest = skip(name(skip(after)?)?.1)?;
		}
		rest.starts_with(':').then_some(header)
	}
}

/// A file's text and the tree that borrows it, parsed when first needed.
pub struct Source {
	/// Borrows `text`, so it is dropped before the text is freed.
	tree: OnceCell<Option<Tree<'static>>>,
	header: OnceCell<Option<Header>>,
	/// Allocated by `Box::into_raw`, freed when the source is dropped.
	text: NonNull<str>,
	lines: Rc<LineIndex>,
}

impl Source {
	fn new(text: String) -> Self {
		Self {
			tree: OnceCell::new(),
			header: OnceCell::new(),
			lines: Rc::new(LineIndex::new(&text)),
			text: NonNull::from(Box::leak(text.into_boxed_str())),
		}
	}

	fn text(&self) -> &str {
		// SAFETY: the text is freed only when `self` is dropped.
		unsafe { self.text.as_ref() }
	}

	fn tree(&self) -> Option<&Tree<'_>> {
		// SAFETY: `text` is never written to and is freed only by `drop`,
		// after the tree that borrows it. The `'static` lifetime does not
		// leave this type: `tree` and `text` hand out references that live no
		// longer than the source.
		let src: &'static str = unsafe { self.text.as_ref() };
		self.tree.get_or_init(|| parse(src)).as_ref()
	}

	fn header(&self) -> Option<&Header> {
		self.header
			.get_or_init(|| Header::read(self.text()))
			.as_ref()
	}
}

impl Drop for Source {
	fn drop(&mut self) {
		self.tree.take();
		// SAFETY: `text` came from `Box::leak` and nothing borrows it any more:
		// the tree is gone and references from `text()` borrow `self`.
		drop(unsafe { Box::from_raw(self.text.as_ptr()) });
	}
}

/// What tells a changed file from the one that was read: its size, its time
/// of modification and, where the system has them, its device, inode and time
/// of change.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
	size: u64,
	modified: Option<SystemTime>,
	#[cfg(unix)]
	identity: (u64, u64, i64, i64),
}

impl Stamp {
	fn of(metadata: &std::fs::Metadata) -> Self {
		#[cfg(unix)]
		use std::os::unix::fs::MetadataExt as _;
		Self {
			size: metadata.len(),
			modified: metadata.modified().ok(),
			#[cfg(unix)]
			identity: (
				metadata.dev(),
				metadata.ino(),
				metadata.ctime(),
				metadata.ctime_nsec(),
			),
		}
	}

	/// Whether a file with this stamp read at `now` could change again
	/// without getting another stamp, because its times are too recent for
	/// the resolution of the file system's clock.
	fn is_racy(&self, now: SystemTime) -> bool {
		let settled = now - Duration::from_millis(100);
		#[cfg(unix)]
		let changed = SystemTime::UNIX_EPOCH
			+ Duration::new(self.identity.2.max(0) as u64, self.identity.3 as u32);
		#[cfg(not(unix))]
		let changed = self.modified.unwrap_or(now);
		changed > settled
	}
}

/// A file read from disk by an earlier analysis.
struct Cached {
	stamp: Stamp,
	racy: bool,
	source: Rc<Source>,
}

thread_local! {
	/// Files read from disk by earlier analyses. An entry is replaced when
	/// its file changed and dropped when the file is gone; an analysis that
	/// still uses the old text keeps it alive through its [`Store`].
	static DISK: RefCell<HashMap<PathBuf, Cached>> = RefCell::default();
}

/// A document open in the editor, parsed when first needed.
pub struct OpenFile {
	pub text: String,
	source: OnceCell<Rc<Source>>,
}

impl OpenFile {
	pub fn new(text: String) -> Self {
		Self {
			text,
			source: OnceCell::new(),
		}
	}

	/// Whether the text has no syntax errors.
	pub fn parses(&self) -> bool {
		self.source().tree().is_some()
	}

	fn source(&self) -> Rc<Source> {
		self.source
			.get_or_init(|| Rc::new(Source::new(self.text.clone())))
			.clone()
	}
}

/// Documents open in the editor, by [`identity`].
pub type OpenFiles = HashMap<PathBuf, Rc<OpenFile>>;

/// The one path of a file, whatever links lead to it.
pub fn identity(path: &Path) -> PathBuf {
	path.canonicalize().unwrap_or_else(|_| {
		// A file that is not there yet, or not any more.
		let path = normalize(&absolute(path));
		match (path.parent().map(Path::canonicalize), path.file_name()) {
			(Some(Ok(parent)), Some(name)) => parent.join(name),
			_ => path,
		}
	})
}

/// The files read from disk that one analysis refers to, kept until it ends.
#[derive(Default)]
pub struct Store {
	sources: RefCell<Vec<Rc<Source>>>,
	open: Rc<OpenFiles>,
}

impl Store {
	/// A store that reads the `open` documents instead of their files.
	pub fn with_open(open: Rc<OpenFiles>) -> Self {
		Self {
			sources: RefCell::default(),
			open,
		}
	}

	/// Keep `source` as long as the store.
	fn keep(&self, source: Rc<Source>) -> &Source {
		let pointer = Rc::as_ptr(&source);
		self.sources.borrow_mut().push(source);
		// SAFETY: the store holds a reference to the source and never gives it
		// up, so the source outlives the borrow of `self`. An `Rc`'s value
		// does not move when the vector grows, and nothing mutates it.
		unsafe { &*pointer }
	}
}

/// Whether the source has no syntax errors.
pub fn parses(src: &str) -> bool {
	parse(src).is_some()
}

/// Parse `src` with the evaluator's parser; `None` if it has syntax errors.
pub fn parse(src: &str) -> Option<Tree<'_>> {
	// In debug builds that parser asserts that it agrees with rnix. Asking
	// rnix first keeps a source with errors from reaching the assertion. It
	// is left out of optimized builds, where it would only repeat the work,
	// in time that grows with the square of the nesting depth.
	#[cfg(debug_assertions)]
	if !rnix::Root::parse(src).errors().is_empty() {
		return None;
	}
	std::panic::catch_unwind(|| syntax::parse(src))
		.ok()
		.flatten()
}

/// The current text of a file and its tree, parsed again only when the file
/// changed.
fn read_cached(path: &Path) -> Option<Rc<Source>> {
	let now = SystemTime::now();
	let cached = DISK.with(|disk| disk.borrow_mut().remove(path));
	let stamp = Stamp::of(&std::fs::metadata(path).ok()?);
	let source = match cached {
		Some(cached) if cached.stamp == stamp && !cached.racy => cached.source,
		cached => {
			let text = std::fs::read_to_string(path).ok()?;
			match cached {
				Some(cached) if cached.source.text() == text => cached.source,
				_ => Rc::new(Source::new(text)),
			}
		}
	};
	let entry = Cached {
		stamp,
		racy: stamp.is_racy(now),
		source: source.clone(),
	};
	DISK.with(|disk| disk.borrow_mut().insert(path.to_owned(), entry));
	Some(source)
}

/// `path` from the root, with its `..` components.
fn absolute(path: &Path) -> PathBuf {
	std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

/// Remove `.` and `..` components without touching the file system, as
/// Nix does for path literals.
pub fn normalize(path: &Path) -> PathBuf {
	let mut out = PathBuf::new();
	for component in path.components() {
		match component {
			std::path::Component::CurDir => {}
			std::path::Component::ParentDir => {
				out.pop();
			}
			other => out.push(other),
		}
	}
	out
}

/// How many symbolic links Nix follows from one path.
const MAX_LINKS: usize = 1024;

/// The file `import` reads for `path`. As the evaluator does, this follows
/// the links of the path itself, but not links in the directories above it or
/// a `default.nix` that is a link, so relative paths in the file start where
/// they do in an evaluation.
pub fn import_target(path: &Path) -> PathBuf {
	let mut path = normalize(&absolute(path));
	for _ in 0..MAX_LINKS {
		let Ok(link) = std::fs::read_link(&path) else {
			break;
		};
		let directory = path.parent().unwrap_or(Path::new("/"));
		path = normalize(&directory.join(link));
	}
	if path.is_dir() {
		path.join("default.nix")
	} else {
		path
	}
}

/// The files of one analysis.
pub struct Db<'a> {
	store: &'a Store,
	files: RefCell<Vec<File<'a>>>,
	/// The files by the path [`import_target`] gives.
	by_path: RefCell<HashMap<PathBuf, FileId>>,
	by_tree: RefCell<HashMap<usize, FileId>>,
	/// The files imports asked for, found or not, by [`identity`]. Kept only
	/// for the language server.
	asked: RefCell<HashSet<PathBuf>>,
}

impl<'a> Db<'a> {
	pub fn new(store: &'a Store) -> Self {
		Self {
			store,
			files: RefCell::default(),
			by_path: RefCell::default(),
			by_tree: RefCell::default(),
			asked: RefCell::default(),
		}
	}

	fn push(&self, file: File<'a>, target: Option<PathBuf>) -> FileId {
		let mut files = self.files.borrow_mut();
		let id = files.len() as FileId;
		if let Some(target) = target {
			self.by_path.borrow_mut().insert(target, id);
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
		let target = path.as_deref().map(import_target);
		self.push(
			File {
				path,
				base: target.as_deref().and_then(Path::parent).map(Path::to_owned),
				src,
				tree,
				lines: Rc::new(LineIndex::new(src)),
			},
			target,
		)
	}

	fn add_source(
		&self,
		path: Option<PathBuf>,
		target: Option<PathBuf>,
		source: Rc<Source>,
	) -> FileId {
		let source = self.store.keep(source);
		self.push(
			File {
				path,
				base: target.as_deref().and_then(Path::parent).map(Path::to_owned),
				src: source.text(),
				tree: source.tree(),
				lines: source.lines.clone(),
			},
			target,
		)
	}

	/// Add an open document as the file asked about.
	pub fn add_open(&self, path: Option<PathBuf>, open: &OpenFile) -> FileId {
		let target = path.as_deref().map(import_target);
		self.add_source(path, target, open.source())
	}

	/// Read and parse the file asked about, shown with the path it was given.
	pub fn load_root(&self, path: &Path) -> Option<FileId> {
		let target = import_target(path);
		let source = read_cached(&target)?;
		Some(self.add_source(Some(path.to_owned()), Some(target), source))
	}

	/// Read and parse the file an `import` of `path` reads, once per
	/// analysis: from its open document if it has one, else from disk.
	pub fn load(&self, path: &Path) -> Option<FileId> {
		let target = import_target(path);
		if let Some(&id) = self.by_path.borrow().get(&target) {
			return Some(id);
		}
		let source = self.source(&target)?;
		Some(self.add_source(Some(target.clone()), Some(target), source))
	}

	/// Whether the function in the file an `import` of `path` reads takes all
	/// of these arguments. `false` also means that only parsing the file can
	/// tell.
	pub fn takes<'n>(&self, path: &Path, mut names: impl Iterator<Item = &'n str>) -> bool {
		let Some(source) = self.source(&import_target(path)) else {
			return false;
		};
		source
			.header()
			.is_some_and(|header| names.all(|name| header.accepts(name)))
	}

	/// The text of the file `target`: from its open document if it has one,
	/// else from disk.
	fn source(&self, target: &Path) -> Option<Rc<Source>> {
		let mut open = None;
		if !self.store.open.is_empty() {
			let identity = identity(target);
			open = self.store.open.get(&identity).map(|open| open.source());
			self.asked.borrow_mut().insert(identity);
		}
		open.or_else(|| read_cached(target))
	}

	/// The files imports asked for, if the store has open documents.
	pub fn asked(&self) -> HashSet<PathBuf> {
		self.asked.borrow().clone()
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

#[cfg(test)]
mod tests {
	use super::Header;

	#[test]
	fn the_header_of_a_function_is_read_without_parsing() {
		let read = |src| {
			Header::read(src).map(|header| {
				let names = header.names.join(" ");
				if header.open { names + " ..." } else { names }
			})
		};
		for (src, names) in [
			("{ }: 1", ""),
			(
				"# a, b\n{\n\tlib, # c: d\n\tx' ? null,\n\ty-z ? lib.x or 1,\n}:\n1",
				"lib x' y-z",
			),
			("/* x */ args@{ a, ... }: a", "a ..."),
			("{ a, b } @ args : a", "a b"),
			("{ ... }: 1", " ..."),
			(
				"{ a ? \"},b\", c ? { d = [ 1 ]; }, e ? f: g, h ? ({ i, j }: i) /* k, */, l ? { } # }\n }: 1",
				"a c e h l",
			),
		] {
			assert_eq!(read(src).as_deref(), Some(names), "{src}");
		}
		// A set, another function, and what only a parser can read.
		for src in [
			"{ a = 1; }",
			"{ }",
			"a: 1",
			"let a = 1; in { b }: b",
			"{ a ? \"${b}\", c }: 1",
			"{ a ? ''}, b'', c }: 1",
			"{ a ? http://b,c, d }: 1",
			"{ a",
		] {
			assert_eq!(read(src), None, "{src}");
		}
	}
}
