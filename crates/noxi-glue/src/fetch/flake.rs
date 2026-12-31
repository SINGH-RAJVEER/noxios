//! Flake input graph resolution and call-flake output evaluation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;

use bstr::ByteSlice;
use nix_compat::store_path::StorePath;
use noxi_eval::generators::{self, GenCo};
use noxi_eval::{AddContext, ErrorKind, NixAttrs, Value};
use noxi_flakeref::flake_ref::{FlakeRef, ParseOptions, parse_flake_ref};
use noxi_flakeref::input::{Attr, Attrs, Input};
use noxi_flakeref::lockfile::{
	Edge, InputAttrPath, LockFile, LockedNode, Node, NodeId, ROOT, parse_input_attr_path,
};
use noxi_flakeref::registry::UseRegistries;

use super::builtins::{error, public_keys_attr, string, tree_attrs};
use crate::store::EvaluatorStore;

#[derive(Clone, Debug, Default)]
pub struct LockOptions {
	/// Re-resolve these input paths, retaining unrelated locked inputs.
	pub update_inputs: BTreeSet<InputAttrPath>,
	/// Explicit command-line replacements; paths are rooted at the top-level flake.
	pub override_inputs: BTreeMap<InputAttrPath, String>,
	/// Override the evaluation mode's policy for creating unlocked entries.
	pub allow_unlocked: Option<bool>,
	pub recreate: bool,
	/// Apply settings from the root flake to this command.
	pub apply_nix_config: bool,
	/// Optional root lock file selected by the command.
	pub reference_lock_file: Option<PathBuf>,
}

/// A resolved graph and the source trees already fetched while resolving it.
pub struct LockedFlake {
	pub lock_file: LockFile,
	/// Lock graph read from the root or --reference-lock-file before resolving.
	pub original_lock_file: LockFile,
	pub original_ref: FlakeRef,
	pub resolved_ref: FlakeRef,
	pub locked_ref: FlakeRef,
	pub out_path: PathBuf,
	pub description: Option<String>,
	sources: HashMap<NodeId, (Value, String)>,
}

impl LockedFlake {
	/// Accessor fingerprint for an unpinned Git worktree.
	pub fn git_worktree_fingerprint(&self) -> Result<Option<String>, ErrorKind> {
		super::git::worktree_fingerprint(&self.locked_ref.input).map_err(error)
	}

	pub fn source_info(&self) -> &Value {
		&self.sources[&ROOT].0
	}
	/// Write CppNix's version-7 bytes, including the final newline, atomically.
	pub fn write_lock_file(&self, path: &Path) -> std::io::Result<()> {
		let contents = self.lock_file.render().map_err(std::io::Error::other)? + "\n";
		if std::fs::read(path).ok().as_deref() == Some(contents.as_bytes()) {
			return Ok(());
		}
		let permissions = std::fs::metadata(path)
			.map(|m| m.permissions())
			.unwrap_or_else(|_| std::fs::Permissions::from_mode(0o666));
		let mut file = tempfile::Builder::new()
			.permissions(permissions)
			.tempfile_in(path.parent().unwrap_or(Path::new(".")))?;
		file.write_all(contents.as_bytes())?;
		file.persist(path).map_err(|e| e.error)?;
		Ok(())
	}

	/// A lock written through a local Mercurial input becomes a tracked change,
	/// as `MercurialInputScheme::putFile` does in the pinned implementation.
	pub fn track_mercurial_lock_file(&self, path: &Path) -> std::io::Result<()> {
		if self.resolved_ref.input.scheme == Some(noxi_flakeref::input::Scheme::Mercurial)
			&& let Some(root) = self.resolved_ref.input.get_source_path()
			&& path == root.join(&self.resolved_ref.subdir).join("flake.lock")
		{
			super::mercurial::track_file(path).map_err(std::io::Error::other)?;
		}
		Ok(())
	}

	/// Everything that the evaluation of the outputs gets from locking, as
	/// text, or why that cannot be told. The code of the flakes is not in it.
	pub fn evaluation_inputs(&self, store: &EvaluatorStore) -> Result<String, String> {
		let (lock, keys) = self
			.lock_file
			.to_string_with_keys()
			.map_err(|error| error.to_string())?;
		let mut sources = BTreeMap::new();
		for (node, (source, dir)) in &self.sources {
			sources.insert(&keys[node], (source_text(source)?, dir));
		}
		let fetch = store.fetch_config.borrow();
		if fetch.http.is_some() {
			return Err("something else fetches".into());
		}
		Ok(format!(
			"{lock:?}\n{sources:?}\n{:?} {:?} {:?} {:?}\n{}\n{fetch:?}\n{:?}",
			self.original_ref.to_string(),
			self.resolved_ref.to_string(),
			self.locked_ref.to_string(),
			self.out_path,
			store.visible_text()?,
			store.flake_config.borrow().settings(),
		))
	}

	pub async fn evaluate(
		&self,
		store: &Rc<EvaluatorStore>,
		co: &GenCo,
	) -> Result<Value, ErrorKind> {
		self.call(store, co, false).await
	}

