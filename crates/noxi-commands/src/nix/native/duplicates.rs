//! `noxi inputs duplicates`: inputs of a flake that are locked more than once
//! at different revisions, and which of them can share one, found out by
//! evaluating outputs with the shared revision.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::process::ExitCode;

use noxi_flakeref::input::{Attr, Attrs};
use noxi_flakeref::lockfile::{Edge, LockFile, ROOT};
use noxi_store::Store;
use serde_json::{Value, json};

use super::super::command_store::{self, print_json};
use super::trial::{self, Copy, Graph, InputPath, LocalFlake, Noxi, OUTPUT, show_path};
use super::{Arguments, flake_edit, plural, seal, size};
use crate::cli::Failure;

pub(super) const USAGE: &str = "Usage: noxi inputs duplicates [--flake DIR] [--json] [--test] [--all-systems] [--apply | --apply-changed] [OUTPUT...]

Show the inputs of a flake that flake.lock holds at several revisions, who
requires each, how large its source is in the store, and which `follows` line
would make it share another one.

Whether an input can be shared is only known by trying it. With --test, or
with OUTPUTs such as `packages.x86_64-linux.default` or
`nixosConfigurations.host`, each candidate is tested: the outputs are
evaluated as they are and in a temporary copy that has the `follows` line.
Nothing is built, so a derivation that changes is not known to build or to
work.

--test alone tests the packages, dev shells, checks, apps, formatter and up
to 50 derivations of legacyPackages for the current system, and the NixOS,
Home Manager and nix-darwin configurations. Every other output is named as not
tested.

An output that uses the source of the flake, such as `${self}` or its
revision, changes with any edit of flake.nix, also this one. Such outputs are
found by a comment in the copy and are named. For them, what is compared is
whether the shared input changes them apart from that.

  --all-systems    test the outputs of every system, not only of this one
  --apply          write the edits after which no derivation changes, except
                   those that use the source of the flake; the outputs that
                   --test alone tests are then tested too
  --apply-changed  also write those that change derivations but evaluate
  --json           print JSON

The exit status is 1 if a requested test or edit could not be done.";

/// Nodes of one source.
struct Group {
	key: String,
	nodes: Vec<usize>,
}

/// One input that could follow another.
struct Candidate {
	input: InputPath,
	target: InputPath,
	/// Whether both come from the same place, not only the same project.
	same_place: bool,
	/// Whether both were asked for in the same way.
	same_request: bool,
	outcome: Outcome,
}

enum Outcome {
	NotTested(String),
	Fails { output: String, error: String },
	Evaluates(Effect),
}

/// What sharing does to the outputs that evaluate with it.
#[derive(Clone, Default)]
struct Effect {
	/// Those that get another derivation because of the shared input.
	changed: Vec<String>,
	/// Those that any edit of the flake changes, and this input does not.
	source: Vec<String>,
	/// Those of which it is not known what an edit does to them.
	unknown: Vec<String>,
}

impl Outcome {
	fn name(&self) -> &'static str {
		match self {
			Self::NotTested(_) => "not tested",
			Self::Fails { .. } => "does not evaluate",
			Self::Evaluates(effect) if !effect.changed.is_empty() => {
				"evaluates, derivations change"
			}
			Self::Evaluates(effect) if !effect.unknown.is_empty() => {
				"evaluates, not all derivations could be compared"
			}
			Self::Evaluates(effect) if !effect.source.is_empty() => {
				"evaluates, derivations change only with the source of the flake"
			}
			Self::Evaluates(_) => "evaluates, derivations unchanged",
		}
	}
	fn json(&self) -> Value {
		match self {
			Self::NotTested(reason) => json!({"result": self.name(), "reason": reason}),
			Self::Fails { output, error } => {
				json!({"result": self.name(), "output": output, "error": error})
			}
			Self::Evaluates(effect) => json!({
				"result": self.name(),
				"changed": effect.changed,
				"changedByAnyEdit": effect.source,
				"notComparable": effect.unknown,
			}),
		}
	}
	/// Whether no derivation is known to change, or could, but for those that
	/// any edit changes.
	fn harmless(&self) -> bool {
		matches!(self, Self::Evaluates(effect) if effect.changed.is_empty() && effect.unknown.is_empty())
	}
}

fn text<'a>(attrs: &'a Attrs, name: &str) -> Option<&'a str> {
	match attrs.get(name) {
		Some(Attr::String(text)) => Some(text),
		_ => None,
	}
}

