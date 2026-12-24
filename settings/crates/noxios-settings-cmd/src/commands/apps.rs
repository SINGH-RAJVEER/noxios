//! `noxios-settings apps`: applications one user owns or the machine shares, in
//! a profile of their own that no system or Home Manager rebuild touches, and
//! the packages of a project.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Subcommand};
use noxios_settings_core::applications::{Allow, Applications, Change, Owner};
use noxios_settings_core::project::{Project, ProjectChange};
use noxios_settings_core::providers::Environment;
use noxios_settings_engine::source::{PackageSource, host_system};

use crate::apply::{ApplyOpts, Plan, confirm_for, execute};
use crate::cli::GlobalArgs;
use crate::commands::package::show;
use crate::commands::package_source;

#[derive(Subcommand, Debug)]
pub enum Action {
	/// Show the applications, their generations, and what else provides them.
	#[command(visible_alias = "status")]
	List,

	/// Add applications, building only their environment.
	///
	/// The build adds the applications and their environment to the Nix store
	/// through the daemon, and a garbage collector root keeps them.
	Add {
		/// Packages, by attribute.
		#[arg(required = true, num_args = 1.., value_name = "PACKAGE")]
		packages: Vec<String>,

		/// Take these applications from this nixpkgs commit and keep them there.
		#[arg(long, value_name = "COMMIT")]
		revision: Option<String>,

		/// Allow these applications although they are unfree.
		#[arg(long)]
		allow_unfree: bool,

		/// Allow these applications although nixpkgs marks them insecure.
		#[arg(long)]
		allow_insecure: bool,

		#[command(flatten)]
		opts: Opts,
	},

	/// Remove applications.
	#[command(visible_alias = "rm")]
	Remove {
		#[arg(required = true, num_args = 1.., value_name = "PACKAGE")]
		packages: Vec<String>,

		#[command(flatten)]
		opts: Opts,
	},

	/// Move applications to the nixpkgs you lock now, or to --channel. Without
	/// names, every application moves except those added with --revision.
	Update {
		#[arg(value_name = "PACKAGE")]
		packages: Vec<String>,

		#[command(flatten)]
		opts: Opts,
	},

	/// Go back to an earlier generation.
	Rollback {
		/// The generation to activate instead of the previous one.
		#[arg(value_name = "GENERATION")]
		generation: Option<u32>,

		/// Leave the declaration as it is. The next change then builds from it
		/// again.
		#[arg(long)]
		keep_declaration: bool,

		/// Do not ask first.
		#[arg(long, short = 'y')]
		yes: bool,
	},

	/// Put the applications on PATH for every session through your
	/// configuration, or print a line for a shell startup file.
	Connect {
		/// Print the shell line and change nothing.
		#[arg(long)]
		print: bool,

		#[command(flatten)]
		apply: ApplyOpts,
	},
}

#[derive(Args, Debug, Clone, Default)]
pub struct Opts {
	/// Show the plan and change nothing.
	#[arg(long)]
	pub dry_run: bool,

	/// Build the environment without saving or activating it.
	#[arg(long, conflicts_with = "dry_run")]
	pub build_only: bool,

	/// Do not ask first.
	#[arg(long, short = 'y')]
	pub yes: bool,
}

pub async fn run(
	action: &Action,
	project: Option<&Path>,
	machine: bool,
	global: &GlobalArgs,
) -> Result<ExitCode> {
	if let Some(dir) = project {
		anyhow::ensure!(
			!machine,
			"--project and --machine name different applications; pass one of them"
		);
		return run_project(action, dir, global).await;
	}
	let owner = if machine { Owner::Machine } else { Owner::User };
	let applications = Applications::owned_by(owner)?;
	let environment = Environment::from_process()?;
	match action {
		Action::List => {
			let status = applications.status(&environment)?;
			show(global, &status, &status.view())?;
			Ok(ExitCode::SUCCESS)
		}
		Action::Add {
			packages,
			revision,
			allow_unfree,
			allow_insecure,
			opts,
		} => {
			let source = match revision {
				Some(revision) => {
					let system = match &global.system {
						Some(system) => system.clone(),
						None => host_system()?,
					};
					Some(
						PackageSource::channel(
							&format!("github:NixOS/nixpkgs/{revision}"),
							&system,
						)
						.await?,
					)
				}
				// An explicit channel means these applications, not the scope.
				None if global.channel.is_some() && applications.declaration()?.is_some() => {
					Some(package_source(&global.engine()?, global).await?)
				}
				None => None,
			};
			let allow: BTreeSet<Allow> = [
				allow_unfree.then_some(Allow::Unfree),
				allow_insecure.then_some(Allow::Insecure),
			]
			.into_iter()
			.flatten()
			.collect();
			let changes: Vec<Change> = packages
				.iter()
				.map(|attr| Change::Add {
					attr: attr.clone(),
					allow: allow.clone(),
					source: source.clone(),
				})
				.collect();
			change(&applications, &environment, global, &changes, opts).await
		}
		Action::Remove { packages, opts } => {
			let changes: Vec<Change> = packages
				.iter()
				.map(|attr| Change::Remove { attr: attr.clone() })
				.collect();
			change(&applications, &environment, global, &changes, opts).await
		}
		Action::Update { packages, opts } => {
			let source = match &global.channel {
				Some(_) => Some(package_source(&global.engine()?, global).await?),
				None => None,
			};
			let changes = [Change::Update {
				attrs: packages.clone(),
				source,
			}];
			change(&applications, &environment, global, &changes, opts).await
		}
		Action::Rollback {
			generation,
			keep_declaration,
			yes,
		} => {
			anyhow::ensure!(
				!(machine && *keep_declaration),
				"the machine applications have no declaration beside their generations to keep"
			);
			if !confirm_for(*yes, owner.applications(), "Switch the generation?")? {
				eprintln!("Nothing changed.");
				return Ok(ExitCode::SUCCESS);
			}
			let applied = applications
				.rollback(*generation, !keep_declaration, &environment)
				.await?;
			show(global, &applied, &applied.view())?;
			Ok(ExitCode::SUCCESS)
		}
		Action::Connect { print, apply } => {
			if *print {
				println!("{}", applications.shell_line());
				return Ok(ExitCode::SUCCESS);
			}
			let mut engine = global.engine()?;
			let scope = engine.config.target;
			let op = applications.connect(&engine, scope);
			execute(
				&mut engine,
				Plan {
					scope,
					summary: vec![op.label()],
					ops: vec![op],
				},
				apply,
				&global.telemetry,
			)
			.await
		}
	}
}

