//! Why the collector keeps paths, and what it frees once roots are gone.
//!
//! [`Graph`] holds the edges a whole-store collection follows from a live
//! path: its references, its valid deriver with `keep-derivations`, and the
//! valid outputs of a derivation with `keep-outputs`. A path is alive exactly
//! when a root reaches it, which is what `collect_garbage` decides by walking
//! the same edges backwards.
//!
//! [`Usage`] measures files instead of trusting NAR sizes, because hard links
//! made by `optimise` and links into live paths change what a deletion frees.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirEntryExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use nix_compat::store_path::StorePath;

use crate::error::{Error, Result};
use crate::gc::Roots;
use crate::{LocalStore, Store};

/// How one path keeps another alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
	/// The first path refers to the second.
	Reference,
	/// The second path is the derivation that built the first
	/// (`keep-derivations`).
	Deriver,
	/// The second path is an output of the first (`keep-outputs`).
	Output,
}

/// A set of paths of a [`Graph`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathSet(Vec<u64>);

impl PathSet {
	fn new(len: usize) -> Self {
		Self(vec![0; len.div_ceil(64)])
	}

	fn insert(&mut self, node: u32) -> bool {
		let (word, bit) = (node as usize / 64, 1u64 << (node % 64));
		let new = self.0[word] & bit == 0;
		self.0[word] |= bit;
		new
	}

	pub fn contains(&self, node: u32) -> bool {
		self.0[node as usize / 64] & (1 << (node % 64)) != 0
	}

	pub fn union(&mut self, other: &PathSet) {
		for (word, other) in self.0.iter_mut().zip(&other.0) {
			*word |= other;
		}
	}

	/// The paths of `self` that are not in `other`.
	pub fn minus(&self, other: &PathSet) -> PathSet {
		PathSet(self.0.iter().zip(&other.0).map(|(a, b)| a & !b).collect())
	}

	pub fn intersection(&self, other: &PathSet) -> PathSet {
		PathSet(self.0.iter().zip(&other.0).map(|(a, b)| a & b).collect())
	}

	pub fn is_empty(&self) -> bool {
		self.0.iter().all(|word| *word == 0)
	}

	pub fn len(&self) -> usize {
		self.0.iter().map(|word| word.count_ones() as usize).sum()
	}

	pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
		self.0.iter().enumerate().flat_map(|(index, word)| {
			(0..64)
				.filter(move |bit| word & (1 << bit) != 0)
				.map(move |bit| index as u32 * 64 + bit)
		})
	}
}

/// The valid paths of a store and what keeps what alive.
pub struct Graph {
	paths: Vec<StorePath>,
	nar_sizes: Vec<u64>,
	index: HashMap<StorePath, u32>,
	edges: Vec<Vec<(u32, Edge)>>,
}

/// What the database records of each valid path, in bulk.
pub(crate) struct Records {
	/// Path, deriver and NAR size.
	pub paths: Vec<(StorePath, Option<StorePath>, u64)>,
	/// Referrer and reference, as indices into `paths`.
	pub references: Vec<(u32, u32)>,
	/// Derivation index and output path.
	pub outputs: Vec<(u32, StorePath)>,
}

