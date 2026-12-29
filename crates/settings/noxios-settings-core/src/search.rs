//! Package search as every front-end runs it: against the nixpkgs the user's
//! configuration locks, or a channel the user chose by name.
//!
//! A lock that cannot be read is an error with its reason. It never becomes a
//! channel search, because a channel answers for a different revision than an
//! install would use.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use directories::BaseDirs;
use noxios_settings_engine::search::{PackageCatalog, SearchHit};
use noxios_settings_engine::source::{PackageSource, host_system};

/// Which nixpkgs the user asked about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SourceChoice {
	/// The one the configuration locks.
	#[default]
	Locked,
	/// A channel or flake reference, named explicitly.
	Channel(String),
}

/// Where package catalogs and indexes are cached between runs.
pub fn cache_dir() -> Result<PathBuf> {
	Ok(BaseDirs::new()
		.context("cannot locate the cache directory")?
		.cache_dir()
		.join("noxios-settings"))
}

/// Finds the nixpkgs `choice` means for the configuration in `config_dir`.
/// Without `system`, packages are evaluated for this machine's platform.
pub async fn resolve_source(
	config_dir: &Path,
	choice: &SourceChoice,
	system: Option<&str>,
) -> Result<PackageSource> {
	let system = match system {
		Some(system) => system.to_owned(),
		None => host_system()?,
	};
	match choice {
		// A configuration without a flake is built with `<nixpkgs>`.
		SourceChoice::Locked
			if !config_dir.join("flake.lock").exists()
				&& !config_dir.join("flake.nix").exists() =>
		{
			PackageSource::search_path(&system).await
		}
		SourceChoice::Locked => PackageSource::locked(config_dir, &system),
		SourceChoice::Channel(name) => PackageSource::channel(name, &system).await,
	}
}

/// Resolves `choice` and loads its catalog, evaluating nixpkgs when this
/// revision has none yet.
pub async fn load_catalog(
	config_dir: &Path,
	choice: &SourceChoice,
	system: Option<&str>,
) -> Result<PackageCatalog> {
	let source = resolve_source(config_dir, choice, system).await?;
	PackageCatalog::load_or_build(&source, &cache_dir()?).await
}

/// Searches `catalog` off the async threads, because it is large.
pub async fn search_packages(
	catalog: Arc<PackageCatalog>,
	query: String,
) -> Result<Vec<SearchHit>> {
	tokio::task::spawn_blocking(move || catalog.search(&query))
		.await
		.map_err(|error| anyhow!("joining package catalog search: {error}"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn a_missing_lock_is_an_error_and_never_a_channel() {
		let dir = tempfile::tempdir().unwrap();
		// A flake without a lock; one without a flake uses `<nixpkgs>`.
		std::fs::write(dir.path().join("flake.nix"), "{ outputs = _: { }; }").unwrap();
		let error = load_catalog(dir.path(), &SourceChoice::Locked, Some("x86_64-linux"))
			.await
			.unwrap_err();
		assert!(format!("{error:#}").contains("flake.lock"), "{error:#}");
	}
}
