//! Questions about packages, and choosing another version of one: `info`,
//! `provides`, `why`, `versions`, `pin`, `unpin`, and `pins`.

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use noxios_settings_config::Target;
use noxios_settings_core::Op;
use noxios_settings_core::file_index::{FileIndex, ReleaseHosts};
use noxios_settings_core::package_info::package_info;
use noxios_settings_core::providers::{Environment, explain};
use noxios_settings_core::report_view::ReportView;
use noxios_settings_core::search::cache_dir;
use noxios_settings_core::versions::{Lookup, PinChoice, check_pin, pins, versions};
use noxios_settings_engine::source::host_system;
use serde::Serialize;

use crate::apply::{ApplyOpts, Plan, execute};
use crate::cli::{EXIT_FAILURE, GlobalArgs};
use crate::commands::{catalog, package_source, target_name, warn_about_pins};
use crate::render;

#[derive(Subcommand, Debug)]
pub enum PackageCommand {
	/// Show whether a package is usable, who maintains it, and what to use
	/// instead when it is not.
	///
	/// Evaluating the package writes its derivation files to the Nix store
	/// through the daemon. Nothing is built.
	Info(InfoArgs),

	/// Find the package and output that provide an executable.
	///
	/// With --update, the index of about 42 MB is downloaded into the Nix
	/// store through the daemon, without a garbage collector root, so a
	/// collection may remove it again.
	Provides(ProvidesArgs),

	/// Explain why a package or executable is installed, and which copy runs.
	Why(WhyArgs),

	/// List versions of a package and the nixpkgs revision that supplies each.
	///
	/// Each channel you name is fetched into the Nix store through the daemon
	/// the first time it is read.
	Versions(VersionsArgs),

	/// Take a package from another nixpkgs revision, after checking it.
	///
	/// The check fetches that nixpkgs revision into the Nix store through the
	/// daemon and evaluates the package there. Nothing is built until you
	/// rebuild.
	Pin(PinArgs),

	/// Take a pinned package from your locked nixpkgs again.
	Unpin(UnpinArgs),

	/// List pinned packages.
	Pins,
}

#[derive(Args, Debug)]
pub struct InfoArgs {
	/// The package's attribute, such as `ripgrep` or `python3Packages.rich`.
	#[arg(value_name = "PACKAGE")]
	pub package: String,
}

#[derive(Args, Debug)]
pub struct ProvidesArgs {
	/// The executable, such as `dig`.
	#[arg(value_name = "EXECUTABLE", required_unless_present = "update")]
	pub executable: Option<String>,

	/// Download the executable index of this nixpkgs revision first.
	#[arg(long)]
	pub update: bool,

	/// With --update, index the newest release of this NixOS channel when your
	/// revision has none. Answers say that the revisions differ.
	#[arg(long, value_name = "CHANNEL", requires = "update")]
	pub from: Option<String>,
}

#[derive(Args, Debug)]
pub struct WhyArgs {
	/// A package or executable name.
	#[arg(value_name = "NAME")]
	pub name: String,

	/// Evaluate the target configuration too, which finds packages that
	/// modules add.
	#[arg(long)]
	pub evaluate: bool,
}

#[derive(Args, Debug)]
pub struct VersionsArgs {
	/// The package's attribute.
	#[arg(value_name = "PACKAGE")]
	pub package: String,

	/// Also look in this channel. Repeat for several.
	#[arg(long, value_name = "CHANNEL")]
	pub from: Vec<String>,

	/// Also read the package's nixpkgs commit history from GitHub. Those
	/// versions are what commit messages say until `pin` evaluates them.
	#[arg(long)]
	pub history: bool,
}

#[derive(Args, Debug)]
pub struct PinArgs {
	/// The package's attribute.
	#[arg(value_name = "PACKAGE")]
	pub package: String,

	/// The nixpkgs commit to take it from.
	#[arg(
		long,
		value_name = "COMMIT",
		required_unless_present = "from",
		conflicts_with = "from"
	)]
	pub revision: Option<String>,

	/// The channel whose current revision to take it from.
	#[arg(long, value_name = "CHANNEL")]
	pub from: Option<String>,

	#[command(flatten)]
	pub apply: ApplyOpts,
}

#[derive(Args, Debug)]
pub struct UnpinArgs {
	/// Pinned packages.
	#[arg(required = true, num_args = 1.., value_name = "PACKAGE")]
	pub packages: Vec<String>,

	#[command(flatten)]
	pub apply: ApplyOpts,
}

pub async fn run(command: &PackageCommand, global: &GlobalArgs) -> Result<ExitCode> {
	match command {
		PackageCommand::Info(args) => info(args, global).await,
		PackageCommand::Provides(args) => provides(args, global).await,
		PackageCommand::Why(args) => why(args, global).await,
		PackageCommand::Versions(args) => list_versions(args, global).await,
		PackageCommand::Pin(args) => pin(args, global).await,
		PackageCommand::Unpin(args) => unpin(args, global).await,
		PackageCommand::Pins => list_pins(global),
	}
}

/// Prints `value` as JSON, or `view` as text.
pub fn show(global: &GlobalArgs, value: &impl Serialize, view: &ReportView) -> Result<()> {
	if global.json {
		println!("{}", serde_json::to_string_pretty(value)?);
	} else {
		print!("{}", view.to_text());
	}
	Ok(())
}

async fn info(args: &InfoArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let engine = global.engine()?;
	let catalog = catalog(&engine, global).await?;
	let info = package_info(&catalog, &cache_dir()?, &args.package).await?;
	show(global, &info, &info.view(engine.config.target))?;
	// A script can tell an unusable package from a usable one.
	Ok(if info.usable {
		ExitCode::SUCCESS
	} else {
		ExitCode::from(EXIT_FAILURE)
	})
}

