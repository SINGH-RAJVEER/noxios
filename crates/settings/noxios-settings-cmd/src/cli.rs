//! Argument parsing and dispatch.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use noxios_settings_config::{Config, Target};
use noxios_settings_core::Engine;
use noxios_settings_core::telemetry::{self, Interface, Telemetry};

use crate::commands;

/// Exit status for a command that ran but reported a problem, as opposed to
/// one that failed outright.
pub const EXIT_FAILURE: u8 = 1;

const ABOUT: &str = "Manage packages and system options on noxios";
const LONG_ABOUT: &str = "Search packages, manage declarative configuration, and apply changes through noxi. Run noxi settings tui for the terminal interface.";
const NO_INTERFACE: &str =
	"Run noxi settings tui for terminal settings or open Settings from your desktop.";

#[derive(Parser, Debug)]
#[command(
	name = "noxios-settings",
	version = noxios_settings_config::release_version(),
	about = ABOUT,
	long_about = LONG_ABOUT
)]
pub struct Cli {
	#[command(subcommand)]
	pub command: Option<Command>,

	#[command(flatten)]
	pub global: GlobalArgs,
}

#[derive(Args, Debug, Clone, Default)]
pub struct GlobalArgs {
	/// Act on this target instead of the one saved in settings.
	#[arg(long, short = 't', global = true, value_name = "TARGET")]
	pub target: Option<TargetArg>,

	/// Select the NixOS flake output for dendritic operations.
	#[arg(long, global = true)]
	pub host: Option<String>,

	/// Select the Home Manager user attached to that host.
	#[arg(long, global = true)]
	pub home_user: Option<String>,
	/// Select a standalone Home Manager output instead of a NixOS host.
	#[arg(long, global = true, conflicts_with_all = ["host", "home_user"])]
	pub home_configuration: Option<String>,

	/// Answer from this nixpkgs channel or flake reference instead of the
	/// nixpkgs your flake.lock pins.
	#[arg(long, short = 'c', global = true, value_name = "CHANNEL")]
	pub channel: Option<String>,

	/// Evaluate packages for this platform instead of this machine's.
	#[arg(long, global = true, value_name = "SYSTEM")]
	pub system: Option<String>,

	/// Print JSON instead of a table.
	#[arg(long, global = true)]
	pub json: bool,

	#[arg(skip)]
	pub(crate) telemetry: Telemetry,
}

impl GlobalArgs {
	/// Applies per-invocation overrides. Nothing here is written back to
	/// `settings.json` — `noxios-settings config set` is the only thing that persists.
	pub fn apply(&self, config: &mut Config) {
		if let Some(host) = &self.host {
			config.home_configuration = None;
			config.nixos_host = Some(host.clone());
			if self.home_user.is_none() {
				config.home_user = None;
			}
		}
		if let Some(user) = &self.home_user {
			config.home_user = Some(user.clone());
		}
		if let Some(home) = &self.home_configuration {
			config.home_configuration = Some(home.clone());
			config.nixos_host = None;
			config.home_user = None;
			config.target = Target::HomeManager;
		}
		if let Some(target) = self.target {
			config.target = target.into();
		}
		if let Some(channel) = &self.channel {
			config.channel.clone_from(channel);
		}
	}

	/// Loads settings, applies the overrides, and reads both manifests.
	pub fn engine(&self) -> Result<Engine> {
		let mut config = Config::load_or_default()?;
		self.apply(&mut config);
		let engine = Engine::with_config(config)?;
		anyhow::ensure!(
			self.target != Some(TargetArg::Nixos) || engine.config.home_configuration.is_none(),
			"the selected standalone Home Manager output has no NixOS scope"
		);
		Ok(engine)
	}
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum TargetArg {
	/// Your home-manager configuration.
	#[value(name = "home-manager", alias = "hm", alias = "home")]
	HomeManager,
	/// Your NixOS system configuration.
	#[value(name = "nixos", alias = "system", alias = "nixos-system")]
	Nixos,
}

impl From<TargetArg> for Target {
	fn from(value: TargetArg) -> Self {
		match value {
			TargetArg::HomeManager => Target::HomeManager,
			TargetArg::Nixos => Target::NixosSystem,
		}
	}
}

#[derive(Subcommand, Debug)]
pub enum Command {
	/// Search the nixpkgs your flake.lock pins, or a channel you name.
	///
	/// The first search of a nixpkgs revision fetches it into the Nix store
	/// through the daemon and evaluates its package list. Later searches read
	/// the cached catalog.
	Search(commands::search::SearchArgs),

