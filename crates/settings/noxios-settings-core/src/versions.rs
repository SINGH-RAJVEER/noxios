//! Choosing another version of one application.
//!
//! A version of a package is a nixpkgs revision, so every candidate names the
//! revision that supplies it. A candidate is only as good as its evaluation:
//! versions read from nixpkgs' commit history are labelled as claims until
//! the revision they come from has been evaluated for this platform and this
//! configuration.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use noxios_settings_config::{Config, Target};
use noxios_settings_engine::nix_cli::{self, eval_impure_json, flake_args, nix_string};
use noxios_settings_engine::package_status::{package_status, select_expr};
use noxios_settings_engine::preflight::{ConfigRef, LockedNixpkgs};
use noxios_settings_engine::search::PackageCatalog;
use noxios_settings_engine::source::{Origin, PackageSource, short};
use serde::Serialize;

use crate::file_index::Listings;
use crate::http;
use crate::report_view::{Question, ReportView, Step};
use crate::state::PersistedState;
use crate::{Engine, Op, scope_matches};

const MAX_SAME_REVISION: usize = 8;
const HISTORY_PAGE: usize = 30;

/// Where a candidate version comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum Supply {
	/// What the package installs as today.
	Current,
	/// Another attribute of the same nixpkgs; no pin is needed.
	SameRevision,
	/// A nixpkgs the user's flake.lock already pins through another input.
	LockedInput { input: String },
	/// The nixpkgs of the last rebuild that succeeded.
	LastGood,
	/// A channel, resolved to its current revision.
	Channel { name: String },
	/// A nixpkgs commit whose message announces this version.
	Commit { message: String },
	/// A revision the user named.
	Revision,
}

/// One version that could be used.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
	pub attr: String,
	pub version: Option<String>,
	/// The nixpkgs revision that supplies it.
	pub revision: Option<String>,
	pub supply: Supply,
	/// The version was read by evaluating that revision. Otherwise it is what
	/// a commit message says.
	pub evaluated: bool,
	pub concerns: Vec<String>,
	/// The pin that selects it, when one is needed and known.
	#[serde(skip)]
	pub locked: Option<LockedNixpkgs>,
}

/// Versions of one package, newest source last.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Versions {
	pub attr: String,
	pub scope: Target,
	pub source: PackageSource,
	/// The revision this package is pinned to now.
	pub pinned: Option<String>,
	pub candidates: Vec<Candidate>,
	/// Sources that could not be read.
	pub notes: Vec<String>,
}

/// What to look through beyond what is already locked.
#[derive(Debug, Clone, Default)]
pub struct Lookup {
	pub channels: Vec<String>,
	/// Read the package's nixpkgs commit history from GitHub.
	pub history: bool,
}

