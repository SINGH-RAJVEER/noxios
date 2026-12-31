//! Fetchers for `builtins.fetchTree`, `fetchGit`, `fetchTarball`,
//! `fetchurl` and flake inputs, following CppNix 2.35.2's
//! `src/libfetchers`. A fetch yields a [`Mount`] (a local tree, optionally
//! filtered) and the locked input; [`mount_input`] hashes the tree, unless
//! a locked NAR hash names a valid store path serving it, and
//! serves it at its store path, copying it only into a writable store.

pub(crate) mod builtins;
mod cache;
pub mod flake;
mod flake_config;
pub(crate) use flake_config::FlakeConfig;
pub(crate) mod git;
pub(crate) mod github;
pub mod http;
pub use tarball::{download_file, unpack as unpack_tarball, unpack_file};
mod lfs;
mod observe;
pub use observe::{FetchObserver, set_fetch_observer, settle_failed_fetches, without_credentials};
pub(crate) mod lookup;
pub(crate) mod mercurial;
pub(crate) mod path;
pub(crate) mod tarball;

use std::path::{Path, PathBuf};
use std::rc::Rc;

use nix_compat::nixhash::NixHash;
use nix_compat::store_path::StorePath;
use noxi_flakeref::error::{Error, Result};
use noxi_flakeref::input::{Attr, FetchSettings, Input, Scheme, attrs_to_json, git_rev};
use noxi_flakeref::registry::{
	Registry, RegistryType, UseRegistries, flag_registry, lookup_in_registries,
	system_registry_path, user_registry_path,
};

use crate::mount::Mount;
use crate::store::EvaluatorStore;

/// How an evaluation fetches: settings from `nix.conf` and the command
/// line, `--override-flake` pairs and the directory relative flake
/// references are resolved against.
#[derive(Clone, Debug, Default)]
pub struct FetchConfig {
	pub transfer: noxi_store::binary_cache::TransferSettings,
	pub settings: FetchSettings,
	pub pure_eval: bool,
	pub restrict_eval: bool,
	pub allowed_uris: Vec<String>,
	pub override_flakes: Vec<(String, String)>,
	pub cwd: PathBuf,
	pub cache_dir: Option<PathBuf>,
	pub offline: bool,
	pub http: Option<Rc<dyn http::Client>>,
}

/// A fetched input, as CppNix's input cache keeps it.
#[derive(Clone, Debug)]
pub(crate) struct CachedInput {
	pub resolved: Input,
	pub locked: Input,
	pub mount: Mount,
	pub extra_attrs: noxi_flakeref::input::Attrs,
}

/// Per-evaluation fetcher state.
#[derive(Default)]
pub struct FetchState {
	registries: Option<Rc<Vec<Registry>>>,
	cache: Vec<(Input, CachedInput)>,
	/// Store paths of trees already hashed, by physical root and name.
	hashed: Vec<(PathBuf, String, StorePath, NixHash)>,
	/// Fetcher cache entries to fill with the NAR hash of a tree once it is
	/// hashed, by physical root.
	nar_hash_entries: Vec<(PathBuf, NarHashEntry)>,
}

impl EvaluatorStore {
	/// Check the original URI before a fetcher normalizes it, as EvalState does.
	pub(crate) fn check_fetch_uri(&self, uri: &str) -> std::io::Result<()> {
		let config = self.fetch_config.borrow();
		if !config.restrict_eval {
			return Ok(());
		}
		for prefix in &config.allowed_uris {
			let scheme = prefix.strip_suffix(':').is_some_and(|scheme| {
				let mut bytes = scheme.bytes();
				bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
					&& bytes.all(|byte| byte.is_ascii_alphanumeric() || b"+.-".contains(&byte))
			});
			if uri == prefix
				|| (!prefix.is_empty()
					&& uri.strip_prefix(prefix).is_some_and(|rest| {
						!rest.is_empty()
							&& (prefix.ends_with('/') || rest.starts_with('/') || scheme)
					})) {
				return Ok(());
			}
		}
		if Path::new(uri).is_absolute() {
			return self.check_uri_path(Path::new(uri));
		}
		if let Ok(parsed) = noxi_flakeref::url::parse_url(uri, false)
			&& parsed.scheme == "file"
			&& let Ok(path) = noxi_flakeref::url::url_path_to_path(&parsed.path)
		{
			return self.check_uri_path(&path);
		}
		Err(std::io::Error::new(
			std::io::ErrorKind::PermissionDenied,
			format!("access to URI '{uri}' is forbidden in restricted mode"),
		))
	}

