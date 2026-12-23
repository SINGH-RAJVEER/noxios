//! Why a system is built here instead of downloaded, before it is built.
//!
//! Two questions are answered for each derivation that will be built. Why
//! is it not substituted: every configured cache is asked for its outputs
//! and the answers are kept apart, where the planner only sees that nothing
//! offers them. And why is it needed at all: the derivation graph is walked
//! next to the one the running system was built from, down to the nearest
//! input that differs. Builds that only follow from another one are grouped
//! under it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;

use bstr::ByteSlice;
use nix_compat::narinfo::VerifyingKey;
use nix_compat::nixcpp::settings::Settings;
use nix_compat::store_path::StorePath;
use noxi_build::options::{DerivationOptions, structured_attrs};
use noxi_commands::user_env::DrvName;
use noxi_events::status::plural;
use noxi_glue::fetch::without_credentials;
use noxi_store::binary_cache::{BinaryCache, TransferSettings};
use noxi_store::{DerivedPath, LocalStoreConfig, Missing, Store, ValidPathInfo};
use serde_json::{Value, json};

use crate::origin::{OptionSource, Origin};
use crate::progress::short_name;

// Substitution.

/// What one cache says about the outputs of a derivation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Answer {
	/// It has them all, and they can be used.
	Available,
	/// It does not have them all.
	Absent,
	/// It has them, but no trusted key signed them.
	Untrusted,
	/// It could not be asked, for this reason.
	Unreachable(String),
}

/// Why a derivation is not substituted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
	/// `allowSubstitutes = false`: no cache is asked.
	NotAllowed,
	/// `substitute = false`.
	Disabled,
	/// `substituters` is empty.
	NoSubstituter,
	/// Its output path is only known once it is built.
	UnknownOutput,
	/// What each cache answered, in the order they are asked.
	Caches(Vec<(String, Answer)>),
}

impl Unavailable {
	fn text(&self) -> String {
		let caches = match self {
			Unavailable::NotAllowed => {
				return "always built locally (allowSubstitutes is off)".to_owned();
			}
			Unavailable::Disabled => return "substitution is turned off".to_owned(),
			Unavailable::NoSubstituter => return "no substituter is configured".to_owned(),
			Unavailable::UnknownOutput => {
				return "its output path is not known before it is built".to_owned();
			}
			Unavailable::Caches(caches) => caches,
		};
		let mut parts = Vec::new();
		let named = |wanted: fn(&Answer) -> bool| -> Vec<&str> {
			caches
				.iter()
				.filter(|(_, answer)| wanted(answer))
				.map(|(uri, _)| uri.as_str())
				.collect()
		};
		for (uris, text) in [
			(named(|a| *a == Answer::Absent), "not in"),
			(
				named(|a| *a == Answer::Untrusted),
				"not signed by a trusted key in",
			),
			(
				named(|a| matches!(a, Answer::Unreachable(_))),
				"unreachable:",
			),
			(named(|a| *a == Answer::Available), "available in"),
		] {
			if !uris.is_empty() {
				parts.push(format!("{text} {}", uris.join(", ")));
			}
		}
		parts.join("; ")
	}

	fn json(&self) -> Value {
		let kind = match self {
			Unavailable::NotAllowed => "not-allowed",
			Unavailable::Disabled => "disabled",
			Unavailable::NoSubstituter => "no-substituter",
			Unavailable::UnknownOutput => "unknown-output",
			Unavailable::Caches(_) => "caches",
		};
		let caches: Vec<Value> = match self {
			Unavailable::Caches(caches) => caches
				.iter()
				.map(|(uri, answer)| {
					let (answer, error) = match answer {
						Answer::Available => ("available", None),
						Answer::Absent => ("absent", None),
						Answer::Untrusted => ("untrusted", None),
						Answer::Unreachable(error) => ("unreachable", Some(error)),
					};
					json!({ "cache": uri, "answer": answer, "error": error })
				})
				.collect(),
			_ => Vec::new(),
		};
		json!({ "reason": kind, "caches": caches, "text": self.text() })
	}
}

/// The configured substituters, each asked on its own.
struct Caches {
	caches: Vec<(String, Result<BinaryCache, String>)>,
	substitute: bool,
	always_allow: bool,
	require_sigs: bool,
	keys: Vec<VerifyingKey>,
	jobs: usize,
}

impl Caches {
	fn new(store: &dyn Store, settings: &Settings) -> Self {
		let mut transfer = TransferSettings::from_settings(settings);
		// The build retries; a report does not have to.
		transfer.attempts = 1;
		let mut config = match store.local_store() {
			Some(local) => local.config().clone(),
			None => LocalStoreConfig::system(),
		};
		if store.local_store().is_none() {
			config.apply_config(settings);
		}
		let mut caches: Vec<_> = settings
			.get_list("substituters", &["https://cache.nixos.org/"])
			.into_iter()
			.map(|uri| {
				let cache = BinaryCache::open_with(uri, transfer)
					.map(|cache| {
						cache.with_narinfo_cache_ttls(
							config.narinfo_cache_positive_ttl,
							config.narinfo_cache_negative_ttl,
						)
					})
					.map_err(|e| {
						first_line(&e.to_string()).replace(uri, &without_credentials(uri))
					});
				let shown = without_credentials(uri);
				(shown.trim_end_matches('/').to_owned(), cache)
			})
			.collect();
		caches.sort_by_key(|(_, cache)| {
			cache
				.as_ref()
				.map_or(u32::MAX, |cache| cache.info().priority)
		});
		Caches {
			caches,
			substitute: settings.get_bool("substitute", true),
			always_allow: settings.get_bool("always-allow-substitutes", false),
			require_sigs: config.require_sigs,
			jobs: config.substitution_jobs(),
			keys: config
				.trusted_public_keys
				.iter()
				.filter_map(|key| VerifyingKey::parse(key).ok())
				.collect(),
		}
	}

