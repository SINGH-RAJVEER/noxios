//! Applies [`Op`]s to the user's configuration.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;
use noxios_settings_config::{Config, Target};
use noxios_settings_engine::{
	Manifest, PackageMode, SettingsManifest,
	manifest::{FlakeOutput, ImportStatus, ManagedFile, Reach, ensure_imported},
	scan::{ExternalPackage, ScanTarget, remove_from_source, scan},
};

use crate::flakes::{InstalledFlake, scan_flakes};
use crate::op::Op;
use crate::report::Reporter;

/// A package tracked by noxios-settings's manifest, tagged with the scope it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedPackage {
	pub name: String,
	pub scope: Target,
}

/// The scan scope matching a rebuild target.
#[must_use]
pub fn scan_target(scope: Target) -> ScanTarget {
	match scope {
		Target::HomeManager => ScanTarget::HomeManager,
		Target::NixosSystem => ScanTarget::Nixos,
	}
}

/// Whether a scanned package belongs to `target`'s scope.
#[must_use]
pub fn scope_matches(scan_scope: ScanTarget, target: Target) -> bool {
	matches!(
		(scan_scope, target),
		(ScanTarget::HomeManager, Target::HomeManager) | (ScanTarget::Nixos, Target::NixosSystem)
	)
}

/// Holds the user's settings plus both manifests, and owns every mutation of
/// the files noxios-settings generates.
///
/// `external_packages` is maintained as "declared in a main config file and
/// *not* already tracked in the matching manifest" — [`Engine::apply`] keeps
/// that invariant as packages migrate in.
pub struct Engine {
	pub config: Config,
	identity: noxios_settings_config::ConfigurationIdentity,
	/// Packages tracked in `noxios-settings-home-packages.nix`.
	pub home_manifest: Manifest,
	/// Packages tracked in `noxios-settings-system-packages.nix`.
	pub nixos_manifest: Manifest,
	/// Packages declared directly in the user's own config files.
	pub external_packages: Vec<ExternalPackage>,
	/// Flake outputs in the configuration, whether noxios-settings wired them in or
	/// the user did.
	pub flakes: Vec<InstalledFlake>,
	/// Options set in `noxios-settings-home-settings.nix`.
	pub home_settings: SettingsManifest,
	/// Options set in `noxios-settings-system-settings.nix`.
	pub nixos_settings: SettingsManifest,
	/// What the files held when all of that was loaded. A write that follows
	/// from it does not replace anything else.
	seen: noxios_settings_config::files::Texts,
	/// Whether the overrides modules of Home Manager and of NixOS are loaded.
	used: [Reach; 2],
}

/// What is wrong with the pins of a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverridesFault {
	/// They cannot be read, and are missing from [`Engine::managed_packages`].
	Unreadable,
	/// The module was edited by hand, and its pins could be read all the same.
	Edited,
	/// Nothing imports the module, so its pins have no effect.
	Unused,
	/// Whether something imports the module cannot be told.
	Unsure,
}

/// Why the pins of a target are not certain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverridesProblem {
	pub scope: Target,
	pub fault: OverridesFault,
	pub text: String,
}

impl OverridesProblem {
	/// One line for a list of packages.
	#[must_use]
	pub fn short(&self) -> String {
		let scope = self.scope.label();
		let (what, more) = match self.fault {
			OverridesFault::Unreadable => (
				format!("The packages pinned for {scope} are not known"),
				"says why",
			),
			OverridesFault::Edited => (
				format!("The module with the pins for {scope} was edited by hand"),
				"shows where",
			),
			OverridesFault::Unused => (
				format!("The pins for {scope} have no effect, because nothing imports them"),
				"shows them",
			),
			OverridesFault::Unsure => (
				format!("The pins for {scope} may have no effect"),
				"says why",
			),
		};
		format!("{what}; `noxi settings doctor` {more}.")
	}
}

impl Engine {
	/// Resolve placement and target identity without writing or loading manifests.
	pub fn resolve_config(mut config: Config) -> Result<Config> {
		config.native_modules_dir = None;
		config.legacy_system_module = false;
		config.legacy_home_module = false;
		if let Some(layout) = crate::configurations::selected_layout(&config)? {
			if layout.standalone {
				config.home_configuration = Some(layout.host.clone());
				config.nixos_host = None;
				config.target = Target::HomeManager;
			} else {
				config.nixos_host = Some(layout.host.clone());
			}
			config.home_user.clone_from(&layout.home_user);
			config.native_modules_dir = Some(layout.tree.clone());
			config.legacy_system_module = layout.owns_root_file(
				&config
					.config_root()
					.join("noxios-settings-system-packages.nix"),
			)?;
			config.legacy_home_module = layout.owns_root_file(
				&config
					.config_root()
					.join("noxios-settings-home-packages.nix"),
			)?;
		}
		Ok(config)
	}

	/// Reads both targets' packages and settings from disk again, so an
	/// operation starts from the files as the user left them rather than
	/// from what was loaded earlier.
	pub fn reload(&mut self) -> Result<()> {
		// Before anything is loaded, so that an edit in between is noticed.
		self.seen = crate::vcs::operation_files(&self.config);
		self.home_manifest = load_manifest(&self.config, Target::HomeManager)?;
		self.nixos_manifest = load_manifest(&self.config, Target::NixosSystem)?;
		self.home_settings =
			crate::configurations::settings_file(&self.config, Target::HomeManager)?.load()?;
		self.nixos_settings =
			crate::configurations::settings_file(&self.config, Target::NixosSystem)?.load()?;
		self.refresh_externals();
		self.look_for_overrides();
		Ok(())
	}

	pub fn ensure_identity(&self) -> Result<()> {
		anyhow::ensure!(
			self.identity == self.config.identity(),
			"configuration selection changed; reload the engine before applying work"
		);
		crate::configurations::ensure_detection_mode(&self.config)?;
		Ok(())
	}

	/// The existing source selected for package operations.
	#[must_use]
	pub fn integration_file_for(&self, scope: Target) -> std::path::PathBuf {
		Self::package_source_for(&self.config, scope)
	}

	/// Report the selected package source without opening an engine.
	#[must_use]
	pub fn package_source_for(config: &Config, scope: Target) -> std::path::PathBuf {
		crate::configurations::package_file(config, scope)
			.map(|file| file.path().to_path_buf())
			.unwrap_or_else(|_| config.main_file_for(scope))
	}

	/// Resolve the scope's settings source with its module binding.
	pub fn settings_source_for(
		&self,
		scope: Target,
	) -> Result<noxios_settings_engine::SettingsFile> {
		crate::configurations::settings_file(&self.config, scope)
	}

	/// Loads settings from disk, then both manifests, then scans for
	/// externally-declared packages.
	pub fn load() -> Result<Self> {
		Self::with_config(Config::load_or_default()?)
	}

	/// Same as [`Engine::load`] but with settings supplied by the caller —
	/// used when a front-end overrides the target or channel per invocation.
	pub fn with_config(config: Config) -> Result<Self> {
		let config = Self::resolve_config(config)?;
		if crate::configurations::selected_layout(&config)?.is_some() {
			anyhow::ensure!(
				[Target::HomeManager, Target::NixosSystem]
					.into_iter()
					.all(|scope| !config.legacy_flake_manifest_for(scope).exists()),
				"legacy flake-file migration must be completed before dendritic integration"
			);
		}
		if !config.config_migration && crate::configurations::selected_layout(&config)?.is_none() {
			crate::config_migration::upgrade_on_startup(&config)?;
		}
		let seen = crate::vcs::operation_files(&config);
		let home_manifest = load_manifest(&config, Target::HomeManager)?;
		let nixos_manifest = load_manifest(&config, Target::NixosSystem)?;
		let external_packages = scan_externals(&config, &home_manifest, &nixos_manifest);
		let flakes = scan_flakes(&config);
		let home_settings =
			crate::configurations::settings_file(&config, Target::HomeManager)?.load()?;
		let nixos_settings =
			crate::configurations::settings_file(&config, Target::NixosSystem)?.load()?;
		let mut engine = Self {
			identity: config.identity(),
			config,
			home_manifest,
			nixos_manifest,
			external_packages,
			flakes,
			home_settings,
			nixos_settings,
			seen,
			used: [Reach::Yes, Reach::Yes],
		};
		engine.look_for_overrides();
		Ok(engine)
	}