/// Lists versions of `attr` and the revision that supplies each.
pub async fn versions(
	engine: &Engine,
	scope: Target,
	catalog: &PackageCatalog,
	attr: &str,
	lookup: &Lookup,
) -> Result<Versions> {
	let source = catalog.source();
	let current = package_status(source, attr).await?;
	let mut notes = Vec::new();
	let mut candidates = Vec::new();
	if current.exists {
		candidates.push(Candidate {
			attr: attr.into(),
			version: current.version.clone(),
			revision: source.revision.clone(),
			supply: Supply::Current,
			evaluated: true,
			concerns: current.concerns(),
			locked: None,
		});
	} else {
		notes.push(format!("{attr} is not in {source}."));
	}
	let pname = current
		.pname
		.clone()
		.unwrap_or_else(|| attr.rsplit('.').next().unwrap_or(attr).to_owned());
	candidates.extend(
		same_revision(catalog, attr, &pname, current.version.as_deref())
			.into_iter()
			.map(|hit| Candidate {
				attr: hit.0,
				version: Some(hit.1),
				revision: source.revision.clone(),
				supply: Supply::SameRevision,
				evaluated: true,
				concerns: Vec::new(),
				locked: None,
			}),
	);

	let mut others: Vec<(Supply, LockedNixpkgs)> = other_locked(engine)
		.into_iter()
		.map(|(input, locked)| (Supply::LockedInput { input }, locked))
		.collect();
	if let Some(good) = PersistedState::load().and_then(|state| state.last_good) {
		others.push((Supply::LastGood, good));
	}
	for name in &lookup.channels {
		match PackageSource::channel(name, &source.system).await {
			Ok(channel) => match channel.as_locked_nixpkgs() {
				Some(locked) => others.push((Supply::Channel { name: name.clone() }, locked)),
				None => notes.push(format!(
					"{name} is not a GitHub nixpkgs, so a package cannot be pinned to it."
				)),
			},
			Err(error) => notes.push(format!("{error:#}")),
		}
	}
	let mut seen: BTreeSet<String> = source.revision.iter().cloned().collect();
	for (supply, locked) in others {
		if !seen.insert(locked.rev.clone()) {
			continue;
		}
		let other = PackageSource::pinned(&locked, &source.system);
		match package_status(&other, attr).await {
			Ok(status) if status.exists => candidates.push(Candidate {
				attr: attr.into(),
				version: status.version.clone(),
				revision: Some(locked.rev.clone()),
				supply,
				evaluated: true,
				concerns: status.concerns(),
				locked: Some(locked),
			}),
			Ok(_) => notes.push(format!("nixpkgs {} has no {attr}.", short(&locked.rev))),
			Err(error) => notes.push(format!("{error:#}")),
		}
	}
	if lookup.history {
		match history(source, current.position.as_deref()).await {
			Ok(claims) => candidates.extend(claims.into_iter().filter_map(|claim| {
				seen.insert(claim.revision.clone()).then(|| Candidate {
					attr: attr.into(),
					version: Some(claim.version),
					revision: Some(claim.revision),
					supply: Supply::Commit {
						message: claim.message,
					},
					evaluated: false,
					concerns: Vec::new(),
					locked: None,
				})
			})),
			Err(error) => notes.push(format!("Commit history: {error:#}")),
		}
	}
	Ok(Versions {
		attr: attr.into(),
		scope,
		source: source.clone(),
		pinned: pins(engine, scope)?
			.into_iter()
			.find(|(name, _)| name == attr)
			.map(|(_, locked)| locked.rev),
		candidates,
		notes,
	})
}

/// Attributes of the same package name with another version, such as
/// `nodejs_20` beside `nodejs`.
fn same_revision(
	catalog: &PackageCatalog,
	attr: &str,
	pname: &str,
	version: Option<&str>,
) -> Vec<(String, String)> {
	let mut hits: Vec<_> = catalog
		.with_pname(pname)
		.into_iter()
		.filter(|hit| hit.attr != attr && Some(hit.version.as_str()) != version)
		.collect();
	hits.sort_by_key(|hit| (hit.attr.matches('.').count(), hit.attr.len()));
	let mut seen = BTreeSet::new();
	hits.into_iter()
		.filter(|hit| seen.insert(hit.version.clone()))
		.take(MAX_SAME_REVISION)
		.map(|hit| (hit.attr.clone(), hit.version.clone()))
		.collect()
}

/// Every other nixpkgs in the configuration's lock, with the input it serves.
fn other_locked(engine: &Engine) -> Vec<(String, LockedNixpkgs)> {
	let Some(lock) = std::fs::read(engine.config.config_root().join("flake.lock"))
		.ok()
		.and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
	else {
		return Vec::new();
	};
	lock["nodes"]
		.as_object()
		.into_iter()
		.flatten()
		.filter_map(|(node, value)| {
			let locked = &value["locked"];
			let field = |key: &str| locked[key].as_str().map(str::to_owned);
			(field("type")? == "github" && field("repo")?.eq_ignore_ascii_case("nixpkgs"))
				.then_some(())?;
			Some((
				node.clone(),
				LockedNixpkgs {
					owner: field("owner")?,
					repo: field("repo")?,
					rev: field("rev")?,
					nar_hash: field("narHash")?,
				},
			))
		})
		.collect()
}

struct Claim {
	version: String,
	revision: String,
	message: String,
}