	/// Ask for all of `paths` at once, ahead of the single questions.
	fn prefetch(&self, paths: &[StorePath]) {
		for cache in self
			.caches
			.iter()
			.filter_map(|(_, cache)| cache.as_ref().ok())
		{
			cache.prefetch_path_info(paths, self.jobs);
		}
	}

	fn trusts(&self, cache: &BinaryCache, info: &ValidPathInfo) -> bool {
		!self.require_sigs || cache.trusted || info.check_signatures(&self.keys) > 0
	}

	fn ask(cache: &BinaryCache, path: &StorePath) -> Result<Option<ValidPathInfo>, String> {
		cache
			.query_path_info(path)
			.map(|cached| cached.map(|cached| cached.info))
			.map_err(|e| first_line(&e.to_string()))
	}

	/// The answer of each cache about `paths` together.
	fn answers(&self, paths: &BTreeSet<StorePath>) -> Vec<(String, Answer)> {
		self.caches
			.iter()
			.map(|(uri, cache)| {
				let answer = match cache {
					Err(e) => Answer::Unreachable(e.clone()),
					Ok(cache) => paths
						.iter()
						.map(|path| match Self::ask(cache, path) {
							Err(e) => Answer::Unreachable(e),
							Ok(None) => Answer::Absent,
							Ok(Some(info)) if self.trusts(cache, &info) => Answer::Available,
							Ok(Some(_)) => Answer::Untrusted,
						})
						.max()
						.unwrap_or(Answer::Available),
				};
				(uri.clone(), answer)
			})
			.collect()
	}

	/// The caches that offer `path`, none of which signs it with a trusted
	/// key; `None` when one does.
	fn refused(&self, path: &StorePath) -> Option<Vec<String>> {
		let mut offered = Vec::new();
		for (uri, cache) in &self.caches {
			let Ok(cache) = cache else { continue };
			if let Ok(Some(info)) = Self::ask(cache, path) {
				if self.trusts(cache, &info) {
					return None;
				}
				offered.push(uri.clone());
			}
		}
		(!offered.is_empty()).then_some(offered)
	}

	/// What `path` refers to, according to the first cache that has it.
	fn references(&self, path: &StorePath) -> BTreeSet<StorePath> {
		self.caches
			.iter()
			.filter_map(|(_, cache)| cache.as_ref().ok())
			.find_map(|cache| Self::ask(cache, path).ok().flatten())
			.map(|info| info.references)
			.unwrap_or_default()
	}

	/// Whether substituting `path` would need one of `refused`.
	fn needs(&self, path: &StorePath, refused: &BTreeSet<StorePath>) -> bool {
		let mut seen = BTreeSet::from([path.clone()]);
		let mut queue = vec![path.clone()];
		while let Some(path) = queue.pop() {
			if refused.contains(&path) {
				return true;
			}
			for reference in self.references(&path) {
				if seen.insert(reference.clone()) {
					queue.push(reference);
				}
			}
		}
		false
	}
}

fn first_line(text: &str) -> String {
	text.lines().next().unwrap_or_default().trim().to_owned()
}

// The derivation graph.

struct Node {
	outputs: BTreeMap<String, Option<StorePath>>,
	inputs: Vec<(StorePath, BTreeSet<String>)>,
	sources: BTreeSet<StorePath>,
	/// The builder, its arguments, the platform and the environment.
	texts: BTreeMap<String, String>,
	fetches: bool,
	allow_substitutes: bool,
	prefer_local: bool,
}

struct Graph<'a> {
	store: &'a dyn Store,
	nodes: RefCell<HashMap<StorePath, Option<Rc<Node>>>>,
}

impl<'a> Graph<'a> {
	fn new(store: &'a dyn Store) -> Self {
		Graph {
			store,
			nodes: RefCell::default(),
		}
	}

	fn node(&self, drv: &StorePath) -> Option<Rc<Node>> {
		if let Some(node) = self.nodes.borrow().get(drv) {
			return node.clone();
		}
		let node = self.read(drv).map(Rc::new);
		self.nodes.borrow_mut().insert(drv.clone(), node.clone());
		node
	}