	pub async fn evaluate_inputs(
		&self,
		store: &Rc<EvaluatorStore>,
		co: &GenCo,
	) -> Result<Value, ErrorKind> {
		self.call(store, co, true).await
	}

	async fn call(
		&self,
		store: &Rc<EvaluatorStore>,
		co: &GenCo,
		inputs_only: bool,
	) -> Result<Value, ErrorKind> {
		let (lock, keys) = self.lock_file.to_string_with_keys().map_err(error)?;
		let overrides: Vec<(String, Value)> = self
			.sources
			.iter()
			.map(|(node, (source, dir))| {
				(
					keys[node].clone(),
					Value::attrs(NixAttrs::from_iter([
						("sourceInfo", source.clone()),
						("dir", Value::from(dir.clone())),
					])),
				)
			})
			.collect();
		let import = generators::request_builtin(co, "import").await;
		let helper = generators::request_call_with(
			co,
			import,
			[Value::from("/__corepkgs__/call-flake.nix")],
		)
		.await;
		let final_fetch = super::builtins::final_tree_builtin(store);
		Ok(generators::request_call_with(
			co,
			helper,
			[
				Value::from(lock),
				Value::attrs(NixAttrs::from_iter(overrides)),
				final_fetch,
				Value::Bool(inputs_only),
			],
		)
		.await)
	}
}

/// The attributes that the evaluation gets of a source.
fn source_text(source: &Value) -> Result<String, String> {
	let Value::Attrs(attrs) = source else {
		return Err("a source is not a set".into());
	};
	let mut text = String::new();
	for (name, value) in attrs.iter_sorted() {
		let value = match value {
			Value::String(value) => {
				let mut context: Vec<String> = value
					.iter_context()
					.flat_map(|context| context.iter())
					.map(|element| format!("{element:?}"))
					.collect();
				context.sort_unstable();
				format!("{:?} {context:?}", value.as_bytes())
			}
			Value::Integer(value) => value.to_string(),
			Value::Bool(value) => value.to_string(),
			// To count the revisions asks the repository, and says so.
			Value::Thunk(_) if name.as_bytes() == b"revCount" => "uncounted".into(),
			_ => return Err(format!("a source has another attribute, {name}")),
		};
		text.push_str(&format!("{:?} = {value};", name.as_bytes()));
	}
	Ok(text)
}

#[derive(Clone, Default)]
struct InputSpec {
	reference: Option<FlakeRef>,
	follows: Option<InputAttrPath>,
	is_flake: bool,
	overrides: BTreeMap<String, InputSpec>,
	/// Source directory and input path of the flake declaring this override.
	base: PathBuf,
	parent: InputAttrPath,
}

type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ErrorKind>> + 'a>>;

fn parse_inputs<'a>(
	store: &'a EvaluatorStore,
	co: &'a GenCo,
	value: Value,
	base: &'a Path,
	prefix: &'a [String],
) -> LocalFuture<'a, BTreeMap<String, InputSpec>> {
	Box::pin(async move {
		let value = generators::request_force(co, value).await;
		let attrs = value.to_attrs()?;
		let settings = store.fetch_settings();
		let mut inputs = BTreeMap::new();
		for (name, value) in attrs.iter_sorted() {
			let name = name.to_str()?;
			if name == "self" {
				return Err(error("flake input 'self' attributes are not implemented"));
			}
			let value = generators::request_force(co, value.clone()).await;
			let attrs = value.to_attrs()?;
			let mut spec = InputSpec {
				is_flake: true,
				base: base.to_owned(),
				parent: prefix.to_vec(),
				..InputSpec::default()
			};
			let mut url = None;
			let mut fetch_attrs = Attrs::new();
			for (key, value) in attrs.iter_sorted() {
				let value = generators::request_force(co, value.clone()).await;
				match key.to_str()? {
					"url" => {
						url = Some(if let Value::Path(path) = value {
							format!("path:{}", relative_path(base, path.as_ref()))
						} else {
							string(co, value).await?
						});
					}
					"flake" => spec.is_flake = value.as_bool()?,
					"follows" => {
						let mut target = prefix.to_vec();
						target.extend(
							parse_input_attr_path(&string(co, value).await?).map_err(error)?,
						);
						spec.follows = Some(target);
					}
					"inputs" => {
						spec.overrides = parse_inputs(store, co, value, base, prefix).await?
					}
					key => {
						let attr = match value {
							Value::List(_) if key == "publicKeys" => {
								public_keys_attr(co, value).await?
							}
							Value::String(value) => Attr::String(value.to_str()?.to_owned()),
							Value::Bool(value) => Attr::Bool(value),
							Value::Integer(value) if value >= 0 => Attr::Int(value as u64),
							_ => {
								return Err(error(format!(
									"invalid flake input attribute '{key}'"
								)));
							}
						};
						fetch_attrs.insert(key.into(), attr);
					}
				}
			}
			if fetch_attrs.contains_key("type") {
				if let Some(url) = url {
					fetch_attrs.insert("url".into(), url.into());
				}
				spec.reference =
					Some(FlakeRef::from_attrs(&settings, &fetch_attrs).map_err(error)?);
			} else if !fetch_attrs.is_empty() {
				return Err(error("unexpected flake input attribute"));
			} else if let Some(url) = url {
				spec.reference = Some(
					parse_flake_ref(
						&settings,
						&url,
						ParseOptions {
							allow_missing: true,
							is_flake: spec.is_flake,
							preserve_relative_paths: true,
							..ParseOptions::default()
						},
					)
					.map_err(error)?,
				);
			}
			if spec.reference.is_some() && spec.follows.is_some() {
				return Err(error(
					"flake input has both a flake reference and a follows attribute",
				));
			}
			inputs.insert(name.to_owned(), spec);
		}
		Ok(inputs)
	})
}