/// `https://host/a/b.git` as `host/a/b`, without credentials.
fn bare_url(url: &str) -> String {
	let url = url.strip_prefix("git+").unwrap_or(url);
	let shown = seal::reference(url);
	let url = match shown.text() {
		// A password can hold any character, but the last `@` ends it.
		seal::LEFT_OUT => url
			.rsplit_once('@')
			.map(|(_, rest)| rest)
			.filter(|rest| seal::reference(rest).is_whole())
			.unwrap_or(seal::LEFT_OUT),
		shown => shown,
	};
	let url = url.split(['?', '#']).next().unwrap_or(url);
	let bare = match url.split_once("://") {
		Some(("file", path)) => path,
		Some((_, rest)) => rest.strip_prefix("git@").unwrap_or(rest),
		None => url,
	};
	bare.trim_end_matches('/')
		.trim_end_matches(".git")
		.to_owned()
}

/// The project a locked source belongs to, and the place it is fetched from.
fn project(attrs: &Attrs, subdir: &str) -> (String, String) {
	let kind = text(attrs, "type").unwrap_or("");
	let place = match kind {
		"github" | "gitlab" | "sourcehut" => {
			let host = text(attrs, "host").unwrap_or(match kind {
				"github" => "github.com",
				"gitlab" => "gitlab.com",
				_ => "git.sr.ht",
			});
			format!(
				"{host}/{}/{}",
				text(attrs, "owner").unwrap_or(""),
				text(attrs, "repo").unwrap_or("")
			)
			.to_lowercase()
		}
		"path" => format!("path {}", text(attrs, "path").unwrap_or("")),
		_ => bare_url(text(attrs, "url").unwrap_or("")),
	};
	let lower = place.to_lowercase();
	// Nixpkgs publishes its channels as tarballs; Home Manager and others
	// lock those.
	let channel = [
		"channels.nixos.org/",
		"releases.nixos.org/",
		"nixos.org/channels/",
	]
	.iter()
	.any(|host| lower.starts_with(host))
		&& lower.contains("/nixexprs.tar");
	let hub = lower
		.split_once("flakehub.com/f/")
		.map(|(_, rest)| rest.strip_prefix("pinned/").unwrap_or(rest))
		.map(|rest| rest.split('/').take(2).collect::<Vec<_>>().join("/"));
	let mut key = if channel {
		"github.com/nixos/nixpkgs".to_owned()
	} else if let Some(hub) = hub {
		format!("github.com/{hub}")
	} else if lower.starts_with("github.com/") {
		lower.clone()
	} else {
		place.clone()
	};
	if !subdir.is_empty() {
		key.push_str(&format!(" (directory {subdir})"));
	}
	(key, place)
}

/// The shortest path to each node, along the edges that hold it.
pub(super) fn first_paths(lock: &LockFile) -> BTreeMap<usize, InputPath> {
	let mut paths = BTreeMap::from([(ROOT, Vec::new())]);
	let mut queue = std::collections::VecDeque::from([ROOT]);
	while let Some(node) = queue.pop_front() {
		let path = paths[&node].clone();
		for (name, edge) in &lock.nodes[node].inputs {
			if let Edge::Node(child) = edge
				&& !paths.contains_key(child)
			{
				let mut path = path.clone();
				path.push(name.clone());
				paths.insert(*child, path);
				queue.push_back(*child);
			}
		}
	}
	paths
}

/// The inputs that lead to each node, with whether they follow another.
fn required_by(
	lock: &LockFile,
	paths: &BTreeMap<usize, InputPath>,
) -> BTreeMap<usize, Vec<(InputPath, bool)>> {
	let mut result: BTreeMap<usize, Vec<(InputPath, bool)>> = BTreeMap::new();
	for (node, path) in paths {
		for (name, edge) in &lock.nodes[*node].inputs {
			let mut path = path.clone();
			path.push(name.clone());
			let (found, follows) = match edge {
				Edge::Node(child) => (Some(*child), false),
				Edge::Follows(target) => (lock.find_input(target).ok().flatten(), true),
			};
			if let Some(found) = found.filter(|found| *found != ROOT) {
				result.entry(found).or_default().push((path, follows));
			}
		}
	}
	for inputs in result.values_mut() {
		inputs.sort_by_key(|(path, follows)| (*follows, path.len(), path.clone()));
	}
	result
}

fn revision(attrs: &Attrs) -> Option<&str> {
	text(attrs, "rev")
}

/// What tells two versions of a source apart.
fn version(attrs: &Attrs) -> String {
	revision(attrs)
		.or_else(|| text(attrs, "narHash"))
		.unwrap_or("unknown")
		.to_owned()
}