	/// Builds an engine from parts, without touching the filesystem.
	#[must_use]
	pub fn from_parts(
		config: Config,
		home_manifest: Manifest,
		nixos_manifest: Manifest,
		external_packages: Vec<ExternalPackage>,
	) -> Self {
		Self {
			identity: config.identity(),
			config,
			home_manifest,
			nixos_manifest,
			external_packages,
			flakes: Vec::new(),
			home_settings: SettingsManifest::default(),
			nixos_settings: SettingsManifest::default(),
			seen: noxios_settings_config::files::Texts::default(),
			used: [Reach::Yes, Reach::Yes],
		}
	}

	#[must_use]
	pub fn manifest_for(&self, scope: Target) -> &Manifest {
		match scope {
			Target::HomeManager => &self.home_manifest,
			Target::NixosSystem => &self.nixos_manifest,
		}
	}

	pub fn manifest_for_mut(&mut self, scope: Target) -> &mut Manifest {
		match scope {
			Target::HomeManager => &mut self.home_manifest,
			Target::NixosSystem => &mut self.nixos_manifest,
		}
	}

	/// Every managed package from both scopes, home-manager entries first.
	#[must_use]
	pub fn managed_packages(&self) -> Vec<ManagedPackage> {
		let mut out = Vec::new();
		for scope in [Target::HomeManager, Target::NixosSystem] {
			let packages = &self.manifest_for(scope).packages;
			out.extend(packages.iter().map(|name| ManagedPackage {
				name: name.clone(),
				scope,
			}));
			if let Ok(overrides) = self.overrides(scope) {
				out.extend(
					overrides
						.pins
						.into_keys()
						.filter(|name| !packages.contains(name))
						.map(|name| ManagedPackage { name, scope }),
				);
			}
		}
		out
	}

	/// Whether the configuration loads the overrides module of `scope`. Every
	/// reader of pins has to ask, because one that is not loaded has no effect.
	#[must_use]
	pub const fn overrides_used(&self, scope: Target) -> &Reach {
		let [home, system] = &self.used;
		match scope {
			Target::HomeManager => home,
			Target::NixosSystem => system,
		}
	}

	/// The pins and priorities that `scope` has, which are none when nothing
	/// loads the module they are in.
	pub fn overrides(&self, scope: Target) -> Result<noxios_settings_engine::overrides::Overrides> {
		if *self.overrides_used(scope) == Reach::No {
			return Ok(Default::default());
		}
		self.recorded_overrides(scope)
	}

	/// The pins and priorities in the module of `scope`, loaded or not.
	pub fn recorded_overrides(
		&self,
		scope: Target,
	) -> Result<noxios_settings_engine::overrides::Overrides> {
		noxios_settings_engine::overrides::OverridesFile::new(self.config.overrides_file_for(scope))
			.load()
	}

	/// Finds out what [`Self::overrides_used`] returns.
	fn look_for_overrides(&mut self) {
		self.used = [Target::HomeManager, Target::NixosSystem].map(|scope| {
			let module = self.config.overrides_file_for(scope);
			if !module.exists() {
				return Reach::Yes;
			}
			match crate::configurations::selected_layout(&self.config) {
				Ok(Some(layout)) => match layout.is_loaded(&module) {
					Ok(true) => Reach::Yes,
					Ok(false) => Reach::No,
					Err(error) => Reach::Unknown(format!("{error:#}")),
				},
				Err(error) => Reach::Unknown(format!("{error:#}")),
				Ok(None) => {
					let main = self.config.main_file_for(scope);
					if noxios_settings_engine::manifest::imports(&main, &module) {
						return Reach::Yes;
					}
					noxios_settings_engine::manifest::reaches(
						&[
							main,
							self.config.main_file_for(scope.other()),
							self.config.flake_file(),
						],
						&self.config.config_root(),
						&module,
					)
				}
			}
		});
	}

	/// Overrides modules that Settings can no longer write, because they
	/// cannot be read or were edited by hand, or that have no effect.
	#[must_use]
	pub fn overrides_problems(&self) -> Vec<OverridesProblem> {
		[Target::HomeManager, Target::NixosSystem]
			.into_iter()
			.flat_map(|scope| {
				let file = noxios_settings_engine::overrides::OverridesFile::new(
					self.config.overrides_file_for(scope),
				);
				let inspected = file.inspect();
				let used = match &inspected {
					Ok((overrides, _)) if !overrides.is_empty() => {
						self.unused_overrides(scope, file.path(), overrides)
					}
					_ => None,
				};
				let damaged = match inspected {
					Ok((_, None)) => None,
					Ok((_, Some(edit))) => Some((
						OverridesFault::Edited,
						format!(
							"packages pinned for {} are listed as {} has them, which was edited by hand. Settings changes nothing in it until that is undone. {edit}",
							scope.label(),
							file.path().display()
						),
					)),
					Err(error) => Some((
						OverridesFault::Unreadable,
						format!(
							"packages pinned for {} are not known: {error:#}",
							scope.label()
						),
					)),
				};
				used.into_iter()
					.chain(damaged)
					.map(move |(fault, text)| OverridesProblem { scope, fault, text })
			})
			.collect()
	}

	/// What to know about `overrides`, which `file` has, when nothing may load
	/// that.
	fn unused_overrides(
		&self,
		scope: Target,
		file: &Path,
		overrides: &noxios_settings_engine::overrides::Overrides,
	) -> Option<(OverridesFault, String)> {
		let main = self.config.main_file_for(scope);
		let names: Vec<&str> = overrides
			.pins
			.keys()
			.chain(&overrides.priorities)
			.map(String::as_str)
			.collect();
		let names = names.join(", ");
		let label = scope.label();
		match self.overrides_used(scope) {
			Reach::Yes => None,
			Reach::No => Some((
				OverridesFault::Unused,
				format!(
					"nothing imports {}, so what it has for {label} has no effect: {names}. Import it in {} to use it again, or take a package out of it with `noxi settings remove NAME --target {}`",
					file.display(),
					main.display(),
					match scope {
						Target::HomeManager => "home-manager",
						Target::NixosSystem => "nixos",
					}
				),
			)),
			Reach::Unknown(why) => Some((
				OverridesFault::Unsure,
				format!(
					"{} does not import {}, and whether something else does cannot be told: {why}. Without an import, what it has for {label} has no effect: {names}",
					main.display(),
					file.display()
				),
			)),
		}
	}

	/// True if Settings adds `name` to `scope`, from its list or by a pin that
	/// has an effect.
	#[must_use]
	pub fn is_tracked(&self, name: &str, scope: Target) -> bool {
		self.manifest_for(scope).packages.contains(name)
			|| self
				.overrides(scope)
				.is_ok_and(|overrides| overrides.pins.contains_key(name))
	}

	/// Like [`Self::is_tracked`], also for a pin or a priority that has no
	/// effect, but can be removed.
	#[must_use]
	pub fn is_recorded(&self, name: &str, scope: Target) -> bool {
		self.manifest_for(scope).packages.contains(name)
			|| self.recorded_overrides(scope).is_ok_and(|overrides| {
				overrides.pins.contains_key(name) || overrides.priorities.contains(name)
			})
	}

	/// Whether `scope` has a main config file, which a package migrated
	/// across into it needs to be imported from.
	#[must_use]
	pub fn has_main_file(&self, scope: Target) -> bool {
		if let Ok(Some(layout)) = crate::configurations::selected_layout(&self.config) {
			return if layout.standalone {
				scope == Target::HomeManager
			} else {
				scope == Target::NixosSystem || layout.home_user.is_some()
			};
		}
		self.config.main_file_for(scope).exists()
	}