fn relative_path(base: &Path, path: &Path) -> String {
	let mut root = base;
	let mut prefix = String::new();
	while !path.starts_with(root) {
		let Some(parent) = root.parent() else {
			return path.to_string_lossy().into_owned();
		};
		root = parent;
		prefix.push_str("../");
	}
	let tail = path.strip_prefix(root).unwrap();
	if tail.as_os_str().is_empty() {
		if prefix.is_empty() {
			return ".".to_owned();
		}
		prefix.pop();
	}
	format!("{prefix}{}", tail.display())
}

/// Resolve `.` and `..` lexically, as `CanonPath` does for relative inputs.
fn normalize(path: &Path) -> PathBuf {
	use std::path::Component;
	let mut result = PathBuf::new();
	for component in path.components() {
		match component {
			Component::CurDir => {}
			Component::ParentDir => {
				if result.parent().is_some() {
					result.pop();
				}
			}
			other => result.push(other),
		}
	}
	result
}

async fn read_inputs(
	store: &EvaluatorStore,
	co: &GenCo,
	base: &Path,
	prefix: &[String],
) -> Result<BTreeMap<String, InputSpec>, ErrorKind> {
	// Report a missing flake.nix as `readFlake` does, so the caller's trace frames apply.
	let flake_file = base.join("flake.nix");
	store.check_visible(&flake_file).map_err(error)?;
	let physical = store.physical_path(&flake_file);
	if std::fs::symlink_metadata(&physical).is_err() {
		if let Some(err) = store.git_source_missing(&flake_file) {
			return Err(error(err));
		}
		let display = if StorePath::from_absolute_path_full(&flake_file).is_ok() {
			&physical
		} else {
			&flake_file
		};
		return Err(error(format!(
			"path '{}' does not exist",
			display.display()
		)));
	}
	let import = generators::request_builtin(co, "import").await;
	let value =
		generators::request_call_with(co, import, [Value::Path(Box::new(base.join("flake.nix")))])
			.await;
	let value = generators::request_force(co, value).await;
	let attrs = value.to_attrs()?;
	let mut inputs = match attrs.select("inputs") {
		Some(value) => {
			let value = generators::request_force(co, value.clone()).await;
			let inputs = value.to_attrs()?;
			let filtered = Value::attrs(NixAttrs::from_iter(
				inputs
					.iter()
					.filter(|(key, _)| key.as_bytes() != b"self")
					.map(|(key, value)| (key.clone(), value.clone())),
			));
			parse_inputs(store, co, filtered, base, prefix).await?
		}
		None => BTreeMap::new(),
	};
	let outputs = attrs.select_required("outputs")?.clone();
	let function_args = generators::request_builtin(co, "functionArgs").await;
	let formals = generators::request_call_with(co, function_args, [outputs]).await;
	for (name, _) in formals.to_attrs()?.iter_sorted() {
		let name = name.to_str()?;
		if name != "self" {
			inputs.entry(name.into()).or_insert(InputSpec {
				is_flake: true,
				base: base.to_owned(),
				parent: prefix.to_vec(),
				..InputSpec::default()
			});
		}
	}
	Ok(inputs)
}

fn read_lock(store: &EvaluatorStore, base: &Path) -> Result<LockFile, ErrorKind> {
	read_lock_file(store, &base.join("flake.lock"))
}

fn read_lock_file(store: &EvaluatorStore, path: &Path) -> Result<LockFile, ErrorKind> {
	let given = path;
	let path = store.physical_path(path);
	let contents = std::fs::read_to_string(&path);
	store.note_file("lock", given, &contents, |contents| {
		noxi_eval::ambient::Seen::Contents(Some(contents.as_bytes()))
	});
	match contents {
		Ok(contents) => {
			LockFile::parse(&store.fetch_settings(), &contents, &path.to_string_lossy())
				.map_err(error)
		}
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(LockFile::default()),
		Err(e) => Err(error(e)),
	}
}

/// A mounted source and the references before and after locking it.
pub struct FetchedSource {
	pub resolved_ref: FlakeRef,
	/// Fetcher attributes before mounting computes and attaches the NAR hash.
	pub fetched_ref: FlakeRef,
	pub locked_ref: FlakeRef,
	/// Logical flake directory, including `dir` when supplied.
	pub out_path: PathBuf,
	pub source_info: Value,
}

