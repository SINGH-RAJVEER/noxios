//! `nix-env` user environments, following CppNix 2.35.2's `user-env.cc`
//! and the parts of `get-drvs.cc` and `names.cc` that read them.
//!
//! An environment's `manifest.nix` lists its elements as derivation-like
//! attribute sets. The evaluator reads it, and a new manifest is printed
//! as CppNix's `printAmbiguous` prints it, added to the store, and built
//! into a symlink tree by `builtin:buildenv`.

mod package_query;

pub(crate) use package_query::{Fields as QueryFields, Metadata};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nix_compat::store_path::StorePath;
use noxi_eval::{AmbiguousUnshared, NixAttrs, NixList, Value};
use noxi_store::{DerivedPath, Store, profiles};

use crate::cli::Failure;
use crate::instantiate::{self, Options};

/// CppNix's `buildenv.nix`, the user environment builder expression.
const BUILDENV_NIX: &str = r#"{ derivations, manifest }:

derivation {
  name = "user-environment";
  system = "builtin";
  builder = "builtin:buildenv";

  inherit manifest;

  # !!! grmbl, need structured data for passing this in a clean way.
  derivations = map (
    d:
    [
      (d.meta.active or "true")
      (d.meta.priority or 5)
      (builtins.length d.outputs)
    ]
    ++ map (output: builtins.getAttr output d) d.outputs
  ) derivations;

  # Building user environments remotely just causes huge amounts of
  # network traffic, so don't do that.
  preferLocalBuild = true;

  # Also don't bother substituting.
  allowSubstitutes = false;
}
"#;

/// The installed elements as `queryInstalled` and `PackageInfo` read
/// them: `meta` keeps the attributes `checkMeta` accepts.
const READ_MANIFEST: &str = r#"manifest:
let
  checkMeta = v:
    if builtins.isList v then builtins.all checkMeta v
    else if builtins.isAttrs v then !(v ? outPath) && builtins.all (n: checkMeta v.${n}) (builtins.attrNames v)
    else builtins.isInt v || builtins.isBool v || builtins.isString v || builtins.isFloat v;
  isDerivation = v: builtins.isAttrs v && v ? type && v.type == "derivation";
  metaOf = e: if e ? meta && builtins.isAttrs e.meta
    then builtins.listToAttrs (builtins.concatMap
      (n: if checkMeta e.meta.${n} then [ { name = n; value = e.meta.${n}; } ] else [ ])
      (builtins.attrNames e.meta))
    else { };
  outputsOf = e: if e ? outputs
    then builtins.listToAttrs (builtins.concatMap
      (o: if e ? ${o} && e.${o} ? outPath then [ { name = o; value = toString e.${o}.outPath; } ] else [ ])
      e.outputs)
    else { out = toString e.outPath; };
  toInstall = e: let all = outputsOf e; meta = metaOf e; in
    if e.outputSpecified or false then { ${e.outputName or "out"} = all.${e.outputName or "out"}; }
    else if meta ? outputsToInstall then builtins.listToAttrs (map (o: { name = o; value = all.${o}; }) meta.outputsToInstall)
    else all;
in map (e: {
  attrPath = e.__noxiAttrPath or "";
  outputName = e.outputName or "";
  name = e.name;
  system = e.system or "unknown";
  outPath = toString e.outPath;
  drvPath = if e ? drvPath then toString e.drvPath else null;
  outputs = outputsOf e;
  install = toInstall e;
  meta = metaOf e;
}) (builtins.filter isDerivation (import manifest))
"#;

/// One element of a user environment, as `PackageInfo` sees it.
#[derive(Clone, Debug)]
pub struct Element {
	pub name: String,
	pub attr_path: String,
	pub output_name: String,
	/// `querySystem`; empty for a store path given on the command line.
	pub system: String,
	pub out_path: StorePath,
	pub drv_path: Option<StorePath>,
	/// `queryOutputs(true, false)`.
	pub outputs: BTreeMap<String, StorePath>,
	/// `queryOutputs(true, true)`: the outputs installed.
	pub install: BTreeMap<String, StorePath>,
	/// Output selection errors are reported after building the components.
	install_error: Option<Box<noxi_eval::Error>>,
	/// The valid `meta` attributes.
	pub meta: Value,
}

