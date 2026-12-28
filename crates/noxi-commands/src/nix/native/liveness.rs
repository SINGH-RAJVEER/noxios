//! `noxi store why-alive` and `noxi store reclaim`: which roots keep a path,
//! and what giving a root up frees.
pub(super) mod expire;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nix_compat::store_path::{StorePath, store_dir};
use noxi_store::gc::{GcAction, GcOptions};
use noxi_store::liveness::{
	self, DeadReferrers, Edge, Graph, Measure, PathSet, Root, RootKind, Usage, resolved,
	uninspected_processes,
};
use noxi_store::{Store, profiles};
use serde_json::{Value, json};

use super::super::command_store::print_json;
use super::{Arguments, local_time, plural, size};
use crate::cli::Failure;

pub(super) const WHY_ALIVE_USAGE: &str = "Usage: noxi store why-alive [--json] [--all] PATH...

Show the garbage collector roots that keep each store path, and the shortest
way from each root to the path. PATH is a store path or a link to one.

  --all   show every root instead of the nearest ten
  --json  print every root as JSON";

pub(super) const RECLAIM_USAGE: &str =
	"Usage: noxi store reclaim [--json] [--all] [--delete [--include-current] [--include-system]] [TARGET...]

Show what giving up garbage collector roots frees. TARGET is one of:

  a root           a result link, or a generation link such as PROFILE-12-link
  a profile        every generation of it but the current one and the ones a
                   link in gcroots pins
  a directory      every root in it, such as the ones of a project
  a store path     every root that keeps it

Without a TARGET, list what each root holds. Nothing is deleted without
--delete.

  --delete           remove the roots, the store paths only they kept, and the
                     unused ones that refer to those
  --include-current  let --delete give up the current generation of a profile
                     outside the store's and the user's profile directories
  --include-system   let --delete remove links in the store's gcroots directory
                     and the generations they pin, indirect roots no
                     gcroots/auto link names, links another user owns outside
                     the state directory, and, as root, ones outside root's home
  --all              do not shorten lists
  --json             print JSON";

/// How many entries a list has without `--all`.
const SHORT: usize = 10;

/// A store with its roots and what they keep.
pub(super) struct View {
	store: std::rc::Rc<dyn Store>,
	/// Whether this process looks for the roots itself, not a daemon.
	local: bool,
	pub(super) graph: Graph,
	pub(super) roots: Vec<Root>,
	alive: PathSet,
	real_store: PathBuf,
	state_dir: PathBuf,
	/// `keep-outputs` and `keep-derivations` as this process read them.
	keep: (bool, bool),
}

impl View {
	pub(super) fn open(args: &Arguments) -> Result<Self, Failure> {
		let parsed = &args.parsed;
		let uri = crate::store::store_uri(parsed.value("store"), &parsed.settings);
		if noxi_store::local_overlay::is_overlay(&uri) {
			return Err(Failure::Error(
				"roots and sizes of an overlay store are not supported: deleting there also depends on the lower store".into(),
			));
		}
		let opened = super::super::command_store::open(parsed)?;
		let (real_store, state_dir) = super::locations(&opened);
		let store = opened.store;
		let mut log = |message: &str| {
			nix_compat::log::logger::log(nix_compat::log::VerbosityLevel::Talkative, message)
		};
		let roots = liveness::classify(&store.find_roots(false, &mut log)?, &state_dir);
		let keep = (
			parsed.settings.get_bool("keep-outputs", false),
			parsed.settings.get_bool("keep-derivations", true),
		);
		let graph = Graph::load(store.as_ref(), keep.0, keep.1)?;
		let alive = graph.alive(roots.iter().map(|root| &root.path));
		Ok(Self {
			local: store.local_store().is_some(),
			store,
			graph,
			roots,
			alive,
			real_store,
			state_dir,
			keep,
		})
	}

	/// Processes whose use of store paths nobody looked at. A daemon does not
	/// say how many it could not inspect.
	fn uninspected(&self) -> Option<usize> {
		self.local.then(uninspected_processes)
	}

	/// A daemon collects with its own `keep-outputs` and `keep-derivations`,
	/// which a client cannot read.
	pub(super) fn keep_note(&self) -> Option<String> {
		(!self.local).then(|| {
			format!(
				"a daemon collects with its own keep-outputs and keep-derivations, which a client cannot read; this used the client's, keep-outputs = {} and keep-derivations = {}",
				self.keep.0, self.keep.1
			)
		})
	}

	/// The paths counted as kept by `roots` that a full collection may delete
	/// all the same.
	fn unsure<'a>(&self, roots: impl Iterator<Item = &'a Root> + Clone) -> usize {
		let paths = || roots.clone().map(|root| &root.path);
		self.graph
			.alive(paths())
			.minus(&self.graph.surely_alive(paths()))
			.len()
	}

	/// What limits every answer about what keeps a path.
	fn show_notes(&self, uninspected: Option<usize>) {
		match uninspected {
			Some(0) => {}
			Some(count) => say!(
				"note: {} could not be inspected; store paths only they use look unused here",
				plural(count, "process", "processes")
			),
			None => say!("note: a daemon does not say whether it could inspect every process"),
		}
		if let Some(note) = self.keep_note() {
			say!("note: {note}");
		}
	}

	fn keep_json(&self) -> Value {
		json!({
			"keepOutputs": self.keep.0,
			"keepDerivations": self.keep.1,
			"collectorMayDiffer": !self.local,
		})
	}

	fn protected(&self) -> BTreeSet<StorePath> {
		self.roots.iter().map(|root| root.path.clone()).collect()
	}
}

/// What a process does with a store path, from the `/proc` file it is in.
fn process_use(using: &str) -> String {
	match using.split_once('/').unwrap_or((using, "")) {
		("exe", _) => "its executable".into(),
		("cwd", _) => "its working directory".into(),
		("maps", _) => "a mapped file".into(),
		("environ", _) => "its environment".into(),
		("fd", number) => format!("open file {number}"),
		_ => using.into(),
	}
}