fn date(attrs: &Attrs) -> Option<String> {
	match attrs.get("lastModified") {
		Some(Attr::Int(time)) => Some(noxi_flakeref::lockfile::format_date(*time)),
		_ => None,
	}
}

/// The size of a locked source, if the store has it.
fn source_size(store: Option<&dyn Store>, attrs: &Attrs) -> Option<u64> {
	let hash = nix_compat::nixhash::NixHash::from_str(text(attrs, "narHash")?, None).ok()?;
	let path =
		nix_compat::store_path::build_ca_path("source", true, &hash, std::iter::empty(), false)
			.ok()?;
	Some(store?.query_path_info(&path.to_owned()).ok()??.nar_size)
}

struct Lock<'a> {
	lock: &'a LockFile,
	paths: BTreeMap<usize, InputPath>,
	required: BTreeMap<usize, Vec<(InputPath, bool)>>,
}

impl Lock<'_> {
	fn attrs(&self, node: usize) -> &Attrs {
		&self.lock.nodes[node]
			.locked
			.as_ref()
			.expect("not the root")
			.locked_ref
			.input
			.attrs
	}

	/// The reference as it was written, which can have credentials.
	fn original(&self, node: usize) -> String {
		self.lock.nodes[node]
			.locked
			.as_ref()
			.expect("not the root")
			.original_ref
			.to_string()
	}

	fn groups(&self) -> Vec<Group> {
		let mut groups: BTreeMap<(String, bool), Vec<usize>> = BTreeMap::new();
		for node in self.paths.keys().filter(|node| **node != ROOT) {
			let Some(locked) = &self.lock.nodes[*node].locked else {
				continue;
			};
			let (key, _) = project(&locked.locked_ref.input.attrs, &locked.locked_ref.subdir);
			groups
				.entry((key, locked.is_flake))
				.or_default()
				.push(*node);
		}
		groups
			.into_iter()
			.filter(|(_, nodes)| nodes.len() > 1)
			.map(|((key, _), mut nodes)| {
				nodes.sort_by_key(|node| {
					let path = &self.paths[node];
					(path.len(), path.clone())
				});
				Group { key, nodes }
			})
			.collect()
	}

	/// The node others of the group can share, for the input `node`.
	fn target(&self, group: &Group, node: usize) -> Option<usize> {
		let path = &self.paths[&node];
		// The inputs of the flake itself were chosen by its author.
		if path.len() == 1 {
			return None;
		}
		let place = |node: usize| project(self.attrs(node), "").1;
		group
			.nodes
			.iter()
			.copied()
			.filter(|other| *other != node && !self.paths[other].starts_with(path))
			// One that is not itself to be replaced.
			.filter(|other| self.paths[other].len() == 1 || *other == group.nodes[0])
			.min_by_key(|other| {
				let target = &self.paths[other];
				(
					target.len(),
					self.original(*other) != self.original(node),
					target.last() != path.last(),
					place(*other) != place(node),
					target.clone(),
				)
			})
	}
}

/// The result of evaluating an output, or why it does not evaluate.
type Evaluated = Result<Value, String>;

/// Whether an output has the source of the flake in it.
#[derive(Clone)]
enum UsesSource {
	No,
	Yes,
	/// It does not evaluate in a copy with a comment, for this reason.
	Unknown(String),
}

/// An output of the flake as it is now.
struct Baseline {
	value: Evaluated,
	uses_source: UsesSource,
}

struct Tests<'a> {
	noxi: &'a Noxi,
	flake: &'a LocalFlake,
	copy: Result<Copy, String>,
	outputs: Vec<String>,
	before: BTreeMap<String, Baseline>,
	graph: Graph,
}

/// The edit that was tried with a test.
struct Edit {
	source: String,
	lock: String,
	/// Inputs elsewhere that resolve to something else now.
	elsewhere: Vec<InputPath>,
}

