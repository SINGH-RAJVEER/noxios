//! Which package, and which of its outputs, provides an executable at the
//! nixpkgs the user locked.
//!
//! nixpkgs publishes `programs.sqlite` inside each channel release: a table of
//! executable, platform, and attribute, made from the binary cache. It names
//! no output and covers only what Hydra built, so an answer here is confirmed
//! at the locked revision: the candidate is evaluated, and each of its outputs
//! is looked up in the local store or in the binary cache's file listing.
//! What cannot be confirmed is reported as unconfirmed.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use noxios_settings_engine::flakes::{edit_distance, names_are_similar};
use noxios_settings_engine::nix_cli::{self, MAX_OUTPUT_BYTES, flake_args};
use noxios_settings_engine::package_status::{Output, package_status};
use noxios_settings_engine::source::{PackageSource, short};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::http;
use crate::report_view::{Question, ReportView, Step};

/// Candidates confirmed per question. `programs.sqlite` lists every package
/// that ships a file of that name, which for `gcc` is hundreds.
const MAX_CONFIRMED: usize = 6;
/// Other names suggested when nothing provides the one asked for.
const MAX_SIMILAR: usize = 8;
/// Enough for a decade of one release series' pages.
const MAX_LISTING_PAGES: usize = 40;

/// Where release files come from. Overridable, so tests and mirrors can serve
/// their own.
#[derive(Debug, Clone)]
pub struct ReleaseHosts {
	/// An S3-compatible bucket listing.
	pub listing: String,
	/// The host the release files are downloaded from.
	pub files: String,
}

impl ReleaseHosts {
	#[must_use]
	pub fn from_env() -> Self {
		let read = |name: &str, default: &str| {
			std::env::var(name)
				.ok()
				.filter(|value| !value.is_empty())
				.unwrap_or_else(|| default.to_owned())
				.trim_end_matches('/')
				.to_owned()
		};
		Self {
			listing: read(
				"NOXIOS_SETTINGS_RELEASE_LISTING",
				"https://nix-releases.s3.amazonaws.com",
			),
			files: read(
				"NOXIOS_SETTINGS_RELEASE_FILES",
				"https://releases.nixos.org",
			),
		}
	}
}

/// What an index on disk was made from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IndexInfo {
	/// The nixpkgs revision of the release, as the release itself records it.
	pub revision: String,
	/// The release name, or `bundled` for an index inside the locked source.
	pub release: String,
	/// Rows and packages for each platform the index covers.
	pub coverage: Vec<Coverage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
	pub system: String,
	pub executables: u64,
	pub packages: u64,
}

/// An executable index of one nixpkgs release.
#[derive(Debug, Clone)]
pub struct FileIndex {
	pub info: IndexInfo,
	database: PathBuf,
}

/// Where a confirmed output's file listing came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", tag = "from")]
pub enum Evidence {
	LocalStore,
	BinaryCache { url: String },
}

/// One package that may provide the executable.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Match {
	pub attr: String,
	pub version: Option<String>,
	/// The outputs that contain the executable. Empty when none could be
	/// checked, or when none has it.
	pub outputs: Vec<ProvidingOutput>,
	/// Outputs whose files could not be read, so the answer stays open.
	pub unchecked: Vec<String>,
	/// Whether the files of at least one output were read.
	pub examined: bool,
	/// Whether the locked nixpkgs has the attribute the index names.
	pub exists: bool,
	/// Set when the package is not in the locked nixpkgs or cannot be used.
	pub concerns: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvidingOutput {
	pub name: String,
	pub path: String,
	/// Whether installing the package installs this output.
	pub installed: bool,
	pub evidence: Evidence,
}

/// The answer for one executable.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Answer {
	pub executable: String,
	pub source: PackageSource,
	pub index: IndexInfo,
	/// Whether the index describes exactly the locked revision.
	pub exact: bool,
	pub matches: Vec<Match>,
	/// Attributes the index also names, not confirmed.
	pub others: Vec<String>,
}

impl FileIndex {
	/// Opens the index cached for `source`, when there is one.
	#[must_use]
	pub fn cached(source: &PackageSource, cache_dir: &Path) -> Option<Self> {
		let dir = index_dir(cache_dir, source);
		let info = serde_json::from_slice(&fs::read(dir.join("index.json")).ok()?).ok()?;
		let database = dir.join("programs.sqlite");
		database.is_file().then_some(Self { info, database })
	}