impl Graph {
	/// Read the graph a collection with these settings follows.
	pub fn load(store: &dyn Store, keep_outputs: bool, keep_derivations: bool) -> Result<Self> {
		let records = match store.local_store() {
			Some(local) if local.overlay.is_none() => local.liveness_records()?,
			_ => Self::query(store, keep_outputs)?,
		};
		let count = records.paths.len();
		let mut graph = Self {
			paths: Vec::with_capacity(count),
			nar_sizes: Vec::with_capacity(count),
			index: HashMap::with_capacity(count),
			edges: vec![Vec::new(); count],
		};
		for (node, (path, _, size)) in records.paths.iter().enumerate() {
			graph.paths.push(path.clone());
			graph.nar_sizes.push(*size);
			graph.index.insert(path.clone(), node as u32);
		}
		for (from, to) in records.references {
			if from != to {
				graph.edges[from as usize].push((to, Edge::Reference));
			}
		}
		if keep_derivations {
			for (node, (_, deriver, _)) in records.paths.iter().enumerate() {
				if let Some(&deriver) = deriver.as_ref().and_then(|path| graph.index.get(path)) {
					graph.edges[node].push((deriver, Edge::Deriver));
				}
			}
		}
		if keep_outputs {
			for (drv, output) in &records.outputs {
				if let Some(&output) = graph.index.get(output) {
					graph.edges[*drv as usize].push((output, Edge::Output));
				}
			}
		}
		Ok(graph)
	}

	/// The records of a store without a database this process can read.
	fn query(store: &dyn Store, outputs: bool) -> Result<Records> {
		let paths: Vec<StorePath> = store.query_all_valid_paths()?.into_iter().collect();
		let index: HashMap<&StorePath, u32> = paths
			.iter()
			.enumerate()
			.map(|(node, path)| (path, node as u32))
			.collect();
		let mut records = Records {
			paths: Vec::with_capacity(paths.len()),
			references: Vec::new(),
			outputs: Vec::new(),
		};
		for (node, path) in paths.iter().enumerate() {
			// A path collected since the listing has no information.
			let Some(info) = store.query_path_info(path)? else {
				records.paths.push((path.clone(), None, 0));
				continue;
			};
			records.references.extend(
				info.references
					.iter()
					.filter_map(|reference| Some((node as u32, *index.get(reference)?))),
			);
			if outputs && path.name().ends_with(".drv") {
				records.outputs.extend(
					store
						.query_derivation_outputs(path)?
						.into_values()
						.map(|output| (node as u32, output)),
				);
			}
			records
				.paths
				.push((path.clone(), info.deriver, info.nar_size));
		}
		Ok(records)
	}

	pub fn node(&self, path: &StorePath) -> Option<u32> {
		self.index.get(path).copied()
	}

	pub fn path(&self, node: u32) -> &StorePath {
		&self.paths[node as usize]
	}

	pub fn empty(&self) -> PathSet {
		PathSet::new(self.paths.len())
	}

	pub fn nar_size(&self, set: &PathSet) -> u64 {
		set.iter().map(|node| self.nar_sizes[node as usize]).sum()
	}

	/// The paths that stay alive with `roots`.
	pub fn alive<'a>(&self, roots: impl IntoIterator<Item = &'a StorePath>) -> PathSet {
		let mut alive = self.empty();
		let mut pending: Vec<u32> = roots
			.into_iter()
			.filter_map(|path| self.node(path))
			.collect();
		while let Some(node) = pending.pop() {
			if alive.insert(node) {
				pending.extend(self.edges[node as usize].iter().map(|(next, _)| *next));
			}
		}
		alive
	}

	/// The shortest ways to `target` from every path that keeps it alive.
	pub fn ways_to(&self, target: u32) -> Ways<'_> {
		let mut keepers: Vec<Vec<(u32, Edge)>> = vec![Vec::new(); self.paths.len()];
		for (node, edges) in self.edges.iter().enumerate() {
			for (to, edge) in edges {
				keepers[*to as usize].push((node as u32, *edge));
			}
		}
		let mut next = HashMap::new();
		let mut pending = VecDeque::from([target]);
		while let Some(node) = pending.pop_front() {
			for (keeper, edge) in &keepers[node as usize] {
				if *keeper != target && !next.contains_key(keeper) {
					next.insert(*keeper, (node, *edge));
					pending.push_back(*keeper);
				}
			}
		}
		Ways {
			graph: self,
			target,
			next,
		}
	}

	/// `set` and the paths outside `alive` that refer to it, which have to be
	/// deleted first.
	pub fn with_dead_referrers(&self, set: &PathSet, alive: &PathSet) -> PathSet {
		let mut referrers: HashMap<u32, Vec<u32>> = HashMap::new();
		for (node, edges) in self.edges.iter().enumerate() {
			for (to, edge) in edges {
				if *edge == Edge::Reference && !alive.contains(node as u32) {
					referrers.entry(*to).or_default().push(node as u32);
				}
			}
		}
		let mut result = self.empty();
		let mut pending: Vec<u32> = set.iter().collect();
		while let Some(node) = pending.pop() {
			if result.insert(node) {
				pending.extend(referrers.get(&node).into_iter().flatten());
			}
		}
		result
	}
}