impl Tests<'_> {
	/// Evaluate an output as it is, and in a copy in which nothing changed
	/// but the text of flake.nix and flake.lock.
	fn baseline(&self, output: &str) -> Baseline {
		let evaluate = |reference: &str| {
			self.noxi
				.apply(&format!("{reference}#{output}"), OUTPUT, &[])
		};
		let value = evaluate(&self.flake.reference);
		let uses_source = match (&value, &self.copy) {
			(Err(_), _) => UsesSource::No,
			(_, Err(error)) => UsesSource::Unknown(error.clone()),
			(Ok(value), Ok(copy)) => {
				let source = format!("# noxi: any edit\n{}", self.flake.source);
				let lock = format!("{}\n", self.flake.lock_text);
				match copy
					.write(&source, &lock)
					.and_then(|()| evaluate(&copy.reference))
				{
					Ok(edited) if edited == *value => UsesSource::No,
					Ok(_) => UsesSource::Yes,
					Err(error) => UsesSource::Unknown(error),
				}
			}
		};
		Baseline { value, uses_source }
	}

	fn overrides(&self, candidates: &[&Candidate]) -> Vec<String> {
		let mut result = Vec::new();
		let mut lock = |input: InputPath, target: &[String]| {
			let node = self.flake.lock.find_input(target).ok().flatten();
			if let Some(locked) = node.and_then(|node| self.flake.lock.nodes[node].locked.as_ref())
			{
				let mut attrs = locked.locked_ref.clone();
				attrs.input.attrs.remove("__final");
				result.extend([
					"--override-input".into(),
					show_path(&input),
					attrs.to_string(),
				]);
			}
		};
		for candidate in candidates {
			lock(candidate.input.clone(), &candidate.target);
			// The inputs of the shared input are shared with it.
			for path in self.graph.keys() {
				if path.len() > candidate.target.len() && path.starts_with(&candidate.target) {
					let mut input = candidate.input.clone();
					input.extend_from_slice(&path[candidate.target.len()..]);
					lock(input, path);
				}
			}
		}
		result
	}

	/// Evaluate the outputs with the candidates shared and try the edit.
	fn run(&self, candidates: &[&Candidate]) -> (Outcome, Option<Edit>) {
		let untested = |reason: String| (Outcome::NotTested(reason), None);
		if self.before.values().all(|before| before.value.is_err()) {
			return untested(if self.outputs.is_empty() {
				"the flake has no outputs to test for this system".into()
			} else {
				"none of the outputs evaluates as the flake is now".into()
			});
		}
		let overrides = self.overrides(candidates);
		// The graph the evaluations below see.
		let mut args = vec![
			"--json".to_owned(),
			"--no-pretty".into(),
			"--no-write-lock-file".into(),
			self.flake.reference.clone(),
		];
		args.extend_from_slice(&overrides);
		let tested = match self.noxi.run(&["flake", "metadata"], &args) {
			Ok(ran) if ran.ok => serde_json::from_str::<Value>(&ran.stdout)
				.map_err(|e| e.to_string())
				.and_then(|value| trial::parse_lock(&value["locks"].to_string(), "the test"))
				.and_then(|lock| trial::graph(&lock)),
			Ok(ran) => Err(ran.error()),
			Err(error) => Err(error.to_string()),
		};
		let tested = match tested {
			Ok(tested) => tested,
			Err(error) => return untested(format!("the inputs cannot be overridden: {error}")),
		};
		let edit = match self.edit(candidates, &tested) {
			Ok(edit) => edit,
			Err(error) => return untested(error),
		};
		let mut effect = Effect::default();
		for (output, baseline) in &self.before {
			let Ok(before) = &baseline.value else {
				continue;
			};
			// The edited copy is what the flake would be. An output with the
			// source of the flake in it always changes there, so what the
			// input does to it is seen in the flake as it is.
			let after = match (&baseline.uses_source, &self.copy) {
				(UsesSource::No, Ok(copy)) => {
					self.noxi
						.apply(&format!("{}#{output}", copy.reference), OUTPUT, &[])
				}
				_ => self.noxi.apply(
					&format!("{}#{output}", self.flake.reference),
					OUTPUT,
					&overrides,
				),
			};
			let list = match (after, &baseline.uses_source) {
				(Err(error), _) => {
					return (
						Outcome::Fails {
							output: output.clone(),
							error,
						},
						Some(edit),
					);
				}
				(Ok(after), _) if after != *before => &mut effect.changed,
				(_, UsesSource::No) => continue,
				(_, UsesSource::Yes) => &mut effect.source,
				(_, UsesSource::Unknown(_)) => &mut effect.unknown,
			};
			list.push(output.clone());
		}
		(Outcome::Evaluates(effect), Some(edit))
	}

	/// Try the `follows` lines in the copy. They have to lead to the inputs
	/// that are evaluated, `tested`.
	fn edit(&self, candidates: &[&Candidate], tested: &Graph) -> Result<Edit, String> {
		let copy = self
			.copy
			.as_ref()
			.map_err(|error| format!("the flake cannot be copied: {error}"))?;
		let mut source = self.flake.source.clone();
		for candidate in candidates {
			source = flake_edit::add_follows(&source, &candidate.input, &candidate.target)?;
		}
		let lock = copy
			.relock(self.noxi, &source, &self.flake.lock_text)
			.map_err(|error| format!("the edited copy cannot be locked: {error}"))?;
		let edited = trial::graph(&trial::parse_lock(&lock, "the copy's flake.lock")?)?;
		if edited != *tested {
			let path = edited
				.iter()
				.find(|(path, source)| tested.get(*path) != Some(source))
				.map(|(path, _)| path)
				.or_else(|| tested.keys().find(|path| !edited.contains_key(*path)));
			return Err(format!(
				"the edited copy locks '{}' differently from what an evaluation with the shared input sees",
				path.map(|path| show_path(path)).unwrap_or_default()
			));
		}
		let elsewhere = edited
			.iter()
			.filter(|(path, source)| {
				self.graph.get(*path) != Some(source)
					&& !candidates.iter().any(|c| path.starts_with(&c.input))
			})
			.map(|(path, _)| path.clone())
			.collect();
		Ok(Edit {
			source,
			lock,
			elsewhere,
		})
	}
}

