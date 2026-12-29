//! One module per subcommand.

pub mod apply;
pub mod apps;
pub mod commit;
pub mod completions;
pub mod config;
pub mod config_migrate;
pub mod doctor;
pub mod flake;
pub mod install;
pub mod list;
pub mod migrate;
pub mod package;
pub mod profile;
pub mod remove;
pub mod resume;
pub mod scan;
pub mod search;
pub mod status;
pub mod sync;
pub mod telemetry;
pub mod update;

use std::pin::pin;
use std::time::Duration;

use anyhow::Result;
use noxios_settings_config::Target;
use noxios_settings_core::search::{SourceChoice, cache_dir, resolve_source};
use noxios_settings_core::{Engine, scope_matches};
use noxios_settings_engine::search::PackageCatalog;
use noxios_settings_engine::source::PackageSource;
use tokio::time::timeout;

use crate::cli::GlobalArgs;

/// How a package relates to the active target: tracked by noxios-settings, declared by
/// hand in the user's own config, or neither.
#[must_use]
pub fn package_status(engine: &Engine, name: &str) -> &'static str {
	let target = engine.config.target;
	if engine.is_tracked(name, target) {
		"managed"
	} else if engine
		.external_packages
		.iter()
		.any(|ep| ep.name == name && scope_matches(ep.scope, target))
	{
		"external"
	} else {
		"-"
	}
}

/// Warns about overrides modules of the `wanted` targets that cannot be read
/// or were edited by hand.
pub fn warn_about_pins(engine: &Engine, wanted: impl Fn(Target) -> bool) {
	for problem in engine.overrides_problems() {
		if wanted(problem.scope) {
			eprintln!("Warning: {}", problem.text);
		}
	}
}

/// The settings-file spelling of a target.
#[must_use]
pub fn target_name(target: Target) -> &'static str {
	match target {
		Target::HomeManager => "home-manager",
		Target::NixosSystem => "nixos",
	}
}

/// Loads the packages every search and install resolves against: those of the
/// nixpkgs the target configuration locks, or of the channel `--channel` names.
///
/// Both come from the cache the interactive front-ends use, so no two of them
/// disagree about what is installable. A lock that cannot be used is an error:
/// answering from a channel instead would describe other packages than an
/// install would build.
///
/// Building a catalog evaluates the whole package set, which a silent command
/// would look hung for, so this says so once the work has visibly not
/// finished.
pub async fn catalog(engine: &Engine, global: &GlobalArgs) -> Result<PackageCatalog> {
	const GRACE: Duration = Duration::from_secs(2);

	let source = package_source(engine, global).await?;
	let cache = cache_dir()?;
	let mut work = pin!(PackageCatalog::load_or_build(&source, &cache));
	match timeout(GRACE, &mut work).await {
		Ok(result) => result,
		Err(_) => {
			eprintln!("Preparing the package catalog for {source}. This runs once per revision.");
			work.await
		}
	}
}

/// The nixpkgs this invocation is about, from `--channel` and `--system`.
pub async fn package_source(engine: &Engine, global: &GlobalArgs) -> Result<PackageSource> {
	let choice = global
		.channel
		.clone()
		.map_or(SourceChoice::Locked, SourceChoice::Channel);
	resolve_source(
		&engine.config.config_root(),
		&choice,
		global.system.as_deref(),
	)
	.await
	.map_err(|error| match choice {
		SourceChoice::Locked => error.context(
			"no locked nixpkgs to answer from; lock your configuration (a configuration without flake.nix uses <nixpkgs>), or name a channel with --channel",
		),
		SourceChoice::Channel(_) => error,
	})
}