pub fn fetch_source(
	store: &EvaluatorStore,
	original: &FlakeRef,
	registries: UseRegistries,
) -> Result<FetchedSource, ErrorKind> {
	let (mount, resolved, mut input, extra) = super::get_cached(store, &original.input, registries)
		.map_err(super::builtins::fetch_error)?;
	let fetched = input.clone();
	let path = super::mount_input(store, &mut input, &original.input, &mount)
		.map_err(super::builtins::fetch_error)?;
	super::record_source(store, "flake", &resolved, &input, &path);
	if input.scheme == Some(noxi_flakeref::input::Scheme::Git) {
		let display = if let Some(filter) = &mount.filter {
			filter.repo.clone()
		} else {
			PathBuf::from(format!("«{input}»"))
		};
		store.register_git_source(path.clone(), display, mount.filter.clone());
	}
	let subdir = if original.subdir.is_empty() {
		noxi_flakeref::input::maybe_get_str_attr(&extra, "dir")
			.map_err(error)?
			.unwrap_or_default()
	} else {
		original.subdir.clone()
	};
	let logical = PathBuf::from(path.to_absolute_path()).join(&subdir);
	let attrs = tree_attrs(&path, &input, false)?;
	Ok(FetchedSource {
		resolved_ref: FlakeRef::new(resolved, &subdir),
		fetched_ref: FlakeRef::new(fetched, &subdir),
		locked_ref: FlakeRef::new(input, subdir),
		out_path: logical,
		source_info: attrs,
	})
}

/// `readFlake`'s error for a source without `flake.nix`, worded by the source's accessor.
fn require_flake_file(
	store: &EvaluatorStore,
	locked: &FlakeRef,
	base: &Path,
) -> Result<(), ErrorKind> {
	use noxi_flakeref::input::Scheme;
	let flake_file = base.join("flake.nix");
	store.check_visible(&flake_file).map_err(error)?;
	let physical = store.physical_path(&flake_file);
	if std::fs::symlink_metadata(&physical).is_ok() {
		return Ok(());
	}
	if let Some(err) = store.git_source_missing(&flake_file) {
		return Err(error(err));
	}
	let relative = Path::new(&locked.subdir).join("flake.nix");
	let url = noxi_flakeref::input::get_str_attr(&locked.input.attrs, "url").ok();
	Err(error(
		match (locked.input.scheme, locked.input.get_source_path(), url) {
			(Some(Scheme::Git), Some(repo), _) => format!(
				"Path '{}' does not exist in Git repository \"{}\".",
				relative.display(),
				repo.display()
			),
			(Some(Scheme::Tarball | Scheme::File), _, Some(url)) => {
				format!("path '«{url}»/{}' does not exist", relative.display())
			}
			_ => format!("path '{}' does not exist", physical.display()),
		},
	))
}

async fn fetch_flake_source(
	store: &EvaluatorStore,
	co: &GenCo,
	original: &FlakeRef,
	registries: UseRegistries,
) -> Result<FetchedSource, ErrorKind> {
	let source = fetch_source(store, original, registries)?;
	let (locked, base) = (&source.locked_ref, &source.out_path);
	require_flake_file(store, locked, base)?;
	let import = generators::request_builtin(co, "import").await;
	let value =
		generators::request_call_with(co, import, [Value::Path(Box::new(base.join("flake.nix")))])
			.await;
	let value = generators::request_force(co, value).await;
	let attrs = value.to_attrs()?;
	let Some(inputs) = attrs.select("inputs") else {
		return Ok(source);
	};
	let inputs = generators::request_force(co, inputs.clone()).await;
	let inputs = inputs.to_attrs()?;
	let Some(self_attrs) = inputs.select("self") else {
		return Ok(source);
	};
	let self_attrs = generators::request_force(co, self_attrs.clone()).await;
	let self_attrs = self_attrs.to_attrs()?;
	let mut updated = locked.clone();
	for (key, value) in self_attrs.iter_sorted() {
		let key = key.to_str()?;
		if !matches!(key, "submodules" | "lfs") {
			return Err(error(format!(
				"flake 'self' attribute '{key}' is not supported"
			)));
		}
		let value = generators::request_force(co, value.clone()).await;
		updated
			.input
			.attrs
			.insert(key.into(), Attr::Bool(value.as_bool()?));
	}
	if updated == *locked {
		return Ok(source);
	}
	nix_compat::log::logger::log(
		nix_compat::log::VerbosityLevel::Debug,
		&format!("refetching input '{updated}' due to self attribute"),
	);
	updated.input.attrs.remove("narHash");
	let updated = fetch_source(store, &updated, UseRegistries::No)?;
	Ok(FetchedSource {
		resolved_ref: source.resolved_ref,
		..updated
	})
}

/// The input names of `getFlake` with every registry, as shell completion
/// reads them: those `flake.nix` declares and the arguments of `outputs`,
/// without locking.
pub async fn input_names(
	store: &EvaluatorStore,
	co: &GenCo,
	reference: &FlakeRef,
) -> Result<Vec<String>, ErrorKind> {
	let source = fetch_flake_source(store, co, reference, UseRegistries::All).await?;
	let inputs = read_inputs(store, co, &source.out_path, &[]).await?;
	Ok(inputs.into_keys().collect())
}