async fn provides(args: &ProvidesArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let engine = global.engine()?;
	let source = package_source(&engine, global).await?;
	let cache = cache_dir()?;
	let index = if args.update {
		eprintln!("Fetching the executable index for {source}.");
		FileIndex::update(
			&source,
			&cache,
			&ReleaseHosts::from_env(),
			args.from.as_deref(),
		)
		.await?
	} else {
		FileIndex::cached(&source, &cache).with_context(|| {
			format!(
				"there is no executable index for {source} yet; add --update to download it (about 42 MB)"
			)
		})?
	};
	eprintln!("Index: {}.", index.describe(&source));
	let Some(executable) = &args.executable else {
		return Ok(ExitCode::SUCCESS);
	};
	let answer = index.provides(&source, executable).await?;
	show(global, &answer, &answer.view())?;
	if answer.matches.is_empty() {
		let similar = index.similar(executable, &source.system)?;
		if !similar.is_empty() {
			eprintln!("Similar executables: {}.", similar.join(", "));
		}
		return Ok(ExitCode::from(EXIT_FAILURE));
	}
	Ok(ExitCode::SUCCESS)
}

async fn why(args: &WhyArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let engine = global.engine()?;
	let target = if args.evaluate {
		Some(
			noxios_settings_core::preflight::config_for(&engine.config, engine.config.target)
				.await?,
		)
	} else {
		None
	};
	let answer = explain(
		&engine,
		&Environment::from_process()?,
		&args.name,
		target.as_ref(),
	)
	.await;
	show(global, &answer, &answer.view())?;
	Ok(if answer.is_empty() {
		ExitCode::from(EXIT_FAILURE)
	} else {
		ExitCode::SUCCESS
	})
}

async fn list_versions(args: &VersionsArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let engine = global.engine()?;
	let catalog = catalog(&engine, global).await?;
	let found = versions(
		&engine,
		engine.config.target,
		&catalog,
		&args.package,
		&Lookup {
			channels: args.from.clone(),
			history: args.history,
		},
	)
	.await?;
	show(global, &found, &found.view())?;
	Ok(if found.candidates.is_empty() {
		ExitCode::from(EXIT_FAILURE)
	} else {
		ExitCode::SUCCESS
	})
}

async fn pin(args: &PinArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let mut engine = global.engine()?;
	let scope = engine.config.target;
	let system = match &global.system {
		Some(system) => system.clone(),
		None => host_system()?,
	};
	let choice = match (&args.revision, &args.from) {
		(Some(revision), _) => PinChoice::Revision(revision.clone()),
		(None, Some(channel)) => PinChoice::Channel(channel.clone()),
		(None, None) => bail!("name a --revision or a channel with --from"),
	};
	let check = check_pin(&engine, scope, &args.package, &choice, &system).await?;
	if global.json && (args.apply.dry_run || !check.blockers.is_empty()) {
		println!("{}", serde_json::to_string_pretty(&check)?);
	} else {
		eprint!("{}", check.view(scope).to_text());
	}
	if !check.blockers.is_empty() {
		eprintln!("Nothing was written.");
		return Ok(ExitCode::from(EXIT_FAILURE));
	}
	let op = check.op(scope);
	execute(
		&mut engine,
		Plan {
			scope,
			summary: vec![op.label()],
			ops: vec![op],
		},
		&args.apply,
		&global.telemetry,
	)
	.await
}

async fn unpin(args: &UnpinArgs, global: &GlobalArgs) -> Result<ExitCode> {
	let mut engine = global.engine()?;
	let scope = engine.config.target;
	let pinned = pins(&engine, scope)?;
	for package in &args.packages {
		anyhow::ensure!(
			pinned.iter().any(|(name, _)| name == package),
			"{package} is not pinned for {}",
			target_name(scope)
		);
	}
	let ops: Vec<Op> = args
		.packages
		.iter()
		.map(|package| Op::Unpin {
			package: package.clone(),
			scope,
		})
		.collect();
	execute(
		&mut engine,
		Plan {
			scope,
			summary: ops.iter().map(Op::label).collect(),
			ops,
		},
		&args.apply,
		&global.telemetry,
	)
	.await
}

#[derive(Serialize)]
struct PinRow {
	package: String,
	target: &'static str,
	repository: String,
	revision: String,
}

fn list_pins(global: &GlobalArgs) -> Result<ExitCode> {
	let engine = global.engine()?;
	warn_about_pins(&engine, |scope| {
		global.target.is_none() || scope == engine.config.target
	});
	let mut rows = Vec::new();
	for scope in [Target::HomeManager, Target::NixosSystem] {
		if global.target.is_some() && scope != engine.config.target {
			continue;
		}
		rows.extend(
			pins(&engine, scope)?
				.into_iter()
				.map(|(package, locked)| PinRow {
					package,
					target: target_name(scope),
					repository: format!("{}/{}", locked.owner, locked.repo),
					revision: locked.rev,
				}),
		);
	}
	if global.json {
		println!("{}", serde_json::to_string_pretty(&rows)?);
	} else if rows.is_empty() {
		eprintln!("No package is pinned.");
	} else {
		let table: Vec<Vec<String>> = rows
			.into_iter()
			.map(|row| vec![row.package, row.target.into(), row.repository, row.revision])
			.collect();
		print!(
			"{}",
			render::table(&["PACKAGE", "TARGET", "REPOSITORY", "REVISION"], &table)
		);
	}
	Ok(ExitCode::SUCCESS)
}
