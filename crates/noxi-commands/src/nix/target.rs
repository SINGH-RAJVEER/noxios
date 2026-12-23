//! Evaluate an installable to its derivation without building it, and
//! inspect a configuration, for the native system commands.
//!
//! `nix build` evaluates and builds in one call. The native commands need
//! the two apart: they report which of them failed, explain the expected
//! work in between, and compare the derivation of a saved configuration
//! with the one that was built.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use nix_compat::nixcpp::settings::Settings;
use noxi_eval::Value;

pub use super::expression::Targets;
use super::{Parsed, ensure_diverted_root, expression, have_internet};
use crate::cli::Failure;

/// What to evaluate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	/// A flake installable, `REF#ATTR`.
	Flake(String),
	/// An attribute path of a Nix file or `<lookup path>`, evaluated
	/// impurely as `nix-build` does.
	File { path: String, attribute: String },
}

/// Lock and lookup path changes that apply to one evaluation only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
	/// Evaluate with this lock file instead of the flake's own, leaving the
	/// flake's own as it is.
	pub reference_lock_file: Option<PathBuf>,
	/// Never write the lock file.
	pub no_write_lock_file: bool,
	/// `-I` entries, such as `nixos-config=PATH`.
	pub include: Vec<String>,
}

/// `Parsed` for `command` over `source`, with the settings `nix`'s `main`
/// derives from the environment.
fn parsed(
	command: &'static str,
	mut settings: Settings,
	source: &Source,
	overrides: &Overrides,
) -> Result<Parsed, Failure> {
	if let Ok(path) = std::env::var("NIX_PATH") {
		settings
			.set("nix-path", &noxi_eval::parse_nix_path(&path).join(" "))
			.map_err(|e| e.to_string())?;
	}
	if !have_internet() {
		super::warn("you don't have Internet access; disabling some network-dependent features");
		if settings.get("substitute").is_none() {
			settings
				.set("substitute", "false")
				.map_err(|e| e.to_string())?;
		}
	}
	let mut flags: BTreeMap<String, Vec<Vec<String>>> = BTreeMap::new();
	let operand = match source {
		Source::Flake(installable) => installable.clone(),
		Source::File { path, attribute } => {
			settings
				.set("pure-eval", "false")
				.map_err(|e| e.to_string())?;
			flags.insert("file".into(), vec![vec![path.clone()]]);
			attribute.clone()
		}
	};
	if let Some(path) = &overrides.reference_lock_file {
		let path = path
			.to_str()
			.ok_or_else(|| format!("lock file '{}' is not valid UTF-8", path.display()))?;
		flags.insert("reference-lock-file".into(), vec![vec![path.to_owned()]]);
	}
	if overrides.no_write_lock_file || overrides.reference_lock_file.is_some() {
		flags.insert("no-write-lock-file".into(), vec![Vec::new()]);
	}
	if !overrides.include.is_empty() {
		flags.insert(
			"include".into(),
			overrides
				.include
				.iter()
				.map(|entry| vec![entry.clone()])
				.collect(),
		);
	}
	noxi_store::narinfo_disk_cache::configure(&settings);
	let parsed = Parsed {
		command,
		settings,
		flags,
		sequence: Vec::new(),
		operands: vec![operand],
		command_base: None,
	};
	ensure_diverted_root(&parsed)?;
	Ok(parsed)
}

/// Evaluate `source` to the derivations and outputs `nix build` would
/// realise. Evaluation errors are printed; the exit code is returned.
pub fn evaluate(
	settings: Settings,
	source: &Source,
	overrides: &Overrides,
) -> Result<Result<Targets, ExitCode>, Failure> {
	expression::targets(&parsed("build", settings, source, overrides)?)
}

/// Whether the lock file `overrides` names, or the flake's own, has what the
/// flake `reference` asks for, so that evaluating the flake uses it as it is.
/// Nothing but the inputs is evaluated, and no lock file is written.
pub fn uses_lock_file(
	settings: Settings,
	reference: &str,
	overrides: &Overrides,
) -> Result<bool, Failure> {
	let source = Source::Flake(reference.to_owned());
	let parsed = parsed("flake lock", settings, &source, overrides)?;
	let mut request = super::flakes::request(&parsed, "lock")?;
	request.compare_lock = true;
	let mut options = crate::instantiate::Options {
		eval: true,
		strict: true,
		read_write_mode: true,
		from_args: true,
		settings: parsed.settings.clone(),
		flake: Some(request),
		..Default::default()
	};
	options
		.settings
		.set("pure-eval", "true")
		.map_err(|e| e.to_string())?;
	options.inputs.push(format!(
		"__noxi_flake {}",
		crate::instantiate::nix_string_literal(reference)
	));
	let evaluated = crate::instantiate::evaluate(&options, &parsed.eval_dir()?)
		.map_err(|_| Failure::Error(format!("cannot lock '{reference}'")))?;
	Ok(matches!(evaluated.results.first(), Some(Value::Bool(true))))
}

/// Evaluate `apply` on `source` and return the value as JSON text, as
/// `nix eval --json --apply` prints it. Evaluation errors are printed; the
/// exit code is returned.
pub fn eval_json(
	settings: Settings,
	source: &Source,
	overrides: &Overrides,
	apply: &str,
) -> Result<Result<String, ExitCode>, Failure> {
	let mut parsed = parsed("eval", settings, source, overrides)?;
	parsed.flags.insert("json".into(), vec![Vec::new()]);
	parsed
		.flags
		.insert("apply".into(), vec![vec![apply.to_owned()]]);
	let options = expression::options(&parsed, true)?;
	let evaluated = match crate::instantiate::evaluate(&options, &parsed.eval_dir()?) {
		Ok(evaluated) => evaluated,
		Err(code) => return Ok(Err(code)),
	};
	match evaluated.results.first() {
		Some(Value::String(text)) => Ok(Ok(String::from_utf8_lossy(text.as_bytes()).into_owned())),
		_ => Err(Failure::Error("evaluation produced no JSON".into())),
	}
}