struct Resolver<'a> {
	store: &'a EvaluatorStore,
	co: &'a GenCo,
	options: &'a LockOptions,
	lock: LockFile,
	sources: HashMap<NodeId, (Value, String)>,
	parents: Vec<FlakeRef>,
}

impl Resolver<'_> {
	fn copy_old(
		&mut self,
		old: &LockFile,
		node: NodeId,
		prefix: &[String],
		copied: &mut HashMap<NodeId, NodeId>,
	) -> NodeId {
		if let Some(node) = copied.get(&node) {
			return *node;
		}
		let mut locked = old.nodes[node].locked.clone();
		if let Some(locked) = &mut locked
			&& let Some(parent) = &mut locked.parent_input_attr_path
		{
			parent.splice(0..0, prefix.iter().cloned());
		}
		let new_node = self.lock.add_node(Node {
			inputs: BTreeMap::new(),
			locked,
		});
		copied.insert(node, new_node);
		for (name, edge) in &old.nodes[node].inputs {
			let edge = match edge {
				Edge::Node(child) => Edge::Node(self.copy_old(old, *child, prefix, copied)),
				Edge::Follows(path) => Edge::Follows(prefix.iter().chain(path).cloned().collect()),
			};
			self.lock.nodes[new_node].inputs.insert(name.clone(), edge);
		}
		new_node
	}

	#[allow(clippy::too_many_arguments)]
	fn compute<'a>(
		&'a mut self,
		node: NodeId,
		inputs: BTreeMap<String, InputSpec>,
		mut overrides: BTreeMap<String, InputSpec>,
		prefix: InputAttrPath,
		old: LockFile,
		old_node: NodeId,
		old_prefix: InputAttrPath,
		// Below an input kept from the old lock without fetching it.
		trust: bool,
	) -> LocalFuture<'a, ()> {
		Box::pin(async move {
			// CppNix checks one override map, holding both declared and command-line
			// overrides, for names this flake does not declare.
			let mut missing: BTreeSet<String> = overrides
				.keys()
				.filter(|name| !inputs.contains_key(*name))
				.cloned()
				.collect();
			for path in self.options.override_inputs.keys() {
				if let Some((name, parent)) = path.split_last()
					&& *parent == *prefix
					&& !inputs.contains_key(name)
				{
					missing.insert(name.clone());
				}
			}
			for name in &missing {
				noxi_flakeref::lockfile::warn_override_for_missing(&prefix, name);
			}
			for (name, mut spec) in inputs {
				let path_s = noxi_flakeref::lockfile::print_input_attr_path(
					&prefix
						.iter()
						.cloned()
						.chain([name.clone()])
						.collect::<Vec<_>>(),
				);
				let result: Result<(), ErrorKind> = async {
					let mut path = prefix.clone();
					path.push(name.clone());
					// CLI overrides keep the child flake's declaration in the lock.
					let mut declared = spec.reference.clone();
					if let Some(override_spec) = overrides.remove(&name) {
						if override_spec.reference.is_some() || override_spec.follows.is_some() {
							spec.reference = override_spec.reference;
							spec.follows = override_spec.follows;
							spec.base = override_spec.base;
							spec.parent = override_spec.parent;
						}
						spec.overrides.extend(override_spec.overrides);
					}
					let cli_override = self.options.override_inputs.get(&path);
					if let Some(replacement) = cli_override {
						let cwd = self.store.fetch_config.borrow().cwd.clone();
						spec.reference = Some(
							parse_flake_ref(
								&self.store.fetch_settings(),
								replacement,
								ParseOptions {
									base_dir: Some(&cwd),
									..ParseOptions::default()
								},
							)
							.map_err(error)?,
						);
						spec.follows = None;
						spec.base = cwd;
						spec.parent = Vec::new();
					}
					if let Some(follows) = spec.follows {
						self.lock.nodes[node]
							.inputs
							.insert(name, Edge::Follows(follows));
						return Ok(());
					}
					let settings = self.store.fetch_settings();
					if cli_override.is_some() && declared.is_none() && spec.is_flake {
						declared = Some(
							parse_flake_ref(
								&settings,
								&format!("flake:{name}"),
								ParseOptions::default(),
							)
							.map_err(error)?,
						);
					}
					let original = match spec.reference {
						Some(reference) => reference,
						None => FlakeRef::new(
							Input::from_attrs(
								&settings,
								[
									("type".into(), "indirect".into()),
									("id".into(), name.clone().into()),
								]
								.into(),
							)
							.map_err(error)?,
							"",
						),
					};
					let parent = original.input.is_relative().map(|_| spec.parent.clone());
					let old_child = match old.nodes[old_node].inputs.get(&name) {
						Some(Edge::Node(child)) => Some(*child),
						_ => None,
					};
					let old_locked = old_child.and_then(|child| old.nodes[child].locked.clone());
					// Recreating the root lock does not discard a dependency's own lock.
					let reuse = (!self.options.recreate || !old_prefix.is_empty())
						&& cli_override.is_none()
						&& !self.options.update_inputs.contains(&path)
						&& old_locked.as_ref().is_some_and(|l| {
							l.original_ref.canonicalize() == original.canonicalize()
								&& l.parent_input_attr_path == parent
						});
					let follows_outside = old_child.is_some_and(|child| {
						let mut pending = vec![child];
						let mut seen = BTreeSet::new();
						while let Some(node) = pending.pop() {
							if !seen.insert(node) {
								continue;
							}
							for edge in old.nodes[node].inputs.values() {
								match edge {
									Edge::Node(child) => pending.push(*child),
									Edge::Follows(target) if !target.starts_with(&path) => {
										return true;
									}
									_ => {}
								}
							}
						}
						false
					});
					if reuse
						&& !follows_outside
						// A follows edge in the old lock may come from an override that is gone;
						// CppNix then refetches the input to recompute its edges.
						&& !old.nodes[old_child.unwrap()]
							.inputs
							.values()
							.any(|edge| matches!(edge, Edge::Follows(_)))
						&& spec.overrides.is_empty()
						&& !self
							.options
							.update_inputs
							.iter()
							.any(|update| update.starts_with(&path))
						&& !self
							.options
							.override_inputs
							.keys()
							.any(|update| update.starts_with(&path))
					{
						let child = self.copy_old(
							&old,
							old_child.unwrap(),
							&old_prefix,
							&mut HashMap::new(),
						);
						self.lock.nodes[node].inputs.insert(name, Edge::Node(child));
						return Ok(());
					}
					// CppNix keeps a reused input without fetching it, recomputing its
					// edges from the old lock ("fake inputs") so that new overrides apply.
					// A follows edge whose override has gone forces a refetch, except below
					// an input that was itself kept this way.
					let must_refetch = self
						.options
						.update_inputs
						.iter()
						.any(|update| update.len() > path.len() && update.starts_with(&path));
					if reuse && !must_refetch {
						let old_child = old_child.unwrap();
						let mut fake = BTreeMap::new();
						let mut refetch = false;
						for (child_name, edge) in &old.nodes[old_child].inputs {
							let input = match edge {
								Edge::Node(child) => {
									let Some(locked) = &old.nodes[*child].locked else {
										continue;
									};
									InputSpec {
										reference: Some(locked.original_ref.clone()),
										is_flake: locked.is_flake,
										base: spec.base.clone(),
										parent: path.clone(),
										..InputSpec::default()
									}
								}
								Edge::Follows(target) => {
									let mut override_path = path.clone();
									override_path.push(child_name.clone());
									let overridden =
										spec.overrides.get(child_name).is_some_and(|o| {
											o.reference.is_some() || o.follows.is_some()
										}) || self
											.options
											.override_inputs
											.contains_key(&override_path);
									if !trust && !overridden {
										refetch = true;
										break;
									}
									InputSpec {
										follows: Some(
											old_prefix.iter().chain(target).cloned().collect(),
										),
										..InputSpec::default()
									}
								}
							};
							fake.insert(child_name.clone(), input);
						}
						if !refetch {
							let mut locked = old_locked.clone();
							if let Some(locked) = &mut locked
								&& let Some(parent) = &mut locked.parent_input_attr_path
							{
								parent.splice(0..0, old_prefix.iter().cloned());
							}
							let child = self.lock.add_node(Node {
								inputs: BTreeMap::new(),
								locked,
							});
							self.lock.nodes[node].inputs.insert(name, Edge::Node(child));
							self.compute(
								child,
								fake,
								spec.overrides,
								path,
								old.clone(),
								old_child,
								old_prefix.clone(),
								true,
							)
							.await?;
							return Ok(());
						}
					}
					let reference = if reuse {
						old_locked.as_ref().unwrap().locked_ref.clone()
					} else {
						original.clone()
					};
					if !reuse
						&& !self
							.options
							.allow_unlocked
							.unwrap_or(!self.store.pure_eval())
						&& !reference.input.is_locked(&settings)
						&& reference.input.is_relative().is_none()
					{
						return Err(error(format!(
							"cannot update unlocked flake input '{}' in pure mode",
							path.join("/")
						)));
					}
					// A root-level CLI override can point to the root checkout.
					// Its own inputs use their declarations, so it is a separate
					// graph node. Nested references still need the cycle check.
					let root_override = cli_override.is_some() && self.parents.len() == 1;
					if !root_override && self.parents.contains(&original) {
						return Err(error(format!(
							"found circular import of flake '{original}'"
						)));
					}
					self.parents.push(original.clone());
					let (locked, base, source) = if let Some(relative) =
						reference.input.is_relative()
					{
						(
							reference.clone(),
							normalize(&spec.base.join(relative).join(&reference.subdir)),
							None,
						)
					} else {
						let registries = if settings.use_registries {
							if cli_override.is_some() {
								UseRegistries::All
							} else {
								UseRegistries::Limited
							}
						} else {
							UseRegistries::No
						};
						let source = if spec.is_flake {
							fetch_flake_source(self.store, self.co, &reference, registries).await?
						} else {
							fetch_source(self.store, &reference, registries)?
						};
						(source.locked_ref, source.out_path, Some(source.source_info))
					};
					let child = self.lock.add_node(Node {
						inputs: BTreeMap::new(),
						locked: Some(LockedNode {
							locked_ref: locked.clone(),
							original_ref: if cli_override.is_some() {
								declared.unwrap_or(original)
							} else {
								original
							},
							is_flake: spec.is_flake,
							parent_input_attr_path: parent,
						}),
					});
					self.lock.nodes[node].inputs.insert(name, Edge::Node(child));
					if let Some(source) = source {
						self.sources.insert(child, (source, locked.subdir));
					}
					if spec.is_flake {
						let child_inputs = read_inputs(self.store, self.co, &base, &path).await?;
						let (child_old, child_old_node, child_old_prefix) = if reuse {
							(old.clone(), old_child.unwrap(), old_prefix.clone())
						} else {
							(read_lock(self.store, &base)?, ROOT, path.clone())
						};
						self.compute(
							child,
							child_inputs,
							spec.overrides,
							path,
							child_old,
							child_old_node,
							child_old_prefix,
							false,
						)
						.await?;
					}
					self.parents.pop();
					Ok(())
				}
				.await;
				result.map_err(|e| e.context(format!("updating the flake input '{path_s}'")))?;
			}
			Ok(())
		})
	}
}

