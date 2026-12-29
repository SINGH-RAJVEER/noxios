//! Which nixpkgs a package question is answered from.
//!
//! Search, executable lookup, package status, and version choice all start
//! here, so one flake lock gives one answer. A source is the nixpkgs the
//! user's `flake.lock` pins, the `<nixpkgs>` a configuration without a flake
//! is built with, or a channel the user named; nothing in this module turns
//! the first two into the third.

use std::fmt;
use std::path::{Path, PathBuf};

use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::nix_cli::{self, MAX_OUTPUT_BYTES, flake_args, nix_string};
use crate::preflight::LockedNixpkgs;

/// Where a source came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Origin {
	/// The flake lock of the user's configuration, through this root input.
	Locked { input: String },
	/// A channel or flake reference the user asked for by name, resolved to
	/// the revision it had at that moment.
	Channel { name: String },
	/// `<nixpkgs>` from `NIX_PATH`, which a configuration without a flake is
	/// built with, at the store path it named.
	SearchPath { path: String },
}

/// One immutable nixpkgs, and the platform its packages are evaluated for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageSource {
	pub origin: Origin,
	/// An immutable flake reference.
	pub flake_ref: String,
	/// The Git revision. Absent for sources that record none, such as a
	/// store path.
	pub revision: Option<String>,
	pub nar_hash: Option<String>,
	pub system: String,
	/// The locked attributes, as `builtins.fetchTree` takes them.
	locked: Value,
	/// What `<nixpkgs>` named when this was read.
	#[serde(skip)]
	named: Named,
}

/// How to notice cheaply that `<nixpkgs>` moved. Not part of what a source
/// is, so two sources are equal without it.
#[derive(Debug, Clone, Default)]
struct Named(Option<Box<Seen>>);

#[derive(Debug, Clone)]
struct Seen {
	/// What `NIX_PATH` said, which can be a link.
	named: PathBuf,
	stamps: Vec<Option<SystemTime>>,
	contents: Option<u64>,
}

impl Seen {
	fn new(named: PathBuf, tree: &Path) -> Self {
		Self {
			named,
			stamps: stamps(tree),
			contents: contents(tree),
		}
	}
}

impl PartialEq for Named {
	fn eq(&self, _: &Self) -> bool {
		true
	}
}

impl Eq for Named {}

/// Files that change when a channel or checkout is updated.
fn stamps(tree: &Path) -> Vec<Option<SystemTime>> {
	[
		"",
		".git-revision",
		".git/HEAD",
		".git/index",
		"default.nix",
		"flake.nix",
		"pkgs/top-level/all-packages.nix",
	]
	.iter()
	.map(|name| std::fs::metadata(tree.join(name)).ok()?.modified().ok())
	.collect()
}

/// Changes when any file of a channel or checkout does, also one that is
/// rewritten in place: every file's time and size, by name. Paths in the
/// store never change, so their files are not read.
fn contents(tree: &Path) -> Option<u64> {
	use std::hash::{DefaultHasher, Hash as _, Hasher as _};
	use std::os::unix::fs::MetadataExt as _;

	let store = std::env::var_os("NIX_STORE_DIR")
		.map_or_else(|| PathBuf::from("/nix/store"), PathBuf::from);
	if tree.starts_with(std::fs::canonicalize(&store).unwrap_or(store)) {
		return tree.exists().then_some(0);
	}
	// Directories are read in any order, so the files are added up.
	let mut sum = 0_u64;
	let mut pending = vec![tree.to_path_buf()];
	while let Some(dir) = pending.pop() {
		for entry in std::fs::read_dir(&dir).ok()? {
			let entry = entry.ok()?;
			// Git's own files are no part of the packages.
			if entry.file_name() == ".git" {
				continue;
			}
			let file = entry.metadata().ok()?;
			let path = entry.path();
			let mut hash = DefaultHasher::new();
			path.hash(&mut hash);
			(file.mode(), file.size(), file.mtime(), file.mtime_nsec()).hash(&mut hash);
			sum = sum.wrapping_add(hash.finish());
			if file.is_dir() {
				pending.push(path);
			}
		}
	}
	Some(sum)
}

