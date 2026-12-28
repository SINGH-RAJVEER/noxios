//! Standalone devenv project loading through Noxi's evaluator and lock resolver.
use std::{
	fs::{self, OpenOptions},
	io::Write,
	path::{Path, PathBuf},
	process::ExitCode,
};

use bstr::ByteSlice;
use nix_compat::nixcpp::settings::Settings;
use serde_json::{Value, json};

pub(super) mod supervisor;

use super::{Parsed, flakes};
use crate::{
	cli::Failure,
	instantiate::{self, Options, nix_string_literal as literal},
};

const MODULES: &str = "github:cachix/devenv?dir=src/modules";
const NIXPKGS: &str = "github:cachix/devenv-nixpkgs/rolling";

pub(super) fn discover(cwd: &Path) -> Option<PathBuf> {
	for dir in cwd.ancestors() {
		if dir.join("devenv.nix").symlink_metadata().is_ok() {
			return Some(dir.to_owned());
		}
		if dir.join("flake.nix").symlink_metadata().is_ok() {
			break;
		}
	}
	None
}

pub(super) fn implicit_project(parsed: &Parsed) -> Result<Option<PathBuf>, Failure> {
	if parsed.settings.native_cli()
		&& matches!(parsed.command, "develop" | "print-dev-env")
		&& parsed.operands.is_empty()
		&& !parsed.has("expr")
		&& !parsed.has("file")
	{
		return Ok(discover(&std::env::current_dir()?));
	}
	Ok(None)
}

fn manifest(root: &Path) -> Result<Value, Failure> {
	let path = root.join("devenv.yaml");
	let contents = fs::read(&path);
	noxi_eval::ambient::reads("manifest", &path, &contents);
	let contents = contents.and_then(|contents| {
		String::from_utf8(contents).map_err(|_| {
			std::io::Error::new(
				std::io::ErrorKind::InvalidData,
				"stream did not contain valid UTF-8",
			)
		})
	});
	let mut config = match contents {
		Ok(text) => serde_saphyr::from_str::<Value>(&text)
			.map_err(|e| Failure::Error(format!("{}: {e}", path.display())))?,
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
		Err(e) => return Err(e.into()),
	};
	if config.is_null() {
		config = json!({});
	}
	let config_fields = config
		.as_object_mut()
		.ok_or_else(|| Failure::Error(format!("{} must contain a mapping", path.display())))?;
	for key in config_fields.keys() {
		if !matches!(
			key.as_str(),
			"inputs" | "imports" | "allow_unfree" | "allow_broken" | "nixpkgs"
		) {
			return Err(Failure::Error(format!(
				"{}: unsupported option '{key}'",
				path.display()
			)));
		}
	}
	let inputs = config_fields.entry("inputs").or_insert_with(|| json!({}));
	let inputs = inputs
		.as_object_mut()
		.ok_or_else(|| Failure::Error(format!("{}: 'inputs' must be a mapping", path.display())))?;
	inputs
		.entry("nixpkgs")
		.or_insert_with(|| json!({ "url": NIXPKGS }));
	inputs
		.entry("devenv")
		.or_insert_with(|| json!({ "url": MODULES }));
	Ok(config)
}

pub(super) fn expression(root: &Path, operation: &str) -> Result<String, Failure> {
	let root_string = root
		.to_str()
		.ok_or_else(|| Failure::Error("project path is not UTF-8".into()))?;
	let config = literal(&manifest(root)?.to_string());
	let root = literal(root_string);
	let operation = literal(operation);
	let bootstrap = include_str!("devenv.nix");
	Ok(format!(
		"let root = {root}; yaml = builtins.fromJSON {config}; \
		inputs = __noxi_devenv_inputs (builtins.mapAttrs (_: spec: removeAttrs spec [ \"overlays\" ]) yaml.inputs); \
		in if {operation} == \"lock\" || {operation} == \"update\" then inputs else \
		({bootstrap}) {{ inherit root yaml inputs; system = builtins.currentSystem; operation = {operation}; }}"
	))
}

pub(super) fn init(root: &Path) -> Result<ExitCode, Failure> {
	fs::create_dir_all(root)?;
	let path = root.join("devenv.nix");
	let mut file = OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&path)
		.map_err(|e| Failure::Error(format!("{}: {e}", path.display())))?;
	file.write_all(b"{ pkgs, ... }:\n{\n\tpackages = [ pkgs.hello ];\n}\n")?;
	println!(
		"Created {}. Run 'noxi env lock' in the project to pin its inputs.",
		path.display()
	);
	Ok(ExitCode::SUCCESS)
}

pub(super) fn command(
	mut settings: Settings,
	operation: &str,
	inputs: &[String],
) -> Result<ExitCode, Failure> {
	let cwd = std::env::current_dir()?;
	let root = discover(&cwd).ok_or_else(|| Failure::Error("could not find devenv.nix".into()))?;
	let _lock = match operation {
		"lock" | "update" => {
			let mut lock = noxi_store::lock::PathLocks::lock_cancellable(
				[root.join("devenv.lock")],
				&noxi_build::interrupt::interrupted,
			)?;
			lock.set_deletion(true);
			Some(lock)
		}
		_ => None,
	};
	let mut request = flakes::Request {
		project_lock: Some(flakes::ProjectLock {
			root: root.clone(),
			write: matches!(operation, "lock" | "update"),
		}),
		..Default::default()
	};
	for name in inputs {
		let path = noxi_flakeref::lockfile::parse_input_attr_path(name)
			.map_err(|e| Failure::Usage(e.to_string()))?;
		request.locks.update_inputs.insert(path);
	}
	request.locks.recreate = operation == "update" && inputs.is_empty();
	let expression = expression(&root, operation)?;
	settings
		.set("pure-eval", "false")
		.map_err(|e| e.to_string())?;
	let options = Options {
		eval: true,
		json: operation == "show",
		strict: true,
		from_args: true,
		generated: true,
		read_write_mode: true,
		settings,
		flake: Some(request),
		inputs: vec![expression],
		..Options::default()
	};
	let result = match instantiate::evaluate(&options, &cwd) {
		Ok(result) => result,
		Err(code) => return Ok(code),
	};
	if operation == "show" {
		for value in result.results {
			println!(
				"{}",
				value
					.to_contextful_str()
					.map_err(|e| e.to_string())?
					.to_str()
					.map_err(|e| e.to_string())?
			);
		}
	}
	Ok(ExitCode::SUCCESS)
}