	/// Add packages and rebuild, or update the package profile once set up.
	Install(commands::install::InstallArgs),

	/// Drop packages and rebuild, or update the package profile once set up.
	#[command(visible_alias = "rm", alias = "uninstall")]
	Remove(commands::remove::RemoveArgs),

	/// Move hand-declared packages into the file noxios-settings manages.
	Migrate(commands::migrate::MigrateArgs),

	/// Rewrite the managed file and activate it without changing the package set.
	Apply(commands::apply::ApplyArgs),

	/// Set up, tear down, list or roll back the independent package profile.
	Profile {
		#[command(subcommand)]
		action: commands::profile::Action,
	},

	/// Finish work a previous run left behind.
	Resume(commands::resume::ResumeArgs),

	/// Update every flake input and rebuild the whole system.
	Update(commands::update::UpdateArgs),

	/// Rebuild the targets whose quick-installed changes are not active yet.
	Sync(commands::sync::SyncArgs),

	/// List the packages noxios-settings manages.
	List(commands::list::ListArgs),

	/// List packages declared in your own config that noxios-settings does not manage.
	Scan,

	/// Show the active target, the files noxios-settings owns, and how they are wired.
	Status,

	/// Check that everything noxios-settings depends on is in place.
	Doctor,

	/// Browse and manage flake modules.
	Flake {
		#[command(subcommand)]
		action: commands::flake::Action,
	},

	/// Review configuration changes and commit with a journal-generated message.
	Commit(commands::commit::CommitArgs),

	/// Read or change saved settings.
	Config {
		#[command(subcommand)]
		action: commands::config::Action,
	},

	/// See and change what is counted and exported.
	Telemetry {
		#[command(subcommand)]
		action: commands::telemetry::Action,
	},

	#[command(flatten)]
	Package(commands::package::PackageCommand),

	/// Manage applications of your own, of one project, or shared by every
	/// user of this machine, without rebuilding any configuration.
	#[command(subcommand_precedence_over_arg = true)]
	Apps {
		/// Work on the packages of a project: the list in the closest
		/// `devenv.nix` at or above DIR, which is the current directory unless
		/// you name one. `noxi develop` builds them. Only `list`, `add`, and
		/// `remove` work on a project.
		#[arg(long, value_name = "DIR", num_args = 0..=1, default_missing_value = ".")]
		project: Option<PathBuf>,

		/// Work on the applications every user of this machine shares.
		/// Switching their profile runs one `nix-env` command with sudo.
		#[arg(long, global = true)]
		machine: bool,

		#[command(subcommand)]
		action: commands::apps::Action,
	},

	/// Print a shell completion script.
	Completions {
		/// Shell to generate for.
		shell: clap_complete::Shell,
	},
}

impl Cli {
	pub async fn run(mut self) -> Result<ExitCode> {
		let telemetry = if matches!(
			&self.command,
			None | Some(
				Command::Config { .. } | Command::Telemetry { .. } | Command::Completions { .. }
			)
		) {
			Telemetry::default()
		} else {
			if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
				telemetry::announce(|notice| eprintln!("{notice}\n"));
			}
			let telemetry = Telemetry::new(Interface::Cli);
			telemetry.started();
			telemetry
		};
		self.global.telemetry = telemetry;
		let result = match self.command {
			// The `noxios-settings` entry point turns a bare invocation into `--help`, so
			// only a direct `run_from` caller reaches this: say what the
			// package can do instead of exiting silently.
			None => {
				use clap::CommandFactory;
				Cli::command()
					.name(crate::program())
					.bin_name(crate::program())
					.print_help()?;
				eprintln!("\n{NO_INTERFACE}");
				Ok(ExitCode::from(EXIT_FAILURE))
			}
			Some(Command::Search(args)) => commands::search::run(&args, &self.global).await,
			Some(Command::Install(args)) => commands::install::run(&args, &self.global).await,
			Some(Command::Profile { action }) => {
				commands::profile::run(&action, &self.global).await
			}
			Some(Command::Remove(args)) => commands::remove::run(&args, &self.global).await,
			Some(Command::Migrate(args)) => commands::migrate::run(&args, &self.global).await,
			Some(Command::Apply(args)) => commands::apply::run(&args, &self.global).await,
			Some(Command::Resume(args)) => commands::resume::run(&args, &self.global).await,
			Some(Command::Update(args)) => commands::update::run(&args, &self.global).await,
			Some(Command::Sync(args)) => commands::sync::run(&args, &self.global).await,
			Some(Command::List(args)) => commands::list::run(&args, &self.global),
			Some(Command::Scan) => commands::scan::run(&self.global),
			Some(Command::Status) => commands::status::run(&self.global),
			Some(Command::Doctor) => commands::doctor::run(&self.global).await,
			Some(Command::Flake { action }) => commands::flake::run(&action, &self.global).await,
			Some(Command::Config { action }) => commands::config::run(&action, &self.global).await,
			Some(Command::Telemetry { action }) => commands::telemetry::run(&action, &self.global),
			Some(Command::Commit(args)) => commands::commit::run(&args, &self.global),
			Some(Command::Package(command)) => commands::package::run(&command, &self.global).await,
			Some(Command::Apps {
				project,
				machine,
				action,
			}) => commands::apps::run(&action, project.as_deref(), machine, &self.global).await,
			Some(Command::Completions { shell }) => {
				commands::completions::run(shell);
				Ok(ExitCode::SUCCESS)
			}
		};
		telemetry.shutdown();
		result
	}
}

