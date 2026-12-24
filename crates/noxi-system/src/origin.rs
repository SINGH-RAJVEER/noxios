//! Where a changed derivation comes from: the flake input whose update
//! changed it, or the configuration, and which option there defines it.
//!
//! Neither is recorded in a derivation. The input is found by evaluating
//! the configuration again with the lock file the running system was built
//! from: what still differs then was not changed by an input. The option is
//! known for the derivations NixOS itself generates, by their names, and
//! the module system says which files define it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use nix_compat::nixcpp::settings::Settings;
use nix_compat::store_path::StorePath;
use noxi_commands::nix::target::{self, Overrides, Source};
use serde_json::{Value, json};

use crate::engine::{Target, evaluate, quietly, source};
use crate::explain::{Build, Cause, Explanation, changed_against, compare_against};
use crate::flake::diff_locks;
use crate::rebuild::{BuildRequest, TOPLEVEL};

/// What a changed derivation is attributed to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Origin {
	/// It was not asked for.
	#[default]
	NotTraced,
	/// It differs with the earlier lock file too.
	Configuration,
	/// These inputs.
	Inputs(Inputs),
	/// These inputs, and the configuration as well: with the earlier lock
	/// file it still differs from the running system.
	Both(Inputs),
	Unknown(String),
}

/// Flake inputs that changed a derivation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inputs {
	pub names: Vec<String>,
	/// Each of them did, and no other, rather than at least one of them.
	pub each: bool,
	/// Those that could not be told apart from the others, because the
	/// configuration does not evaluate when only that one is the earlier one.
	pub untested: Vec<String>,
	/// Those that the configuration does not evaluate without when they are
	/// the earlier ones together, so that it is not known what they do.
	pub untested_together: Vec<String>,
}

impl Inputs {
	fn text(&self) -> String {
		match &self.names[..] {
			[input] => format!("flake input {input}"),
			names if self.each => format!("the flake inputs {}", names.join(" and ")),
			names => {
				let untested = if !self.untested.is_empty() {
					format!(" ({} could not be tested alone)", self.untested.join(", "))
				} else if !self.untested_together.is_empty() {
					format!(
						" ({} could not be tested together)",
						self.untested_together.join(", ")
					)
				} else {
					String::new()
				};
				format!(
					"at least one of the flake inputs {}{untested}",
					names.join(", ")
				)
			}
		}
	}

	/// Which of `inputs`, which together changed a build, did so. `alone`
	/// says for each whether the build changes when only that one is reverted,
	/// if that was asked and could be tested, and `together` whether it does
	/// when all of the given ones are. An input is only named for certain when
	/// all were tested, when it and the others that are named are all it takes,
	/// and when no one of them does as well without the others: a change that
	/// any of several inputs is enough for does not show when one of them is
	/// reverted, and one that several inputs cancel out in each other shows
	/// only then.
	fn blamed(
		inputs: &BTreeSet<String>,
		alone: &[(String, Option<bool>)],
		together: impl Fn(&BTreeSet<String>) -> Option<bool>,
	) -> Self {
		let all = |untested, untested_together: BTreeSet<String>| Inputs {
			names: inputs.iter().cloned().collect(),
			each: inputs.len() == 1,
			untested,
			untested_together: untested_together.into_iter().collect(),
		};
		let which = |result: Option<bool>| -> BTreeSet<String> {
			alone
				.iter()
				.filter(|(_, changed)| *changed == result)
				.map(|(input, _)| input.clone())
				.collect()
		};
		let (found, untested) = (which(Some(true)), which(None));
		if found.is_empty() || !untested.is_empty() {
			return all(untested.into_iter().collect(), BTreeSet::new());
		}
		// What reverting several of them has to show. One that is reverted
		// alone was tested already.
		let others = (inputs - &found, false);
		let but_one = found.iter().map(|input| {
			let mut rest = found.clone();
			rest.remove(input);
			(rest, true)
		});
		for (reverted, expected) in std::iter::once(others).chain(but_one) {
			if reverted.len() < 2 {
				continue;
			}
			match together(&reverted) {
				Some(changed) if changed == expected => {}
				Some(_) => return all(Vec::new(), BTreeSet::new()),
				None => return all(Vec::new(), reverted),
			}
		}
		Inputs {
			names: found.into_iter().collect(),
			each: true,
			..Inputs::default()
		}
	}
}