	/// Finds and stores the index that belongs to `source`: the one inside the
	/// locked source, or the one in the channel release of the same revision.
	/// `channel` accepts a release of another revision instead, which every
	/// answer then says.
	pub async fn update(
		source: &PackageSource,
		cache_dir: &Path,
		hosts: &ReleaseHosts,
		channel: Option<&str>,
	) -> Result<Self> {
		let (release, tree) = match channel {
			Some(name) => release_for(hosts, name, None).await?,
			None => match bundled(source).await? {
				Some(tree) => ("bundled".to_owned(), tree),
				None => matching_release(hosts, source).await?,
			},
		};
		let database = store_file(&tree, "programs.sqlite")
			.await?
			.with_context(|| format!("release {release} has no programs.sqlite"))?;
		let revision = store_file(&tree, ".git-revision")
			.await?
			.map(|raw| String::from_utf8_lossy(&raw).trim().to_owned())
			.filter(|raw| !raw.is_empty())
			.or_else(|| (release == "bundled").then(|| source.label().to_owned()))
			.with_context(|| format!("release {release} does not record its revision"))?;
		if channel.is_none() && release != "bundled" {
			anyhow::ensure!(
				source.revision.as_deref() == Some(&revision),
				"release {release} records revision {revision}, not the locked one"
			);
		}

		let dir = index_dir(cache_dir, source);
		let parent = dir.parent().context("the index cache has no parent")?;
		fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
		let staging = tempfile::tempdir_in(parent).context("creating the index directory")?;
		let staged = staging.path().join("programs.sqlite");
		fs::write(&staged, database).context("writing the executable index")?;
		let info = IndexInfo {
			revision,
			release,
			coverage: coverage(&open(&staged)?)?,
		};
		fs::write(
			staging.path().join("index.json"),
			serde_json::to_vec_pretty(&info)?,
		)?;
		if dir.exists() {
			fs::remove_dir_all(&dir).with_context(|| format!("replacing {}", dir.display()))?;
		}
		let staging = staging.keep();
		fs::rename(&staging, &dir).with_context(|| format!("installing {}", dir.display()))?;
		Ok(Self {
			info,
			database: dir.join("programs.sqlite"),
		})
	}

	/// Whether this index describes the packages of `source`.
	#[must_use]
	pub fn matches(&self, source: &PackageSource) -> bool {
		self.info.revision == source.label()
	}

	/// Whether the index has any executable for `system`.
	#[must_use]
	pub fn covers(&self, system: &str) -> bool {
		self.info
			.coverage
			.iter()
			.any(|coverage| coverage.system == system)
	}

	/// Attributes that ship `bin/<executable>` on `system`, best first.
	pub fn packages(&self, executable: &str, system: &str) -> Result<Vec<String>> {
		let database = open(&self.database)?;
		let mut query = database
			.prepare("select distinct package from Programs where name = ?1 and system = ?2")
			.context("reading the executable index")?;
		let mut packages: Vec<String> = query
			.query_map([executable, system], |row| row.get(0))
			.context("reading the executable index")?
			.collect::<rusqlite::Result<_>>()
			.context("reading the executable index")?;
		packages.sort_by_key(|attr| rank(attr, executable));
		Ok(packages)
	}

	/// Executables close to `executable`, for a name the index does not have.
	pub fn similar(&self, executable: &str, system: &str) -> Result<Vec<String>> {
		let database = open(&self.database)?;
		let mut query = database
			.prepare("select distinct name from Programs where system = ?1")
			.context("reading the executable index")?;
		let names = query
			.query_map([system], |row| row.get::<_, String>(0))
			.context("reading the executable index")?
			.collect::<rusqlite::Result<Vec<_>>>()
			.context("reading the executable index")?;
		// Misspellings first, then names that contain it.
		let mut ranked: Vec<(usize, String)> = names
			.into_iter()
			.filter(|name| name != executable)
			.filter_map(|name| {
				if names_are_similar(executable, &name) || is_swapped(executable, &name) {
					Some((edit_distance(executable, &name), name))
				} else {
					(executable.len() > 2 && name.contains(executable))
						.then(|| (executable.len() + name.len(), name))
				}
			})
			.collect();
		ranked.sort();
		Ok(ranked
			.into_iter()
			.take(MAX_SIMILAR)
			.map(|(_, name)| name)
			.collect())
	}