async fn run_project(action: &Action, dir: &Path, global: &GlobalArgs) -> Result<ExitCode> {
	anyhow::ensure!(
		global.channel.is_none(),
		"a project takes its packages from the nixpkgs in its devenv.lock; `noxi env update nixpkgs` in the project moves that"
	);
	let project = Project::at(dir)?;
	let system = match &global.system {
		Some(system) => system.clone(),
		None => host_system()?,
	};
	let (changes, opts): (Vec<ProjectChange>, &Opts) = match action {
		Action::List => {
			let status = project.status(&system);
			show(global, &status, &status.view())?;
			return Ok(ExitCode::SUCCESS);
		}
		Action::Add {
			packages,
			revision,
			allow_unfree,
			allow_insecure,
			opts,
		} => {
			anyhow::ensure!(
				revision.is_none() && !allow_unfree && !allow_insecure,
				"a project decides in its devenv.yaml which nixpkgs it uses and what it allows; --revision, --allow-unfree, and --allow-insecure are for applications outside a project"
			);
			let add = |attr: &String| ProjectChange::Add(attr.clone());
			(packages.iter().map(add).collect(), opts)
		}
		Action::Remove { packages, opts } => {
			let remove = |attr: &String| ProjectChange::Remove(attr.clone());
			(packages.iter().map(remove).collect(), opts)
		}
		Action::Update { .. } => anyhow::bail!(
			"a project moves its packages together, with its lock: run `noxi env update nixpkgs` in {}",
			project.root.display()
		),
		Action::Rollback { .. } => anyhow::bail!(
			"a project has no generations; its version control has the earlier {}",
			project.file.display()
		),
		Action::Connect { .. } => anyhow::bail!(
			"the packages of a project are only on PATH in its shell; run `noxi develop` in {}",
			project.root.display()
		),
	};
	anyhow::ensure!(
		!opts.build_only,
		"the packages of a project are built by `noxi develop`; --dry-run checks a change without making it"
	);
	let plan = project.plan(&system, &changes).await?;
	if opts.dry_run {
		show(global, &plan, &plan.view())?;
		return Ok(ExitCode::SUCCESS);
	}
	eprint!("{}", plan.view().to_text());
	if !plan.changed {
		return Ok(ExitCode::SUCCESS);
	}
	if !confirm_for(
		opts.yes,
		&project.file.display().to_string(),
		"Make this change?",
	)? {
		eprintln!("Nothing changed.");
		return Ok(ExitCode::SUCCESS);
	}
	let applied = project.apply(&plan)?;
	show(global, &applied, &applied.view())?;
	Ok(ExitCode::SUCCESS)
}

async fn change(
	applications: &Applications,
	environment: &Environment,
	global: &GlobalArgs,
	changes: &[Change],
	opts: &Opts,
) -> Result<ExitCode> {
	let engine = global.engine()?;
	// Only the first application needs the configuration's nixpkgs; after that
	// the scope has its own.
	let fallback = match applications.declaration()? {
		Some(_) => None,
		None if changes
			.iter()
			.any(|change| matches!(change, Change::Add { .. })) =>
		{
			Some(package_source(&engine, global).await?)
		}
		None => None,
	};
	let plan = applications
		.plan(&engine.config, environment, fallback.as_ref(), changes)
		.await?;
	if opts.dry_run {
		show(global, &plan, &plan.view())?;
		return Ok(ExitCode::SUCCESS);
	}
	eprint!("{}", plan.view().to_text());
	if opts.build_only {
		let built = applications.build(&plan).await?;
		show(global, &built, &built.view())?;
		return Ok(ExitCode::SUCCESS);
	}
	if !plan.changed {
		return Ok(ExitCode::SUCCESS);
	}
	if !confirm_for(
		opts.yes,
		applications.paths.owner.applications(),
		"Make this change?",
	)? {
		eprintln!("Nothing changed.");
		return Ok(ExitCode::SUCCESS);
	}
	let applied = applications.apply(&plan, environment).await?;
	show(global, &applied, &applied.view())?;
	Ok(ExitCode::SUCCESS)
}
