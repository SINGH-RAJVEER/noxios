//! Package search over a catalog of one nixpkgs revision.
//!
//! The catalog is `nix search` over the whole package set, cached per revision
//! and platform. A query never picks its own nixpkgs: the caller hands in the
//! [`PackageSource`], and every catalog can say which one it holds.

use std::collections::{BTreeMap, BinaryHeap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::nix_cli::{self, flake_args};
use crate::source::{Origin, PackageSource};

pub const MAX_SEARCH_RESULTS: usize = 200;
const MAX_CATALOG_OUTPUT_BYTES: usize = 256 * 1024 * 1024;
const CATALOG_FORMAT_VERSION: u32 = 2;
/// Catalogs kept on disk: enough to move between a lock, a rollback, and a
/// channel without evaluating nixpkgs again.
const KEPT_CATALOGS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
	pub attr: String,
	pub pname: String,
	pub version: String,
	pub description: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CatalogSnapshot {
	format_version: u32,
	source: PackageSource,
	hits: Vec<SearchHit>,
}

/// How a catalog was obtained, for reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogLoad {
	/// Read from disk instead of evaluating nixpkgs.
	pub cached: bool,
	pub elapsed: Duration,
}

#[derive(Debug, Clone)]
struct SearchDocument {
	hit: SearchHit,
	attr: String,
	pname: String,
	description: String,
}

impl From<SearchHit> for SearchDocument {
	fn from(hit: SearchHit) -> Self {
		Self {
			attr: hit.attr.to_lowercase(),
			pname: hit.pname.to_lowercase(),
			description: hit.description.to_lowercase(),
			hit,
		}
	}
}

/// The packages of one nixpkgs revision. Building it evaluates nixpkgs once;
/// every subsequent query is handled in-process.
#[derive(Debug, Clone)]
pub struct PackageCatalog {
	source: PackageSource,
	documents: Vec<SearchDocument>,
	load: CatalogLoad,
}

impl PackageCatalog {
	/// Loads the cached catalog of `source` from `cache_dir`, or evaluates that
	/// exact revision and stores a new cache atomically.
	pub async fn load_or_build(source: &PackageSource, cache_dir: &Path) -> Result<Self> {
		let started = Instant::now();
		let cache_path = catalog_path(cache_dir, source);
		if let Some(snapshot) = load_snapshot(&cache_path, source) {
			return Ok(Self::from_snapshot(
				snapshot,
				source.clone(),
				CatalogLoad {
					cached: true,
					elapsed: started.elapsed(),
				},
			));
		}

		let stdout = run_nix_search(source).await?;
		let mut hits = parse_all_hits(&stdout, &source.system)?;
		hits.sort_by(|left, right| left.attr.cmp(&right.attr));
		hits.dedup_by(|left, right| left.attr == right.attr);

		let snapshot = CatalogSnapshot {
			format_version: CATALOG_FORMAT_VERSION,
			source: source.clone(),
			hits,
		};
		save_snapshot(&cache_path, &snapshot)?;
		prune_catalogs(cache_dir, &cache_path);
		Ok(Self::from_snapshot(
			snapshot,
			source.clone(),
			CatalogLoad {
				cached: false,
				elapsed: started.elapsed(),
			},
		))
	}

	/// Searches the already-loaded catalog without invoking Nix.
	#[must_use]
	pub fn search(&self, query: &str) -> Vec<SearchHit> {
		let query = ranking_term(query);
		if query.is_empty() {
			return Vec::new();
		}

		let mut best = BinaryHeap::with_capacity(MAX_SEARCH_RESULTS + 1);
		for (index, document) in self.documents.iter().enumerate() {
			let relevance = relevance_fields(
				&document.attr,
				&document.pname,
				&document.description,
				&query,
			);
			if relevance.tier == 6 {
				continue;
			}

			let candidate = RankedIndex { relevance, index };
			if best.len() < MAX_SEARCH_RESULTS {
				best.push(candidate);
			} else if best.peek().is_some_and(|worst| candidate < *worst) {
				best.pop();
				best.push(candidate);
			}
		}

		let mut ranked = best.into_vec();
		ranked.sort();
		ranked
			.into_iter()
			.filter_map(|item| self.documents.get(item.index))
			.map(|document| document.hit.clone())
			.collect()
	}

	/// The nixpkgs these packages come from.
	#[must_use]
	pub fn source(&self) -> &PackageSource {
		&self.source
	}

	#[must_use]
	pub fn load(&self) -> CatalogLoad {
		self.load
	}