	/// A source tree fetched and hashed by this evaluation, including sources copied into a writable store.
	pub fn is_fetched_source(&self, path: &StorePath) -> bool {
		self.is_mounted(path)
			|| self
				.fetch_state
				.borrow()
				.hashed
				.iter()
				.any(|(_, _, fetched, _)| fetched == path)
	}

	/// Set the settings fetchers use for the rest of the evaluation.
	pub fn configure_fetching(&self, config: FetchConfig) {
		*self.fetch_config.borrow_mut() = config;
	}

	/// Add command-local registry overrides and invalidate only registry resolution.
	pub fn extend_flake_overrides(&self, overrides: Vec<(String, String)>) {
		self.fetch_config
			.borrow_mut()
			.override_flakes
			.extend(overrides);
		self.fetch_state.borrow_mut().registries = None;
	}

	/// Override a registry entry without losing fetcher attributes such as __final.
	pub fn override_flake_input(
		&self,
		name: &str,
		reference: &noxi_flakeref::flake_ref::FlakeRef,
	) -> Result<()> {
		let settings = self.fetch_settings();
		let from = Input::from_attrs(
			&settings,
			[
				("type".into(), "indirect".into()),
				("id".into(), name.into()),
			]
			.into(),
		)?;
		let mut registries = self.registries()?.as_ref().clone();
		let mut extra = noxi_flakeref::input::Attrs::new();
		if !reference.subdir.is_empty() {
			extra.insert("dir".into(), reference.subdir.clone().into());
		}
		registries[0].add(from, reference.input.clone(), extra);
		self.fetch_state.borrow_mut().registries = Some(Rc::new(registries));
		Ok(())
	}

	pub fn fetch_settings(&self) -> FetchSettings {
		self.fetch_config.borrow().settings.clone()
	}

	pub(crate) fn pure_eval(&self) -> bool {
		self.fetch_config.borrow().pure_eval
	}

	pub(crate) fn fetch_cache_dir(&self) -> PathBuf {
		self.fetch_config
			.borrow()
			.cache_dir
			.clone()
			.unwrap_or_else(noxi_flakeref::cache::cache_dir)
	}

	pub(crate) fn fetch_cache(&self) -> Result<noxi_flakeref::cache::Cache> {
		noxi_flakeref::cache::Cache::open(&self.fetch_cache_dir())
	}

	/// Record, for `noxi offline check`, that something about `name` was had
	/// from the cache directory.
	pub(crate) fn note_cached(&self, name: &str) {
		noxi_store::trace::event(|| {
			serde_json::json!({
				"event": "cache",
				"name": name,
				"directory": self.fetch_cache_dir(),
			})
		});
	}

	/// Record `entry` with the NAR hash of the tree at `root` once it is hashed.
	pub(crate) fn record_nar_hash(&self, root: &Path, entry: NarHashEntry) {
		self.fetch_state
			.borrow_mut()
			.nar_hash_entries
			.push((root.to_owned(), entry));
	}

