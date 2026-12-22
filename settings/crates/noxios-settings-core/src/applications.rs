//! The user application scope: applications one user owns, with their own
//! declaration, their own pinned nixpkgs, and their own profile.
//!
//! A change here evaluates only the application environment. It never reads
//! the NixOS or Home Manager configuration, never builds a system, and never
//! runs an activation script, so it needs no administrator and leaves the
//! running system generation alone.
//!
//! A change is planned first. The plan records the declaration and the
//! profile generation it was made against, and applying it is refused when
//! either has moved. Applying builds the staged declaration, saves it,
//! evaluates the saved file again, and only then switches the profile. A
//! journal undoes the save when the process dies in between.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use noxios_settings_config::{Config, Target};
use noxios_settings_engine::SettingValue;
use noxios_settings_engine::failure::pname;
use noxios_settings_engine::nix_cli::{
	self, MAX_OUTPUT_BYTES, flake_args, nix_string, nix_strings,
};
use noxios_settings_engine::package_status::{PackageStatus, package_status, select_expr};
use noxios_settings_engine::preflight::parse_dry_run;
use noxios_settings_engine::source::{Origin, PackageSource, short};
use serde::{Deserialize, Serialize};

use crate::options::OptionChange;
use crate::providers::Environment;
use crate::report_view::{Question, ReportView, Step};
use crate::{Engine, Op};

const HEADER: &str = "# Managed by noxi settings apps. Do not edit by hand.";
const MARKER: &str = "# noxios-settings:applications ";
/// Where each generation keeps the declaration that built it.
const EMBEDDED: &str = "share/noxios-settings/applications.json";
/// Collisions listed in a plan before the rest are counted.
const MAX_LISTED: usize = 12;

/// Where the scope keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
	/// The declaration, beside the other Settings files.
	pub declaration: PathBuf,
	/// Lock, journal, and candidate root.
	pub state: PathBuf,
	/// The profile link; generations sit beside it.
	pub profile: PathBuf,
	/// The user's home, for spelling paths portably.
	pub home: PathBuf,
}

impl Paths {
	pub fn from_process() -> Result<Self> {
		let home = directories::BaseDirs::new()
			.context("locating the home directory")?
			.home_dir()
			.to_path_buf();
		let state = std::env::var_os("XDG_STATE_HOME")
			.map(PathBuf::from)
			.filter(|path| path.is_absolute())
			.unwrap_or_else(|| home.join(".local/state"));
		Ok(Self {
			declaration: noxios_settings_config::settings_path()?
				.with_file_name("applications.nix"),
			state: state.join("noxios-settings"),
			profile: state.join("nix/profiles/noxios-applications"),
			home,
		})
	}

	fn journal(&self) -> PathBuf {
		self.state.join("applications-journal.json")
	}

	/// The profile as a login shell's `$HOME` spells it.
	fn portable_profile(&self) -> String {
		self.profile.strip_prefix(&self.home).map_or_else(
			|_| self.profile.display().to_string(),
			|rest| format!("$HOME/{}", rest.display()),
		)
	}
}

/// A nixpkgs refusal the user lifted for one application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Allow {
	Unfree,
	Insecure,
}

/// One declared application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Application {
	/// The package name and version it evaluated to when it was declared.
	pub name: String,
	#[serde(default)]
	pub version: Option<String>,
	#[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
	pub allow: BTreeSet<Allow>,
	/// A nixpkgs of its own, instead of the scope's.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<PackageSource>,
	/// `source` was chosen by hand, so updating everything leaves it alone.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub held: bool,
}

/// Everything the scope declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Declaration {
	/// The nixpkgs applications come from unless they name their own.
	pub source: PackageSource,
	pub applications: BTreeMap<String, Application>,
}

/// One requested change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
	Add {
		attr: String,
		allow: BTreeSet<Allow>,
		/// Take this application from its own nixpkgs and keep it there.
		source: Option<PackageSource>,
	},
	Remove {
		attr: String,
	},
	/// Move applications to a newer nixpkgs: every one that is not held, or
	/// only those named.
	Update {
		attrs: Vec<String>,
		source: Option<PackageSource>,
	},
}

impl Change {
	#[must_use]
	pub fn add(attr: impl Into<String>) -> Self {
		Self::Add {
			attr: attr.into(),
			allow: BTreeSet::new(),
			source: None,
		}
	}

	#[must_use]
	pub fn update() -> Self {
		Self::Update {
			attrs: Vec::new(),
			source: None,
		}
	}

	/// What the change does, for a button or a status line.
	#[must_use]
	pub fn label(&self) -> String {
		match self {
			Self::Add { attr, .. } => format!("add {attr} to user applications"),
			Self::Remove { attr } => format!("remove {attr} from user applications"),
			Self::Update { attrs, .. } if attrs.is_empty() => "update user applications".into(),
			Self::Update { attrs, .. } => {
				format!("update {} in user applications", attrs.join(", "))
			}
		}
	}
}

/// The system state a user application change must leave alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemState {
	/// What `/run/current-system` points at.
	pub running: Option<PathBuf>,
	/// What the system profile, and so the boot default, points at.
	pub boot_default: Option<PathBuf>,
}

impl SystemState {
	fn read() -> Self {
		let root = crate::providers::profile_root();
		Self {
			running: fs::read_link(root.join("run/current-system")).ok(),
			boot_default: fs::read_link(root.join("nix/var/nix/profiles/system")).ok(),
		}
	}
}

