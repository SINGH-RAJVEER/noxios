//! Why a package or executable is still there: every profile that provides
//! it, which one the current PATH picks, what declares it, and which older
//! generations keep it.
//!
//! Everything here is read from profiles, the environment, and the user's
//! configuration files. What cannot be read that way is listed as unknown
//! rather than left out.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use noxios_settings_config::Target;
use noxios_settings_engine::nix_cli::{eval_impure_json, nix_string, split_attr};
use noxios_settings_engine::overrides::OverridesFile;
use noxios_settings_engine::preflight::{ConfigKind, ConfigRef};
use noxios_settings_engine::wiring::attr_name;
use serde::Serialize;

use crate::applications::{Change, Owner};
use crate::report_view::{Question, ReportView, Step};
use crate::{Engine, Op};

/// How deep a profile is searched for links into the store. Profiles link
/// whole directories where one package owns them, so packages show up early.
const MAX_PROFILE_DEPTH: usize = 5;

/// Which tool owns a profile, which decides how a package leaves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileKind {
	/// `/run/current-system/sw`.
	System,
	/// `/etc/profiles/per-user/<user>`: `users.users.<name>.packages`, and
	/// Home Manager when it is a NixOS module.
	NixosUser,
	/// A standalone Home Manager generation.
	HomeManager,
	/// The user's `nix profile` or `nix-env` profile.
	User,
	/// `/nix/var/nix/profiles/default`.
	Default,
	/// A package profile noxios Settings builds from the configuration.
	Settings,
	/// The user application scope.
	Applications,
	/// The machine application scope.
	MachineApplications,
	/// A directory on PATH that is in the store itself, such as from
	/// `nix shell` or a development shell.
	Shell,
}

/// A profile to look in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
	pub kind: ProfileKind,
	pub label: String,
	pub path: PathBuf,
}

/// What this process can see. Tests build one over fixture directories.
#[derive(Debug, Clone)]
pub struct Environment {
	pub path: Vec<PathBuf>,
	pub store: PathBuf,
	/// Setuid and capability wrappers NixOS generates.
	pub wrappers: PathBuf,
	pub profiles: Vec<Profile>,
}