/// Versions the package's nixpkgs file went through, from commit messages.
async fn history(source: &PackageSource, position: Option<&str>) -> Result<Vec<Claim>> {
	let file = position
		.and_then(source_file)
		.context("nixpkgs does not record which file defines this package")?;
	let (owner, repo) = source.as_locked_nixpkgs().map_or_else(
		|| ("NixOS".to_owned(), "nixpkgs".to_owned()),
		|locked| (locked.owner, locked.repo),
	);
	let api = std::env::var("NOXIOS_SETTINGS_GITHUB_API")
		.unwrap_or_else(|_| "https://api.github.com".into());
	let url = reqwest::Url::parse_with_params(
		&format!("{}/repos/{owner}/{repo}/commits", api.trim_end_matches('/')),
		[
			("path", file.as_str()),
			("per_page", &HISTORY_PAGE.to_string()),
		],
	)
	.context("building the commit history address")?;
	let body = http::get(&http::client()?, url.as_str())
		.await?
		.context("GitHub refused the request; its unauthenticated limit is 60 an hour")?;
	let commits: Vec<serde_json::Value> =
		serde_json::from_slice(&body).context("reading the commit history")?;
	Ok(claims(&commits))
}

/// Reads `name: 1.0 -> 1.1` commits. The commit supplies the new version, and
/// the parent of the oldest one the version before it.
fn claims(commits: &[serde_json::Value]) -> Vec<Claim> {
	let mut claims = Vec::new();
	let mut oldest = None;
	for commit in commits {
		let message = commit["commit"]["message"]
			.as_str()
			.and_then(|text| text.lines().next())
			.unwrap_or_default();
		let (Some((from, to)), Some(revision)) = (bump(message), commit["sha"].as_str()) else {
			continue;
		};
		claims.push(Claim {
			version: to.to_owned(),
			revision: revision.to_owned(),
			message: message.to_owned(),
		});
		if let Some(parent) = commit["parents"][0]["sha"].as_str() {
			oldest = Some(Claim {
				version: from.to_owned(),
				revision: parent.to_owned(),
				message: format!("before `{message}`"),
			});
		}
	}
	claims.extend(oldest);
	claims
}

fn bump(message: &str) -> Option<(&str, &str)> {
	let (left, right) = message
		.split_once(" -> ")
		.or_else(|| message.split_once(" \u{2192} "))?;
	let from = left.rsplit([' ', ':']).next()?;
	let to = right.split_whitespace().next()?;
	let version = |text: &str| text.chars().any(|ch| ch.is_ascii_digit());
	(version(from) && version(to)).then_some((from, to))
}

/// The path inside nixpkgs of a `meta.position`.
fn source_file(position: &str) -> Option<String> {
	let file = position.rsplit_once(':').map_or(position, |(file, _)| file);
	let at = file.find("/pkgs/")?;
	file.get(at + 1..).map(str::to_owned)
}

/// The answer for one candidate, before anything is written.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
	pub attr: String,
	pub version: Option<String>,
	pub revision: String,
	pub system: String,
	/// Reasons the pin would fail. A pin is only written when there are none.
	pub blockers: Vec<String>,
	pub warnings: Vec<String>,
	/// What the check covered.
	pub checked: Vec<String>,
	#[serde(skip)]
	pub locked: LockedNixpkgs,
}

/// Which revision to take a package from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinChoice {
	/// A nixpkgs commit.
	Revision(String),
	/// A channel's current revision.
	Channel(String),
	/// A pin already known, with its hash.
	Locked(LockedNixpkgs),
}