fn process_name(pid: u32) -> String {
	if pid == std::process::id() {
		return "this command".into();
	}
	fs::read_to_string(format!("/proc/{pid}/comm"))
		.map(|name| name.trim_end().to_owned())
		.unwrap_or_else(|_| "whose name cannot be read".into())
}

fn describe(root: &Root) -> String {
	match &root.kind {
		RootKind::Generation {
			number, current, ..
		} => format!(
			"{} (generation {number}{})",
			root.source,
			if *current { ", current" } else { "" }
		),
		RootKind::Direct { through: None } => {
			format!("{} (root in the state directory)", root.source)
		}
		RootKind::Direct {
			through: Some(through),
		} => format!(
			"{} -> {} (root in the state directory)",
			root.source,
			through.display()
		),
		RootKind::Indirect { .. } => format!("{} (indirect root)", root.source),
		RootKind::Process { pid, using } => format!(
			"process {pid} ({}), through {}",
			process_name(*pid),
			process_use(using)
		),
		RootKind::Kernel => format!("{} (kernel setting)", root.source),
		RootKind::Temporary { pid: Some(pid) } => {
			format!(
				"process {pid} ({}), as a temporary root",
				process_name(*pid)
			)
		}
		RootKind::Temporary { pid: None } => "a temporary root".into(),
		RootKind::Hidden => "a root the daemon does not name to this user".into(),
	}
}

fn root_json(root: &Root) -> Value {
	let mut value = json!({
		"source": root.source,
		"path": root.path.to_absolute_path(),
	});
	let (kind, extra) = match &root.kind {
		RootKind::Generation {
			profile,
			number,
			current,
		} => (
			"generation",
			json!({"profile": profile, "generation": number, "current": current}),
		),
		RootKind::Direct { through } => ("direct", json!({"through": through})),
		RootKind::Indirect { registered } => ("indirect", json!({"registered": registered})),
		RootKind::Process { pid, using } => (
			"process",
			json!({"pid": pid, "name": process_name(*pid), "using": using}),
		),
		RootKind::Kernel => ("kernel", json!({})),
		RootKind::Temporary { pid } => ("temporary", json!({"pid": pid})),
		RootKind::Hidden => ("hidden", json!({})),
	};
	value["kind"] = kind.into();
	for (key, field) in extra.as_object().into_iter().flatten() {
		value[key] = field.clone();
	}
	value
}

fn show_unsure(count: usize) {
	if count > 0 {
		say!(
			"note: {} counted as kept here may go in a full collection, by the order in which it reads the store directory",
			plural(count, "store path", "store paths")
		);
	}
}

fn edge_words(edge: Edge) -> &'static str {
	match edge {
		Edge::PossibleDeriver => {
			"has the deriver (keep-derivations, but a full collection may delete it, by the order in which it reads the store directory)"
		}
		Edge::PossibleOutput => {
			"was built to (keep-outputs, but a full collection may delete it, by the order in which it reads the store directory)"
		}
		Edge::Reference => "refers to",
		Edge::Deriver => "has the deriver (keep-derivations)",
		Edge::Output => "has the output (keep-outputs)",
	}
}

fn edge_name(edge: Edge) -> &'static str {
	match edge {
		Edge::Reference => "reference",
		Edge::Deriver | Edge::PossibleDeriver => "deriver",
		Edge::Output | Edge::PossibleOutput => "output",
	}
}

pub(super) fn why_alive(args: Arguments) -> Result<ExitCode, Failure> {
	if args.parsed.operands.is_empty() {
		return Err(Failure::Usage(
			"store why-alive needs at least one store path".into(),
		));
	}
	let cwd = std::env::current_dir()?;
	let targets = args
		.parsed
		.operands
		.iter()
		.map(|operand| crate::paths::follow_links_to_store_path(&cwd, operand))
		.collect::<Result<Vec<_>, _>>()?;
	let view = View::open(&args)?;
	let uninspected = view.uninspected();
	let mut reports = Vec::new();
	for (index, target) in targets.iter().enumerate() {
		let node = view.graph.node(target).ok_or_else(|| {
			Failure::Error(format!("path '{}' is not valid", target.to_absolute_path()))
		})?;
		let ways = view.graph.ways_to(node);
		let mut keepers: Vec<_> = view
			.roots
			.iter()
			.filter_map(|root| Some((ways.from(&root.path)?, root)))
			.collect();
		let sure = |way: &[(Edge, &StorePath)]| way.iter().all(|(edge, _)| edge.certain());
		keepers.sort_by_key(|(way, root)| (!sure(way), way.len(), *root));
		let certain = keepers.iter().any(|(way, _)| sure(way));
		if args.has("json") {
			reports.push(json!({
				"path": target.to_absolute_path(),
				"alive": !keepers.is_empty(),
				"dependsOnOrder": !keepers.is_empty() && !certain,
				"roots": keepers.iter().map(|(way, root)| {
					let mut value = root_json(root);
					value["chain"] = way.iter().map(|(edge, path)| {
						let mut step = json!({
							"edge": edge_name(*edge),
							"path": path.to_absolute_path(),
						});
						if !edge.certain() {
							step["dependsOnOrder"] = true.into();
						}
						step
					}).collect();
					value
				}).collect::<Vec<_>>(),
			}));
			continue;
		}
		if index > 0 {
			println!();
		}
		let name = target.to_absolute_path();
		if keepers.is_empty() {
			say!(
				"{name} is not kept by any root found here; a full collection that finds none either deletes it"
			);
			continue;
		}
		println!(
			"{name} {} kept by {}",
			if certain { "is" } else { "may be" },
			plural(keepers.len(), "root", "roots")
		);
		let shown = if args.has("all") {
			keepers.len()
		} else {
			SHORT
		};
		for (way, root) in keepers.iter().take(shown) {
			println!();
			say!("{}", describe(root));
			println!("  {}", root.path.to_absolute_path());
			for (edge, path) in way {
				println!("  {} {}", edge_words(*edge), path.to_absolute_path());
			}
		}
		if keepers.len() > shown {
			println!(
				"\nand {} further away (--all shows them)",
				plural(keepers.len() - shown, "root", "roots")
			);
		}
	}
	if args.has("json") {
		print_json(
			&args.parsed,
			&json!({"paths": reports, "uninspectedProcesses": uninspected, "keepSettings": view.keep_json()}),
		)?;
	} else {
		view.show_notes(uninspected);
	}
	Ok(ExitCode::SUCCESS)
}