	/// Answers which packages provide `executable` at `source`, naming the
	/// outputs that contain it.
	pub async fn provides(&self, source: &PackageSource, executable: &str) -> Result<Answer> {
		anyhow::ensure!(
			!executable.is_empty() && !executable.contains('/'),
			"name an executable, such as `dig`"
		);
		anyhow::ensure!(
			self.covers(&source.system),
			"the index of {} covers {}, not {}",
			self.info.release,
			self.systems(),
			source.system
		);
		let packages = self.packages(executable, &source.system)?;
		let listings = Listings::new().await?;
		let mut matches = Vec::new();
		for attr in packages.iter().take(MAX_CONFIRMED) {
			matches.push(confirm(source, attr, executable, &listings).await?);
		}
		// A confirmed provider outranks a candidate whose files say otherwise.
		matches.sort_by_key(|item| (item.outputs.is_empty(), !item.concerns.is_empty()));
		Ok(Answer {
			executable: executable.into(),
			exact: self.matches(source),
			source: source.clone(),
			index: self.info.clone(),
			others: packages.into_iter().skip(MAX_CONFIRMED).collect(),
			matches,
		})
	}

	fn systems(&self) -> String {
		let systems: Vec<&str> = self
			.info
			.coverage
			.iter()
			.map(|coverage| coverage.system.as_str())
			.collect();
		if systems.is_empty() {
			"no platform".into()
		} else {
			systems.join(", ")
		}
	}

	/// One line on what the index covers.
	#[must_use]
	pub fn describe(&self, source: &PackageSource) -> String {
		let coverage = self
			.info
			.coverage
			.iter()
			.find(|coverage| coverage.system == source.system)
			.map_or_else(
				|| format!("nothing for {}", source.system),
				|coverage| {
					format!(
						"{} executables of {} packages for {}",
						coverage.executables, coverage.packages, coverage.system
					)
				},
			);
		format!(
			"{} at nixpkgs {}: {coverage}",
			self.info.release,
			short(&self.info.revision)
		)
	}
}

impl Answer {
	#[must_use]
	pub fn view(&self) -> ReportView {
		let confirmed = self.matches.iter().any(|item| !item.outputs.is_empty());
		let mut view = ReportView::new(if confirmed {
			format!("Packages that provide {}", self.executable)
		} else if self.matches.is_empty() {
			format!("No indexed package provides {}", self.executable)
		} else {
			format!("No package is confirmed to provide {}", self.executable)
		});
		// Confirmed packages first, then open answers, then the index's errors.
		let mut items: Vec<&Match> = self.matches.iter().collect();
		items.sort_by_key(|item| (item.outputs.is_empty(), item.unchecked.is_empty()));
		for item in items {
			let mut lines = Vec::new();
			for output in &item.outputs {
				let evidence = match &output.evidence {
					Evidence::LocalStore => "in the local store".to_owned(),
					Evidence::BinaryCache { url } => format!("listed by {url}"),
				};
				let installed = if output.installed {
					"installed with the package".to_owned()
				} else {
					format!(
						"not installed by default; use {}.{}",
						item.attr, output.name
					)
				};
				lines.push(format!(
					"output {}: bin/{}, {evidence}, {installed}",
					output.name, self.executable
				));
			}
			let verdict = if !item.outputs.is_empty() {
				""
			} else if !item.exists {
				lines.push(format!(
					"the index lists it, but this nixpkgs has no attribute {}",
					item.attr
				));
				": not in this nixpkgs"
			} else if item.unchecked.is_empty() && item.examined {
				lines.push(format!(
					"the index lists it, but no output has an executable bin/{} at this revision",
					self.executable
				));
				": does not provide it"
			} else if item.unchecked.is_empty() {
				lines.push(
					"the index lists it, but it has no output here whose files could be read"
						.into(),
				);
				": not confirmed"
			} else {
				lines.push(format!(
					"the files of {} are neither here nor in a binary cache",
					item.unchecked.join(", ")
				));
				": not confirmed"
			};
			if item.exists {
				lines.extend(item.concerns.iter().cloned());
			}
			let name = match &item.version {
				Some(version) => format!("{} {version}", item.attr),
				None => item.attr.clone(),
			};
			view.section(&format!("{name}{verdict}"), lines);
			view.action(
				format!("Details of {}", item.attr),
				Step::Ask(Question::Status(item.attr.clone())),
			);
		}
		if !self.others.is_empty() {
			let shown: Vec<&str> = self.others.iter().take(12).map(String::as_str).collect();
			let more = self.others.len() - shown.len();
			let mut line = shown.join(", ");
			if more > 0 {
				line.push_str(&format!(", and {more} more"));
			}
			view.section("Also indexed, not confirmed", vec![line]);
		}
		let mut about = vec![format!("packages from {}", self.source)];
		// A source without a revision is named by its hash, which stays whole.
		let revision = &self.index.revision;
		let revision = if revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()) {
			short(revision)
		} else {
			revision
		};
		about.push(format!(
			"index from {} at nixpkgs {revision}",
			self.index.release
		));
		if !self.exact {
			about.push(
				"the index is from another revision, so a package added or renamed since may be missing".into(),
			);
		}
		about.push(
			"covers executables in bin of packages Hydra built; other files and local packages are not indexed".into(),
		);
		view.section("Answered from", about);
		view
	}
}

