//! `noxios-settings install` — track a package, then rebuild or update the profile.

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Args;
use noxios_settings_core::inquiry::{check_install, installs_as_shown};
use noxios_settings_core::{Op, scope_matches};
use noxios_settings_engine::nix_cli::{attr_from_code, split_attr};
use noxios_settings_engine::search::{PackageCatalog, SearchHit};

use crate::apply::{ApplyOpts, Plan, execute};
use crate::cli::GlobalArgs;
use crate::commands::{catalog, target_name, warn_about_pins};

#[derive(Args, Debug)]
pub struct InstallArgs {
	/// Packages to install, by attribute (`ripgrep`, `python3Packages.rich`)
	/// or by name.
	#[arg(required = true, num_args = 1.., value_name = "PACKAGE")]
	pub packages: Vec<String>,

	/// Apply the nixpkgs settings suggested by the install check.
	#[arg(long)]
	pub apply_package_fixes: bool,

	#[command(flatten)]
	pub apply: ApplyOpts,
}

pub async fn run(args: &InstallArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let mut engine = global.engine()?;
	let scope = engine.config.target;

	warn_about_pins(&engine, |target| target == scope);
	let mut ops = Vec::new();
	let mut summary = Vec::new();
	let catalog = catalog(&engine, global).await?;
	eprintln!("Resolving against {}.", catalog.source());
	for name in &args.packages {
		let hit = resolve(&catalog, name)?;
		if !installs_as_shown(&engine.config, catalog.source())
			&& let Some(view) = check_install(&engine.config, &hit, catalog.source()).await
		{
			eprint!("{}", view.to_text());
			return Ok(ExitCode::FAILURE);
		}
		if engine.is_tracked(&hit.attr, scope) {
			eprintln!(
				"{} is already managed for {}.",
				hit.attr,
				target_name(scope)
			);
			continue;
		}
		if let Some(external) = engine
			.external_packages
			.iter()
			.find(|ep| ep.name == hit.attr && scope_matches(ep.scope, scope))
		{
			eprintln!(
				"Note: {} is already declared in {}; `{} migrate {}` moves it instead of \
                 declaring it twice.",
				hit.attr,
				external.source_attr,
				crate::program(),
				hit.attr
			);
		}
		summary.push(format!(
			"install {} {} [{}]",
			hit.attr,
			hit.version,
			scope.tag()
		));
		ops.push(Op::Install { hit, scope });
	}

	if ops.is_empty() {
		eprintln!("Nothing to install.");
		return Ok(ExitCode::SUCCESS);
	}
	if engine.config.flake_file().is_file() {
		let attrs: Vec<_> = ops
			.iter()
			.filter_map(|op| match op {
				Op::Install { hit, .. } => Some(hit.attr.clone()),
				_ => None,
			})
			.collect();
		let warnings =
			noxios_settings_core::preflight::install_warnings(&engine, scope, &attrs).await;
		if args.apply_package_fixes {
			let mut fixes: Vec<noxios_settings_core::options::OptionChange> = Vec::new();
			for warning in warnings? {
				eprintln!("{}", warning.message);
				noxios_settings_core::preflight::merge_fixes(&mut fixes, warning.fixes);
			}
			if !fixes.is_empty() {
				summary.splice(
					0..0,
					fixes
						.iter()
						.map(noxios_settings_core::options::OptionChange::label),
				);
				ops.insert(
					0,
					Op::SetOptions {
						scope,
						changes: fixes,
					},
				);
			}
		} else if let Ok(warnings) = warnings {
			for warning in warnings {
				eprintln!("{}", warning.message);
				for fix in warning.fixes {
					eprintln!("  Available with --apply-package-fixes: {}", fix.label());
				}
			}
		}
	}
	execute(
		&mut engine,
		Plan {
			scope,
			ops,
			summary,
		},
		&args.apply,
		&global.telemetry,
	)
	.await
}

/// Turns what the user typed into a concrete package.
///
/// An exact attribute wins outright; otherwise a single package whose name
/// matches is accepted, and anything ambiguous is handed back to the user
/// rather than guessed at.
pub fn resolve(catalog: &PackageCatalog, name: &str) -> Result<SearchHit> {
	if let Some(exact) = catalog.get(name) {
		return Ok(exact.clone());
	}
	// The catalog joins names with dots, also those that have a dot.
	if name.contains('"')
		&& let Some(attr) = attr_from_code(name)
		&& let Some(hit) = catalog.get(&split_attr(&attr).join("."))
	{
		return Ok(SearchHit {
			attr,
			..hit.clone()
		});
	}
	match catalog.with_pname(name).as_slice() {
		[only] => Ok((*only).clone()),
		[] => bail!(
			"no package in {} matches `{name}`. Try `{} search {name}`.",
			catalog.source(),
			crate::program()
		),
		many => {
			let attrs: Vec<&str> = many.iter().take(5).map(|hit| hit.attr.as_str()).collect();
			bail!(
				"`{name}` matches several packages ({}). Install one by its attribute.",
				attrs.join(", ")
			)
		}
	}
}