impl fmt::Display for PackageSource {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		match (&self.revision, &self.nar_hash) {
			(Some(revision), _) => write!(formatter, "nixpkgs {}", short(revision))?,
			(None, Some(hash)) => write!(formatter, "nixpkgs of unknown revision ({hash})")?,
			(None, None) => formatter.write_str("nixpkgs of unknown revision")?,
		}
		match &self.origin {
			Origin::Locked { input } => write!(formatter, " locked by input {input}")?,
			// A flake reference names itself; anything else is a channel.
			Origin::Channel { name } if name.contains(':') => {
				formatter.write_str(", which you named")?;
			}
			Origin::Channel { name } => write!(formatter, " from channel {name}")?,
			Origin::SearchPath { path } => write!(formatter, " from <nixpkgs> ({path})")?,
		}
		write!(formatter, ", for {}", self.system)
	}
}

/// The first 12 characters of a revision, as nixpkgs release names use.
#[must_use]
pub fn short(revision: &str) -> &str {
	revision.get(..12).unwrap_or(revision)
}

impl PackageSource {
	/// The nixpkgs `config_dir/flake.lock` pins.
	pub fn locked(config_dir: &Path, system: &str) -> Result<Self> {
		let path = config_dir.join("flake.lock");
		let lock = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
		Self::from_lock(&lock, system)
			.with_context(|| format!("finding the locked nixpkgs in {}", path.display()))
	}

	/// Reads the root flake's `nixpkgs` input, through any `follows`.
	pub fn from_lock(lock: &[u8], system: &str) -> Result<Self> {
		let lock: Value = serde_json::from_slice(lock).context("parsing the lock file")?;
		let node = lock_input(&lock, "nixpkgs")?;
		let locked = lock["nodes"][&node]
			.get("locked")
			.with_context(|| format!("input node `{node}` is not locked"))?;
		Self::from_locked_attrs(
			Origin::Locked {
				input: "nixpkgs".into(),
			},
			locked,
			system,
		)
	}