	/// Reports whether `scope`'s managed file is imported, without writing
	/// anything — [`Engine::apply`] is what repairs a missing import.
	#[must_use]
	pub fn import_state(&self, scope: Target) -> ImportState {
		match crate::configurations::selected_layout(&self.config) {
			Ok(Some(layout)) => {
				let legacy = self.config.managed_file_for(scope);
				return if (legacy.exists() && layout.is_loaded(&legacy).unwrap_or(false))
					|| layout
						.editable_module(scope == Target::HomeManager)
						.ok()
						.flatten()
						.is_some()
				{
					ImportState::Imported
				} else {
					ImportState::NotImported
				};
			}
			Err(_) => return ImportState::NotImported,
			Ok(None) => {}
		}
		let main_file = self.config.main_file_for(scope);
		let managed_file = self.config.managed_file_for(scope);
		if managed_file == main_file {
			return if main_file.exists() {
				ImportState::Imported
			} else {
				ImportState::MainFileMissing
			};
		}
		let Some(name) = managed_file.file_name().and_then(|n| n.to_str()) else {
			return ImportState::NotImported;
		};
		let Ok(source) = std::fs::read_to_string(&main_file) else {
			return ImportState::MainFileMissing;
		};
		if source.contains(name)
			&& noxios_settings_engine::manifest::imports(&main_file, &managed_file)
		{
			ImportState::Imported
		} else {
			ImportState::NotImported
		}
	}

	/// Re-reads both main config files and refreshes `external_packages`
	/// and `flakes`.
	pub fn refresh_externals(&mut self) {
		self.external_packages =
			scan_externals(&self.config, &self.home_manifest, &self.nixos_manifest);
		self.flakes = scan_flakes(&self.config);
	}