/// The shortest ways to one path, from [`Graph::ways_to`].
pub struct Ways<'a> {
	graph: &'a Graph,
	target: u32,
	next: HashMap<u32, (u32, Edge)>,
}

impl Ways<'_> {
	/// The way from `root`: each path after it with how the one before keeps
	/// it alive. `None` if `root` does not keep the target alive.
	pub fn from(&self, root: &StorePath) -> Option<Vec<(Edge, &StorePath)>> {
		let mut node = self.graph.node(root)?;
		let mut way = Vec::new();
		while node != self.target {
			let (next, edge) = self.next.get(&node)?;
			way.push((*edge, self.graph.path(*next)));
			node = *next;
		}
		Some(way)
	}
}

/// What makes a root.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RootKind {
	/// Generation `number` of the profile at `profile`.
	Generation {
		profile: PathBuf,
		number: u64,
		current: bool,
	},
	/// A link in the store's own `gcroots` or `profiles` directory. A link in
	/// `gcroots` may point at a link elsewhere, as NixOS's
	/// `gcroots/booted-system -> /run/booted-system` does; the source is then
	/// the link in `gcroots`, and `through` the link it points at.
	Direct { through: Option<PathBuf> },
	/// A link elsewhere. `registered` says that a link in `gcroots/auto`
	/// points at it, as one made with `--out-link` has; otherwise how the
	/// collector came to it is not known.
	Indirect { registered: bool },
	/// A running process uses the path: its executable, working directory, an
	/// open or mapped file, or its environment.
	Process { pid: u32, using: String },
	/// The path is a kernel setting such as `modprobe`.
	Kernel,
	/// A running Nix process protects the path for its own duration.
	Temporary { pid: Option<u32> },
	/// The daemon does not tell this user what the root is.
	Hidden,
}

/// One reason a path is a root.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Root {
	pub kind: RootKind,
	/// The root as the collector names it: a link or a `/proc` file.
	pub source: String,
	pub path: StorePath,
}

impl Root {
	/// The link that can be removed to give up the root.
	pub fn link(&self) -> Option<&Path> {
		match self.kind {
			RootKind::Generation { .. } | RootKind::Direct { .. } | RootKind::Indirect { .. } => {
				Some(Path::new(&self.source))
			}
			_ => None,
		}
	}

	/// The directory an indirect link is in, without the hidden directory a
	/// development tool keeps its links in.
	pub fn project(&self) -> Option<&Path> {
		if !matches!(self.kind, RootKind::Indirect { .. }) {
			return None;
		}
		let mut directory = Path::new(&self.source).parent()?;
		for ancestor in directory.ancestors() {
			if matches!(
				ancestor.file_name().map(OsStrExt::as_bytes),
				Some(b".direnv" | b".devenv")
			) {
				directory = ancestor.parent()?;
			}
		}
		Some(directory)
	}
}