	/// The nixpkgs `<nixpkgs>` names now, which `nixos-rebuild` builds a
	/// configuration without a flake with. Channels record their revision in
	/// `.git-revision`.
	pub async fn search_path(system: &str) -> Result<Self> {
		let mut args = flake_args(&["eval", "--impure", "--raw", "--expr"]);
		args.push("toString <nixpkgs>".into());
		let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"<nixpkgs> is not set: {}",
			nix_cli::error_line(&output.stderr)
		);
		let named = String::from_utf8_lossy(&output.stdout).trim().to_owned();
		let path = std::fs::canonicalize(&named)
			.with_context(|| format!("<nixpkgs> names {named}, which cannot be read"))?;
		let path = path
			.to_str()
			.context("<nixpkgs> is not a UTF-8 path")?
			.to_owned();
		let seen = Seen::new(named.into(), Path::new(&path));
		let shown = path.clone();
		// Git's own files are not packages. A checkout is read through a copy
		// without them, so fetching or committing neither copies hundreds of
		// megabytes nor evaluates everything again.
		let path = if Path::new(&path).join(".git").exists() {
			let mut args = flake_args(&["eval", "--impure", "--raw", "--expr"]);
			args.push(format!(
				"\"${{builtins.path {{ path = /. + {}; name = \"source\"; filter = path: type: baseNameOf path != \".git\"; }}}}\"",
				nix_string(&path)
			));
			let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
			anyhow::ensure!(
				output.success,
				"copying {path} to the store failed: {}",
				nix_cli::error_line(&output.stderr)
			);
			String::from_utf8_lossy(&output.stdout).trim().to_owned()
		} else {
			path
		};
		let output = nix_cli::run(&flake_args(&["hash", "path", &path]), MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"hashing {path} failed: {}",
			nix_cli::error_line(&output.stderr)
		);
		let hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
		let mut source = Self::from_locked_attrs(
			Origin::SearchPath {
				path: shown.clone(),
			},
			&serde_json::json!({ "type": "path", "path": path, "narHash": hash }),
			system,
		)?;
		source.named = Named(Some(Box::new(seen)));
		source.revision = std::fs::read_to_string(Path::new(&shown).join(".git-revision"))
			.ok()
			.map(|revision| revision.trim().to_owned())
			.filter(|revision| {
				revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit())
			});
		Ok(source)
	}

	/// Resolves a channel or flake reference the user named to the revision it
	/// has now. Uses the network unless nix has the answer cached.
	pub async fn channel(name: &str, system: &str) -> Result<Self> {
		let mut args = flake_args(&["flake", "metadata", "--json"]);
		args.push(resolve_channel(name));
		let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"{name} could not be resolved: {}",
			nix_cli::error_line(&output.stderr)
		);
		let metadata: Value =
			serde_json::from_slice(&output.stdout).context("reading flake metadata")?;
		let locked = metadata
			.get("locked")
			.with_context(|| format!("channel {name} has no immutable revision"))?;
		Self::from_locked_attrs(Origin::Channel { name: name.into() }, locked, system)
	}

	/// A nixpkgs pinned by GitHub revision and hash, such as an override pin.
	#[must_use]
	pub fn pinned(pin: &LockedNixpkgs, system: &str) -> Self {
		let locked = serde_json::json!({
			"type": "github",
			"owner": pin.owner,
			"repo": pin.repo,
			"rev": pin.rev,
			"narHash": pin.nar_hash,
		});
		let reference = format!("github:{}/{}/{}", pin.owner, pin.repo, pin.rev);
		Self {
			origin: Origin::Channel {
				name: reference.clone(),
			},
			flake_ref: with_hash(&reference, Some(&pin.nar_hash)),
			revision: Some(pin.rev.clone()),
			nar_hash: Some(pin.nar_hash.clone()),
			system: system.into(),
			locked,
			named: Named::default(),
		}
	}

	fn from_locked_attrs(origin: Origin, locked: &Value, system: &str) -> Result<Self> {
		let field = |key: &str| locked.get(key).and_then(Value::as_str);
		let required = |key: &str| {
			field(key).with_context(|| format!("the locked nixpkgs input has no `{key}`"))
		};
		let kind = required("type")?;
		let revision = field("rev").map(str::to_owned);
		let nar_hash = field("narHash").map(str::to_owned);
		let base = match kind {
			"github" | "gitlab" | "sourcehut" => {
				let mut base = format!(
					"{kind}:{}/{}/{}",
					required("owner")?,
					required("repo")?,
					required("rev")?
				);
				if let Some(host) = field("host") {
					base.push_str(&format!("?host={}", percent_encode(host)));
				}
				base
			}
			"git" => {
				let url = required("url")?;
				let mut base = if url.starts_with("git+") {
					url.to_owned()
				} else {
					format!("git+{url}")
				};
				let mut separator = if base.contains('?') { '&' } else { '?' };
				for (key, value) in [("rev", Some(required("rev")?)), ("ref", field("ref"))] {
					if let Some(value) = value {
						base.push(separator);
						base.push_str(&format!("{key}={}", percent_encode(value)));
						separator = '&';
					}
				}
				base
			}
			"tarball" | "file" => {
				let url = required("url")?;
				let prefix = format!("{kind}+");
				if url.starts_with(&prefix) {
					url.to_owned()
				} else {
					format!("{prefix}{url}")
				}
			}
			"path" => {
				let path = required("path")?;
				anyhow::ensure!(
					path.starts_with('/'),
					"the locked nixpkgs path `{path}` is not absolute"
				);
				anyhow::ensure!(
					nar_hash.is_some(),
					"the locked nixpkgs path has no NAR hash, so its contents cannot be checked"
				);
				format!("path:{path}")
			}
			other => bail!("unsupported locked nixpkgs input type `{other}`"),
		};
		anyhow::ensure!(
			revision.is_some() || nar_hash.is_some(),
			"the locked nixpkgs input has neither a revision nor a hash"
		);
		let mut attrs = locked.clone();
		if let Some(attrs) = attrs.as_object_mut() {
			// Flake-only, or recomputed by the fetcher.
			for key in ["dir", "lastModified", "revCount", "__final", "shortRev"] {
				attrs.remove(key);
			}
		}
		Ok(Self {
			origin,
			flake_ref: with_hash(&base, nar_hash.as_deref()),
			revision,
			nar_hash,
			system: system.into(),
			locked: attrs,
			named: Named::default(),
		})
	}

	/// What tells these packages from others: the revision, or the hash that
	/// stands in for it. `<nixpkgs>` is always known by its hash, because its
	/// `.git-revision` stays the same when the directory is patched.
	#[must_use]
	pub fn identity(&self) -> &str {
		let revision = match self.origin {
			Origin::SearchPath { .. } => None,
			_ => self.revision.as_deref(),
		};
		revision
			.or(self.nar_hash.as_deref())
			.unwrap_or_else(|| self.label())
	}

	/// The revision to show, or the hash when none is recorded.
	#[must_use]
	pub fn label(&self) -> &str {
		self.revision
			.as_deref()
			.or(self.nar_hash.as_deref())
			.unwrap_or_default()
	}

	/// Whether `<nixpkgs>` still is what this was read from, as far as that
	/// shows without running nix. Unless `thorough`, only the files that an
	/// update changes are looked at, which is quick enough for every key.
	#[must_use]
	pub fn search_path_is_current(&self, thorough: bool) -> bool {
		let (Origin::SearchPath { path }, Named(Some(seen))) = (&self.origin, &self.named) else {
			return true;
		};
		let path = Path::new(path);
		std::fs::canonicalize(&seen.named).is_ok_and(|now| now == path)
			&& stamps(path) == seen.stamps
			&& (!thorough || contents(path) == seen.contents)
	}

	/// A file name part that is unique per revision and platform.
	#[must_use]
	pub fn cache_key(&self) -> String {
		let identity: String = self
			.identity()
			.chars()
			.map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
			.collect();
		format!("{identity}-{}", self.system)
	}

	/// Whether two sources are the same packages for the same platform,
	/// however each was named.
	#[must_use]
	pub fn same_packages(&self, other: &Self) -> bool {
		self.identity() == other.identity() && self.system == other.system
	}

	/// A Nix expression for the source tree.
	#[must_use]
	pub fn tree_expr(&self) -> String {
		let attrs = self.locked.as_object();
		let mut out = String::from("(builtins.fetchTree { ");
		for (key, value) in attrs.into_iter().flatten() {
			let value = match value {
				Value::String(text) => nix_string(text),
				other => other.to_string(),
			};
			out.push_str(&format!("{key} = {value}; "));
		}
		out.push_str("})");
		out
	}

	/// A Nix expression for the package set with every refusal turned off, so
	/// metadata and output paths can be read for packages a configuration
	/// would refuse. What is refused is then reported from the metadata.
	#[must_use]
	pub fn permissive_expr(&self) -> String {
		self.import_expr(
			"{ allowUnfree = true; allowBroken = true; allowUnsupportedSystem = true; allowInsecurePredicate = _: true; }",
		)
	}

	/// A Nix expression for the package set with nixpkgs' `config`.
	#[must_use]
	pub fn import_expr(&self, config: &str) -> String {
		format!(
			"(import {} {{ system = {}; config = {config}; overlays = [ ]; }})",
			self.tree_expr(),
			nix_string(&self.system)
		)
	}

	/// The owner, repository, revision, and hash, when this is a GitHub
	/// source an override can pin.
	#[must_use]
	pub fn as_locked_nixpkgs(&self) -> Option<LockedNixpkgs> {
		let field = |key: &str| self.locked.get(key)?.as_str().map(str::to_owned);
		(field("type")? == "github").then_some(())?;
		Some(LockedNixpkgs {
			owner: field("owner")?,
			repo: field("repo")?,
			rev: field("rev")?,
			nar_hash: field("narHash")?,
		})
	}

	/// This source with a path replaced by its copy in the store, which an
	/// environment can refer to and a garbage collection then keeps. A source
	/// that is fetched by revision stays as it is.
	pub async fn stored(&self) -> Result<Self> {
		if self.local_path().is_none() {
			return Ok(self.clone());
		}
		let mut args = flake_args(&["eval", "--impure", "--raw", "--expr"]);
		args.push(format!("\"${{{}}}\"", self.tree_expr()));
		let output = nix_cli::run(&args, MAX_OUTPUT_BYTES).await?;
		anyhow::ensure!(
			output.success,
			"reading {self} failed: {}",
			nix_cli::error_line(&output.stderr)
		);
		let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
		let mut stored = self.clone();
		stored.flake_ref = with_hash(&format!("path:{path}"), self.nar_hash.as_deref());
		stored.locked["path"] = path.into();
		Ok(stored)
	}

	/// The path of a source that is locked to one.
	#[must_use]
	pub fn local_path(&self) -> Option<&Path> {
		(self.locked.get("type")?.as_str()? == "path")
			.then(|| self.locked.get("path")?.as_str().map(Path::new))?
	}

	/// Replaces the locked attributes, for tests that serve a source locally.
	#[cfg(any(test, feature = "test-util"))]
	#[must_use]
	pub fn from_path_for_test(path: &Path, nar_hash: &str, system: &str) -> Self {
		Self::from_locked_attrs(
			Origin::Locked {
				input: "nixpkgs".into(),
			},
			&serde_json::json!({ "type": "path", "path": path, "narHash": nar_hash }),
			system,
		)
		.expect("a path source")
	}

	/// A channel the user named, resolved to GitHub nixpkgs at `rev`.
	#[cfg(any(test, feature = "test-util"))]
	#[must_use]
	pub fn channel_for_test(name: &str, rev: &str, system: &str) -> Self {
		Self::from_locked_attrs(
			Origin::Channel { name: name.into() },
			&serde_json::json!({ "type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": rev, "narHash": "sha256-x=" }),
			system,
		)
		.expect("a channel source")
	}
}