	fn read(&self, drv: &StorePath) -> Option<Node> {
		let build = self.store.read_build_derivation(drv).ok()?;
		let basic = &build.basic;
		let outputs = self
			.store
			.query_partial_derivation_output_map(drv)
			.unwrap_or_default();
		let env = basic.environment();
		let structured = structured_attrs(env).ok().flatten();
		let plain = env
			.iter()
			.filter(|(key, _)| key.as_slice() != b"__json")
			.map(|(key, value)| (key.clone(), value.clone()))
			.collect();
		let options = DerivationOptions::new(
			&plain,
			structured.as_ref(),
			basic.input_derivations(),
			false,
			&mut Vec::new(),
		)
		.ok();
		let mut texts: BTreeMap<String, String> = plain
			.iter()
			.map(|(key, value)| {
				(
					key.to_str_lossy().into_owned(),
					value.to_str_lossy().into_owned(),
				)
			})
			.collect();
		for (key, value) in structured.iter().flatten() {
			texts.insert(
				key.clone(),
				value
					.as_str()
					.map_or_else(|| value.to_string(), str::to_owned),
			);
		}
		texts.insert("builder".to_owned(), basic.command().to_string());
		texts.insert("system".to_owned(), basic.system().to_string());
		texts.insert(
			"args".to_owned(),
			basic
				.arguments()
				.iter()
				.map(ToString::to_string)
				.collect::<Vec<_>>()
				.join(" "),
		);
		Some(Node {
			outputs,
			inputs: basic
				.input_derivations()
				.iter()
				.map(|(drv, names)| (drv.clone(), names.iter().map(ToString::to_string).collect()))
				.collect(),
			sources: basic.input_sources().clone(),
			texts,
			fetches: build.is_fixed(),
			allow_substitutes: options.as_ref().is_none_or(|o| o.allow_substitutes),
			prefer_local: options.is_some_and(|o| o.prefer_local_build),
		})
	}
}

/// Pair the inputs of a derivation with those of its predecessor: equal
/// ones first, then by package name, in order of version.
fn pair_inputs(
	graph: &Graph<'_>,
	new: &Node,
	old: &Node,
) -> (Vec<(StorePath, Option<StorePath>)>, Vec<StorePath>) {
	let groups = |node: &Node| {
		let mut groups: BTreeMap<String, Vec<(String, StorePath)>> = BTreeMap::new();
		for (drv, _) in &node.inputs {
			let name = DrvName::new(drv.name().strip_suffix(".drv").unwrap_or(drv.name()));
			groups
				.entry(name.name)
				.or_default()
				.push((name.version, drv.clone()));
		}
		groups
	};
	let same = |a: &StorePath, b: &StorePath| {
		a == b
			|| matches!((graph.node(a), graph.node(b)), (Some(a), Some(b))
				if a.outputs == b.outputs && a.outputs.values().all(Option::is_some))
	};
	let mut old_groups = groups(old);
	let mut pairs = Vec::new();
	for (name, mut left) in groups(new) {
		let mut right = old_groups.remove(&name).unwrap_or_default();
		left.retain(
			|(_, drv)| match right.iter().position(|(_, other)| same(drv, other)) {
				Some(index) => {
					pairs.push((drv.clone(), Some(right.remove(index).1)));
					false
				}
				None => true,
			},
		);
		left.sort();
		right.sort();
		let extra = right.split_off(right.len().min(left.len()));
		let mut right = right.into_iter();
		for (_, drv) in left {
			pairs.push((drv, right.next().map(|(_, drv)| drv)));
		}
		if !extra.is_empty() {
			old_groups.insert(name, extra);
		}
	}
	let removed = old_groups.into_values().flatten().map(|(_, drv)| drv);
	(pairs, removed.collect())
}

/// One input of a derivation that is not what it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputChange {
	pub name: String,
	/// `None` when it was added.
	pub old: Option<String>,
	/// `None` when it was removed.
	pub new: Option<String>,
}

impl InputChange {
	fn text(&self) -> String {
		match (&self.old, &self.new) {
			(Some(old), Some(new)) if old != new => format!("{} {old} -> {new}", self.name),
			(Some(_), Some(_)) => format!("{} (same version, rebuilt)", self.name),
			(None, Some(new)) => format!("{} added", versioned(&self.name, new)),
			(Some(old), None) => format!("{} removed", versioned(&self.name, old)),
			(None, None) => self.name.clone(),
		}
	}
}

fn versioned(name: &str, version: &str) -> String {
	if version.is_empty() {
		name.to_owned()
	} else {
		format!("{name}-{version}")
	}
}

/// How one derivation differs from its predecessor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Difference {
	/// Attributes that differ beyond the paths of changed inputs.
	keys: Vec<String>,
	/// Source files copied from the configuration that differ.
	sources: Vec<String>,
	/// Changed and added inputs, with their predecessors.
	changed: Vec<(StorePath, Option<StorePath>)>,
	/// Inputs that are the same.
	same: Vec<StorePath>,
	removed: Vec<StorePath>,
}