impl Origin {
	pub(crate) fn text(&self) -> Option<String> {
		Some(match self {
			Origin::NotTraced => return None,
			Origin::Configuration => "changed by the configuration".to_owned(),
			Origin::Inputs(inputs) => format!("changed by {}", inputs.text()),
			Origin::Both(inputs) => {
				format!("changed by {} and by the configuration", inputs.text())
			}
			Origin::Unknown(reason) => {
				format!("whether the configuration or an input changed it is not known: {reason}")
			}
		})
	}

	pub(crate) fn json(&self) -> Value {
		match self {
			Origin::NotTraced => Value::Null,
			Origin::Configuration => json!({ "kind": "configuration" }),
			Origin::Inputs(inputs) => {
				json!({ "kind": "inputs", "inputs": inputs.names, "each": inputs.each, "untested": inputs.untested, "untested_together": inputs.untested_together })
			}
			Origin::Both(inputs) => {
				json!({ "kind": "both", "inputs": inputs.names, "each": inputs.each, "untested": inputs.untested, "untested_together": inputs.untested_together })
			}
			Origin::Unknown(reason) => json!({ "kind": "unknown", "reason": reason }),
		}
	}
}

/// The option that defines a derivation, and the files that set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionSource {
	pub option: String,
	pub files: Vec<String>,
}

impl OptionSource {
	pub(crate) fn text(&self) -> String {
		// Files of a flake are read from its copy in the store.
		let shown = |file: &String| -> String {
			file.strip_prefix("/nix/store/")
				.and_then(|rest| rest.split_once('/'))
				.map_or_else(|| file.clone(), |(_, rest)| rest.to_owned())
		};
		if self.files.is_empty() {
			format!("defined by {}", self.option)
		} else {
			format!(
				"defined by {} in {}",
				self.option,
				self.files.iter().map(shown).collect::<Vec<_>>().join(", ")
			)
		}
	}
}

/// The lock file of the running system and the one to build from.
#[derive(Clone, Debug, PartialEq)]
pub struct Locks {
	pub old: Value,
	pub new: Value,
}

/// What to trace.
#[derive(Clone, Debug, PartialEq)]
pub struct Trace {
	/// Why there are no locks to compare otherwise.
	pub locks: Result<Locks, String>,
	/// Evaluate once for every changed input rather than once for all.
	pub each_input: bool,
	/// Standard error is this process's own.
	pub owns_stderr: bool,
}