/// The links that name `root`: its own, and the one a link in the state
/// directory points at.
fn links(root: &Root) -> impl Iterator<Item = &Path> {
	let through = match &root.kind {
		RootKind::Direct {
			through: Some(through),
		} => Some(through.as_path()),
		_ => None,
	};
	root.link().into_iter().chain(through)
}

/// The links in the state directory that name the link of `root` as well, and
/// so pin it.
fn pins<'a>(view: &'a View, root: &'a Root) -> impl Iterator<Item = &'a Root> {
	let link = root.link().map(resolved);
	view.roots.iter().filter(move |pin| {
		matches!(&pin.kind, RootKind::Direct { through: Some(through) } if Some(resolved(through)) == link)
	})
}

/// The roots `target` names, as indices into `view.roots`. Generations of a
/// profile that are left out because they are pinned go to `pinned`, unless
/// `system` includes them with their pins.
fn select(
	view: &View,
	target: &str,
	system: bool,
	pinned: &mut BTreeSet<usize>,
) -> Result<BTreeSet<usize>, Failure> {
	let path = crate::instantiate::absolute_path(&std::env::current_dir()?, Path::new(target));
	let choose = |test: &dyn Fn(&Root) -> bool| -> BTreeSet<usize> {
		view.roots
			.iter()
			.enumerate()
			.filter(|(_, root)| test(root))
			.map(|(index, _)| index)
			.collect()
	};
	if path.starts_with(store_dir()) {
		let store_path = crate::paths::follow_links_to_store_path(Path::new("/"), target)?;
		let node = view
			.graph
			.node(&store_path)
			.ok_or_else(|| Failure::Error(format!("path '{target}' is not valid")))?;
		let ways = view.graph.ways_to(node);
		let keepers = choose(&|root| ways.from(&root.path).is_some());
		if keepers.is_empty() {
			return Err(Failure::Error(format!(
				"no root found here keeps '{target}'; a full collection that finds none either deletes it"
			)));
		}
		return Ok(keepers);
	}
	let link = resolved(&path);
	let same = choose(&|root| links(root).any(|root| resolved(root) == link));
	if !same.is_empty() {
		return Ok(same);
	}
	let metadata = fs::symlink_metadata(&path)
		.map_err(|e| Failure::Error(format!("cannot read '{}': {e}", path.display())))?;
	if metadata.is_symlink() {
		let (generations, current) = profiles::find_generations(&path)?;
		if current.is_some() {
			let old = choose(
				&|root| matches!(&root.kind, RootKind::Generation { profile, current: false, .. } if resolved(profile) == link),
			);
			if old.is_empty() {
				return Err(Failure::Error(format!(
					"profile '{}' has {} and no older one to give up",
					path.display(),
					if generations.len() == 1 {
						"only its current generation"
					} else {
						"no generation that is a root besides the current one"
					}
				)));
			}
			let (kept, mut old): (BTreeSet<usize>, BTreeSet<usize>) = old
				.into_iter()
				.partition(|index| pins(view, &view.roots[*index]).next().is_some());
			if system {
				old.extend(choose(&|root| {
					kept.iter()
						.flat_map(|index| pins(view, &view.roots[*index]))
						.any(|pin| pin == root)
				}));
				old.extend(kept);
			} else if old.is_empty() {
				return Err(Failure::Error(format!(
					"{}; name a generation to see what giving it up frees",
					pinned_note(view, &kept)
				)));
			} else {
				pinned.extend(kept);
			}
			return Ok(old);
		}
	}
	if let Ok(directory) = fs::canonicalize(&path)
		&& directory.is_dir()
		&& !directory.starts_with(&view.real_store)
	{
		let inside = choose(&|root| links(root).any(|link| resolved(link).starts_with(&directory)));
		if inside.is_empty() {
			return Err(Failure::Error(format!(
				"no garbage collector root is in '{}'",
				path.display()
			)));
		}
		return Ok(inside);
	}
	Err(Failure::Error(format!(
		"'{}' is not a garbage collector root of this store",
		path.display()
	)))
}

/// Which generations are not given up with the others of their profile.
fn pinned_note(view: &View, kept: &BTreeSet<usize>) -> String {
	let kept: Vec<String> = kept
		.iter()
		.map(|index| {
			let root = &view.roots[*index];
			let by: Vec<&str> = pins(view, root).map(|pin| pin.source.as_str()).collect();
			format!("{}, which {} pins", describe(root), by.join(" and "))
		})
		.collect();
	format!("keeping {}", kept.join("; "))
}

/// The name a list shows for what holds a root: a process once, however many
/// paths it uses.
fn owner(root: &Root) -> String {
	match &root.kind {
		RootKind::Process { pid, .. } | RootKind::Temporary { pid: Some(pid) } => {
			format!("process {pid} ({})", process_name(*pid))
		}
		RootKind::Kernel => "kernel settings".into(),
		RootKind::Hidden => "roots the daemon does not name".into(),
		_ => describe(root),
	}
}

/// Roots grouped by [`owner`].
fn owners<'a>(roots: impl IntoIterator<Item = &'a Root>) -> BTreeMap<String, Vec<&'a Root>> {
	let mut owners: BTreeMap<String, Vec<&Root>> = BTreeMap::new();
	for root in roots {
		owners.entry(owner(root)).or_default().push(root);
	}
	owners
}

fn usage_json(paths: usize, usage: &Usage) -> Value {
	json!({
		"paths": paths,
		"contentBytes": usage.content,
		"freedBytes": usage.freed,
		"diskBytes": usage.disk,
		"retainedBytes": usage.retained(),
		"collectorReportedBytes": usage.reported,
	})
}

