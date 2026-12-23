//! `noxi inputs releases`: which releases of Nixpkgs and Home Manager a flake
//! combines, read from their sources and from the configurations, and a
//! migration of one input that is tried before it is offered.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::process::ExitCode;

use noxi_flakeref::lockfile::{LockFile, ROOT};
use serde_json::{Value, json};

use super::super::command_store::print_json;
use super::duplicates::first_paths;
use super::trial::{self, Copy, InputPath, LocalFlake, Noxi, OUTPUT, show_path};
use super::{Arguments, flake_edit, seal};
use crate::cli::Failure;
use crate::instantiate::nix_string_literal;

pub(super) const USAGE: &str =
	"Usage: noxi inputs releases [--flake DIR] [--json] [CONFIGURATION...]
       noxi inputs releases --migrate [--change INPUT] [--url URL] [--apply] CONFIGURATION...

Show which releases of Nixpkgs and Home Manager a flake locks, read from the
sources themselves and not from the names of branches. With CONFIGURATIONs,
such as nixosConfigurations.host or homeConfigurations.user, evaluate them and
show the releases that each one really combines: that of Home Manager with
those of the `lib` and the `pkgs` that the modules of each user get, which is
what Home Manager itself compares. A module that is added for the evaluation
reads them; it needs the `extendModules` of the configuration, and without it
the answer is not known.

With --migrate, look for a version of the Home Manager input whose release is
that of the Nixpkgs the configurations use. Each version is locked in a
temporary copy of the flake, which can fetch it, its release is read, and the
configurations are evaluated with it. A version with which another
configuration of the flake no longer evaluates, or no longer matches, is not
taken. Nothing is built, and other outputs are named as not evaluated.

  --change INPUT  change this input instead, such as nixpkgs
  --url URL       try this URL for the input instead of the usual branches
  --apply         write the URL and the lock file that were tried
  --json          print JSON

`stateVersion` does not have to match a release and is never changed. The exit
status is 0 if every named configuration was evaluated and none has a mismatch,
1 if one has or if a requested migration was not done, and 2 if it is not
known, as without CONFIGURATIONs.";

const NIXPKGS: &str = "nixpkgs";
const HOME_MANAGER: &str = "home-manager";