/// Where the system profiles are: `/`, or `NOXIOS_SETTINGS_PROFILE_ROOT` for
/// a mounted system or a fixture.
pub(crate) fn profile_root() -> PathBuf {
	std::env::var_os("NOXIOS_SETTINGS_PROFILE_ROOT")
		.map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

impl Environment {
	/// Reads PATH and the standard profile locations of the current user.
	/// `NOXIOS_SETTINGS_PROFILE_ROOT` puts the system locations under another
	/// directory, for running against a mounted system or a fixture.
	pub fn from_process() -> Result<Self> {
		let root = profile_root();
		let home = directories::BaseDirs::new()
			.context("locating the home directory")?
			.home_dir()
			.to_path_buf();
		let state = std::env::var_os("XDG_STATE_HOME")
			.map(PathBuf::from)
			.filter(|path| path.is_absolute())
			.unwrap_or_else(|| home.join(".local/state"));
		let user = std::env::var("USER").unwrap_or_default();
		let mut environment = Self::new(
			&root,
			&home,
			&state,
			&user,
			std::env::var_os("PATH").unwrap_or_default(),
		);
		// nix reads this too.
		if let Some(store) = std::env::var_os("NIX_STORE_DIR") {
			environment.store = store.into();
		}
		Ok(environment)
	}

	#[must_use]
	pub fn new(root: &Path, home: &Path, state: &Path, user: &str, path: OsString) -> Self {
		let mut profiles = Vec::new();
		let mut add = |kind, label: &str, path: PathBuf| {
			profiles.push(Profile {
				kind,
				label: label.into(),
				path,
			});
		};
		add(
			ProfileKind::System,
			"NixOS system packages",
			root.join("run/current-system/sw"),
		);
		if !user.is_empty() {
			add(
				ProfileKind::NixosUser,
				"NixOS packages of this user",
				root.join("etc/profiles/per-user").join(user),
			);
		}
		add(
			ProfileKind::HomeManager,
			"Home Manager",
			state.join("nix/profiles/home-manager/home-path"),
		);
		add(
			ProfileKind::HomeManager,
			"Home Manager",
			root.join("nix/var/nix/profiles/per-user")
				.join(user)
				.join("home-manager/home-path"),
		);
		add(
			ProfileKind::Applications,
			"noxios Settings user applications",
			state.join("nix/profiles/noxios-applications"),
		);
		add(
			ProfileKind::MachineApplications,
			"noxios Settings machine applications",
			root.join("nix/var/nix/profiles/noxios-applications"),
		);
		add(
			ProfileKind::Settings,
			"noxios Settings home profile",
			// The path the generated module exports, whatever XDG_STATE_HOME is.
			home.join(".local/state/nix/profiles/noxios-settings"),
		);
		add(
			ProfileKind::Settings,
			"noxios Settings system profile",
			root.join("nix/var/nix/profiles/noxios-settings"),
		);
		add(ProfileKind::User, "user profile", home.join(".nix-profile"));
		add(ProfileKind::User, "user profile", state.join("nix/profile"));
		add(
			ProfileKind::Default,
			"default profile",
			root.join("nix/var/nix/profiles/default"),
		);
		let mut seen = BTreeSet::new();
		profiles
			.retain(|profile| fs::canonicalize(&profile.path).is_ok_and(|real| seen.insert(real)));
		// Shells read an empty entry as the current directory and a relative
		// one from it.
		let current = std::env::current_dir().unwrap_or_default();
		Self {
			path: std::env::split_paths(&path)
				.map(|dir| current.join(dir))
				.collect(),
			store: root.join("nix/store"),
			wrappers: root.join("run/wrappers/bin"),
			profiles,
		}
	}

	/// The store path that holds `path`, when it is in the store.
	fn store_path(&self, path: &Path) -> Option<PathBuf> {
		let rest = path.strip_prefix(&self.store).ok()?;
		let Component::Normal(name) = rest.components().next()? else {
			return None;
		};
		Some(self.store.join(name))
	}

	/// The profile whose directory `dir` belongs to.
	fn profile_of(&self, dir: &Path) -> Option<&Profile> {
		let real = fs::canonicalize(dir).ok()?;
		self.profiles.iter().find(|profile| {
			dir.starts_with(&profile.path)
				|| fs::canonicalize(&profile.path).is_ok_and(|root| real.starts_with(root))
		})
	}

	/// The first executable `name` on PATH, and which profile it came from.
	#[must_use]
	pub fn winner(&self, name: &str) -> Option<PathEntry> {
		self.candidates(name).into_iter().next()
	}

	/// Whether `dir` is on PATH.
	#[must_use]
	pub fn on_path(&self, dir: &Path) -> bool {
		self.path.iter().any(|entry| entry == dir)
	}

	/// Every executable called `name` on PATH, in the order a shell looks.
	#[must_use]
	pub fn candidates(&self, name: &str) -> Vec<PathEntry> {
		if name.is_empty() || name.contains('/') {
			return Vec::new();
		}
		let mut seen = BTreeSet::new();
		self.path
			.iter()
			.enumerate()
			.filter(|(_, dir)| dir.is_absolute() && seen.insert((*dir).clone()))
			.filter_map(|(position, dir)| {
				let file = dir.join(name);
				is_executable(&file).then(|| self.path_entry(position, dir, file))
			})
			.collect()
	}

	fn path_entry(&self, position: usize, dir: &Path, file: PathBuf) -> PathEntry {
		let chain = link_chain(&file);
		let target = chain.last().cloned().unwrap_or_else(|| file.clone());
		let package = self.store_path(&target);
		let through = chain
			.iter()
			.filter_map(|step| self.store_path(step))
			.filter(|step| Some(step) != package.as_ref())
			.fold(Vec::new(), |mut steps: Vec<PathBuf>, step| {
				if !steps.contains(&step) {
					steps.push(step);
				}
				steps
			});
		let profile = self.profile_of(dir);
		let kind = profile.map(|profile| profile.kind).or_else(|| {
			(dir != self.wrappers && self.store_path(dir).is_some()).then_some(ProfileKind::Shell)
		});
		PathEntry {
			position,
			kind,
			label: if dir == self.wrappers {
				"NixOS security wrapper".into()
			} else {
				match (profile, kind) {
					(Some(profile), _) => profile.label.clone(),
					(None, Some(_)) => "current shell environment".into(),
					(None, None) => "not a Nix profile".into(),
				}
			},
			directory: dir.into(),
			wraps: self.wrapped(&target),
			file,
			target,
			package,
			through,
		}
	}

	/// Follows the wrappers nixpkgs makes from `file` to the program that does
	/// the work.
	fn wrapped(&self, file: &Path) -> Vec<PathBuf> {
		let mut found: Vec<PathBuf> = Vec::new();
		// A wrapped program is rarely wrapped more than twice.
		while found.len() < 8 {
			let current = found.last().map_or(file, PathBuf::as_path);
			let Some(next) = wrapped_program(current)
				.filter(|next| next != current && !found.contains(next))
				.filter(|next| self.store_path(next).is_some() && is_executable(next))
			else {
				break;
			};
			found.push(next);
		}
		found
	}

	/// Profiles that hold a package called `name`.
	pub(crate) fn holding(&self, name: &str) -> Vec<(&Profile, PathBuf)> {
		self.profiles
			.iter()
			.flat_map(|profile| {
				self.profile_packages(&profile.path, "")
					.into_iter()
					.filter(|(package, _)| package_name(package) == name)
					.map(move |(package, _)| (profile, package))
			})
			.collect()
	}

	/// Packages of every profile whose store name or executable matches.
	fn packages(&self, names: &BTreeSet<String>, executable: &str) -> Vec<Provider> {
		self.profiles
			.iter()
			.flat_map(|profile| {
				let requested = requested_elements(&profile.path);
				let mut found: BTreeMap<PathBuf, bool> = BTreeMap::new();
				for (package, runs) in self.profile_packages(&profile.path, executable) {
					if runs || names.contains(&package_name(&package)) {
						*found.entry(package).or_default() |= runs;
					}
				}
				found.into_iter().map(move |(package, runs)| Provider {
					kind: profile.kind,
					label: profile.label.clone(),
					profile: profile.path.clone(),
					element: match profile.kind {
						ProfileKind::Applications | ProfileKind::MachineApplications => {
							crate::applications::declared_as(&profile.path, &package)
						}
						_ => requested
							.iter()
							.find(|element| element.holds(&package))
							.map(|element| element.name.clone()),
					},
					managed_by: requested.first().map(|element| element.tool),
					generations: older_generations(&profile.path, &package),
					provides_executable: runs,
					package,
				})
			})
			.collect()
	}

	/// The store paths a profile links into, and whether each is where the
	/// profile's `bin/<executable>` comes from.
	fn profile_packages(&self, profile: &Path, executable: &str) -> Vec<(PathBuf, bool)> {
		let Ok(root) = fs::canonicalize(profile) else {
			return Vec::new();
		};
		let own = self.store_path(&root);
		let mut packages: BTreeSet<PathBuf> = BTreeSet::new();
		let mut pending = vec![(root, 0)];
		while let Some((dir, depth)) = pending.pop() {
			let Ok(entries) = fs::read_dir(&dir) else {
				continue;
			};
			for entry in entries.flatten() {
				let path = entry.path();
				let Ok(kind) = entry.file_type() else {
					continue;
				};
				if kind.is_symlink() {
					if let Some(package) = fs::canonicalize(&path)
						.ok()
						.and_then(|real| self.store_path(&real))
					{
						packages.insert(package);
					}
				} else if kind.is_dir() && depth < MAX_PROFILE_DEPTH {
					pending.push((path, depth + 1));
				}
			}
		}
		// A profile can be one package itself, as `nix build --profile` makes.
		if let Some(own) = own {
			if packages.is_empty() {
				packages.insert(own);
			} else {
				packages.remove(&own);
			}
		}
		let runs = (!executable.is_empty())
			.then(|| fs::canonicalize(profile.join("bin").join(executable)).ok())
			.flatten()
			.and_then(|real| self.store_path(&real));
		packages
			.into_iter()
			.map(|package| {
				let runs = Some(&package) == runs.as_ref();
				(package, runs)
			})
			.collect()
	}
}

/// One executable on PATH.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathEntry {
	/// Index in PATH; the lowest one runs.
	pub position: usize,
	/// `None` for a directory that belongs to no profile.
	pub kind: Option<ProfileKind>,
	pub label: String,
	pub directory: PathBuf,
	pub file: PathBuf,
	/// The file that runs, with every link resolved.
	pub target: PathBuf,
	/// The store path of `target`, when it is in the store.
	pub package: Option<PathBuf>,
	/// Store paths the links pass through, outermost first.
	pub through: Vec<PathBuf>,
	/// The programs a nixpkgs wrapper at `target` starts, outermost first.
	pub wraps: Vec<PathBuf>,
}