fn names(graph: &Graph, set: &PathSet) -> Vec<String> {
	set.iter()
		.map(|node| graph.path(node).to_string())
		.collect()
}

fn measured(
	view: &View,
	measure: &mut Measure,
	names: impl IntoIterator<Item = String>,
) -> Result<Usage, Failure> {
	let names: Vec<String> = names.into_iter().collect();
	measure
		.usage(names.iter().map(String::as_str))
		.map_err(|error| {
			Failure::Error(format!(
				"cannot measure files in '{}': {error}",
				view.real_store.display()
			))
		})
}

/// The paths that go with `exclusive`, which no other root keeps, and what
/// deleting both sets frees.
struct Doomed {
	paths: PathSet,
	usage: Usage,
	exclusive: Usage,
}

fn doomed(
	view: &View,
	measure: &mut Measure,
	dead: &DeadReferrers,
	exclusive: &PathSet,
) -> Result<Doomed, Failure> {
	let paths = dead.with(exclusive);
	let usage = measured(view, measure, names(&view.graph, &paths))?;
	Ok(Doomed {
		exclusive: if paths == *exclusive {
			usage
		} else {
			measured(view, measure, names(&view.graph, exclusive))?
		},
		paths,
		usage,
	})
}

/// The generations a selection gives up, by profile, and those that stay.
struct Rollback {
	profile: PathBuf,
	lost: Vec<(u64, i64, StorePath)>,
	remaining: Vec<u64>,
	current: Option<u64>,
}

fn rollbacks(selected: &[&Root]) -> Result<Vec<Rollback>, Failure> {
	let mut lost: BTreeMap<&Path, BTreeMap<u64, &Root>> = BTreeMap::new();
	for root in selected {
		if let RootKind::Generation {
			profile, number, ..
		} = &root.kind
		{
			lost.entry(profile).or_default().insert(*number, root);
		}
	}
	let mut rollbacks = Vec::new();
	for (profile, numbers) in lost {
		let (generations, current) = profiles::find_generations(profile)?;
		let (gone, remaining): (Vec<_>, Vec<_>) = generations
			.into_iter()
			.partition(|generation| numbers.contains_key(&generation.number));
		rollbacks.push(Rollback {
			profile: profile.to_owned(),
			lost: gone
				.iter()
				.map(|generation| {
					(
						generation.number,
						generation.creation_time,
						numbers[&generation.number].path.clone(),
					)
				})
				.collect(),
			remaining: remaining.iter().map(|g| g.number).collect(),
			current,
		});
	}
	Ok(rollbacks)
}