pub(super) fn run(args: Arguments) -> Result<ExitCode, Failure> {
	let flake = LocalFlake::open(&args)?;
	let noxi = Noxi::new(&args);
	let apply = args.has("apply") || args.has("apply-changed");
	let test = args.has("test") || !args.parsed.operands.is_empty();
	if apply && !test {
		return Err(Failure::Usage(
			"--apply only writes edits that were tested: name outputs, or give --test".into(),
		));
	}
	let paths = first_paths(&flake.lock);
	let lock = Lock {
		required: required_by(&flake.lock, &paths),
		paths,
		lock: &flake.lock,
	};
	let groups = lock.groups();
	let opened = command_store::open(&args.parsed).ok();
	let store = opened.as_ref().map(|opened| &*opened.store as &dyn Store);

	let mut candidates: Vec<Candidate> = Vec::new();
	for group in &groups {
		for node in &group.nodes {
			if let Some(target) = lock.target(group, *node)
				&& version(lock.attrs(*node)) != version(lock.attrs(target))
			{
				candidates.push(Candidate {
					input: lock.paths[node].clone(),
					target: lock.paths[&target].clone(),
					same_place: project(lock.attrs(*node), "").1
						== project(lock.attrs(target), "").1,
					same_request: lock.original(*node) == lock.original(target),
					outcome: Outcome::NotTested("give outputs or --test to test it".into()),
				});
			}
		}
	}

	let system = system(&args);
	let secrets = flake.secrets(None);
	let mut outputs = Vec::new();
	let mut not_tested: Vec<(String, String)> = Vec::new();
	let mut before = BTreeMap::new();
	let mut together: Option<(Vec<usize>, Outcome, Option<Edit>)> = None;
	if test && !candidates.is_empty() {
		let named = &args.parsed.operands;
		let bare = |output: &str| output.trim_start_matches('.').to_owned();
		let shown = |path: &[String]| format!(".{}", flake_edit::attribute_path(path));
		outputs.clone_from(named);
		match trial::default_outputs(&noxi, &flake.reference, &system, args.has("all-systems")) {
			Ok(all) => {
				let known: BTreeSet<String> = named.iter().map(|output| bare(output)).collect();
				let rest = all
					.worth
					.iter()
					.map(|path| shown(path))
					.filter(|output| !known.contains(&bare(output)));
				// An edit reaches every output, not only the named ones.
				if apply || named.is_empty() {
					outputs.extend(rest);
				} else {
					not_tested.extend(rest.map(|output| (output, "it was not named".into())));
				}
				not_tested.extend(all.others.iter().map(|(path, reason)| {
					let below = known
						.iter()
						.any(|name| name.starts_with(&format!("{}.", bare(&shown(path)))));
					let reason = if below {
						"only what was named below it was tested".to_owned()
					} else {
						reason.clone()
					};
					(shown(path), reason)
				}));
				not_tested.retain(|(output, _)| !known.contains(&bare(output)));
			}
			Err(error) if apply || named.is_empty() => {
				return Err(Failure::Error(format!(
					"the outputs of the flake cannot be listed: {}",
					secrets.message(&error).text()
				)));
			}
			Err(error) => not_tested.push((
				"every output that was not named".into(),
				format!("the outputs of the flake cannot be listed: {error}"),
			)),
		}
		let mut tests = Tests {
			noxi: &noxi,
			flake: &flake,
			copy: flake.copy(),
			outputs: outputs.clone(),
			before: BTreeMap::new(),
			graph: trial::graph(&flake.lock).map_err(Failure::Error)?,
		};
		for output in &outputs {
			let baseline = tests.baseline(output);
			tests.before.insert(output.clone(), baseline);
		}
		let mut edits = Vec::new();
		for candidate in &mut candidates {
			let (outcome, edit) = tests.run(&[&*candidate]);
			candidate.outcome = outcome;
			edits.push(edit);
		}
		// Those to make at once: an input below another that is replaced
		// goes with it.
		let wanted: Vec<usize> = (0..candidates.len())
			.filter(|index| {
				let outcome = &candidates[*index].outcome;
				outcome.harmless()
					|| matches!(outcome, Outcome::Evaluates(_))
						&& (!apply || args.has("apply-changed"))
			})
			.collect();
		let chosen: Vec<usize> = wanted
			.iter()
			.copied()
			.filter(|index| {
				!wanted.iter().any(|other| {
					other != index
						&& candidates[*index]
							.input
							.starts_with(&candidates[*other].input)
				})
			})
			.collect();
		together = match chosen.as_slice() {
			[] => None,
			[only] => {
				let effect = match &candidates[*only].outcome {
					Outcome::Evaluates(effect) => effect.clone(),
					_ => unreachable!("only those that evaluate were chosen"),
				};
				Some((
					chosen.clone(),
					Outcome::Evaluates(effect),
					edits[*only].take(),
				))
			}
			_ => {
				let selected: Vec<&Candidate> =
					chosen.iter().map(|index| &candidates[*index]).collect();
				let (outcome, edit) = tests.run(&selected);
				Some((chosen.clone(), outcome, edit))
			}
		};
		before = tests.before;
	}

	let mut applied = None;
	// An output that was named and does not evaluate cannot tell what an edit
	// does to it.
	let untestable = args.parsed.operands.iter().find(|output| {
		before
			.get(*output)
			.is_some_and(|before| before.value.is_err())
	});
	if apply {
		applied = Some(match &together {
			_ if let Some(output) = untestable => Err(format!(
				"{output} does not evaluate as the flake is now, so the edits cannot be tested with it"
			)),
			None => Err("no candidate can be applied".to_owned()),
			Some((_, outcome, Some(edit)))
				if outcome.harmless()
					|| matches!(outcome, Outcome::Evaluates(_)) && args.has("apply-changed") =>
			{
				flake.publish(&edit.source, &edit.lock)
			}
			Some((_, outcome, _)) => Err(format!(
				"the edits together: {}, so nothing was written",
				outcome.name()
			)),
		});
	}

	let nodes = |group: &Group| -> Vec<Value> {
		group
			.nodes
			.iter()
			.map(|node| {
				let attrs = lock.attrs(*node);
				json!({
					"input": show_path(&lock.paths[node]),
					"original": seal::reference(&lock.original(*node)).text(),
					"rev": revision(attrs),
					"narHash": text(attrs, "narHash"),
					"lastModified": date(attrs),
					"size": source_size(store, attrs),
					"requiredBy": lock.required.get(node).into_iter().flatten().map(|(path, follows)| json!({
						"input": show_path(path),
						"follows": follows,
					})).collect::<Vec<_>>(),
				})
			})
			.collect()
	};
	let mut report = json!({
		"flake": flake.dir,
		"groups": groups.iter().map(|group| {
			let versions: BTreeSet<String> = group.nodes.iter().map(|node| version(lock.attrs(*node))).collect();
			json!({
				"source": group.key,
				// Sources whose revision is unknown cannot be told apart.
				"versions": (!versions.contains("unknown")).then_some(versions.len()),
				"nodes": nodes(group),
			})
		}).collect::<Vec<_>>(),
		"candidates": candidates.iter().map(|candidate| json!({
			"input": show_path(&candidate.input),
			"follows": show_path(&candidate.target),
			"edit": flake_edit::follows_line(&candidate.input, &candidate.target),
			"sameLocation": candidate.same_place,
			"sameReference": candidate.same_request,
			"test": candidate.outcome.json(),
		})).collect::<Vec<_>>(),
		"tested": test.then(|| json!({
			"system": system,
			"outputs": outputs.iter().map(|output| {
				let baseline = before.get(output);
				let (uses_source, reason) = match baseline.map(|before| &before.uses_source) {
					Some(UsesSource::No) => (Some(false), None),
					Some(UsesSource::Yes) => (Some(true), None),
					Some(UsesSource::Unknown(reason)) => (None, Some(reason)),
					None => (None, None),
				};
				match baseline.map(|before| &before.value) {
					Some(Err(error)) => json!({"output": output, "error": error, "usesSource": null, "reason": null}),
					_ => json!({"output": output, "error": null, "usesSource": uses_source, "reason": reason}),
				}
			}).collect::<Vec<_>>(),
			"notTested": not_tested.iter().map(|(output, reason)| json!({
				"output": output,
				"reason": reason,
			})).collect::<Vec<_>>(),
		})),
		"together": together.as_ref().map(|(chosen, outcome, edit)| json!({
			"inputs": chosen.iter().map(|index| show_path(&candidates[*index].input)).collect::<Vec<_>>(),
			"test": outcome.json(),
			"alsoAffects": edit.iter().flat_map(|edit| &edit.elsewhere).map(|path| show_path(path)).collect::<Vec<_>>(),
		})),
		"applied": match &applied {
			None => Value::Null,
			Some(Ok(())) => json!({"written": true, "error": null}),
			Some(Err(error)) => json!({"written": false, "error": error}),
		},
	});
	secrets.seal_report(&mut report);
	if args.has("json") {
		print_json(&args.parsed, &report)?;
	} else {
		trial::print(&render(&report))?;
	}
	let undone = test
		&& candidates
			.iter()
			.any(|candidate| matches!(candidate.outcome, Outcome::NotTested(_)));
	Ok(if undone || matches!(applied, Some(Err(_))) {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	})
}