	/// Runs `change`, which writes what follows from the loaded files. One that
	/// somebody edited since is not replaced.
	fn expecting<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
		let mut seen = std::mem::take(&mut self.seen);
		let result = noxios_settings_config::files::expecting(&mut seen, || change(self));
		// Unless everything was loaded again.
		if self.seen.is_empty() {
			self.seen = seen;
		}
		self.look_for_overrides();
		result
	}

	/// Writes `scope`'s manifest to its managed file in the right format.
	pub fn write_manifest(&mut self, scope: Target) -> Result<ManagedFile> {
		self.expecting(|engine| engine.save_manifest(scope))
	}

	/// The file with the package list of `scope`, if it may be changed.
	fn writable_package_file(&self, scope: Target) -> Result<ManagedFile> {
		self.ensure_identity()?;
		anyhow::ensure!(
			self.config.home_configuration.is_none() || scope == Target::HomeManager,
			"standalone Home Manager has no NixOS scope"
		);
		if self.require_editable_dendritic(scope)?.is_none() {
			crate::config_migration::ensure_adopted(&self.config, scope)?;
		}
		crate::configurations::package_file(&self.config, scope)
	}

	fn save_manifest(&self, scope: Target) -> Result<ManagedFile> {
		let managed = self.writable_package_file(scope)?;
		match scope {
			Target::HomeManager => managed.write_home_manager(self.manifest_for(scope))?,
			Target::NixosSystem => managed.write_nixos(self.manifest_for(scope))?,
		}
		if crate::configurations::selected_layout(&self.config)?.is_some() {
			git_track(managed.path(), &mut crate::SilentReporter);
			git_track(&self.config.flake_file(), &mut crate::SilentReporter);
		}
		Ok(managed)
	}

	/// Rewrites `scope`'s combined package module in `mode`. This is
	/// the only place a target changes mode: ordinary package changes keep
	/// whatever mode the files already have.
	fn set_package_mode(
		&mut self,
		scope: Target,
		mode: PackageMode,
		home_inside_nixos: bool,
		reporter: &mut dyn Reporter,
	) -> Result<()> {
		let main = self.integration_file_for(scope);
		anyhow::ensure!(
			self.has_main_file(scope),
			"{} is missing; create the main {} configuration first",
			main.display(),
			scope.label()
		);
		let integrate = scope == Target::HomeManager
			&& mode == PackageMode::Profile
			&& home_inside_nixos
			&& self.config.home_configuration.is_none();
		let nixos_main = self.integration_file_for(Target::NixosSystem);
		anyhow::ensure!(
			!integrate || self.has_main_file(Target::NixosSystem),
			"Home Manager runs inside NixOS, but {} is missing; set `nixos_main_file` so the profile can join PATH",
			nixos_main.display()
		);

		let mut desired = self.manifest_for(scope).clone();
		desired.mode = mode;
		let home = scope == Target::HomeManager;
		if let Some(layout) = crate::configurations::selected_layout(&self.config)? {
			let module = self
				.require_editable_dendritic(scope)?
				.expect("selected layout");
			let system = if home && !layout.standalone {
				Some(
					self.require_editable_dendritic(Target::NixosSystem)?
						.expect("selected layout"),
				)
			} else {
				None
			};
			module.write_profile_mode(
				home,
				&desired,
				system.as_ref().map(|location| (location, integrate)),
				&self.config.nix_format,
			)?;
		} else {
			noxios_settings_engine::inline::write_profile_mode(
				&main,
				home,
				&desired,
				home.then_some((nixos_main.as_path(), integrate)),
				&self.config.nix_format,
			)?;
		}
		*self.manifest_for_mut(scope) = desired;
		git_track(&main, reporter);
		if integrate {
			git_track(&nixos_main, reporter);
		}

		reporter.info(format!(
			"Wrote {} for {}.",
			match mode {
				PackageMode::Configuration => "configuration-managed packages",
				PackageMode::Profile => "the independent package profile",
			},
			scope.label()
		));
		Ok(())
	}

	fn require_editable_dendritic(
		&self,
		scope: Target,
	) -> Result<Option<noxios_settings_engine::dendritic::EditableModule>> {
		let Some(layout) = crate::configurations::selected_layout(&self.config)? else {
			return Ok(None);
		};
		for legacy in [
			self.config.legacy_managed_file_for(scope),
			self.config.legacy_settings_file_for(scope),
			self.config.legacy_flake_manifest_for(scope),
		] {
			anyhow::ensure!(
				!legacy.try_exists()?,
				"adopt {} into the existing dendritic module before editing",
				legacy.display()
			);
		}
		let module = layout.editable_module(scope == Target::HomeManager)?;
		anyhow::ensure!(
			module.is_some(),
			"no unique writable classed module for {}; split the shared or computed declaration before editing",
			scope.label()
		);
		Ok(module)
	}

	/// The files a change to `scope` in a dendritic layout may write, copied so
	/// that all of them can be put back. Conventional entry files and the other
	/// target are read-only during this operation, including paths outside the
	/// root.
	fn dendritic_backups(
		&self,
		layout: &noxios_settings_engine::dendritic::Layout,
		scope: Target,
		source_edits: &[noxios_settings_engine::dendritic::SourceEdit],
		known: &std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
	) -> Result<Vec<noxios_settings_config::files::Backup>> {
		let mut writable = vec![
			self.config.flake_file(),
			self.config.config_root().join("flake.lock"),
			self.config.managed_file_for(scope),
			self.config.settings_file_for(scope),
			self.config.home_integration_file(),
		];
		writable.extend(source_edits.iter().map(|edit| edit.path.clone()));
		for scope in [scope, scope.other()] {
			if let Ok(Some(module)) = layout.editable_module(scope == Target::HomeManager) {
				writable.push(module.path().to_path_buf());
			}
		}
		if let Ok(Some((source, _))) =
			noxios_settings_engine::dendritic::Layout::generated_input_source(
				&self.config.config_root(),
			) {
			writable.push(source);
		}
		writable.sort();
		writable.dedup();
		writable
			.into_iter()
			.filter(|path| known.contains_key(path))
			.map(|path| noxios_settings_config::files::Backup::take_if_writable(&path))
			.collect()
	}

	/// Applies one op: updates the in-memory manifest, writes every file the
	/// op touches, makes sure the managed file is imported, and keeps git
	/// aware of what was generated.
	///
	/// This does *not* rebuild. Writing first is deliberate — if the rebuild
	/// is interrupted the on-disk state already reflects the intent, so
	/// recovery is just re-running the rebuild.
	pub fn apply(&mut self, op: &Op, reporter: &mut dyn Reporter) -> Result<()> {
		self.ensure_identity()?;
		let dendritic = crate::configurations::selected_layout(&self.config)?;
		if let Some(layout) = &dendritic {
			anyhow::ensure!(
				!layout.standalone || op.scope() == Target::HomeManager,
				"standalone Home Manager has no NixOS scope"
			);
			if op.scope() == Target::HomeManager {
				layout.require_home()?;
			}
			self.require_editable_dendritic(op.scope())?;
		} else {
			crate::config_migration::ensure_adopted(&self.config, op.scope())?;
		}
		// Another Settings may be changing the files until it gives the lock back.
		let journal = crate::vcs::AppliedJournal::acquire(&self.config)?;
		// A previous operation or the user may have edited the files.
		self.reload()?;
		let result =
			self.expecting(|engine| engine.apply_loaded(op, dendritic, &journal, reporter));
		for notice in noxios_settings_config::files::notices() {
			reporter.file(notice);
		}
		result
	}

	/// [`Self::apply`] with everything loaded.
	fn apply_loaded(
		&mut self,
		op: &Op,
		dendritic: Option<noxios_settings_engine::dendritic::Layout>,
		journal: &crate::vcs::AppliedJournal,
		reporter: &mut dyn Reporter,
	) -> Result<()> {
		let source_edits = if let Some(layout) = &dendritic {
			self.dendritic_source_edits(layout, op)?
		} else {
			Vec::new()
		};
		let before = crate::vcs::operation_files(&self.config);
		let backups = match &dendritic {
			// A pin change puts its own files back.
			Some(_) if matches!(op, Op::Pin { .. } | Op::Unpin { .. }) => Vec::new(),
			Some(layout) => self.dendritic_backups(layout, op.scope(), &source_edits, &before)?,
			None => Vec::new(),
		};
		let home = self.home_manifest.clone();
		let system = self.nixos_manifest.clone();
		let home_settings = self.home_settings.clone();
		let system_settings = self.nixos_settings.clone();
		let mut replaced = None;
		let result = (|| {
			if let Some(layout) = &dendritic
				&& self.apply_dendritic_sources(layout, op, reporter)?
			{
				return Ok(());
			}
			if dendritic.is_none() {
				replaced = self.replace_deleted_overrides(op.scope())?;
			}
			self.apply_inner(op, reporter)
		})();
		if let Err(mut error) = result {
			if let Some((path, backup)) = replaced
				&& let Err(problem) = backup.restore()
			{
				error = error.context(format!(
					"{} was deleted before and is there now, because it could not be removed again: {problem:#}",
					path.display()
				));
			}
			if dendritic.is_some() {
				self.home_manifest = home;
				self.nixos_manifest = system;
				self.home_settings = home_settings;
				self.nixos_settings = system_settings;
				error = noxios_settings_config::files::restored(backups, error);
				self.refresh_externals();
			} else if self.reload().is_err() {
				self.home_manifest = home;
				self.nixos_manifest = system;
				self.home_settings = home_settings;
				self.nixos_settings = system_settings;
			}
			return Err(error);
		}
		if let Some((path, _)) = replaced {
			git_track(&path, reporter);
			reporter.warn(format!(
				"{} does not exist, but {} imports it. An empty one was written. If it was deleted, pin the packages it held again.",
				path.display(),
				self.config.main_file_for(op.scope()).display()
			));
		}
		if dendritic.is_some() {
			git_track(&self.config.flake_file(), reporter);
		}
		if let Err(error) = journal.record(&self.config, op, before) {
			reporter.warn(format!(
				"Configuration applied, but VCS journal could not be saved: {error:#}"
			));
		}
		Ok(())
	}

	fn apply_inner(&mut self, op: &Op, reporter: &mut dyn Reporter) -> Result<()> {
		let scope = op.scope();
		match op {
			Op::SetupProfile {
				home_inside_nixos, ..
			} => {
				return self.set_package_mode(
					scope,
					PackageMode::Profile,
					*home_inside_nixos,
					reporter,
				);
			}
			Op::TeardownProfile { .. } => {
				return self.set_package_mode(scope, PackageMode::Configuration, false, reporter);
			}
			Op::Install { hit, .. } => {
				self.manifest_for_mut(scope).add(&hit.attr);
			}
			Op::InstallFlake { repo, module, .. } => {
				let output = FlakeOutput::Module(module.clone());
				return self.apply_flake_output(repo, &output, scope, reporter);
			}
			Op::InstallFlakePackage { repo, package, .. } => {
				let output = FlakeOutput::Package(package.clone());
				return self.apply_flake_output(repo, &output, scope, reporter);
			}
			Op::UninstallFlake { repo, .. } => {
				return self.remove_flake(repo, scope, reporter);
			}
			Op::UninstallFlakeOutput { input, output, .. } => {
				return self.remove_flake_output(input, output, scope, reporter);
			}
			Op::Uninstall { name, .. } => {
				// Only a package the module lists needs it rewritten, so a
				// module edited by hand blocks removing that package alone. An
				// unreadable module could list any package.
				let listed = self.recorded_overrides(scope)?;
				if listed.pins.contains_key(name) || listed.priorities.contains(name) {
					return self.edit_overrides(
						scope,
						&op.label(),
						reporter,
						|overrides, manifest| {
							overrides.pins.remove(name);
							overrides.priorities.remove(name);
							manifest.remove(name);
							Ok(())
						},
					);
				}
				self.manifest_for_mut(scope).remove(name);
			}
			Op::Migrate { names, .. } => {
				self.migrate_packages(names, scope, scope, reporter)?;
			}
			Op::MigrateAcross { names, from, .. } => {
				let destination = self.config.main_file_for(scope);
				if !destination.exists() {
					anyhow::bail!(
						"{} not found; {} is not configured on this machine",
						destination.display(),
						scope.title()
					);
				}
				self.migrate_packages(names, *from, scope, reporter)?;
				// The shared tail only tracks the destination's main file.
				let source = self.config.main_file_for(*from);
				if source.exists() {
					git_track(&source, reporter);
				}
			}
			Op::MigrateFlakePackage { input, package, .. } => {
				return self.migrate_flake_package(input, package, scope, reporter);
			}
			Op::Pin {
				package, locked, ..
			} => {
				return self.edit_overrides(scope, &op.label(), reporter, |overrides, manifest| {
					manifest.remove(package);
					overrides.pins.insert(package.clone(), locked.clone());
					Ok(())
				});
			}
			Op::Unpin { package, .. } => {
				return self.edit_overrides(scope, &op.label(), reporter, |overrides, manifest| {
					anyhow::ensure!(
						overrides.pins.remove(package).is_some(),
						"{package} is not pinned for {}",
						scope.label()
					);
					manifest.add(package);
					Ok(())
				});
			}
			Op::SetOptions { changes, .. } => {
				return self.apply_settings(changes, scope, reporter);
			}
		}

		let managed = self.write_manifest(scope)?;
		reporter.info(format!(
			"Wrote {} ({}). {}...",
			managed.path().display(),
			scope.label(),
			op.label(),
		));
		let main_file = self.config.main_file_for(scope);
		if !managed.is_inline() {
			let _ = note_import(&main_file, managed.path(), reporter);
		}
		// Flakes ignore untracked files — make sure git sees the managed file
		// (and the main config if we just touched it).
		git_track(managed.path(), reporter);
		if main_file.exists() {
			git_track(&main_file, reporter);
		}
		Ok(())
	}
}