/// One profile holding a matching package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Provider {
	pub kind: ProfileKind,
	pub label: String,
	pub profile: PathBuf,
	pub package: PathBuf,
	/// The profile element that brought it, when the profile keeps a manifest.
	pub element: Option<String>,
	/// `nix profile` or `nix-env`, when the profile keeps a manifest.
	pub managed_by: Option<&'static str>,
	pub provides_executable: bool,
	/// Older generations of this profile that still hold this store path.
	pub generations: Vec<u32>,
}

/// Something in the configuration that asks for the package.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Declaration {
	pub name: String,
	/// The option or manifest it is listed in.
	pub place: String,
	pub file: Option<PathBuf>,
	/// One-based, when the entry was found in a file by hand.
	pub line: Option<usize>,
	/// How to take it out again.
	pub removal: String,
	#[serde(skip)]
	op: Option<Op>,
}

/// The whole answer.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Explanation {
	pub name: String,
	/// Executables called `name` on PATH, in order. The first one runs.
	pub path: Vec<PathEntry>,
	pub providers: Vec<Provider>,
	pub declarations: Vec<Declaration>,
	pub unknowns: Vec<String>,
	/// Part of the configuration could not be read, so finding nothing does
	/// not mean that there is nothing.
	pub incomplete: bool,
}

