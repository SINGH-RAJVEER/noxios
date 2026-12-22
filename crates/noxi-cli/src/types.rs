//! `noxi types check`: infers the types of a Nix file and reports mismatches.
//!
//! The inference is the `noxi-types-*` crates, copied from tix. This driver
//! follows tix's `check` command without its `tix.toml` project configuration.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use lang_check::aliases::{ContextArgs, TypeAliasRegistry};
use lang_check::coordinator::{Deps, InferenceCoordinator, SyntaxProvider};
use lang_check::diagnostic::{
	Severity, TixDiagnostic, TixDiagnosticKind, filter_ignored_diagnostics,
	lower_diagnostics_to_tix,
};

const USAGE: &str = "\
Usage: noxi types check [--context nixos|home-manager] [--stubs PATH]... [--no-default-stubs] [--json] FILE

Infer the types of FILE and of the files it imports, and report type errors.

  --context NAME       type the module arguments of a NixOS or Home Manager module
  --stubs PATH         load type declarations from a .tix file or a directory of them
  --no-default-stubs   start without the built-in nixpkgs declarations
  --json               print diagnostics and types as JSON

Exit status: 0 no errors, 1 type errors, 2 the file could not be checked.";

struct Options {
	file: PathBuf,
	stubs: Vec<PathBuf>,
	default_stubs: bool,
	context: Option<String>,
	json: bool,
}

struct Report {
	/// Line, column, severity, code and message.
	diagnostics: Vec<(u32, u32, &'static str, &'static str, String)>,
	bindings: BTreeMap<String, String>,
	root: Option<String>,
}

pub fn main(args: Vec<String>) -> ExitCode {
	if args.iter().any(|arg| arg == "--help" || arg == "-h") {
		println!("{USAGE}");
		return ExitCode::SUCCESS;
	}
	let options = match parse(args) {
		Ok(options) => options,
		Err(message) => {
			eprintln!("noxi types: {message}\n{USAGE}");
			return ExitCode::from(2);
		}
	};
	let report = match check(&options) {
		Ok(report) => report,
		Err(message) => {
			eprintln!("noxi types: {message}");
			return ExitCode::from(2);
		}
	};
	let failed = report
		.diagnostics
		.iter()
		.any(|(_, _, severity, ..)| *severity == "error");
	if options.json {
		let diagnostics: Vec<_> = report
			.diagnostics
			.iter()
			.map(|(line, column, severity, code, message)| {
				serde_json::json!({
					"line": line,
					"column": column,
					"severity": severity,
					"code": code,
					"message": message,
				})
			})
			.collect();
		println!(
			"{}",
			serde_json::json!({
				"file": options.file,
				"diagnostics": diagnostics,
				"bindings": report.bindings,
				"type": report.root,
			})
		);
	} else {
		for (line, column, severity, code, message) in &report.diagnostics {
			eprintln!(
				"{}:{line}:{column}: {severity}[{code}]: {message}",
				options.file.display()
			);
		}
		if !failed {
			for (name, ty) in &report.bindings {
				println!("{name} :: {ty}");
			}
			if let Some(root) = &report.root {
				println!("type: {root}");
			}
		}
	}
	if failed {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

fn parse(args: Vec<String>) -> Result<Options, String> {
	let mut args = args.into_iter();
	if args.next().as_deref() != Some("check") {
		return Err("expected the `check` command".into());
	}
	let mut file = None;
	let mut stubs = Vec::new();
	let mut default_stubs = true;
	let mut context = None;
	let mut json = false;
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--stubs" => stubs.push(args.next().ok_or("--stubs needs a path")?.into()),
			"--context" => context = Some(args.next().ok_or("--context needs a name")?),
			"--no-default-stubs" => default_stubs = false,
			"--json" => json = true,
			flag if flag.starts_with('-') => return Err(format!("unknown option `{flag}`")),
			_ if file.is_none() => file = Some(PathBuf::from(arg)),
			_ => return Err("only one FILE is checked at a time".into()),
		}
	}
	Ok(Options {
		file: file.ok_or("FILE is required")?,
		stubs,
		default_stubs,
		context,
		json,
	})
}

/// Loads a `.tix` file, or every one below a directory in path order.
fn load_stubs(registry: &mut TypeAliasRegistry, path: &Path) -> Result<(), String> {
	let fail = |error: &dyn std::fmt::Display| format!("{}: {error}", path.display());
	if path.is_dir() {
		let mut entries = std::fs::read_dir(path)
			.and_then(|entries| {
				entries
					.map(|entry| entry.map(|entry| entry.path()))
					.collect::<Result<Vec<_>, _>>()
			})
			.map_err(|error| fail(&error))?;
		entries.sort();
		for entry in entries {
			let skipped = entry
				.file_name()
				.and_then(|name| name.to_str())
				.is_some_and(|name| comment_parser::SKIP_STUB_DIRS.contains(&name));
			if entry.is_dir() && !skipped
				|| entry
					.extension()
					.is_some_and(|extension| extension == "tix")
			{
				load_stubs(registry, &entry)?;
			}
		}
		return Ok(());
	}
	let source = std::fs::read_to_string(path).map_err(|error| fail(&error))?;
	let file =
		comment_parser::compiled::parse_tix_path(path, &source).map_err(|error| fail(&error))?;
	registry.load_tix_file_with_path(&file, path);
	Ok(())
}