/// Fill in the origin and the option of each root cause.
pub(crate) fn trace(
	request: &BuildRequest,
	include: &[String],
	settings: &Settings,
	trace: &Trace,
	target: &Target,
	explanation: &mut Explanation,
) {
	let traced = |build: &Build| {
		build.is_root() && matches!(build.cause, Cause::Changed { .. } | Cause::Added { .. })
	};
	if !explanation.builds.iter().any(traced) {
		return;
	}
	let names: BTreeSet<String> = explanation
		.builds
		.iter()
		.map(|build| build.derivation.clone())
		.collect();
	let with_lock = |lock: &Value| -> Result<(tempfile::NamedTempFile, Overrides), String> {
		let file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
		std::fs::write(file.path(), lock.to_string()).map_err(|e| e.to_string())?;
		let overrides = Overrides {
			reference_lock_file: Some(file.path().to_owned()),
			no_write_lock_file: true,
			include: Vec::new(),
		};
		Ok((file, overrides))
	};
	// Where flake.nix asks for something else than the lock file has, the
	// evaluation resolves that anew, and says nothing about the lock file.
	let is_used = |lock: &Value| -> Result<(), String> {
		let (_file, overrides) = with_lock(lock)?;
		let (locked, _) = quietly(trace.owns_stderr, || {
			target::uses_lock_file(settings.clone(), &request.source, &overrides)
		});
		match locked {
			Ok(true) => Ok(()),
			Ok(false) => Err(
				"flake.nix asks for other inputs than the lock file of the running system has"
					.to_owned(),
			),
			Err(_) => Err(
				"the lock file of the running system cannot be compared with flake.nix".to_owned(),
			),
		}
	};
	let evaluated = |lock: &Value| -> Result<StorePath, String> {
		let (_file, overrides) = with_lock(lock)?;
		let (other, output) = quietly(trace.owns_stderr, || evaluate(request, &overrides));
		other.map(|other| other.drv).map_err(|_| {
			let failed =
				"the configuration does not evaluate with the lock file of the running system";
			match last_error(&output) {
				Some(cause) => format!("{failed}: {cause}"),
				None => failed.to_owned(),
			}
		})
	};
	let changed_with = |lock: &Value| -> Result<BTreeSet<String>, String> {
		Ok(changed_against(
			target.store.as_ref(),
			&target.drv,
			&evaluated(lock)?,
			&names,
		))
	};
	// Changed by the inputs, and of those, the ones the configuration
	// changed too: their counterparts with the earlier lock file still
	// differ from the running system.
	let baseline = explanation
		.baseline
		.as_deref()
		.and_then(|path| StorePath::from_absolute_path(path.as_bytes()).ok());
	let changed_by_inputs = |lock: &Value| -> Result<(BTreeSet<String>, BTreeSet<String>), String> {
		is_used(lock)?;
		let old = evaluated(lock)?;
		let store = target.store.as_ref();
		let (changed, pairs) = compare_against(store, &target.drv, &old, &names);
		let Some(baseline) = &baseline else {
			return Ok((changed, BTreeSet::new()));
		};
		// A build that is the same with both lock files is its own
		// counterpart, and explains itself rather than what needs it.
		let counterparts: BTreeSet<String> = pairs
			.values()
			.map(|drv| drv.to_absolute_path())
			.chain(names.iter().cloned())
			.collect();
		let configured = changed_against(store, &old, baseline, &counterparts);
		let both = changed
			.iter()
			.filter(|name| {
				pairs
					.get(*name)
					.is_some_and(|old| configured.contains(&old.to_absolute_path()))
			})
			.cloned()
			.collect();
		Ok((changed, both))
	};
	let origin: Box<dyn Fn(&str) -> Origin> = match &trace.locks {
		Err(reason) => {
			let reason = reason.clone();
			Box::new(move |_| Origin::Unknown(reason.clone()))
		}
		Ok(locks) => {
			let inputs: BTreeSet<String> = diff_locks(&locks.old, &locks.new)
				.changes
				.iter()
				.map(|change| {
					let name = change.input.as_str();
					name.split('/').next().unwrap_or(name).to_owned()
				})
				.collect();
			if inputs.is_empty() {
				match is_used(&locks.old) {
					Ok(()) => Box::new(|_| Origin::Configuration),
					Err(reason) => Box::new(move |_| Origin::Unknown(reason.clone())),
				}
			} else {
				match changed_by_inputs(&locks.old) {
					Err(reason) => Box::new(move |_| Origin::Unknown(reason.clone())),
					Ok((changed, both)) => {
						// The builds that change when these inputs are reverted.
						let reverted = |inputs: &mut dyn Iterator<Item = &String>| {
							let mut lock = locks.new.clone();
							for input in inputs {
								lock = revert(&lock, &locks.old, input)?;
							}
							changed_with(&lock).ok()
						};
						let mut single = Vec::new();
						if trace.each_input && inputs.len() > 1 {
							for input in &inputs {
								let changed = reverted(&mut std::iter::once(input));
								single.push((input.clone(), changed));
							}
						}
						// By the inputs that are reverted: most builds need the
						// same ones.
						let several = RefCell::new(BTreeMap::new());
						Box::new(move |name| {
							if !changed.contains(name) {
								return Origin::Configuration;
							}
							let has = |changed: &Option<BTreeSet<String>>| {
								changed.as_ref().map(|changed| changed.contains(name))
							};
							let alone: Vec<_> = single
								.iter()
								.map(|(input, changed)| (input.clone(), has(changed)))
								.collect();
							let found = Inputs::blamed(&inputs, &alone, |together| {
								has(several
									.borrow_mut()
									.entry(together.clone())
									.or_insert_with(|| reverted(&mut together.iter())))
							});
							if both.contains(name) {
								Origin::Both(found)
							} else {
								Origin::Inputs(found)
							}
						})
					}
				}
			}
		}
	};
	let mut queries = Vec::new();
	for (index, build) in explanation.builds.iter_mut().enumerate() {
		if traced(build) {
			build.origin = origin(&build.derivation);
			if let Some(query) = Query::of(build) {
				queries.push((index, query));
			}
		}
	}
	let asked: Vec<&Query> = queries.iter().map(|(_, query)| query).collect();
	let (files, _) = quietly(trace.owns_stderr, || {
		defining_files(request, include, settings, &asked)
	});
	for (position, (index, query)) in queries.into_iter().enumerate() {
		explanation.builds[index].option = Some(OptionSource {
			option: query.name(),
			files: files
				.as_ref()
				.and_then(|files| files.get(position).cloned())
				.unwrap_or_default(),
		});
	}
}