/// A reviewed change, frozen against the state it was planned from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
	pub summary: Vec<String>,
	#[serde(skip)]
	declaration: Declaration,
	/// The declaration's bytes when the plan was made.
	#[serde(skip)]
	base: Option<Vec<u8>>,
	/// What the profile pointed at when the plan was made.
	#[serde(skip)]
	generation: Option<PathBuf>,
	pub profile: PathBuf,
	pub source: PackageSource,
	/// Derivations that would be built here.
	pub builds: Vec<String>,
	/// Store paths that would be downloaded.
	pub downloads: usize,
	/// The same package or executable elsewhere, and which one runs.
	pub duplicates: Vec<String>,
	pub notes: Vec<String>,
	pub changed: bool,
	/// Not on PATH yet, so what is installed has to be run by path.
	pub on_path: bool,
}

/// What applying a plan did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Applied {
	pub environment: PathBuf,
	/// `None` for a build that saved nothing.
	pub generation: Option<u32>,
	pub declaration: Option<PathBuf>,
	pub system: SystemState,
	/// The running system and the boot default are what they were before.
	pub system_unchanged: bool,
	/// Executables another scope also provides.
	pub duplicates: Vec<String>,
	pub notes: Vec<String>,
}

/// One generation of the application profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Generation {
	pub number: u32,
	pub current: bool,
	/// Applications and their versions, when the generation records them.
	pub applications: BTreeMap<String, Option<String>>,
}

/// The scope as it stands.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
	pub declaration: PathBuf,
	pub profile: PathBuf,
	pub source: Option<PackageSource>,
	pub applications: BTreeMap<String, Application>,
	pub generations: Vec<Generation>,
	/// The saved declaration is what the active generation was built from.
	pub in_sync: bool,
	pub on_path: bool,
	/// An interrupted change was found and undone.
	pub recovered: Option<String>,
	pub duplicates: Vec<String>,
}

/// The scope, with its files located.
#[derive(Debug, Clone)]
pub struct Applications {
	pub paths: Paths,
}

/// What an interrupted change needs to be finished or undone.
#[derive(Debug, Serialize, Deserialize)]
struct Journal {
	/// The environment the profile should end up at.
	environment: PathBuf,
	/// The declaration before the change, or `None` when there was none.
	before: Option<String>,
	/// The declaration the change saves.
	after: String,
}

impl Applications {
	pub fn from_process() -> Result<Self> {
		Ok(Self {
			paths: Paths::from_process()?,
		})
	}

	/// The saved declaration, or `None` before the first application.
	pub fn declaration(&self) -> Result<Option<Declaration>> {
		self.read_declaration()
			.map(|read| read.map(|(_, declaration)| declaration))
	}

	fn read_declaration(&self) -> Result<Option<(Vec<u8>, Declaration)>> {
		let path = &self.paths.declaration;
		let raw = match fs::read(path) {
			Ok(raw) => raw,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
			Err(error) => {
				return Err(error).with_context(|| format!("reading {}", path.display()));
			}
		};
		let declaration = parse(&String::from_utf8_lossy(&raw))
			.with_context(|| format!("{} is not an application declaration", path.display()))?;
		anyhow::ensure!(
			render(&declaration)?.as_bytes() == raw,
			"{} was edited by hand; move those edits elsewhere or delete the file, because a change here would overwrite them",
			path.display()
		);
		Ok(Some((raw, declaration)))
	}

	/// Works out what `changes` would do, without saving or building.
	///
	/// `fallback` is the nixpkgs a scope that declares nothing yet starts
	/// from.
	pub async fn plan(
		&self,
		config: &Config,
		environment: &Environment,
		fallback: Option<&PackageSource>,
		changes: &[Change],
	) -> Result<Plan> {
		let _lock = self.lock()?;
		self.recover()?;
		let read = self.read_declaration()?;
		let (base, current) = match read {
			Some((raw, declaration)) => (Some(raw), Some(declaration)),
			None => (None, None),
		};
		let before = current
			.clone()
			.map_or_else(BTreeMap::new, |declared| declared.applications);
		let mut declaration = match (current, fallback) {
			(Some(declaration), _) => declaration,
			(None, Some(source)) => Declaration {
				source: source.clone(),
				applications: BTreeMap::new(),
			},
			(None, None) => bail!("no user application is declared yet"),
		};
		let mut summary = Vec::new();
		let mut notes = Vec::new();
		for change in changes {
			self.change(config, &mut declaration, change, &mut summary, &mut notes)
				.await?;
		}

		let staged = tempfile::Builder::new()
			.prefix("noxios-applications-")
			.suffix(".nix")
			.tempfile()
			.context("staging the declaration")?;
		fs::write(staged.path(), render(&declaration)?).context("staging the declaration")?;
		let dry = dry_run(staged.path()).await?;
		let on_path = environment.on_path(&self.paths.profile.join("bin"));
		if !on_path {
			notes.push(format!(
				"{} is not on this process's PATH. `noxi settings apps connect` adds it to your configuration as a separate change.",
				self.paths.profile.join("bin").display()
			));
		}
		let mut duplicates = Vec::new();
		for change in changes {
			if let Change::Add { attr, .. } = change
				&& let Some(application) = declaration.applications.get(attr)
			{
				duplicates.extend(self.duplicate_packages(environment, &application.name));
			}
		}
		Ok(Plan {
			changed: before != declaration.applications
				|| base.as_deref() != Some(render(&declaration)?.as_bytes()),
			summary,
			source: declaration.source.clone(),
			declaration,
			base,
			generation: fs::read_link(&self.paths.profile).ok(),
			profile: self.paths.profile.clone(),
			builds: dry.0,
			downloads: dry.1,
			duplicates,
			notes,
			on_path,
		})
	}