	pub(crate) fn http_request(&self, request: &http::Request) -> Result<http::Response> {
		let config = self.fetch_config.borrow();
		if config.offline {
			return Err(Error::new(format!(
				"cannot download '{}' in offline mode",
				request.url
			)));
		}
		let client = config.http.clone().unwrap_or_else(|| Rc::new(http::Native));
		drop(config);
		observe::observed(
			&request.url,
			|response: &http::Response| {
				if response.status >= 400 {
					return Err(format!("HTTP error {}", response.status));
				}
				Ok(u64::try_from(response.body.len()).ok())
			},
			|| {
				let response = client.request(request);
				noxi_store::trace::event(|| {
					serde_json::json!({
						"event": "request",
						"url": request.url,
						"status": response.as_ref().ok().map(|response| response.status),
						"error": response.as_ref().err().map(|error| error.to_string()),
					})
				});
				response
			},
		)
	}

	/// The flag, user, system and global registries, read once.
	pub fn registries(&self) -> Result<Rc<Vec<Registry>>> {
		if let Some(registries) = &self.fetch_state.borrow().registries {
			return Ok(registries.clone());
		}
		let config = self.fetch_config.borrow().clone();
		let settings = &config.settings;
		let mut registries = vec![flag_registry(
			settings,
			&config.override_flakes,
			&config.cwd,
		)?];
		registries.push(Registry::read(
			settings,
			&user_registry_path(),
			RegistryType::User,
		));
		registries.push(Registry::read(
			settings,
			&system_registry_path(),
			RegistryType::System,
		));
		let global = &settings.flake_registry;
		registries.push(if global.is_empty() {
			Registry::new(RegistryType::Global)
		} else if global.starts_with('/') {
			Registry::read(settings, Path::new(global), RegistryType::Global)
		} else {
			let bytes = tarball::download_bytes(self, global)?;
			Registry::parse(
				settings,
				&String::from_utf8_lossy(&bytes),
				global,
				RegistryType::Global,
			)
		});
		let registries = Rc::new(registries);
		self.fetch_state.borrow_mut().registries = Some(registries.clone());
		Ok(registries)
	}
}

/// Tell the ambient observer that `original` was rewritten to `resolved`,
/// naming the first registry with a matching entry.
pub(crate) fn record_registry(
	registries: &[Registry],
	original: &Input,
	resolved: &Input,
	extra_attrs: &noxi_flakeref::input::Attrs,
	use_registries: UseRegistries,
) {
	let Some(observer) = noxi_eval::ambient::observer() else {
		return;
	};
	let registry = registries
		.iter()
		.filter(|registry| {
			use_registries != UseRegistries::Limited
				|| matches!(
					registry.registry_type,
					RegistryType::Flag | RegistryType::Global
				)
		})
		.find(|registry| {
			registry.entries.iter().any(|entry| {
				if entry.exact {
					entry.from == *original
				} else {
					entry.from.contains(original)
				}
			})
		})
		.map(|registry| match registry.registry_type {
			RegistryType::Flag => "flag",
			RegistryType::User => "user",
			RegistryType::System => "system",
			RegistryType::Global => "global",
			RegistryType::Custom => "custom",
		});
	observer(noxi_eval::ambient::Ambient::Registry {
		original: &original.display(),
		resolved: &resolved.display(),
		registry,
		dir: noxi_flakeref::input::maybe_get_str_attr(extra_attrs, "dir")
			.ok()
			.flatten()
			.as_deref(),
	});
}

/// Tell the ambient observer that `requested` was fetched as `locked`
/// and is read at `tree`.
pub(crate) fn record_source(
	store: &EvaluatorStore,
	what: &str,
	requested: &Input,
	locked: &Input,
	tree: &StorePath,
) {
	if let Some(observer) = noxi_eval::ambient::observer() {
		observer(noxi_eval::ambient::Ambient::Fetch {
			what,
			input: &requested.display(),
			local: requested.get_source_path().as_deref(),
			locked: requested.is_locked(&store.fetch_settings()),
			result: Some(&locked.display()),
			tree: Path::new(&tree.to_absolute_path()),
			facts: &facts(locked),
		});
	}
}