/// Tell apart the roots `find_roots` returned for a store with `state_dir`.
pub fn classify(roots: &Roots, state_dir: &Path) -> Vec<Root> {
	let links = gcroots_links(state_dir);
	let mut classified = Vec::new();
	for (path, sources) in roots {
		for source in sources {
			let (kind, source) = match classify_source(source, state_dir) {
				RootKind::Indirect { .. } => match links.get(Path::new(source)) {
					Some((link, false)) => (
						RootKind::Direct {
							through: Some(PathBuf::from(source)),
						},
						link.to_string_lossy().into_owned(),
					),
					found => (
						RootKind::Indirect {
							registered: found.is_some(),
						},
						source.clone(),
					),
				},
				kind => (kind, source.clone()),
			};
			classified.push(Root {
				kind,
				source,
				path: path.clone(),
			});
		}
	}
	classified.sort();
	classified
}

fn classify_source(source: &str, state_dir: &Path) -> RootKind {
	if let Some(rest) = source.strip_prefix("/proc/") {
		return match rest.split_once('/') {
			Some((pid, using)) if pid.parse::<u32>().is_ok() => RootKind::Process {
				pid: pid.parse().expect("checked"),
				using: using.to_owned(),
			},
			_ => RootKind::Kernel,
		};
	}
	if let Some(rest) = source.strip_prefix("{temp:") {
		return RootKind::Temporary {
			pid: rest.trim_end_matches('}').parse().ok(),
		};
	}
	if !source.starts_with('/') {
		return RootKind::Hidden;
	}
	let link = Path::new(source);
	if let Some((profile, number)) = generation(link) {
		let current = fs::read_link(&profile).is_ok_and(|target| {
			profile
				.parent()
				.unwrap_or(Path::new("/"))
				.join(target)
				.file_name()
				== link.file_name()
		});
		return RootKind::Generation {
			profile,
			number,
			current,
		};
	}
	if link.starts_with(state_dir) {
		RootKind::Direct { through: None }
	} else {
		RootKind::Indirect { registered: false }
	}
}

/// The links in `gcroots` that point outside the store, by what they point
/// at, which the collector follows to a link to the store. The flag says the
/// link is in `gcroots/auto`; a link elsewhere in `gcroots` wins over one
/// there for the same target.
fn gcroots_links(state_dir: &Path) -> BTreeMap<PathBuf, (PathBuf, bool)> {
	let top = state_dir.join("gcroots");
	let auto = top.join("auto");
	let mut links: BTreeMap<PathBuf, (PathBuf, bool)> = BTreeMap::new();
	let mut pending = vec![top];
	while let Some(directory) = pending.pop() {
		let Ok(entries) = fs::read_dir(&directory) else {
			continue;
		};
		for entry in entries.flatten() {
			let path = entry.path();
			let Ok(metadata) = fs::symlink_metadata(&path) else {
				continue;
			};
			if metadata.is_dir() {
				pending.push(path);
				continue;
			}
			let Ok(target) = fs::read_link(&path) else {
				continue;
			};
			// `absPath`: relative to the link's directory, without `.` and `..`.
			let mut absolute = PathBuf::new();
			for component in directory.join(target).components() {
				match component {
					Component::ParentDir => {
						absolute.pop();
					}
					Component::CurDir => {}
					component => absolute.push(component),
				}
			}
			if absolute.starts_with(nix_compat::store_path::store_dir()) {
				continue;
			}
			let in_auto = path.starts_with(&auto);
			if !links
				.get(&absolute)
				.is_some_and(|(_, auto)| !auto || in_auto)
			{
				links.insert(absolute, (path, in_auto));
			}
		}
	}
	links
}

/// The profile and number of a `PROFILE-N-link` whose profile is there.
fn generation(link: &Path) -> Option<(PathBuf, u64)> {
	let (rest, number) = link
		.file_name()?
		.to_str()?
		.strip_suffix("-link")?
		.rsplit_once('-')?;
	let number = number.parse().ok()?;
	let profile = link.with_file_name(rest);
	fs::read_link(&profile).ok()?;
	Some((profile, number))
}