/// Checks which outputs of `attr` hold `bin/<executable>` at `source`.
async fn confirm(
	source: &PackageSource,
	attr: &str,
	executable: &str,
	listings: &Listings,
) -> Result<Match> {
	let status = package_status(source, attr).await?;
	let mut outputs = Vec::new();
	let mut unchecked = Vec::new();
	let mut examined = false;
	for output in &status.outputs {
		match listings.has_executable(output, executable).await? {
			Some((true, evidence)) => {
				examined = true;
				outputs.push(ProvidingOutput {
					name: output.name.clone(),
					path: output.path.clone().unwrap_or_default(),
					installed: output.installed,
					evidence,
				});
			}
			Some((false, _)) => examined = true,
			None => unchecked.push(output.name.clone()),
		}
	}
	Ok(Match {
		attr: attr.into(),
		version: status.version.clone(),
		outputs,
		unchecked,
		examined,
		exists: status.exists,
		concerns: status.concerns(),
	})
}

/// Reads the files of store paths, locally or from the configured caches.
pub struct Listings {
	client: reqwest::Client,
	caches: Vec<String>,
}

impl Listings {
	/// Uses the substituters nix itself would, so a private cache works too.
	pub async fn new() -> Result<Self> {
		let mut args = flake_args(&["config", "show", "substituters"]);
		args.shrink_to_fit();
		let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
		let caches = if output.success {
			String::from_utf8_lossy(&output.stdout)
				.split_whitespace()
				.filter(|url| url.starts_with("http://") || url.starts_with("https://"))
				// Drop store settings such as `?priority=10`.
				.map(|url| {
					url.split('?')
						.next()
						.unwrap_or(url)
						.trim_end_matches('/')
						.to_owned()
				})
				.collect()
		} else {
			Vec::new()
		};
		Ok(Self {
			client: http::client()?,
			caches,
		})
	}

	/// Whether `output` has the executable, and how that was found out.
	/// `None` when its files cannot be read anywhere.
	async fn has_executable(
		&self,
		output: &Output,
		executable: &str,
	) -> Result<Option<(bool, Evidence)>> {
		let Some(path) = &output.path else {
			return Ok(None);
		};
		if Path::new(path).exists() {
			let file = Path::new(path).join("bin").join(executable);
			let found = crate::providers::is_executable(&file);
			return Ok(Some((found, Evidence::LocalStore)));
		}
		let Some(listing) = self.listing(path).await? else {
			return Ok(None);
		};
		Ok(listed(&listing.1, executable)
			.map(|found| (found, Evidence::BinaryCache { url: listing.0 })))
	}

	/// Whether a cache can serve `path` without building it.
	pub async fn is_cached(&self, path: &str) -> Result<bool> {
		let Some(hash) = store_hash(path) else {
			return Ok(false);
		};
		for cache in &self.caches {
			if http::get(&self.client, &format!("{cache}/{hash}.narinfo"))
				.await?
				.is_some()
			{
				return Ok(true);
			}
		}
		Ok(false)
	}

	async fn listing(&self, path: &str) -> Result<Option<(String, serde_json::Value)>> {
		let Some(hash) = store_hash(path) else {
			return Ok(None);
		};
		for cache in &self.caches {
			let url = format!("{cache}/{hash}.ls");
			let Some(body) = http::get(&self.client, &url).await? else {
				continue;
			};
			let listing = serde_json::from_slice(&body)
				.with_context(|| format!("reading the file listing {url}"))?;
			return Ok(Some((cache.clone(), listing)));
		}
		Ok(None)
	}
}