fn differences(graph: &Graph<'_>, new: &Node, old: &Node) -> Difference {
	let (pairs, removed) = pair_inputs(graph, new, old);
	let mut difference = Difference {
		removed,
		..Difference::default()
	};
	// Paths in the old texts that mean the same as others in the new ones,
	// and paths that only one side has.
	let mut renamed: Vec<(String, String)> = Vec::new();
	let mut dropped: Vec<String> = Vec::new();
	let mut rename = |old: &Node, new: &Node| {
		for (name, path) in &old.outputs {
			if let (Some(before), Some(Some(after))) = (path, new.outputs.get(name))
				&& before != after
			{
				renamed.push((before.to_absolute_path(), after.to_absolute_path()));
			}
		}
	};
	rename(old, new);
	let outputs = |node: &Node| -> Vec<String> {
		node.outputs
			.values()
			.flatten()
			.map(StorePath::to_absolute_path)
			.collect()
	};
	for (drv, before) in pairs {
		let node = graph.node(&drv);
		match (&node, before.as_ref().and_then(|drv| graph.node(drv))) {
			(Some(after), Some(before_node)) => {
				if after.outputs == before_node.outputs {
					difference.same.push(drv);
					continue;
				}
				rename(&before_node, after);
			}
			(Some(added), None) => dropped.extend(outputs(added)),
			_ => {}
		}
		difference.changed.push((drv, before));
	}
	for drv in &difference.removed {
		if let Some(node) = graph.node(drv) {
			dropped.extend(outputs(&node));
		}
	}
	for source in new.sources.difference(&old.sources) {
		match old
			.sources
			.difference(&new.sources)
			.find(|other| other.name() == source.name())
		{
			Some(before) => {
				renamed.push((before.to_absolute_path(), source.to_absolute_path()));
			}
			None => dropped.push(source.to_absolute_path()),
		}
		difference.sources.push(source.name().to_owned());
	}
	for source in old.sources.difference(&new.sources) {
		if !new
			.sources
			.iter()
			.any(|other| other.name() == source.name())
		{
			dropped.push(source.to_absolute_path());
			difference.sources.push(source.name().to_owned());
		}
	}
	let plain = |text: &str| -> String {
		let mut text = text.to_owned();
		for (before, after) in &renamed {
			if text.contains(before.as_str()) {
				text = text.replace(before.as_str(), after);
			}
		}
		for path in &dropped {
			if text.contains(path.as_str()) {
				text = text.replace(path.as_str(), "");
			}
		}
		text.split_whitespace().collect::<Vec<_>>().join(" ")
	};
	let keys: BTreeSet<&String> = old.texts.keys().chain(new.texts.keys()).collect();
	difference.keys = keys
		.into_iter()
		.filter(|key| {
			let (before, after) = (old.texts.get(*key), new.texts.get(*key));
			before != after
				&& before.map(|text| plain(text)).unwrap_or_default()
					!= after.map(|text| plain(text)).unwrap_or_default()
		})
		.cloned()
		.collect();
	difference
}

// The explanation.

/// Why a derivation is not the one the running system has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cause {
	/// It differs from its predecessor in the running system.
	Changed {
		/// Its own attributes that differ.
		attributes: Vec<String>,
		/// Files of the configuration it copies that differ.
		sources: Vec<String>,
		/// The nearest inputs that differ and are not built here.
		inputs: Vec<InputChange>,
	},
	/// The running system has nothing like it; what it was added to.
	Added { to: String },
	/// Only needed to build another one.
	NeededBy { name: String },
	/// The running system has the same, but its result is not in the store.
	NotInStore,
	/// There is nothing to compare with.
	Unknown,
}

/// One derivation that will be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Build {
	pub derivation: String,
	pub name: String,
	/// It downloads a source rather than building one.
	pub fetches: bool,
	pub prefer_local: bool,
	pub unavailable: Unavailable,
	pub cause: Cause,
	/// The builds it follows from; itself when nothing else built here
	/// explains it.
	pub roots: Vec<String>,
	/// What changed it, and the option that defines it, when a preview
	/// traced them.
	pub origin: Origin,
	pub option: Option<OptionSource>,
}

impl Build {
	pub fn is_root(&self) -> bool {
		self.roots.contains(&self.derivation)
	}
}

/// Why the expected builds are expected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Explanation {
	/// The derivation of the running system.
	pub baseline: Option<String>,
	/// Why there is none to compare with.
	pub baseline_unknown: Option<String>,
	/// In the order they were found, from the system downwards.
	pub builds: Vec<Build>,
	/// Paths a cache offers without a trusted signature, with the caches.
	/// They are built instead, or fail if nothing can build them.
	pub refused: Vec<(String, Vec<String>)>,
	/// Caches that cannot be opened.
	pub unreachable: Vec<(String, String)>,
}

impl Explanation {
	/// The root causes with what follows from each, the largest first.
	pub fn groups(&self) -> Vec<(&Build, Vec<&Build>)> {
		let mut groups: Vec<(&Build, Vec<&Build>)> = self
			.builds
			.iter()
			.filter(|build| build.is_root())
			.map(|root| {
				let follow = self
					.builds
					.iter()
					.filter(|build| {
						build.derivation != root.derivation
							&& build.roots.contains(&root.derivation)
					})
					.collect();
				(root, follow)
			})
			.collect();
		groups.sort_by_key(|(_, follow)| std::cmp::Reverse(follow.len()));
		groups
	}