impl Engine {
	/// Writes an empty overrides module where the main file imports one that
	/// was deleted, because the configuration cannot be evaluated without it.
	/// Returns the module when it was written, and how to take it back.
	fn replace_deleted_overrides(
		&self,
		scope: Target,
	) -> Result<Option<(PathBuf, noxios_settings_config::files::Backup)>> {
		let path = self.config.overrides_file_for(scope);
		if path.exists()
			|| !noxios_settings_engine::manifest::imports(&self.config.main_file_for(scope), &path)
		{
			return Ok(None);
		}
		let backup = noxios_settings_config::files::Backup::take(&path)?;
		noxios_settings_engine::overrides::OverridesFile::new(&path).write(
			None,
			&noxios_settings_engine::overrides::Overrides::default(),
			scope == Target::HomeManager,
			&self.config.nix_format,
		)?;
		Ok(Some((path, backup)))
	}

	/// Moves the packages that the user declared in the main file of `from`
	/// into the package list of `scope`. Either both hold the change or
	/// neither does, and no package is ever in none of them.
	fn migrate_packages(
		&mut self,
		names: &[String],
		from: Target,
		scope: Target,
		reporter: &mut dyn Reporter,
	) -> Result<()> {
		let source = self.config.main_file_for(from);
		let found: Vec<String> = scan(&source, scan_target(from))?
			.into_iter()
			.filter(|package| package.migratable && names.contains(&package.name))
			.map(|package| package.name)
			.collect();
		let old = (self.home_manifest.clone(), self.nixos_manifest.clone());
		let managed = self.writable_package_file(scope)?;
		for name in &found {
			self.manifest_for_mut(scope).add(name);
		}
		let main_file = self.config.main_file_for(scope);
		let paths = [
			source.clone(),
			managed.path().to_path_buf(),
			main_file.clone(),
		];
		let mut edits = crate::edits::FileEdits::default();
		let written = (|| -> Result<()> {
			if managed.path() == source {
				return edits.step(&paths, || {
					managed.migrate(self.manifest_for(scope), scan_target(from), &found)
				});
			}
			edits.step(&paths, || {
				self.save_manifest(scope)?;
				if managed.is_inline() {
					Ok(())
				} else {
					note_import(&main_file, managed.path(), reporter)
				}
			})?;
			edits.step(&paths, || {
				remove_from_source(&source, scan_target(from), &found).map(|_| ())
			})
		})();
		if let Err(error) = written {
			(self.home_manifest, self.nixos_manifest) = old;
			return Err(edits.undo(error));
		}
		if from != scope {
			// The source may have been the other target's own package list.
			for name in &found {
				self.manifest_for_mut(from).remove(name);
			}
		}
		self.external_packages
			.retain(|ep| !(scope_matches(ep.scope, from) && found.contains(&ep.name)));
		Ok(())
	}

	/// Changes `scope`'s overrides module and its package list as one change:
	/// both are written and the module is imported, or every file and the
	/// manifest in memory are as they were.
	pub(crate) fn edit_overrides(
		&mut self,
		scope: Target,
		label: &str,
		reporter: &mut dyn Reporter,
		edit: impl FnOnce(
			&mut noxios_settings_engine::overrides::Overrides,
			&mut Manifest,
		) -> Result<()>,
	) -> Result<()> {
		self.expecting(|engine| engine.edit_loaded_overrides(scope, label, reporter, edit))
	}

	fn edit_loaded_overrides(
		&mut self,
		scope: Target,
		label: &str,
		reporter: &mut dyn Reporter,
		edit: impl FnOnce(
			&mut noxios_settings_engine::overrides::Overrides,
			&mut Manifest,
		) -> Result<()>,
	) -> Result<()> {
		let file = noxios_settings_engine::overrides::OverridesFile::new(
			self.config.overrides_file_for(scope),
		);
		let home = scope == Target::HomeManager;
		let (before, previous) = file.load_for_edit(home, &self.config.nix_format)?;
		let old = self.manifest_for(scope).clone();
		let (mut overrides, mut new) = (before.clone(), old.clone());
		edit(&mut overrides, &mut new)?;
		if self.require_editable_dendritic(scope)?.is_none() {
			crate::config_migration::ensure_adopted(&self.config, scope)?;
		}

		let main_file = self.config.main_file_for(scope);
		let package_file = crate::configurations::package_file(&self.config, scope)?
			.path()
			.to_path_buf();
		let paths = [
			file.path().to_path_buf(),
			package_file,
			main_file.clone(),
			self.config.flake_file(),
		];
		// Being killed between two writes must leave a package in both files
		// rather than in neither, so additions come before removals.
		let unused = *self.overrides_used(scope) == Reach::No;
		// Taking something out of a module that has no effect does not make the
		// rest of it take effect.
		let removes = overrides != before
			&& overrides
				.pins
				.iter()
				.all(|(name, locked)| before.pins.get(name) == Some(locked))
			&& overrides.priorities.is_subset(&before.priorities)
			&& new.packages.is_subset(&old.packages);
		let connects = !unused || !removes;
		if unused && connects {
			// The list has these already, and two versions would collide.
			overrides.pins.retain(|name, locked| {
				let listed = new.packages.contains(name);
				if listed {
					reporter.warn(format!(
						"{name} is in the package list again, so its pin to nixpkgs {}, which had no effect, was taken out. Pin it again to keep that version.",
						locked.rev.get(..7).unwrap_or(&locked.rev)
					));
				}
				!listed
			});
			let again: Vec<&str> = overrides
				.pins
				.keys()
				.filter(|name| before.pins.contains_key(*name))
				.chain(overrides.priorities.intersection(&before.priorities))
				.map(String::as_str)
				.collect();
			if !again.is_empty() {
				reporter.warn(format!(
					"Nothing imported {}. This change imports it again, so all of it takes effect: {}.",
					file.path().display(),
					again.join(", ")
				));
			}
		}
		let mut both = new.clone();
		both.packages.extend(old.packages.iter().cloned());
		let adds = unused && connects
			|| overrides
				.pins
				.keys()
				.any(|name| !before.pins.contains_key(name))
			|| !overrides.priorities.is_subset(&before.priorities);
		let mut edits = crate::edits::FileEdits::default();
		let mut told = crate::LogReporter::new();
		let written = (|| -> Result<()> {
			if both.packages != old.packages {
				*self.manifest_for_mut(scope) = both.clone();
				edits.step(&paths, || self.save_manifest(scope).map(|_| ()))?;
			}
			edits.step(&paths, || {
				file.write(
					previous.as_deref(),
					&overrides,
					home,
					&self.config.nix_format,
				)?;
				if !connects {
					return Ok(());
				}
				let imported = note_import(&main_file, file.path(), &mut told);
				// Without its import a new pin or priority does nothing.
				match imported {
					Err(error) if adds && !error.is::<noxios_settings_config::files::Edited>() => {
						Err(error.context(format!(
							"{} has to import {}; add that import by hand, under no condition, and run this again",
							main_file.display(),
							file.path().display()
						)))
					}
					Err(error) if adds => Err(error),
					_ => Ok(()),
				}
			})?;
			if new.packages != both.packages {
				*self.manifest_for_mut(scope) = new.clone();
				edits.step(&paths, || self.save_manifest(scope).map(|_| ()))?;
			}
			Ok(())
		})();
		if let Err(error) = written {
			*self.manifest_for_mut(scope) = old;
			let error = edits.undo(error);
			// An edit of the main file keeps the import that was written before
			// it, and a new module is gone again.
			return Err(
				if !file.path().exists()
					&& noxios_settings_engine::manifest::imports(&main_file, file.path())
				{
					error.context(format!(
						"{} still imports {}, which was taken back, so it does not evaluate until you run this command again or take that import out",
						main_file.display(),
						file.path().display()
					))
				} else {
					error
				},
			);
		}
		*self.manifest_for_mut(scope) = new;
		for line in told.into_lines() {
			match line.strip_prefix("Warning: ") {
				Some(warning) => reporter.warn(warning.to_owned()),
				None => reporter.info(line),
			}
		}
		reporter.info(format!(
			"Wrote {} ({}). {label}...",
			file.path().display(),
			scope.label(),
		));
		// Flakes ignore untracked files.
		git_track(file.path(), reporter);
		if main_file.exists() {
			git_track(&main_file, reporter);
		}
		Ok(())
	}
}