/// Explains why `name`, a package or an executable, is present.
///
/// With `evaluate`, the options of that configuration are evaluated too, which
/// finds packages that modules add but no list in the user's files names.
pub async fn explain(
	engine: &Engine,
	environment: &Environment,
	name: &str,
	evaluate: Option<&ConfigRef>,
) -> Explanation {
	let path = environment.candidates(name);
	let mut names: BTreeSet<String> = BTreeSet::from([last_name(name)]);
	names.extend(
		path.iter()
			.filter_map(|entry| entry.package.as_deref())
			.map(package_name),
	);
	let mut providers = environment.packages(&names, name);
	names.extend(
		providers
			.iter()
			.filter(|provider| provider.provides_executable)
			.map(|provider| package_name(&provider.package)),
	);
	providers.sort_by_key(|provider| {
		(
			path.iter()
				.position(|entry| entry.directory == provider.profile.join("bin")),
			provider.profile.clone(),
		)
	});
	let mut declarations = declarations(engine, &names);
	let unreadable: Vec<String> = engine
		.unreadable_overrides()
		.into_iter()
		.map(|(_, problem)| {
			let mut problem = problem;
			if let Some(first) = problem.get_mut(..1) {
				first.make_ascii_uppercase();
			}
			problem
		})
		.collect();
	let incomplete = !unreadable.is_empty();
	let mut unknowns = unreadable;
	unknowns.extend([
		"Shell aliases, functions, and the shell's cached command locations; `type -a` in that shell shows them.".to_owned(),
		"PATH in other sessions. This is the PATH of the process that ran the check.".to_owned(),
	]);
	match evaluate {
		Some(config) => match module_declarations(config, &names).await {
			Ok(found) => {
				for item in found {
					let known = declarations.iter().any(|declared| {
						declared.place == item.place
							&& (declared.file == item.file || item.file.is_none())
							&& names.contains(&last_name(&declared.name))
					});
					if !known {
						declarations.push(item);
					}
				}
			}
			Err(error) => unknowns.push(format!(
				"Packages that modules add: evaluating the configuration failed: {}",
				format!("{error:#}").lines().next().unwrap_or_default()
			)),
		},
		None => unknowns.push(
			"Packages that modules add, such as through `programs.<name>.enable`. Evaluating the configuration finds those in NixOS and Home Manager package lists.".into(),
		),
	}
	Explanation {
		name: name.into(),
		path,
		providers,
		declarations,
		unknowns,
		incomplete,
	}
}

impl Explanation {
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.path.is_empty() && self.providers.is_empty() && self.declarations.is_empty()
	}

	/// The answer as every front-end shows it.
	#[must_use]
	pub fn view(&self) -> ReportView {
		let mut view = ReportView::new(if self.is_empty() && self.incomplete {
			format!(
				"{} was not found, but part of your configuration could not be read",
				self.name
			)
		} else if self.is_empty() {
			format!(
				"{} was not found in any profile, on PATH, or in your configuration",
				self.name
			)
		} else {
			format!("Why {} is here", self.name)
		});
		view.section(
			"Runs",
			self.path
				.iter()
				.enumerate()
				.map(|(index, entry)| {
					let state = if index == 0 { "wins" } else { "hidden" };
					let package = entry
						.package
						.as_deref()
						.map_or_else(|| entry.target.display().to_string(), store_name);
					let through: Vec<String> =
						entry.through.iter().map(|path| store_name(path)).collect();
					let through = if through.is_empty() {
						String::new()
					} else {
						format!(", through {}", through.join(", "))
					};
					let wraps: String = entry
						.wraps
						.iter()
						.map(|program| format!(", a wrapper that starts {}", program.display()))
						.collect();
					format!(
						"{state}: {} ({}) -> {package}{through}{wraps}",
						entry.file.display(),
						entry.label
					)
				})
				.collect(),
		);
		view.section(
			"Profiles that hold it",
			self.providers
				.iter()
				.flat_map(|provider| {
					let mut lines = vec![format!(
						"{}: {} in {}",
						provider.label,
						store_name(&provider.package),
						provider.profile.display()
					)];
					lines.push(format!("  to remove: {}", provider.removal()));
					if !provider.generations.is_empty() {
						lines.push(format!(
							"  also kept by older generations {}",
							numbers(&provider.generations)
						));
					}
					lines
				})
				.collect(),
		);
		view.section(
			"Declared in",
			self.declarations
				.iter()
				.flat_map(|item| {
					let place = match (&item.file, item.line) {
						(Some(file), Some(line)) => {
							format!("{} at {}:{line}", item.place, file.display())
						}
						(Some(file), None) => format!("{} in {}", item.place, file.display()),
						_ => item.place.clone(),
					};
					[
						format!("{}: {place}", item.name),
						format!("  to remove: {}", item.removal),
					]
				})
				.collect(),
		);
		view.section("Not checked", self.unknowns.clone());
		for item in &self.declarations {
			if let Some(op) = &item.op {
				view.action(
					format!("Remove {} from {}", item.name, item.place),
					Step::Queue(op.clone()),
				);
			}
		}
		for provider in &self.providers {
			if let (ProfileKind::Applications, Some(attr)) = (provider.kind, &provider.element) {
				let change = Change::Remove { attr: attr.clone() };
				view.action(
					format!("Remove {attr} from user applications"),
					Step::Ask(Question::PlanApplications(change)),
				);
			}
		}
		if let Some(package) = self.path.first().and_then(|entry| entry.package.as_deref()) {
			let name = package_name(package);
			if name != self.name {
				view.action(
					format!("Explain package {name}"),
					Step::Ask(Question::Why {
						name,
						evaluate: false,
					}),
				);
			}
		}
		view
	}
}