impl Element {
	/// The element for a store path argument, as `queryInstSources` makes
	/// it for `srcStorePaths`.
	pub fn from_store_path(store: &dyn Store, path: StorePath) -> Result<Self, Failure> {
		let name = path.name().to_owned();
		let (out_path, drv_path) = if name.ends_with(".drv") {
			let outputs = store.known_derivation_outputs(&path)?;
			let out = outputs.get("out").cloned().ok_or_else(|| {
				Failure::Error(format!(
					"derivation '{}' does not have an output named 'out'",
					path.to_absolute_path()
				))
			})?;
			(out, Some(path))
		} else {
			(path, None)
		};
		let outputs = BTreeMap::from([("out".to_owned(), out_path.clone())]);
		Ok(Self {
			name,
			attr_path: String::new(),
			output_name: String::new(),
			system: String::new(),
			out_path,
			drv_path,
			install: outputs.clone(),
			install_error: None,
			outputs,
			meta: Value::attrs(NixAttrs::empty()),
		})
	}

	pub fn meta(&self, name: &str) -> Option<Value> {
		self.meta.to_attrs().ok()?.select(name).map(forced)
	}

	/// `setMeta`: replace one meta attribute.
	pub fn set_meta(&mut self, name: &str, value: Value) {
		let mut attrs: Vec<(String, Value)> = self
			.meta
			.to_attrs()
			.map(|attrs| {
				attrs
					.iter_sorted()
					.filter(|(n, _)| n.as_bytes() != name.as_bytes())
					.map(|(n, v)| {
						(
							String::from_utf8_lossy(n.as_bytes()).into_owned(),
							v.clone(),
						)
					})
					.collect()
			})
			.unwrap_or_default();
		attrs.push((name.to_owned(), value));
		self.meta = Value::attrs(NixAttrs::from_iter(attrs));
	}

	/// `queryMetaBool`.
	pub fn meta_bool(&self, name: &str, default: bool) -> bool {
		match self.meta(name) {
			Some(Value::Bool(b)) => b,
			Some(Value::String(s)) if s.as_bytes() == b"true" => true,
			Some(Value::String(s)) if s.as_bytes() == b"false" => false,
			_ => default,
		}
	}

	/// The attribute set `createUserEnv` writes for this element.
	fn manifest_value(&self, keep_derivations: bool) -> Value {
		let string = |s: &str| Value::from(s);
		let mut attrs: Vec<(String, Value)> = vec![
			("type".to_owned(), string("derivation")),
			("name".to_owned(), string(&self.name)),
			(
				"outPath".to_owned(),
				string(&self.out_path.to_absolute_path()),
			),
			("meta".to_owned(), self.meta.clone()),
		];
		if !self.system.is_empty() {
			attrs.push(("system".to_owned(), string(&self.system)));
		}
		if keep_derivations && let Some(drv) = &self.drv_path {
			attrs.push(("drvPath".to_owned(), string(&drv.to_absolute_path())));
		}
		let mut names = Vec::new();
		for (name, path) in &self.install {
			names.push(string(name));
			attrs.push((
				name.clone(),
				Value::attrs(NixAttrs::from_iter([(
					"outPath",
					string(&path.to_absolute_path()),
				)])),
			));
		}
		attrs.push(("outputs".to_owned(), Value::List(NixList::from(names))));
		Value::attrs(NixAttrs::from_iter(attrs))
	}
}

/// CppNix's `DrvName`: a name split before the first `-` that is not
/// followed by a letter.
#[derive(Clone, Debug)]
pub struct DrvName {
	pub name: String,
	pub version: String,
}

impl DrvName {
	pub fn new(s: &str) -> Self {
		let bytes = s.as_bytes();
		for i in 0..bytes.len() {
			if bytes[i] == b'-' && i + 1 < bytes.len() && !bytes[i + 1].is_ascii_alphabetic() {
				return Self {
					name: s[..i].to_owned(),
					version: s[i + 1..].to_owned(),
				};
			}
		}
		Self {
			name: s.to_owned(),
			version: String::new(),
		}
	}

	/// `DrvName::matches`: the name is a whole-string extended regular
	/// expression unless it is `*`.
	pub fn matches(&self, other: &DrvName) -> bool {
		if self.name != "*" {
			match regex::Regex::new(&format!("^(?:{})$", self.name)) {
				Ok(re) if re.is_match(&other.name) => {}
				Ok(_) => return false,
				Err(_) => {
					if self.name != other.name {
						return false;
					}
				}
			}
		}
		self.version.is_empty() || self.version == other.version
	}
}