/// The last error in the evaluator's report `output`, which is the cause of
/// those before it.
fn last_error(output: &str) -> Option<String> {
	let plain = nix_compat::log::filter_ansi_escapes(output.as_bytes(), true);
	let plain = String::from_utf8_lossy(&plain).into_owned();
	let error = plain
		.lines()
		.rev()
		.find_map(|line| line.trim().strip_prefix("error:"))
		.map(str::trim)
		.filter(|error| !error.is_empty())?;
	let shown = error.split(' ').map(|word| {
		let url = word.trim_start_matches(['\'', '"', '(', '<']);
		let quote = &word[..word.len() - url.len()];
		format!("{quote}{}", noxi_glue::fetch::without_credentials(url))
	});
	Some(shown.collect::<Vec<_>>().join(" "))
}

/// `lock` with the root input `input` as `old` has it.
fn revert(lock: &Value, old: &Value, input: &str) -> Option<Value> {
	let root = |lock: &Value| lock["root"].as_str().map(str::to_owned);
	let start = old["nodes"][root(old)?.as_str()]["inputs"]
		.get(input)?
		.as_str()?
		.to_owned();
	let mut lock = lock.clone();
	let new_root = root(&lock)?;
	let renamed = |name: &str| format!("{name}-of-the-running-system");
	let mut seen = BTreeSet::from([start.clone()]);
	let mut queue = vec![start.clone()];
	while let Some(name) = queue.pop() {
		let mut node = old["nodes"].get(&name)?.clone();
		if let Some(inputs) = node.get_mut("inputs").and_then(Value::as_object_mut) {
			for target in inputs.values_mut() {
				// Paths that follow another input stay as they are.
				let Some(name) = target.as_str().map(str::to_owned) else {
					continue;
				};
				*target = json!(renamed(&name));
				if seen.insert(name.clone()) {
					queue.push(name);
				}
			}
		}
		lock["nodes"][renamed(&name)] = node;
	}
	lock["nodes"][new_root]["inputs"][input] = json!(renamed(&start));
	Some(lock)
}

/// Definitions to look for.
struct Query {
	option: &'static [&'static str],
	/// The attribute a definition has to have, or its last path component.
	attribute: Option<String>,
	/// The package a definition has to list.
	package: Option<String>,
}