/// Parse a reference using the caller's fetch settings and working directory.
pub fn parse_reference(store: &EvaluatorStore, reference: &str) -> Result<FlakeRef, ErrorKind> {
	let settings = store.fetch_settings();
	let cwd = store.fetch_config.borrow().cwd.clone();
	let cwd = if cwd.as_os_str().is_empty() {
		std::env::current_dir().map_err(error)?
	} else {
		cwd
	};
	parse_flake_ref(
		&settings,
		reference,
		ParseOptions {
			base_dir: Some(&cwd),
			..ParseOptions::default()
		},
	)
	.map_err(error)
}

/// Resolve without writing; `builtins.getFlake` never writes a lock file.
pub async fn lock_flake(
	store: &EvaluatorStore,
	co: &GenCo,
	reference: &str,
	options: &LockOptions,
) -> Result<LockedFlake, ErrorKind> {
	let _span = noxi_telemetry::diag::span("noxi.flake.lock");
	let settings = store.fetch_settings();
	let original = parse_reference(store, reference)?;
	if store.pure_eval()
		&& options.allow_unlocked != Some(true)
		&& !original.input.is_locked(&settings)
	{
		return Err(error(format!(
			"cannot call 'getFlake' on unlocked flake reference '{reference}', at (none) (use --impure to override)"
		)));
	}
	let source = fetch_flake_source(
		store,
		co,
		&original,
		if settings.use_registries {
			UseRegistries::All
		} else {
			UseRegistries::No
		},
	)
	.await?;
	lock_source(store, co, original, source, options).await
}