/// The attributes of a fetched input, which the evaluation can get as those
/// of its result.
pub(crate) fn facts(locked: &Input) -> String {
	let attrs: serde_json::Map<String, serde_json::Value> = locked
		.attrs
		.iter()
		.filter(|(name, _)| *name != "__final")
		.map(|(name, value)| {
			let value = match value {
				Attr::String(text) => text.as_str().into(),
				Attr::Int(number) => (*number).into(),
				Attr::Bool(value) => (*value).into(),
				// The revision determines it, and to count takes long.
				Attr::Lazy(_) => serde_json::Value::Null,
			};
			(name.clone(), value)
		})
		.collect();
	serde_json::Value::Object(attrs).to_string()
}

/// `InputCache::getAccessor`: fetch `original`, resolving it through the
/// registries if it is indirect, and remember the result.
pub(crate) fn get_cached(
	store: &EvaluatorStore,
	original: &Input,
	use_registries: UseRegistries,
) -> Result<(Mount, Input, Input, noxi_flakeref::input::Attrs)> {
	let lookup = |input: &Input| {
		store
			.fetch_state
			.borrow()
			.cache
			.iter()
			.find(|(key, _)| key == input)
			.map(|(_, cached)| cached.clone())
	};
	let fetched = match lookup(original) {
		Some(fetched) => fetched,
		None => {
			let fetched = if original.is_direct() {
				let (mount, locked) = get_accessor(store, original)?;
				CachedInput {
					resolved: original.clone(),
					locked,
					mount,
					extra_attrs: Default::default(),
				}
			} else if use_registries != UseRegistries::No {
				let registries = store.registries()?;
				let (res, extra_attrs) =
					lookup_in_registries(&registries, original, use_registries)?;
				let resolved = res;
				record_registry(
					&registries,
					original,
					&resolved,
					&extra_attrs,
					use_registries,
				);
				let mut fetched = match lookup(&resolved) {
					Some(fetched) => fetched,
					None => {
						let (mount, locked) = get_accessor(store, &resolved)?;
						CachedInput {
							resolved: resolved.clone(),
							locked,
							mount,
							extra_attrs: Default::default(),
						}
					}
				};
				fetched.resolved = resolved.clone();
				fetched.extra_attrs = extra_attrs;
				store
					.fetch_state
					.borrow_mut()
					.cache
					.push((resolved.clone(), fetched.clone()));
				fetched
			} else {
				return Err(Error::new(format!(
					"'{}' is an indirect flake reference, but registry lookups are not allowed",
					original.display()
				)));
			};
			store
				.fetch_state
				.borrow_mut()
				.cache
				.push((original.clone(), fetched.clone()));
			fetched
		}
	};
	Ok((
		fetched.mount,
		fetched.resolved,
		fetched.locked,
		fetched.extra_attrs,
	))
}

/// `Input::getAccessor`: fetch, mark the result final and check it
/// against what was asked for.
pub(crate) fn get_accessor(store: &EvaluatorStore, input: &Input) -> Result<(Mount, Input)> {
	let span = noxi_telemetry::diag::span("noxi.fetch");
	span.str("noxi.fetch.scheme", scheme_label(input.scheme));
	if noxi_eval::ambient::prober().is_none() {
		noxi_eval::ambient::begins("fetch", || input.get_source_path());
	}
	let mut found = false;
	let result = (|| {
		let (mount, mut result) = get_accessor_unchecked(store, input)?;
		found = true;
		result.attrs.insert("__final".into(), Attr::Bool(true));
		check_locks(input.clone(), &mut result)?;
		Ok((mount, result))
	})();
	noxi_store::trace::source(|| noxi_store::trace::Source {
		name: input.display(),
		file: false,
		local: input.get_source_path().is_some_and(|path| path.exists()),
		on_host: on_host(input),
		rejected: found,
		root: result
			.as_ref()
			.map(|(mount, _)| mount.root.as_path())
			.map_err(|error: &Error| error.to_string()),
	});
	if result.is_err() {
		span.fail("fetch");
	}
	result.map_err(|error: Error| {
		error.trace(format!("while fetching the input '{}'", input.display()))
	})
}

