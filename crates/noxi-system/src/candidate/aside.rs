//! Versions of files that are put aside, in the `kept` directory next to the
//! candidates, and the lists of those that nobody was told about yet.
//!
//! An operation asks for the place of every version first, writes the list,
//! and only then moves a file. So whenever it is killed, the next command
//! that takes the lock finds in the list what there is to name. The list goes
//! when the versions in it were printed.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use noxi_events::codes;
use serde::{Deserialize, Serialize};

use super::inside::{At, Spot, rename, rename_with};
use super::{
	Error, KEPT, Kept, Result, copy_entry, copy_file, during, is_below, is_missing, is_regular,
	raw, remove_empty, sync_dir, version, write_json,
};

/// What the names of the lists start with.
const UNTOLD: &str = "untold-";

/// The place of one version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Place {
	/// The name of the file in the configuration.
	path: String,
	file: PathBuf,
	/// Versions that are recorded elsewhere, and that nobody needs here.
	spare: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct List {
	/// The configuration.
	root: PathBuf,
	places: Vec<Place>,
}

/// Where one operation puts versions of files that it replaces. It is next
/// to the candidate, so that discarding that does not remove them.
pub(super) struct Aside {
	base: PathBuf,
	root: PathBuf,
	/// The directory that is being filled, and the names in it.
	dir: Option<PathBuf>,
	names: BTreeSet<String>,
	/// All directories that were created.
	dirs: Vec<PathBuf>,
	places: Vec<Place>,
	list: Option<PathBuf>,
}

impl Aside {
	/// For the candidate in `dir`, a copy of `root`.
	pub fn new(dir: &Path, root: &Path) -> Self {
		Self::at(
			dir.with_file_name(KEPT)
				.join(dir.file_name().unwrap_or_default()),
			root.to_owned(),
		)
	}

	fn at(base: PathBuf, root: PathBuf) -> Self {
		Aside {
			base,
			root,
			dir: None,
			names: BTreeSet::new(),
			dirs: Vec::new(),
			places: Vec::new(),
			list: None,
		}
	}

	fn dir(&mut self) -> Result<PathBuf> {
		if let Some(dir) = &self.dir {
			return Ok(dir.clone());
		}
		fs::create_dir_all(&self.base).map_err(during("create", &self.base))?;
		for number in 1.. {
			let dir = self.base.join(number.to_string());
			match fs::create_dir(&dir) {
				Ok(()) => {
					sync_dir(&self.base);
					self.dirs.push(dir.clone());
					self.dir = Some(dir.clone());
					return Ok(dir);
				}
				Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
				Err(e) => return Err(during("create", &dir)(e)),
			}
		}
		unreachable!("the numbers do not end")
	}

	/// Whether `name`, a directory above it or a file below it is taken.
	fn is_taken(&self, name: &str) -> bool {
		let below = (Bound::Excluded(format!("{name}/")), Bound::Unbounded);
		Path::new(name)
			.ancestors()
			.filter_map(Path::to_str)
			.any(|name| self.names.contains(name))
			|| self
				.names
				.range::<String, _>(below)
				.next()
				.is_some_and(|other| is_below(other, name))
	}

	/// A path for a version of `name` where nothing is and nothing else is
	/// put.
	pub fn room(&mut self, name: &str) -> Result<PathBuf> {
		if self.is_taken(name) {
			self.dir = None;
			self.names.clear();
		}
		let file = self.dir()?.join(name);
		self.names.insert(name.to_owned());
		let parent = file.parent().unwrap_or(Path::new("."));
		fs::create_dir_all(parent).map_err(during("create", parent))?;
		Ok(file)
	}

	/// Say that a version of `name` is or will be at `file`. One of `spare`
	/// is removed there in the end.
	pub fn expect(&mut self, name: &str, file: PathBuf, spare: Vec<String>) {
		self.places.push(Place {
			path: name.to_owned(),
			file,
			spare,
		});
	}

	/// Put a copy of `from`, the file `name` whose entry is `expected`,
	/// aside. A link counts as the file it leads to when that is expected.
	pub fn keep(&mut self, name: &str, from: &Path, expected: &str) -> Result<()> {
		let to = self.room(name)?;
		if !keep_copy(from, &to, expected).map_err(during("keep", from))? {
			return Err(Error::new(
				codes::SOURCE_CHANGED,
				format!("{} was edited while it was put aside", from.display()),
			)
			.files(vec![name.to_owned()])
			.help("run the command again"));
		}
		self.expect(name, to, Vec::new());
		Ok(())
	}

	/// Write the list of what to name if this process ends before it does.
	pub fn announce(&mut self) -> Result<()> {
		if self.places.is_empty() || self.list.is_some() {
			return Ok(());
		}
		let base = &self.base;
		fs::create_dir_all(base).map_err(during("create", base))?;
		// Only the name is needed, which is unique.
		let name = tempfile::Builder::new()
			.prefix("")
			.tempfile_in(base)
			.map_err(during("create a file in", base))?;
		let name = name.path().file_name().unwrap_or_default();
		let list = base.join(format!("{UNTOLD}{}.json", name.to_string_lossy()));
		self.write(&list).map_err(during("write", &list))?;
		self.list = Some(list);
		Ok(())
	}