impl Provider {
	/// How a package leaves this kind of profile.
	#[must_use]
	pub fn removal(&self) -> String {
		match self.kind {
			ProfileKind::System => {
				"take it out of the NixOS configuration below and rebuild".into()
			}
			ProfileKind::NixosUser | ProfileKind::HomeManager => {
				"take it out of the Home Manager or user packages below and rebuild".into()
			}
			ProfileKind::Settings => "noxi settings remove, then apply".into(),
			ProfileKind::Applications | ProfileKind::MachineApplications => {
				let command = if self.kind == ProfileKind::Applications {
					Owner::User.command()
				} else {
					Owner::Machine.command()
				};
				match &self.element {
					Some(element) => format!("{command} remove {element}"),
					None => {
						format!(
							"it came with another application there; `{command} list` lists them"
						)
					}
				}
			}
			ProfileKind::User | ProfileKind::Default => {
				let profile = self.profile.display();
				match (self.managed_by, &self.element) {
					(Some("nix profile"), Some(element)) => {
						format!("nix profile remove --profile {profile} {element}")
					}
					(Some("nix-env"), Some(element)) => {
						format!("nix-env --profile {profile} --uninstall {element}")
					}
					_ => "the profile's manifest does not name it; it came with another package"
						.into(),
				}
			}
			ProfileKind::Shell => "leave this shell".into(),
		}
	}
}

/// An entry a profile's manifest asked for.
struct Element {
	name: String,
	store_paths: Vec<PathBuf>,
	tool: &'static str,
}

impl Element {
	/// Whether this element is, or links to, `package`.
	fn holds(&self, package: &Path) -> bool {
		self.store_paths.iter().any(|path| {
			path == package
				|| (path.join("manifest").exists() || is_environment(path))
					&& links_to(path, package)
		})
	}
}

/// Environments such as `home-manager-path` are made of links, so an element
/// can hold packages other than itself.
fn is_environment(path: &Path) -> bool {
	fs::read_dir(path.join("bin"))
		.into_iter()
		.flatten()
		.flatten()
		.take(1)
		.any(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink()))
}

fn links_to(environment: &Path, package: &Path) -> bool {
	["bin", "sbin", "lib", "share"]
		.iter()
		.filter_map(|dir| fs::read_dir(environment.join(dir)).ok())
		.flatten()
		.flatten()
		.any(|entry| fs::canonicalize(entry.path()).is_ok_and(|real| real.starts_with(package)))
}

/// Reads what was asked for from `manifest.json` (`nix profile`) or
/// `manifest.nix` (`nix-env`). Profiles built by NixOS and Home Manager keep
/// neither.
fn requested_elements(profile: &Path) -> Vec<Element> {
	if let Ok(raw) = fs::read(profile.join("manifest.json")) {
		return profile_elements(&raw);
	}
	fs::read_to_string(profile.join("manifest.nix"))
		.map(|raw| env_elements(&raw))
		.unwrap_or_default()
}