	async fn change(
		&self,
		config: &Config,
		declaration: &mut Declaration,
		change: &Change,
		summary: &mut Vec<String>,
		notes: &mut Vec<String>,
	) -> Result<()> {
		match change {
			Change::Add {
				attr,
				allow,
				source,
			} => {
				let from = source.as_ref().unwrap_or(&declaration.source).clone();
				let status = package_status(&from, attr).await?;
				let previous = declaration.applications.get(attr);
				if previous.is_some() && source.is_none() && allow.is_empty() {
					notes.push(format!("{attr} is already declared."));
					return Ok(());
				}
				let application = declare(&from, &status, allow.clone(), source.clone())?;
				let version = application.version.clone().unwrap_or_default();
				summary.push(match previous {
					Some(old) => format!(
						"change {attr} {} -> {version} from {from}",
						old.version.as_deref().unwrap_or("unknown")
					),
					None => format!("add {attr} {version} from {from}"),
				});
				for concern in status.concerns() {
					notes.push(format!("{attr}: {concern}"));
				}
				if let Some(module) = nixos_module(&from, &application.name).await {
					notes.push(format!(
						"NixOS has {module}. This installs only the package; services, wrappers, and settings that module adds need your NixOS configuration."
					));
				}
				declaration.applications.insert(attr.clone(), application);
			}
			Change::Remove { attr } => {
				let old = declaration.applications.remove(attr).with_context(|| {
					format!(
						"{attr} is not a user application, so removing it here would do nothing"
					)
				})?;
				summary.push(format!(
					"remove {attr} {}",
					old.version.as_deref().unwrap_or_default()
				));
			}
			Change::Update { attrs, source } => {
				let newer = match source {
					Some(source) => source.clone(),
					None => refresh(config, &declaration.source).await?,
				};
				for attr in attrs {
					anyhow::ensure!(
						declaration.applications.contains_key(attr),
						"{attr} is not a user application"
					);
				}
				let everything = attrs.is_empty();
				for (attr, application) in &mut declaration.applications {
					let selected = attrs.contains(attr) || (everything && !application.held);
					if !selected {
						if everything {
							notes.push(format!("{attr} stays at the nixpkgs you chose for it."));
						}
						continue;
					}
					let status = package_status(&newer, attr).await?;
					let mut next = declare(&newer, &status, application.allow.clone(), None)
						.with_context(|| format!("{attr} cannot be updated"))?;
					// The scope's own nixpkgs moves only with everything in it.
					next.source = (!everything && !newer.same_packages(&declaration.source))
						.then(|| newer.clone());
					if next.version == application.version {
						notes.push(format!(
							"{attr} stays at {}",
							next.version.as_deref().unwrap_or("its version")
						));
					} else {
						summary.push(format!(
							"update {attr} {} -> {}",
							application.version.as_deref().unwrap_or("unknown"),
							next.version.as_deref().unwrap_or("unknown")
						));
					}
					*application = next;
				}
				if everything && !newer.same_packages(&declaration.source) {
					summary.push(format!("move user applications to {newer}"));
				}
				if everything {
					declaration.source = newer;
				}
			}
		}
		Ok(())
	}

	/// Builds the planned environment and saves nothing.
	pub async fn build(&self, plan: &Plan) -> Result<Applied> {
		let _lock = self.lock()?;
		let before = SystemState::read();
		let staged = self.stage(&plan.declaration)?;
		let (environment, _root) = self.realize(staged.path()).await?;
		let system = SystemState::read();
		Ok(Applied {
			environment,
			generation: None,
			declaration: None,
			system_unchanged: system == before,
			system,
			duplicates: Vec::new(),
			notes: vec!["Built only: the declaration and the profile are unchanged.".into()],
		})
	}

	/// Carries out `plan`. Refused when the declaration or the profile moved
	/// since it was made; a failure at any step leaves both as they were.
	pub async fn apply(&self, plan: &Plan, environment: &Environment) -> Result<Applied> {
		let _lock = self.lock()?;
		self.recover()?;
		self.check_fresh(plan)?;
		let before = SystemState::read();
		let staged = self.stage(&plan.declaration)?;
		let (built, _root) = self.realize(staged.path()).await?;
		// The build can take minutes, so what the plan was made against is
		// checked again right before it is replaced.
		self.check_fresh(plan)?;

		let after = render(&plan.declaration)?;
		self.save(&built, plan.base.as_deref(), &after)?;
		if let Err(error) = self.switch(&built, "the saved declaration").await {
			self.restore(plan.base.as_deref())?;
			return Err(error.context("nothing was changed"));
		}
		self.finish_journal()?;
		Ok(self.applied(built, before, environment))
	}