	/// The explanation as lines of text, at most `limit` groups.
	pub fn lines(&self, limit: usize) -> Vec<String> {
		const NAMED: usize = 4;
		let mut lines = Vec::new();
		for (uri, error) in &self.unreachable {
			lines.push(format!("{uri} cannot be used: {error}"));
		}
		for (path, caches) in self.refused.iter().take(limit) {
			lines.push(format!(
				"{} is refused: no trusted key signed it in {}",
				short_name(path),
				caches.join(", ")
			));
		}
		if self.builds.is_empty() {
			return lines;
		}
		if let Some(reason) = &self.baseline_unknown {
			lines.push(format!("not compared with the running system: {reason}"));
			// Without causes, the builds are told apart by what keeps them
			// from being substituted.
			let mut reasons: BTreeMap<String, Vec<&str>> = BTreeMap::new();
			for build in &self.builds {
				reasons
					.entry(build.unavailable.text())
					.or_default()
					.push(&build.name);
			}
			for (reason, names) in reasons {
				lines.push(format!(
					"{}: {}",
					plural(names.len(), "derivation", "derivations"),
					list(names.iter().map(|name| (*name).to_owned()))
				));
				lines.push(format!("  {reason}"));
			}
			return lines;
		}
		let groups = self.groups();
		for (root, follow) in groups.iter().take(limit) {
			lines.push(format!("{}: {}", root.name, root.reason()));
			lines.push(format!("  {}", root.unavailable.text()));
			lines.extend(root.origin.text().map(|text| format!("  {text}")));
			lines.extend(
				root.option
					.iter()
					.map(|option| format!("  {}", option.text())),
			);
			if !follow.is_empty() {
				let mut names: Vec<&str> = follow
					.iter()
					.take(NAMED)
					.map(|build| build.name.as_str())
					.collect();
				let more = format!("{} more", follow.len().saturating_sub(NAMED));
				if follow.len() > NAMED {
					names.push(&more);
				}
				lines.push(format!(
					"  leads to {}: {}",
					plural(follow.len(), "more build", "more builds"),
					names.join(", ")
				));
			}
		}
		if groups.len() > limit {
			lines.push(format!("and {} more causes", groups.len() - limit));
		}
		lines
	}

	pub fn json(&self) -> Value {
		let builds: Vec<Value> = self
			.builds
			.iter()
			.map(|build| {
				json!({
					"derivation": build.derivation,
					"name": build.name,
					"fetch": build.fetches,
					"prefer_local": build.prefer_local,
					"substitution": build.unavailable.json(),
					"cause": build.cause_json(),
					"roots": build.roots,
					"origin": build.origin.json(),
					"option": build.option.as_ref().map(|option| {
						json!({ "name": option.option, "files": option.files })
					}),
				})
			})
			.collect();
		let refused: Vec<Value> = self
			.refused
			.iter()
			.map(|(path, caches)| json!({ "path": path, "caches": caches }))
			.collect();
		let unreachable: Vec<Value> = self
			.unreachable
			.iter()
			.map(|(uri, error)| json!({ "cache": uri, "error": error }))
			.collect();
		json!({
			"baseline": self.baseline,
			"baseline_unknown": self.baseline_unknown,
			"builds": builds,
			"refused": refused,
			"unreachable": unreachable,
		})
	}
}

impl Cause {
	/// Why it is needed, in one line.
	pub fn text(&self) -> String {
		match self {
			Cause::Changed {
				attributes,
				sources,
				inputs,
			} => {
				let mut parts = Vec::new();
				if !inputs.is_empty() {
					parts.push(list(inputs.iter().map(InputChange::text)));
				}
				if !sources.is_empty() {
					parts.push(format!("{} changed", list(sources.iter().cloned())));
				}
				if !attributes.is_empty() {
					parts.push(format!("its {} changed", list(attributes.iter().cloned())));
				}
				if parts.is_empty() {
					"its inputs changed".to_owned()
				} else {
					parts.join("; ")
				}
			}
			Cause::Added { to } => format!("new in {to}"),
			Cause::NeededBy { name } => format!("needed to build {name}"),
			Cause::NotInStore => {
				"the same as in the running system, but not in the store".to_owned()
			}
			Cause::Unknown => "the cause is not known".to_owned(),
		}
	}
}

impl Build {
	/// Why it is needed, in one line.
	pub fn reason(&self) -> String {
		self.cause.text()
	}

	fn cause_json(&self) -> Value {
		let kind = match &self.cause {
			Cause::Changed { .. } => "changed",
			Cause::Added { .. } => "added",
			Cause::NeededBy { .. } => "needed-by",
			Cause::NotInStore => "not-in-store",
			Cause::Unknown => "unknown",
		};
		let mut value = json!({ "kind": kind, "text": self.reason() });
		match &self.cause {
			Cause::Changed {
				attributes,
				sources,
				inputs,
			} => {
				value["attributes"] = json!(attributes);
				value["sources"] = json!(sources);
				value["inputs"] = inputs
					.iter()
					.map(|input| json!({ "name": input.name, "old": input.old, "new": input.new }))
					.collect();
			}
			Cause::Added { to } => value["added_to"] = json!(to),
			Cause::NeededBy { name } => value["needed_by"] = json!(name),
			_ => {}
		}
		value
	}
}

fn list(items: impl Iterator<Item = String>) -> String {
	const SHOWN: usize = 4;
	let items: Vec<String> = items.collect();
	let mut text = items
		.iter()
		.take(SHOWN)
		.cloned()
		.collect::<Vec<_>>()
		.join(", ");
	if items.len() > SHOWN {
		text.push_str(&format!(" and {} more", items.len() - SHOWN));
	}
	text
}