#[cfg(test)]
mod tests {
	use super::{Cli, GlobalArgs, TargetArg};
	use clap::{CommandFactory, Parser};
	use noxios_settings_config::{Config, Target};

	#[test]
	fn the_command_tree_is_well_formed() {
		Cli::command().debug_assert();
	}

	#[test]
	fn flake_migrate_accepts_one_output_or_all() {
		use super::Command;
		use crate::commands::flake::Action;

		let one = Cli::try_parse_from([
			"noxios-settings",
			"flake",
			"migrate",
			"llm-agents#chatgpt",
			"--dry-run",
		])
		.unwrap();
		assert!(matches!(
			one.command,
			Some(Command::Flake {
				action: Action::Migrate {
					output: Some(_),
					all: false,
					..
				}
			})
		));
		let all = Cli::try_parse_from([
			"noxios-settings",
			"flake",
			"migrate",
			"--all",
			"--target",
			"home-manager",
		])
		.unwrap();
		assert!(matches!(
			all.command,
			Some(Command::Flake {
				action: Action::Migrate {
					output: None,
					all: true,
					..
				}
			})
		));
	}

	#[test]
	fn flake_add_accepts_an_exact_output_path() {
		use super::Command;
		use crate::commands::flake::Action;

		let cli = Cli::try_parse_from([
			"noxios-settings",
			"flake",
			"add",
			"owner/repo",
			"--output",
			"packages.x86_64-linux.\"my.tool\"",
			"--dry-run",
		])
		.unwrap();
		assert!(
			matches!(cli.command, Some(Command::Flake { action: Action::Add {
            output: Some(path), ..
        } }) if path == "packages.x86_64-linux.\"my.tool\"")
		);
	}

	#[test]
	fn a_bare_invocation_carries_no_subcommand() {
		let cli = Cli::parse_from(["noxios-settings"]);
		assert!(cli.command.is_none());
	}

	#[test]
	fn target_accepts_its_short_aliases() {
		let cli = Cli::parse_from(["noxios-settings", "list", "--target", "hm"]);
		assert_eq!(cli.global.target, Some(TargetArg::HomeManager));

		let cli = Cli::parse_from(["noxios-settings", "list", "-t", "system"]);
		assert_eq!(cli.global.target, Some(TargetArg::Nixos));
	}

	#[test]
	fn overrides_apply_without_touching_anything_else() {
		let mut config = Config::default();
		let theme = config.theme.clone();
		GlobalArgs {
			target: Some(TargetArg::HomeManager),
			channel: Some("nixpkgs-unstable".into()),
			json: false,
			..GlobalArgs::default()
		}
		.apply(&mut config);

		assert_eq!(config.target, Target::HomeManager);
		assert_eq!(config.channel, "nixpkgs-unstable");
		assert_eq!(config.theme, theme);
	}

	#[test]
	fn absent_overrides_leave_the_saved_settings_alone() {
		let mut config = Config::default();
		let before = (config.target, config.channel.clone());
		GlobalArgs::default().apply(&mut config);

		assert_eq!((config.target, config.channel.clone()), before);
	}
}
