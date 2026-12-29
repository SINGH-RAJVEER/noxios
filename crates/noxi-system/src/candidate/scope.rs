//! Which files belong to a configuration that is not a flake.
//!
//! Without a repository, that is everything in the directory of its main file.
//! A repository above that directory can be a whole home directory, so of the
//! rest of it only what the configuration names belongs to it: the files and
//! directories that a Nix file of it gives as a relative path, that a link in
//! it leads to, and so on from there. A directory that has the configuration
//! itself in it, such as `../..`, stands for the files in it that version
//! control tracks, and is never walked.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use rnix::SyntaxKind as Kind;

use super::{git, is_vcs, names, run, walk};

/// Whether Git keeps a repository in `dir`. An empty `.git` is none.
pub(super) fn is_git(dir: &Path) -> bool {
	let git = dir.join(".git");
	if !git.is_file() {
		return git.join("HEAD").symlink_metadata().is_ok();
	}
	// Of a worktree or a submodule.
	let mut begin = [0; 7];
	fs::File::open(git)
		.and_then(|mut file| file.read_exact(&mut begin))
		.is_ok_and(|()| begin == *b"gitdir:")
}

/// Whether jj keeps a repository in `dir`.
fn is_jj(dir: &Path) -> bool {
	dir.join(".jj/repo").exists()
}

/// The nearest repository that `dir` is in. The whole file system is not one
/// configuration, whatever is in `/.git`.
pub(super) fn repository(dir: &Path) -> Option<&Path> {
	dir.ancestors()
		.filter(|dir| dir.parent().is_some())
		.find(|dir| is_git(dir) || is_jj(dir))
}

/// What belongs to the configuration in `own`, a directory below `root`, as
/// names below that, with the directories above each.
pub(super) fn files(root: &Path, own: &str, also: &BTreeSet<String>) -> io::Result<Vec<String>> {
	let mut scope = Scope {
		root,
		own: PathBuf::from(own),
		found: BTreeSet::new(),
		open: Vec::new(),
		walked: BTreeSet::new(),
	};
	for name in walk(&root.join(own))? {
		scope.add(&Path::new(own).join(name));
	}
	for name in also {
		if root.join(name).symlink_metadata().is_ok() {
			scope.add(Path::new(name));
		}
	}
	while let Some(name) = scope.open.pop() {
		scope.follow(&name);
	}
	Ok(scope.found.into_iter().collect())
}

struct Scope<'a> {
	root: &'a Path,
	own: PathBuf,
	found: BTreeSet<String>,
	/// Files that were not looked into yet.
	open: Vec<PathBuf>,
	/// Directories that were given by name.
	walked: BTreeSet<PathBuf>,
}

impl Scope<'_> {
	fn add(&mut self, name: &Path) {
		if self.note(name) {
			self.open.push(name.to_owned());
		}
	}

	/// Whether `name` is a new one. Those that are not UTF-8 cannot be named.
	fn note(&mut self, name: &Path) -> bool {
		if name.components().any(|part| is_vcs(part.as_os_str())) {
			return false;
		}
		let Some(text) = name.to_str().filter(|text| !text.is_empty()) else {
			return false;
		};
		if !self.found.insert(text.to_owned()) {
			return false;
		}
		if let Some(parent) = name.parent() {
			self.note(parent);
		}
		true
	}

	/// Add what the file or link `name` leads to.
	fn follow(&mut self, name: &Path) {
		let path = self.root.join(name);
		let dir = path.parent().unwrap_or(self.root).to_owned();
		if let Ok(link) = path.read_link() {
			self.reach(&dir.join(link));
			return;
		}
		if path.extension() != Some(OsStr::new("nix")) || !path.is_file() {
			return;
		}
		let Ok(text) = fs::read_to_string(&path) else {
			return;
		};
		for named in paths(&text) {
			self.reach(&dir.join(named));
		}
	}

	/// Add what is at `path`, with the links on the way to it.
	fn reach(&mut self, path: &Path) {
		let mut path = normal(path);
		// The kernel gives up after 40 links too.
		for _ in 0..40 {
			let Ok(name) = path.strip_prefix(self.root) else {
				return;
			};
			let mut at = PathBuf::new();
			let link = name.components().find_map(|part| {
				at.push(part);
				let link = self.root.join(&at).read_link().ok()?;
				Some((at.clone(), link))
			});
			let Some((at, link)) = link else {
				let name = name.to_owned();
				self.take(&name);
				return;
			};
			let rest = name.strip_prefix(&at).unwrap_or(Path::new("")).to_owned();
			let place = self.root.join(&at);
			self.note(&at);
			path = normal(&place.parent().unwrap_or(self.root).join(link).join(rest));
		}
	}

	/// Add `name`, which has no link in it.
	fn take(&mut self, name: &Path) {
		let path = self.root.join(name);
		if !path.is_dir() {
			if path.exists() {
				self.add(name);
			}
			return;
		}
		if name.starts_with(&self.own) && name != self.own || !self.walked.insert(name.to_owned()) {
			return;
		}
		if self.own.starts_with(name) {
			let default = name.join("default.nix");
			for name in tracked(self.root, name).iter().map(PathBuf::from) {
				if self.root.join(&name).symlink_metadata().is_ok() {
					self.add(&name);
				}
			}
			if self.root.join(&default).is_file() {
				self.add(&default);
			}
			return;
		}
		self.note(name);
		for below in walk(&path).unwrap_or_default() {
			self.add(&name.join(below));
		}
	}
}

/// The files below `dir` that version control tracks. None if it cannot tell:
/// what is missing then is missed when the copy is built.
fn tracked(root: &Path, dir: &Path) -> Vec<String> {
	let dir = if dir == Path::new("") {
		Path::new(".")
	} else {
		dir
	};
	if is_git(root) {
		let mut list = git(root);
		list.args(["ls-files", "-z", "--cached", "--"]).arg(dir);
		return run(&mut list).map_or_else(|_| Vec::new(), |list| names(&list));
	}
	let mut list = Command::new("jj");
	list.current_dir(root)
		.args(["--ignore-working-copy", "--no-pager", "--color=never"])
		.args(["file", "list", "--"])
		.arg(dir);
	run(&mut list).map_or_else(
		|_| Vec::new(),
		|list| {
			String::from_utf8_lossy(&list)
				.lines()
				.map(str::to_owned)
				.collect()
		},
	)
}

/// The relative paths in the Nix expression `text`. One that is computed counts
/// as the directory that its fixed part names.
fn paths(text: &str) -> Vec<PathBuf> {
	rnix::Root::parse(text)
		.syntax()
		.descendants()
		.filter(|node| node.kind() == Kind::NODE_PATH_REL)
		.map(|node| {
			let path = node.to_string();
			let fixed = match path.split_once("${") {
				Some((fixed, _)) => fixed.rsplit_once('/').map_or("", |(dir, _)| dir),
				None => &path,
			};
			PathBuf::from(fixed)
		})
		.collect()
}

fn normal(path: &Path) -> PathBuf {
	let mut result = PathBuf::new();
	for part in path.components() {
		match part {
			Component::CurDir => {}
			Component::ParentDir => {
				result.pop();
			}
			part => result.push(part.as_os_str()),
		}
	}
	result
}