/// The derivation the system at `closure` was built from, if the store
/// still has it.
pub fn deriver(store: &dyn Store, closure: &StorePath) -> Result<StorePath, String> {
	let name = closure.to_absolute_path();
	let info = store
		.query_path_info(closure)
		.map_err(|e| e.to_string())?
		.ok_or_else(|| format!("{name} is not in the store"))?;
	let deriver = info
		.deriver
		.ok_or_else(|| format!("the store does not record what built {name}"))?;
	if store.is_valid_path(&deriver).unwrap_or(false) {
		Ok(deriver)
	} else {
		Err(format!(
			"{}, which built it, is no longer in the store",
			deriver.to_absolute_path()
		))
	}
}

struct Walk<'a> {
	graph: Graph<'a>,
	will_build: &'a BTreeSet<StorePath>,
	causes: BTreeMap<StorePath, (Cause, Vec<StorePath>)>,
	order: Vec<StorePath>,
}

impl Walk<'_> {
	/// Explain the expected builds below `top` against the graph of
	/// `baseline`.
	fn run(&mut self, top: &StorePath, baseline: Option<&StorePath>) {
		if !self.will_build.contains(top) {
			return;
		}
		// Derivations with a predecessor come first, so that one that is
		// also needed by something new is still explained by its change.
		let mut paired = VecDeque::new();
		let mut other = VecDeque::new();
		match baseline {
			Some(old) => paired.push_back((top.clone(), old.clone())),
			None => other.push_back((top.clone(), Cause::Unknown, Vec::new())),
		}
		loop {
			if let Some((drv, old)) = paired.pop_front() {
				if self.causes.contains_key(&drv) {
					continue;
				}
				let (Some(new_node), Some(old_node)) =
					(self.graph.node(&drv), self.graph.node(&old))
				else {
					other.push_back((drv, Cause::Unknown, Vec::new()));
					continue;
				};
				if new_node.outputs == old_node.outputs {
					other.push_front((drv, Cause::NotInStore, Vec::new()));
					continue;
				}
				let difference = differences(&self.graph, &new_node, &old_node);
				let mut inputs = Vec::new();
				let mut follows = Vec::new();
				let mut change = |new: Option<&StorePath>, old: Option<&StorePath>| {
					let name = |drv: &StorePath| {
						DrvName::new(drv.name().strip_suffix(".drv").unwrap_or(drv.name()))
					};
					let (new, old) = (new.map(name), old.map(name));
					inputs.push(InputChange {
						name: new
							.as_ref()
							.or(old.as_ref())
							.map_or_else(String::new, |name| name.name.clone()),
						old: old.map(|name| name.version),
						new: new.map(|name| name.version),
					});
				};
				let name = short_name(&drv.to_absolute_path());
				for (input, before) in &difference.changed {
					if !self.will_build.contains(input) {
						change(Some(input), before.as_ref());
						continue;
					}
					follows.push(input.clone());
					match before {
						Some(before) => paired.push_back((input.clone(), before.clone())),
						None => other.push_back((
							input.clone(),
							Cause::Added { to: name.clone() },
							Vec::new(),
						)),
					}
				}
				for removed in &difference.removed {
					change(None, Some(removed));
				}
				for input in &difference.same {
					if self.will_build.contains(input) {
						other.push_back((
							input.clone(),
							Cause::NeededBy { name: name.clone() },
							vec![drv.clone()],
						));
					}
				}
				self.order.push(drv.clone());
				self.causes.insert(
					drv,
					(
						Cause::Changed {
							attributes: difference.keys,
							sources: difference.sources,
							inputs,
						},
						follows,
					),
				);
			} else if let Some((drv, cause, follows)) = other.pop_front() {
				if self.causes.contains_key(&drv) {
					continue;
				}
				let unknown = cause == Cause::Unknown;
				self.causes.insert(drv.clone(), (cause, follows));
				self.order.push(drv.clone());
				let name = short_name(&drv.to_absolute_path());
				for (input, _) in self.graph.node(&drv).iter().flat_map(|node| &node.inputs) {
					if self.will_build.contains(input) {
						other.push_back(if unknown {
							(input.clone(), Cause::Unknown, Vec::new())
						} else {
							(
								input.clone(),
								Cause::NeededBy { name: name.clone() },
								vec![drv.clone()],
							)
						});
					}
				}
			} else {
				break;
			}
		}
	}

	/// The builds that explain `drv`.
	fn roots(
		&self,
		drv: &StorePath,
		known: &mut BTreeMap<StorePath, BTreeSet<StorePath>>,
	) -> BTreeSet<StorePath> {
		if let Some(roots) = known.get(drv) {
			return roots.clone();
		}
		// A build needed by one that follows from it would be a cycle; the
		// inner one then stands for itself.
		known.insert(drv.clone(), BTreeSet::new());
		let mut roots = BTreeSet::new();
		if let Some((cause, follows)) = self.causes.get(drv) {
			let own = match cause {
				Cause::Changed {
					attributes,
					sources,
					inputs,
				} => {
					!attributes.is_empty()
						|| !sources.is_empty()
						|| !inputs.is_empty()
						|| follows.is_empty()
				}
				Cause::NeededBy { .. } => false,
				_ => true,
			};
			if own {
				roots.insert(drv.clone());
			}
			for other in follows {
				roots.extend(self.roots(other, known));
			}
		}
		if roots.is_empty() {
			roots.insert(drv.clone());
		}
		known.insert(drv.clone(), roots.clone());
		roots
	}
}