	/// Makes generation `number`, or the one before the current one, active.
	/// With `restore`, the declaration that built it is saved again too;
	/// otherwise the next change starts from the newer declaration.
	pub async fn rollback(
		&self,
		number: Option<u32>,
		restore: bool,
		environment: &Environment,
	) -> Result<Applied> {
		let _lock = self.lock()?;
		self.recover()?;
		let generations = self.generations();
		let current = generations
			.iter()
			.find(|generation| generation.current)
			.context("the user application profile has no generation yet")?
			.number;
		let target = match number {
			Some(number) => generations
				.iter()
				.map(|generation| generation.number)
				.find(|found| *found == number)
				.with_context(|| format!("there is no generation {number}"))?,
			None => generations
				.iter()
				.map(|generation| generation.number)
				.filter(|number| *number < current)
				.max()
				.context("there is no older generation")?,
		};
		let built = fs::canonicalize(self.generation_link(target))
			.with_context(|| format!("generation {target} is no longer in the store"))?;
		let before = SystemState::read();
		let read = self.read_declaration()?;
		if restore {
			let raw = fs::read_to_string(built.join(EMBEDDED))
				.with_context(|| format!("generation {target} does not record its declaration"))?;
			let declaration: Declaration =
				serde_json::from_str(&raw).context("reading the generation's declaration")?;
			if let Some((_, saved)) = &read {
				let kept = generations.iter().any(|generation| {
					read_embedded(&self.generation_link(generation.number)).as_ref() == Some(saved)
				});
				anyhow::ensure!(
					kept,
					"the saved declaration is in no generation, so restoring an older one would lose it"
				);
			}
			let base = read.map(|(raw, _)| raw);
			self.save(&built, base.as_deref(), &render(&declaration)?)?;
			if let Err(error) = self.switch_generation(target).await {
				self.restore(base.as_deref())?;
				return Err(error.context("nothing was changed"));
			}
			self.finish_journal()?;
		} else {
			self.switch_generation(target).await?;
		}
		let mut applied = self.applied(built, before, environment);
		if !restore {
			applied.declaration = None;
			applied.notes.push(
				"The saved declaration still lists the newer applications; the next change builds from it."
					.into(),
			);
		}
		Ok(applied)
	}

	/// Reads the scope, undoing an interrupted change first.
	pub fn status(&self, environment: &Environment) -> Result<Status> {
		let recovered = {
			let _lock = self.lock()?;
			self.recover()?
		};
		let declaration = self.declaration()?;
		let generations = self.generations();
		let active = read_embedded(&self.paths.profile);
		Ok(Status {
			in_sync: match (&declaration, &active) {
				(Some(saved), Some(active)) => saved == active,
				(None, None) => true,
				_ => false,
			},
			on_path: environment.on_path(&self.paths.profile.join("bin")),
			duplicates: self.executable_duplicates(environment, &self.paths.profile),
			declaration: self.paths.declaration.clone(),
			profile: self.paths.profile.clone(),
			source: declaration
				.as_ref()
				.map(|declaration| declaration.source.clone()),
			applications: declaration
				.map(|declaration| declaration.applications)
				.unwrap_or_default(),
			generations,
			recovered,
		})
	}

	/// Every generation still on disk, oldest first.
	#[must_use]
	pub fn generations(&self) -> Vec<Generation> {
		let Some((dir, name)) = self.paths.profile.parent().zip(
			self.paths
				.profile
				.file_name()
				.and_then(|name| name.to_str()),
		) else {
			return Vec::new();
		};
		let current = fs::read_link(&self.paths.profile).ok();
		let prefix = format!("{name}-");
		let mut generations: Vec<Generation> = fs::read_dir(dir)
			.into_iter()
			.flatten()
			.flatten()
			.filter_map(|entry| {
				let file = entry.file_name().into_string().ok()?;
				let number = file
					.strip_prefix(&prefix)?
					.strip_suffix("-link")?
					.parse()
					.ok()?;
				Some(Generation {
					number,
					current: current
						.as_ref()
						.and_then(|link| link.file_name())
						.is_some_and(|link| link == entry.file_name()),
					applications: read_embedded(&entry.path())
						.map(|declaration| {
							declaration
								.applications
								.into_iter()
								.map(|(attr, application)| (attr, application.version))
								.collect()
						})
						.unwrap_or_default(),
				})
			})
			.collect();
		generations.sort_by_key(|generation| generation.number);
		generations
	}

	/// The configuration change that puts the profile on PATH and its desktop
	/// entries in reach, for every session. It is a normal configuration
	/// change: it is reviewed, and it needs one rebuild.
	#[must_use]
	pub fn connect(&self, engine: &Engine, scope: Target) -> Op {
		let (path, entry) = match scope {
			// NixOS derives PATH, XDG_DATA_DIRS, and MANPATH from these.
			Target::NixosSystem => (["environment", "profiles"], self.paths.portable_profile()),
			Target::HomeManager => (
				["home", "sessionPath"],
				format!("{}/bin", self.paths.portable_profile()),
			),
		};
		let path: Vec<String> = path.into_iter().map(str::to_owned).collect();
		let mut entries = match engine.settings_for(scope).values.get(&path) {
			Some(SettingValue::StrList(entries)) => entries.clone(),
			_ => Vec::new(),
		};
		if !entries.contains(&entry) {
			entries.push(entry);
		}
		Op::SetOptions {
			changes: vec![OptionChange {
				path,
				value: Some(SettingValue::StrList(entries)),
			}],
			scope,
		}
	}