/// Loads `scope`'s packages from wherever they live.
pub(crate) fn load_manifest(config: &Config, scope: Target) -> Result<Manifest> {
	crate::configurations::package_file(config, scope)?.load()
}

/// Whether a target's managed file is wired into the user's own config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportState {
	/// The main config file imports the managed file.
	Imported,
	/// The main config file exists but does not import the managed file.
	NotImported,
	/// There is no main config file to import from.
	MainFileMissing,
}

/// Scans both main config files and returns the packages declared in them,
/// scope-tagged, excluding anything already in the matching manifest.
///
/// The same name can appear twice when it is declared in both scopes — that
/// is intentional, they are two separate declarations.
#[must_use]
pub fn scan_externals(
	config: &Config,
	home_manifest: &Manifest,
	nixos_manifest: &Manifest,
) -> Vec<ExternalPackage> {
	let mut out: Vec<ExternalPackage> = Vec::new();
	match crate::configurations::selected_layout(config) {
		Ok(Some(layout)) => {
			for (home, manifest) in [(true, home_manifest), (false, nixos_manifest)] {
				out.extend(
					layout
						.scan_packages(home)
						.unwrap_or_default()
						.into_iter()
						.filter(|entry| !manifest.packages.contains(&entry.name)),
				);
			}
			return out;
		}
		Err(_) => return out,
		Ok(None) => {}
	}

	if let Ok(found) = scan(
		&config.main_file_for(Target::HomeManager),
		ScanTarget::HomeManager,
	) {
		out.extend(
			found
				.into_iter()
				.filter(|ep| !home_manifest.packages.contains(&ep.name)),
		);
	}
	if let Ok(found) = scan(
		&config.main_file_for(Target::NixosSystem),
		ScanTarget::Nixos,
	) {
		out.extend(
			found
				.into_iter()
				.filter(|ep| !nixos_manifest.packages.contains(&ep.name)),
		);
	}

	out
}

/// Reports whatever `ensure_imported` had to change, and stays quiet when the
/// managed file was already imported. A file that is not imported afterwards
/// is a warning, and the error for a caller that cannot do without.
pub(crate) fn note_import(
	main_file: &Path,
	managed_file: &Path,
	reporter: &mut dyn Reporter,
) -> Result<()> {
	match ensure_imported(main_file, managed_file) {
		Ok(ImportStatus::AlreadyImported) => {}
		Ok(ImportStatus::InsertedIntoList) => reporter.info(format!(
			"Added import of {} to {}.",
			managed_file.display(),
			main_file.display(),
		)),
		Ok(ImportStatus::CreatedList) => reporter.info(format!(
			"Created imports list in {} and added {}.",
			main_file.display(),
			managed_file.display(),
		)),
		Ok(ImportStatus::MainFileMissing) => {
			reporter.warn(format!(
				"{} not found; you must import {} manually.",
				main_file.display(),
				managed_file.display(),
			));
			anyhow::bail!("{} does not exist", main_file.display());
		}
		Err(e) => {
			reporter.warn(format!(
				"could not auto-import {} into {}: {}",
				managed_file.display(),
				main_file.display(),
				e,
			));
			return Err(e);
		}
	}
	Ok(())
}

/// Makes a new file visible to flakes that are read through Git. When Git
/// refuses, the user has to know: the file is not in such a flake.
pub(crate) fn git_track(path: &Path, reporter: &mut dyn Reporter) {
	match intend_to_add(path) {
		Ok(true) => reporter.info(format!("git add -N {}", path.display())),
		Ok(false) => {}
		Err(reason) => reporter.file(format!(
			"{0} could not be added to Git: {reason}. If Git does not know this file yet, commands that read the configuration from the repository do not see it; `git add -N {0}` adds it once Git accepts the repository.",
			path.display()
		)),
	}
}

/// Whether `path` was added; it is not when it is in no repository.
fn intend_to_add(path: &Path) -> std::result::Result<bool, String> {
	// The staged copy of a repository can share its index.
	let staged =
		|dir: &Path| dir.ends_with("source") && dir.with_file_name("candidate.json").is_file();
	let Some(parent) = path.parent().filter(|_| !path.ancestors().any(staged)) else {
		return Ok(false);
	};
	let git = |args: &[&str]| {
		let output = Command::new("git")
			.arg("-C")
			.arg(parent)
			.args(args)
			.stdin(Stdio::null())
			.output()
			.map_err(|error| format!("cannot run git: {error}"))?;
		if output.status.success() {
			return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
		}
		let said = String::from_utf8_lossy(&output.stderr);
		Err(said.split_whitespace().collect::<Vec<_>>().join(" "))
	};
	match git(&["rev-parse", "--is-inside-work-tree"]) {
		Ok(inside) if inside == "true" => {}
		Ok(_) => return Ok(false),
		Err(reason) => {
			let real = parent.canonicalize().unwrap_or_else(|_| parent.into());
			let refused = real.ancestors().any(crate::vcs::is_git);
			return if refused { Err(reason) } else { Ok(false) };
		}
	}
	let name = path.to_string_lossy();
	git(&["add", "--intent-to-add", "--", &name]).map(|_| true)
}

#[cfg(test)]
mod tests {
	use super::{Engine, ManagedPackage, scan_target, scope_matches};
	use crate::op::Op;
	use crate::report::{LogReporter, SilentReporter};
	use noxios_settings_config::{Config, Target};
	use noxios_settings_engine::{Manifest, scan::ScanTarget};

	#[test]
	fn fold_adopts_every_legacy_module_into_the_main_files() {
		let dir = crate::tests::temp_dir("startup-merge-flakes");
		let config = dir.config();
		for scope in [Target::HomeManager, Target::NixosSystem] {
			let managed =
				noxios_settings_engine::ManagedFile::new(config.legacy_managed_file_for(scope));
			let mut manifest = Manifest::default();
			manifest.add("fd");
			match scope {
				Target::HomeManager => managed.write_home_manager(&manifest).unwrap(),
				Target::NixosSystem => managed.write_nixos(&manifest).unwrap(),
			}
			let old = config.legacy_flake_manifest_for(scope);
			let option = match scope {
				Target::HomeManager => "home.packages",
				Target::NixosSystem => "environment.systemPackages",
			};
			std::fs::write(&old, format!(
				"{{ inputs, pkgs, ... }}:\n{{\n\t{option} = [\n\t\t# noxios-settings:flake-packages:start\n\t\tinputs.tools.packages.${{pkgs.system}}.default # github:owner/tools\n\t\t# noxios-settings:flake-packages:end\n\t];\n}}\n"
			)).unwrap();
			let settings = config.legacy_settings_file_for(scope);
			noxios_settings_engine::SettingsFile::new(&settings)
				.write(&noxios_settings_engine::SettingsManifest {
					values: [(
						vec!["programs".into(), "git".into(), "enable".into()],
						noxios_settings_engine::SettingValue::Bool(true),
					)]
					.into(),
				})
				.unwrap();
			let overrides = noxios_settings_engine::overrides::OverridesFile::new(
				config.overrides_file_for(scope),
			);
			overrides
				.write(
					None,
					&noxios_settings_engine::overrides::Overrides {
						priorities: ["fd".to_string()].into(),
						..Default::default()
					},
					scope == Target::HomeManager,
					&config.nix_format,
				)
				.unwrap();
			std::fs::write(
				config.main_file_for(scope),
				format!(
					"{{ ... }}:\n{{\n\timports = [\n\t\t./{}\n\t\t./{}\n\t\t./{}\n\t\t./{}\n\t];\n}}\n",
					managed.path().file_name().unwrap().to_str().unwrap(),
					old.file_name().unwrap().to_str().unwrap(),
					settings.file_name().unwrap().to_str().unwrap(),
					overrides.path().file_name().unwrap().to_str().unwrap(),
				),
			)
			.unwrap();
		}
		for target in [Target::HomeManager, Target::NixosSystem] {
			crate::legacy::fold_scope(
				&config.config_root(),
				&config.main_file_for(Target::HomeManager),
				&config.main_file_for(Target::NixosSystem),
				target,
			)
			.unwrap();
		}
		let engine = Engine::with_config(config.clone()).unwrap();
		assert_eq!(engine.managed_packages().len(), 2);
		assert_eq!(engine.flakes.len(), 2);
		assert_eq!(engine.home_settings.values.len(), 1);
		for scope in [Target::HomeManager, Target::NixosSystem] {
			assert!(!config.legacy_flake_manifest_for(scope).exists());
			assert!(!config.legacy_managed_file_for(scope).exists());
			assert!(!config.legacy_settings_file_for(scope).exists());
			let source = std::fs::read_to_string(config.main_file_for(scope)).unwrap();
			// The overrides module is current, not legacy: it and its import stay.
			let overrides = config.overrides_file_for(scope);
			assert!(overrides.exists());
			let import = format!("./{}", overrides.file_name().unwrap().to_str().unwrap());
			assert!(source.contains(&import), "{source}");
			assert!(
				!source.replace(&import, "").contains("noxios-settings-"),
				"{source}"
			);
			if scope == Target::HomeManager {
				assert!(
					source.starts_with("{ lib, inputs, pkgs, ... }:\n"),
					"{source}"
				);
				assert!(source.contains("home.packages = lib.mkBefore ["));
			} else {
				assert!(source.starts_with("{ inputs, pkgs, ... }:\n"), "{source}");
			}
			assert!(source.contains("\t\tpkgs.fd\n"), "{source}");
			assert!(source.contains("# github:owner/tools"), "{source}");
			assert!(
				source.find("inputs.tools.packages").unwrap() < source.find("pkgs.fd").unwrap()
			);
			assert!(
				source.contains("\tprograms.git.enable = true;\n"),
				"{source}"
			);
		}
		let again = Engine::with_config(config.clone()).unwrap();
		assert_eq!(again.flakes, engine.flakes);
		assert_eq!(again.managed_packages(), engine.managed_packages());
	}