	/// How many packages the catalog holds.
	#[must_use]
	pub fn len(&self) -> usize {
		self.documents.len()
	}

	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.documents.is_empty()
	}

	/// The package at exactly `attr`.
	#[must_use]
	pub fn get(&self, attr: &str) -> Option<&SearchHit> {
		self.documents
			.iter()
			.map(|document| &document.hit)
			.find(|hit| hit.attr == attr)
	}

	/// Every attribute whose package name is `pname`.
	#[must_use]
	pub fn with_pname(&self, pname: &str) -> Vec<&SearchHit> {
		self.documents
			.iter()
			.map(|document| &document.hit)
			.filter(|hit| hit.pname == pname)
			.collect()
	}

	/// Packages that are not inside a package set such as `python3Packages`.
	pub fn top_level(&self) -> impl Iterator<Item = &SearchHit> {
		self.documents
			.iter()
			.map(|document| &document.hit)
			.filter(|hit| !hit.attr.contains('.'))
	}

	/// Whether the catalog still answers for `config_dir`. A channel the user
	/// chose stays valid; the lock's catalog does until the lock moves, and
	/// that of `<nixpkgs>` until it names something else.
	#[must_use]
	pub fn is_current_for(&self, config_dir: &Path) -> bool {
		self.is_current(config_dir, false)
	}

	/// [`Self::is_current_for`] before something is installed from it, which
	/// also notices any file of `<nixpkgs>` that was edited in place.
	#[must_use]
	pub fn installs_from(&self, config_dir: &Path) -> bool {
		self.is_current(config_dir, true)
	}

	fn is_current(&self, config_dir: &Path, thorough: bool) -> bool {
		match self.source.origin {
			Origin::Channel { .. } => true,
			Origin::SearchPath { .. } => self.source.search_path_is_current(thorough),
			Origin::Locked { .. } => PackageSource::locked(config_dir, &self.source.system)
				.is_ok_and(|source| source.same_packages(&self.source)),
		}
	}

	fn from_snapshot(snapshot: CatalogSnapshot, source: PackageSource, load: CatalogLoad) -> Self {
		Self {
			// The caller's source, because the same revision can be reached
			// through the lock and through a channel.
			source,
			load,
			documents: snapshot
				.hits
				.into_iter()
				.map(SearchDocument::from)
				.collect(),
		}
	}

	#[cfg(any(test, feature = "test-util"))]
	#[must_use]
	pub fn from_hits_for_test(source: PackageSource, hits: Vec<SearchHit>) -> Self {
		let load = CatalogLoad {
			cached: true,
			elapsed: Duration::ZERO,
		};
		Self::from_snapshot(
			CatalogSnapshot {
				format_version: CATALOG_FORMAT_VERSION,
				source: source.clone(),
				hits,
			},
			source,
			load,
		)
	}
}

/// Where the catalog of `source` is cached.
#[must_use]
pub fn catalog_path(cache_dir: &Path, source: &PackageSource) -> PathBuf {
	cache_dir
		.join("package-catalogs")
		.join(format!("{}.json", source.cache_key()))
}

fn load_snapshot(path: &Path, source: &PackageSource) -> Option<CatalogSnapshot> {
	let snapshot: CatalogSnapshot = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
	(snapshot.format_version == CATALOG_FORMAT_VERSION && snapshot.source.same_packages(source))
		.then_some(snapshot)
}