/// Whether a cache's file listing has `bin/executable`. `None` when `bin` is
/// a link, whose target the listing does not show.
fn listed(listing: &serde_json::Value, executable: &str) -> Option<bool> {
	let bin = &listing["root"]["entries"]["bin"];
	match bin["type"].as_str() {
		None => Some(false),
		// A listing does not follow links, and nixpkgs links many executables.
		Some("directory") => Some(
			bin["entries"]
				.get(executable)
				.is_some_and(|entry| entry["type"] != "regular" || entry["executable"] == true),
		),
		Some(_) => None,
	}
}

fn store_hash(path: &str) -> Option<&str> {
	Path::new(path).file_name()?.to_str()?.split('-').next()
}

/// Short and exact names first; nixpkgs test and bootstrap sets last.
fn rank(attr: &str, executable: &str) -> (u8, bool, usize, usize, String) {
	let last = attr.rsplit('.').next().unwrap_or(attr);
	let internal = if attr
		.split('.')
		.any(|part| matches!(part, "tests" | "pkgsRocm") || part.contains("ootstrap"))
	{
		2
	} else {
		u8::from(attr.contains("nwrapped"))
	};
	(
		internal,
		last != executable,
		attr.matches('.').count(),
		attr.len(),
		attr.to_owned(),
	)
}

fn index_dir(cache_dir: &Path, source: &PackageSource) -> PathBuf {
	// One database covers every platform of a release.
	let revision: String = source
		.label()
		.chars()
		.map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
		.collect();
	cache_dir.join("executable-indexes").join(revision)
}

/// The same letters in another order. Names this short differ by one edit from
/// too many others for that to be a hint.
fn is_swapped(a: &str, b: &str) -> bool {
	a.len() == b.len() && a.len() <= 3 && edit_distance(a, b) == 1 && {
		let sorted = |name: &str| {
			let mut bytes = name.as_bytes().to_vec();
			bytes.sort_unstable();
			bytes
		};
		sorted(a) == sorted(b)
	}
}

fn open(database: &Path) -> Result<Connection> {
	Connection::open_with_flags(
		database,
		OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
	)
	.with_context(|| format!("opening {}", database.display()))
}

fn coverage(database: &Connection) -> Result<Vec<Coverage>> {
	let mut query = database
		.prepare(
			"select system, count(distinct name), count(distinct package) from Programs group by system order by system",
		)
		.context("the release's programs.sqlite has an unexpected layout")?;
	query
		.query_map([], |row| {
			Ok(Coverage {
				system: row.get(0)?,
				executables: row.get::<_, i64>(1)?.unsigned_abs(),
				packages: row.get::<_, i64>(2)?.unsigned_abs(),
			})
		})?
		.collect::<rusqlite::Result<_>>()
		.context("reading what the executable index covers")
}

/// The locked source itself, when it is a channel release that ships its own
/// index. Git checkouts of nixpkgs do not.
async fn bundled(source: &PackageSource) -> Result<Option<String>> {
	if source.as_locked_nixpkgs().is_some() {
		return Ok(None);
	}
	let tree = prefetch(&source.flake_ref).await?;
	Ok(store_file(&tree, "programs.sqlite").await?.map(|_| tree))
}

/// Fetches a source tree into the store and returns its path there.
async fn prefetch(reference: &str) -> Result<String> {
	let mut args = flake_args(&["flake", "prefetch", "--json"]);
	args.push(reference.to_owned());
	let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
	anyhow::ensure!(
		output.success,
		"fetching {reference} failed: {}",
		nix_cli::error_line(&output.stderr)
	);
	let fetched: serde_json::Value =
		serde_json::from_slice(&output.stdout).context("reading the fetch result")?;
	fetched["storePath"]
		.as_str()
		.map(str::to_owned)
		.context("the fetch result has no store path")
}

