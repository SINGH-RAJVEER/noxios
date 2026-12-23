//! Derivation JSON and local build-log retrieval.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufReader};
use std::process::ExitCode;

use super::{Parsed, expression, unsupported};
use crate::cli::Failure;
use nix_compat::cppnix_json::derivation::{Derivation, Features};
use nix_compat::nixcpp::settings::Settings;
use noxi_store::DerivedPath;
use serde_json::json;

pub fn show(parsed: Parsed) -> Result<ExitCode, Failure> {
	let target = match expression::targets(&parsed)? {
		Ok(target) => target,
		Err(code) => return Ok(code),
	};
	let mut paths = BTreeSet::new();
	for path in target.paths {
		let path = match path {
			DerivedPath::Opaque(path) | DerivedPath::Built { drv: path, .. } => path,
		};
		if path.name().ends_with(".drv") {
			paths.insert(path);
		} else {
			paths.insert(
				target
					.store
					.query_path_info(&path)?
					.and_then(|info| info.deriver)
					.ok_or_else(|| {
						Failure::Error(format!(
							"path '{}' does not have a known deriver",
							path.to_absolute_path()
						))
					})?,
			);
		}
	}
	if parsed.has("recursive") {
		paths = target.store.compute_closure(&paths)?;
	}
	let mut result = BTreeMap::new();
	for path in paths {
		if !path.name().ends_with(".drv") {
			continue;
		}
		let drv = json_derivation(target.store.as_ref(), &path, features(&parsed.settings))?;
		result.insert(path.to_string(), drv.to_json());
	}
	// nlohmann's `dump()`, so structured-attribute floats print as the
	// reference prints them (`1.5e-07`).
	println!(
		"{}",
		nix_compat::cppnix_json::dump(&json!({"version": 4, "derivations": result}))
	);
	Ok(ExitCode::SUCCESS)
}

pub fn log(parsed: Parsed) -> Result<ExitCode, Failure> {
	let target = match expression::targets(&parsed)? {
		Ok(target) => target,
		Err(code) => return Ok(code),
	};
	if target.paths.len() != 1 {
		return Err(Failure::Usage("exactly one installable is required".into()));
	}
	let original = &target.paths[0];
	let path = match original {
		DerivedPath::Opaque(path) | DerivedPath::Built { drv: path, .. } => path,
	};
	let what = parsed
		.operands
		.first()
		.cloned()
		.unwrap_or_else(|| path.to_absolute_path());
	let uri = crate::store::store_uri(parsed.value("store"), &parsed.settings);
	write_build_log(target.store.as_ref(), path, &what, &uri, &parsed.settings)?;
	Ok(ExitCode::SUCCESS)
}

pub(super) fn write_build_log(
	store: &dyn noxi_store::Store,
	path: &nix_compat::store_path::StorePath,
	what: &str,
	uri: &str,
	settings: &nix_compat::nixcpp::settings::Settings,
) -> Result<(), Failure> {
	let drv = if path.name().ends_with(".drv") {
		Some(path.clone())
	} else {
		store.query_path_info(path)?.and_then(|info| info.deriver)
	};
	// `fetchBuildLog`: the store, then the substituters that keep logs.
	let found = |from: &str| {
		// `printInfo`.
		if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Info) {
			eprintln!("got build log for '{what}' from '{from}'");
		}
	};
	let own_cache = crate::store::cache(uri)?;
	if let (Some(cache), Some(drv)) = (&own_cache, &drv)
		&& let Some(log) = cache.build_log(drv)?
	{
		found(cache.uri());
		io::Write::write_all(&mut io::stdout().lock(), &log)?;
		return Ok(());
	}
	if own_cache.is_none()
		&& let Some(drv) = &drv
	{
		let Some((local, _)) = crate::store::open_local(uri, settings)? else {
			return Err(unsupported("log for this store"));
		};
		if write_local_build_log(&local, drv, &found)? {
			return Ok(());
		}
		if store.ca_derivations() && store.is_valid_path(drv)? {
			let derivation = store.read_build_derivation(drv)?;
			let resolved =
				noxi_build::local::resolve_derivation(drv, &derivation, |input, wanted| {
					if !store.is_valid_path(input)? {
						return Ok(None);
					}
					let mut outputs = BTreeMap::new();
					for name in wanted {
						let Some(path) = noxi_build::local::deep_query_output(
							store,
							input,
							name,
							&mut |_, _, _| {},
						)?
						else {
							return Ok(None);
						};
						outputs.insert(name.clone(), path);
					}
					Ok(Some(outputs))
				})
				.map_err(|error| Failure::Error(error.to_string()))?;
			if let Some((resolved, _)) = resolved
				&& &resolved != drv
				&& write_local_build_log(&local, &resolved, &found)?
			{
				return Ok(());
			}
		}
	}
	let mut unread = false;
	for uri in settings.get_list("substituters", &["https://cache.nixos.org/"]) {
		match crate::store::cache(uri) {
			Ok(Some(cache)) => {
				let deriver = if path.name().ends_with(".drv") {
					Some(path.clone())
				} else {
					cache
						.query_path_info(path)?
						.and_then(|info| info.info.deriver)
				};
				if let Some(deriver) = deriver
					&& let Some(log) = cache.build_log(&deriver)?
				{
					found(cache.uri());
					io::Write::write_all(&mut io::stdout().lock(), &log)?;
					return Ok(());
				}
			}
			_ => unread = true,
		}
	}
	if unread {
		return Err(unsupported(
			"log from substituters (remote log retrieval API unavailable)",
		));
	}
	Err(Failure::Error(format!(
		"build log of '{what}' is not available"
	)))
}