/// Checks that `attr` can be taken from `choice` in `scope`: it evaluates for
/// this platform there, and the configuration's nixpkgs settings allow it.
pub async fn check_pin(
	engine: &Engine,
	scope: Target,
	attr: &str,
	choice: &PinChoice,
	system: &str,
) -> Result<Check> {
	let locked = match choice {
		PinChoice::Locked(locked) => locked.clone(),
		PinChoice::Revision(revision) => {
			anyhow::ensure!(
				(7..=40).contains(&revision.len())
					&& revision.chars().all(|ch| ch.is_ascii_hexdigit()),
				"`{revision}` is not a nixpkgs commit"
			);
			let known = other_locked(engine)
				.into_iter()
				.map(|(_, locked)| locked)
				.find(|locked| locked.rev.starts_with(revision));
			match known {
				Some(locked) => locked,
				None => resolve(&format!("github:NixOS/nixpkgs/{revision}"), system).await?,
			}
		}
		PinChoice::Channel(name) => resolve(name, system).await?,
	};
	if crate::configurations::selected_layout(&engine.config)?.is_none()
		&& let Some(named) = noxios_settings_engine::declared::beside_the_managed(
			&engine.config.main_file_for(scope),
			&crate::configurations::package_file(&engine.config, scope)?,
			scope == Target::HomeManager,
			attr,
		) {
		bail!(
			"{attr} is declared by hand in {} at {}:{}, where Settings cannot take it out; remove it there first, or both versions may be installed",
			named.place,
			named.file.display(),
			named.line
		);
	}
	if let Some(package) = engine
		.external_packages
		.iter()
		.find(|package| package.name == attr && scope_matches(package.scope, scope))
	{
		let first = if package.migratable {
			"migrate it first"
		} else {
			"remove it there first"
		};
		bail!(
			"{attr} is declared by hand in {} at {}:{}; {first}, or both versions would be installed",
			package.source_attr,
			engine.config.main_file_for(scope).display(),
			package.line + 1
		);
	}

	let source = PackageSource::pinned(&locked, system);
	let status = package_status(&source, attr).await?;
	let mut blockers = Vec::new();
	let mut warnings = Vec::new();
	let mut checked = vec![format!("evaluated for {system} at {}", short(&locked.rev))];
	if !status.can_evaluate() || !status.available {
		blockers.extend(status.concerns());
	} else {
		let concerns = status.concerns();
		match allowed(engine, scope, attr, &locked, system).await {
			Ok(Verdict {
				by,
				error: None,
				fallback,
			}) => {
				checked.push(format!("allowed by {by}"));
				if fallback {
					warnings.push(
						"checked with nixpkgs' default settings, not with your configuration's overlays and nixpkgs settings".into(),
					);
				}
				warnings.extend(concerns);
			}
			Ok(Verdict {
				by,
				error: Some(error),
				..
			}) => {
				checked.push(format!("refused by {by}"));
				blockers.push(error);
				warnings.extend(concerns);
			}
			Err(error) => blockers.push(format!("the configuration could not check it: {error:#}")),
		}
		let mut missing = Vec::new();
		let listings = Listings::new().await?;
		for output in status.outputs.iter().filter(|output| output.installed) {
			let Some(path) = &output.path else { continue };
			if !std::path::Path::new(path).exists()
				&& !listings.is_cached(path).await.unwrap_or(false)
			{
				missing.push(output.name.clone());
			}
		}
		if missing.is_empty() {
			checked.push("a built copy is available".into());
		} else {
			warnings.push(format!(
				"no binary cache has output {}, so it would be built on this machine",
				missing.join(", ")
			));
		}
	}
	Ok(Check {
		attr: attr.into(),
		version: status.version,
		revision: locked.rev.clone(),
		system: system.into(),
		blockers,
		warnings,
		checked,
		locked,
	})
}

async fn resolve(reference: &str, system: &str) -> Result<LockedNixpkgs> {
	PackageSource::channel(reference, system)
		.await?
		.as_locked_nixpkgs()
		.with_context(|| {
			format!("{reference} is not a GitHub nixpkgs, which is what a pin records")
		})
}

struct Verdict {
	by: String,
	error: Option<String>,
	/// The configuration could not be evaluated, so nixpkgs' defaults decided.
	fallback: bool,
}