	#[test]
	fn fold_adopts_a_profile_mode_module_into_settings_packages() {
		let dir = crate::tests::temp_dir("startup-fold-profile");
		let config = dir.config();
		crate::tests::main_files(&config);
		let scope = Target::HomeManager;
		let managed =
			noxios_settings_engine::ManagedFile::new(config.legacy_managed_file_for(scope));
		let mut manifest = Manifest::default();
		manifest.add("fd");
		manifest.mode = noxios_settings_engine::PackageMode::Profile;
		managed.write_home_manager(&manifest).unwrap();
		std::fs::write(
			config.main_file_for(scope),
			"{ pkgs, ... }:\n{\n\timports = [ ./noxios-settings-home-packages.nix ];\n}\n",
		)
		.unwrap();
		crate::legacy::fold_scope(
			&config.config_root(),
			&config.main_file_for(Target::HomeManager),
			&config.main_file_for(Target::NixosSystem),
			scope,
		)
		.unwrap();
		let engine = Engine::with_config(config.clone()).unwrap();
		assert_eq!(
			engine.manifest_for(scope).mode,
			noxios_settings_engine::PackageMode::Profile
		);
		assert!(!config.legacy_managed_file_for(scope).exists());
		let source = std::fs::read_to_string(config.main_file_for(scope)).unwrap();
		assert!(source.contains("noxios-settings.packages = ["), "{source}");
		assert!(source.contains("pkgs.fd"), "{source}");
		assert!(source.contains("/* noxios-settings:profile */"), "{source}");
		assert!(
			!source.contains("noxios-settings-home-packages"),
			"{source}"
		);
		assert!(!config.profile_module_for(scope).exists());
	}

	#[test]
	fn installs_follow_edits_made_to_the_main_file_after_loading() {
		let dir = crate::tests::temp_dir("apply-after-edit");
		let config = dir.config();
		let home = config.main_file_for(Target::HomeManager);
		std::fs::write(
			&home,
			"{ pkgs, ... }:\n{\n\thome.packages = with pkgs; [\n\t\tfd\n\t];\n}\n",
		)
		.unwrap();
		let mut engine = Engine::with_config(config).unwrap();
		std::fs::write(
			&home,
			"{ pkgs, ... }:\n{\n\t# mine\n\thome.packages = with pkgs; [\n\t\tfd\n\t\tbat # added by hand\n\t];\n}\n",
		)
		.unwrap();
		engine
			.apply(
				&Op::Install {
					hit: crate::tests::hit("ripgrep"),
					scope: Target::HomeManager,
				},
				&mut SilentReporter,
			)
			.unwrap();
		assert_eq!(
			std::fs::read_to_string(&home).unwrap(),
			"{ pkgs, ... }:\n{\n\t# mine\n\thome.packages = with pkgs; [\n\t\tfd\n\t\tbat # added by hand\n\t\tripgrep\n\t];\n}\n"
		);
		assert!(engine.is_tracked("bat", Target::HomeManager));
		engine
			.apply(
				&Op::Uninstall {
					name: "fd".into(),
					scope: Target::HomeManager,
				},
				&mut SilentReporter,
			)
			.unwrap();
		assert_eq!(
			std::fs::read_to_string(&home).unwrap(),
			"{ pkgs, ... }:\n{\n\t# mine\n\thome.packages = with pkgs; [\n\t\tbat # added by hand\n\t\tripgrep\n\t];\n}\n"
		);
	}

	fn engine() -> Engine {
		Engine::from_parts(
			Config::default(),
			Manifest::default(),
			Manifest::default(),
			Vec::new(),
		)
	}

	#[test]
	fn scan_targets_and_scopes_line_up() {
		assert_eq!(scan_target(Target::HomeManager), ScanTarget::HomeManager);
		assert_eq!(scan_target(Target::NixosSystem), ScanTarget::Nixos);
		assert!(scope_matches(ScanTarget::Nixos, Target::NixosSystem));
		assert!(!scope_matches(ScanTarget::Nixos, Target::HomeManager));
	}

	#[test]
	fn managed_packages_lists_home_entries_before_system_entries() {
		let mut engine = engine();
		engine.manifest_for_mut(Target::NixosSystem).add("fd");
		engine.manifest_for_mut(Target::HomeManager).add("ripgrep");

		assert_eq!(
			engine.managed_packages(),
			vec![
				ManagedPackage {
					name: "ripgrep".into(),
					scope: Target::HomeManager,
				},
				ManagedPackage {
					name: "fd".into(),
					scope: Target::NixosSystem,
				},
			]
		);
	}

	#[test]
	fn tracking_is_scoped() {
		let mut engine = engine();
		engine.manifest_for_mut(Target::HomeManager).add("ripgrep");

		assert!(engine.is_tracked("ripgrep", Target::HomeManager));
		assert!(!engine.is_tracked("ripgrep", Target::NixosSystem));
	}

	#[test]
	fn applying_an_install_writes_the_managed_file_and_reports_it() {
		let dir = crate::tests::temp_dir("apply-install");
		crate::tests::main_files(&dir.config());
		let mut engine = Engine::from_parts(
			dir.config(),
			Manifest::default(),
			Manifest::default(),
			Vec::new(),
		);
		let mut reporter = LogReporter::new();

		engine
			.apply(
				&Op::Install {
					hit: crate::tests::hit("ripgrep"),
					scope: Target::NixosSystem,
				},
				&mut reporter,
			)
			.expect("apply install");

		assert!(engine.is_tracked("ripgrep", Target::NixosSystem));
		let written = std::fs::read_to_string(engine.config.main_file_for(Target::NixosSystem))
			.expect("main file written");
		assert_eq!(
			written,
			"{ pkgs, ... }:\n{\n  environment.systemPackages = [\n    pkgs.ripgrep\n  ];\n}\n"
		);
		assert!(
			reporter
				.lines()
				.iter()
				.any(|line| line.contains("install ripgrep [nixos]"))
		);
		drop(dir);
	}