	fn write(&self, list: &Path) -> io::Result<()> {
		write_json(
			list,
			&List {
				root: self.root.clone(),
				places: self.places.clone(),
			},
		)
	}

	/// Remove what is spare, and return the other versions. Nothing moves
	/// here any more, and what is here was moved here, so nobody edits it by
	/// its name in the configuration.
	pub fn close(mut self) -> Vec<Kept> {
		self.places
			.retain_mut(|place| match version(&place.file).as_ref() {
				Ok(None) => false,
				Ok(Some(found)) if place.spare.contains(found) => {
					fs::remove_file(&place.file).is_err()
				}
				_ => {
					place.spare.clear();
					true
				}
			});
		if self.places.is_empty() {
			if let Some(list) = &self.list {
				let _ = fs::remove_file(list);
			}
		} else if let Some(list) = self.list.take() {
			// The earlier list says the same, if less directly.
			let _ = self.write(&list);
		} else {
			// These are copies, or were named where they are by a journal.
			let _ = self.announce();
		}
		for dir in &self.dirs {
			remove_empty(dir);
		}
		let _ = fs::remove_dir(&self.base);
		self.places
			.into_iter()
			.map(|place| Kept {
				path: place.path,
				file: place.file,
			})
			.collect()
	}
}

/// The lists in `candidates`.
fn lists(candidates: &Path) -> Vec<PathBuf> {
	let entries = |dir: &Path| fs::read_dir(dir).into_iter().flatten().flatten();
	let mut found: Vec<PathBuf> = entries(&candidates.join(KEPT))
		.flat_map(|dir| entries(&dir.path()))
		.filter(|entry| entry.file_name().to_string_lossy().starts_with(UNTOLD))
		.map(|entry| entry.path())
		.collect();
	found.sort();
	found
}

fn read(list: &Path) -> Option<List> {
	serde_json::from_slice(&fs::read(list).ok()?).ok()
}

/// The versions that commands for the configuration `root` put aside and did
/// not name, because they were killed. Only for who holds its lock.
pub(super) fn untold(candidates: &Path, root: &Path) -> Vec<Kept> {
	let mut kept = Vec::new();
	for path in lists(candidates) {
		let (Some(list), Some(base)) = (read(&path), path.parent()) else {
			continue;
		};
		if list.root != root {
			continue;
		}
		let mut aside = Aside::at(base.to_owned(), list.root);
		aside.places = list.places;
		aside.list = Some(path);
		kept.extend(aside.close());
	}
	kept
}

/// Forget the lists in `candidates` of which every version was `named`.
pub(super) fn told(candidates: &Path, named: &[Kept]) {
	if named.is_empty() {
		return;
	}
	for path in lists(candidates) {
		let is_named = |place: &Place| named.iter().any(|kept| kept.file == place.file);
		if read(&path).is_some_and(|list| list.places.iter().all(is_named)) {
			let _ = fs::remove_file(&path);
		}
	}
}

/// Copy `from`, whose entry is `expected`, to the new file `to` in one step.
/// `false` if it is something else.
fn keep_copy(from: &Path, to: &Path, expected: &str) -> io::Result<bool> {
	if is_regular(expected) {
		let parent = to.parent().unwrap_or(Path::new("."));
		let copy = tempfile::NamedTempFile::new_in(parent)?;
		copy_file(from, copy.path())?;
		copy.as_file().sync_all()?;
		if raw(copy.path())?.as_deref() != Some(expected) {
			return Ok(false);
		}
		copy.persist_noclobber(to).map_err(|e| e.error)?;
		sync_dir(parent);
	} else {
		copy_entry(from, to)?;
	}
	Ok(true)
}

/// Move what is at `from` to `to`, where nothing is. `false` if there is
/// nothing.
pub(super) fn move_out<'a, T>(from: &'a T, to: &Path) -> io::Result<bool>
where
	T: ?Sized,
	&'a T: Into<At>,
{
	let moved = match rename_with(from, to, libc::RENAME_NOREPLACE) {
		// Nobody else writes to the directory of `to`.
		Ok(None) => rename(from, to).map(Some),
		moved => moved,
	};
	match moved {
		Err(e) if is_missing(&e) => Ok(false),
		moved => moved.map(|_| true),
	}
}

/// Put the finished file `new` at `to`, and whatever is there then at `new`.
pub(super) fn trade(new: &Path, to: &Spot) -> io::Result<()> {
	loop {
		match rename_with(new, to, libc::RENAME_EXCHANGE) {
			Ok(Some(())) => return Ok(()),
			Ok(None) => break,
			Err(e) if is_missing(&e) => {}
			Err(e) => return Err(e),
		}
		// Nothing is there, unless someone puts it there now.
		match rename_with(new, to, libc::RENAME_NOREPLACE) {
			Ok(Some(())) => return Ok(()),
			Ok(None) => break,
			Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
			Err(e) => return Err(e),
		}
	}
	// In steps, where the file system cannot do that.
	let old = new.with_file_name(format!(
		"{}.old",
		new.file_name().unwrap_or_default().to_string_lossy()
	));
	let moved = move_out(to, &old)?;
	rename(new, to)?;
	if moved {
		fs::rename(&old, new)?;
	}
	Ok(())
}
