//! What realising some paths would take, following CppNix 2.35.2's
//! `Store::queryMissing` in `misc.cc`.

use std::collections::{BTreeMap, BTreeSet};

use crate::backend::DerivationStores;
use bstr::BString;
use nix_compat::derivation::OutputName;
use nix_compat::store_path::StorePath;
use noxi_store::LocalStore;
use noxi_store::binary_cache::BinaryCache;

use crate::error::{BuildError, Result};
use crate::options::{self, DerivationOptions};

/// A path to realise: a store path, or outputs of a derivation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DerivedPath {
	Opaque(StorePath),
	/// `None` means all outputs (`drv^*`).
	Built {
		drv_path: StorePath,
		outputs: Option<BTreeSet<String>>,
	},
}

impl DerivedPath {
	/// `DerivedPath::parseLegacy`: `PATH`, or `DRV!OUTPUTS` with `*` or a
	/// comma-separated list.
	pub fn parse_legacy(s: &str, parse: impl Fn(&str) -> Result<StorePath>) -> Result<Self> {
		match s.rsplit_once('!') {
			None => Ok(DerivedPath::Opaque(parse(s)?)),
			Some((drv, outputs)) => Ok(DerivedPath::Built {
				drv_path: parse(drv)?,
				outputs: if outputs == "*" {
					None
				} else {
					Some(outputs.split(',').map(str::to_owned).collect())
				},
			}),
		}
	}
}

pub use noxi_store::Missing;

/// The derivations among dynamic inputs of a derivation to be built.
fn ignored_dynamic(
	producer: &str,
	children: &BTreeMap<OutputName, nix_compat::cppnix_json::derivation::InputNode>,
	ignored: &mut BTreeSet<String>,
) {
	for (output, child) in children {
		let drv = format!("{producer}^{output}");
		if !child.outputs.is_empty() {
			ignored.insert(drv.clone());
		}
		ignored_dynamic(&drv, &child.dynamic_outputs, ignored);
	}
}

/// `queryMissing`.
pub fn query_missing(
	store: &LocalStore,
	substituters: &[BinaryCache],
	use_substitutes: bool,
	always_allow_substitutes: bool,
	targets: &[DerivedPath],
) -> Result<Missing> {
	query_missing_with_eval(
		DerivationStores {
			build: store,
			eval: None,
		},
		substituters,
		use_substitutes,
		always_allow_substitutes,
		targets,
	)
}