/// A path value already has an accessor. Reuse its store object and relative
/// directory directly, without fetching or creating a new source snapshot.
pub(crate) async fn lock_flake_path(
	store: &EvaluatorStore,
	co: &GenCo,
	path: &Path,
) -> Result<LockedFlake, ErrorKind> {
	let flake_file = path.join("flake.nix");
	store.check_visible(&flake_file).map_err(error)?;
	if !store.physical_path(&flake_file).exists() {
		return Err(error(format!(
			"path '{}' does not exist",
			flake_file.display()
		)));
	}
	let (root, dir) = StorePath::from_absolute_path_full(path)
		.map_err(|_| error(format!("path '{}' is not in the Nix store", path.display())))?;
	let dir = dir
		.to_str()
		.ok_or_else(|| error("flake directory is not UTF-8"))?;
	let input = Input::from_attrs(
		&store.fetch_settings(),
		[
			("type".into(), "path".into()),
			("path".into(), root.to_absolute_path().into()),
		]
		.into(),
	)
	.map_err(error)?;
	let reference = FlakeRef::new(input.clone(), dir);
	let source = FetchedSource {
		resolved_ref: reference.clone(),
		fetched_ref: reference.clone(),
		locked_ref: reference.clone(),
		out_path: path.to_owned(),
		source_info: tree_attrs(&root, &input, false)?,
	};
	lock_source(store, co, reference, source, &LockOptions::default()).await
}

async fn lock_source(
	store: &EvaluatorStore,
	co: &GenCo,
	original: FlakeRef,
	source: FetchedSource,
	options: &LockOptions,
) -> Result<LockedFlake, ErrorKind> {
	let out_path = &source.out_path;
	let import = generators::request_builtin(co, "import").await;
	let flake = generators::request_call_with(
		co,
		import,
		[Value::Path(Box::new(out_path.join("flake.nix")))],
	)
	.await;
	let flake = generators::request_force(co, flake).await;
	let description = match flake.to_attrs()?.select("description") {
		Some(value) => Some(string(co, value.clone()).await?),
		None => None,
	};
	if options.apply_nix_config
		&& let Some(config) = flake.to_attrs()?.select("nixConfig")
	{
		super::flake_config::read_and_apply(store, co, config.clone(), &original).await?;
	}
	let inputs = read_inputs(store, co, out_path, &[]).await?;
	let manifest = RootManifest {
		inputs,
		description,
		lock_name: "flake.lock",
	};
	resolve_source(store, co, original, source, options, manifest).await
}