/// Drops the oldest catalogs, and the single file older releases kept.
fn prune_catalogs(cache_dir: &Path, keep: &Path) {
	let _ = fs::remove_file(cache_dir.join("package-catalog.json"));
	let Some(Ok(entries)) = keep.parent().map(fs::read_dir) else {
		return;
	};
	let mut catalogs: Vec<(SystemTime, PathBuf)> = entries
		.flatten()
		.map(|entry| entry.path())
		.filter(|path| path != keep && path.extension().is_some_and(|ext| ext == "json"))
		.filter_map(|path| Some((fs::metadata(&path).ok()?.modified().ok()?, path)))
		.collect();
	catalogs.sort_by_key(|catalog| std::cmp::Reverse(catalog.0));
	for (_, path) in catalogs.into_iter().skip(KEPT_CATALOGS - 1) {
		let _ = fs::remove_file(path);
	}
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct RankedIndex {
	relevance: Relevance,
	index: usize,
}

#[derive(Debug, Deserialize)]
struct RawHit {
	pname: String,
	version: String,
	#[serde(default)]
	description: String,
}

/// Runs `nix search` over the whole package set of `source`.
async fn run_nix_search(source: &PackageSource) -> Result<Vec<u8>> {
	let mut args = vec!["--quiet".to_owned()];
	args.extend(flake_args(&["search", "--json", "--system"]));
	args.extend([source.system.clone(), source.flake_ref.clone(), "^".into()]);
	let output = nix_cli::run(&args, MAX_CATALOG_OUTPUT_BYTES).await?;
	anyhow::ensure!(
		output.success,
		"nix search failed on {source}: {}",
		output.stderr
	);
	Ok(output.stdout)
}

fn save_snapshot(path: &Path, snapshot: &CatalogSnapshot) -> Result<()> {
	let parent = path
		.parent()
		.context("package catalog cache path has no parent")?;
	fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
	let bytes = serde_json::to_vec(snapshot).context("serializing package catalog")?;
	let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
	fs::write(&temporary, bytes).with_context(|| format!("writing {}", temporary.display()))?;
	fs::rename(&temporary, path)
		.with_context(|| format!("installing package catalog at {}", path.display()))?;
	Ok(())
}

/// Reads the catalog and checks that it describes `system`, so results are
/// never labelled with a platform nix did not evaluate.
fn parse_all_hits(input: &[u8], system: &str) -> Result<Vec<SearchHit>> {
	let raw: BTreeMap<String, RawHit> =
		serde_json::from_slice(input).context("parsing nixpkgs catalog JSON")?;
	if let Some(other) = raw.keys().find_map(|attr| {
		let mut segments = attr.split('.');
		matches!(segments.next(), Some("legacyPackages" | "packages"))
			.then(|| segments.next())
			.flatten()
			.filter(|found| *found != system)
	}) {
		anyhow::bail!("nix search answered for {other} instead of {system}");
	}
	Ok(raw
		.into_iter()
		.map(|(attr, raw)| SearchHit {
			attr: install_attr(&attr).to_string(),
			pname: raw.pname,
			version: raw.version,
			description: raw.description,
		})
		.collect())
}

fn ranking_term(query: &str) -> String {
	let query = query.trim();
	let query = query.strip_prefix('^').unwrap_or(query);
	query.strip_suffix('$').unwrap_or(query).to_lowercase()
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Relevance {
	tier: u8,
	position: usize,
	name_len: usize,
	name: String,
}

fn relevance_fields(attr: &str, pname: &str, description: &str, query: &str) -> Relevance {
	let names = [pname, attr];

	let (tier, position) = if query.is_empty() {
		(6, usize::MAX)
	} else if names.contains(&query) {
		(0, 0)
	} else if names.iter().any(|name| name.starts_with(query)) {
		(1, 0)
	} else if let Some(position) = names
		.iter()
		.filter_map(|name| token_position(name, query))
		.min()
	{
		(2, position)
	} else if let Some(position) = names.iter().filter_map(|name| name.find(query)).min() {
		(3, position)
	} else if let Some(position) = token_position(description, query) {
		(4, position)
	} else if let Some(position) = description.find(query) {
		(5, position)
	} else {
		(6, usize::MAX)
	};

	Relevance {
		tier,
		position,
		name_len: pname.chars().count(),
		name: pname.to_string(),
	}
}

fn token_position(haystack: &str, needle: &str) -> Option<usize> {
	haystack
		.match_indices(needle)
		.find_map(|(position, matched)| {
			let before = haystack[..position].chars().next_back();
			let after = haystack[position + matched.len()..].chars().next();
			let starts_token = before.is_none_or(|ch| !ch.is_alphanumeric());
			let ends_token = after.is_none_or(|ch| !ch.is_alphanumeric());
			(starts_token && ends_token).then_some(position)
		})
}

fn install_attr(full: &str) -> &str {
	let mut segments = full.splitn(3, '.');
	match (segments.next(), segments.next(), segments.next()) {
		(Some("legacyPackages" | "packages"), Some(_system), Some(attr)) => attr,
		_ => full,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn source() -> PackageSource {
		PackageSource::from_path_for_test(
			Path::new("/nix/store/x-source"),
			"sha256-x",
			"x86_64-linux",
		)
	}

	fn hit(pname: &str, description: &str) -> SearchHit {
		SearchHit {
			attr: pname.into(),
			pname: pname.into(),
			version: "1".into(),
			description: description.into(),
		}
	}

	fn names(hits: &[SearchHit]) -> Vec<&str> {
		hits.iter().map(|hit| hit.pname.as_str()).collect()
	}

	#[test]
	fn install_attr_strips_the_standard_flake_prefix() {
		assert_eq!(
			install_attr("legacyPackages.x86_64-linux.ripgrep"),
			"ripgrep"
		);
		assert_eq!(
			install_attr("legacyPackages.x86_64-linux.python312Packages.black"),
			"python312Packages.black"
		);
		assert_eq!(install_attr("packages.aarch64-darwin.ripgrep"), "ripgrep");
		assert_eq!(install_attr("firefox"), "firefox");
	}

	#[test]
	fn exact_and_name_matches_rank_before_description_matches() {
		let mut hits: Vec<SearchHit> = (0..MAX_SEARCH_RESULTS)
			.map(|index| hit(&format!("weak{index}"), "A tool written in Go"))
			.collect();
		hits.push(hit("air", "Live reload for Go apps"));
		hits.push(hit("go-tools", "Developer tools"));
		hits.push(hit("go", "Compiler"));
		let found = PackageCatalog::from_hits_for_test(source(), hits).search("go");

		assert_eq!(found.len(), MAX_SEARCH_RESULTS);
		assert_eq!(names(&found[..2]), ["go", "go-tools"]);
	}

	#[test]
	fn a_missing_description_is_empty() {
		let hits = parse_all_hits(
			br#"{"legacyPackages.x86_64-linux.ripgrep":{"pname":"ripgrep","version":"14.1.1"}}"#,
			"x86_64-linux",
		)
		.unwrap();
		assert_eq!(hits[0].attr, "ripgrep");
		assert_eq!(hits[0].description, "");
	}

	#[test]
	fn results_for_another_platform_are_refused() {
		let error = parse_all_hits(
			br#"{"legacyPackages.aarch64-linux.ripgrep":{"pname":"ripgrep","version":"1"}}"#,
			"x86_64-linux",
		)
		.unwrap_err();
		assert!(error.to_string().contains("aarch64-linux instead of"));
	}

	fn write_lock(dir: &Path, rev: &str) {
		fs::write(
			dir.join("flake.lock"),
			format!(
				r#"{{"root":"root","nodes":{{"root":{{"inputs":{{"nixpkgs":"n"}}}},"n":{{"locked":{{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"{rev}"}}}}}}}}"#
			),
		)
		.unwrap();
	}

	#[tokio::test]
	async fn each_revision_keeps_its_own_catalog_and_a_cached_one_needs_no_nix() {
		let base = tempfile::tempdir().unwrap();
		let cache = base.path().join("cache");
		for (rev, version) in [("first", "14.1.1"), ("second", "15.0.0")] {
			write_lock(base.path(), rev);
			let source = PackageSource::locked(base.path(), "x86_64-linux").unwrap();
			save_snapshot(
				&catalog_path(&cache, &source),
				&CatalogSnapshot {
					format_version: CATALOG_FORMAT_VERSION,
					source,
					hits: vec![SearchHit {
						version: version.into(),
						..hit("ripgrep", "Fast recursive search")
					}],
				},
			)
			.unwrap();
		}
		write_lock(base.path(), "first");
		let source = PackageSource::locked(base.path(), "x86_64-linux").unwrap();
		let catalog = PackageCatalog::load_or_build(&source, &cache)
			.await
			.unwrap();

		assert!(catalog.load().cached);
		assert_eq!(catalog.source().revision.as_deref(), Some("first"));
		assert_eq!(catalog.search("ripgrep")[0].version, "14.1.1");
		assert!(catalog.is_current_for(base.path()));
		write_lock(base.path(), "second");
		assert!(!catalog.is_current_for(base.path()));
	}

	#[test]
	fn old_catalogs_are_pruned() {
		let base = tempfile::tempdir().unwrap();
		let dir = base.path().join("package-catalogs");
		fs::create_dir_all(&dir).unwrap();
		fs::write(base.path().join("package-catalog.json"), "{}").unwrap();
		for index in 0..KEPT_CATALOGS + 3 {
			let path = dir.join(format!("{index}.json"));
			fs::write(&path, "{}").unwrap();
			fs::File::options()
				.write(true)
				.open(&path)
				.unwrap()
				.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64))
				.unwrap();
		}
		prune_catalogs(base.path(), &dir.join("0.json"));
		let mut left: Vec<String> = fs::read_dir(&dir)
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.collect();
		left.sort();
		assert_eq!(left, ["0.json", "4.json", "5.json", "6.json"]);
		assert!(!base.path().join("package-catalog.json").exists());
	}
}