	/// A line for a shell's startup file that puts the profile on PATH without
	/// any rebuild.
	#[must_use]
	pub fn shell_line(&self) -> String {
		format!(
			"export PATH=\"{}/bin:$PATH\"",
			self.paths.portable_profile()
		)
	}

	fn applied(&self, built: PathBuf, before: SystemState, environment: &Environment) -> Applied {
		let system = SystemState::read();
		let mut notes = Vec::new();
		if !environment.on_path(&self.paths.profile.join("bin")) {
			notes.push(format!(
				"Not on this process's PATH. Run programs from {}, or use `noxi settings apps connect`.",
				self.paths.profile.join("bin").display()
			));
		}
		if built.join("share/applications").exists() && !data_dir_visible(&self.paths.profile) {
			notes.push(format!(
				"Desktop entries were installed, but XDG_DATA_DIRS of this process does not include {}.",
				self.paths.profile.join("share").display()
			));
		}
		Applied {
			generation: self
				.generations()
				.into_iter()
				.find(|generation| generation.current)
				.map(|generation| generation.number),
			declaration: Some(self.paths.declaration.clone()),
			system_unchanged: system == before,
			system,
			duplicates: self.executable_duplicates(environment, &built),
			environment: built,
			notes,
		}
	}

	/// Other scopes that hold a package of the same name.
	fn duplicate_packages(&self, environment: &Environment, name: &str) -> Vec<String> {
		let own = fs::canonicalize(&self.paths.profile).ok();
		environment
			.holding(pname(name))
			.into_iter()
			.filter(|(profile, _)| fs::canonicalize(&profile.path).ok() != own)
			.map(|(profile, package)| {
				format!(
					"{} already has {} in {}; removing it here leaves that copy",
					profile.label,
					crate::providers::store_name(&package),
					profile.path.display()
				)
			})
			.collect()
	}

	/// Executables of `built` that PATH also finds elsewhere, and which wins.
	fn executable_duplicates(&self, environment: &Environment, built: &Path) -> Vec<String> {
		let own = self.paths.profile.join("bin");
		let mut names: Vec<String> = fs::read_dir(built.join("bin"))
			.into_iter()
			.flatten()
			.flatten()
			.filter_map(|entry| entry.file_name().into_string().ok())
			.collect();
		names.sort();
		let mut found = Vec::new();
		for name in names {
			let candidates = environment.candidates(&name);
			let Some(other) = candidates.iter().find(|entry| entry.directory != own) else {
				continue;
			};
			let place = candidates.iter().position(|entry| entry.directory == own);
			let first = candidates
				.first()
				.is_some_and(|entry| entry.directory == own);
			found.push(match (place, first) {
				(Some(_), true) => format!(
					"{name}: this one runs; it hides {} ({})",
					other.file.display(),
					other.label
				),
				(Some(_), false) => format!(
					"{name}: {} ({}) runs, because it is earlier in PATH",
					other.file.display(),
					other.label
				),
				(None, _) => format!(
					"{name}: {} ({}) runs, because this profile is not on PATH",
					other.file.display(),
					other.label
				),
			});
		}
		if found.len() > MAX_LISTED {
			let rest = found.len() - MAX_LISTED;
			found.truncate(MAX_LISTED);
			found.push(format!("and {rest} more executables"));
		}
		found
	}

	fn generation_link(&self, number: u32) -> PathBuf {
		let mut name = self
			.paths
			.profile
			.file_name()
			.unwrap_or_default()
			.to_os_string();
		name.push(format!("-{number}-link"));
		self.paths.profile.with_file_name(name)
	}

	fn check_fresh(&self, plan: &Plan) -> Result<()> {
		let now = match fs::read(&self.paths.declaration) {
			Ok(raw) => Some(raw),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
			Err(error) => return Err(error).context("reading the declaration"),
		};
		anyhow::ensure!(
			now == plan.base,
			"{} changed since this plan was made; plan it again",
			self.paths.declaration.display()
		);
		anyhow::ensure!(
			fs::read_link(&self.paths.profile).ok() == plan.generation,
			"the application profile changed since this plan was made; plan it again"
		);
		Ok(())
	}

	/// Writes the candidate beside the declaration, so saving it is a rename.
	fn stage(&self, declaration: &Declaration) -> Result<tempfile::NamedTempFile> {
		let dir = parent(&self.paths.declaration)?;
		fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		let mut staged = tempfile::Builder::new()
			.prefix(".applications-")
			.suffix(".nix")
			.tempfile_in(dir)
			.context("staging the declaration")?;
		staged
			.write_all(render(declaration)?.as_bytes())
			.context("staging the declaration")?;
		Ok(staged)
	}