	#[test]
	fn uninstall_drops_the_package_from_the_managed_file() {
		let dir = crate::tests::temp_dir("apply-uninstall");
		std::fs::write(
			dir.config().main_file_for(Target::NixosSystem),
			"{ pkgs, ... }:\n{\n\tenvironment.systemPackages = [ pkgs.ripgrep pkgs.fd ];\n}\n",
		)
		.expect("write configuration.nix");
		let mut engine = Engine::from_parts(
			dir.config(),
			Manifest::default(),
			Manifest::default(),
			Vec::new(),
		);
		engine
			.apply(
				&Op::Uninstall {
					name: "fd".into(),
					scope: Target::NixosSystem,
				},
				&mut SilentReporter,
			)
			.expect("apply uninstall");

		let written = std::fs::read_to_string(engine.config.main_file_for(Target::NixosSystem))
			.expect("main file written");
		assert_eq!(
			written,
			"{ pkgs, ... }:\n{\n\tenvironment.systemPackages = [ pkgs.ripgrep ];\n}\n"
		);
		assert!(!engine.is_tracked("fd", Target::NixosSystem));
		drop(dir);
	}

	#[test]
	fn migrating_across_moves_a_declaration_into_the_other_target() {
		let dir = crate::tests::temp_dir("apply-migrate-across");
		let config = dir.config();
		let home = config.main_file_for(Target::HomeManager);
		std::fs::write(
			&home,
			"{ pkgs, ... }:\n{\n  home.packages = with pkgs; [\n    ripgrep\n    fira-code\n  ];\n}\n",
		)
		.expect("write home.nix");
		let system = config.main_file_for(Target::NixosSystem);
		std::fs::write(&system, "{ pkgs, ... }:\n{\n}\n").expect("write configuration.nix");
		let externals = super::scan_externals(&config, &Manifest::default(), &Manifest::default());
		let mut engine =
			Engine::from_parts(config, Manifest::default(), Manifest::default(), externals);

		engine
			.apply(
				&Op::MigrateAcross {
					names: vec!["fira-code".into()],
					from: Target::HomeManager,
					scope: Target::NixosSystem,
				},
				&mut SilentReporter,
			)
			.expect("apply migrate across");

		assert_eq!(
			engine.import_state(Target::NixosSystem),
			super::ImportState::Imported
		);
		assert!(engine.is_tracked("fira-code", Target::NixosSystem));
		assert!(!engine.is_tracked("fira-code", Target::HomeManager));
		let source = std::fs::read_to_string(&home).expect("read home.nix");
		assert!(source.contains("ripgrep"));
		assert!(!source.contains("fira-code"));
		assert!(engine.is_tracked("ripgrep", Target::HomeManager));
		assert!(
			std::fs::read_to_string(&system)
				.expect("read configuration.nix")
				.contains("pkgs.fira-code")
		);
		assert!(engine.external_packages.is_empty());
		drop(dir);
	}

	#[test]
	fn a_migration_into_a_list_that_cannot_be_written_changes_nothing() {
		let dir = crate::tests::temp_dir("apply-migrate-unwritable");
		let config = dir.config();
		let [home, system] =
			[Target::HomeManager, Target::NixosSystem].map(|target| config.main_file_for(target));
		let mut engine =
			Engine::from_parts(config, Manifest::default(), Manifest::default(), Vec::new());
		for value in [
			"with pkgs; [\n    viewer\n    finder\n  ] ++ lib.optionals true [\n    orphan\n  ]",
			"lib.mkIf true (with pkgs; [\n    viewer\n    finder\n  ])",
			"(with pkgs; [\n    viewer\n    finder\n  ])",
		] {
			let source = format!("{{ lib, pkgs, ... }}:\n{{\n  home.packages = {value};\n}}\n");
			let other = source.replace("home.packages", "environment.systemPackages");
			std::fs::write(&home, &source).unwrap();
			std::fs::write(&system, &other).unwrap();
			for op in [
				Op::Migrate {
					names: vec!["finder".into()],
					scope: Target::HomeManager,
				},
				Op::MigrateAcross {
					names: vec!["finder".into()],
					from: Target::HomeManager,
					scope: Target::NixosSystem,
				},
			] {
				let error = engine.apply(&op, &mut SilentReporter).unwrap_err();
				assert!(format!("{error:#}").contains("plain list"), "{error:#}");
				assert_eq!(std::fs::read_to_string(&home).unwrap(), source);
				assert_eq!(std::fs::read_to_string(&system).unwrap(), other);
			}
		}
		drop(dir);
	}

	#[test]
	fn a_migration_moves_a_package_between_lists_of_one_file() {
		let dir = crate::tests::temp_dir("apply-migrate-within");
		let config = dir.config();
		let home = config.main_file_for(Target::HomeManager);
		std::fs::write(
			&home,
			"{ lib, pkgs, ... }:\n{\n  home.packages = with pkgs; [\n    viewer\n  ];\n  home.extraPackages = with pkgs; [\n    finder\n    orphan\n  ];\n}\n",
		)
		.unwrap();
		let mut engine =
			Engine::from_parts(config, Manifest::default(), Manifest::default(), Vec::new());
		engine
			.apply(
				&Op::Migrate {
					names: vec!["finder".into()],
					scope: Target::HomeManager,
				},
				&mut SilentReporter,
			)
			.unwrap();
		let written = std::fs::read_to_string(&home).unwrap();
		assert_eq!(written.matches("finder").count(), 1, "{written}");
		assert!(engine.is_tracked("finder", Target::HomeManager));
		assert!(engine.is_tracked("viewer", Target::HomeManager));
		assert!(written.contains("orphan"), "{written}");
		drop(dir);
	}

	#[test]
	fn migrating_across_to_a_missing_target_keeps_the_declaration() {
		let dir = crate::tests::temp_dir("apply-migrate-across-missing");
		let config = dir.config();
		let home = config.main_file_for(Target::HomeManager);
		let source = "{ pkgs, ... }:\n{\n  home.packages = with pkgs; [\n    fira-code\n  ];\n}\n";
		std::fs::write(&home, source).expect("write home.nix");
		let mut engine =
			Engine::from_parts(config, Manifest::default(), Manifest::default(), Vec::new());

		let result = engine.apply(
			&Op::MigrateAcross {
				names: vec!["fira-code".into()],
				from: Target::HomeManager,
				scope: Target::NixosSystem,
			},
			&mut SilentReporter,
		);

		assert!(result.is_err());
		assert!(!engine.is_tracked("fira-code", Target::NixosSystem));
		assert_eq!(
			std::fs::read_to_string(&home).expect("read home.nix"),
			source
		);
		drop(dir);
	}
}

#[cfg(test)]
mod import_state_tests {
	use super::{Engine, ImportState};
	use noxios_settings_config::Target;
	use noxios_settings_engine::Manifest;

	fn engine(dir: &crate::tests::TempConfigDir) -> Engine {
		Engine::from_parts(
			dir.config(),
			Manifest::default(),
			Manifest::default(),
			Vec::new(),
		)
	}

	#[test]
	fn a_missing_main_file_is_reported_as_such() {
		let dir = crate::tests::temp_dir("import-missing");
		let engine = engine(&dir);

		assert_eq!(
			engine.import_state(Target::NixosSystem),
			ImportState::MainFileMissing
		);
		drop(dir);
	}

	#[test]
	fn packages_in_the_main_file_need_no_import() {
		let dir = crate::tests::temp_dir("import-present");
		let engine = engine(&dir);
		let main_file = engine.config.main_file_for(Target::NixosSystem);
		std::fs::write(&main_file, "{ imports = [ ./unrelated.nix ]; }\n")
			.expect("write main file");

		assert_eq!(
			engine.import_state(Target::NixosSystem),
			ImportState::Imported
		);
		drop(dir);
	}
}