/// Follows `name` from the root node to the lock node it resolves to.
fn lock_input(lock: &Value, name: &str) -> Result<String> {
	let root = lock
		.get("root")
		.and_then(Value::as_str)
		.context("flake.lock has no root node")?;
	let inputs = lock["nodes"][root]
		.get("inputs")
		.and_then(Value::as_object)
		.context("the root flake has no inputs")?;
	if !inputs.contains_key(name) {
		let names: Vec<&str> = inputs.keys().map(String::as_str).collect();
		bail!(
			"the root flake has no `{name}` input (it has: {})",
			names.join(", ")
		);
	}
	follow(lock, root, &[name.to_owned()], 0)
}

/// Walks an input path the way Nix reads `follows`: each list is a path from
/// the root node.
fn follow(lock: &Value, root: &str, path: &[String], depth: usize) -> Result<String> {
	// A lock this deep is a cycle written by hand.
	anyhow::ensure!(depth < 32, "the `follows` chain in flake.lock does not end");
	let mut node = root.to_owned();
	for name in path {
		let input = lock["nodes"][&node]
			.get("inputs")
			.and_then(|inputs| inputs.get(name))
			.with_context(|| format!("flake.lock node `{node}` has no input `{name}`"))?;
		node = match input {
			Value::String(id) => id.clone(),
			Value::Array(items) => {
				let target: Vec<String> = items
					.iter()
					.filter_map(|item| item.as_str().map(str::to_owned))
					.collect();
				anyhow::ensure!(
					!target.is_empty(),
					"input `{name}` follows nothing, so it has no locked revision"
				);
				follow(lock, root, &target, depth + 1)?
			}
			_ => bail!("flake.lock input `{name}` is malformed"),
		};
	}
	Ok(node)
}