impl Query {
	/// The option NixOS makes a derivation from, by its name.
	fn of(build: &Build) -> Option<Self> {
		let attribute = |option, attribute: &str| {
			Some(Query {
				option,
				attribute: Some(attribute.to_owned()),
				package: None,
			})
		};
		if let Cause::Added { to } = &build.cause
			&& to == "system-path"
		{
			return Some(Query {
				option: &["environment", "systemPackages"],
				attribute: None,
				package: Some(build.name.clone()),
			});
		}
		if let Some(script) = build.name.strip_prefix("unit-script-") {
			const STAGES: [&str; 6] = [
				"-pre-start",
				"-post-start",
				"-pre-stop",
				"-post-stop",
				"-start",
				"-reload",
			];
			let service = STAGES
				.iter()
				.find_map(|stage| script.strip_suffix(stage))
				.or_else(|| script.strip_suffix("-stop"))?;
			return attribute(&["systemd", "services"], service);
		}
		if let Some(unit) = build.name.strip_prefix("unit-") {
			let (name, kind) = unit.rsplit_once('.')?;
			let option: &[&str] = match kind {
				"service" => &["systemd", "services"],
				"timer" => &["systemd", "timers"],
				"socket" => &["systemd", "sockets"],
				"target" => &["systemd", "targets"],
				"path" => &["systemd", "paths"],
				"slice" => &["systemd", "slices"],
				_ => return None,
			};
			return attribute(option, name);
		}
		if let Some(name) = build.name.strip_prefix("etc-") {
			return attribute(&["environment", "etc"], name);
		}
		let option: &[&str] = match build.name.as_str() {
			"system-path" => &["environment", "systemPackages"],
			"users-groups.json" => &["users", "users"],
			"nix.conf" => &["nix", "settings"],
			_ => return None,
		};
		Some(Query {
			option,
			attribute: None,
			package: None,
		})
	}

	fn name(&self) -> String {
		let mut name = self.option.join(".");
		if let Some(attribute) = &self.attribute {
			if attribute
				.chars()
				.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
			{
				name.push_str(&format!(".{attribute}"));
			} else {
				name.push_str(&format!(".\"{attribute}\""));
			}
		}
		name
	}
}