fn profile_elements(raw: &[u8]) -> Vec<Element> {
	let Ok(manifest) = serde_json::from_slice::<serde_json::Value>(raw) else {
		return Vec::new();
	};
	let read = |name: String, element: &serde_json::Value| Element {
		name,
		store_paths: element["storePaths"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|path| path.as_str().map(PathBuf::from))
			.collect(),
		tool: "nix profile",
	};
	match &manifest["elements"] {
		serde_json::Value::Object(elements) => elements
			.iter()
			.map(|(name, element)| read(name.clone(), element))
			.collect(),
		// Version 1 and 2 manifests number their elements.
		serde_json::Value::Array(elements) => elements
			.iter()
			.enumerate()
			.map(|(index, element)| read(index.to_string(), element))
			.collect(),
		_ => Vec::new(),
	}
}

/// `nix-env` writes its manifest as one Nix list of attribute sets with
/// quoted `name` and `outPath` values.
fn env_elements(raw: &str) -> Vec<Element> {
	let mut elements: Vec<Element> = Vec::new();
	for word in raw.split(['{', '}']) {
		let value = |key: &str| {
			let at = word.find(&format!("{key} = \""))?;
			let rest = word.get(at + key.len() + 4..)?;
			rest.split('"').next().map(str::to_owned)
		};
		let out = value("outPath").map(PathBuf::from);
		match (value(" name"), out) {
			(Some(name), Some(out)) => elements.push(Element {
				name,
				store_paths: vec![out],
				tool: "nix-env",
			}),
			(Some(name), None) => elements.push(Element {
				name,
				store_paths: Vec::new(),
				tool: "nix-env",
			}),
			(None, Some(out)) => {
				if let Some(last) = elements.last_mut() {
					last.store_paths.push(out);
				}
			}
			(None, None) => {}
		}
	}
	elements
}

/// Older generations of `profile` that hold `package`, newest first.
fn older_generations(profile: &Path, package: &Path) -> Vec<u32> {
	// `/run/current-system/sw` and Home Manager's `home-path` sit inside the
	// generation, whose links are beside the profile link.
	let (link, inside) = generation_link(profile);
	let (Some(dir), Some(name)) = (
		link.parent(),
		link.file_name().and_then(|name| name.to_str()),
	) else {
		return Vec::new();
	};
	let current = fs::canonicalize(&link).ok();
	let prefix = format!("{name}-");
	let mut generations: Vec<u32> = fs::read_dir(dir)
		.into_iter()
		.flatten()
		.flatten()
		.filter_map(|entry| {
			let name = entry.file_name().into_string().ok()?;
			let number: u32 = name
				.strip_prefix(&prefix)?
				.strip_suffix("-link")?
				.parse()
				.ok()?;
			let real = fs::canonicalize(entry.path()).ok()?;
			(Some(&real) != current.as_ref() && generation_holds(&real.join(&inside), package))
				.then_some(number)
		})
		.collect();
	generations.sort_unstable_by(|left, right| right.cmp(left));
	generations
}

/// The profile link whose generations hold `profile`, and the path from a
/// generation to the environment.
fn generation_link(profile: &Path) -> (PathBuf, PathBuf) {
	if profile.ends_with("run/current-system/sw") {
		let root = profile.ancestors().nth(3).unwrap_or(Path::new("/"));
		return (root.join("nix/var/nix/profiles/system"), "sw".into());
	}
	if profile.ends_with("home-manager/home-path") {
		return (
			profile.parent().unwrap_or(profile).to_path_buf(),
			"home-path".into(),
		);
	}
	// `~/.nix-profile` points at the profile link, which points at the
	// generation.
	let link = fs::read_link(profile).map_or_else(
		|_| profile.to_path_buf(),
		|target| {
			let named = target
				.file_name()
				.and_then(|name| name.to_str())
				.is_some_and(|name| name.ends_with("-link"));
			if target.is_absolute() && !named && fs::read_link(&target).is_ok() {
				target
			} else {
				profile.to_path_buf()
			}
		},
	);
	(link, PathBuf::new())
}

fn generation_holds(environment: &Path, package: &Path) -> bool {
	environment == package || links_to(environment, package)
}