/// What a source says it is.
const SOURCE: &str = "input: let
	source = input.outPath;
	has = file: builtins.pathExists (source + \"/\" + file);
	text = value: if builtins.isString value then builtins.unsafeDiscardStringContext value else null;
in if has \"lib/trivial.nix\" && has \"pkgs/top-level/all-packages.nix\" then
	{ kind = \"nixpkgs\"; release = text (import (source + \"/lib\")).trivial.release; from = \"lib.trivial.release\"; }
else if has \"modules/home-environment.nix\" && has \"modules/misc/version.nix\" then
	if has \"release.json\" then
		let info = builtins.fromJSON (builtins.readFile (source + \"/release.json\"));
		in { kind = \"home-manager\"; release = text (info.release or null); releaseBranch = info.isReleaseBranch or null; from = \"release.json\"; }
	else { kind = \"home-manager\"; release = null; from = null; }
else { kind = \"other\"; }";

/// The releases a configuration combines. Home Manager compares its own with
/// that of `lib` and that of `pkgs`, as its modules get them, and a user can
/// have others than the system. Only a module can see those.
const CONFIGURATION: &str = "warnings: c: let
	text = value: if builtins.isString value then builtins.unsafeDiscardStringContext value else null;
	name = \"noxi-release-probe\";
	probe = { lib, pkgs, ... }: {
		options.${name} = lib.mkOption {
			internal = true;
			default = {
				lib = text (lib.trivial.release or null);
				pkgs = text (pkgs.lib.trivial.release or null);
			};
		};
	};
	alone = c ? activationPackage;
	extended = (c.extendModules {
		modules = [ (if alone then probe else { home-manager.sharedModules = [ probe ]; }) ];
	}).config;
	home = user: config: probed: {
		inherit user;
		release = text (config.home.version.release or null);
		stateVersion = text (config.home.stateVersion or null);
		probed = c ? extendModules;
		lib = if c ? extendModules then probed.${name}.lib else null;
		pkgs = if c ? extendModules then probed.${name}.pkgs else null;
		warned = if warnings && config ? warnings
			then builtins.any (w: builtins.length (builtins.split \"mismatched versions\" w) > 1) config.warnings
			else null;
	};
	users = c.config.home-manager.users or { };
in {
	kind = if alone then \"home\" else if c ? config.system then \"system\" else \"other\";
	nixpkgs = text ((c.pkgs or c._module.args.pkgs or { }).lib.trivial.release or null);
	stateVersion = text (c.config.system.stateVersion or null);
	homes = if alone then [ (home (text (c.config.home.username or null)) c.config extended) ]
		else map (user: home user users.${user} extended.home-manager.users.${user}) (builtins.attrNames users);
}";

/// An input that is Nixpkgs or Home Manager.
#[derive(Clone)]
struct Source {
	path: InputPath,
	kind: String,
	release: Option<String>,
	branch: Option<bool>,
	from: Option<String>,
	original: String,
}

struct Sources {
	found: Vec<Source>,
	/// Inputs that were not looked at, and why.
	unknown: Vec<(InputPath, String)>,
}

fn accessor(path: &[String]) -> String {
	let mut result = String::from("flake");
	for name in path {
		result.push_str(&format!(".inputs.${{{}}}", nix_string_literal(name)));
	}
	result
}

fn sources(noxi: &Noxi, reference: &str, lock: &LockFile, only: Option<&InputPath>) -> Sources {
	let mut result = Sources {
		found: Vec::new(),
		unknown: Vec::new(),
	};
	let installable = format!("{reference}#.");
	let mut inputs: Vec<(InputPath, String)> = Vec::new();
	for (node, path) in first_paths(lock) {
		let Some(locked) = &lock.nodes[node].locked else {
			continue;
		};
		if only.is_some_and(|only| *only != path) {
			continue;
		}
		let original = locked.original_ref.to_string();
		// Looking at a source fetches it, so only those that can be meant by
		// their address or name are.
		let about = format!("{original} {}", locked.locked_ref).to_lowercase();
		let named = path
			.last()
			.map(|name| name.to_lowercase())
			.unwrap_or_default();
		if only.is_none()
			&& !["nixpkgs", "nixexprs", "home-manager"]
				.iter()
				.any(|word| about.contains(word) || named.contains(word))
			&& !named.starts_with("hm")
		{
			result.unknown.push((
				path,
				"neither its name nor its address mentions Nixpkgs or Home Manager".into(),
			));
			continue;
		}
		inputs.push((path, original));
	}
	let all = format!(
		"flake: map ({SOURCE}) [ {} ]",
		inputs
			.iter()
			.map(|(path, _)| accessor(path))
			.collect::<Vec<_>>()
			.join(" ")
	);
	let values: Vec<Result<Value, String>> = match noxi.apply(&installable, &all, &[]) {
		Ok(Value::Array(values)) if values.len() == inputs.len() => {
			values.into_iter().map(Ok).collect()
		}
		_ => inputs
			.iter()
			.map(|(path, _)| {
				noxi.apply(
					&installable,
					&format!("flake: ({SOURCE}) {}", accessor(path)),
					&[],
				)
			})
			.collect(),
	};
	for ((path, original), value) in inputs.into_iter().zip(values) {
		let value = match value {
			Ok(value) => value,
			Err(error) => {
				result.unknown.push((path, error));
				continue;
			}
		};
		let kind = value["kind"].as_str().unwrap_or("other");
		if kind != "other" {
			result.found.push(Source {
				path,
				kind: kind.to_owned(),
				release: value["release"].as_str().map(str::to_owned),
				branch: value["releaseBranch"].as_bool(),
				from: value["from"].as_str().map(str::to_owned),
				original: seal::reference(&original).text().to_owned(),
			});
		}
	}
	result
		.found
		.sort_by_key(|source| (source.path.len(), source.path.clone()));
	result.unknown.sort();
	result
}

/// Whether two releases match, or `None` if one is not known.
fn matches(a: Option<&str>, b: Option<&str>) -> Option<bool> {
	Some(a? == b?)
}

fn verdict(result: Option<bool>) -> &'static str {
	match result {
		Some(true) => "no mismatch",
		Some(false) => "mismatch",
		None => "unknown",
	}
}

/// The configurations by name, with their releases or their error.
type Configurations = BTreeMap<String, Result<Value, String>>;

fn configurations(noxi: &Noxi, reference: &str, names: &[String]) -> Configurations {
	names
		.iter()
		.map(|name| {
			let evaluate = |warnings: bool| {
				noxi.apply(
					&format!("{reference}#{name}"),
					&format!("({CONFIGURATION}) {warnings}"),
					&[],
				)
			};
			// All warnings are evaluated to find the one that matters, and
			// one of the others can fail.
			let value = evaluate(true)
				.or_else(|_| evaluate(false))
				.and_then(|value| {
					if value["kind"] == "other" {
						Err("it is neither a NixOS nor a Home Manager configuration".into())
					} else {
						Ok(value)
					}
				});
			(name.clone(), value)
		})
		.collect()
}

/// The users of a configuration and whether their releases match.
fn homes(configuration: &Value) -> Vec<(&Value, Option<bool>)> {
	configuration["homes"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|home| {
			let with = |name: &str| matches(home["release"].as_str(), home[name].as_str());
			// What Home Manager says itself counts too.
			let states = [with("lib"), with("pkgs"), Some(home["warned"] != true)];
			(home, all(states))
		})
		.collect()
}

/// Whether all of these hold, as far as it is known.
fn all(states: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
	let mut result = Some(true);
	for state in states {
		match state {
			Some(true) => {}
			Some(false) => return Some(false),
			None => result = None,
		}
	}
	result
}

/// Whether the releases of all users of a configuration match.
fn state(configuration: &Value) -> Option<bool> {
	all(homes(configuration).into_iter().map(|(_, state)| state))
}

/// The Nixpkgs that the modules of a user get.
fn nixpkgs_of(home: &Value) -> String {
	let release = |name: &str| home[name].as_str().unwrap_or("(unknown)").to_owned();
	let (lib, pkgs) = (release("lib"), release("pkgs"));
	if lib == pkgs {
		format!("Nixpkgs {lib}")
	} else {
		format!("the lib of Nixpkgs {lib} and the pkgs of Nixpkgs {pkgs}")
	}
}

/// `text` with every release number, such as `25.11`, replaced.
fn with_release(text: &str, release: &str) -> Option<String> {
	let pattern =
		regex::Regex::new(r"(^|[^0-9.])([0-9]{2}\.(?:05|11))($|[^0-9.])").expect("a valid pattern");
	pattern.is_match(text).then(|| {
		pattern
			.replace_all(text, format!("${{1}}{release}${{3}}"))
			.into_owned()
	})
}

/// `url` for another branch, or for the default one.
fn with_branch(url: &str, branch: Option<&str>) -> Option<String> {
	let (base, query) = url.split_once('?').unwrap_or((url, ""));
	let mut query: Vec<String> = query
		.split('&')
		.filter(|part| {
			!part.is_empty()
				&& !["ref=", "rev=", "narHash=", "lastModified=", "revCount="]
					.iter()
					.any(|name| part.starts_with(name))
		})
		.map(str::to_owned)
		.collect();
	let base = match base.split_once(':') {
		Some((kind @ ("github" | "gitlab" | "sourcehut"), rest)) => {
			let mut parts = rest.splitn(3, '/');
			let (owner, repo) = (parts.next()?, parts.next()?);
			match branch {
				Some(branch) => format!("{kind}:{owner}/{repo}/{branch}"),
				None => format!("{kind}:{owner}/{repo}"),
			}
		}
		Some((kind, _)) if kind == "git" || kind.starts_with("git+") => {
			if let Some(branch) = branch {
				query.insert(0, format!("ref={branch}"));
			}
			base.to_owned()
		}
		_ => return None,
	};
	Some(if query.is_empty() {
		base
	} else {
		format!("{base}?{}", query.join("&"))
	})
}

/// URLs whose source may have the release `release`, the likeliest first.
fn urls(url: &str, kind: &str, release: &str) -> Vec<String> {
	let mut result = Vec::new();
	let mut add = |url: Option<String>| {
		if let Some(url) = url
			&& !result.contains(&url)
		{
			result.push(url);
		}
	};
	add(with_release(url, release));
	if kind == HOME_MANAGER {
		add(with_branch(url, Some(&format!("release-{release}"))));
		add(with_branch(url, None));
	} else {
		add(with_branch(url, Some(&format!("nixos-{release}"))));
		add(with_branch(url, Some("nixos-unstable")));
	}
	result
}

struct Migration {
	input: String,
	kind: String,
	from_url: String,
	wanted: String,
	/// The URLs that were tried and why they were not taken.
	rejected: Vec<(String, String)>,
	chosen: Option<Chosen>,
}

struct Chosen {
	url: String,
	source: String,
	lock: String,
	after: Configurations,
	/// Other inputs that change with it.
	elsewhere: Vec<InputPath>,
	/// The configurations that were not named, with it.
	others: Configurations,
	not_tested: Vec<(String, String)>,
}

/// The configurations that were not named, which an edit reaches too.
struct Others {
	before: Configurations,
	/// What is not known to be affected, and why.
	not_tested: Vec<(String, String)>,
}

/// The release the changed input should have. A configuration that does not
/// evaluate, perhaps because of the mismatch, does not say; if none does, it
/// is the release of the other input, which the test has to confirm.
fn wanted(kind: &str, before: &Configurations, found: &Sources) -> Result<String, String> {
	let mut releases: Vec<&str> = Vec::new();
	if before.values().all(Result::is_err) {
		releases.extend(
			found
				.found
				.iter()
				.filter(|source| source.path.len() == 1 && source.kind != kind)
				.filter_map(|source| source.release.as_deref()),
		);
	}
	for (name, configuration) in before {
		let Ok(configuration) = configuration else {
			continue;
		};
		// Without homes, it says nothing about how the two are combined.
		if homes(configuration).is_empty() {
			continue;
		}
		if kind == HOME_MANAGER {
			for (home, _) in homes(configuration) {
				let user = home["user"].as_str().unwrap_or("of no known name");
				match (home["lib"].as_str(), home["pkgs"].as_str()) {
					(Some(lib), Some(pkgs)) if lib == pkgs => releases.push(lib),
					(Some(_), Some(_)) => {
						return Err(format!(
							"the user {user} in {name} gets {}, and no release of Home Manager matches both",
							nixpkgs_of(home)
						));
					}
					_ => {
						return Err(format!(
							"the Nixpkgs release that the user {user} in {name} gets is unknown{}",
							if home["probed"] == true {
								""
							} else {
								", because the configuration has no `extendModules`"
							}
						));
					}
				}
			}
		} else {
			for (home, _) in homes(configuration) {
				releases.push(
					home["release"]
						.as_str()
						.ok_or_else(|| format!("the Home Manager release in {name} is unknown"))?,
				);
			}
		}
	}
	releases.sort_unstable();
	releases.dedup();
	match releases.as_slice() {
		[release] => Ok((*release).to_owned()),
		[] => Err(
			"the configurations do not use Home Manager, or do not evaluate and the flake has no other input to go by"
				.into(),
		),
		several => Err(format!(
			"the configurations use several releases ({}), which one input cannot match; name fewer of them",
			several.join(", ")
		)),
	}
}

fn migrate(
	args: &Arguments,
	noxi: &Noxi,
	flake: &LocalFlake,
	found: &Sources,
	before: &Configurations,
	others: &Others,
) -> Result<Migration, String> {
	let root = |kind: &str| -> Vec<&Source> {
		found
			.found
			.iter()
			.filter(|source| source.path.len() == 1 && source.kind == kind)
			.collect()
	};
	let source = match args.value("change") {
		Some(name) => found
			.found
			.iter()
			.find(|source| source.path == [name])
			.ok_or_else(|| {
				format!("'{name}' is not a Nixpkgs or Home Manager input of the flake itself")
			})?,
		None => match root(HOME_MANAGER).as_slice() {
			[source] => source,
			[] => {
				return Err(
					"the flake has no Home Manager input of its own to change; one that comes with another input is changed there"
						.into(),
				);
			}
			several => {
				return Err(format!(
					"the flake has several Home Manager inputs ({}); choose one with --change",
					several
						.iter()
						.map(|source| show_path(&source.path))
						.collect::<Vec<_>>()
						.join(", ")
				));
			}
		},
	};
	let input = source.path[0].clone();
	let wanted = wanted(&source.kind, before, found)?;
	let from_url = flake_edit::input_url(&flake.source, &input)?;
	let mut migration = Migration {
		input: input.clone(),
		kind: source.kind.clone(),
		from_url: from_url.clone(),
		wanted: wanted.clone(),
		rejected: Vec::new(),
		chosen: None,
	};
	let candidates = match args.value("url") {
		Some(url) => vec![url.to_owned()],
		None => urls(&from_url, &source.kind, &wanted),
	};
	if candidates.is_empty() {
		return Err(format!(
			"it is not known how '{}' names its versions; give one with --url",
			seal::reference(&from_url).text()
		));
	}
	let copy = flake
		.copy()
		.map_err(|error| format!("the flake cannot be copied: {error}"))?;
	for url in candidates {
		match attempt(noxi, flake, &copy, source, &url, &wanted, (before, others)) {
			Ok(chosen) => {
				migration.chosen = Some(chosen);
				break;
			}
			Err(error) => migration.rejected.push((url, error)),
		}
	}
	Ok(migration)
}

/// Try one URL in the copy.
fn attempt(
	noxi: &Noxi,
	flake: &LocalFlake,
	copy: &Copy,
	input: &Source,
	url: &str,
	wanted: &str,
	(before, others): (&Configurations, &Others),
) -> Result<Chosen, String> {
	let name = &input.path[0];
	let source = flake_edit::set_url(&flake.source, name, url)?;
	// Without its old entry, the input is locked again even if the URL is
	// the one it had.
	let mut old: Value = serde_json::from_str(&flake.lock_text).map_err(|e| e.to_string())?;
	let root = old["root"].as_str().unwrap_or("root").to_owned();
	if let Some(inputs) = old["nodes"][&root]["inputs"].as_object_mut() {
		inputs.remove(name);
	}
	let lock = copy
		.relock(noxi, &source, &old.to_string())
		.map_err(|error| format!("it cannot be locked: {error}"))?;
	let parsed = trial::parse_lock(&lock, "the copy's flake.lock")?;
	let after = sources(noxi, &copy.reference, &parsed, Some(&input.path));
	let release = after
		.found
		.iter()
		.find(|source| source.path == input.path && source.kind == input.kind)
		.and_then(|source| source.release.as_deref())
		.ok_or("the release of the fetched source is unknown")?;
	if release != wanted {
		return Err(format!("its source is release {release}, not {wanted}"));
	}
	let names: Vec<String> = before.keys().cloned().collect();
	let configured = configurations(noxi, &copy.reference, &names);
	for (name, after) in &configured {
		let after = match after {
			Ok(after) => after,
			Err(error) => return Err(blame(noxi, flake, name, error)),
		};
		if let Some((home, _)) = homes(after)
			.into_iter()
			.find(|(_, state)| *state != Some(true))
		{
			return Err(format!(
				"{name} would still combine Home Manager {} with {}{}",
				home["release"].as_str().unwrap_or("(unknown)"),
				nixpkgs_of(home),
				if home["warned"] == true {
					", which Home Manager warns about"
				} else {
					""
				}
			));
		}
		if let Err(error) = noxi.apply(&format!("{}#{name}", copy.reference), OUTPUT, &[]) {
			return Err(blame(noxi, flake, name, &error));
		}
	}
	if configured
		.values()
		.flatten()
		.all(|configuration| homes(configuration).is_empty())
	{
		return Err(
			"the configurations have no Home Manager users that would show the match".into(),
		);
	}
	let names: Vec<String> = others.before.keys().cloned().collect();
	let others_after = configurations(noxi, &copy.reference, &names);
	let mut not_tested = others.not_tested.clone();
	for (name, after) in &others_after {
		let Some(Ok(before)) = others.before.get(name) else {
			continue;
		};
		let evaluated = after.as_ref().map_err(Clone::clone).and_then(|after| {
			noxi.apply(&format!("{}#{name}", copy.reference), OUTPUT, &[])
				.map(|_| after)
		});
		match evaluated {
			Ok(after) if state(after) == Some(true) || state(before) == Some(false) => {}
			// It was not known before either.
			Ok(after) if state(after).is_none() && state(before).is_none() => {}
			Ok(_) => {
				return Err(format!(
					"{name}, which was not named, would no longer combine matching releases"
				));
			}
			Err(error) => {
				let copy = flake.copy()?;
				let unchanged = noxi.apply(&format!("{}#{name}", copy.reference), OUTPUT, &[]);
				if unchanged.is_ok() {
					return Err(format!(
						"{name}, which was not named, no longer evaluates with it: {error}"
					));
				}
				not_tested.push((
					name.clone(),
					format!("it does not evaluate in an unchanged copy either: {error}"),
				));
			}
		}
	}
	let (old, new) = (trial::graph(&flake.lock)?, trial::graph(&parsed)?);
	let elsewhere = new
		.iter()
		.filter(|(path, source)| !path.starts_with(&input.path) && old.get(*path) != Some(source))
		.map(|(path, _)| path.clone())
		.collect();
	Ok(Chosen {
		url: url.to_owned(),
		source,
		lock,
		after: configured,
		elsewhere,
		others: others_after,
		not_tested,
	})
}

/// Why `name` does not evaluate in the copy: because of the new version, or
/// because it does not evaluate in any copy.
fn blame(noxi: &Noxi, flake: &LocalFlake, name: &str, error: &str) -> String {
	let unchanged = flake
		.copy()
		.and_then(|copy| noxi.apply(&format!("{}#{name}", copy.reference), OUTPUT, &[]));
	match unchanged {
		Ok(_) => format!("{name} no longer evaluates with it: {error}"),
		Err(_) => {
			format!(
				"it cannot be tested, because {name} does not evaluate in an unchanged copy either: {error}"
			)
		}
	}
}

/// The names of the configurations the flake has.
fn available(noxi: &Noxi, reference: &str) -> Result<Vec<String>, String> {
	let value = noxi.apply(
		&format!("{reference}#."),
		"flake: builtins.concatMap (kind: let set = flake.outputs.${kind} or { }; in if builtins.isAttrs set then map (name: [ kind name ]) (builtins.attrNames set) else [ ]) [ \"nixosConfigurations\" \"homeConfigurations\" \"darwinConfigurations\" ]",
		&[],
	)?;
	let paths: Vec<InputPath> = serde_json::from_value(value).map_err(|e| e.to_string())?;
	Ok(paths
		.iter()
		.map(|path| flake_edit::attribute_path(path))
		.collect())
}

/// What a migration can affect besides the configurations that were named.
fn others(
	noxi: &Noxi,
	reference: &str,
	named: &[String],
	listed: &Result<Vec<String>, String>,
) -> Others {
	let mut result = Others {
		before: Configurations::new(),
		not_tested: Vec::new(),
	};
	let names: Vec<String> = match listed {
		Ok(names) => names
			.iter()
			.filter(|name| {
				!named
					.iter()
					.any(|named| named.trim_start_matches('.') == **name)
			})
			.cloned()
			.collect(),
		Err(error) => {
			result.not_tested.push((
				"every configuration that was not named".into(),
				format!("they cannot be listed: {error}"),
			));
			Vec::new()
		}
	};
	for (name, value) in configurations(noxi, reference, &names) {
		let value = value.and_then(|value| {
			noxi.apply(&format!("{reference}#{name}"), OUTPUT, &[])
				.map(|_| value)
		});
		match value {
			Ok(value) => {
				result.before.insert(name, Ok(value));
			}
			Err(error) => result.not_tested.push((
				name,
				format!("it does not evaluate as the flake is now: {error}"),
			)),
		}
	}
	let outputs = noxi.apply(
		&format!("{reference}#."),
		"flake: builtins.filter (name: !(builtins.elem name [ \"nixosConfigurations\" \"homeConfigurations\" \"darwinConfigurations\" ])) (builtins.attrNames flake.outputs)",
		&[],
	);
	match outputs {
		Ok(Value::Array(outputs)) => {
			result.not_tested.extend(outputs.iter().map(|name| {
				(
					string(name).to_owned(),
					"it is not a configuration, and was not evaluated".into(),
				)
			}));
		}
		Ok(_) => {}
		Err(error) => result.not_tested.push((
			"the other outputs".into(),
			format!("they cannot be listed: {error}"),
		)),
	}
	result
}

pub(super) fn run(args: Arguments) -> Result<ExitCode, Failure> {
	let migrating = args.has("migrate");
	if !migrating && (args.has("change") || args.has("url") || args.has("apply")) {
		return Err(Failure::Usage(
			"--change, --url and --apply belong to --migrate".into(),
		));
	}
	let flake = LocalFlake::open(&args)?;
	let noxi = Noxi::new(&args);
	let names = &args.parsed.operands;
	let secrets = seal::Secrets::of_urls(
		[flake.source.as_str(), &flake.lock_text]
			.into_iter()
			.chain(args.value("url")),
	);
	let listed = if names.is_empty() || migrating {
		available(&noxi, &flake.reference)
	} else {
		Ok(Vec::new())
	};
	if migrating && names.is_empty() {
		return Err(Failure::Usage(format!(
			"--migrate needs the configurations to evaluate{}",
			match &listed {
				Ok(names) if !names.is_empty() => format!("; the flake has {}", names.join(", ")),
				_ => String::new(),
			}
		)));
	}
	let found = sources(&noxi, &flake.reference, &flake.lock, None);
	let before = configurations(&noxi, &flake.reference, names);

	// Home Manager with the Nixpkgs that is its own input.
	let release_of = |node: usize| {
		found.found.iter().find(|source| {
			source.kind == NIXPKGS
				&& flake.lock.find_input(&source.path).ok().flatten() == Some(node)
		})
	};
	let own: Vec<(&Source, Option<&Source>, Option<bool>)> = found
		.found
		.iter()
		.filter(|source| source.kind == HOME_MANAGER)
		.map(|source| {
			let mut path = source.path.clone();
			path.push(NIXPKGS.into());
			let nixpkgs = flake
				.lock
				.find_input(&path)
				.ok()
				.flatten()
				.filter(|node| *node != ROOT)
				.and_then(release_of);
			let state = matches(
				source.release.as_deref(),
				nixpkgs.and_then(|nixpkgs| nixpkgs.release.as_deref()),
			);
			(source, nixpkgs, state)
		})
		.collect();
	let combined: Vec<Option<bool>> = before
		.values()
		.flatten()
		.flat_map(|configuration| homes(configuration).into_iter().map(|(_, state)| state))
		.collect();
	// A configuration says what is really combined. The lock file only says
	// what could be, so without one the answer is not known.
	let failed = before.values().any(Result::is_err);
	let mismatch = if combined.contains(&Some(false)) {
		Some(true)
	} else if before.is_empty() || failed || combined.contains(&None) {
		None
	} else {
		Some(false)
	};

	let migration = migrating.then(|| {
		if mismatch == Some(false) && !combined.is_empty() && !args.has("url") {
			Err("the configurations have no mismatch, so there is nothing to change".to_owned())
		} else {
			let others = others(&noxi, &flake.reference, names, &listed);
			migrate(&args, &noxi, &flake, &found, &before, &others)
		}
	});
	let applied = match &migration {
		Some(Ok(Migration {
			chosen: Some(chosen),
			..
		})) if args.has("apply") => Some(flake.publish(&chosen.source, &chosen.lock)),
		_ => None,
	};

	let configuration_json = |configurations: &Configurations| -> Value {
		configurations
			.iter()
			.map(|(name, value)| {
				let value = match value {
					Err(error) => json!({"error": error}),
					Ok(value) => json!({
						"kind": value["kind"],
						"nixpkgsRelease": value["nixpkgs"],
						"stateVersion": value["stateVersion"],
						"homes": homes(value).into_iter().map(|(home, state)| json!({
							"user": home["user"],
							"homeManagerRelease": home["release"],
							"libRelease": home["lib"],
							"pkgsRelease": home["pkgs"],
							"extendable": home["probed"],
							"homeManagerWarns": home["warned"],
							"stateVersion": home["stateVersion"],
							"result": verdict(state),
						})).collect::<Vec<_>>(),
					}),
				};
				(name.clone(), value)
			})
			.collect::<serde_json::Map<_, _>>()
			.into()
	};
	let shown = |url: &str| seal::reference(url).text().to_owned();
	let mut report = json!({
		"flake": flake.dir,
		"sources": found.found.iter().map(|source| json!({
			"input": show_path(&source.path),
			"kind": source.kind,
			"release": source.release,
			"readFrom": source.from,
			"releaseBranch": source.branch,
			"original": source.original,
		})).collect::<Vec<_>>(),
		"notInspected": found.unknown.iter().map(|(path, reason)| json!({
			"input": show_path(path),
			"reason": reason,
		})).collect::<Vec<_>>(),
		"homeManagerInputs": own.iter().map(|(source, nixpkgs, state)| json!({
			"input": show_path(&source.path),
			"release": source.release,
			"nixpkgs": nixpkgs.map(|nixpkgs| show_path(&nixpkgs.path)),
			"nixpkgsRelease": nixpkgs.and_then(|nixpkgs| nixpkgs.release.clone()),
			"result": verdict(*state),
		})).collect::<Vec<_>>(),
		"configurations": configuration_json(&before),
		"availableConfigurations": listed.as_ref().ok(),
		"mismatch": mismatch,
		"migration": migration.as_ref().map(|migration| match migration {
			Err(error) => json!({"error": error}),
			Ok(migration) => json!({
				"input": migration.input,
				"kind": migration.kind,
				"from": shown(&migration.from_url),
				"release": migration.wanted,
				"rejected": migration.rejected.iter().map(|(url, reason)| json!({"url": shown(url), "reason": reason})).collect::<Vec<_>>(),
				"to": migration.chosen.as_ref().map(|chosen| shown(&chosen.url)),
				"configurations": migration.chosen.as_ref().map(|chosen| configuration_json(&chosen.after)),
				"otherConfigurations": migration.chosen.as_ref().map(|chosen| configuration_json(&chosen.others)),
				"notTested": migration.chosen.as_ref().map(|chosen| chosen.not_tested.iter().map(|(output, reason)| json!({
					"output": output,
					"reason": reason,
				})).collect::<Vec<_>>()),
				"alsoAffects": migration.chosen.iter().flat_map(|chosen| &chosen.elsewhere).map(|path| show_path(path)).collect::<Vec<_>>(),
			}),
		}),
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
	let done = matches!(&migration, Some(Ok(migration)) if migration.chosen.is_some())
		&& !matches!(applied, Some(Err(_)));
	Ok(match mismatch {
		_ if migrating && done => ExitCode::SUCCESS,
		_ if migrating => ExitCode::FAILURE,
		Some(false) => ExitCode::SUCCESS,
		Some(true) => ExitCode::FAILURE,
		None => ExitCode::from(2),
	})
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
	value.as_array().into_iter().flatten()
}

fn string(value: &Value) -> &str {
	value.as_str().unwrap_or("unknown")
}

fn render_configurations(out: &mut String, configurations: &Value) {
	for (name, value) in configurations.as_object().into_iter().flatten() {
		if let Some(error) = value["error"].as_str() {
			let _ = writeln!(out, "  {name}: not known, it does not evaluate: {error}");
			continue;
		}
		let _ = writeln!(
			out,
			"  {name}: Nixpkgs {}",
			string(&value["nixpkgsRelease"])
		);
		let homes: Vec<&Value> = list(&value["homes"]).collect();
		if homes.is_empty() {
			let _ = writeln!(out, "    no Home Manager users");
		}
		for home in homes {
			let given = json!({"lib": home["libRelease"], "pkgs": home["pkgsRelease"]});
			let _ = writeln!(
				out,
				"    user {}: Home Manager {} with {}: {}{}",
				string(&home["user"]),
				string(&home["homeManagerRelease"]),
				nixpkgs_of(&given),
				match string(&home["result"]) {
					"no mismatch" => "the same release",
					"mismatch" => "MISMATCH, not the release of its Nixpkgs",
					_ if home["extendable"] != true =>
						"unknown whether they match, because the configuration has no `extendModules`",
					_ => "unknown whether they match",
				},
				if home["homeManagerWarns"] == true {
					" (Home Manager warns about it)"
				} else {
					""
				}
			);
		}
		let states: Vec<String> = value["stateVersion"]
			.as_str()
			.map(|version| format!("system {version}"))
			.into_iter()
			.chain(list(&value["homes"]).filter_map(|home| {
				Some(format!(
					"{} {}",
					string(&home["user"]),
					home["stateVersion"].as_str()?
				))
			}))
			.collect();
		if !states.is_empty() {
			let _ = writeln!(
				out,
				"    stateVersion: {} (does not have to match; leave it as it is)",
				states.join(", ")
			);
		}
	}
}

fn render(report: &Value) -> String {
	let mut out = String::new();
	let sources: Vec<&Value> = list(&report["sources"]).collect();
	if sources.is_empty() {
		let _ = writeln!(
			out,
			"no Nixpkgs or Home Manager was found among the inputs that were inspected"
		);
	} else {
		let _ = writeln!(out, "releases of the locked sources:");
	}
	for source in &sources {
		let _ = writeln!(
			out,
			"  {}: {} {}{}  {}",
			string(&source["input"]),
			if source["kind"] == NIXPKGS {
				"Nixpkgs"
			} else {
				"Home Manager"
			},
			string(&source["release"]),
			match source["releaseBranch"].as_bool() {
				Some(true) => " (release branch)",
				Some(false) => " (development branch)",
				None => "",
			},
			string(&source["original"]),
		);
	}
	for source in list(&report["notInspected"]) {
		let _ = writeln!(
			out,
			"  {}: not inspected: {}",
			string(&source["input"]),
			string(&source["reason"])
		);
	}
	for pair in list(&report["homeManagerInputs"]) {
		let input = string(&pair["input"]);
		let _ = match (pair["nixpkgs"].as_str(), string(&pair["result"])) {
			(None, _) => writeln!(out, "{input}: which Nixpkgs is its own input is unknown"),
			(Some(nixpkgs), result) => writeln!(
				out,
				"{input}: its own Nixpkgs input is {nixpkgs}, release {}: {}",
				string(&pair["nixpkgsRelease"]),
				match result {
					"no mismatch" => "the same release",
					"mismatch" => "another release",
					_ => "unknown whether they match",
				}
			),
		};
	}
	let configurations = &report["configurations"];
	if configurations
		.as_object()
		.is_some_and(|configurations| !configurations.is_empty())
	{
		let _ = writeln!(out, "\nreleases the configurations combine:");
		render_configurations(&mut out, configurations);
	} else if sources.iter().any(|source| source["kind"] == HOME_MANAGER) {
		let _ = writeln!(
			out,
			"\nno configuration was evaluated, so which of these are used together is not known"
		);
		let names: Vec<&str> = list(&report["availableConfigurations"])
			.filter_map(Value::as_str)
			.collect();
		if !names.is_empty() {
			let _ = writeln!(
				out,
				"name one to find out: noxi inputs releases {}",
				names.join(" ")
			);
		}
	}
	if report["mismatch"].is_null()
		&& configurations
			.as_object()
			.is_some_and(|configurations| !configurations.is_empty())
	{
		let _ = writeln!(
			out,
			"\nwhether all of these match is not known, because a release or a configuration is not"
		);
	}
	if report["mismatch"] == true {
		let _ = writeln!(
			out,
			"\nHome Manager expects the Nixpkgs of its own release. Other pairs can evaluate and work, or fail on options and packages that differ. Around a new release the development branches can differ for a short time."
		);
	}
	let migration = &report["migration"];
	if migration.is_object() {
		out.push('\n');
		if let Some(error) = migration["error"].as_str() {
			let _ = writeln!(out, "no migration: {error}");
			return out;
		}
		let input = string(&migration["input"]);
		for rejected in list(&migration["rejected"]) {
			let _ = writeln!(
				out,
				"not usable: {}: {}",
				string(&rejected["url"]),
				string(&rejected["reason"])
			);
		}
		let Some(to) = migration["to"].as_str() else {
			let _ = writeln!(
				out,
				"no version of {input} with release {} was verified; give one with --url",
				string(&migration["release"])
			);
			return out;
		};
		let _ = writeln!(
			out,
			"change {input} to release {}:\n  from {}\n  to   {to}",
			string(&migration["release"]),
			string(&migration["from"])
		);
		let _ = writeln!(
			out,
			"evaluated with it in a temporary copy, without building:"
		);
		render_configurations(&mut out, &migration["configurations"]);
		let others = &migration["otherConfigurations"];
		if others.as_object().is_some_and(|others| !others.is_empty()) {
			let _ = writeln!(out, "the configurations that were not named, with it:");
			render_configurations(&mut out, others);
		}
		for item in list(&migration["notTested"]) {
			let _ = writeln!(
				out,
				"  not tested: {}: {}",
				string(&item["output"]),
				string(&item["reason"])
			);
		}
		let elsewhere: Vec<&str> = list(&migration["alsoAffects"])
			.filter_map(Value::as_str)
			.collect();
		if !elsewhere.is_empty() {
			let _ = writeln!(out, "it also changes: {}", elsewhere.join(", "));
		}
		let applied = &report["applied"];
		if applied["written"] == true {
			let _ = writeln!(out, "wrote flake.nix and flake.lock");
		} else if let Some(error) = applied["error"].as_str() {
			let _ = writeln!(out, "nothing was written: {error}");
		} else {
			let _ = writeln!(out, "nothing was written; --apply writes it");
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn urls_follow_the_way_the_input_is_written() {
		for (url, expected) in [
			(
				"github:nix-community/home-manager/release-25.05",
				vec![
					"github:nix-community/home-manager/release-25.11",
					"github:nix-community/home-manager",
				],
			),
			(
				"github:nix-community/home-manager",
				vec![
					"github:nix-community/home-manager/release-25.11",
					"github:nix-community/home-manager",
				],
			),
			(
				"github:nix-community/home-manager/0123456789012345678901234567890123456789",
				vec![
					"github:nix-community/home-manager/release-25.11",
					"github:nix-community/home-manager",
				],
			),
			(
				"git+https://example.org/hm?ref=stable&rev=0123&submodules=1",
				vec![
					"git+https://example.org/hm?ref=release-25.11&submodules=1",
					"git+https://example.org/hm?submodules=1",
				],
			),
			("https://example.org/hm.tar.gz", vec![]),
		] {
			assert_eq!(urls(url, HOME_MANAGER, "25.11"), expected, "{url}");
		}
		assert_eq!(
			urls(
				"https://channels.nixos.org/nixos-25.05/nixexprs.tar.xz",
				NIXPKGS,
				"25.11"
			),
			["https://channels.nixos.org/nixos-25.11/nixexprs.tar.xz"]
		);
	}

	#[test]
	fn only_release_numbers_are_replaced() {
		assert_eq!(with_release("a-1.25.05.2", "25.11"), None);
		assert_eq!(with_release("host:2505", "25.11"), None);
		assert_eq!(
			with_release("nixos-25.05-small", "25.11").as_deref(),
			Some("nixos-25.11-small")
		);
	}
}
