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
use noxios_settings_engine::declared::Named;
use noxios_settings_engine::failure::pname;
use noxios_settings_engine::manifest::Reach;
use noxios_settings_engine::nix_cli::{eval_impure_json, nix_string, split_attr};
use noxios_settings_engine::overrides::OverridesFile;
use noxios_settings_engine::preflight::{ConfigKind, ConfigRef};
use noxios_settings_engine::wiring::attr_name;
use serde::Serialize;

use crate::applications::{Change, Declared, Owner};
use crate::engine::OverridesFault;
use crate::project::{Project, unread_text};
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

/// How an executable in the directory of NixOS's security wrappers is called.
const SECURITY_WRAPPER: &str = "NixOS security wrapper";

/// What this process can see. Tests build one over fixture directories.
#[derive(Debug, Clone)]
pub struct Environment {
	pub path: Vec<PathBuf>,
	pub store: PathBuf,
	/// Setuid and capability wrappers NixOS generates.
	pub wrappers: PathBuf,
	/// The systemd unit that generates them.
	wrapper_unit: PathBuf,
	pub profiles: Vec<Profile>,
	/// Where the process runs, which can be in a project.
	pub directory: Option<PathBuf>,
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
		environment.directory = std::env::current_dir().ok();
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
			wrapper_unit: root
				.join("run/current-system/etc/systemd/system/suid-sgid-wrappers.service"),
			profiles,
			directory: None,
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
				is_executable(&file).then(|| self.path_entry(position, dir, name, file))
			})
			.collect()
	}

	fn path_entry(&self, position: usize, dir: &Path, name: &str, file: PathBuf) -> PathEntry {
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
				SECURITY_WRAPPER.into()
			} else {
				match (profile, kind) {
					(Some(profile), _) => profile.label.clone(),
					(None, Some(_)) => "current shell environment".into(),
					(None, None) => "not a Nix profile".into(),
				}
			},
			directory: dir.into(),
			wraps: if dir == self.wrappers {
				self.security_wrapped(name, &target)
			} else {
				self.wrapped(&target)
			},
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

	/// What the security wrapper `file` starts. Only root can read the wrapper,
	/// but the script that installs it names the store path it was copied
	/// from, and that copy has the program built in. Empty when any of this
	/// cannot be read or does not fit together.
	fn security_wrapped(&self, name: &str, file: &Path) -> Vec<PathBuf> {
		let program = || {
			let unit = fs::read_to_string(&self.wrapper_unit).ok()?;
			let script = unit
				.lines()
				.find_map(|line| line.strip_prefix("ExecStart="))?
				.split_whitespace()
				.next()?;
			let script = fs::read_to_string(script).ok()?;
			let destination = format!("\"$wrapperDir/{name}\"");
			let copy = Path::new(script.lines().find_map(|line| {
				let (from, to) = line.trim().strip_prefix("cp ")?.split_once(' ')?;
				(to.trim() == destination).then_some(from)
			})?);
			// The unit is that of the active system. Another size means that
			// the wrapper is not from it.
			let raw = fs::read(copy).ok()?;
			if raw.len() as u64 != fs::metadata(file).ok()?.len() {
				return None;
			}
			let mut found = raw
				.split(|byte| *byte == 0)
				.filter_map(|text| std::str::from_utf8(text).ok())
				.map(Path::new)
				.filter(|path| {
					self.store_path(path)
						.is_some_and(|package| package != *path)
				})
				.filter(|path| {
					let base = path.file_name().and_then(|name| name.to_str());
					base.is_some_and(|base| {
						store_name(copy.ancestors().nth(2).unwrap_or(copy))
							.starts_with(&format!("security-wrapper-{base}"))
					})
				})
				.map(Path::to_path_buf);
			let program = found.next()?;
			found.all(|other| other == program).then_some(program)
		};
		program().map_or_else(Vec::new, |program| {
			let further = self.wrapped(&program);
			std::iter::once(program).chain(further).collect()
		})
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

	/// Packages of every profile whose store name, executable, or name as an
	/// application matches.
	fn packages(&self, names: &BTreeSet<String>, name: &str) -> Vec<Provider> {
		self.profiles
			.iter()
			.flat_map(|profile| {
				let requested = requested_elements(&profile.path);
				let declared = match profile.kind {
					ProfileKind::Applications | ProfileKind::MachineApplications => {
						Declared::read(&profile.path)
					}
					_ => Declared::default(),
				};
				let mut found: BTreeMap<PathBuf, bool> = BTreeMap::new();
				for (package, runs) in self.profile_packages(&profile.path, name) {
					if runs
						|| names.contains(&package_name(&package))
						|| declared.is(&package, name)
					{
						*found.entry(package).or_default() |= runs;
					}
				}
				found.into_iter().map(move |(package, runs)| {
					let (applications, certain) = declared.of(&package);
					Provider {
						kind: profile.kind,
						label: profile.label.clone(),
						profile: profile.path.clone(),
						elements: if applications.is_empty() {
							requested
								.iter()
								.find(|element| element.holds(&package))
								.map(|element| element.name.clone())
								.into_iter()
								.collect()
						} else {
							applications
						},
						certain,
						managed_by: requested.first().map(|element| element.tool),
						generations: older_generations(&profile.path, &package),
						provides_executable: runs,
						package,
					}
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
	/// What brought it, when the profile records that: its element, or every
	/// application that is this package.
	pub elements: Vec<String>,
	/// `false` when only one of `elements` brought it and the profile does
	/// not record which.
	pub certain: bool,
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
			.filter_map(|entry| match &entry.package {
				Some(package) => Some(package.clone()),
				// A security wrapper is in no package, but its program is.
				None => environment.store_path(entry.wraps.last()?),
			})
			.map(|package| package_name(&package)),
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
	let read = read_configuration(engine);
	add_named(engine, &names, &read.named, &mut declarations);
	let nothing = path.is_empty() && providers.is_empty() && declarations.is_empty();
	let project = project_declarations(environment, &names, nothing || evaluate.is_some()).await;
	declarations.extend(project.found);
	let problems = engine.overrides_problems();
	let mut incomplete = project.incomplete
		|| problems.iter().any(|problem| {
			matches!(
				problem.fault,
				OverridesFault::Unreadable | OverridesFault::Edited
			)
		});
	let mut unknowns: Vec<String> = problems
		.into_iter()
		.map(|problem| {
			let mut text = problem.text;
			if let Some(first) = text.get_mut(..1) {
				first.make_ascii_uppercase();
			}
			text
		})
		.chain(project.unknown)
		.collect();
	unknowns.extend([
		"Shell aliases, functions, and the shell's cached command locations; `type -a` in that shell shows them.".to_owned(),
		"PATH in other sessions. This is the PATH of the process that ran the check.".to_owned(),
	]);
	let mut unread = read.unread;
	let mut modules = read.modules;
	let mut failed = false;
	let command = format!("`noxi settings why {name} --evaluate`");
	match evaluate {
		Some(config) => match module_declarations(config, &names).await {
			Ok(found) => {
				// What these lists have in the end is known now, but not
				// those of another host or of the other target.
				let evaluated = read_evaluated(engine, config);
				unread.retain(|unread| {
					!evaluated.unread.contains(unread)
						|| !is_evaluated(config, unread.place.as_deref())
				});
				modules.retain(|module| !evaluated.modules.contains(module));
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
			Err(error) => {
				incomplete = true;
				failed = true;
				unknowns.push(format!(
					"Packages that modules add: evaluating the configuration failed: {}",
					format!("{error:#}").lines().next().unwrap_or_default()
				));
			}
		},
		None => unknowns.push(format!(
			"Packages that modules add, such as through `programs.<name>.enable`. {command} evaluates the configuration and finds those in NixOS and Home Manager package lists."
		)),
	}
	modules.retain(|module| module.mentions(&names));
	if !declarations.is_empty() {
		// That another place names it as well is only worth saying if it does.
		unread.retain(|unread| unread.mentions(&names));
	}
	if !unread.is_empty() || !modules.is_empty() {
		incomplete = true;
		let mut lines = noxios_settings_engine::declared::describe(&unread, &names);
		lines.extend(
			modules
				.iter()
				.map(noxios_settings_engine::declared::Unread::at),
		);
		match evaluate {
			None => lines.push(format!(
				"{command} evaluates the configuration, which also finds packages in these places."
			)),
			Some(config) if !failed => lines.push(format!(
				"Only {} was evaluated, and these places are not known to belong to it. `--target` evaluates the other target.",
				config.attr()
			)),
			Some(_) => {}
		}
		unknowns.splice(0..0, lines.into_iter().map(|line| known(engine, &line)));
	}
	if path.is_empty() && providers.is_empty() && declarations.is_empty() {
		unknowns.push(format!(
			"Packages with another name than the command that they have. `noxi settings provides {name}` names those that have {name}."
		));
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
				"{} was not found in any profile or on PATH, and your configuration does not name it",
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
					let wraps = if wraps.is_empty() && entry.label == SECURITY_WRAPPER {
						", a wrapper, and what it starts could not be determined".to_owned()
					} else {
						wraps
					};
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
					let application = match provider.kind {
						ProfileKind::Applications | ProfileKind::MachineApplications
							if provider.certain && !provider.elements.is_empty() =>
						{
							format!(" ({})", provider.elements.join(", "))
						}
						_ => String::new(),
					};
					// Packages that share a name differ in what they provide.
					let provides = if provider.provides_executable && self.providers.len() > 1 {
						format!(", which has the command {}", self.name)
					} else {
						String::new()
					};
					let mut lines = vec![format!(
						"{}: {}{application} in {}{provides}",
						provider.label,
						store_name(&provider.package),
						provider.profile.display()
					)];
					lines.push(format!(
						"  to remove: {}",
						provider.removal(!self.declarations.is_empty())
					));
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
			if provider.kind != ProfileKind::Applications {
				continue;
			}
			for attr in &provider.elements {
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
	/// How a package leaves this kind of profile. `declared` says whether the
	/// answer names what in the configuration asks for it.
	#[must_use]
	pub fn removal(&self, declared: bool) -> String {
		match self.kind {
			ProfileKind::System | ProfileKind::NixosUser | ProfileKind::HomeManager
				if !declared =>
			{
				"take it out of your configuration and rebuild; what asks for it there was not found, and \"Not checked\" says where it can be".into()
			}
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
				match self.elements.as_slice() {
					[] => format!(
						"it came with another application there; `{command} list` lists them"
					),
					elements if self.certain => {
						format!("{command} remove {}", elements.join(" "))
					}
					elements => format!(
						"{command} remove {}: this generation does not record which of them this is, and `{command} update` makes one that does",
						elements.join(" or ")
					),
				}
			}
			ProfileKind::User | ProfileKind::Default => {
				let profile = self.profile.display();
				match (self.managed_by, self.elements.first()) {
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

/// What the project around the current directory says about a package.
#[derive(Default)]
struct InProject {
	found: Vec<Declaration>,
	unknown: Option<String>,
	/// The package may be there all the same.
	incomplete: bool,
}

/// Looks for `names` in the project around the current directory: in its list,
/// and when that cannot settle it, or with `evaluate`, in its environment,
/// which also has what other modules add.
async fn project_declarations(
	environment: &Environment,
	names: &BTreeSet<String>,
	evaluate: bool,
) -> InProject {
	let unknown = |text: String| InProject {
		unknown: Some(text),
		incomplete: true,
		..InProject::default()
	};
	let Some(dir) = environment.directory.as_deref() else {
		return InProject::default();
	};
	let project = match Project::discover(dir) {
		Ok(Some(project)) => project,
		Ok(None) => return InProject::default(),
		Err(error) => return unknown(format!("The project around this directory: {error:#}")),
	};
	let file = project.file.display();
	let list = project.listed();
	if let Ok((listed, _)) = &list {
		let found: Vec<Declaration> = listed
			.iter()
			.filter(|item| names.contains(&last_name(&item.attr)) || names.contains(&item.attr))
			.map(|item| Declaration {
				name: item.attr.clone(),
				place: "packages of the project, for `noxi develop`".into(),
				file: Some(project.file.clone()),
				line: Some(item.line),
				removal: format!("{} remove {}", project.command(), item.attr),
				op: None,
			})
			.collect();
		if !found.is_empty() {
			return InProject {
				found,
				..InProject::default()
			};
		}
	}
	let unread = match list {
		Ok((_, unread)) if unread.is_empty() => None,
		Ok((_, unread)) => Some(format!("{file} has {}", unread_text(&unread))),
		Err(error) => Some(format!("The packages in {file}: {error:#}")),
	};
	if unread.is_none() && !evaluate {
		return InProject {
			unknown: Some(format!(
				"Packages that other modules of the project add. `{} list` shows the whole environment.",
				project.command()
			)),
			..InProject::default()
		};
	}
	let asked = {
		let project = project.clone();
		tokio::task::spawn_blocking(move || project.environment()).await
	};
	let packages = match asked.context("evaluating the project").flatten() {
		Ok(environment) => environment.packages,
		Err(error) => {
			return unknown(match unread {
				Some(unread) => format!("{unread}. Evaluating the project failed: {error:#}"),
				None => format!(
					"Packages that modules add to the project of {file}: evaluating it failed: {error:#}"
				),
			});
		}
	};
	let found: Vec<Declaration> = packages
		.iter()
		.filter(|package| names.contains(pname(package)))
		.map(|package| Declaration {
			name: package.clone(),
			place: "environment of the project, for `noxi develop`".into(),
			file: Some(project.file.clone()),
			line: None,
			removal: format!(
				"take it out of {file} or of the module that adds it; Settings edits only plain entries in the list there"
			),
			op: None,
		})
		.collect();
	if !found.is_empty() {
		return InProject {
			found,
			..InProject::default()
		};
	}
	// An attribute and the name of its package can differ.
	unread.map_or_else(InProject::default, |unread| {
		unknown(format!(
			"{unread}. No package in the environment of the project has the name you asked for; it has {}",
			if packages.is_empty() {
				"none".to_owned()
			} else {
				packages.join(", ")
			}
		))
	})
}

/// Reads what the user's own files name.
fn read_configuration(engine: &Engine) -> noxios_settings_engine::declared::Declared {
	let config = &engine.config;
	let mut roots = vec![
		config.main_file_for(Target::HomeManager),
		config.main_file_for(Target::NixosSystem),
		config.flake_file(),
	];
	roots.dedup();
	noxios_settings_engine::declared::read(&roots)
}

/// `text` with the configuration's directory as the user named it, also when
/// that is a link.
fn known(engine: &Engine, text: &str) -> String {
	let root = engine.config.config_root();
	match fs::canonicalize(&root) {
		Ok(real) if real != root => text.replace(
			real.to_string_lossy().as_ref(),
			root.to_string_lossy().as_ref(),
		),
		_ => text.to_owned(),
	}
}

/// Adds the packages in `named` that `declarations` does not have yet.
fn add_named(
	engine: &Engine,
	names: &BTreeSet<String>,
	named: &[Named],
	declarations: &mut Vec<Declaration>,
) {
	for item in named {
		if !names.contains(&last_name(&item.attr)) && !names.contains(&item.attr) {
			continue;
		}
		let known_already = declarations.iter().any(|declared| {
			let file = declared.file.as_deref();
			file.and_then(|file| fs::canonicalize(file).ok()).as_ref() == Some(&item.file)
				&& declared.line.is_none_or(|line| line == item.line)
		});
		if known_already {
			continue;
		}
		let file = PathBuf::from(known(engine, &item.file.to_string_lossy()));
		declarations.push(Declaration {
			name: item.attr.clone(),
			place: item.place.clone(),
			removal: format!("delete it at {}:{} and rebuild", file.display(), item.line),
			file: Some(file),
			line: Some(item.line),
			op: None,
		});
	}
}

/// Of [`read_configuration`], what is known to be in `config`.
fn read_evaluated(
	engine: &Engine,
	config: &ConfigRef,
) -> noxios_settings_engine::declared::Declared {
	let (set, target) = match config.kind {
		ConfigKind::Home => ("homeConfigurations", Target::HomeManager),
		ConfigKind::Nixos => ("nixosConfigurations", Target::NixosSystem),
	};
	noxios_settings_engine::declared::read_output(
		&engine.config.flake_file(),
		set,
		&config.name,
		&engine.config.main_file_for(target),
	)
}

/// Whether evaluating `config` shows what the option `place` in it has.
fn is_evaluated(config: &ConfigRef, place: Option<&str>) -> bool {
	let is =
		|end: &str| place.is_some_and(|place| place == end || place.ends_with(&format!(".{end}")));
	// `null` is a file that was not read, or a path that is computed.
	let any = place.is_none() || is("imports") || is("modules");
	match config.kind {
		ConfigKind::Home => any || is("home.packages"),
		ConfigKind::Nixos => {
			any || is("systemPackages")
				|| place
					.is_some_and(|place| place.contains("users.") && place.ends_with(".packages"))
				|| is("home.packages")
		}
	}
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
		if *engine.overrides_used(scope) == Reach::No {
			continue;
		}
		let file = engine.config.overrides_file_for(scope);
		let (overrides, edit) = OverridesFile::new(file.clone())
			.inspect()
			.unwrap_or_default();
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
					removal: if edit.is_some() {
						format!(
							"delete it in {}, which was edited by hand, and rebuild",
							file.display()
						)
					} else {
						format!("{program} remove {attr} --target {}", target_flag(scope))
					},
					op: edit.is_none().then(|| Op::Uninstall {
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
/// is a shell script whose last line, and no other, is an `exec` that passes
/// on the arguments. The second is a small program that carries the
/// `makeCWrapper` command it was made with.
fn wrapped_program(file: &Path) -> Option<PathBuf> {
	/// Far above either kind of wrapper.
	const MAX_WRAPPER: u64 = 1024 * 1024;
	if fs::metadata(file).ok()?.len() > MAX_WRAPPER {
		return None;
	}
	let raw = fs::read(file).ok()?;
	let text = String::from_utf8_lossy(&raw);
	let words = if let Some(interpreter) = text.strip_prefix("#!") {
		let mut words = interpreter.lines().next()?.split_whitespace();
		let mut shell = Path::new(words.next()?).file_name()?;
		if shell == "env" {
			shell = Path::new(words.next()?).as_os_str();
		}
		["sh", "bash", "dash", "ash", "ksh", "zsh"]
			.iter()
			.any(|known| shell == *known)
			.then_some(())?;
		let code = |line: &&str| !line.trim().is_empty() && !line.trim_start().starts_with('#');
		let last = text.lines().rev().find(code)?;
		let runs = |line: &str| {
			line.split(|c: char| c.is_whitespace() || ";&|(){}".contains(c))
				.any(|word| word == "exec")
		};
		// With a second `exec`, it depends on something which one runs.
		if text.lines().filter(code).filter(|line| runs(line)).count() != 1 {
			return None;
		}
		last.contains("\"$@\"").then_some(())?;
		last.strip_prefix("exec ")?
	} else if raw.starts_with(b"\x7fELF") {
		text.split_once("makeCWrapper ")?.1
	} else {
		return None;
	};
	// `exec -a "$0" "/nix/store/...`, or the path as the first word.
	let (first, rest) = shell_word(words)?;
	let path = if first == "-a" {
		shell_word(shell_word(rest)?.1)?.0
	} else {
		first
	};
	path.starts_with('/').then(|| path.into())
}

/// The first word of a command, without its quotes, and what follows it.
fn shell_word(text: &str) -> Option<(&str, &str)> {
	let text = text.trim_start();
	match text.chars().next()? {
		quote @ ('"' | '\'') => text[1..].split_once(quote),
		_ => Some(text.split_once(char::is_whitespace).unwrap_or((text, ""))),
	}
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