/// Reads one file of a store path through nix, so any store location works.
async fn store_file(tree: &str, name: &str) -> Result<Option<Vec<u8>>> {
	let listed = nix_cli::run(&flake_args(&["store", "ls", tree]), MAX_OUTPUT_BYTES).await?;
	anyhow::ensure!(
		listed.success,
		"listing {tree} failed: {}",
		nix_cli::error_line(&listed.stderr)
	);
	let listed = String::from_utf8_lossy(&listed.stdout);
	if !listed
		.lines()
		.any(|line| line.trim_start_matches("./") == name)
	{
		return Ok(None);
	}
	let output = nix_cli::run(
		&flake_args(&["store", "cat", &format!("{tree}/{name}")]),
		512 * 1024 * 1024,
	)
	.await?;
	anyhow::ensure!(
		output.success,
		"reading {name} from {tree} failed: {}",
		nix_cli::error_line(&output.stderr)
	);
	Ok(Some(output.stdout))
}

/// The channel release built from exactly the locked revision.
async fn matching_release(
	hosts: &ReleaseHosts,
	source: &PackageSource,
) -> Result<(String, String)> {
	let revision = source.revision.as_deref().context(
		"the locked nixpkgs records no revision, so no release can be matched to it; name a channel to index instead",
	)?;
	let version = series(source).await?;
	let mut tried = Vec::new();
	for channel in [
		"nixos-unstable".to_owned(),
		format!("nixos-{version}"),
		"nixos-unstable-small".to_owned(),
		format!("nixos-{version}-small"),
	] {
		match release_for(hosts, &channel, Some((&version, revision))).await {
			Ok(found) => return Ok(found),
			Err(error) if error.is::<NoRelease>() => tried.push(channel),
			Err(error) => return Err(error),
		}
	}
	bail!(
		"no channel release was made from nixpkgs {} (looked in {}), so there is no index for it. Index a channel release instead with --from, which answers for that release's revision",
		short(revision),
		tried.join(", ")
	)
}

/// The nixpkgs release series, such as `26.11`.
async fn series(source: &PackageSource) -> Result<String> {
	let expr = format!(
		"let file = {} + \"/lib/.version\"; in builtins.head (builtins.match \"([0-9]+[.][0-9]+).*\" (builtins.readFile file))",
		source.tree_expr()
	);
	nix_cli::eval_json(&expr)
		.await?
		.as_str()
		.map(str::to_owned)
		.context("the locked nixpkgs has no release version")
}

/// No release in a channel matches.
#[derive(Debug, thiserror::Error)]
#[error("channel {0} has no matching release")]
struct NoRelease(String);

/// Finds a release of `channel`: the one of `wanted`'s revision, or else the
/// newest. Returns its name and its unpacked source.
async fn release_for(
	hosts: &ReleaseHosts,
	channel: &str,
	wanted: Option<(&str, &str)>,
) -> Result<(String, String)> {
	let client = http::client()?;
	let (family, series) = channel.split_once('-').with_context(|| {
		format!("`{channel}` is not a NixOS channel name such as nixos-unstable")
	})?;
	anyhow::ensure!(
		matches!(family, "nixos" | "nixpkgs"),
		"`{channel}` is not a NixOS channel name such as nixos-unstable"
	);
	let directory = if family == "nixpkgs" {
		"nixpkgs/".to_owned()
	} else {
		format!("nixos/{series}/")
	};
	// Release names start with the series, so a known one skips old pages.
	let prefix = match wanted {
		Some((version, _)) => format!("{directory}{family}-{version}"),
		None => format!("{directory}{family}-"),
	};
	let mut newest: Option<(u64, String)> = None;
	let mut marker = String::new();
	for _ in 0..MAX_LISTING_PAGES {
		let url = reqwest::Url::parse_with_params(
			&format!("{}/", hosts.listing),
			[("delimiter", "/"), ("prefix", &prefix), ("marker", &marker)],
		)
		.context("building the release listing address")?;
		let body = http::get(&client, url.as_str())
			.await?
			.with_context(|| format!("{} has no release listing", hosts.listing))?;
		let body = String::from_utf8_lossy(&body);
		for release in tag_values(&body, "Prefix").filter(|name| name.len() > prefix.len()) {
			let name = release.trim_end_matches('/');
			let short_rev = name.rsplit('.').next().unwrap_or_default();
			match wanted {
				Some((_, revision)) => {
					if short_rev.len() >= 7 && revision.starts_with(short_rev) {
						return fetch_release(hosts, name).await;
					}
				}
				None => {
					let order = release_order(name);
					if newest.as_ref().is_none_or(|(best, _)| order > *best) {
						newest = Some((order, name.to_owned()));
					}
				}
			}
		}
		if tag_values(&body, "IsTruncated").next() != Some("true") {
			break;
		}
		match tag_values(&body, "NextMarker").next() {
			Some(next) if next != marker => marker = next.to_owned(),
			_ => break,
		}
	}
	match newest {
		Some((_, name)) => fetch_release(hosts, &name).await,
		None => Err(NoRelease(channel.into()).into()),
	}
}