/// Evaluates the pinned package exactly as the generated module does, with
/// the configuration's own nixpkgs settings.
async fn allowed(
	engine: &Engine,
	scope: Target,
	attr: &str,
	locked: &LockedNixpkgs,
	system: &str,
) -> Result<Verdict> {
	let package = select_expr(&format!("({})", locked.import_expr()), attr);
	let reason = match evaluable(&engine.config, scope).await {
		Ok(target) => {
			let expr = format!(
				"let pkgs = {}; in ({package}).drvPath",
				package_set(&target)
			);
			return Ok(Verdict {
				by: format!("the nixpkgs settings of {}", target.attr()),
				error: eval_impure_json(&expr)
					.await
					.err()
					.map(|error| error.to_string()),
				fallback: false,
			});
		}
		Err(reason) => reason,
	};
	let source = PackageSource::pinned(locked, system);
	let expr = format!(
		"({}).drvPath",
		select_expr(&source.import_expr("{ }"), attr)
	);
	let output = nix_cli::eval_output(&expr).await?;
	Ok(Verdict {
		by: format!(
			"nixpkgs' default settings, because your configuration could not be evaluated ({reason})"
		),
		error: (!output.success).then(|| nix_cli::error_line(&output.stderr)),
		fallback: true,
	})
}

/// The configuration of `scope`, when its packages can be evaluated, or why
/// not.
async fn evaluable(config: &Config, scope: Target) -> Result<ConfigRef, String> {
	if !config.flake_file().is_file() {
		return Err("it has no flake.nix".into());
	}
	let target = crate::preflight::config_for(config, scope)
		.await
		.map_err(|error| {
			format!("{error:#}")
				.lines()
				.next()
				.unwrap_or_default()
				.to_owned()
		})?;
	match readable(&target).await {
		Ok(()) => Ok(target),
		Err(error) => Err(format!("{} does not evaluate: {error}", target.attr())),
	}
}

/// What a configuration builds for `pkgs.<attr>`, with its nixpkgs settings
/// and overlays.
pub(crate) struct Configured {
	/// The flake output.
	pub(crate) by: String,
	/// The version it builds, or why it refuses.
	pub(crate) version: Result<Option<String>, String>,
}

/// Evaluates `attr` in the configuration of `scope`. The error says why that
/// configuration cannot be evaluated.
pub(crate) async fn configured(
	config: &Config,
	scope: Target,
	attr: &str,
) -> Result<Configured, String> {
	let target = evaluable(config, scope).await?;
	let expr = format!(
		"let package = {}; in builtins.seq package.drvPath (package.version or null)",
		select_expr(&package_set(&target), attr)
	);
	let version = eval_impure_json(&expr)
		.await
		.map(|version| version.as_str().map(str::to_owned))
		.map_err(|error| error.to_string());
	Ok(Configured {
		by: target.attr(),
		version,
	})
}

fn package_set(target: &ConfigRef) -> String {
	format!(
		"(builtins.getFlake {}).{}.pkgs",
		nix_string(&target.root.display().to_string()),
		target.attr()
	)
}

async fn readable(target: &ConfigRef) -> Result<(), String> {
	let mut args = flake_args(&["eval", "--impure", "--json", "--expr"]);
	args.push(format!(
		"{}.stdenv.hostPlatform.system",
		package_set(target)
	));
	match nix_cli::run(&args, 1024 * 1024).await {
		Ok(output) if output.success => Ok(()),
		Ok(output) => Err(nix_cli::error_line(&output.stderr)),
		Err(error) => Err(format!("{error:#}")),
	}
}

/// The pins `scope` has, by attribute. Those in a module that nothing loads
/// have no effect and are not here.
pub fn pins(engine: &Engine, scope: Target) -> Result<Vec<(String, LockedNixpkgs)>> {
	Ok(engine.overrides(scope)?.pins.into_iter().collect())
}