/// The files whose definitions match each query. A configuration without a
/// module system's `options` has none.
fn defining_files(
	request: &BuildRequest,
	include: &[String],
	settings: &Settings,
	queries: &[&Query],
) -> Option<Vec<Vec<String>>> {
	if queries.is_empty() {
		return None;
	}
	const FUNCTION: &str = r#"queries: system: let
	attempt = default: value: let result = builtins.tryEval value; in if result.success then result.value else default;
	get = path: builtins.foldl' (set: name: if builtins.isAttrs set && set ? ${name} then set.${name} else { }) (system.options or { }) path;
	named = package: value: builtins.isAttrs value && (value.name or null) == package;
	matches = query: value:
		if query.attribute != null then builtins.isAttrs value && builtins.any (name: name == query.attribute || baseNameOf name == query.attribute) (builtins.attrNames value)
		else if query.package != null then builtins.isList value && builtins.any (item: attempt false (named query.package item)) value
		else true;
	files = query: map (definition: builtins.unsafeDiscardStringContext (toString definition.file)) (builtins.filter (definition: attempt false (matches query definition.value)) (attempt [ ] ((get query.option).definitionsWithLocations or [ ])));
	unique = list: builtins.attrNames (builtins.listToAttrs (map (name: { inherit name; value = null; }) list));
in map (query: unique (files query)) queries"#;
	let queries: Vec<Value> = queries
		.iter()
		.map(|query| {
			json!({
				"option": query.option,
				"attribute": query.attribute,
				"package": query.package,
			})
		})
		.collect();
	let literal = Value::from(queries)
		.to_string()
		.replace('\\', "\\\\")
		.replace('"', "\\\"")
		.replace("${", "\\${");
	let apply = format!("({FUNCTION}) (builtins.fromJSON \"{literal}\")");
	let attribute = request.attribute.strip_suffix(TOPLEVEL)?;
	let attribute = attribute.strip_suffix('.').unwrap_or(attribute);
	let configuration = match source(request) {
		Source::Flake(_) => Source::Flake(format!("{}#{attribute}", request.source)),
		Source::File { path, .. } => Source::File {
			path,
			attribute: attribute.to_owned(),
		},
	};
	let overrides = Overrides {
		no_write_lock_file: true,
		include: include.to_vec(),
		..Overrides::default()
	};
	let text = target::eval_json(settings.clone(), &configuration, &overrides, &apply)
		.ok()?
		.ok()?;
	serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_cause_is_the_last_error_without_credentials() {
		let output = "error:\n       … while fetching\n\n       \u{1b}[31merror:\u{1b}[0m unable to download 'https://user:secret@host/x'\n       note: y\n";
		assert_eq!(
			last_error(output).as_deref(),
			Some("unable to download 'https://host/x'")
		);
		assert_eq!(last_error("warning: x"), None);
	}

	#[test]
	fn an_input_is_only_named_when_it_explains_the_whole_change() {
		let set = |names: &str| -> BTreeSet<String> {
			names.split_terminator(' ').map(str::to_owned).collect()
		};
		let blamed = |inputs: &str, found: &str, untested: &str, others: Option<bool>| {
			let (inputs, found, untested) = (set(inputs), set(found), set(untested));
			let alone: Vec<_> = inputs
				.iter()
				.map(|input| {
					let changed = found.contains(input);
					(
						input.clone(),
						(!untested.contains(input)).then_some(changed),
					)
				})
				.collect();
			// Several of those that were found always change it.
			let together = |reverted: &BTreeSet<String>| {
				if reverted.is_disjoint(&found) {
					others
				} else {
					Some(true)
				}
			};
			Inputs::blamed(&inputs, &alone, together).text()
		};
		assert_eq!(blamed("a b", "a b", "", None), "the flake inputs a and b");
		assert_eq!(blamed("a b", "b", "", None), "flake input b");
		assert_eq!(blamed("a b c", "c", "", Some(false)), "flake input c");
		assert_eq!(
			blamed("a b c d", "a b c", "", None),
			"the flake inputs a and b and c"
		);
		// Either of the others is enough for the rest of the change.
		assert_eq!(
			blamed("a b c", "c", "", Some(true)),
			"at least one of the flake inputs a, b, c"
		);
		assert_eq!(
			blamed("a b c", "c", "", None),
			"at least one of the flake inputs a, b, c (a, b could not be tested together)"
		);
		// `a` and `b` cancel each other out: only `c` changed the build.
		let alone = ["a", "b", "c"].map(|input| (input.to_owned(), Some(true)));
		let cancelled = Inputs::blamed(&set("a b c"), &alone, |reverted| {
			Some(*reverted != set("a b"))
		});
		assert!(!cancelled.each);
		assert_eq!(cancelled.names, ["a", "b", "c"]);
		assert_eq!(
			blamed("a b", "b", "a", Some(false)),
			"at least one of the flake inputs a, b (a could not be tested alone)"
		);
		assert_eq!(
			blamed("a b", "", "", None),
			"at least one of the flake inputs a, b"
		);
		let untraced = Inputs::blamed(&set("a"), &[], |_| None);
		assert_eq!(
			(untraced.text().as_str(), untraced.each),
			("flake input a", true)
		);
	}

	#[test]
	fn one_input_is_reverted_with_what_it_brings() {
		let lock = |rev: &str| {
			json!({ "root": "root", "nodes": {
				"root": { "inputs": { "a": "a", "b": "b" } },
				"a": { "inputs": { "c": "c", "b": ["b"] }, "locked": { "rev": format!("a{rev}") } },
				"b": { "locked": { "rev": format!("b{rev}") } },
				"c": { "locked": { "rev": format!("c{rev}") } },
			}})
		};
		let reverted = revert(&lock("2"), &lock("1"), "a").unwrap();
		let changes: Vec<String> = diff_locks(&lock("1"), &reverted)
			.changes
			.iter()
			.map(|change| change.input.clone())
			.collect();
		assert_eq!(changes, ["b"]);
		assert_eq!(revert(&lock("2"), &lock("1"), "z"), None);
	}
}