	/// Builds the environment `file` declares. The returned guard keeps it
	/// from being collected until the profile holds it.
	async fn realize(&self, file: &Path) -> Result<(PathBuf, CandidateRoot)> {
		fs::create_dir_all(&self.paths.state)
			.with_context(|| format!("creating {}", self.paths.state.display()))?;
		let root = CandidateRoot(self.paths.state.join("applications-candidate"));
		let mut args = flake_args(&["build", "--print-out-paths", "--out-link"]);
		args.extend([
			root.0.display().to_string(),
			"--file".into(),
			file.display().to_string(),
			"environment".into(),
		]);
		let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"building the application environment failed, and nothing was changed: {}",
			nix_cli::error_line(&output.stderr)
		);
		Ok((single_path(&output.stdout)?, root))
	}

	/// Journals the replacement and puts the new declaration in place.
	fn save(&self, built: &Path, before: Option<&[u8]>, after: &str) -> Result<()> {
		let journal = Journal {
			environment: built.into(),
			before: before.map(|raw| String::from_utf8_lossy(raw).into_owned()),
			after: after.into(),
		};
		fs::create_dir_all(&self.paths.state)
			.with_context(|| format!("creating {}", self.paths.state.display()))?;
		write_atomic(&self.paths.journal(), &serde_json::to_vec(&journal)?)?;
		write_atomic(&self.paths.declaration, after.as_bytes())
	}

	/// Checks that the saved declaration is the one that was built, then
	/// switches the profile to it.
	async fn switch(&self, built: &Path, what: &str) -> Result<()> {
		let mut args = flake_args(&["eval", "--raw", "--file"]);
		args.extend([
			self.paths.declaration.display().to_string(),
			"environment.outPath".into(),
		]);
		let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"evaluating {what} failed: {}",
			nix_cli::error_line(&output.stderr)
		);
		let saved = String::from_utf8_lossy(&output.stdout).trim().to_owned();
		anyhow::ensure!(
			Path::new(&saved) == built,
			"{what} evaluates to {saved}, not to the environment that was built"
		);
		self.nix_env(&["--set".into(), built.display().to_string()])
			.await
	}

	async fn switch_generation(&self, number: u32) -> Result<()> {
		self.nix_env(&["--switch-generation".into(), number.to_string()])
			.await
	}

	async fn nix_env(&self, args: &[String]) -> Result<()> {
		let dir = parent(&self.paths.profile)?;
		fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
		let mut all = vec![
			"--profile".to_owned(),
			self.paths.profile.display().to_string(),
		];
		all.extend_from_slice(args);
		let output = nix_cli::run_program("nix-env", &all, MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"switching the application profile failed: {}",
			nix_cli::error_line(&output.stderr)
		);
		Ok(())
	}

	fn restore(&self, before: Option<&[u8]>) -> Result<()> {
		match before {
			Some(raw) => write_atomic(&self.paths.declaration, raw)?,
			None => {
				fs::remove_file(&self.paths.declaration).context("removing the declaration")?;
			}
		}
		self.finish_journal()
	}

	fn finish_journal(&self) -> Result<()> {
		match fs::remove_file(self.paths.journal()) {
			Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
				Err(error).context("clearing the application journal")
			}
			_ => Ok(()),
		}
	}

	/// Settles a change that was interrupted: kept when the profile reached
	/// the new environment, undone otherwise. A declaration someone edited in
	/// the meantime is left alone.
	fn recover(&self) -> Result<Option<String>> {
		// The caller holds the lock, so a candidate root left here belongs to
		// a change that died.
		let _ = fs::remove_file(self.paths.state.join("applications-candidate"));
		let Ok(raw) = fs::read(self.paths.journal()) else {
			return Ok(None);
		};
		let journal: Journal =
			serde_json::from_slice(&raw).context("reading the application journal")?;
		let saved = fs::read_to_string(&self.paths.declaration).ok();
		if fs::canonicalize(&self.paths.profile).ok().as_ref() == Some(&journal.environment)
			&& saved.as_ref() == Some(&journal.after)
		{
			self.finish_journal()?;
			return Ok(None);
		}
		if saved == journal.before {
			self.finish_journal()?;
			return Ok(Some(
				"an interrupted change had not been saved; nothing changed".into(),
			));
		}
		anyhow::ensure!(
			saved.as_ref() == Some(&journal.after),
			"an application change was interrupted and {} was edited since; compare it with {} and delete that journal",
			self.paths.declaration.display(),
			self.paths.journal().display()
		);
		self.restore(journal.before.as_ref().map(String::as_bytes))?;
		Ok(Some(
			"an interrupted change was undone; the declaration matches the active applications again"
				.into(),
		))
	}

	/// One change at a time, across every front-end.
	fn lock(&self) -> Result<File> {
		fs::create_dir_all(&self.paths.state)
			.with_context(|| format!("creating {}", self.paths.state.display()))?;
		let path = self.paths.state.join("applications.lock");
		let file = File::options()
			.create(true)
			.truncate(false)
			.write(true)
			.open(&path)
			.with_context(|| format!("opening {}", path.display()))?;
		// SAFETY: `file` owns a valid descriptor for the whole call.
		let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
		anyhow::ensure!(
			locked == 0,
			"another change to the user applications is running"
		);
		Ok(file)
	}
}

fn read_embedded(generation: &Path) -> Option<Declaration> {
	serde_json::from_slice(&fs::read(generation.join(EMBEDDED)).ok()?).ok()
}

/// The application `profile` declares that `package` is, or `None` when it
/// came along with another one.
pub(crate) fn declared_as(profile: &Path, package: &Path) -> Option<String> {
	let declaration = read_embedded(profile)?;
	let name = crate::providers::package_name(package);
	declaration
		.applications
		.into_iter()
		.find(|(_, application)| pname(&application.name) == name)
		.map(|(attr, _)| attr)
}

/// Removes the candidate's garbage-collector root when the change is over.
struct CandidateRoot(PathBuf);

impl Drop for CandidateRoot {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.0);
	}
}