/// The system whose outputs are meant.
pub(super) fn system(args: &Arguments) -> String {
	args.parsed
		.settings
		.get("system")
		.map(str::to_owned)
		.unwrap_or_else(|| format!("{}-linux", std::env::consts::ARCH))
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
	value.as_array().into_iter().flatten()
}

fn strings(value: &Value) -> Vec<&str> {
	list(value).filter_map(Value::as_str).collect()
}

fn string(value: &Value) -> &str {
	value.as_str().unwrap_or("unknown")
}

fn outcome_text(out: &mut String, test: &Value, indent: &str) {
	let changed = strings(&test["changed"]);
	let _ = match string(&test["result"]) {
		"not tested" => writeln!(out, "{indent}not tested: {}", string(&test["reason"])),
		"does not evaluate" => writeln!(
			out,
			"{indent}cannot be shared as it is: {} no longer evaluates: {}",
			string(&test["output"]),
			string(&test["error"])
		),
		_ if !changed.is_empty() => writeln!(
			out,
			"{indent}the tested outputs evaluate, and these get another derivation, which was not built: {}",
			changed.join(", ")
		),
		"evaluates, derivations unchanged" => writeln!(
			out,
			"{indent}the tested outputs evaluate to the same derivations"
		),
		_ => writeln!(
			out,
			"{indent}the shared input changes no derivation of the tested outputs"
		),
	};
	for (list, what) in [
		(
			&test["changedByAnyEdit"],
			"these have the source of the flake in them, so this edit changes them, as any edit does",
		),
		(
			&test["notComparable"],
			"what an edit of the flake does to these is not known (the reason is below)",
		),
	] {
		let outputs = strings(list);
		if !outputs.is_empty() {
			let _ = writeln!(out, "{indent}{what}: {}", outputs.join(", "));
		}
	}
}