fn evaluation_options(settings: &nix_compat::nixcpp::settings::Settings, expr: String) -> Options {
	Options {
		eval: true,
		strict: true,
		from_args: true,
		inputs: vec![expr],
		settings: settings.clone(),
		..Options::default()
	}
}

fn string_of(value: &Value) -> Result<String, Failure> {
	let s = value.to_str().map_err(|e| Failure::Error(format!("{e}")))?;
	Ok(String::from_utf8_lossy(s.as_bytes()).into_owned())
}

fn store_path_of(value: &Value) -> Result<StorePath, Failure> {
	let s = value
		.to_contextful_str()
		.map_err(|e| Failure::Error(e.to_string()))?;
	let s = String::from_utf8_lossy(s.as_bytes()).into_owned();
	StorePath::from_absolute_path(s.as_bytes())
		.map(|p| p.to_owned())
		.map_err(|_| Failure::Error(format!("path '{s}' is not in the Nix store")))
}

/// The value behind any evaluated thunks.
fn forced(value: &Value) -> Value {
	match value {
		Value::Thunk(thunk) => forced(&thunk.value()),
		value => value.clone(),
	}
}

fn select(attrs: &NixAttrs, name: &str) -> Result<Value, Failure> {
	attrs
		.select(name)
		.map(forced)
		.ok_or_else(|| Failure::Error(format!("attribute '{name}' missing")))
}

fn path_map(value: &Value) -> Result<BTreeMap<String, StorePath>, Failure> {
	let attrs = value
		.to_attrs()
		.map_err(|e| Failure::Error(format!("{e}")))?;
	let mut map = BTreeMap::new();
	for (name, path) in attrs.iter_sorted() {
		map.insert(
			String::from_utf8_lossy(name.as_bytes()).into_owned(),
			store_path_of(path)?,
		);
	}
	Ok(map)
}

/// `queryInstalled`: the elements of the environment `profile` names.
/// `Err(Ok(code))` is an evaluation failure, already reported.
pub fn query_installed(
	settings: &nix_compat::nixcpp::settings::Settings,
	cwd: &Path,
	profile: &Path,
) -> Result<Result<Vec<Element>, ExitCode>, Failure> {
	if std::fs::symlink_metadata(profile.join("manifest.json")).is_ok() {
		return Err(Failure::Error(format!(
			"profile \"{}\" is incompatible with 'nix-env'; please use 'nix profile' instead",
			profile.display()
		)));
	}
	let manifest = profile.join("manifest.nix");
	if std::fs::symlink_metadata(&manifest).is_err() {
		return Ok(Ok(Vec::new()));
	}
	query_manifest(settings, cwd, &manifest)
}

/// Read a resolved legacy manifest, including one in a diverted store.
pub fn query_manifest(
	settings: &nix_compat::nixcpp::settings::Settings,
	cwd: &Path,
	manifest: &Path,
) -> Result<Result<Vec<Element>, ExitCode>, Failure> {
	let manifest = std::fs::canonicalize(manifest)?;
	let expr = format!(
		"({READ_MANIFEST}) {}",
		crate::instantiate::nix_string_literal(&manifest.to_string_lossy())
	);
	let evaluated = match instantiate::evaluate(&evaluation_options(settings, expr), cwd) {
		Ok(evaluated) => evaluated,
		Err(code) => return Ok(Err(code)),
	};
	read_elements(&evaluated.results, &mut BTreeMap::new())
}