/// Turns an evaluated package into a declared application, or says why not.
fn declare(
	source: &PackageSource,
	status: &PackageStatus,
	allow: BTreeSet<Allow>,
	own: Option<PackageSource>,
) -> Result<Application> {
	let attr = &status.attr;
	if !status.can_evaluate() || !status.available || status.broken {
		let hint = status
			.named_replacement()
			.map(|name| format!(" nixpkgs names {name} instead."))
			.unwrap_or_default();
		bail!(
			"{attr} cannot be installed from {source}: {}.{hint}",
			status.concerns().join("; ")
		);
	}
	anyhow::ensure!(
		!status.unfree || allow.contains(&Allow::Unfree),
		"{attr} is unfree ({}); allow it for this application with --allow-unfree",
		status.licenses.join(", ")
	);
	anyhow::ensure!(
		status.vulnerabilities.is_empty() || allow.contains(&Allow::Insecure),
		"{attr} is marked insecure ({}); allow it for this application with --allow-insecure",
		status.vulnerabilities.join("; ")
	);
	Ok(Application {
		name: status.name.clone().unwrap_or_else(|| attr.clone()),
		version: status.version.clone(),
		allow,
		held: own.is_some(),
		source: own,
	})
}

/// The nixpkgs an update moves to: whatever the scope followed, as it is now.
pub async fn refresh(config: &Config, source: &PackageSource) -> Result<PackageSource> {
	match &source.origin {
		Origin::Locked { .. } => PackageSource::locked(&config.config_root(), &source.system),
		Origin::Channel { name } => PackageSource::channel(name, &source.system).await,
		Origin::SearchPath { .. } => PackageSource::search_path(&source.system).await,
	}
}

/// The NixOS module of the same name, when this nixpkgs has one.
async fn nixos_module(source: &PackageSource, name: &str) -> Option<String> {
	let name = pname(name);
	let expr = format!(
		"let modules = {} + \"/nixos/modules/programs/\"; name = {}; in builtins.pathExists (modules + name + \".nix\") || builtins.pathExists (modules + name + \"/default.nix\")",
		source.tree_expr(),
		nix_string(name)
	);
	(nix_cli::eval_json(&expr).await.ok()? == serde_json::Value::Bool(true))
		.then(|| format!("a `programs.{name}` module"))
}

/// What building `file` would build and download.
async fn dry_run(file: &Path) -> Result<(Vec<String>, usize)> {
	let mut args = flake_args(&["build", "--dry-run", "--no-link", "--file"]);
	args.extend([file.display().to_string(), "environment".into()]);
	let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
	anyhow::ensure!(
		output.success,
		"evaluating the applications failed: {}",
		nix_cli::error_line(&output.stderr)
	);
	let dry = parse_dry_run(&output.stderr);
	Ok((dry.built, dry.fetched))
}

/// Renders the declaration: a Nix file that builds on its own, with the data
/// it came from on its marker line.
pub fn render(declaration: &Declaration) -> Result<String> {
	let json = serde_json::to_string(declaration).context("writing the declaration")?;
	let mut sources: Vec<&PackageSource> = vec![&declaration.source];
	for application in declaration.applications.values() {
		if let Some(source) = &application.source
			&& !sources.contains(&source)
		{
			sources.push(source);
		}
	}
	let names = |allow: Allow| {
		nix_strings(
			declaration
				.applications
				.values()
				.filter(|application| application.allow.contains(&allow))
				.map(|application| match allow {
					Allow::Unfree => pname(&application.name).to_owned(),
					Allow::Insecure => application.name.clone(),
				}),
		)
	};
	let config = format!(
		"{{ allowUnfreePredicate = package: builtins.elem (package.pname or (builtins.parseDrvName package.name).name) {}; permittedInsecurePackages = {}; }}",
		names(Allow::Unfree),
		names(Allow::Insecure)
	);
	let mut out = format!("{HEADER}\n{MARKER}{json}\nlet\n\tconfig = {config};\n");
	for (index, source) in sources.iter().enumerate() {
		out.push_str(&format!(
			"\tpkgs{index} = {};\n",
			source.import_expr("config")
		));
	}
	out.push_str(
		"in\n{\n\tenvironment = pkgs0.buildEnv {\n\t\tname = \"noxios-applications\";\n\t\tpaths = [\n",
	);
	for (attr, application) in &declaration.applications {
		let index = application
			.source
			.as_ref()
			.and_then(|source| sources.iter().position(|known| *known == source))
			.unwrap_or_default();
		out.push_str(&format!(
			"\t\t\t{}\n",
			select_expr(&format!("pkgs{index}"), attr)
		));
	}
	out.push_str(&format!(
		"\t\t\t(pkgs0.writeTextDir {} {})\n\t\t];\n\t\textraOutputsToInstall = [ \"man\" ];\n\t}};\n}}\n",
		nix_string(EMBEDDED),
		nix_string(&json)
	));
	Ok(out)
}

/// Reads what a rendered declaration holds.
pub fn parse(raw: &str) -> Result<Declaration> {
	let json = raw
		.lines()
		.find_map(|line| line.strip_prefix(MARKER))
		.context("it has no application data line")?;
	serde_json::from_str(json).context("its application data line is damaged")
}

fn data_dir_visible(profile: &Path) -> bool {
	std::env::var_os("XDG_DATA_DIRS")
		.is_some_and(|dirs| std::env::split_paths(&dirs).any(|dir| dir == profile.join("share")))
}