/// Parses imported files for the coordinator. Module arguments are typed only
/// for the file named on the command line.
struct Imports(Arc<TypeAliasRegistry>);

impl SyntaxProvider for Imports {
	fn syntax_for_file(&self, path: &Path) -> Option<lang_check::SyntaxBundle> {
		let contents = std::fs::read_to_string(path).ok()?;
		Some(lang_check::SyntaxBundle::new(
			path,
			lang_ast::run_syntax_pipeline_for_file(path, &contents),
			Arc::clone(&self.0),
			ContextArgs::default(),
		))
	}
}

fn check(options: &Options) -> Result<Report, String> {
	let file = std::fs::canonicalize(&options.file)
		.map_err(|error| format!("{}: {error}", options.file.display()))?;
	let source = std::fs::read_to_string(&file)
		.map_err(|error| format!("{}: {error}", options.file.display()))?;

	let mut registry = if options.default_stubs {
		TypeAliasRegistry::with_builtins()
	} else {
		TypeAliasRegistry::new()
	};
	for stub in &options.stubs {
		load_stubs(&mut registry, stub)?;
	}
	let context_args = match &options.context {
		Some(name) => registry
			.load_context_by_name(name)
			.ok_or_else(|| format!("unknown context `{name}`"))?
			.map_err(|error| format!("context `{name}`: {error}"))?,
		None => ContextArgs::default(),
	};
	if let Err(errors) = registry.validate() {
		let errors: Vec<_> = errors.iter().map(ToString::to_string).collect();
		return Err(format!("invalid type declarations: {}", errors.join("; ")));
	}
	let registry = Arc::new(registry);

	let lang_ast::SyntaxResult {
		module,
		source_map,
		module_indices,
		name_res,
		grouped_defs,
		lints,
		..
	} = lang_ast::run_syntax_pipeline_for_file(&file, &source);

	let coordinator = InferenceCoordinator::new();
	let imports = Imports(Arc::clone(&registry));
	let base = file.parent().unwrap_or(Path::new("/"));
	let import_table = lang_check::imports::import_table(&module, &name_res, base);
	let values = lang_check::imports::resolve_import_types(
		&import_table,
		|dependency| {
			coordinator
				.demand_file(dependency, &imports)?
				.signature
				.map(|signature| signature.scheme)
		},
		Some(&registry),
	);
	let types = coordinator.resolve_type_imports(
		&file,
		&module,
		&module_indices.binding_expr,
		&import_table,
		Deps::Demand(&imports),
	);
	let mut import_diagnostics = lang_check::imports::import_errors_to_diagnostics(&values.errors);
	import_diagnostics.extend(lang_check::imports::import_errors_to_diagnostics(
		&types.errors,
	));

	let mut result = lang_check::CheckBuilder::from_precomputed(
		module.clone(),
		name_res,
		module_indices,
		grouped_defs,
		registry,
		values.types,
		context_args,
	)
	.type_imports(types)
	.run();

	result.diagnostics.extend(import_diagnostics);
	result
		.diagnostics
		.extend(lower_diagnostics_to_tix(&lints, module.entry_expr));
	if result.outcome == lang_check::InferOutcome::BailedOut {
		result.diagnostics.push(TixDiagnostic {
			at_expr: module.entry_expr,
			kind: TixDiagnosticKind::InferenceAborted {
				missing_bindings: Vec::new(),
			},
		});
	}

	// `# tix-nocheck`, `# tix-ignore`, and no editor hints.
	let lines = lang_ast::LineIndex::new(&source);
	if module.nocheck {
		result.diagnostics.clear();
	}
	result
		.diagnostics
		.retain(|diagnostic| diagnostic.kind.severity() != Severity::Hint);
	filter_ignored_diagnostics(
		&mut result.diagnostics,
		&module.ignore_lines,
		&source_map,
		|offset| lines.line(offset),
	);

	let diagnostics = result
		.diagnostics
		.iter()
		.map(|diagnostic| {
			let offset = diagnostic
				.range(&source_map)
				.map_or(0, |range| u32::from(range.start()));
			let (line, column) = lines.line_col(&source, offset);
			let severity = if diagnostic.kind.is_warning() {
				"warning"
			} else {
				"error"
			};
			(
				line,
				column,
				severity,
				diagnostic.kind.code(),
				diagnostic.kind.to_string(),
			)
		})
		.collect();

	let mut bindings = BTreeMap::new();
	let mut root = None;
	if let Some(inference) = &result.inference {
		let display = lang_ty::DisplayConfig::cli();
		// A name can occur as a definition and as an attribute key: show the definition.
		let mut chosen = BTreeMap::new();
		for (id, name) in module.names() {
			if let Some(ty) = inference.name_ty_map.get(id).copied() {
				let entry = chosen
					.entry(name.text.to_string())
					.or_insert((name.kind, ty));
				if !entry.0.is_definition() && name.kind.is_definition() {
					*entry = (name.kind, ty);
				}
			}
		}
		for (name, (_, ty)) in chosen {
			let ty = inference.arena.display_truncated(ty, &display).to_string();
			bindings.insert(name, ty);
		}
		root = inference
			.expr_ty(module.entry_expr)
			.map(|ty| ty.arena.display_truncated(ty.root, &display).to_string());
	}

	Ok(Report {
		diagnostics,
		bindings,
		root,
	})
}