/// The log of a build of `drv` below `log_dir`, decompressed: any there is, or
/// only one written `since` then.
pub(super) fn build_log_in(
	log_dir: &std::path::Path,
	drv: &nix_compat::store_path::StorePath,
	since: Option<std::time::SystemTime>,
) -> Result<Option<Box<dyn io::Read + Send>>, Failure> {
	let name = drv.to_string();
	let base = log_dir.join("drvs").join(&name[..2]).join(&name[2..]);
	for (path, compression) in [
		(base.clone(), None),
		(
			base.with_file_name(format!("{}.bz2", &name[2..])),
			Some("bzip2"),
		),
	] {
		match fs::File::open(&path) {
			Ok(file) => {
				if let Some(since) = since
					&& file.metadata()?.modified()? < since
				{
					continue;
				}
				return Ok(Some(noxi_store::binary_cache::decompress(
					compression,
					Box::new(BufReader::new(file)),
				)?));
			}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
	}
	Ok(None)
}

fn write_local_build_log(
	local: &noxi_store::LocalStore,
	drv: &nix_compat::store_path::StorePath,
	found: &impl Fn(&str),
) -> Result<bool, Failure> {
	let Some(mut log) = build_log_in(&local.config().log_dir, drv, None)? else {
		return Ok(false);
	};
	found(local.config().human_uri());
	io::copy(&mut log, &mut io::stdout().lock())?;
	Ok(true)
}

/// The derivation at `path` in CppNix's JSON model, which `derivation show`
/// prints and `develop` rewrites.
pub(super) fn json_derivation(
	store: &dyn noxi_store::Store,
	path: &nix_compat::store_path::StorePath,
	features: Features,
) -> Result<Derivation, Failure> {
	let bytes = fs::read(store.real_path(path)).map_err(|error| {
		Failure::Error(format!(
			"reading derivation '{}': {error}",
			path.to_absolute_path()
		))
	})?;
	let name = path.name().strip_suffix(".drv").unwrap_or(path.name());
	Derivation::from_aterm(&bytes, name, features).map_err(|error| {
		Failure::Error(if error.is_format_error() {
			format!(
				"error parsing derivation '{}': {error}",
				path.to_absolute_path()
			)
		} else {
			error.to_string()
		})
	})
}

/// The experimental features `settings` enables.
pub(super) fn features(settings: &Settings) -> Features {
	let enabled = settings.experimental_features();
	Features {
		ca_derivations: enabled.contains("ca-derivations"),
		dynamic_derivations: enabled.contains("dynamic-derivations"),
		impure_derivations: enabled.contains("impure-derivations"),
		git_hashing: enabled.contains("git-hashing"),
	}
}

/// Import the version-4 derivation JSON read from stdin.
pub fn add(parsed: Parsed) -> Result<ExitCode, Failure> {
	let mut input = Vec::new();
	io::Read::read_to_end(&mut io::stdin().lock(), &mut input)?;
	let value: serde_json::Value = serde_json::from_slice(&input).map_err(|e| {
		unsupported(&format!(
			"derivation add of malformed JSON (nlohmann parse diagnostics are not reproduced: {e})"
		))
	})?;
	let features = features(&parsed.settings);
	let mut drv = Derivation::from_json(&value, features).map_err(|e| e.to_string())?;
	let opened = super::command_store::open(&parsed)?;
	let store = opened.store.as_ref();
	// `Derivation::parseJsonAndValidate`.
	let read =
		|path: &nix_compat::store_path::StorePath| json_derivation(store, path, features).ok();
	let mut warnings = Vec::new();
	drv.fill_in_output_paths(&read, &mut warnings)
		.map_err(|e| Failure::Error(e.to_string()))?;
	drv.check_invariants(&read, &mut warnings).map_err(|e| {
		Failure::Error(format!(
			"\n\u{2026} while checking derivation from JSON with name '{}'\n\nerror: {e}",
			drv.name
		))
	})?;
	for warning in warnings {
		if nix_compat::log::log_enabled(nix_compat::log::VerbosityLevel::Warn) {
			eprintln!("warning: {warning}");
		}
	}
	let path = drv.path().map_err(|e| Failure::Error(e.to_string()))?;
	if !(parsed.has("dry-run") || parsed.settings.get_bool("read-only", false)) {
		let aterm = drv
			.unparse(false, None)
			.map_err(|e| Failure::Error(e.to_string()))?;
		let references: BTreeSet<_> = drv
			.input_sources
			.iter()
			.chain(drv.input_derivations.keys())
			.cloned()
			.collect();
		let written =
			store.add_text_to_store(&format!("{}.drv", drv.name), aterm.as_bytes(), &references)?;
		debug_assert_eq!(written, path);
	}
	println!("{}", path.to_absolute_path());
	Ok(ExitCode::SUCCESS)
}