/// Explain what building `top` takes. `missing` is the plan for it, and is
/// corrected for paths whose signatures will be refused. `running` is the
/// system to compare with, or why there is none.
pub fn explain(
	store: &dyn Store,
	settings: &Settings,
	top: &StorePath,
	output: &str,
	missing: &mut Missing,
	running: Result<StorePath, String>,
) -> Explanation {
	let mut explanation = Explanation::default();
	if missing.will_build.is_empty() && missing.will_substitute.is_empty() {
		return explanation;
	}
	let caches = Caches::new(store, settings);
	if caches.substitute {
		explanation.unreachable = caches
			.caches
			.iter()
			.filter_map(|(uri, cache)| Some((uri.clone(), cache.as_ref().err()?.clone())))
			.collect();
	}
	let refused = refuse(store, &caches, top, output, missing);
	explanation.refused = refused
		.into_iter()
		.map(|(path, caches)| (path.to_absolute_path(), caches))
		.collect();

	let baseline = running.and_then(|running| deriver(store, &running));
	let mut walk = Walk {
		graph: Graph::new(store),
		will_build: &missing.will_build,
		causes: BTreeMap::new(),
		order: Vec::new(),
	};
	walk.run(top, baseline.as_ref().ok());
	// The walk follows every input, so this only adds what it cannot read.
	for drv in &missing.will_build {
		if !walk.causes.contains_key(drv) {
			walk.causes
				.insert(drv.clone(), (Cause::Unknown, Vec::new()));
			walk.order.push(drv.clone());
		}
	}
	let wanted: Vec<StorePath> = walk
		.order
		.iter()
		.filter_map(|drv| walk.graph.node(drv))
		.filter(|node| node.allow_substitutes || caches.always_allow)
		.flat_map(|node| node.outputs.values().flatten().cloned().collect::<Vec<_>>())
		.collect();
	if caches.substitute {
		caches.prefetch(&wanted);
	}
	let mut known = BTreeMap::new();
	for drv in &walk.order {
		let node = walk.graph.node(drv);
		let unavailable = match &node {
			_ if !caches.substitute => Unavailable::Disabled,
			Some(node) if !node.allow_substitutes && !caches.always_allow => {
				Unavailable::NotAllowed
			}
			_ if caches.caches.is_empty() => Unavailable::NoSubstituter,
			Some(node) if node.outputs.values().any(Option::is_none) => Unavailable::UnknownOutput,
			node => {
				let outputs: BTreeSet<StorePath> = node
					.iter()
					.flat_map(|node| node.outputs.values().flatten())
					.filter(|path| !store.is_valid_path(path).unwrap_or(false))
					.cloned()
					.collect();
				Unavailable::Caches(caches.answers(&outputs))
			}
		};
		explanation.builds.push(Build {
			derivation: drv.to_absolute_path(),
			name: short_name(&drv.to_absolute_path()),
			fetches: node.as_ref().is_some_and(|node| node.fetches),
			prefer_local: node.as_ref().is_some_and(|node| node.prefer_local),
			unavailable,
			cause: walk.causes[drv].0.clone(),
			roots: walk
				.roots(drv, &mut known)
				.iter()
				.map(StorePath::to_absolute_path)
				.collect(),
			origin: Origin::default(),
			option: None,
		});
	}
	match baseline {
		Ok(drv) => explanation.baseline = Some(drv.to_absolute_path()),
		Err(reason) => explanation.baseline_unknown = Some(reason),
	}
	explanation
}

/// Move what would be substituted from an untrusted source to what is
/// built, and return the refused paths.
fn refuse(
	store: &dyn Store,
	caches: &Caches,
	top: &StorePath,
	output: &str,
	missing: &mut Missing,
) -> BTreeMap<StorePath, Vec<String>> {
	let mut refused = BTreeMap::new();
	caches.prefetch(&Vec::from_iter(missing.will_substitute.iter().cloned()));
	loop {
		let new: BTreeMap<StorePath, Vec<String>> = missing
			.will_substitute
			.iter()
			.filter(|path| !refused.contains_key(*path))
			.filter_map(|path| Some((path.clone(), caches.refused(path)?)))
			.collect();
		if new.is_empty() {
			return refused;
		}
		refused.extend(new);
		let paths: BTreeSet<StorePath> = refused.keys().cloned().collect();
		// The outputs that are substituted for their own sake, not because
		// another path refers to them.
		let mut wanted = vec![(top.clone(), BTreeSet::from([output.to_owned()]))];
		for drv in &missing.will_build {
			if let Ok(derivation) = store.read_build_derivation(drv) {
				for (input, names) in derivation.basic.input_derivations() {
					let names = names.iter().map(ToString::to_string).collect();
					wanted.push((input.clone(), names));
				}
			}
		}
		let mut opaque = BTreeSet::new();
		let mut next = BTreeSet::new();
		for (drv, names) in wanted {
			if missing.will_build.contains(&drv) {
				continue;
			}
			let outputs = store
				.query_partial_derivation_output_map(&drv)
				.unwrap_or_default();
			let outputs: Vec<StorePath> = outputs
				.into_iter()
				.filter(|(name, _)| names.contains(name))
				.filter_map(|(_, path)| path)
				.filter(|path| missing.will_substitute.contains(path))
				.collect();
			if outputs.iter().any(|path| caches.needs(path, &paths)) {
				next.insert(drv);
			} else {
				opaque.extend(outputs);
			}
		}
		if next.is_empty() {
			return refused;
		}
		// Plan the inputs of what is now built, and the rest again.
		let mut request: Vec<DerivedPath> = opaque.into_iter().map(DerivedPath::Opaque).collect();
		for drv in &next {
			if let Ok(derivation) = store.read_build_derivation(drv) {
				for (input, names) in derivation.basic.input_derivations() {
					request.push(DerivedPath::Built {
						drv: input.clone(),
						outputs: names.iter().map(ToString::to_string).collect(),
					});
				}
			}
		}
		let Ok(more) = store.query_missing(&request) else {
			return refused;
		};
		missing.will_build.extend(next);
		missing.will_build.extend(more.will_build);
		missing.will_substitute = more.will_substitute;
		missing.unknown.extend(more.unknown);
		missing.download_size = more.download_size;
		missing.nar_size = more.nar_size;
	}
}