fn single_path(stdout: &[u8]) -> Result<PathBuf> {
	let text = String::from_utf8_lossy(stdout);
	text.lines()
		.map(str::trim)
		.find(|line| line.starts_with('/'))
		.map(PathBuf::from)
		.context("the build printed no store path")
}

fn parent(path: &Path) -> Result<&Path> {
	path.parent()
		.with_context(|| format!("{} has no parent directory", path.display()))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
	let dir = parent(path)?;
	fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
	let mut file = tempfile::NamedTempFile::new_in(dir)
		.with_context(|| format!("writing in {}", dir.display()))?;
	file.write_all(bytes)
		.and_then(|()| file.as_file().sync_all())
		.with_context(|| format!("writing {}", path.display()))?;
	file.persist(path)
		.with_context(|| format!("replacing {}", path.display()))?;
	Ok(())
}

impl Plan {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(if self.changed {
			"Change user applications"
		} else {
			"User applications already match"
		});
		view.section("Changes", self.summary.clone());
		let mut work = vec![match self.downloads {
			0 => "nothing to download".to_owned(),
			count => format!("{count} store paths to download"),
		}];
		if !self.builds.is_empty() {
			let shown: Vec<&str> = self
				.builds
				.iter()
				.take(MAX_LISTED)
				.map(String::as_str)
				.collect();
			work.push(format!(
				"{} to build here: {}",
				self.builds.len(),
				shown.join(", ")
			));
		}
		view.section("Work", work);
		view.section("Also provided elsewhere", self.duplicates.clone());
		view.section("Notes", self.notes.clone());
		view.section(
			"Scope",
			vec![
				format!("your user only, in {}", self.profile.display()),
				format!("applications from {}", self.source),
				"no NixOS or Home Manager configuration is evaluated, built, or switched".into(),
			],
		);
		if self.changed {
			view.action("Apply", Step::Apply(Box::new(self.clone())));
		}
		view
	}
}

impl Applied {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(match self.generation {
			Some(number) => format!("User applications are at generation {number}"),
			None => "Built the application environment".to_owned(),
		});
		let mut lines = vec![format!("environment: {}", self.environment.display())];
		if let Some(declaration) = &self.declaration {
			lines.push(format!("declaration: {}", declaration.display()));
		}
		let link = |path: &Option<PathBuf>| {
			path.as_ref()
				.map_or_else(|| "none".to_owned(), |path| path.display().to_string())
		};
		lines.push(format!(
			"running system: {} ({})",
			link(&self.system.running),
			if self.system_unchanged {
				"unchanged"
			} else {
				"changed by something else meanwhile"
			}
		));
		lines.push(format!("boot default: {}", link(&self.system.boot_default)));
		view.section("Result", lines);
		view.section("Also provided elsewhere", self.duplicates.clone());
		view.section("Notes", self.notes.clone());
		view.action("Show user applications", Step::Ask(Question::Applications));
		view
	}
}

impl Status {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new("User applications");
		view.section("Recovered", self.recovered.iter().cloned().collect());
		view.section(
			"Applications",
			if self.applications.is_empty() {
				vec!["none declared".into()]
			} else {
				self.applications
					.iter()
					.map(|(attr, application)| {
						let mut line = format!(
							"{attr} {}",
							application.version.as_deref().unwrap_or_default()
						);
						if let Some(source) = &application.source {
							line.push_str(&format!(
								" from nixpkgs {}{}",
								short(source.identity()),
								if application.held { ", held" } else { "" }
							));
						}
						line
					})
					.collect()
			},
		);
		view.section(
			"Generations",
			self.generations
				.iter()
				.rev()
				.take(MAX_LISTED)
				.map(|generation| {
					let applications: Vec<String> = generation
						.applications
						.iter()
						.map(|(attr, version)| {
							format!("{attr} {}", version.as_deref().unwrap_or_default())
								.trim_end()
								.to_owned()
						})
						.collect();
					format!(
						"{}{}: {}",
						generation.number,
						if generation.current { " (active)" } else { "" },
						if applications.is_empty() {
							"no applications".into()
						} else {
							applications.join(", ")
						}
					)
				})
				.collect(),
		);
		view.section("Also provided elsewhere", self.duplicates.clone());
		let mut about = vec![format!("profile: {}", self.profile.display())];
		about.push(format!("declaration: {}", self.declaration.display()));
		if let Some(source) = &self.source {
			about.push(format!("applications from {source}"));
		}
		if !self.in_sync {
			about.push(
				"the declaration differs from the active generation; the next change builds from the declaration"
					.into(),
			);
		}
		if !self.on_path {
			about.push(
				"not on this process's PATH; `noxi settings apps connect` adds it to your configuration"
					.into(),
			);
		}
		view.section("About", about);
		if !self.applications.is_empty() {
			view.action(
				"Update all",
				Step::Ask(Question::PlanApplications(Change::update())),
			);
		}
		if self.generations.iter().any(|generation| generation.current)
			&& self.generations.len() > 1
		{
			view.action("Go back one generation", Step::Rollback);
		}
		for attr in self.applications.keys() {
			view.action(
				format!("Remove {attr}"),
				Step::Ask(Question::PlanApplications(Change::Remove {
					attr: attr.clone(),
				})),
			);
		}
		if !self.on_path {
			view.action("Add to PATH through the configuration", Step::Connect);
		}
		view
	}
}

#[cfg(test)]
#[path = "applications_tests.rs"]
mod tests;