/// Lock declarations for a live local project without requiring a synthetic flake.
pub async fn lock_project(
	store: &EvaluatorStore,
	co: &GenCo,
	root: &Path,
	inputs: Value,
	options: &LockOptions,
) -> Result<LockedFlake, ErrorKind> {
	let root_str = root
		.to_str()
		.ok_or_else(|| error("project directory is not UTF-8"))?;
	let input = Input::from_attrs(
		&store.fetch_settings(),
		[
			("type".into(), "path".into()),
			("path".into(), root_str.into()),
		]
		.into(),
	)
	.map_err(error)?;
	let reference = FlakeRef::new(input, "");
	let source = FetchedSource {
		resolved_ref: reference.clone(),
		fetched_ref: reference.clone(),
		locked_ref: reference.clone(),
		out_path: root.to_owned(),
		source_info: Value::attrs(NixAttrs::from_iter([(
			"outPath",
			Value::Path(Box::new(root.to_owned())),
		)])),
	};
	let inputs = parse_inputs(store, co, inputs, root, &[]).await?;
	let manifest = RootManifest {
		inputs,
		description: None,
		lock_name: "devenv.lock",
	};
	resolve_source(store, co, reference, source, options, manifest).await
}

struct RootManifest {
	inputs: BTreeMap<String, InputSpec>,
	description: Option<String>,
	lock_name: &'static str,
}

async fn resolve_source(
	store: &EvaluatorStore,
	co: &GenCo,
	original: FlakeRef,
	source: FetchedSource,
	options: &LockOptions,
	manifest: RootManifest,
) -> Result<LockedFlake, ErrorKind> {
	let settings = store.fetch_settings();
	let FetchedSource {
		resolved_ref,
		locked_ref,
		out_path,
		source_info: source,
		..
	} = source;
	let (original_lock_file, resolver) = async {
		if !settings.allow_dirty && options.reference_lock_file.is_some() {
			return Err(error(
				"reference lock file was provided, but the `allow-dirty` setting is set to false",
			));
		}
		// A missing reference lock file reads as an empty lock, as in CppNix.
		let old = match &options.reference_lock_file {
			Some(path) => {
				let text = if path.exists() {
					std::fs::read_to_string(path)
				} else {
					Err(std::io::ErrorKind::NotFound.into())
				};
				let place = std::path::absolute(path).unwrap_or_else(|_| path.clone());
				store.note_file("lock", &place, &text, |text| {
					noxi_eval::ambient::Seen::Contents(Some(text.as_bytes()))
				});
				match text {
					Ok(text) => {
						LockFile::parse(&settings, &text, &path.to_string_lossy()).map_err(error)?
					}
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => LockFile::default(),
					Err(e) => return Err(error(e)),
				}
			}
			None => read_lock_file(store, &out_path.join(manifest.lock_name))?,
		};
		let original_lock_file = old.clone();
		let mut resolver = Resolver {
			store,
			co,
			options,
			lock: LockFile::default(),
			sources: [(ROOT, (source, locked_ref.subdir.clone()))].into(),
			parents: vec![original.clone()],
		};
		resolver
			.compute(
				ROOT,
				manifest.inputs,
				BTreeMap::new(),
				Vec::new(),
				old,
				ROOT,
				Vec::new(),
				false,
			)
			.await?;
		// CppNix records the input paths it visits while computing locks: inputs reached
		// through locked nodes, plus the final follows edge for overrides.
		let used = |path: &[String], follows_last: bool| {
			let mut node = ROOT;
			for (i, name) in path.iter().enumerate() {
				match resolver.lock.nodes[node].inputs.get(name) {
					Some(Edge::Node(child)) => node = *child,
					Some(Edge::Follows(_)) if follows_last && i + 1 == path.len() => return true,
					_ => return false,
				}
			}
			true
		};
		for (path, reference) in &options.override_inputs {
			if !used(path, true) {
				noxi_flakeref::warn(&format!(
					"the flag '--override-input {} {reference}' does not match any input",
					path.join("/")
				));
			}
		}
		for path in &options.update_inputs {
			if !used(path, false) {
				noxi_flakeref::warn(&format!(
					"'{}' does not match any input of this flake",
					path.join("/")
				));
			}
		}
		resolver.lock.check().map_err(error)?;
		Ok::<_, ErrorKind>((original_lock_file, resolver))
	}
	.await
	.map_err(|e| e.context(format!("updating the lock file of flake '{locked_ref}'")))?;
	Ok(LockedFlake {
		lock_file: resolver.lock,
		original_lock_file,
		original_ref: original,
		resolved_ref,
		locked_ref,
		out_path,
		description: manifest.description,
		sources: resolver.sources,
	})
}