fn render(report: &Value) -> String {
	let mut out = String::new();
	let groups: Vec<&Value> = list(&report["groups"]).collect();
	if groups.is_empty() {
		let _ = writeln!(
			out,
			"no source is locked more than once in {}/flake.lock",
			string(&report["flake"])
		);
	}
	for group in groups {
		let nodes: Vec<&Value> = list(&group["nodes"]).collect();
		let versions = group["versions"].as_u64();
		let _ = writeln!(
			out,
			"{}: {} at {}",
			string(&group["source"]),
			plural(nodes.len(), "lock entry", "lock entries"),
			versions.map_or("unknown revisions".into(), |versions| plural(
				versions as usize,
				"revision",
				"revisions"
			))
		);
		for node in &nodes {
			let revision = node["rev"].as_str().or(node["narHash"].as_str());
			let revision = revision.unwrap_or("unknown revision");
			let revision = if node["rev"].is_string() {
				revision.get(..12).unwrap_or(revision)
			} else {
				revision
			};
			let _ = writeln!(
				out,
				"  {}  {revision}  {}  {}  {}",
				string(&node["input"]),
				node["lastModified"].as_str().unwrap_or("date unknown"),
				node["size"]
					.as_u64()
					.map_or("size unknown (not in the store)".into(), size),
				string(&node["original"]),
			);
			let followers: Vec<&str> = list(&node["requiredBy"])
				.filter(|entry| entry["follows"] == true)
				.map(|entry| string(&entry["input"]))
				.collect();
			if !followers.is_empty() {
				let _ = writeln!(out, "    also used by {}", followers.join(", "));
			}
		}
		if versions == Some(1) {
			let _ = writeln!(
				out,
				"  the entries are the same source, so they take no more space than one"
			);
		}
	}
	let candidates: Vec<&Value> = list(&report["candidates"]).collect();
	if !candidates.is_empty() {
		let _ = writeln!(out, "\ncandidates for sharing:");
	}
	for candidate in &candidates {
		let _ = writeln!(
			out,
			"  {} -> {}\n    {}",
			string(&candidate["input"]),
			string(&candidate["follows"]),
			string(&candidate["edit"])
		);
		if candidate["sameLocation"] != true {
			let _ = writeln!(
				out,
				"    they come from different places that publish the same project"
			);
		} else if candidate["sameReference"] != true {
			let _ = writeln!(
				out,
				"    they ask for different versions, such as another branch"
			);
		}
		outcome_text(&mut out, &candidate["test"], "    ");
	}
	if report["tested"].is_object() && !candidates.is_empty() {
		let _ = writeln!(
			out,
			"\ntested by evaluation for {}, without building:",
			string(&report["tested"]["system"])
		);
		for output in list(&report["tested"]["outputs"]) {
			let _ = match output["error"].as_str() {
				Some(error) => writeln!(
					out,
					"  {}: left out, it does not evaluate as the flake is now: {error}",
					string(&output["output"])
				),
				None => writeln!(
					out,
					"  {}{}",
					string(&output["output"]),
					match (output["usesSource"].as_bool(), output["reason"].as_str()) {
						(Some(true), _) =>
							", which uses the source of the flake: any edit changes it".into(),
						(None, Some(reason)) => format!(
							", but not in a copy whose flake.nix has another comment: {reason}"
						),
						_ => String::new(),
					}
				),
			};
		}
		let mut reasons: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
		for output in list(&report["tested"]["notTested"]) {
			reasons
				.entry(string(&output["reason"]))
				.or_default()
				.push(string(&output["output"]));
		}
		if !reasons.is_empty() {
			let _ = writeln!(out, "not tested:");
		}
		for (reason, outputs) in reasons {
			let _ = writeln!(out, "  {}: {reason}", outputs.join(", "));
		}
	}
	let together = &report["together"];
	if together.is_object() {
		let inputs = strings(&together["inputs"]);
		if inputs.len() > 1 {
			let _ = writeln!(out, "\n{} together:", inputs.join(", "));
			outcome_text(&mut out, &together["test"], "  ");
		}
		let elsewhere = strings(&together["alsoAffects"]);
		if !elsewhere.is_empty() {
			let _ = writeln!(
				out,
				"the edit also changes what these inputs resolve to: {}",
				elsewhere.join(", ")
			);
		}
	}
	let applied = &report["applied"];
	if applied["written"] == true {
		let _ = writeln!(
			out,
			"\nwrote flake.nix and flake.lock with the edits of {}",
			strings(&together["inputs"]).join(", ")
		);
	} else if let Some(error) = applied["error"].as_str() {
		let _ = writeln!(out, "\nnothing was written: {error}");
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn key(attrs: &[(&str, &str)]) -> String {
		let attrs: Attrs = attrs
			.iter()
			.map(|(name, value)| ((*name).to_owned(), Attr::from(*value)))
			.collect();
		project(&attrs, "").0
	}

	#[test]
	fn a_project_is_recognised_wherever_it_is_fetched_from() {
		let github = key(&[("type", "github"), ("owner", "NixOS"), ("repo", "nixpkgs")]);
		for url in [
			"https://github.com/nixos/nixpkgs.git",
			"https://channels.nixos.org/nixpkgs-unstable/nixexprs.tar.zst",
			"https://releases.nixos.org/nixos/25.11/nixos-25.11.1.abc/nixexprs.tar.xz",
			"https://api.flakehub.com/f/pinned/NixOS/nixpkgs/0.1.1/source.tar.gz",
		] {
			assert_eq!(key(&[("type", "tarball"), ("url", url)]), github, "{url}");
		}
		for other in [
			"https://releases.nixos.org/nix/nix-2.35.2/nix-2.35.2.tar.xz",
			"https://example.org/nixpkgs/nixexprs.tar.xz",
			"https://github.com/me/nixpkgs",
		] {
			assert_ne!(
				key(&[("type", "tarball"), ("url", other)]),
				github,
				"{other}"
			);
		}
	}
}