fn scheme_label(scheme: Option<Scheme>) -> &'static str {
	match scheme {
		Some(Scheme::File) => "file",
		Some(Scheme::Git) => "git",
		Some(Scheme::GitHub) => "github",
		Some(Scheme::GitLab) => "gitlab",
		Some(Scheme::Mercurial) => "mercurial",
		Some(Scheme::Indirect) => "indirect",
		Some(Scheme::Path) => "path",
		Some(Scheme::SourceHut) => "sourcehut",
		Some(Scheme::Tarball) => "tarball",
		None => "other",
	}
}

/// Whether the address of `input` is a place on this host.
fn on_host(input: &Input) -> bool {
	input.scheme == Some(Scheme::Path)
		|| noxi_flakeref::input::maybe_get_str_attr(&input.attrs, "url")
			.ok()
			.flatten()
			.is_some_and(|url| url.starts_with('/') || url.starts_with("file:"))
}

fn get_accessor_unchecked(store: &EvaluatorStore, input: &Input) -> Result<(Mount, Input)> {
	let Some(scheme) = input.scheme else {
		return Err(Error::new(format!(
			"cannot fetch unsupported input '{}'",
			json_string(input)
		)));
	};
	// A final input with a NAR hash may already be in the store.
	if input.is_final()
		&& (scheme != Scheme::Git || !git::requires_verification(input)?)
		&& let Some(nar_hash) = input.get_nar_hash()?
		&& let Ok(path) = nix_compat::store_path::build_ca_path(
			&input.get_name(),
			true,
			&nar_hash,
			std::iter::empty(),
			false,
		)
		&& let Some(physical) = store.valid_store_path(&path.to_owned())
	{
		// Nothing looked at the source, which may be gone or have changed.
		noxi_store::trace::used(&path.to_owned());
		return Ok((Mount::new(physical), input.clone()));
	}
	// The observer of probes has heard which path was valid instead.
	if noxi_eval::ambient::prober().is_some() {
		noxi_eval::ambient::begins("fetch", || input.get_source_path());
	}
	if let Some(path) = input.get_source_path() {
		store.note_read(&path);
	}
	let settings = store.fetch_settings();
	match scheme {
		Scheme::Path => path::get_accessor(store, input),
		Scheme::Git => git::get_accessor(store, &settings, input),
		Scheme::File => tarball::get_file_accessor(store, input),
		Scheme::Tarball => tarball::get_tarball_accessor(store, input),
		Scheme::GitHub | Scheme::GitLab | Scheme::SourceHut => {
			github::get_accessor(store, &settings, scheme, input)
		}
		Scheme::Indirect => Err(Error::new(format!(
			"indirect input '{}' cannot be fetched directly",
			input.display()
		))),
		Scheme::Mercurial => mercurial::get_accessor(store, input),
	}
}

fn json_string(input: &Input) -> String {
	attrs_to_json(&input.attrs)
		.map(|json| noxi_flakeref::json::dump(&serde_json::Value::Object(json), None))
		.unwrap_or_default()
}