fn read_elements(
	results: &[Value],
	install_errors: &mut BTreeMap<String, noxi_eval::Error>,
) -> Result<Result<Vec<Element>, ExitCode>, Failure> {
	let list = results
		.first()
		.and_then(|v| v.to_list().ok())
		.ok_or_else(|| Failure::Error("the manifest is not a list".to_owned()))?;
	let mut elements = Vec::new();
	for value in list.iter() {
		let attrs = value
			.to_attrs()
			.map_err(|e| Failure::Error(format!("{e}")))?;
		let drv_path = match select(&attrs, "drvPath")? {
			Value::Null => None,
			value => Some(store_path_of(&value)?),
		};
		let attr_path = string_of(&select(&attrs, "attrPath")?)?;
		elements.push(Element {
			install_error: install_errors.remove(&attr_path).map(Box::new),
			attr_path,
			output_name: string_of(&select(&attrs, "outputName")?)?,
			name: string_of(&select(&attrs, "name")?)?,
			system: string_of(&select(&attrs, "system")?)?,
			out_path: store_path_of(&select(&attrs, "outPath")?)?,
			drv_path,
			outputs: path_map(&select(&attrs, "outputs")?)?,
			install: path_map(&select(&attrs, "install")?)?,
			meta: select(&attrs, "meta")?,
		});
	}
	Ok(Ok(elements))
}

/// Evaluate a source expression and read the fields requested for a query.
pub(crate) fn query_available(
	options: &Options,
	cwd: &Path,
	root: &str,
	fields: QueryFields,
) -> Result<Result<Vec<Element>, ExitCode>, Failure> {
	query_expression_impl(options, cwd, root, fields)
}

/// Evaluate a source expression for an install or upgrade.
pub fn query_expression(
	options: &Options,
	cwd: &Path,
	root: &str,
) -> Result<Result<Vec<Element>, ExitCode>, Failure> {
	query_expression_impl(
		options,
		cwd,
		root,
		QueryFields {
			paths: true,
			out_path: true,
			drv_path: true,
			meta: Metadata::All,
			install: true,
		},
	)
}

fn query_expression_impl(
	options: &Options,
	cwd: &Path,
	root: &str,
	fields: QueryFields,
) -> Result<Result<Vec<Element>, ExitCode>, Failure> {
	// Package discovery skips assertions and throws while inspecting an
	// individual candidate. Importing or auto-calling the root can still fail.
	let collect = r#"auto: root: let
		autoCall = v: v (builtins.intersectAttrs (builtins.functionArgs v) auto);
		walk = path: top: v:
			let
				kind = builtins.tryEval (
					if builtins.isFunction v then "function"
					else if builtins.isAttrs v && (v.type or "") == "derivation" then builtins.seq (v.name or null) "derivation"
					else if builtins.isList v then "list"
					else if builtins.isAttrs v && (top || (v.recurseForDerivations or false)) then "attrs"
					else "");
			in
				if !kind.success then []
				else if kind.value == "function" then walk path top (autoCall v)
				else if kind.value == "derivation" then [ [ path v ] ]
				else if kind.value == "list" && top then builtins.concatLists (builtins.genList
					(i: let index = toString i; in walk (if path == "" then index else path + "." + index) true (builtins.elemAt v i))
					(builtins.length v))
				else if kind.value == "attrs" then builtins.concatMap
					(n: if n == "recurseForDerivations" then [] else walk (if path == "" then n else path + "." + n) (v ? _combineChannels) v.${n}) (builtins.attrNames v)
				else [];
		rootValue = if builtins.isFunction root then autoCall root else root;
	in if builtins.isAttrs rootValue || builtins.isList rootValue
		then walk "" true rootValue
		else null"#;

	let mut options = options.clone();
	options.from_args = true;
	options.eval = true;
	options.strict = true;
	let auto = options
		.auto_args
		.iter()
		.map(|(name, arg)| {
			format!(
				"{} = {};",
				instantiate::nix_string_literal(name),
				match arg {
					instantiate::AutoArg::Expr(e) => format!("({e})"),
					instantiate::AutoArg::Str(s) => instantiate::nix_string_literal(s),
				}
			)
		})
		.collect::<Vec<_>>()
		.join(" ");
	options.inputs = vec![format!(
		"__noxi_package_query (({collect}) {{ {auto} }} ({root}))"
	)];
	let diagnostics = std::rc::Rc::new(std::cell::RefCell::new(
		package_query::Diagnostics::default(),
	));
	let evaluated = match instantiate::evaluate_with_builtins(&options, cwd, |source| {
		package_query::builtins::builtins(package_query::Query {
			fields,
			source,
			diagnostics: diagnostics.clone(),
		})
	}) {
		Ok(value) => value,
		Err(code) => return Ok(Err(code)),
	};
	let mut diagnostics = diagnostics.borrow_mut();
	if let Some(error) = diagnostics.query.take() {
		instantiate::print_evaluation_error(&error, &options.settings);
		return Ok(Err(ExitCode::FAILURE));
	}
	read_elements(&evaluated.results, &mut diagnostics.install)
}