fn with_hash(base: &str, hash: Option<&str>) -> String {
	match hash {
		Some(hash) => format!(
			"{base}{}narHash={}",
			if base.contains('?') { '&' } else { '?' },
			percent_encode(hash)
		),
		None => base.to_owned(),
	}
}

fn percent_encode(text: &str) -> String {
	text.bytes()
		.map(|byte| match byte {
			b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
				char::from(byte).to_string()
			}
			_ => format!("%{byte:02X}"),
		})
		.collect()
}

/// Resolves a channel name to a flake reference. Bare names such as
/// `nixos-unstable` are branches of nixpkgs and rarely in the user's registry.
#[must_use]
pub fn resolve_channel(channel: &str) -> String {
	match channel {
		"nixpkgs" | "nixpkgs-26.05" => "github:NixOS/nixpkgs/nixos-26.05".into(),
		"nixpkgs-unstable" => "github:NixOS/nixpkgs/nixos-unstable".into(),
		name if (name.starts_with("nixos-") || name.starts_with("nixpkgs-"))
			&& !name.contains([':', '/']) =>
		{
			format!("github:NixOS/nixpkgs/{name}")
		}
		other => other.into(),
	}
}

/// The platform of this machine, as Nix spells it.
pub fn host_system() -> Result<String> {
	crate::flakes::nix_system()
		.map(str::to_owned)
		.context("this platform has no Nix system name; pass --system")
}