/// `Input::checkLocks`.
pub(crate) fn check_locks(mut specified: Input, result: &mut Input) -> Result<()> {
	if specified.is_final() {
		if let Some(hash) = specified.get_nar_hash()? {
			specified
				.attrs
				.insert("narHash".into(), Attr::String(hash.to_sri_string()));
		}
		if let Some(hash) = result.get_nar_hash()? {
			result
				.attrs
				.insert("narHash".into(), Attr::String(hash.to_sri_string()));
		}
		for (name, value) in &specified.attrs {
			if let Some(value2) = result.attrs.get(name)
				&& value.force()? != value2.force()?
			{
				return Err(Error::new(format!(
					"mismatch in field '{name}' of input '{}', got '{}'",
					json_string(&specified),
					json_string(result)
				)));
			}
		}
		result.attrs = specified.attrs;
		return Ok(());
	}
	if let Some(prev) = specified.get_nar_hash()? {
		match result.get_nar_hash()? {
			Some(hash) if hash == prev => {}
			Some(hash) => {
				return Err(Error::new(format!(
					"NAR hash mismatch in input '{}', expected '{}' but got '{}'",
					specified.display(),
					prev.to_sri_string(),
					hash.to_sri_string()
				))
				.with_status(102));
			}
			None => {
				return Err(Error::new(format!(
					"NAR hash mismatch in input '{}', expected '{}' but got none",
					specified.display(),
					prev.to_sri_string()
				))
				.with_status(102));
			}
		}
	}
	if let Some(prev) = specified.get_rev()?
		&& result.get_rev()? != Some(prev.clone())
	{
		return Err(Error::new(format!(
			"'rev' attribute mismatch in input '{}', expected {}",
			result.display(),
			git_rev(&prev)
		)));
	}
	Ok(())
}

/// `EvalState::mountInput`: hash the tree, serve it at its store path and
/// record its NAR hash in `input`.
pub(crate) fn mount_input(
	store: &EvaluatorStore,
	input: &mut Input,
	original: &Input,
	mount: &Mount,
) -> Result<StorePath> {
	let worktree = if original.scheme == Some(Scheme::Git)
		&& original.get_ref()?.is_none()
		&& original.get_rev()?.is_none()
	{
		original
			.get_source_path()
			.filter(|path| path.join(".git").exists())
	} else {
		None
	};
	let (path, nar_hash) = add_tree(store, input, mount, worktree.as_deref())?;
	// A tree that was used before is not looked for again.
	match store.store() {
		Some(_) => noxi_eval::ambient::stored(
			|| path.to_absolute_path(),
			noxi_eval::ambient::Stored::Valid,
		),
		None => noxi_eval::ambient::effect("fetch"),
	}
	store.allow_store_path(&path);
	let stored = std::path::PathBuf::from(path.to_absolute_path());
	noxi_store::trace::source(|| noxi_store::trace::Source {
		name: original.display(),
		file: false,
		// A registry may lead to a local source.
		local: [original, &*input]
			.iter()
			.any(|input| input.get_source_path().is_some_and(|path| path.exists())),
		on_host: on_host(original) || on_host(input),
		rejected: false,
		root: Ok(&stored),
	});
	input
		.attrs
		.insert("narHash".into(), Attr::String(nar_hash.to_sri_string()));
	if let Some(expected) = original.get_nar_hash()?
		&& expected != nar_hash
	{
		return Err(Error::new(format!(
			"NAR hash mismatch in input '{}', expected '{}' but got '{}'",
			original.display(),
			expected.to_sri_string(),
			nar_hash.to_sri_string()
		))
		.with_status(102));
	}
	Ok(path)
}

/// Hash `mount` as a NAR and make it available at the resulting store
/// path: copied into a writable store, or served from its root. A locked
/// input already valid in the store keeps its NAR hash unhashed.
fn add_tree(
	store: &EvaluatorStore,
	input: &Input,
	mount: &Mount,
	worktree: Option<&Path>,
) -> Result<(StorePath, NixHash)> {
	let name = input.get_name();
	if let Some((_, _, path, hash)) = store
		.fetch_state
		.borrow()
		.hashed
		.iter()
		.find(|(root, n, ..)| *root == mount.root && *n == name)
	{
		return Ok((path.clone(), hash.clone()));
	}
	let (path, hash) = match locked_store_tree(store, input, mount)? {
		Some(known) => known,
		None => store
			.add_tree(&name, mount, worktree)
			.map_err(|e| Error::new(e.to_string()))?,
	};
	let entries: Vec<_> = store
		.fetch_state
		.borrow()
		.nar_hash_entries
		.iter()
		.filter(|(root, _)| *root == mount.root)
		.map(|(_, entry)| entry.clone())
		.collect();
	for entry in entries {
		let value = [(entry.field.into(), hash.to_sri_string().into())].into();
		store
			.fetch_cache()?
			.upsert(entry.domain, &entry.key, &value)?;
	}
	store.fetch_state.borrow_mut().hashed.push((
		mount.root.clone(),
		name,
		path.clone(),
		hash.clone(),
	));
	Ok((path, hash))
}