pub(super) fn reclaim(args: Arguments) -> Result<ExitCode, Failure> {
	for flag in ["include-current", "include-system"] {
		if args.has(flag) && !args.has("delete") {
			return Err(Failure::Usage(format!(
				"'--{flag}' only applies to '--delete'"
			)));
		}
	}
	if args.parsed.operands.is_empty() {
		if args.has("delete") {
			return Err(Failure::Usage(
				"store reclaim --delete needs a root, profile, directory or store path".into(),
			));
		}
		return overview(&args);
	}
	let view = View::open(&args)?;
	let (mut indices, mut pinned) = (BTreeSet::new(), BTreeSet::new());
	for target in &args.parsed.operands {
		indices.extend(select(
			&view,
			target,
			args.has("include-system"),
			&mut pinned,
		)?);
	}
	pinned.retain(|index| !indices.contains(index));
	let (mut selected, mut others) = (Vec::new(), Vec::new());
	for (index, root) in view.roots.iter().enumerate() {
		if indices.contains(&index) {
			selected.push(root);
		} else {
			others.push(root);
		}
	}
	let held = view.graph.alive(selected.iter().map(|root| &root.path));
	let still_alive = view.graph.alive(others.iter().map(|root| &root.path));
	let exclusive = held.minus(&still_alive);
	let shared = held.intersection(&still_alive);
	let mut measure = Measure::new(&view.real_store);
	let dead = view.graph.dead_referrers(&view.alive);
	let doomed = doomed(&view, &mut measure, &dead, &exclusive)?;
	let usage = doomed.usage;
	let protected = view.protected();
	let garbage = measure.garbage(&view.graph, &view.alive, &protected)?;
	let kept: BTreeSet<StorePath> = others.iter().map(|root| root.path.clone()).collect();
	let collected = measure.garbage(&view.graph, &still_alive, &kept)?;
	let garbage_usage = measured(&view, &mut measure, garbage.iter().cloned())?;
	let collected_usage = measured(&view, &mut measure, collected.iter().cloned())?;
	// Of what stays on disk, what only garbage that is left alone still links.
	let garbage_links = if usage.retained() == 0 {
		0
	} else {
		let deleted: BTreeSet<String> = names(&view.graph, &doomed.paths).into_iter().collect();
		let rest = measured(&view, &mut measure, collected.difference(&deleted).cloned())?;
		collected_usage
			.freed
			.saturating_sub(rest.freed)
			.saturating_sub(usage.freed)
			.min(usage.retained())
	};
	let mut sharers: Vec<(String, usize, u64)> = owners(others.iter().copied())
		.into_iter()
		.map(|(owner, roots)| {
			let common = view
				.graph
				.alive(roots.iter().map(|root| &root.path))
				.intersection(&shared);
			(owner, common.len(), view.graph.nar_size(&common))
		})
		.filter(|(_, paths, _)| *paths > 0)
		.collect();
	sharers.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
	let rollbacks = rollbacks(&selected)?;
	let uninspected = view.uninspected();
	let unsure = view.unsure(others.iter().copied());
	let stays = |path: &StorePath| {
		view.graph
			.node(path)
			.is_some_and(|node| still_alive.contains(node))
	};

	// What the figures promise comes only with a deletion that is not refused.
	let refusal = if view.store.collects_given_paths()? {
		refusal(
			&view,
			&selected,
			args.has("include-current"),
			args.has("include-system"),
		)
	} else {
		Some(
			"the daemon does not take a list of paths to delete, as one that is too old does not; remove the links and collect all garbage instead"
				.into(),
		)
	};
	if let Some(refusal) = refusal.as_ref().filter(|_| args.has("delete")) {
		return Err(Failure::Error(refusal.clone()));
	}
	let mut report = json!({
		"deleteRefused": refusal,
		"pinnedGenerations": pinned
			.iter()
			.map(|index| root_json(&view.roots[*index]))
			.collect::<Vec<_>>(),
		"roots": selected.iter().map(|root| root_json(root)).collect::<Vec<_>>(),
		"exclusive": usage_json(exclusive.len(), &doomed.exclusive),
		"deletes": usage_json(doomed.paths.len(), &usage),
		"shared": {
			"paths": shared.len(),
			"narBytes": view.graph.nar_size(&shared),
			"with": sharers.iter().map(|(owner, paths, bytes)| json!({
				"owner": owner, "paths": paths, "narBytes": bytes,
			})).collect::<Vec<_>>(),
		},
		"rollback": rollbacks.iter().map(|rollback| json!({
			"profile": rollback.profile,
			"lost": rollback.lost.iter().map(|(number, created, path)| json!({
				"generation": number,
				"created": created,
				"path": path.to_absolute_path(),
				"pathStays": stays(path),
			})).collect::<Vec<_>>(),
			"remaining": rollback.remaining,
			"current": rollback.current,
		})).collect::<Vec<_>>(),
		"garbageNow": usage_json(garbage.len(), &garbage_usage),
		"fullCollection": usage_json(collected.len(), &collected_usage),
		"dependOnOrder": unsure,
		"uninspectedProcesses": uninspected,
		"keepSettings": view.keep_json(),
	});
	for (field, set) in [("exclusive", &exclusive), ("deletes", &doomed.paths)] {
		// The graph numbers paths as the store lists them, which a daemon does
		// in another order.
		let paths: BTreeSet<String> = set
			.iter()
			.map(|node| view.graph.path(node).to_absolute_path())
			.collect();
		report[field]["storePaths"] = json!(paths);
	}
	report["deletes"]["retainedByGarbageBytes"] = garbage_links.into();

	if !args.has("json") {
		let shown = if args.has("all") { usize::MAX } else { SHORT };
		println!("Giving up {}:", plural(selected.len(), "root", "roots"));
		print_list(
			selected
				.iter()
				.map(|root| format!("{}: {}", describe(root), root.path.to_absolute_path())),
			shown,
		);
		println!(
			"\nNo other root found here keeps {}, {} of files.",
			plural(exclusive.len(), "store path", "store paths"),
			size(doomed.exclusive.content)
		);
		let referrers = doomed.paths.minus(&exclusive);
		if !referrers.is_empty() {
			println!(
				"{} that nothing keeps {} to them and {} with them:",
				plural(referrers.len(), "store path", "store paths"),
				if referrers.len() == 1 {
					"refers"
				} else {
					"refer"
				},
				if referrers.len() == 1 { "goes" } else { "go" }
			);
			let referrers: BTreeSet<String> = referrers
				.iter()
				.map(|node| view.graph.path(node).to_absolute_path())
				.collect();
			print_list(referrers.into_iter(), shown);
		}
		println!(
			"Deleting {} frees {} ({} of disk blocks).",
			plural(doomed.paths.len(), "store path", "store paths"),
			size(usage.freed),
			size(usage.disk)
		);
		if garbage_links > 0 {
			println!(
				"{} stays on disk, hard-linked from garbage that is left alone.",
				size(garbage_links)
			);
		}
		if usage.retained() > garbage_links {
			println!(
				"{} stays on disk, hard-linked from paths that are kept or from outside the store.",
				size(usage.retained() - garbage_links)
			);
		}
		if shared.is_empty() {
			println!("No other root found here keeps any of what it keeps.");
		} else {
			println!(
				"\n{} of {} (NAR size) stay, also kept by:",
				plural(shared.len(), "store path", "store paths"),
				size(view.graph.nar_size(&shared))
			);
			print_list(
				sharers.iter().map(|(owner, paths, bytes)| {
					format!(
						"{owner}: {}, {}",
						plural(*paths, "path", "paths"),
						size(*bytes)
					)
				}),
				shown,
			);
		}
		for rollback in &rollbacks {
			println!();
			say!(
				"Generations that {} can no longer be switched to:",
				rollback.profile.display()
			);
			print_list(
				rollback.lost.iter().map(|(number, created, path)| {
					format!(
						"{number}, created {}: {}{}",
						local_time(*created),
						path.to_absolute_path(),
						if stays(path) {
							", which other roots keep"
						} else {
							""
						}
					)
				}),
				shown,
			);
			println!(
				"  Remaining: {}",
				if rollback.remaining.is_empty() {
					"none".into()
				} else {
					rollback
						.remaining
						.iter()
						.map(|number| {
							if Some(*number) == rollback.current {
								format!("{number} (current)")
							} else {
								number.to_string()
							}
						})
						.collect::<Vec<_>>()
						.join(", ")
				}
			);
		}
		println!(
			"\nWith the roots found here, a full collection afterwards would delete {} and report {} freed; {} of them {} garbage already.",
			plural(collected.len(), "store path", "store paths"),
			size(collected_usage.reported),
			garbage.len(),
			if garbage.len() == 1 { "is" } else { "are" }
		);
		if !pinned.is_empty() {
			say!("note: {}", pinned_note(&view, &pinned));
		}
		if let Some(refusal) = &refusal {
			say!("note: --delete alone does not do this: {refusal}");
		}
		view.show_notes(uninspected);
		show_unsure(unsure);
	}
	if args.has("delete") {
		let deleted = delete(&view, &selected, &doomed.paths)?;
		let mut left = BTreeSet::new();
		for node in doomed.paths.iter() {
			let path = view.graph.path(node);
			let name = path.to_absolute_path();
			if !deleted.paths.contains(&name) && view.store.is_valid_path(path)? {
				left.insert(name);
			}
		}
		report["deleted"] = json!({
			"left": left,
			"paths": deleted.paths,
			"collectorReportedBytes": deleted.bytes_freed,
		});
		if !args.has("json") {
			println!(
				"\n{} deleted, {} freed as the collector counts it",
				plural(deleted.paths.len(), "store path", "store paths"),
				size(deleted.bytes_freed)
			);
			if !left.is_empty() {
				println!(
					"The collector left {} of the store paths above, which something keeps that this did not count, such as a newer root{}:",
					left.len(),
					if view.local {
						""
					} else {
						" or the settings of the daemon"
					}
				);
				let shown = if args.has("all") { usize::MAX } else { SHORT };
				print_list(left.into_iter(), shown);
			}
		}
	}
	if args.has("json") {
		print_json(&args.parsed, &report)?;
	}
	Ok(ExitCode::SUCCESS)
}