/// How many processes this one cannot inspect. What they use is unknown, and
/// a collector with the same rights does not see it either.
pub fn uninspected_processes() -> usize {
	let Ok(entries) = fs::read_dir("/proc") else {
		return 0;
	};
	entries
		.flatten()
		.filter(|entry| {
			entry
				.file_name()
				.as_bytes()
				.iter()
				.all(|byte| byte.is_ascii_digit())
				// A kernel thread has no command line and uses no files.
				&& fs::read(entry.path().join("cmdline")).is_ok_and(|line| !line.is_empty())
				&& fs::read_link(entry.path().join("exe"))
					.is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
		})
		.count()
}

/// The bytes deleting some store objects gives back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
	/// The files' sizes, each inode once.
	pub content: u64,
	/// Of `content`, what is freed because no link is left.
	pub freed: u64,
	/// The disk blocks freed, with those of directories.
	pub disk: u64,
	/// What the collector prints as freed. It counts a file's size at each of
	/// its last two links, as CppNix does.
	pub reported: u64,
	/// Regular files and symlinks, each inode once.
	pub files: u64,
}

impl Usage {
	/// The content that stays, hard-linked from an object that is not deleted.
	pub fn retained(&self) -> u64 {
		self.content - self.freed
	}
}

struct Inode {
	links: u64,
	seen: u64,
	size: u64,
	blocks: u64,
}

/// Measures what deleting objects of the store directory `real_store` frees.
pub struct Measure {
	real_store: PathBuf,
	/// The inodes of `.links`, which the collector unlinks once unused.
	links: Option<HashSet<u64>>,
}

impl Measure {
	pub fn new(real_store: &Path) -> Self {
		Self {
			real_store: real_store.to_owned(),
			links: None,
		}
	}

	/// What deleting the objects named `names` frees, all at once.
	pub fn usage<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) -> Result<Usage> {
		let mut inodes: HashMap<(u64, u64), Inode> = HashMap::new();
		let mut usage = Usage::default();
		let mut pending: Vec<PathBuf> = names
			.into_iter()
			.map(|name| self.real_store.join(name))
			.collect();
		while let Some(path) = pending.pop() {
			let metadata = match fs::symlink_metadata(&path) {
				Ok(metadata) => metadata,
				Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
				Err(error) => {
					return Err(Error::io(
						format!("getting status of '{}'", path.display()),
						error,
					));
				}
			};
			if metadata.is_dir() {
				usage.disk += metadata.blocks() * 512;
				for entry in fs::read_dir(&path)
					.map_err(|e| Error::io(format!("reading '{}'", path.display()), e))?
				{
					pending.push(entry?.path());
				}
				continue;
			}
			inodes
				.entry((metadata.dev(), metadata.ino()))
				.or_insert(Inode {
					links: metadata.nlink(),
					seen: 0,
					size: metadata.size(),
					blocks: metadata.blocks(),
				})
				.seen += 1;
		}
		for ((_, number), inode) in inodes {
			usage.files += 1;
			usage.content += inode.size;
			let left = inode.links.saturating_sub(inode.seen);
			// Each deletion sees one link fewer than the one before it.
			let counted = (left + 1..=inode.links).filter(|links| *links <= 2).count() as u64;
			usage.reported += counted * inode.size;
			if left == 0 || left == 1 && self.linked(number)? {
				usage.freed += inode.size;
				usage.disk += inode.blocks * 512;
			}
		}
		Ok(usage)
	}

	/// Whether `.links` holds the inode `number`.
	fn linked(&mut self, number: u64) -> Result<bool> {
		if self.links.is_none() {
			let directory = self.real_store.join(".links");
			let mut links = HashSet::new();
			match fs::read_dir(&directory) {
				Ok(entries) => {
					for entry in entries {
						links.insert(entry?.ino());
					}
				}
				Err(error) if error.kind() == io::ErrorKind::NotFound => {}
				Err(error) => {
					return Err(Error::io(
						format!("reading '{}'", directory.display()),
						error,
					));
				}
			}
			self.links = Some(links);
		}
		Ok(self.links.as_ref().expect("read above").contains(&number))
	}

	/// The names in the store directory a whole-store collection deletes when
	/// `alive` stays: dead paths, unregistered objects and leftovers.
	/// Temporary objects a process still holds stay, and `protected` paths,
	/// which are temporary roots that are not valid yet.
	pub fn garbage(
		&self,
		graph: &Graph,
		alive: &PathSet,
		protected: &BTreeSet<StorePath>,
	) -> Result<BTreeSet<String>> {
		let mut names = BTreeSet::new();
		for entry in fs::read_dir(&self.real_store)
			.map_err(|e| Error::io(format!("reading '{}'", self.real_store.display()), e))?
		{
			let entry = entry?;
			let name = entry.file_name().to_string_lossy().into_owned();
			if name == ".links" {
				continue;
			}
			let keep = match StorePath::from_bytes(name.as_bytes()) {
				Ok(path) => match graph.node(&path) {
					Some(node) => alive.contains(node),
					None => protected.contains(&path),
				},
				Err(_) => {
					name.starts_with("tmp-")
						&& !fs::File::open(entry.path())
							.and_then(|file| {
								crate::lock::lock_file(&file, crate::lock::LockType::Write, false)
							})
							.unwrap_or(false)
				}
			};
			if !keep {
				names.insert(name);
			}
		}
		Ok(names)
	}
}