/// `optimisticLockProfile`: the profile's link target, to notice another
/// process switching it.
pub fn lock_token(profile: &Path) -> PathBuf {
	std::fs::read_link(profile).unwrap_or_default()
}

/// `createUserEnv`: build an environment of `elements` and make it the
/// profile's new generation. `Ok(false)` means the profile changed since
/// `token` was taken, and the caller should start again.
pub fn create_user_env(
	store: &dyn Store,
	settings: &nix_compat::nixcpp::settings::Settings,
	store_uri: Option<&str>,
	cwd: &Path,
	elements: &[Element],
	profile: &Path,
	keep_derivations: bool,
	token: &Path,
) -> Result<Result<bool, ExitCode>, Failure> {
	let to_build: Vec<DerivedPath> = elements
		.iter()
		.filter_map(|e| e.drv_path.clone())
		.map(|drv| DerivedPath::Built {
			drv,
			outputs: BTreeSet::new(),
		})
		.collect();
	store.build_paths(&to_build)?;

	let mut references = BTreeSet::new();
	let mut values = Vec::new();
	for element in elements {
		if let Some(error) = &element.install_error {
			instantiate::print_evaluation_error(error, settings);
			return Ok(Err(ExitCode::FAILURE));
		}
		for path in element.install.values() {
			// Needed when installing store paths, such as
			// `nix-env -i /nix/store/abcd...-foo`.
			store.add_temp_root(path)?;
			store.ensure_path(path)?;
			references.insert(path.clone());
		}
		if keep_derivations && let Some(drv) = &element.drv_path {
			references.insert(drv.clone());
		}
		values.push(element.manifest_value(keep_derivations));
	}
	let manifest = Value::List(NixList::from(values));
	let text = AmbiguousUnshared(&manifest).to_string();
	let manifest_path =
		store.add_text_to_store("env-manifest.nix", text.as_bytes(), &references)?;

	let expr = format!(
		"({BUILDENV_NIX}) {{ manifest = builtins.storePath {}; derivations = {text}; }}",
		crate::instantiate::nix_string_literal(&manifest_path.to_absolute_path())
	);
	let options = Options {
		from_args: true,
		inputs: vec![expr],
		settings: settings.clone(),
		store: store_uri.map(str::to_owned),
		gc_warning: false,
		..Options::default()
	};
	let evaluated = match instantiate::evaluate(&options, cwd) {
		Ok(evaluated) => evaluated,
		Err(code) => return Ok(Err(code)),
	};
	let derivations = instantiate::derivations(&evaluated.results)?;
	let [(drv, _)] = &derivations[..] else {
		return Err(Failure::Error(
			"the user environment builder did not give one derivation".to_owned(),
		));
	};
	let out = store
		.query_derivation_outputs(drv)?
		.get("out")
		.cloned()
		.ok_or_else(|| Failure::Error("the user environment has no output 'out'".to_owned()))?;
	store.build_paths(&[DerivedPath::Built {
		drv: drv.clone(),
		outputs: BTreeSet::new(),
	}])?;

	let _lock = profiles::lock_profile(profile)?;
	if lock_token(profile) != token {
		if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Info) {
			eprintln!(
				"profile \"{}\" changed while we were busy; restarting",
				profile.display()
			);
		}
		return Ok(Ok(false));
	}
	let generation = profiles::create_generation(store, profile, &out)?;
	profiles::switch_link(profile, &generation)?;
	Ok(Ok(true))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn splits_and_matches_names_like_cppnix() {
		let name = DrvName::new("hello-2.12.1");
		assert_eq!(
			(name.name.as_str(), name.version.as_str()),
			("hello", "2.12.1")
		);
		let name = DrvName::new("home-manager-path");
		assert_eq!(
			(name.name.as_str(), name.version.as_str()),
			("home-manager-path", "")
		);
		assert!(DrvName::new("hello").matches(&DrvName::new("hello-2.12.1")));
		assert!(DrvName::new("hel.*").matches(&DrvName::new("hello-1")));
		assert!(!DrvName::new("hello-1").matches(&DrvName::new("hello-2")));
		assert!(DrvName::new("*").matches(&DrvName::new("anything-3")));
	}
}