impl Versions {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(format!("Versions of {}", self.attr));
		if let Some(revision) = &self.pinned {
			view.section(
				"Pinned now",
				vec![format!(
					"nixpkgs {} for {}",
					short(revision),
					self.scope.label()
				)],
			);
		}
		view.section(
			"Candidates",
			self.candidates
				.iter()
				.map(|candidate| {
					let revision = candidate.revision.as_deref().map_or("no revision", short);
					let version = candidate.version.as_deref().unwrap_or("unknown version");
					let supply = match &candidate.supply {
						Supply::Current => format!(
							"{} in {}",
							candidate.attr,
							match &self.source.origin {
								Origin::Locked { .. } => "your lock",
								Origin::SearchPath { .. } => "<nixpkgs>",
								Origin::Channel { name } => name,
							}
						),
						Supply::SameRevision => {
							format!("install {} instead; no pin needed", candidate.attr)
						}
						Supply::LockedInput { input } => format!("flake.lock node {input}"),
						Supply::LastGood => "your last successful rebuild".into(),
						Supply::Channel { name } => format!("channel {name}"),
						Supply::Commit { message } => {
							format!("commit message, not evaluated: {message}")
						}
						Supply::Revision => "the revision you named".into(),
					};
					let concerns = if candidate.concerns.is_empty() {
						String::new()
					} else {
						format!(" [{}]", candidate.concerns.join("; "))
					};
					format!("{version} at {revision}: {supply}{concerns}")
				})
				.collect(),
		);
		view.section("Notes", self.notes.clone());
		if self.pinned.is_some() {
			view.action(
				format!("Unpin {}", self.attr),
				Step::Queue(Op::Unpin {
					package: self.attr.clone(),
					scope: self.scope,
				}),
			);
		}
		for candidate in &self.candidates {
			let label = candidate.version.clone().unwrap_or_default();
			match (&candidate.supply, &candidate.revision) {
				(Supply::SameRevision, _) => view.action(
					format!("Details of {} {label}", candidate.attr),
					Step::Ask(Question::Status(candidate.attr.clone())),
				),
				(Supply::Current, _) | (_, None) => {}
				(_, Some(revision)) => view.action(
					format!("Check and pin {label} from {}", short(revision)),
					Step::Ask(Question::Pin {
						attr: candidate.attr.clone(),
						revision: revision.clone(),
					}),
				),
			}
		}
		view
	}
}

impl Check {
	#[must_use]
	pub fn op(&self, scope: Target) -> Op {
		Op::Pin {
			package: self.attr.clone(),
			scope,
			locked: self.locked.clone(),
		}
	}

	#[must_use]
	pub fn view(&self, scope: Target) -> ReportView {
		let version = self.version.as_deref().unwrap_or("unknown version");
		let mut view = ReportView::new(format!(
			"{} {version} from nixpkgs {}",
			self.attr,
			short(&self.revision)
		));
		view.section("Cannot be pinned", self.blockers.clone());
		view.section("Know before pinning", self.warnings.clone());
		view.section("Checked", self.checked.clone());
		if self.blockers.is_empty() {
			view.action(
				format!("Pin {} {version} for {}", self.attr, scope.label()),
				Step::Queue(self.op(scope)),
			);
		}
		view
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn commit_messages_supply_versions_and_the_one_before_them() {
		let commits: Vec<serde_json::Value> = serde_json::from_str(
			r#"[
				{"sha":"c3","commit":{"message":"ripgrep: 15.1.0 -> 15.2.0\n\nbody"},"parents":[{"sha":"c2"}]},
				{"sha":"c2","commit":{"message":"ripgrep: use finalAttrs"},"parents":[{"sha":"c1"}]},
				{"sha":"c1","commit":{"message":"ripgrep: 14.1.1 -> 15.1.0 (#1)"},"parents":[{"sha":"c0"}]}
			]"#,
		)
		.unwrap();
		let found: Vec<(String, String)> = claims(&commits)
			.into_iter()
			.map(|claim| (claim.version, claim.revision))
			.collect();
		assert_eq!(
			found,
			[
				("15.2.0".to_owned(), "c3".to_owned()),
				("15.1.0".to_owned(), "c1".to_owned()),
				("14.1.1".to_owned(), "c0".to_owned())
			]
		);
	}

	#[test]
	fn positions_become_paths_inside_nixpkgs() {
		assert_eq!(
			source_file("/nix/store/x-source/pkgs/by-name/ri/ripgrep/package.nix:66").as_deref(),
			Some("pkgs/by-name/ri/ripgrep/package.nix")
		);
		assert_eq!(source_file("/somewhere/else.nix:1"), None);
	}
}