pub(crate) fn query_missing_with_eval(
	stores: DerivationStores<'_>,
	substituters: &[BinaryCache],
	use_substitutes: bool,
	always_allow_substitutes: bool,
	targets: &[DerivedPath],
) -> Result<Missing> {
	let store = stores.build;
	let mut res = Missing::default();
	let mut visited = BTreeSet::new();
	let mut todo: Vec<DerivedPath> = targets.to_vec();
	let prefetch_enabled = use_substitutes
		&& store.config().substitution_jobs() > 1
		&& store.config().narinfo_cache_positive_ttl != 0
		&& store.config().narinfo_cache_negative_ttl != 0
		&& substituters.first().is_some_and(|cache| {
			cache.uri().starts_with("http://") || cache.uri().starts_with("https://")
		});
	let prefetch = |paths: Vec<StorePath>| {
		if use_substitutes && let Some(cache) = substituters.first() {
			let paths: Vec<_> = paths
				.into_iter()
				.filter(|path| !store.is_valid_path(path).unwrap_or(true))
				.collect();
			cache.prefetch_path_info(&paths, store.config().substitution_jobs());
		}
	};
	if prefetch_enabled {
		prefetch(
			targets
				.iter()
				.filter_map(|target| match target {
					DerivedPath::Opaque(path) => Some(path.clone()),
					_ => None,
				})
				.collect(),
		);
	}
	let substitutable = |path: &StorePath| -> Option<(u64, u64, BTreeSet<StorePath>)> {
		if !use_substitutes {
			return None;
		}
		substituters.iter().find_map(|cache| {
			let cached = cache.query_path_info(path).ok().flatten()?;
			Some((
				cached.file_size.unwrap_or(0),
				cached.info.nar_size,
				cached.info.references,
			))
		})
	};
	while let Some(req) = todo.pop() {
		if !visited.insert(req.clone()) {
			continue;
		}
		match req {
			DerivedPath::Opaque(path) => {
				if store.is_valid_path(&path)? {
					continue;
				}
				match substitutable(&path) {
					None => {
						res.unknown.insert(path);
					}
					Some((download, nar, references)) => {
						if prefetch_enabled {
							prefetch(
								references
									.iter()
									.filter(|path| {
										!visited.contains(&DerivedPath::Opaque((*path).clone()))
									})
									.cloned()
									.collect(),
							);
						}
						res.will_substitute.insert(path);
						res.download_size += download;
						res.nar_size += nar;
						todo.extend(references.into_iter().map(DerivedPath::Opaque));
					}
				}
			}
			DerivedPath::Built { drv_path, outputs } => {
				if !stores.owner(&drv_path)?.is_valid_path(&drv_path)? {
					res.unknown.insert(drv_path);
					continue;
				}
				let build_drv = stores.read(&drv_path)?;
				let drv = &build_drv.basic;
				let output_map = stores.outputs(&drv_path)?;
				let mut invalid = BTreeSet::new();
				let mut unknown_output = false;
				let mut unknown_names = Vec::new();
				for (name, path) in output_map {
					let wanted = outputs.as_ref().is_none_or(|o| o.contains(&name));
					if wanted {
						match path {
							Some(path) if !store.is_valid_path(&path)? => {
								invalid.insert(path);
							}
							None => {
								unknown_output = true;
								unknown_names.push(name.clone());
							}
							_ => {}
						}
					}
				}
				if invalid.is_empty() && !unknown_output {
					continue;
				}
				let env: BTreeMap<BString, BString> = drv
					.environment()
					.iter()
					.filter(|(k, _)| k.as_slice() != b"__json")
					.map(|(k, v)| (k.clone(), v.clone()))
					.collect();
				let parsed = options::structured_attrs(drv.environment())?;
				let drv_options = DerivationOptions::new(
					&env,
					parsed.as_ref(),
					drv.input_derivations(),
					store.config().ca_derivations,
					&mut Vec::new(),
				)
				.map_err(|e| {
					BuildError::Other(format!(
						"{e}\n… while parsing derivation '{}'",
						drv_path.to_absolute_path()
					))
				})?;
				// Unknown output paths may be known to a substituter through a
				// realisation.
				if unknown_output
					&& use_substitutes
					&& store.config().ca_derivations
					&& drv_options.substitutes_allowed(always_allow_substitutes)
				{
					unknown_output = false;
					for name in &unknown_names {
						let found = substituters.iter().find_map(|cache| {
							cache.query_realisation(&drv_path, name).ok().flatten()
						});
						match found {
							Some(realisation) => {
								if !store.is_valid_path(&realisation.out_path)? {
									invalid.insert(realisation.out_path);
								}
							}
							None => {
								unknown_output = true;
								break;
							}
						}
					}
				}
				let mut must_build = true;
				if !unknown_output
					&& use_substitutes
					&& drv_options.substitutes_allowed(always_allow_substitutes)
				{
					let found: Vec<StorePath> = invalid
						.iter()
						.filter(|p| substitutable(p).is_some())
						.cloned()
						.collect();
					if found.len() == invalid.len() {
						must_build = false;
						todo.extend(found.into_iter().map(DerivedPath::Opaque));
					}
				}
				if must_build {
					res.will_build.insert(drv_path.clone());
					for (input, names) in drv.input_derivations() {
						if let Some(children) = build_drv.dynamic.get(input) {
							ignored_dynamic(
								&input.to_absolute_path(),
								children,
								&mut res.ignored_dynamic,
							);
						}
						if names.is_empty() {
							continue;
						}
						todo.push(DerivedPath::Built {
							drv_path: input.clone(),
							outputs: Some(names.iter().map(|n| n.to_string()).collect()),
						});
					}
				}
			}
		}
	}
	Ok(res)
}