fn print_list(lines: impl ExactSizeIterator<Item = String>, shown: usize) {
	let count = lines.len();
	for line in lines.take(shown) {
		say!("  {line}");
	}
	if count > shown {
		println!("  and {} more (--all shows them)", count - shown);
	}
}

/// The home directory the user database gives `uid`.
fn home_of(uid: u32) -> Option<PathBuf> {
	let mut buffer = vec![0; 4096];
	// SAFETY: `passwd` is plain data that getpwuid_r fills in.
	let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
	let mut found = std::ptr::null_mut();
	// SAFETY: the buffer has the length given and outlives `entry`.
	let status = unsafe {
		libc::getpwuid_r(
			uid,
			&mut entry,
			buffer.as_mut_ptr(),
			buffer.len(),
			&mut found,
		)
	};
	if status != 0 || found.is_null() || entry.pw_dir.is_null() {
		return None;
	}
	// SAFETY: getpwuid_r points it at a string in the buffer.
	let home = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
	Some(PathBuf::from(std::ffi::OsStr::from_bytes(home.to_bytes())))
}

/// Whether `profile` is one that somebody's environment comes from: one of
/// the store, one in the `nix/profiles` of any user, or the one the
/// `~/.nix-profile` of this user or of `owner` leads to.
fn in_use(view: &View, profile: &Path, owner: Option<u32>) -> bool {
	let profile = resolved(profile);
	let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
	if profile.starts_with(real(&view.state_dir)) || profile.starts_with(&view.state_dir) {
		return true;
	}
	let directory = profile.parent().unwrap_or(Path::new("/"));
	if directory
		.ancestors()
		.any(|directory| directory.ends_with("nix/profiles"))
	{
		return true;
	}
	let variable = |name: &str| std::env::var_os(name).map(PathBuf::from);
	let mut links = Vec::new();
	for state in [
		variable("NIX_STATE_HOME"),
		variable("XDG_STATE_HOME").map(|state| state.join("nix")),
	]
	.into_iter()
	.flatten()
	{
		if profile.starts_with(real(&state)) {
			return true;
		}
		links.push(state.join("profile"));
	}
	for home in [Some(profiles::home_dir()), owner.and_then(home_of)]
		.into_iter()
		.flatten()
	{
		links.push(home.join(".nix-profile"));
		links.push(home.join(".local/state/nix/profile"));
	}
	links.into_iter().any(|mut link| {
		// A link may lead there through others.
		for _ in 0..16 {
			link = resolved(&link);
			if link == profile {
				return true;
			}
			let Ok(target) = fs::read_link(&link) else {
				return false;
			};
			link = link.parent().unwrap_or(Path::new("/")).join(target);
		}
		false
	})
}

/// Why the link of a root cannot be looked at any more, if that is so. No flag
/// helps then.
fn vanished(link: &Path) -> Option<String> {
	let error = fs::symlink_metadata(link).err()?;
	Some(if error.kind() == std::io::ErrorKind::NotFound {
		"its link is gone, so another command removed it meanwhile; run this again to see what is left".into()
	} else {
		format!("its link cannot be read: {error}")
	})
}

/// Why `--delete` cannot or must not remove a root of `selected`, if there is
/// one.
fn refusal(view: &View, selected: &[&Root], current: bool, system: bool) -> Option<String> {
	let home = profiles::home_dir();
	let home = fs::canonicalize(&home).unwrap_or(home);
	// SAFETY: geteuid cannot fail.
	let uid = unsafe { libc::geteuid() };
	// Links outside the state directory belong to whoever made them.
	let foreign = |link: &Path| match fs::symlink_metadata(link) {
		Ok(metadata) if metadata.uid() != uid => Some("another user owns it"),
		Ok(_) if uid == 0 && !resolved(link).starts_with(&home) => {
			Some("it is not in the home directory of root, which runs this")
		}
		// `vanished` says why there is no metadata.
		_ => None,
	};
	for root in selected {
		let Some(link) = root.link() else {
			return Some(format!(
				"cannot give up {}: it is not a link that can be removed",
				describe(root)
			));
		};
		if let Some(reason) = vanished(link) {
			return Some(format!("cannot remove {}: {reason}", describe(root)));
		}
		let reason = match &root.kind {
			RootKind::Generation {
				profile,
				current: true,
				..
			} if in_use(
				view,
				profile,
				fs::symlink_metadata(link).ok().map(|link| link.uid()),
			) =>
			{
				return Some(format!(
					"refusing to remove {}: switch the profile to another generation first",
					describe(root)
				));
			}
			RootKind::Generation { current: true, .. } if !current => {
				return Some(format!(
					"refusing to remove {}: add --include-current to give up the profile's current generation as well",
					describe(root)
				));
			}
			_ if system => None,
			RootKind::Generation { profile, .. } => {
				if let Some(pin) = pins(view, root).next() {
					return Some(format!(
						"refusing to remove {}: {} pins it; add --include-system to remove both",
						describe(root),
						pin.source
					));
				}
				if profile.starts_with(&view.state_dir) {
					None
				} else {
					foreign(link)
				}
			}
			RootKind::Direct {
				through: Some(through),
			} if link.starts_with(view.state_dir.join("gcroots/auto")) => {
				// A link that is only registered there is an indirect root.
				let pins: Vec<String> = view
					.roots
					.iter()
					.filter(|pin| {
						pin.source != root.source
							&& matches!(&pin.kind, RootKind::Direct { through: Some(other) } if resolved(other) == resolved(through))
					})
					.map(|pin| pin.source.clone())
					.collect();
				return Some(format!(
					"refusing to remove {}: {} the same link; add --include-system to remove it anyway",
					describe(root),
					match pins.as_slice() {
						[] => "it is not the only root that names".to_owned(),
						[pin] => format!("{pin} names"),
						pins => format!("{} name", pins.join(" and ")),
					}
				));
			}
			RootKind::Direct { .. } => Some("it is a root of the store itself"),
			RootKind::Indirect { registered: false } => {
				Some("no link in gcroots/auto names it, as one does for a link a build made")
			}
			RootKind::Indirect { .. } => foreign(link),
			_ => unreachable!("only links get here"),
		};
		if let Some(reason) = reason {
			return Some(format!(
				"refusing to remove {}: {reason}; add --include-system to remove it anyway",
				describe(root)
			));
		}
	}
	None
}