#[cfg(test)]
mod tests {
	use super::*;

	fn lock(inputs: &str, nodes: &str) -> Vec<u8> {
		format!(r#"{{"root":"root","version":7,"nodes":{{"root":{{"inputs":{inputs}}},{nodes}}}}}"#)
			.into_bytes()
	}

	fn read(inputs: &str, nodes: &str) -> Result<PackageSource> {
		PackageSource::from_lock(&lock(inputs, nodes), "x86_64-linux")
	}

	#[test]
	fn a_github_lock_keeps_its_revision_and_hash() {
		let source = read(
			r#"{"nixpkgs":"nixpkgs"}"#,
			r#""nixpkgs":{"locked":{"type":"github","owner":"NixOS","repo":"nixpkgs","rev":"0123456789abcdef","narHash":"sha256-a+b/c=","lastModified":1}}"#,
		)
		.unwrap();
		assert_eq!(
			source.flake_ref,
			"github:NixOS/nixpkgs/0123456789abcdef?narHash=sha256-a%2Bb/c%3D"
		);
		assert_eq!(source.revision.as_deref(), Some("0123456789abcdef"));
		assert!(!source.tree_expr().contains("lastModified"));
		assert_eq!(
			source.to_string(),
			"nixpkgs 0123456789ab locked by input nixpkgs, for x86_64-linux"
		);
		assert_eq!(source.as_locked_nixpkgs().unwrap().rev, "0123456789abcdef");
	}

	#[test]
	fn follows_resolves_from_the_root() {
		let source = read(
			r#"{"nixpkgs":["home-manager","nixpkgs"],"home-manager":"hm"}"#,
			r#""hm":{"inputs":{"nixpkgs":["base"]}},"base":{"locked":{"type":"github","owner":"o","repo":"r","rev":"wrong"}}"#,
		);
		assert!(source.is_err(), "`base` is not a root input here");
		let source = read(
			r#"{"nixpkgs":["home-manager","nixpkgs"],"home-manager":"hm"}"#,
			r#""hm":{"inputs":{"nixpkgs":"np_2"}},"np_2":{"locked":{"type":"github","owner":"o","repo":"r","rev":"abc"}}"#,
		)
		.unwrap();
		assert_eq!(source.revision.as_deref(), Some("abc"));
	}

	#[test]
	fn a_follows_cycle_is_an_error() {
		let error = read(r#"{"nixpkgs":["other"],"other":["nixpkgs"]}"#, r#""x":{}"#).unwrap_err();
		assert!(format!("{error:#}").contains("does not end"), "{error:#}");
	}

	#[test]
	fn git_tarball_and_path_locks_are_supported() {
		let git = read(
			r#"{"nixpkgs":"n"}"#,
			r#""n":{"locked":{"type":"git","url":"https://example.org/np","rev":"abc","ref":"refs/heads/main"}}"#,
		)
		.unwrap();
		assert_eq!(
			git.flake_ref,
			"git+https://example.org/np?rev=abc&ref=refs/heads/main"
		);
		let tarball = read(
			r#"{"nixpkgs":"n"}"#,
			r#""n":{"locked":{"type":"tarball","url":"https://example.org/x.tar.xz?rev=1","narHash":"sha256-x"}}"#,
		)
		.unwrap();
		assert_eq!(
			tarball.flake_ref,
			"tarball+https://example.org/x.tar.xz?rev=1&narHash=sha256-x"
		);
		let path = read(
			r#"{"nixpkgs":"n"}"#,
			r#""n":{"locked":{"type":"path","path":"/nix/store/example-source","narHash":"sha256-example"}}"#,
		)
		.unwrap();
		assert_eq!(path.revision, None);
		assert_eq!(path.identity(), "sha256-example");
		assert!(path.to_string().contains("unknown revision"));
	}

	#[test]
	fn a_search_path_is_known_by_its_hash_and_goes_stale_when_it_moves() {
		let dir = tempfile::tempdir().unwrap();
		let tree = |name: &str| {
			let path = dir.path().canonicalize().unwrap().join(name);
			std::fs::create_dir(&path).unwrap();
			path
		};
		let (first, second) = (tree("first"), tree("second"));
		for file in ["default.nix", "tool.nix"] {
			std::fs::write(first.join(file), "{ }\n").unwrap();
		}
		let channel = dir.path().join("nixpkgs");
		std::os::unix::fs::symlink(&first, &channel).unwrap();
		let source = |hash: &str| PackageSource {
			origin: Origin::SearchPath {
				path: first.display().to_string(),
			},
			revision: Some("0123456789abcdef".into()),
			named: Named(Some(Box::new(Seen::new(channel.clone(), &first)))),
			..PackageSource::from_path_for_test(&first, hash, "x86_64-linux")
		};
		// A patched channel keeps its `.git-revision`.
		assert!(!source("sha256-one").same_packages(&source("sha256-two")));
		assert_eq!(source("sha256-one").label(), "0123456789abcdef");
		let source = source("sha256-one");
		assert!(source.search_path_is_current(true));
		// Rewriting a file in place moves no directory.
		let time = std::fs::metadata(&first).unwrap().modified().unwrap();
		std::fs::write(first.join("tool.nix"), "{ version = \"3\"; }\n").unwrap();
		assert_eq!(std::fs::metadata(&first).unwrap().modified().unwrap(), time);
		assert!(source.search_path_is_current(false));
		assert!(!source.search_path_is_current(true));
		std::fs::write(first.join("default.nix"), "{ version = \"3\"; }\n").unwrap();
		assert!(!source.search_path_is_current(false));
		std::fs::write(first.join("default.nix"), "{ }\n").unwrap();
		let source = PackageSource {
			named: Named(Some(Box::new(Seen::new(channel.clone(), &first)))),
			..source
		};
		assert!(source.search_path_is_current(true));
		std::fs::remove_file(&channel).unwrap();
		std::os::unix::fs::symlink(&second, &channel).unwrap();
		assert!(!source.search_path_is_current(false));
	}

	#[test]
	fn unusable_locks_say_why() {
		for (inputs, nodes, reason) in [
			(r#"{"np":"n"}"#, r#""n":{}"#, "it has: np"),
			(r#"{"nixpkgs":"n"}"#, r#""n":{}"#, "is not locked"),
			(
				r#"{"nixpkgs":"n"}"#,
				r#""n":{"locked":{"type":"path","path":"/tmp/x"}}"#,
				"no NAR hash",
			),
			(
				r#"{"nixpkgs":"n"}"#,
				r#""n":{"locked":{"type":"mercurial"}}"#,
				"unsupported",
			),
		] {
			let error = format!("{:#}", read(inputs, nodes).unwrap_err());
			assert!(error.contains(reason), "{error}");
		}
	}

	#[test]
	fn channel_names_map_to_nixpkgs_branches() {
		assert_eq!(
			resolve_channel("nixpkgs-unstable"),
			"github:NixOS/nixpkgs/nixos-unstable"
		);
		assert_eq!(
			resolve_channel("nixpkgs"),
			"github:NixOS/nixpkgs/nixos-26.05"
		);
		assert_eq!(
			resolve_channel("nixos-25.11"),
			"github:NixOS/nixpkgs/nixos-25.11"
		);
		assert_eq!(resolve_channel("github:owner/repo"), "github:owner/repo");
	}
}