/// Packages and flake outputs the user's files declare, managed or by hand.
fn declarations(engine: &Engine, names: &BTreeSet<String>) -> Vec<Declaration> {
	let wanted = |attr: &str| names.contains(&last_name(attr)) || names.contains(attr);
	let program = "noxi settings";
	let mut found = Vec::new();
	let pinned: Vec<(Target, String)> = [Target::HomeManager, Target::NixosSystem]
		.into_iter()
		.flat_map(|scope| {
			crate::versions::pins(engine, scope)
				.unwrap_or_default()
				.into_iter()
				.map(move |(attr, _)| (scope, attr))
		})
		.collect();
	for package in engine.managed_packages() {
		// A pinned package is listed as its pin below.
		if wanted(&package.name) && !pinned.contains(&(package.scope, package.name.clone())) {
			found.push(Declaration {
				removal: format!(
					"{program} remove {} --target {}",
					package.name,
					target_flag(package.scope)
				),
				place: format!("noxios Settings packages for {}", package.scope.label()),
				file: Some(engine.config.managed_file_for(package.scope)),
				line: None,
				op: Some(Op::Uninstall {
					name: package.name.clone(),
					scope: package.scope,
				}),
				name: package.name,
			});
		}
	}
	for package in &engine.external_packages {
		if wanted(&package.name) {
			let scope = match package.scope {
				noxios_settings_engine::ScanTarget::HomeManager => Target::HomeManager,
				noxios_settings_engine::ScanTarget::Nixos => Target::NixosSystem,
			};
			let file = engine.config.main_file_for(scope);
			let line = package.line + 1;
			found.push(Declaration {
				name: package.name.clone(),
				place: package.source_attr.clone(),
				removal: format!("delete it at {}:{line} and rebuild", file.display()),
				file: Some(file),
				line: Some(line),
				op: None,
			});
		}
	}
	for flake in &engine.flakes {
		if !wanted(&flake.name()) && !wanted(&flake.input) {
			continue;
		}
		found.push(Declaration {
			name: flake.name(),
			place: flake
				.declared_in
				.clone()
				.unwrap_or_else(|| format!("noxios Settings flakes for {}", flake.scope.label())),
			file: None,
			line: None,
			removal: if flake.removable {
				format!(
					"{program} flake remove {} --target {}",
					flake.name(),
					target_flag(flake.scope)
				)
			} else {
				"edit that list; it shares a line with other entries".into()
			},
			op: flake.removable.then(|| Op::UninstallFlakeOutput {
				input: flake.input.clone(),
				output: flake.output.clone(),
				scope: flake.scope,
			}),
		});
	}
	for scope in [Target::HomeManager, Target::NixosSystem] {
		let file = engine.config.overrides_file_for(scope);
		let overrides = OverridesFile::new(file.clone()).load().unwrap_or_default();
		for (attr, locked) in &overrides.pins {
			if wanted(attr) {
				found.push(Declaration {
					name: attr.clone(),
					place: format!(
						"pin to nixpkgs {} for {}",
						noxios_settings_engine::source::short(&locked.rev),
						scope.label()
					),
					file: Some(file.clone()),
					line: None,
					removal: format!("{program} remove {attr} --target {}", target_flag(scope)),
					op: Some(Op::Uninstall {
						name: attr.clone(),
						scope,
					}),
				});
			}
		}
	}
	found
}

fn target_flag(scope: Target) -> &'static str {
	match scope {
		Target::HomeManager => "home-manager",
		Target::NixosSystem => "nixos",
	}
}

#[derive(serde::Deserialize)]
struct Definition {
	place: String,
	file: Option<PathBuf>,
	names: Vec<String>,
}

/// Evaluates the package lists of `config` and returns which module file
/// contributes a package in `names`.
async fn module_declarations(
	config: &ConfigRef,
	names: &BTreeSet<String>,
) -> Result<Vec<Declaration>> {
	let expr = definitions_expr(config);
	let definitions: Vec<Definition> =
		serde_json::from_value(eval_impure_json(&expr).await?).context("reading definitions")?;
	Ok(definitions
		.into_iter()
		.flat_map(|definition| {
			let Definition {
				place,
				file,
				names: found,
			} = definition;
			found
				.into_iter()
				.filter(|name| names.contains(name))
				.collect::<BTreeSet<_>>()
				.into_iter()
				.map(|name| Declaration {
					name,
					place: place.clone(),
					removal: match &file {
						Some(file) => match file.to_string_lossy().split_once("/nixos/modules/") {
							Some((_, module)) => format!(
								"turn off the option of the NixOS module {module} that your configuration turns on"
							),
							None => format!("change the module at {}", file.display()),
						},
						None => "change the module that adds it; its file is not recorded".into(),
					},
					file: file.clone(),
					line: None,
					op: None,
				})
				.collect::<Vec<_>>()
		})
		.collect())
}