/// Why this process cannot remove `link`, if it cannot.
fn unremovable(link: &Path) -> Option<String> {
	let parent = link.parent().unwrap_or(Path::new("/"));
	let c_parent = std::ffi::CString::new(parent.as_os_str().as_bytes()).ok()?;
	// SAFETY: the path is a valid C string.
	let writable = unsafe {
		libc::faccessat(
			libc::AT_FDCWD,
			c_parent.as_ptr(),
			libc::W_OK,
			libc::AT_EACCESS,
		)
	} == 0;
	if !writable {
		return Some(format!("'{}' is not writable", parent.display()));
	}
	// In a sticky directory only the owners of the link and the directory may.
	// SAFETY: geteuid cannot fail.
	let uid = unsafe { libc::geteuid() };
	let directory = fs::metadata(parent).ok()?;
	let owner = fs::symlink_metadata(link).ok()?.uid();
	(directory.mode() & libc::S_ISVTX != 0 && uid != 0 && owner != uid && directory.uid() != uid)
		.then(|| {
			format!(
				"'{}' is sticky and another user owns '{}'",
				parent.display(),
				link.display()
			)
		})
}

/// Remove `link`, which another command may have done in this moment.
fn unlink(link: &Path) -> Result<(), Failure> {
	match fs::remove_file(link) {
		Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(Failure::Error(format!(
			"cannot remove '{}': {error}; roots named above as removed are gone, and no store path was deleted",
			link.display()
		))),
		_ => Ok(()),
	}
}

/// Remove the selected links and collect `doomed`. Every link is checked
/// before the first one is removed.
fn delete(
	view: &View,
	selected: &[&Root],
	doomed: &PathSet,
) -> Result<noxi_store::gc::GcResults, Failure> {
	// A profile may lose several generations, and be named by several paths.
	let locked: BTreeSet<PathBuf> = selected
		.iter()
		.filter_map(|root| match &root.kind {
			RootKind::Generation { profile, .. } => Some(resolved(profile)),
			_ => None,
		})
		.collect();
	let locks = profiles::lock_profiles(&locked)?;
	for root in selected {
		let link = root.link().expect("checked before");
		if let RootKind::Generation {
			profile, current, ..
		} = &root.kind
		{
			let is_current =
				fs::read_link(profile).is_ok_and(|target| target.file_name() == link.file_name());
			if is_current != *current {
				return Err(Failure::Error(format!(
					"profile '{}' switched generations meanwhile; nothing was removed",
					profile.display()
				)));
			}
		}
		if let Some(reason) = vanished(link).or_else(|| unremovable(link)) {
			return Err(Failure::Error(format!(
				"cannot remove '{}': {reason}; nothing was removed",
				link.display()
			)));
		}
		// The collector takes a file in `gcroots` by its name.
		if fs::symlink_metadata(link).is_ok_and(|link| link.is_file()) {
			if link.file_name() != Some(std::ffi::OsStr::new(&root.path.to_string())) {
				return Err(Failure::Error(format!(
					"'{}' is a file now; nothing was removed",
					link.display()
				)));
			}
			continue;
		}
		// The link may have been replaced since the roots were read. A link in
		// `gcroots` may point at the link to the store.
		let read = |link: &Path| {
			fs::read_link(link).map_err(|error| {
				Failure::Error(format!(
					"cannot read the link '{}': {error}; nothing was removed",
					link.display()
				))
			})
		};
		let mut target = read(link)?;
		if let RootKind::Direct {
			through: Some(through),
		} = &root.kind
		{
			let named =
				crate::instantiate::absolute_path(link.parent().unwrap_or(Path::new("/")), &target);
			if resolved(&named) != resolved(through) {
				return Err(Failure::Error(format!(
					"'{}' points to '{}' now; nothing was removed",
					link.display(),
					target.display()
				)));
			}
			target = read(through)?;
		}
		if StorePath::from_absolute_path_full(&target)
			.ok()
			.is_none_or(|(path, _)| path != root.path)
		{
			return Err(Failure::Error(format!(
				"'{}' points to '{}' now; nothing was removed",
				link.display(),
				target.display()
			)));
		}
	}
	let mut removed = BTreeSet::new();
	for root in selected {
		let link = root.link().expect("checked before");
		// The collector may know one link by two paths.
		if !removed.insert(resolved(link)) {
			continue;
		}
		unlink(link)?;
		if let RootKind::Generation {
			profile,
			current: true,
			..
		} = &root.kind
		{
			unlink(profile)?;
		}
		nix_compat::log::logger::log(
			nix_compat::log::VerbosityLevel::Notice,
			&format!("removed '{}'", link.display()),
		);
	}
	drop(locks);
	collect(view, doomed).map_err(|error| {
		Failure::Error(format!(
			"the roots were removed, but deleting the store paths they kept failed, and some of those may be left, which `noxi store gc` deletes with all other garbage: {error}"
		))
	})
}