impl LocalStore {
	/// Everything [`Graph::load`] needs from the database.
	pub(crate) fn liveness_records(&self) -> Result<Records> {
		let db = self.db();
		let parse = |path: String| {
			StorePath::from_absolute_path(path.as_bytes())
				.map_err(|e| Error::Other(format!("invalid store path '{path}': {e}")))
		};
		let mut paths = Vec::new();
		let mut ids: HashMap<i64, u32> = HashMap::new();
		let mut statement = db.prepare("select id, path, deriver, narSize from ValidPaths")?;
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			ids.insert(row.get(0)?, paths.len() as u32);
			let deriver: Option<String> = row.get(2)?;
			paths.push((
				parse(row.get(1)?)?,
				deriver.map(parse).transpose()?,
				row.get::<_, Option<i64>>(3)?.unwrap_or(0).max(0) as u64,
			));
		}
		let mut references = Vec::new();
		let mut statement = db.prepare("select referrer, reference from Refs")?;
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			if let (Some(&from), Some(&to)) = (ids.get(&row.get(0)?), ids.get(&row.get(1)?)) {
				references.push((from, to));
			}
		}
		let mut outputs = Vec::new();
		let mut statement = db.prepare("select drv, path from DerivationOutputs")?;
		let mut rows = statement.query([])?;
		while let Some(row) = rows.next()? {
			if let Some(&drv) = ids.get(&row.get(0)?) {
				outputs.push((drv, parse(row.get(1)?)?));
			}
		}
		Ok(Records {
			paths,
			references,
			outputs,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sources_are_classified_by_what_keeps_them() {
		let dir = noxi_test_support::tempdir().unwrap();
		let state = dir.path().join("state");
		fs::create_dir_all(state.join("profiles")).unwrap();
		let link = |name: &str| state.join("profiles").join(name);
		for number in [1, 2] {
			std::os::unix::fs::symlink("/nix/store/x", link(&format!("system-{number}-link")))
				.unwrap();
		}
		std::os::unix::fs::symlink("system-2-link", link("system")).unwrap();
		let kind = |source: &str| classify_source(source, &state);
		for (number, current) in [(1, false), (2, true)] {
			assert_eq!(
				kind(link(&format!("system-{number}-link")).to_str().unwrap()),
				RootKind::Generation {
					profile: link("system"),
					number,
					current
				}
			);
		}
		// A link named like a generation of a profile that is not there.
		assert_eq!(
			kind("/home/a/x-1-link"),
			RootKind::Indirect { registered: false }
		);
		assert_eq!(
			kind(state.join("gcroots/kept").to_str().unwrap()),
			RootKind::Direct { through: None }
		);
		assert_eq!(
			kind("/proc/12/fd/3"),
			RootKind::Process {
				pid: 12,
				using: "fd/3".into()
			}
		);
		assert_eq!(kind("/proc/sys/kernel/modprobe"), RootKind::Kernel);
		assert_eq!(kind("{temp:9}"), RootKind::Temporary { pid: Some(9) });
		assert_eq!(kind("{censored}"), RootKind::Hidden);
	}

	#[test]
	fn a_link_the_state_directory_points_at_is_a_direct_root() {
		let dir = noxi_test_support::tempdir().unwrap();
		let state = dir.path().join("state");
		fs::create_dir_all(state.join("gcroots/auto")).unwrap();
		let system = dir.path().join("run/booted-system");
		let project = dir.path().join("project/result");
		let both = dir.path().join("both");
		for link in [&system, &project, &both] {
			fs::create_dir_all(link.parent().unwrap()).unwrap();
			std::os::unix::fs::symlink("/nix/store/x", link).unwrap();
		}
		let gcroots = state.join("gcroots");
		std::os::unix::fs::symlink(&system, gcroots.join("booted-system")).unwrap();
		std::os::unix::fs::symlink(&project, gcroots.join("auto/a")).unwrap();
		std::os::unix::fs::symlink(&both, gcroots.join("auto/b")).unwrap();
		std::os::unix::fs::symlink(&both, gcroots.join("both")).unwrap();
		let path = StorePath::from_bytes(b"00000000000000000000000000000000-x").unwrap();
		let sources = [&system, &project, &both, &dir.path().join("elsewhere")]
			.map(|link| link.to_str().unwrap().to_owned());
		let roots = Roots::from([(path, sources.iter().cloned().collect())]);
		let found: BTreeSet<(RootKind, String)> = classify(&roots, &state)
			.into_iter()
			.map(|root| (root.kind, root.source))
			.collect();
		let source = |path: PathBuf| path.to_str().unwrap().to_owned();
		assert_eq!(
			found,
			BTreeSet::from([
				(
					RootKind::Direct {
						through: Some(system.clone())
					},
					source(gcroots.join("booted-system"))
				),
				(
					RootKind::Indirect { registered: true },
					source(project.clone())
				),
				(
					RootKind::Direct {
						through: Some(both.clone())
					},
					source(gcroots.join("both"))
				),
				(
					RootKind::Indirect { registered: false },
					source(dir.path().join("elsewhere"))
				),
			])
		);
	}

	#[test]
	fn a_file_is_freed_with_its_last_link() {
		let dir = noxi_test_support::tempdir().unwrap();
		let store = dir.path();
		for name in ["a", "b", ".links"] {
			fs::create_dir(store.join(name)).unwrap();
		}
		fs::write(store.join("a/own"), [0; 10]).unwrap();
		// Shared by both objects and `.links`.
		fs::write(store.join("a/shared"), [0; 100]).unwrap();
		fs::hard_link(store.join("a/shared"), store.join("b/shared")).unwrap();
		fs::hard_link(store.join("a/shared"), store.join(".links/shared")).unwrap();
		// Linked twice in one object, without `.links`.
		fs::write(store.join("a/twice"), [0; 1000]).unwrap();
		fs::hard_link(store.join("a/twice"), store.join("a/again")).unwrap();
		let mut measure = Measure::new(store);
		let alone = measure.usage(["a"]).unwrap();
		assert_eq!((alone.content, alone.freed), (1110, 1010));
		assert_eq!(alone.retained(), 100);
		// The collector counts the file with two links at both.
		assert_eq!(alone.reported, 2010);
		let both = measure.usage(["a", "b"]).unwrap();
		assert_eq!(
			(both.content, both.freed, both.reported),
			(1110, 1110, 2110)
		);
	}
}