/// The store path and NAR hash of a final input whose locked NAR hash names
/// a valid store path that `mount` serves unfiltered. The store vouches for
/// that path's contents, so, as in CppNix's `Input::fetchToStore`, the tree
/// is not dumped and hashed again.
fn locked_store_tree(
	store: &EvaluatorStore,
	input: &Input,
	mount: &Mount,
) -> Result<Option<(StorePath, NixHash)>> {
	if mount.filter.is_some() || !input.is_final() {
		return Ok(None);
	}
	let Some(hash) = input.get_nar_hash()? else {
		return Ok(None);
	};
	let name = input.get_name();
	let Ok(path) =
		nix_compat::store_path::build_ca_path(&name, true, &hash, std::iter::empty(), false)
	else {
		return Ok(None);
	};
	let path = path.to_owned();
	if store.valid_store_path(&path).as_deref() != Some(mount.root.as_path()) {
		return Ok(None);
	}
	// A read-only evaluation serves hashed trees from their mounts.
	if store.store().is_none() {
		store.mount(&path, mount.clone());
	}
	Ok(Some((path, hash)))
}

/// A fetcher cache entry whose value is a tree's NAR hash, as CppNix
/// records `treeHashToNarHash` and `sourcePathToHash`.
#[derive(Clone, Debug)]
pub(crate) struct NarHashEntry {
	domain: &'static str,
	key: noxi_flakeref::input::Attrs,
	field: &'static str,
}

/// The NAR hash of the tarball cache tree `tree_hash`.
pub(crate) fn tree_hash_entry(tree_hash: String) -> NarHashEntry {
	NarHashEntry {
		domain: "treeHashToNarHash",
		key: [("treeHash".into(), tree_hash.into())].into(),
		field: "narHash",
	}
}

/// The NAR hash of the whole tree a source accessor with `fingerprint`
/// serves, as CppNix's `fetchToStore` caches it.
pub(crate) fn source_hash_entry(fingerprint: String) -> NarHashEntry {
	NarHashEntry {
		domain: "sourcePathToHash",
		key: [
			("fingerprint".into(), fingerprint.into()),
			("method".into(), "nar".into()),
			("path".into(), "/".into()),
		]
		.into(),
		field: "hash",
	}
}

/// The valid store copy of the tree `entry` records the NAR hash of, so
/// a warm fetch neither exports nor hashes the tree again.
pub(crate) fn stored_source(
	store: &EvaluatorStore,
	cache: &noxi_flakeref::cache::Cache,
	entry: &NarHashEntry,
	name: &str,
) -> Result<Option<Mount>> {
	if store.store().is_none() {
		return Ok(None);
	}
	let Some(value) = cache.lookup(entry.domain, &entry.key)? else {
		return Ok(None);
	};
	let Some(Ok(hash)) = noxi_flakeref::input::maybe_get_str_attr(&value, entry.field)?
		.map(|hash| NixHash::from_sri(&hash))
	else {
		return Ok(None);
	};
	let Ok(path) =
		nix_compat::store_path::build_ca_path(name, true, &hash, std::iter::empty(), false)
	else {
		return Ok(None);
	};
	let path = path.to_owned();
	let Some(physical) = store.valid_store_path(&path) else {
		return Ok(None);
	};
	// The path is already valid, so mounting it needs no import.
	store
		.fetch_state
		.borrow_mut()
		.hashed
		.push((physical.clone(), name.to_owned(), path, hash));
	Ok(Some(Mount::new(physical)))
}