/// Delete `doomed`. The collector looks for roots again and keeps whatever is
/// alive by then, with the keep settings it has.
fn collect(view: &View, doomed: &PathSet) -> noxi_store::Result<noxi_store::gc::GcResults> {
	let mut log = |message: &str| {
		nix_compat::log::logger::log(nix_compat::log::VerbosityLevel::Talkative, message)
	};
	let mut paths: BTreeSet<StorePath> = doomed
		.iter()
		.map(|node| view.graph.path(node).clone())
		.collect();
	if !view.local {
		// Only a daemon of noxi follows its keep settings when it is given
		// paths. Every daemon does when it lists all that is dead.
		let dead = view
			.store
			.collect_garbage(&GcOptions::new(GcAction::ReturnDead), &mut log)?;
		paths.retain(|path| dead.paths.contains(&path.to_absolute_path()));
	}
	let mut options = GcOptions::new(GcAction::DeleteDead);
	options.paths = Some(paths);
	(options.keep_outputs, options.keep_derivations) = view.keep;
	options.follow_keep = true;
	view.store.collect_garbage(&options, &mut log)
}

/// What each root holds.
fn overview(args: &Arguments) -> Result<ExitCode, Failure> {
	let view = View::open(args)?;
	let owners = owners(&view.roots);
	// The owners that keep each path: none, one, or more than one.
	let (mut once, mut twice) = (view.graph.empty(), view.graph.empty());
	let mut held = Vec::new();
	for roots in owners.values() {
		let alive = view.graph.alive(roots.iter().map(|root| &root.path));
		twice.union(&once.intersection(&alive));
		once.union(&alive);
		held.push(alive);
	}
	let mut measure = Measure::new(&view.real_store);
	let dead = view.graph.dead_referrers(&view.alive);
	let mut rows = Vec::new();
	for ((owner, roots), alive) in owners.iter().zip(&held) {
		let exclusive = alive.minus(&twice);
		let shared = alive.intersection(&twice);
		let doomed = doomed(&view, &mut measure, &dead, &exclusive)?;
		rows.push((
			owner,
			roots,
			exclusive.len(),
			doomed,
			view.graph.nar_size(&shared),
		));
	}
	rows.sort_by(|a, b| (b.3.usage.freed.cmp(&a.3.usage.freed)).then_with(|| a.0.cmp(b.0)));

	// Old generations and projects usually hold more together than one by one.
	let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
	for (index, root) in view.roots.iter().enumerate() {
		if let RootKind::Generation {
			profile,
			current: false,
			..
		} = &root.kind
		{
			groups
				.entry(format!("old generations of {}", profile.display()))
				.or_default()
				.push(index);
		} else if let Some(project) = root.project() {
			groups
				.entry(format!("roots in {}", project.display()))
				.or_default()
				.push(index);
		}
	}
	let mut together = Vec::new();
	for (name, indices) in groups {
		if indices.len() < 2 {
			continue;
		}
		let (inside, outside): (Vec<_>, Vec<_>) = view
			.roots
			.iter()
			.enumerate()
			.partition(|(index, _)| indices.contains(index));
		let exclusive = view
			.graph
			.alive(inside.iter().map(|(_, root)| &root.path))
			.minus(&view.graph.alive(outside.iter().map(|(_, root)| &root.path)));
		let doomed = doomed(&view, &mut measure, &dead, &exclusive)?;
		together.push((name, indices.len(), exclusive.len(), doomed));
	}
	together.sort_by(|a, b| (b.3.usage.freed.cmp(&a.3.usage.freed)).then_with(|| a.0.cmp(&b.0)));

	let garbage = measure.garbage(&view.graph, &view.alive, &view.protected())?;
	let garbage_usage = measured(&view, &mut measure, garbage.iter().cloned())?;
	let uninspected = view.uninspected();
	let unsure = view.unsure(view.roots.iter());
	if args.has("json") {
		let value = json!({
			"owners": rows.iter().map(|(owner, roots, paths, doomed, shared)| json!({
				"owner": owner,
				"roots": roots.iter().map(|root| root_json(root)).collect::<Vec<_>>(),
				"exclusive": usage_json(*paths, &doomed.exclusive),
				"deletes": usage_json(doomed.paths.len(), &doomed.usage),
				"sharedNarBytes": shared,
			})).collect::<Vec<_>>(),
			"groups": together.iter().map(|(name, roots, paths, doomed)| json!({
				"group": name,
				"roots": roots,
				"exclusive": usage_json(*paths, &doomed.exclusive),
				"deletes": usage_json(doomed.paths.len(), &doomed.usage),
			})).collect::<Vec<_>>(),
			"dependOnOrder": unsure,
			"garbageNow": usage_json(garbage.len(), &garbage_usage),
			"uninspectedProcesses": uninspected,
			"keepSettings": view.keep_json(),
		});
		print_json(&args.parsed, &value)?;
		return Ok(ExitCode::SUCCESS);
	}
	let shown = if args.has("all") {
		usize::MAX
	} else {
		2 * SHORT
	};
	println!("Freed by giving up one root, and what it shares with others (NAR size):");
	print_list(
		rows.iter().map(|(owner, _, _, doomed, shared)| {
			format!(
				"{:>10}  {:>10}  {owner}",
				size(doomed.usage.freed),
				size(*shared)
			)
		}),
		shown,
	);
	if !together.is_empty() {
		println!("\nFreed by giving up several roots together:");
		print_list(
			together.iter().map(|(name, roots, _, doomed)| {
				format!("{:>10}  {roots} {name}", size(doomed.usage.freed))
			}),
			shown,
		);
	}
	println!(
		"\nGarbage already: {}, {}",
		plural(garbage.len(), "store path", "store paths"),
		size(garbage_usage.freed)
	);
	view.show_notes(uninspected);
	show_unsure(unsure);
	Ok(ExitCode::SUCCESS)
}