/// Release numbers count commits, so the largest is the newest:
/// `nixos-26.11pre1079315.e94cb152ed51` and `nixos-25.11.1234.0123456789ab`.
fn release_order(name: &str) -> u64 {
	let name = name.rsplit('/').next().unwrap_or(name);
	let number = name
		.rsplit('.')
		.nth(1)
		.map(|part| part.rsplit("pre").next().unwrap_or(part))
		.unwrap_or_default();
	let series: u64 = name
		.chars()
		.filter(char::is_ascii_digit)
		.take(4)
		.collect::<String>()
		.parse()
		.unwrap_or_default();
	series
		.saturating_mul(1_000_000_000)
		.saturating_add(number.parse().unwrap_or_default())
}

async fn fetch_release(hosts: &ReleaseHosts, name: &str) -> Result<(String, String)> {
	let tree = prefetch(&format!("tarball+{}/{name}/nixexprs.tar.xz", hosts.files)).await?;
	let release = name.rsplit('/').next().unwrap_or(name).to_owned();
	Ok((release, tree))
}

/// The text of every `<tag>` in an S3 listing. Release names need no XML
/// unescaping.
fn tag_values<'a>(body: &'a str, tag: &str) -> impl Iterator<Item = &'a str> {
	let open = format!("<{tag}>");
	body.split('<')
		.scan((), move |(), part| Some((part, open.clone())))
		.filter_map(|(part, open)| part.strip_prefix(open.get(1..)?))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn release_names_sort_by_series_and_commit_count() {
		let order = |name: &str| release_order(name);
		assert!(
			order("nixos/unstable/nixos-26.11pre1079315.e94cb152ed51")
				> order("nixos/unstable/nixos-26.11pre999999.0123456789ab")
		);
		assert!(order("nixos-26.11pre1.e94cb152ed51") > order("nixos-26.05pre999999.0123456789ab"));
		assert!(order("nixos-25.11.200.0123456789ab") > order("nixos-25.11.99.0123456789ab"));
	}

	#[test]
	fn a_linked_bin_in_a_file_listing_is_left_open() {
		let listing = |bin: serde_json::Value| serde_json::json!({ "root": { "type": "directory", "entries": { "bin": bin } } });
		let directory = listing(
			serde_json::json!({ "type": "directory", "entries": { "dig": { "type": "regular", "executable": true }, "notes": { "type": "regular" } } }),
		);
		assert_eq!(listed(&directory, "dig"), Some(true));
		assert_eq!(listed(&directory, "host"), Some(false));
		assert_eq!(listed(&directory, "notes"), Some(false));
		let link = listing(serde_json::json!({ "type": "symlink", "target": "../libexec" }));
		assert_eq!(listed(&link, "dig"), None);
		assert_eq!(
			listed(
				&serde_json::json!({ "root": { "type": "directory", "entries": {} } }),
				"dig"
			),
			Some(false)
		);
	}

	#[test]
	fn listings_are_read_without_an_xml_parser() {
		let body = "<ListBucketResult><Prefix>nixos/unstable/nixos-26.11</Prefix><IsTruncated>false</IsTruncated><CommonPrefixes><Prefix>nixos/unstable/nixos-26.11pre1.e94cb152ed51/</Prefix></CommonPrefixes></ListBucketResult>";
		assert_eq!(
			tag_values(body, "Prefix").collect::<Vec<_>>(),
			[
				"nixos/unstable/nixos-26.11",
				"nixos/unstable/nixos-26.11pre1.e94cb152ed51/"
			]
		);
		assert_eq!(tag_values(body, "IsTruncated").next(), Some("false"));
	}

	#[test]
	fn exact_top_level_names_outrank_nested_and_test_packages() {
		let mut attrs = vec![
			"tests.stdenv.gcc",
			"gcc-unwrapped",
			"python3Packages.gcc",
			"gcc13",
			"gcc",
		];
		attrs.sort_by_key(|attr| rank(attr, "gcc"));
		assert_eq!(
			attrs,
			[
				"gcc",
				"python3Packages.gcc",
				"gcc13",
				"gcc-unwrapped",
				"tests.stdenv.gcc"
			]
		);
	}
}