/// Package lists with the module file behind each definition. Home Manager as
/// a NixOS module only exposes the merged list, so those carry no file.
fn definitions_expr(config: &ConfigRef) -> String {
	let root = nix_string(&config.root.display().to_string());
	let body = match config.kind {
		ConfigKind::Nixos => {
			r#"with_files "environment.systemPackages" configuration.options.environment.systemPackages
		++ concat (map (user: plain "users.users.${user}.packages" (users.${user}.packages or [ ])) (builtins.attrNames users))
		++ concat (map (user: plain "home-manager.users.${user}.home.packages" homes.${user}.home.packages) (builtins.attrNames homes))"#
		}
		ConfigKind::Home => r#"with_files "home.packages" configuration.options.home.packages"#,
	};
	let set = match config.kind {
		ConfigKind::Nixos => "nixosConfigurations",
		ConfigKind::Home => "homeConfigurations",
	};
	format!(
		r#"let
	configuration = (builtins.getFlake {root}).{set}.{name};
	users = configuration.config.users.users or {{ }};
	homes = configuration.config.home-manager.users or {{ }};
	concat = builtins.concatLists;
	name = package: let
		read = builtins.tryEval (if builtins.isAttrs package then package.pname or (builtins.parseDrvName package.name).name else "");
	in if read.success then read.value else "";
	plain = place: packages: [ {{ inherit place; file = null; names = map name packages; }} ];
	with_files = place: option: map (definition: {{ inherit place; file = toString definition.file; names = map name definition.value; }}) option.definitionsWithLocations;
in {body}"#,
		name = attr_name(&config.name),
	)
}

/// Every path a file resolves through, one link at a time.
fn link_chain(path: &Path) -> Vec<PathBuf> {
	let mut chain = Vec::new();
	let mut current = path.to_path_buf();
	// The kernel gives up after 40 links too.
	for _ in 0..40 {
		let mut resolved = PathBuf::new();
		let mut next = None;
		let mut components = current.components();
		while let Some(component) = components.next() {
			match component {
				Component::ParentDir => {
					resolved.pop();
				}
				other => resolved.push(other),
			}
			if let Ok(target) = fs::read_link(&resolved) {
				let base = resolved.parent().unwrap_or(Path::new("/")).to_path_buf();
				next = Some(base.join(target).join(components.as_path()));
				break;
			}
		}
		match next {
			Some(next) => {
				// Joining an empty rest leaves a trailing slash.
				current = next.components().collect();
				chain.push(current.clone());
			}
			None => {
				if chain.last() != Some(&resolved) {
					chain.push(resolved);
				}
				break;
			}
		}
	}
	chain
}

/// What a wrapper from `makeWrapper` or `makeBinaryWrapper` starts. The first
/// is a shell script that ends with `exec`, and the second a small program
/// that carries the `makeCWrapper` command it was made with.
fn wrapped_program(file: &Path) -> Option<PathBuf> {
	/// Far above either kind of wrapper.
	const MAX_WRAPPER: u64 = 1024 * 1024;
	if fs::metadata(file).ok()?.len() > MAX_WRAPPER {
		return None;
	}
	let raw = fs::read(file).ok()?;
	let text = String::from_utf8_lossy(&raw);
	let words = if text.starts_with("#!") {
		text.lines()
			.rev()
			.map(str::trim)
			.find_map(|line| line.strip_prefix("exec "))?
	} else {
		text.split_once("makeCWrapper ")?.1
	};
	// `exec -a "$0" "/nix/store/...`, or the path as the first word.
	let words = words
		.trim_start()
		.strip_prefix("-a \"$0\"")
		.unwrap_or(words)
		.trim_start();
	let quote = words.chars().next().filter(|c| "'\"".contains(*c));
	let path = match quote {
		Some(quote) => words[1..].split(quote).next()?,
		None => words.split_whitespace().next()?,
	};
	path.starts_with('/').then(|| path.into())
}

pub(crate) fn is_executable(path: &Path) -> bool {
	use std::os::unix::fs::PermissionsExt as _;
	fs::metadata(path)
		.is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// `ripgrep-15.2.0` for `/nix/store/<hash>-ripgrep-15.2.0`.
#[must_use]
pub fn store_name(path: &Path) -> String {
	let name = path
		.file_name()
		.and_then(|name| name.to_str())
		.unwrap_or_default();
	name.split_once('-')
		.map_or(name, |(_, name)| name)
		.to_owned()
}

/// `ripgrep` for `/nix/store/<hash>-ripgrep-15.2.0-man`: the part before the
/// first dash that a digit follows, as Nix splits a derivation name.
#[must_use]
pub fn package_name(path: &Path) -> String {
	noxios_settings_engine::failure::pname(&store_name(path)).to_owned()
}

fn last_name(attr: &str) -> String {
	let attr = attr.rsplit('#').next().unwrap_or(attr);
	split_attr(attr).pop().unwrap_or_default()
}

fn numbers(items: &[u32]) -> String {
	let mut text: Vec<String> = items.iter().take(8).map(u32::to_string).collect();
	if items.len() > 8 {
		text.push(format!("and {} more", items.len() - 8));
	}
	text.join(", ")
}