/// Where two systems differ that should be the same: the derivations of
/// `new` that have attributes, sources or inputs of their own that `old` has
/// not, the nearest to the system first.
pub fn differing(store: &dyn Store, new: &StorePath, old: &StorePath) -> Vec<String> {
	const NAMED: usize = 3;
	let graph = Graph::new(store);
	let mut found = Vec::new();
	let mut seen = BTreeSet::new();
	let mut queue = VecDeque::from([(new.clone(), old.clone())]);
	while let Some((new, old)) = queue.pop_front()
		&& found.len() < NAMED
	{
		if !seen.insert(new.clone()) {
			continue;
		}
		let (Some(node), Some(before)) = (graph.node(&new), graph.node(&old)) else {
			continue;
		};
		let difference = differences(&graph, &node, &before);
		let version =
			|drv: &StorePath| DrvName::new(drv.name().strip_suffix(".drv").unwrap_or(drv.name()));
		let mut inputs = Vec::new();
		for removed in &difference.removed {
			let name = version(removed);
			inputs.push(InputChange {
				name: name.name,
				old: Some(name.version),
				new: None,
			});
		}
		for (input, before) in difference.changed {
			match before {
				Some(before) => queue.push_back((input, before)),
				None => {
					let name = version(&input);
					inputs.push(InputChange {
						name: name.name,
						old: None,
						new: Some(name.version),
					});
				}
			}
		}
		if !difference.keys.is_empty() || !difference.sources.is_empty() || !inputs.is_empty() {
			let cause = Cause::Changed {
				attributes: difference.keys,
				sources: difference.sources,
				inputs,
			};
			let name = short_name(&new.to_absolute_path());
			found.push(format!("{name}: {}", cause.text()));
		}
	}
	found
}

/// Which of `builds` differ from their predecessor in the graph of `other`,
/// a system evaluated in another way. Used to tell a change of the
/// configuration from a change of its inputs.
pub fn changed_against(
	store: &dyn Store,
	top: &StorePath,
	other: &StorePath,
	builds: &BTreeSet<String>,
) -> BTreeSet<String> {
	compare_against(store, top, other, builds).0
}

/// [`changed_against`], and for each of `builds` the derivation it was
/// paired with in the graph of `other`.
pub fn compare_against(
	store: &dyn Store,
	top: &StorePath,
	other: &StorePath,
	builds: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeMap<String, StorePath>) {
	let graph = Graph::new(store);
	let mut changed = BTreeSet::new();
	let mut pairs = BTreeMap::new();
	let mut seen = BTreeSet::new();
	// As in `Walk::run`, those with a predecessor come first: one that
	// something new needs too is still compared.
	let mut paired = VecDeque::from([(top.clone(), other.clone())]);
	let mut added = VecDeque::new();
	while let Some((drv, old)) = paired
		.pop_front()
		.map(|(drv, old)| (drv, Some(old)))
		.or_else(|| added.pop_front().map(|drv| (drv, None)))
	{
		if !seen.insert(drv.clone()) {
			continue;
		}
		let name = drv.to_absolute_path();
		if !builds.contains(&name) {
			continue;
		}
		if let Some(old) = &old {
			pairs.insert(name.clone(), old.clone());
		}
		let (Some(node), old) = (graph.node(&drv), old.and_then(|old| graph.node(&old))) else {
			continue;
		};
		let mut inputs = Vec::new();
		match old {
			Some(old) if old.outputs == node.outputs => inputs = pair_inputs(&graph, &node, &old).0,
			Some(old) => {
				let difference = differences(&graph, &node, &old);
				let is_build = |input: &StorePath| builds.contains(&input.to_absolute_path());
				if !difference.keys.is_empty()
					|| !difference.sources.is_empty()
					|| !difference.removed.is_empty()
					|| difference.changed.iter().any(|(input, _)| !is_build(input))
				{
					changed.insert(name);
				}
				inputs = difference.changed;
				let same = difference.same.into_iter();
				inputs.extend(same.map(|input| (input.clone(), Some(input))));
			}
			None => {
				changed.insert(name);
				added.extend(node.inputs.iter().map(|(input, _)| input.clone()));
			}
		}
		for (input, old) in inputs {
			match old {
				Some(old) => paired.push_back((input, old)),
				None => added.push_back(input),
			}
		}
	}
	(changed, pairs)
}
