//! `noxi system build|test|boot|switch|dry-activate|rollback`: native system
//! generation builds and activation.
//!
//! A rebuild runs the phases of docs/logging.md in order: resolve the
//! configuration source, optionally update its flake inputs, evaluate and
//! build the system toplevel through the in-process compatibility
//! implementation, prepare activation (register the generation for `switch`
//! and `boot`), run `switch-to-configuration`, and verify the observed
//! profile and running-system links. Every run that gets past resolve is
//! recorded in the [snapshot journal](crate::snapshot).
//!
//! The three side-effecting pieces are injectable for tests: the
//! [`Builder`], the activation program, and the profile, running-system
//! and journal locations. [`parse`] takes the environment as a function, so
//! tests build [`RebuildOptions`] without touching the process environment.

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use nix_compat::nixcpp::settings::Settings;
use nix_compat::store_path::StorePath;
use noxi_commands::cli::Failure;
use noxi_events::{ActivityKind, Diagnostic, Styling, Tone, codes, format_duration};
use noxi_store::profiles;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::activation;
use crate::boot_space::{self, Assessment};
use crate::changes::Changes;
use crate::data::{self, Backup, BeforeSwitch, Policy};
use crate::data_restore::unwritten;
use crate::data_version::Known;
use crate::engine::{self, RealiseOptions, Realised};
use crate::flake;
use crate::origin::Trace;
use crate::preview::{self, Preview, PreviewOptions};
use crate::progress::{Console, FailedActivity, Format};
use crate::recovery::{self, Planned, Services, Watch};
use crate::rollback::{self, Aftermath, Asked};
use crate::snapshot::{
	self, Action, CURRENT_SYSTEM, DEFAULT_PROFILE, Observed, Outcome, Pending, Phase, Request,
	SnapshotStore, SourceKind, Status,
};
use crate::source;
use crate::units::{ActiveUnits, Tree};

pub const USAGE: &str = "usage: noxi system {build|test|boot|switch|dry-activate} [--flake PATH[#HOST] | --file PATH [--attr ATTR] [-I PATH] [--nixos-config PATH]] [--update [INPUT...]] [--profile-name NAME | --profile PATH] [--install-bootloader] [--ignore-boot-space] [--no-data-backup] [--no-snapshot] [--json] [--events] [--print-build-logs] [--out-link PATH] [--store-path PATH] [--expect-derivation DRV]\n       noxi system preview [--flake PATH[#HOST] | --file PATH [--attr ATTR] [-I PATH] [--nixos-config PATH]] [--no-build] [--baseline-lock PATH] [--trace-inputs] [--json] [--events] [--print-build-logs] [--store-path PATH] [--expect-derivation DRV]\n       noxi system candidate new|build|publish|refresh|show|list|discard ...\n       noxi system boot-space ...\n       noxi system fallback list|add|remove ...\n       noxi system recover [--retry | --previous] ...\n       noxi system source show|restore ...\n       noxi system data check|backup|list|restore|undo|delete ...\n       noxi system rollback [--to GENERATION] [--restore-source] [--keep-data | --restore-data] [--profile-name NAME | --profile PATH] [--no-snapshot] [--json] [--events]\n       noxi system deploy --target-host [USER@]HOST ...";

/// Environment variable naming an explicit system profile path.
pub const PROFILE_ENV: &str = "NOXI_SYSTEM_PROFILE";
/// Environment variable naming the running-system link.
pub const CURRENT_SYSTEM_ENV: &str = "NOXI_CURRENT_SYSTEM";
/// Environment variable naming the activation program to run instead of
/// `<toplevel>/bin/switch-to-configuration`.
pub const ACTIVATION_ENV: &str = "NOXI_ACTIVATION_PROGRAM";
/// Where `--profile-name NAME` profiles live, as in nixos-rebuild.
pub const SYSTEM_PROFILES_DIR: &str = "/nix/var/nix/profiles/system-profiles";
/// The flake used when no source is given and it has a `flake.nix`.
pub const DEFAULT_FLAKE_DIR: &str = "/etc/nixos";
/// The file used when no source is given and there is no default flake.
pub const DEFAULT_FILE: &str = "<nixpkgs/nixos>";
/// The attribute path of the system toplevel inside a NixOS configuration.
pub const TOPLEVEL: &str = "config.system.build.toplevel";

/// Experimental features enabled for flake builds.
const FEATURES: &str = "nix-command flakes";
/// Stack size for the evaluator thread, matching the compatibility commands.
pub(crate) const STACK_SIZE: usize = 64 * 1024 * 1024;

// Options.

/// Where the configuration comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SourceChoice {
	/// `--flake /etc/nixos` when `/etc/nixos/flake.nix` exists, otherwise
	/// `--file <nixpkgs/nixos>`.
	#[default]
	Default,
	/// `--flake PATH[#HOST]`.
	Flake(String),
	/// `--file PATH [--attr ATTR]`.
	File {
		path: String,
		attribute: Option<String>,
	},
}

/// Where the snapshot journal is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Journal {
	/// `--no-snapshot`: write no record.
	Disabled,
	/// [`SnapshotStore::default_location`].
	#[default]
	Default,
	/// An explicit directory, such as `NOXI_SNAPSHOT_DIR`.
	Dir(PathBuf),
}

/// What [`Builder::build`] is asked to realize.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildRequest {
	pub kind: SourceKind,
	/// The flake reference without its fragment, or the file path.
	pub source: String,
	/// The attribute path of the toplevel.
	pub attribute: String,
	/// The link the build should leave pointing at the result. It is the
	/// out-link for `build` and a temporary link otherwise.
	pub link: PathBuf,
}

impl BuildRequest {
	/// The installable as `nix build` takes it, or `FILE` with `--attr`.
	pub fn installable(&self) -> String {
		match self.kind {
			SourceKind::Flake => format!("{}#{}", self.source, self.attribute),
			SourceKind::File => format!("{} --attr {}", self.source, self.attribute),
		}
	}
}

/// A failed evaluation or build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildError {
	/// [`Phase::Evaluate`] or [`Phase::Build`].
	pub phase: Phase,
	pub message: String,
	/// The diagnostic code, when the phase alone does not determine it.
	pub code: Option<&'static str>,
	/// The evaluator's own report, when it was captured.
	pub detail: Option<String>,
	/// Where the failed build's log is kept.
	pub log: Option<String>,
	/// What needs the failed derivation, up to the system itself.
	pub required_by: Vec<String>,
}

impl BuildError {
	pub fn new(phase: Phase, message: impl Into<String>) -> Self {
		BuildError {
			phase,
			message: message.into(),
			code: None,
			detail: None,
			log: None,
			required_by: Vec::new(),
		}
	}

	pub fn with_code(mut self, code: &'static str) -> Self {
		self.code = Some(code);
		self
	}
}

/// Evaluates and realizes the toplevel, and registers profile generations.
pub trait Builder {
	/// Realize the toplevel and return its path.
	fn build(&self, request: &BuildRequest) -> Result<PathBuf, BuildError>;

	/// Evaluate and realize the toplevel, reporting progress on `console`.
	/// The default is [`Builder::build`], which reports nothing.
	fn realise(
		&self,
		request: &BuildRequest,
		_options: &RealiseOptions,
		_console: &mut Console<'_>,
	) -> Result<Realised, BuildError> {
		self.build(request).map(Realised::built)
	}

	/// Why `closure`, which this builder did not build, cannot be used.
	fn check_closure(&self, _closure: &Path) -> Result<(), String> {
		Ok(())
	}

	/// Create (or reuse) the profile generation pointing at `closure` and
	/// return its link. The caller holds the profile lock and switches the
	/// profile link afterwards. The default creates a plain symbolic link,
	/// numbered as [`profiles::create_generation`] numbers it.
	fn register_generation(&self, profile: &Path, closure: &Path) -> Result<PathBuf, String> {
		link_generation(profile, closure)
	}

	/// Where the files of the store are.
	fn tree(&self) -> Tree {
		Tree::default()
	}

	/// Compare the running system with a built one. `None` when this
	/// builder has no store to read them from.
	fn changes(
		&self,
		_running: &Path,
		_candidate: &Path,
		_active: &ActiveUnits,
		_started: i64,
	) -> Option<Result<Changes, String>> {
		None
	}
}

impl<F> Builder for F
where
	F: Fn(&BuildRequest) -> Result<PathBuf, BuildError>,
{
	fn build(&self, request: &BuildRequest) -> Result<PathBuf, BuildError> {
		self(request)
	}
}

/// Options for one `noxi system ACTION` run.
pub struct RebuildOptions {
	/// One of build, test, boot, switch and dry-activate.
	pub action: Action,
	pub source: SourceChoice,
	/// `--update [INPUT...]`: `Some(empty)` updates every input.
	pub update: Option<Vec<String>>,
	pub profile: PathBuf,
	/// The profile was chosen with `--profile` or `NOXI_SYSTEM_PROFILE`.
	pub profile_diverted: bool,
	pub current_system: PathBuf,
	/// Run this instead of `<toplevel>/bin/switch-to-configuration`.
	pub activation_program: Option<PathBuf>,
	pub install_bootloader: bool,
	/// `--ignore-boot-space`: go on when the boot partition is too small.
	pub ignore_boot_space: bool,
	/// `--no-data-backup`: do not make the backups the systems declare.
	pub no_data_backup: bool,
	pub journal: Journal,
	pub json: bool,
	/// The out-link for `build`; `./result` when `None`.
	pub out_link: Option<PathBuf>,
	/// The effective user id the privilege check uses.
	pub euid: u32,
	/// The host name selecting `nixosConfigurations.HOST` when a flake
	/// reference has no fragment.
	pub hostname: Option<String>,
	pub builder: Box<dyn Builder>,
	/// `--store-path PATH`: use this built system instead of building one.
	pub store_path: Option<PathBuf>,
	/// `--expect-derivation DRV`.
	pub expect_derivation: Option<String>,
	/// `noxi system preview`: report instead of leaving a result. The action
	/// is then [`Action::Build`]. With `out_link` the result is kept too, and
	/// the lock file may be written, as for a candidate.
	pub preview: Option<PreviewOptions>,
	/// Build this attribute of the source instead of the system.
	pub attribute: Option<String>,
	/// `-I` entries for a `--file` source.
	pub include: Vec<String>,
	pub display: Display,
}

/// How a run is shown on standard error.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Display {
	/// Plain unless [`main`] detects a terminal.
	pub styling: Styling,
	/// `--events`: one JSON object per line instead of text.
	pub format: Format,
	/// Keep a live status line; set by [`main`] on a terminal.
	pub live: bool,
	/// `--print-build-logs`: show the builds' own output.
	pub build_logs: bool,
	/// Standard error is this process's own, so what the engine writes to
	/// it directly has to become events too. Set by [`main`].
	pub owns_stderr: bool,
}

impl Display {
	pub(crate) fn console<'a>(&self, err: &'a mut dyn Write) -> Console<'a> {
		Console::new(err, self.styling, self.format)
			.live(self.live)
			.build_logs(self.build_logs)
	}

	pub(crate) fn captures_stderr(&self) -> bool {
		self.owns_stderr && self.format == Format::Json
	}

	/// The display of a command that runs on this process's terminal.
	pub(crate) fn detect(mut self) -> Self {
		self.styling = Styling::for_stderr();
		self.live = io::stderr().is_terminal() && self.styling.color;
		self.owns_stderr = true;
		self
	}
}

/// Options for `noxi system rollback`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RollbackRequest {
	/// The generation to select; the newest one older than the current
	/// when `None`.
	pub to: Option<u64>,
	pub profile: PathBuf,
	pub profile_diverted: bool,
	pub current_system: PathBuf,
	pub activation_program: Option<PathBuf>,
	pub journal: Journal,
	pub json: bool,
	pub euid: u32,
	pub display: Display,
	/// `--restore-source`: put the generation's configuration back, too.
	pub restore_source: bool,
	/// What to do about data the generation cannot read.
	pub data: Policy,
}

/// A parsed command line.
pub enum Invocation {
	Help,
	Rebuild(Box<RebuildOptions>),
	Rollback(RollbackRequest),
}

fn effective_uid() -> u32 {
	// SAFETY: `geteuid` has no preconditions.
	unsafe { libc::geteuid() }
}

/// Parse the arguments after `noxi system`, reading `NOXI_SYSTEM_PROFILE`,
/// `NOXI_CURRENT_SYSTEM`, `NOXI_ACTIVATION_PROGRAM` and
/// `NOXI_SNAPSHOT_DIR` through `env`. The builder is [`CompatBuilder`].
pub fn parse(
	args: Vec<String>,
	env: &dyn Fn(&str) -> Option<String>,
) -> Result<Invocation, String> {
	let env = |name: &str| env(name).filter(|value| !value.is_empty());
	let mut args = args.into_iter().peekable();
	let mut previewing = false;
	let mut preview = PreviewOptions::default();
	let action = match args.next().as_deref() {
		Some("build") => Action::Build,
		Some("test") => Action::Test,
		Some("boot") => Action::Boot,
		Some("switch") => Action::Switch,
		Some("dry-activate") => Action::DryActivate,
		Some("rollback") => Action::Rollback,
		Some("preview") => {
			previewing = true;
			Action::Build
		}
		Some("--help" | "-h" | "help") => return Ok(Invocation::Help),
		Some(other) => return Err(format!("unknown system action '{other}'")),
		None => return Err("missing system action".to_owned()),
	};
	let rollback = action == Action::Rollback;
	let mut flake = None;
	let mut file = None;
	let mut attribute = None;
	let mut update = None::<Vec<String>>;
	let mut profile_name = None;
	let mut profile = None;
	let mut install_bootloader = false;
	let mut ignore_boot_space = false;
	let mut no_data_backup = false;
	let mut restore_source = false;
	let mut data = Policy::default();
	let mut no_snapshot = false;
	let mut json = false;
	let mut out_link = None;
	let mut to = None;
	let mut display = Display::default();
	let mut store_path = None;
	let mut expect_derivation = None;
	let mut include = Vec::new();
	let mut nixos_config = None;
	let value = |flag: &str, args: &mut dyn Iterator<Item = String>| {
		args.next()
			.ok_or_else(|| format!("flag '{flag}' requires an argument"))
	};
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--help" | "-h" => return Ok(Invocation::Help),
			"--json" => json = true,
			"--events" => display.format = Format::Json,
			"--print-build-logs" | "-L" if !rollback => display.build_logs = true,
			"--store-path" if !rollback => {
				store_path = Some(PathBuf::from(value(&arg, &mut args)?));
			}
			"--expect-derivation" if !rollback => {
				expect_derivation = Some(value(&arg, &mut args)?);
			}
			"--no-build" if previewing => preview.no_build = true,
			"--trace-inputs" if previewing => preview.trace_inputs = true,
			"--baseline-lock" if previewing => {
				preview.baseline_lock = Some(PathBuf::from(value(&arg, &mut args)?));
			}
			"--no-snapshot" if !previewing => no_snapshot = true,
			"--profile-name" | "-p" => profile_name = Some(value(&arg, &mut args)?),
			"--profile" => profile = Some(PathBuf::from(value(&arg, &mut args)?)),
			"--to" if rollback => {
				let number = value(&arg, &mut args)?;
				to = Some(
					number
						.parse::<u64>()
						.map_err(|_| format!("'{number}' is not a generation number"))?,
				);
			}
			"--flake" if !rollback => flake = Some(value(&arg, &mut args)?),
			"--file" | "-f" if !rollback => file = Some(value(&arg, &mut args)?),
			"--attr" | "-A" if !rollback => attribute = Some(value(&arg, &mut args)?),
			"--include" | "-I" if !rollback => include.push(value(&arg, &mut args)?),
			"--nixos-config" if !rollback => nixos_config = Some(value(&arg, &mut args)?),
			"--install-bootloader" if !rollback && !previewing => install_bootloader = true,
			"--no-data-backup" if !rollback && !previewing => no_data_backup = true,
			"--restore-source" if rollback => restore_source = true,
			flag if rollback && data.flag(flag)? => {}
			"--ignore-boot-space" if !rollback && !previewing => ignore_boot_space = true,
			"--out-link" | "-o" if action == Action::Build && !previewing => {
				out_link = Some(PathBuf::from(value(&arg, &mut args)?))
			}
			"--update" if !rollback && !previewing => {
				let mut inputs = Vec::new();
				while let Some(next) = args.next_if(|next| !next.starts_with('-')) {
					inputs.push(next);
				}
				update = Some(inputs);
			}
			flag if flag.starts_with('-') => return Err(format!("unknown flag '{flag}'")),
			operand => return Err(format!("unexpected argument '{operand}'")),
		}
	}
	if profile.is_some() && profile_name.is_some() {
		return Err("'--profile' and '--profile-name' are mutually exclusive".to_owned());
	}
	let profile_diverted =
		profile.is_some() || (profile_name.is_none() && env(PROFILE_ENV).is_some());
	let profile = match (profile, profile_name) {
		(Some(path), _) => path,
		(None, Some(name)) if name == "system" => PathBuf::from(DEFAULT_PROFILE),
		(None, Some(name)) => {
			if name.is_empty() || name.contains('/') {
				return Err(format!("'{name}' is not a profile name"));
			}
			Path::new(SYSTEM_PROFILES_DIR).join(name)
		}
		(None, None) => {
			env(PROFILE_ENV).map_or_else(|| PathBuf::from(DEFAULT_PROFILE), PathBuf::from)
		}
	};
	let current_system =
		env(CURRENT_SYSTEM_ENV).map_or_else(|| PathBuf::from(CURRENT_SYSTEM), PathBuf::from);
	let activation_program = env(ACTIVATION_ENV).map(PathBuf::from);
	let journal = if no_snapshot {
		Journal::Disabled
	} else {
		match env(snapshot::DIR_ENV) {
			Some(dir) => Journal::Dir(PathBuf::from(dir)),
			None => Journal::Default,
		}
	};
	if rollback {
		return Ok(Invocation::Rollback(RollbackRequest {
			to,
			profile,
			profile_diverted,
			current_system,
			activation_program,
			journal,
			json,
			euid: effective_uid(),
			display,
			restore_source,
			data,
		}));
	}
	let source = match (flake, file, attribute) {
		(Some(_), Some(_), _) => {
			return Err("'--flake' and '--file' are mutually exclusive".to_owned());
		}
		(Some(_), None, Some(_)) => {
			return Err(
				"'--attr' selects an attribute of '--file'; with '--flake' use PATH#HOST"
					.to_owned(),
			);
		}
		(None, None, Some(_)) => return Err("'--attr' requires '--file'".to_owned()),
		(Some(reference), None, None) => SourceChoice::Flake(reference),
		(None, Some(path), attribute) => SourceChoice::File { path, attribute },
		(None, None, None) => SourceChoice::Default,
	};
	// As `-I nixos-config=PATH`, ahead of the others.
	if let Some(config) = nixos_config {
		include.insert(0, format!("nixos-config={config}"));
	}
	if !include.is_empty() && matches!(source, SourceChoice::Flake(_)) {
		return Err(
			"'-I' and '--nixos-config' are for a '--file' source; a flake has no lookup path"
				.to_owned(),
		);
	}
	if update.is_some() && matches!(source, SourceChoice::File { .. }) {
		return Err("'--update' re-locks flake inputs and needs a flake source".to_owned());
	}
	if store_path.is_some() && update.is_some() {
		return Err(
			"'--store-path' uses a system that is already built; it excludes '--update'".to_owned(),
		);
	}
	if store_path.is_some() && preview.no_build {
		return Err("'--store-path' names a built system; it excludes '--no-build'".to_owned());
	}
	Ok(Invocation::Rebuild(Box::new(RebuildOptions {
		preview: previewing.then_some(preview),
		attribute: None,
		include,
		action,
		source,
		update,
		profile,
		profile_diverted,
		current_system,
		activation_program,
		install_bootloader,
		ignore_boot_space,
		no_data_backup,
		journal,
		json,
		out_link,
		euid: effective_uid(),
		hostname: snapshot::host_name(),
		builder: Box::new(CompatBuilder),
		store_path,
		expect_derivation,
		display,
	})))
}

/// The machine `args` and the environment name, for a command that is not a
/// rebuild. `args` are the options every command takes.
pub(crate) fn machine_options(mut args: Vec<String>) -> Result<Box<RebuildOptions>, String> {
	args.insert(0, "preview".to_owned());
	match parse(args, &|name| std::env::var(name).ok())? {
		Invocation::Rebuild(options) => Ok(options),
		_ => Err("the options could not be read".to_owned()),
	}
}

/// The options of `noxi system build --no-snapshot` for `source`.
pub(crate) fn default_options(source: SourceChoice) -> Result<RebuildOptions, String> {
	match parse(vec!["preview".to_owned()], &|name| std::env::var(name).ok())? {
		Invocation::Rebuild(options) => Ok(RebuildOptions { source, ..*options }),
		_ => Err("the build options could not be read".to_owned()),
	}
}

// The in-process compatibility builder.

/// Evaluates and builds in this process as `nix-build` (for `--file`) and
/// `nix build` (for `--flake`) do, and registers generations as
/// `nix-env --set` does.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompatBuilder;

pub(crate) fn load_settings(flakes: bool) -> Result<Settings, String> {
	let mut settings = Settings::load(|name| {
		let value = std::env::var(name).ok();
		if flakes && name == "NIX_CONFIG" {
			// Enabling the features ahead of `NIX_CONFIG` keeps flake
			// settings given there from being ignored.
			Some(format!(
				"extra-experimental-features = {FEATURES}\n{}",
				value.unwrap_or_default()
			))
		} else {
			value
		}
	})
	.map_err(|e| format!("cannot load settings: {e}"))?;
	if flakes {
		settings
			.set("extra-experimental-features", FEATURES)
			.map_err(|e| e.to_string())?;
	}
	Ok(settings)
}

/// The selected store, with its URI.
fn open_store() -> Result<(Rc<dyn noxi_store::Store>, String), String> {
	let settings = load_settings(false)?;
	let uri = noxi_commands::store::store_uri(None, &settings);
	let opened = noxi_commands::store::open(&uri, &settings)?
		.ok_or_else(|| format!("the store '{uri}' cannot be read"))?;
	Ok((opened.store, uri))
}

pub(crate) fn failure_message(failure: Failure) -> String {
	match failure {
		Failure::Usage(message) | Failure::Error(message) | Failure::Exit(_, message) => message,
	}
}

impl Builder for CompatBuilder {
	fn build(&self, request: &BuildRequest) -> Result<PathBuf, BuildError> {
		let mut sink = io::sink();
		let mut console = Console::new(&mut sink, Styling::PLAIN, Format::Text);
		let realised = self.realise(request, &RealiseOptions::default(), &mut console)?;
		realised
			.closure
			.ok_or_else(|| BuildError::new(Phase::Build, "the build has no result"))
	}

	fn realise(
		&self,
		request: &BuildRequest,
		options: &RealiseOptions,
		console: &mut Console<'_>,
	) -> Result<Realised, BuildError> {
		engine::realise(request, options, console)
	}

	fn check_closure(&self, closure: &Path) -> Result<(), String> {
		let path = StorePath::from_absolute_path(closure.as_os_str().as_encoded_bytes())
			.map_err(|_| format!("'{}' is not a store path", closure.display()))?;
		let (store, uri) = open_store()?;
		match store.is_valid_path(&path) {
			Ok(true) => Ok(()),
			Ok(false) => Err(format!(
				"'{}' is not in the store '{uri}'",
				closure.display()
			)),
			Err(e) => Err(e.to_string()),
		}
	}

	fn tree(&self) -> Tree {
		open_store()
			.ok()
			.and_then(|(store, _)| {
				let real = store.local_store()?.config().real_store_dir.clone();
				Some(Tree::new(nix_compat::store_path::store_dir(), real))
			})
			.unwrap_or_default()
	}

	fn changes(
		&self,
		running: &Path,
		candidate: &Path,
		active: &ActiveUnits,
		started: i64,
	) -> Option<Result<Changes, String>> {
		Some(open_store().and_then(|(store, _)| {
			Changes::between(store.as_ref(), running, candidate, active, started)
		}))
	}

	/// `nix-env --set`: a generation that is also a garbage-collector root
	/// in the store, when `closure` is a store path.
	fn register_generation(&self, profile: &Path, closure: &Path) -> Result<PathBuf, String> {
		let Ok(path) = StorePath::from_absolute_path(closure.as_os_str().as_encoded_bytes()) else {
			return link_generation(profile, closure);
		};
		let settings = load_settings(false)?;
		let uri = noxi_commands::store::store_uri(None, &settings);
		let opened = noxi_commands::store::open(&uri, &settings)?
			.ok_or_else(|| format!("the store '{uri}' cannot hold profile generations"))?;
		profiles::create_generation(opened.store.as_ref(), profile, &path)
			.map_err(|e| e.to_string())
	}
}

/// The link of generation `number` of `profile`.
pub(crate) fn generation_link(profile: &Path, number: u64) -> PathBuf {
	PathBuf::from(format!("{}-{number}-link", profile.display()))
}

/// The generation number [`link_generation`] would use for `closure`, and
/// whether it already exists.
pub(crate) fn proposed_generation(profile: &Path, closure: &Path) -> (u64, bool) {
	let generations = profiles::find_generations(profile)
		.map(|(generations, _)| generations)
		.unwrap_or_default();
	match generations.last() {
		Some(last) if fs::read_link(&last.path).is_ok_and(|target| target == closure) => {
			(last.number, true)
		}
		Some(last) => (last.number + 1, false),
		None => (1, false),
	}
}

/// A generation link to `closure` without a store: the last generation if
/// it already points there, else a new one numbered after it.
pub fn link_generation(profile: &Path, closure: &Path) -> Result<PathBuf, String> {
	let (number, exists) = proposed_generation(profile, closure);
	let link = generation_link(profile, number);
	if !exists {
		std::os::unix::fs::symlink(closure, &link)
			.map_err(|e| format!("cannot create generation link \"{}\": {e}", link.display()))?;
	}
	Ok(link)
}

// Observed state.

/// The profile's current generation, its link target (the boot default) and
/// the running-system link.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct State {
	generation: Option<u64>,
	boot: Option<PathBuf>,
	running: Option<PathBuf>,
}

fn read_link(path: &Path) -> Option<PathBuf> {
	fs::read_link(path).ok()
}

/// The target of a profile link: the generation link's own target, so that
/// the boot default compares with closures.
pub(crate) fn profile_target(profile: &Path) -> Option<PathBuf> {
	let link = read_link(profile)?;
	let link = if link.is_relative() {
		profile.parent().unwrap_or(Path::new("/")).join(link)
	} else {
		link
	};
	read_link(&link).or(Some(link))
}

fn observe(profile: &Path, current_system: &Path) -> State {
	State {
		generation: profiles::find_generations(profile)
			.ok()
			.and_then(|(_, current)| current),
		boot: profile_target(profile),
		running: read_link(current_system),
	}
}

/// The generation of `profile` whose link points at `closure`.
pub(crate) fn generation_of(profile: &Path, closure: &Path) -> Option<u64> {
	let (generations, _) = profiles::find_generations(profile).ok()?;
	generations
		.iter()
		.rev()
		.find(|generation| read_link(&generation.path).as_deref() == Some(closure))
		.map(|generation| generation.number)
}

// Reporting.

/// The facts behind a failed build or activation.
#[derive(Default)]
struct Failed {
	activities: Vec<FailedActivity>,
	/// The evaluator's own report, when it was captured.
	detail: Option<String>,
	log: Option<String>,
	required_by: Vec<String>,
	/// The activation step that was running, and the units that failed.
	step: Option<&'static str>,
	units: Vec<String>,
}

/// What the run observed; rendered as text or as the `--json` object.
pub(crate) struct Report {
	action: Action,
	source: Option<Value>,
	lock: Option<Value>,
	update: Option<Value>,
	closure: Option<PathBuf>,
	out_link: Option<PathBuf>,
	profile: PathBuf,
	current_system: PathBuf,
	before: Option<State>,
	after: Option<State>,
	snapshot: Option<String>,
	/// Why no snapshot id is reported.
	snapshot_note: Option<String>,
	outcome: Outcome,
	hint: Option<String>,
	rollback: Option<String>,
	notes: Vec<String>,
	/// The diagnostic code, when the phase alone does not determine it.
	code: Option<&'static str>,
	/// The derivation the closure was built from, when it is known.
	derivation: Option<String>,
	/// The expected work, as the plan event has it.
	plan: Option<Value>,
	/// The run is a preview, whose action is a build.
	previewing: bool,
	/// How the built system differs from the running one.
	changes: Option<Result<Changes, String>>,
	preview: Option<Preview>,
	/// What installing the system does to the boot partition.
	boot_space: Option<Assessment>,
	/// The backup of declared data, and what a rollback found about it.
	backup: Option<Backup>,
	/// How the units are after the activation.
	services: Option<Services>,
	/// What a rollback did about the data and the source.
	aftermath: Option<Aftermath>,
	/// What the engine or the activation reported about a failure.
	failure: Failed,
	/// How a failure left the profile and running system, also appended
	/// to the outcome message.
	impact: Option<String>,
	started: std::time::Instant,
}

impl Report {
	fn new(action: Action, profile: &Path, current_system: &Path) -> Self {
		Report {
			code: None,
			derivation: None,
			plan: None,
			previewing: false,
			changes: None,
			preview: None,
			boot_space: None,
			backup: None,
			services: None,
			aftermath: None,
			failure: Failed::default(),
			impact: None,
			started: std::time::Instant::now(),
			action,
			source: None,
			lock: None,
			update: None,
			closure: None,
			out_link: None,
			profile: profile.to_owned(),
			current_system: current_system.to_owned(),
			before: None,
			after: None,
			snapshot: None,
			snapshot_note: None,
			outcome: Outcome::not_applied(None, "the operation did not start"),
			hint: None,
			rollback: None,
			notes: Vec::new(),
		}
	}

	/// Print the failure, if there is one, and the closing status line.
	pub(crate) fn show(&self, console: &mut Console<'_>) {
		let elapsed = self.started.elapsed();
		let verb = match self.outcome.status {
			Status::Success => {
				console.close("Finished", Tone::Progress, self.name(), "in", elapsed);
				return;
			}
			Status::NotApplied => "Stopped",
			Status::Failed => "Failed",
		};
		console.diagnostic(
			&failure_diagnostic(self),
			self.outcome.phase.map(Phase::as_str),
		);
		console.close(verb, Tone::Failure, self.name(), "after", elapsed);
	}

	pub(crate) fn status(&self) -> Status {
		self.outcome.status
	}

	pub(crate) fn snapshot_id(&self) -> Option<&str> {
		self.snapshot.as_deref()
	}

	pub(crate) fn derivation(&self) -> Option<&str> {
		self.derivation.as_deref()
	}

	pub(crate) fn closure(&self) -> Option<&Path> {
		self.closure.as_deref()
	}

	/// The diagnostic code of a run that did not succeed.
	fn code(&self) -> Option<&'static str> {
		if self.outcome.status == Status::Success {
			return None;
		}
		self.code.or_else(|| {
			self.outcome
				.phase
				.map(|phase| phase_code(self.action, phase))
		})
	}

	/// The failed activity a diagnostic is about: the first one that is not
	/// the activation itself. A source that the evaluator could not fetch
	/// while the evaluation went on is the cause only when nothing else
	/// failed; one that a derivation fetches is a failure like any other.
	fn culprit(&self) -> Option<&FailedActivity> {
		let activities = &self.failure.activities;
		let evaluators = |activity: &FailedActivity| {
			activity.kind == ActivityKind::Fetch
				&& !activity
					.artifact
					.as_ref()
					.is_some_and(|artifact| artifact.ends_with(".drv"))
		};
		activities
			.iter()
			.find(|activity| activity.kind != ActivityKind::Activation && !evaluators(activity))
			.or_else(|| {
				activities
					.iter()
					.find(|activity| activity.kind != ActivityKind::Activation)
			})
	}

	pub(crate) fn json(&self) -> Value {
		let path = |path: &Option<PathBuf>| {
			path.as_ref()
				.map(|path| path.to_string_lossy().into_owned())
		};
		let pair = |get: &dyn Fn(&State) -> Value| {
			json!({
				"before": self.before.as_ref().map_or(Value::Null, get),
				"after": self.after.as_ref().map_or(Value::Null, get),
			})
		};
		json!({
			"action": self.name(),
			"source": self.source.clone().unwrap_or(Value::Null),
			"lock": self.lock.clone().unwrap_or(Value::Null),
			"update": self.update.clone().unwrap_or(Value::Null),
			"derivation": self.derivation,
			"closure": path(&self.closure),
			"plan": self.plan,
			"changes": self.changes.as_ref().and_then(|changes| changes.as_ref().ok()).map(Changes::json),
			"preview": self.preview.as_ref().map(Preview::json),
			"boot_space": self.boot_space.as_ref().map(Assessment::json),
			"services": self.services.as_ref().map(Services::json),
			"data": self.aftermath.as_ref().map(|after| &after.data),
			"data_backup": self.backup.as_ref().map(Backup::json),
			"generation_source": self.aftermath.as_ref().map(|after| &after.source),
			"out_link": path(&self.out_link),
			"profile": self.profile.to_string_lossy(),
			"current_system": self.current_system.to_string_lossy(),
			"generation": pair(&|state| json!(state.generation)),
			"running": pair(&|state| json!(path(&state.running))),
			"boot": pair(&|state| json!(path(&state.boot))),
			"snapshot": self.snapshot,
			"outcome": {
				"status": self.outcome.status.as_str(),
				"phase": self.outcome.phase.map(Phase::as_str),
				"message": self.outcome.message,
				"code": self.code(),
				"detail": self.failure.detail,
				"step": self.failure.step,
				"units": self.failure.units,
				"required_by": self.failure.required_by,
				"log": self.failure.log,
				"failures": self
					.failure
					.activities
					.iter()
					.map(FailedActivity::json)
					.collect::<Vec<_>>(),
			},
			"rollback": self.rollback,
		})
	}

	/// What a preview has to say, as lines of text.
	pub(crate) fn preview_lines(&self) -> Vec<String> {
		let mut lines = self.preview.as_ref().map_or_else(Vec::new, Preview::lines);
		lines.extend(self.boot_space.iter().flat_map(Assessment::lines));
		lines
	}

	/// The action as the user asked for it.
	fn name(&self) -> &'static str {
		if self.previewing {
			"preview"
		} else {
			self.action.as_str()
		}
	}

	fn write_preview(&self, out: &mut dyn Write) -> io::Result<()> {
		let show = |path: Option<&PathBuf>, none: &str| {
			path.map_or_else(|| none.to_owned(), |path| path.display().to_string())
		};
		let running = self
			.before
			.as_ref()
			.and_then(|state| state.running.as_ref());
		writeln!(out, "Running: {}", show(running, "not known"))?;
		writeln!(
			out,
			"Candidate: {}",
			show(self.closure.as_ref(), "not built")
		)?;
		if let Some(derivation) = &self.derivation {
			writeln!(out, "Derivation: {derivation}")?;
		}
		for line in self.preview_lines() {
			writeln!(out, "{line}")?;
		}
		Ok(())
	}

	fn write_text(&self, out: &mut dyn Write) -> io::Result<()> {
		let show = |path: &Option<PathBuf>| {
			path.as_ref()
				.map_or_else(|| "none".to_owned(), |path| path.display().to_string())
		};
		if self.preview.is_some() && self.outcome.status == Status::Success {
			return self.write_preview(out);
		}
		writeln!(out, "action: {}", self.name())?;
		let status = self.outcome.status.as_str();
		match self.outcome.phase {
			Some(phase) if self.outcome.status != Status::Success => {
				writeln!(out, "outcome: {status} in phase {}", label(phase))?
			}
			_ => writeln!(out, "outcome: {status}")?,
		}
		writeln!(out, "closure: {}", show(&self.closure))?;
		if let Some(link) = &self.out_link {
			writeln!(out, "out link: {}", link.display())?;
		}
		writeln!(out, "profile: {}", self.profile.display())?;
		match (&self.before, &self.after) {
			(Some(before), Some(after)) => {
				let number =
					|n: Option<u64>| n.map_or_else(|| "none".to_owned(), |n| n.to_string());
				let generation_of = |path: &Option<PathBuf>| {
					path.as_ref()
						.and_then(|path| generation_of(&self.profile, path))
						.map_or_else(String::new, |n| format!(" (generation {n})"))
				};
				let change = |what: &str, a: &Option<PathBuf>, b: &Option<PathBuf>| {
					if a == b {
						format!("{what}: unchanged, {}{}", show(b), generation_of(b))
					} else {
						format!(
							"{what}: changed, {}{} -> {}{}",
							show(a),
							generation_of(a),
							show(b),
							generation_of(b)
						)
					}
				};
				writeln!(
					out,
					"{}",
					change("running system", &before.running, &after.running)
				)?;
				writeln!(out, "{}", change("boot default", &before.boot, &after.boot))?;
				if before.generation == after.generation {
					writeln!(
						out,
						"current generation: {} (unchanged)",
						number(after.generation)
					)?;
				} else {
					writeln!(
						out,
						"current generation: {} (was {})",
						number(after.generation),
						number(before.generation)
					)?;
				}
				writeln!(out, "previous generation: {}", number(before.generation))?;
			}
			_ => writeln!(out, "system state: not read; nothing was changed")?,
		}
		match (&self.snapshot, &self.snapshot_note) {
			(Some(id), _) => writeln!(out, "snapshot: {id}")?,
			(None, Some(note)) => writeln!(out, "snapshot: none ({note})")?,
			(None, None) => writeln!(out, "snapshot: none")?,
		}
		if let Some(services) = self.services.as_ref().filter(|it| it.unknown.is_none()) {
			let lines = services.lines();
			if lines.is_empty() {
				writeln!(out, "services: as the system wants them")?;
			}
			for line in lines {
				writeln!(out, "service {line}")?;
			}
		}
		if let Some(backup) = &self.backup {
			writeln!(out, "data backup: {}", backup.line())?;
		}
		if let Some(rollback) = &self.rollback {
			writeln!(out, "rollback: {rollback}")?;
		}
		for note in &self.notes {
			writeln!(out, "note: {note}")?;
		}
		Ok(())
	}
}

/// The phase name as the phase lines print it.
fn label(phase: Phase) -> &'static str {
	match phase {
		Phase::PrepareActivation => "prepare activation",
		other => other.as_str(),
	}
}

/// The diagnostic code for a failure in `phase` when the run did not
/// record a more specific one.
fn phase_code(action: Action, phase: Phase) -> &'static str {
	match phase {
		Phase::Resolve if action == Action::Rollback => codes::ROLLBACK_TARGET,
		Phase::Resolve => codes::RESOLVE_SOURCE,
		Phase::Update => codes::UPDATE_INPUTS,
		Phase::Evaluate => codes::EVALUATION,
		Phase::Build => codes::BUILD,
		Phase::PrepareActivation => codes::PREPARE_ACTIVATION,
		Phase::Activate => codes::ACTIVATION_FAILED,
		Phase::Verify => codes::VERIFY,
	}
}

/// What failed, in one line.
fn failed_activity_message(activity: &FailedActivity) -> String {
	let what = match activity.kind {
		ActivityKind::Fetch => "fetching",
		ActivityKind::Substitute | ActivityKind::Copy => "copying",
		_ => "build of",
	};
	let step = activity
		.step
		.as_ref()
		.map_or_else(String::new, |step| format!(" in {step}"));
	let host = activity
		.host
		.as_ref()
		.map_or_else(String::new, |host| match activity.kind {
			ActivityKind::Substitute | ActivityKind::Copy => format!(" from {host}"),
			_ => format!(" on {host}"),
		});
	format!(
		"{what} `{}`{host} failed{step} after {}",
		activity.name,
		format_duration(activity.elapsed)
	)
}

/// The failure as one rustc-style diagnostic: the cause as the title, the
/// phase and the state left behind as notes, and the hint as help.
fn failure_diagnostic(report: &Report) -> Diagnostic {
	let message = report
		.outcome
		.message
		.as_deref()
		.unwrap_or("the operation did not complete");
	let title = report
		.impact
		.as_deref()
		.and_then(|impact| message.strip_suffix(&format!("; {impact}")))
		.unwrap_or(message);
	let mut diagnostic = Diagnostic::error(report.code(), title);
	if let Some(culprit) = report
		.culprit()
		.filter(|_| report.outcome.phase == Some(Phase::Build))
	{
		let log = report
			.failure
			.log
			.clone()
			.unwrap_or_else(|| format!("log of {}", culprit.name));
		if let Some(excerpt) = culprit.excerpt(log) {
			diagnostic = diagnostic.with_log(excerpt);
		}
		if !report.failure.required_by.is_empty() {
			let chain: Vec<String> = report
				.failure
				.required_by
				.iter()
				.map(|name| format!("`{name}`"))
				.collect();
			diagnostic = diagnostic.note(format!("required by {}", chain.join(" -> ")));
		}
		if let Some(derivation) = culprit
			.artifact
			.as_ref()
			.filter(|artifact| artifact.ends_with(".drv"))
		{
			diagnostic = diagnostic.help(format!("see the full log with `noxi log {derivation}`"));
		}
	}
	if !report.failure.units.is_empty() {
		diagnostic = diagnostic.note(format!(
			"these units failed: {}",
			report.failure.units.join(", ")
		));
	}
	if let Some(phase) = report.outcome.phase {
		diagnostic = diagnostic.note(format!(
			"`noxi system {}` stopped in the {} phase",
			report.action,
			label(phase)
		));
	}
	if let Some(impact) = &report.impact {
		diagnostic = diagnostic.note(impact.clone());
	}
	if let Some(hint) = &report.hint {
		diagnostic = diagnostic.help(hint.clone());
	}
	diagnostic
}

fn sha256_hex(bytes: &[u8]) -> String {
	Sha256::digest(bytes)
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect()
}

fn mutates(action: Action) -> bool {
	matches!(
		action,
		Action::Test | Action::Boot | Action::Switch | Action::Rollback
	)
}

/// Why an unprivileged run must stop before touching anything, if it must.
/// A run is diverted when everything it would mutate is overridden: the
/// activation program for `test`, and also the profile for the others.
pub(crate) fn refusal(
	action: Action,
	euid: u32,
	profile_diverted: bool,
	activation_diverted: bool,
) -> Option<String> {
	if !mutates(action) || euid == 0 {
		return None;
	}
	let diverted = match action {
		Action::Test => activation_diverted,
		_ => activation_diverted && profile_diverted,
	};
	(!diverted).then(|| {
		format!(
			"'noxi system {action}' changes the running system or its profile and must run as root; nothing was changed"
		)
	})
}

pub(crate) fn open_journal(journal: &Journal) -> Option<Result<SnapshotStore, snapshot::Error>> {
	match journal {
		Journal::Disabled => None,
		Journal::Default => Some(SnapshotStore::default_location()),
		Journal::Dir(dir) => Some(SnapshotStore::open(dir.clone())),
	}
}

/// The rollback hint: back to the previous generation with
/// `noxi system rollback`, and the snapshot that recorded it, if any.
fn rollback_hint(
	report: &Report,
	journal: Option<&SnapshotStore>,
	default_profile: bool,
) -> Option<String> {
	if report.outcome.status == Status::NotApplied {
		// Another activation changed what is different now, and can still be
		// at it: nothing here is to be run beside it.
		return None;
	}
	let (before, after) = (report.before.as_ref()?, report.after.as_ref()?);
	let profile_flag = if default_profile {
		String::new()
	} else {
		format!(" --profile {}", report.profile.display())
	};
	if before.generation != after.generation {
		let previous = before.generation?;
		let mut hint = format!("noxi system rollback --to {previous}{profile_flag}");
		let recorded = journal
			.and_then(|journal| journal.list().ok())
			.and_then(|records| {
				records.into_iter().rev().find(|record| {
					record.profile == report.profile
						&& record.generation.after == Some(previous)
						&& record.outcome.status == Status::Success
						&& record.closure.is_some()
				})
			});
		if let Some(record) = recorded {
			hint.push_str(&format!(", or noxi snapshot rollback {}", record.id));
		}
		return Some(hint);
	}
	if before.running != after.running {
		return Some(format!(
			"run {}/bin/switch-to-configuration switch, or reboot, to return to the boot default",
			report.profile.display()
		));
	}
	None
}

/// Print the diagnostic, if any, the closing status line and the final
/// report; return the exit status.
fn conclude(
	report: &Report,
	out: &mut dyn Write,
	console: &mut Console<'_>,
	json: bool,
) -> ExitCode {
	let failed = report.outcome.status != Status::Success;
	record(report);
	report.show(console);
	let written = if json {
		writeln!(out, "{}", report.json())
	} else {
		report.write_text(out)
	};
	if let Err(e) = written {
		let diagnostic = Diagnostic::error(
			Some(codes::VERIFY),
			format!("cannot print the final report: {e}"),
		);
		console.diagnostic(&diagnostic, None);
		return ExitCode::FAILURE;
	}
	if failed {
		ExitCode::FAILURE
	} else {
		ExitCode::SUCCESS
	}
}

/// Count the operation, and note its failure in diagnostics.
fn record(report: &Report) {
	let action = match report.action {
		Action::Build => "build",
		Action::Test => "test",
		Action::Boot => "boot",
		Action::Switch => "switch",
		Action::DryActivate => "dry_activate",
		Action::Rollback => "rollback",
	};
	let outcome = match report.outcome.status {
		Status::Success => "success",
		Status::Failed => "failure",
		Status::NotApplied => "not_applied",
	};
	let phase = report
		.outcome
		.phase
		.filter(|_| report.outcome.status != Status::Success);
	let code = report
		.code
		.or_else(|| phase.map(|phase| phase_code(report.action, phase)));
	let phase = phase.map(Phase::as_str);
	noxi_telemetry::usage::record(noxi_telemetry::usage::Event::system(
		action,
		outcome,
		phase,
		code,
		report.started.elapsed(),
	));
	noxi_telemetry::diag::count(
		"noxi.system.operations",
		&[("noxi.system.action", action), ("noxi.outcome", outcome)],
		1,
	);
	if let Some(code) = code {
		noxi_telemetry::diag::event(
			"noxi.diagnostic",
			true,
			&[("error.type", code), ("noxi.system.action", action)],
		);
	}
}

/// A sentence on how the profile and running system differ from before.
fn impact(before: &State, after: &State) -> String {
	let profile = if before.generation == after.generation && before.boot == after.boot {
		"the profile and boot default are unchanged".to_owned()
	} else {
		format!(
			"the profile now points at generation {} (boot default changed)",
			after
				.generation
				.map_or_else(|| "none".to_owned(), |n| n.to_string())
		)
	};
	let running = if before.running == after.running {
		"the running system link is unchanged"
	} else {
		"the running system link changed"
	};
	format!("{profile}; {running}")
}

// Resolve.

pub(crate) struct Resolved {
	pub(crate) kind: SourceKind,
	/// Flake reference without fragment, or file path.
	pub(crate) source: String,
	pub(crate) attribute: String,
	/// The local flake directory, for `--update`.
	pub(crate) flake_dir: Option<PathBuf>,
	pub(crate) lock: Option<PathBuf>,
}

/// The local directory a flake reference names, if it is local.
pub(crate) fn local_flake_dir(reference: &str) -> Option<&str> {
	if let Some(path) = reference.strip_prefix("path:") {
		return Some(path.split('?').next().unwrap_or(path));
	}
	if let Some(path) = reference.strip_prefix("git+file://") {
		return Some(path.split('?').next().unwrap_or(path));
	}
	(!reference.contains(':')).then_some(reference)
}

pub(crate) fn resolve(source: &SourceChoice, hostname: Option<&str>) -> Result<Resolved, String> {
	let source = match source {
		SourceChoice::Default => {
			let flake = Path::new(DEFAULT_FLAKE_DIR).join("flake.nix");
			if flake.exists() {
				// It can be a symbolic link to the actual flake.
				let flake = fs::canonicalize(&flake)
					.map_err(|e| format!("cannot resolve \"{}\": {e}", flake.display()))?;
				SourceChoice::Flake(
					flake
						.parent()
						.unwrap_or(Path::new("/"))
						.to_string_lossy()
						.into_owned(),
				)
			} else {
				SourceChoice::File {
					path: DEFAULT_FILE.to_owned(),
					attribute: None,
				}
			}
		}
		other => other.clone(),
	};
	match source {
		SourceChoice::Flake(reference) => {
			let (path, host) = reference.split_once('#').unwrap_or((&reference, ""));
			if host.contains('"') {
				return Err(format!("'{host}' is not a host name"));
			}
			let host = if host.is_empty() {
				hostname.unwrap_or("default")
			} else {
				host
			};
			let attribute = format!("nixosConfigurations.\"{host}\".{TOPLEVEL}");
			let path = if path.is_empty() { "." } else { path };
			let (source, flake_dir) = match local_flake_dir(path) {
				Some(local) => {
					let dir = fs::canonicalize(local)
						.map_err(|e| format!("cannot open flake directory '{local}': {e}"))?;
					if !dir.join("flake.nix").is_file() {
						return Err(format!(
							"directory '{}' does not contain a flake.nix",
							dir.display()
						));
					}
					// A `path:` flake cannot be a link, and a relative path means
					// something else in another directory.
					let scheme = ["path:", "git+file://"]
						.into_iter()
						.find(|scheme| path.starts_with(scheme));
					let query = path.find('?').map_or("", |at| &path[at..]);
					let source = match scheme {
						Some(scheme) => format!("{scheme}{}{query}", dir.display()),
						None => dir.to_string_lossy().into_owned(),
					};
					(source, Some(dir))
				}
				None => (path.to_owned(), None),
			};
			let lock = flake_dir.as_ref().map(|dir| dir.join("flake.lock"));
			Ok(Resolved {
				kind: SourceKind::Flake,
				source,
				attribute,
				flake_dir,
				lock,
			})
		}
		SourceChoice::File { path, attribute } => {
			let attribute = match attribute {
				Some(attribute) => format!("{attribute}.{TOPLEVEL}"),
				None => TOPLEVEL.to_owned(),
			};
			let source = if path.starts_with('<') {
				path
			} else {
				let cwd = std::env::current_dir()
					.map_err(|e| format!("cannot read the current directory: {e}"))?;
				let mut file = noxi_commands::instantiate::absolute_path(&cwd, Path::new(&path));
				if file.is_dir() {
					// As nixos-rebuild: a directory means its system.nix,
					// or its default.nix.
					if file.join("system.nix").exists() {
						file = file.join("system.nix");
					} else if file.join("default.nix").exists() {
						file = file.join("default.nix");
					}
				}
				if !file.exists() {
					return Err(format!(
						"configuration file '{}' does not exist",
						file.display()
					));
				}
				file.to_string_lossy().into_owned()
			};
			Ok(Resolved {
				kind: SourceKind::File,
				source,
				attribute,
				flake_dir: None,
				lock: None,
			})
		}
		SourceChoice::Default => unreachable!("the default source was resolved above"),
	}
}

// The rebuild.

/// Run one `noxi system ACTION`.
pub fn rebuild(options: RebuildOptions, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let console = &mut options.display.console(err);
	let _span = noxi_telemetry::diag::span("noxi.system.operation");
	let report = perform(&options, console);
	conclude(&report, out, console, options.json)
}

/// Run one action and report it, without printing the report.
pub(crate) fn perform(options: &RebuildOptions, console: &mut Console<'_>) -> Report {
	let action = options.action;
	let mut report = Report::new(action, &options.profile, &options.current_system);
	report.previewing = options.preview.is_some() && options.out_link.is_none();
	let default_profile = options.profile == Path::new(DEFAULT_PROFILE);
	if action == Action::Rollback {
		report.outcome = Outcome::not_applied(None, "use noxi system rollback");
		return report;
	}

	// The privilege check runs before anything reads the profile.
	if let Some(message) = refusal(
		action,
		options.euid,
		options.profile_diverted,
		options.activation_program.is_some(),
	) {
		report.outcome = Outcome::not_applied(Some(Phase::PrepareActivation), message);
		report.hint = Some(format!("run 'noxi system {action}' as root"));
		report.code = Some(codes::ACTIVATION_REFUSED);
		report.snapshot_note = Some("refused before recording".to_owned());
		return report;
	}

	// Resolve.
	let resolved = match (&options.source, &options.store_path) {
		// The system stands for its own source.
		(SourceChoice::Default, Some(path)) => Ok(Resolved {
			kind: SourceKind::File,
			source: path.to_string_lossy().into_owned(),
			attribute: String::new(),
			flake_dir: None,
			lock: None,
		}),
		(source, _) => resolve(source, options.hostname.as_deref()),
	};
	let resolved = match resolved {
		Ok(resolved) => Resolved {
			attribute: options.attribute.clone().unwrap_or(resolved.attribute),
			..resolved
		},
		Err(message) => {
			report.outcome = Outcome::failed(Phase::Resolve, message);
			report.hint = Some(
				"check the --flake or --file argument; nothing was built or activated".to_owned(),
			);
			report.snapshot_note = Some("failed before recording".to_owned());
			return report;
		}
	};
	if !options.include.is_empty() && resolved.kind == SourceKind::Flake {
		report.outcome = Outcome::failed(
			Phase::Resolve,
			format!("'{}' is a flake, which has no lookup path", resolved.source),
		);
		report.hint =
			Some("leave out '-I' and '--nixos-config', or name a file with '--file'".to_owned());
		report.snapshot_note = Some("failed before recording".to_owned());
		return report;
	}
	if options.update.is_some() && resolved.flake_dir.is_none() {
		report.outcome = Outcome::failed(
			Phase::Resolve,
			format!(
				"'--update' needs a local flake directory, and '{}' is not one",
				resolved.source
			),
		);
		report.hint =
			Some("pass --flake with a local directory, or rebuild without --update".to_owned());
		report.snapshot_note = Some("failed before recording".to_owned());
		return report;
	}
	let revision = resolved
		.flake_dir
		.as_ref()
		.map(|dir| dir.to_string_lossy().into_owned())
		.or_else(|| (!resolved.source.starts_with('<')).then(|| resolved.source.clone()))
		.map(|path| snapshot::source_revision(&path))
		.unwrap_or((None, None));
	report.source = Some(json!({
		"kind": resolved.kind.as_str(),
		"path": resolved.source,
		"attribute": resolved.attribute,
		"revision": revision.0,
		"dirty": revision.1,
	}));
	let lock_bytes = resolved.lock.as_ref().and_then(|lock| fs::read(lock).ok());
	let lock_text = match (&resolved.lock, &lock_bytes) {
		(Some(path), Some(bytes)) => {
			let sha256 = sha256_hex(bytes);
			report.lock =
				Some(json!({ "path": path.to_string_lossy(), "exists": true, "sha256": sha256 }));
			format!("lock {} sha256 {sha256}", path.display())
		}
		(Some(path), None) => {
			report.lock =
				Some(json!({ "path": path.to_string_lossy(), "exists": false, "sha256": null }));
			format!("lock {} (not present yet)", path.display())
		}
		(None, _) => "no lock file".to_owned(),
	};
	let revision_text = match &revision {
		(Some(rev), Some(true)) => format!("revision {rev} (uncommitted changes)"),
		(Some(rev), _) => format!("revision {rev}"),
		(None, _) => "revision unknown".to_owned(),
	};
	console.end(
		"resolve",
		"Resolved",
		format!(
			"{} {} {}#{}, {lock_text}, {revision_text}",
			report.name(),
			resolved.kind.as_str(),
			resolved.source,
			resolved.attribute
		),
	);

	// Begin the snapshot record.
	let mutating = mutates(action);
	let mut journal_error = None;
	let journal = match open_journal(&options.journal) {
		// A preview reads the journal and records nothing.
		journal if options.preview.is_some() => journal.and_then(Result::ok),
		None => {
			report.snapshot_note = Some("--no-snapshot".to_owned());
			console.notice(false, "--no-snapshot: no snapshot record is written");
			None
		}
		Some(Ok(journal)) => Some(journal),
		Some(Err(e)) => {
			journal_error = Some(e.to_string());
			None
		}
	};
	let mut pending: Option<Pending> = None;
	if let Some(journal) = journal.as_ref().filter(|_| options.preview.is_none()) {
		let mut request = Request::new(action, resolved.kind, resolved.source.clone());
		request.attribute = Some(resolved.attribute.clone());
		request.lock = resolved.lock.clone();
		request.profile = options.profile.clone();
		request.current_system = options.current_system.clone();
		match journal.begin(request) {
			Ok(mut record) => {
				if let Some(lock) = &resolved.lock {
					// The update or the build may write the lock.
					record.refresh_lock_at_finish(lock.clone());
				}
				pending = Some(record);
			}
			Err(e) => journal_error = Some(e.to_string()),
		}
	}
	if let Some(message) = &journal_error {
		report.snapshot_note = Some("the journal could not be written".to_owned());
		if !mutating {
			console.notice(
				true,
				&format!(
					"cannot write the snapshot journal: {message}; continuing without a record"
				),
			);
		}
	}

	report.before = Some(observe(&options.profile, &options.current_system));
	let outcome = run_phases(
		options,
		&resolved,
		&mut report,
		journal.as_ref(),
		journal_error.as_deref(),
		pending.as_ref().map(Pending::id),
		console,
	);
	report.outcome = outcome;
	report.after = Some(observe(&options.profile, &options.current_system));

	if report.outcome.status != Status::Success
		&& let (Some(before), Some(after)) = (&report.before, &report.after)
	{
		let impact = impact(before, after);
		report.impact = Some(impact.clone());
		let message = report.outcome.message.take().unwrap_or_default();
		report.outcome.message = Some(format!("{message}; {impact}"));
	}

	if let Some(record) = pending {
		match record.finish(
			Observed {
				closure: report.closure.clone(),
			},
			report.outcome.clone(),
		) {
			Ok(record) => report.snapshot = Some(record.id),
			Err(e) if mutating && report.outcome.status == Status::Success => {
				report.snapshot_note = Some("the record could not be finished".to_owned());
				report.outcome = Outcome::failed(
					Phase::Verify,
					format!(
						"the system was activated, but its snapshot record could not be finished: {e}"
					),
				);
				report.hint = Some(
					"check the snapshot directory; the system state above is accurate".to_owned(),
				);
			}
			Err(e) => {
				report.snapshot_note = Some("the record could not be finished".to_owned());
				console.notice(true, &format!("cannot finish the snapshot record: {e}"));
			}
		}
	}
	report.rollback = rollback_hint(&report, journal.as_ref(), default_profile);
	report
}

/// The derivation of an evaluated configuration, whose output has to be the
/// system at `path`.
fn confirm(evaluated: Realised, path: &Path) -> Result<String, BuildError> {
	let mismatch = |message: String| {
		BuildError::new(Phase::Evaluate, message).with_code(codes::DERIVATION_MISMATCH)
	};
	let Some(derivation) = evaluated.derivation else {
		return Err(mismatch(
			"this builder cannot confirm the derivation of the configuration".to_owned(),
		));
	};
	match evaluated.closure {
		Some(output) if output == path => Ok(derivation),
		Some(output) => Err(mismatch(format!(
			"{} was not built from {derivation}, which builds {}",
			path.display(),
			output.display()
		))),
		None => Err(mismatch(format!(
			"the store does not know what {derivation} builds, so {} cannot be confirmed",
			path.display()
		))),
	}
}

/// Update, evaluate, build, prepare activation, activate and verify,
/// returning the outcome. The report collects what each phase found.
fn run_phases(
	options: &RebuildOptions,
	resolved: &Resolved,
	report: &mut Report,
	journal: Option<&SnapshotStore>,
	journal_error: Option<&str>,
	snapshot: Option<&str>,
	console: &mut Console<'_>,
) -> Outcome {
	let action = options.action;

	// Update.
	let mut captured = None;
	if let (Some(inputs), Some(dir)) = (&options.update, &resolved.flake_dir) {
		let result = flake::update(flake::UpdateOptions {
			flake: Some(dir.clone()),
			inputs: inputs.clone(),
			..Default::default()
		});
		match result {
			Ok(update) => {
				report.update = Some(flake::report_json(&update));
				let summary = if update.rewritten {
					format!(
						"{} {}: {} input{} changed, {} unchanged",
						if update.existed { "updated" } else { "created" },
						update.lock_path.display(),
						update.diff.changes.len(),
						if update.diff.changes.len() == 1 {
							""
						} else {
							"s"
						},
						update.diff.unchanged.len()
					)
				} else {
					format!("{}: no changes", update.lock_path.display())
				};
				let mut summary = summary;
				if update.rewritten {
					// The input changes, aligned under the summary.
					let mut text = Vec::new();
					let _ = flake::write_report(&update, &mut text);
					for line in String::from_utf8_lossy(&text).lines().skip(1) {
						summary.push('\n');
						summary.push_str(line);
					}
				}
				console.end("update", "Updated", summary);
			}
			Err(e) => {
				report.hint = Some("fix the input reference or rebuild without --update; nothing was built or activated".to_owned());
				return Outcome::failed(Phase::Update, e.to_string());
			}
		}
	}

	// Keep the files that are about to be built. A system that is given is
	// only known to be built from them when its derivation is checked.
	let known = options.store_path.is_none() || options.expect_derivation.is_some();
	if let (true, true, Some(journal), Some(id)) = (known, mutates(action), journal, snapshot) {
		match source::capture(options, journal, id) {
			Ok(capture) => captured = Some(capture),
			Err(reason) => console.notice(
				false,
				&format!("the configuration's files are not kept for a rollback: {reason}"),
			),
		}
	}

	// Evaluate and build.
	let keep = options.out_link.is_some();
	let temp = if action == Action::Build && (options.preview.is_none() || keep) {
		None
	} else {
		match tempfile::Builder::new().prefix("noxi-system-").tempdir() {
			Ok(dir) => Some(dir),
			Err(e) => {
				report.hint = Some("check TMPDIR; nothing was built or activated".to_owned());
				report.code = Some(codes::BUILD_RESULT);
				return Outcome::failed(
					Phase::Build,
					format!("cannot create a temporary directory for the build result: {e}"),
				);
			}
		}
	};
	let started = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |time| time.as_secs() as i64);
	let link = match &temp {
		Some(dir) => dir.path().join("result"),
		None => {
			let link = options
				.out_link
				.clone()
				.unwrap_or_else(|| PathBuf::from("result"));
			match std::env::current_dir() {
				Ok(cwd) => noxi_commands::instantiate::absolute_path(&cwd, &link),
				Err(_) => link,
			}
		}
	};
	let request = BuildRequest {
		kind: resolved.kind,
		source: resolved.source.clone(),
		attribute: resolved.attribute.clone(),
		link: link.clone(),
	};
	if options.store_path.is_none() || options.expect_derivation.is_some() {
		console.begin(
			"evaluate",
			"Evaluating",
			format!("{} of {}", resolved.attribute, resolved.source),
		);
	}
	let running = report
		.before
		.as_ref()
		.and_then(|state| state.running.clone());
	let read_lock = || {
		let bytes = fs::read(resolved.lock.as_ref()?).ok()?;
		serde_json::from_slice::<Value>(&bytes).ok()
	};
	let lock = options.preview.as_ref().and_then(|_| read_lock());
	let baseline = options
		.preview
		.as_ref()
		.map(|preview| preview::baseline(preview, journal, running.as_deref()));
	let realise = RealiseOptions {
		explain: Some(options.current_system.clone()),
		evaluate_only: false,
		plan_only: options
			.preview
			.as_ref()
			.is_some_and(|preview| preview.no_build),
		trace: options
			.preview
			.as_ref()
			.zip(baseline.as_ref())
			.map(|(preview, baseline)| Trace {
				locks: Preview::locks(baseline, lock.as_ref()),
				each_input: preview.trace_inputs,
				owns_stderr: options.display.owns_stderr,
			}),
		expect_derivation: options.expect_derivation.clone(),
		capture_stderr: options.display.captures_stderr(),
		overrides: engine::Overrides {
			no_write_lock_file: options.preview.is_some() && !keep,
			include: options.include.clone(),
			..Default::default()
		},
	};
	let realised = match &options.store_path {
		Some(path) => {
			// The source is evaluated, not built, to confirm that it is what
			// the given system was built from.
			let checked = match &options.expect_derivation {
				Some(_) => {
					let only = RealiseOptions {
						evaluate_only: true,
						explain: None,
						trace: None,
						..realise.clone()
					};
					options
						.builder
						.realise(&request, &only, console)
						.and_then(|evaluated| confirm(evaluated, path).map(Some))
				}
				None => Ok(None),
			};
			checked.and_then(|derivation| {
				options
					.builder
					.check_closure(path)
					.map(|()| Realised {
						derivation,
						..Realised::built(path.clone())
					})
					.map_err(|message| {
						BuildError::new(Phase::Build, message).with_code(codes::BUILD_RESULT)
					})
			})
		}
		None => options.builder.realise(&request, &realise, console),
	}
	.and_then(|realised| {
		if realised.closure.is_none() && !realise.plan_only {
			return Err(BuildError::new(Phase::Build, "the build has no result"));
		}
		Ok(realised)
	});
	report.plan = console.plan().cloned();
	let (closure, plan) = match realised {
		Ok(realised) => {
			report.derivation = realised.derivation;
			(realised.closure, realised.plan)
		}
		Err(e) => {
			report.failure.activities = console.failures().to_vec();
			report.code = e.code;
			report.failure.detail = e.detail;
			report.failure.log = e.log;
			report.failure.required_by = e.required_by;
			report.hint = Some(
				if e.code == Some(codes::DERIVATION_MISMATCH) {
					"the configuration was edited since, or it reads something that is different here, such as <nixpkgs> for another user or the source's own directory; `noxi system build` builds what it is now. Nothing was activated"
				} else {
					"fix the error reported above and run the command again; nothing was activated"
				}
				.to_owned(),
			);
			let mut message = e.message;
			if e.phase == Phase::Build
				&& let Some(culprit) = report.culprit()
			{
				message = failed_activity_message(culprit);
				let code = culprit.code();
				report.code.get_or_insert(code);
			}
			return Outcome::failed(e.phase, message);
		}
	};
	report.closure = closure.clone();
	if let Some(capture) = captured
		&& let Err(reason) = capture.confirm(resolved.lock.as_deref())
	{
		console.notice(
			true,
			&format!("cannot tell whether the configuration was edited meanwhile: {reason}"),
		);
	}
	if let Some(closure) = &closure {
		console.end("build", "Built", closure.display().to_string());
		// Only a system can be compared with the running one.
		let running = running.as_ref().filter(|_| options.attribute.is_none());
		report.changes = running.and_then(|running| {
			let active = ActiveUnits::read(&options.current_system);
			options.builder.changes(running, closure, &active, started)
		});
	}
	// A preview says it too, and `boot` and `switch` refuse because of it.
	let installs = matches!(action, Action::Switch | Action::Boot) || options.preview.is_some();
	if let Some(closure) = closure
		.as_ref()
		.filter(|_| installs && options.attribute.is_none())
	{
		report.boot_space = Some(boot_space::of_rebuild(options, journal, closure));
	}
	if let Some(baseline) = baseline {
		let changes = report.changes.clone().unwrap_or_else(|| {
			Err(if options.attribute.is_some() {
				"what was built is not a system".to_owned()
			} else if closure.is_none() {
				"the system was not built".to_owned()
			} else {
				"there is no running system to compare with".to_owned()
			})
		});
		report.preview = Some(Preview {
			baseline,
			// The evaluation may have completed it.
			lock: if keep { read_lock() } else { lock },
			plan,
			changes,
		});
		return Outcome::success(None);
	}
	let Some(closure) = closure else {
		return Outcome::failed(Phase::Build, "the build has no result");
	};
	match &report.changes {
		Some(Ok(changes)) => console.end("compare", "Compared", changes.summary()),
		Some(Err(reason)) => console.notice(
			true,
			&format!("cannot compare the new system with the running one: {reason}"),
		),
		None => {}
	}

	if action == Action::Build {
		// An injected builder may not have created the out-link.
		if read_link(&link).as_deref() != Some(closure.as_path()) {
			if fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
				let _ = fs::remove_file(&link);
			}
			if let Err(e) = std::os::unix::fs::symlink(&closure, &link) {
				report.hint = Some("remove the existing file or pass --out-link".to_owned());
				report.code = Some(codes::BUILD_RESULT);
				return Outcome::failed(
					Phase::Build,
					format!("cannot create out-link \"{}\": {e}", link.display()),
				);
			}
		}
		report.out_link = Some(link);
		console.end(
			"prepare-activation",
			"Skipped",
			"activation; build stops after realization, so no activation occurred",
		);
		report
			.notes
			.push("build stops after realization; no activation occurred".to_owned());
		console.end("verify", "Verified", "profile and running system untouched");
		return Outcome::success(Some(format!("built {}", closure.display())));
	}

	// Prepare activation.
	if let Some(message) = journal_error.filter(|_| mutates(action)) {
		report.hint = Some(
			"set NOXI_SNAPSHOT_DIR to a writable directory, run as root, or pass --no-snapshot"
				.to_owned(),
		);
		return Outcome::not_applied(
			Some(Phase::PrepareActivation),
			format!("cannot write the snapshot journal: {message}; nothing was activated"),
		);
	}
	let program = options
		.activation_program
		.clone()
		.unwrap_or_else(|| closure.join("bin/switch-to-configuration"));
	if !program.is_file() {
		report.hint = Some(
			"the closure is not a NixOS system toplevel; check the selected attribute".to_owned(),
		);
		return Outcome::not_applied(
			Some(Phase::PrepareActivation),
			format!(
				"activation program \"{}\" does not exist; nothing was activated",
				program.display()
			),
		);
	}
	// Before the backup, which stops services: they are those of whatever
	// goes on.
	let _alone = match mutates(action).then(|| recovery::alone(journal)) {
		Some(Ok(alone)) => Some(alone),
		Some(Err(message)) => return occupied(report, &message, "nothing was activated"),
		None => None,
	};
	if let Some(outcome) = check_boot_space(options, report, console) {
		return outcome;
	}
	let tree = options.builder.tree();
	let mut watch = mutates(action).then(|| {
		let planned = Planned {
			profile: &options.profile,
			current_system: &options.current_system,
			action,
			to: &closure,
			program: &program,
			install_bootloader: options.install_bootloader,
			tree: &tree,
		};
		let (watch, notice) = Watch::prepare(journal, &planned);
		if let Some(notice) = notice {
			console.notice(true, &notice);
		}
		watch
	});
	// What ran until now cannot be told after the activation.
	let known =
		mutates(action).then(|| data::look(&options.current_system, &options.profile, &tree));
	if let Some(known) = &known
		&& let Some(outcome) = back_up_data(options, report, &closure, known, console)
	{
		return outcome;
	}
	if let Some(watch) = &mut watch {
		if report.backup.is_some() {
			watch.restarted();
		}
		if let Err(message) = watch.begin() {
			return Outcome::not_applied(
				Some(Phase::PrepareActivation),
				format!("cannot record the activation: {message}; nothing was activated"),
			);
		}
	}
	let before = report.before.clone().unwrap_or_default();
	let current = before
		.generation
		.map_or_else(|| "no generation".to_owned(), |n| format!("generation {n}"));
	let running = before
		.running
		.as_ref()
		.map_or_else(|| "unknown".to_owned(), |path| path.display().to_string());
	let registers = matches!(action, Action::Switch | Action::Boot);
	if registers {
		let (number, exists) = proposed_generation(&options.profile, &closure);
		console.begin(
			"prepare-activation",
			"Preparing",
			format!(
				"{action}: profile {} at {current} -> generation {number}{}, running {running}",
				options.profile.display(),
				if exists { " (existing)" } else { "" }
			),
		);
		if let Err(message) = set_profile(options, &closure) {
			if let Some(watch) = watch {
				watch.cancel();
			}
			report.hint = Some("check permissions on the profile directory".to_owned());
			return Outcome::failed(Phase::PrepareActivation, message);
		}
	} else {
		console.begin(
			"prepare-activation",
			"Preparing",
			format!(
				"{action}: profile {} stays at {current}, running {running}",
				options.profile.display()
			),
		);
	}

	// Activate.
	console.begin(
		"activate",
		"Activating",
		format!("running {} {action}", program.display()),
	);
	let activation = activation::run(&program, action, options.install_bootloader, console);
	if let Some(watch) = watch {
		let code = (!activation.succeeded()).then(|| activation.code());
		match watch.finish(code, &activation.observed.failed_units) {
			Ok(services) => check_services(services, report, &options.current_system, console),
			Err(e) => console.notice(true, &format!("the activation could not be recorded: {e}")),
		}
		if read_link(&options.current_system).as_deref() == Some(closure.as_path())
			&& let Some(known) = &known
			&& let Err(e) = known.runs(&Default::default(), &Default::default())
		{
			console.notice(true, &unwritten(&e));
		}
	}
	if !activation.succeeded() {
		let rollback = if registers {
			"; `noxi system recover --retry` tries again, and `noxi system rollback` returns the profile to the previous generation"
		} else {
			""
		};
		return activation_failure(report, console, &program, action, &activation, rollback);
	}

	// Verify.
	let after = observe(&options.profile, &options.current_system);
	let changed = |a: bool| if a { "changed" } else { "unchanged" };
	console.end(
		"verify",
		"Verified",
		format!(
			"running system {}, boot default {}",
			changed(before.running != after.running),
			changed(before.boot != after.boot)
		),
	);
	if registers && after.boot.as_deref() != Some(closure.as_path()) {
		report.hint = Some(format!("inspect {}", options.profile.display()));
		return Outcome::failed(
			Phase::Verify,
			format!(
				"the profile does not point at {} after activation",
				closure.display()
			),
		);
	}
	if matches!(action, Action::Switch | Action::Test)
		&& after.running.as_deref() != Some(closure.as_path())
	{
		report.hint = Some(format!(
			"inspect {} and the activation output above",
			options.current_system.display()
		));
		return Outcome::failed(
			Phase::Verify,
			format!(
				"the activation program succeeded, but {} does not point at {}",
				options.current_system.display(),
				closure.display()
			),
		);
	}
	match action {
		Action::Boot => report
			.notes
			.push("boot: the running system is unchanged until the next boot".to_owned()),
		Action::Test => report
			.notes
			.push("test: the boot default is unchanged".to_owned()),
		Action::DryActivate => report.notes.push(
			"dry-activate: the intended changes are listed above; none were applied".to_owned(),
		),
		_ => {}
	}
	Outcome::success(None)
}

/// Another activation goes on.
fn occupied(report: &mut Report, message: &str, unchanged: &str) -> Outcome {
	report.hint = Some("wait until it is done; `noxi system recover` shows how it is".to_owned());
	report.code = Some(codes::ACTIVATION_INCOMPLETE);
	Outcome::not_applied(
		Some(Phase::PrepareActivation),
		format!("{message}; {unchanged}"),
	)
}

/// Report what installing the system does to the boot partition, and refuse
/// it when that cannot succeed. Nothing has been changed yet.
fn check_boot_space(
	options: &RebuildOptions,
	report: &mut Report,
	console: &mut Console<'_>,
) -> Option<Outcome> {
	let assessment = report.boot_space.as_ref()?;
	if let Some((reason, named)) = &assessment.reason {
		if *named {
			console.notice(
				true,
				&format!("cannot tell whether the boot partition has room: {reason}"),
			);
		}
		return None;
	}
	for warning in &assessment.warnings {
		console.notice(true, warning);
	}
	if !assessment.refuses() {
		return None;
	}
	let (message, help) = assessment.refusal();
	if options.ignore_boot_space {
		console.notice(true, &format!("{message}; --ignore-boot-space goes on"));
		return None;
	}
	report.hint = Some(help);
	report.code = Some(codes::BOOT_SPACE);
	Some(Outcome::not_applied(
		Some(Phase::PrepareActivation),
		format!("{message}; nothing was activated"),
	))
}

/// Make the backups of data that the systems declare. Nothing else has been
/// changed yet, and nothing is when it fails.
fn back_up_data(
	options: &RebuildOptions,
	report: &mut Report,
	closure: &Path,
	known: &Known,
	console: &mut Console<'_>,
) -> Option<Outcome> {
	let action = options.action;
	if options.no_data_backup {
		return None;
	}
	let running = report
		.before
		.as_ref()
		.and_then(|state| state.running.clone());
	let made = BeforeSwitch::plan(running.as_deref(), closure, &options.builder.tree(), known).and_then(
		|plan| {
			if plan.is_empty() {
				return Ok(None);
			}
			if action == Action::Boot {
				console.notice(
					true,
					&format!(
						"the data of {} is not backed up, because the services go on writing until the reboot; `noxi system data backup` makes a backup just before it",
						plan.names()
					),
				);
				return Ok(None);
			}
			console.begin("prepare-activation", "Backing up", format!("the data of {}", plan.names()));
			plan.back_up(&options.current_system).map(Some)
		},
	);
	match made {
		Ok(backup) => {
			if let Some(backup) = &backup {
				console.notice(false, &format!("data backup {}", backup.line()));
			}
			report.backup = backup;
			None
		}
		Err(message) => {
			report.code = Some(codes::DATA_BACKUP);
			report.hint = Some("--no-data-backup goes on without the backup".to_owned());
			Some(Outcome::not_applied(
				Some(Phase::PrepareActivation),
				format!("the data could not be backed up: {message}; nothing was activated"),
			))
		}
	}
}

/// Say how the units are after an activation.
fn check_services(
	services: Services,
	report: &mut Report,
	current_system: &Path,
	console: &mut Console<'_>,
) {
	if recovery::tell(&services, current_system, console) {
		report.notes.push(
			"`noxi system recover --retry` puts the units above right, and `noxi system recover --previous` returns to the system before"
				.to_owned(),
		);
	}
	report.services = Some(services);
}

/// Record what a failed activation did in the report.
fn activation_failure(
	report: &mut Report,
	console: &Console<'_>,
	program: &Path,
	action: Action,
	activation: &activation::Activation,
	rollback: &str,
) -> Outcome {
	let status = match &activation.status {
		Ok(status) => status,
		Err(e) => {
			report.hint = Some("check that the activation program is executable".to_owned());
			return Outcome::failed(
				Phase::Activate,
				format!("cannot run \"{}\": {e}", program.display()),
			);
		}
	};
	let code = activation.code();
	report.code = Some(code);
	report.failure.step = activation.observed.step;
	report.failure.units = activation.observed.failed_units.clone();
	report.failure.activities = console.failures().to_vec();
	report.hint = Some(match code {
		codes::REBOOT_REQUIRED => "reboot to run the new system".to_owned(),
		codes::SERVICE_ACTIVATION => {
			let unit = report.failure.units.first().map_or("UNIT", String::as_str);
			format!("inspect the units with `journalctl -u {unit} -b`{rollback}")
		}
		_ => format!("inspect the activation output above{rollback}"),
	});
	let extent = match code {
		codes::BOOTLOADER => "the boot loader was not installed, and no unit was changed",
		codes::REBOOT_REQUIRED => {
			"the new system's init is incompatible with the running one, and no unit was changed"
		}
		_ => "activation may have applied part of its changes",
	};
	Outcome::failed(
		Phase::Activate,
		format!("\"{} {action}\" {status}; {extent}", program.display()),
	)
}

/// `nix-env -p PROFILE --set CLOSURE` under the profile lock.
pub(crate) fn set_profile(options: &RebuildOptions, closure: &Path) -> Result<(), String> {
	let profile = &options.profile;
	if let Some(parent) = profile.parent()
		&& !parent.exists()
	{
		fs::create_dir_all(parent)
			.map_err(|e| format!("cannot create \"{}\": {e}", parent.display()))?;
	}
	let _lock = profiles::lock_profile(profile).map_err(|e| e.to_string())?;
	let generation = options.builder.register_generation(profile, closure)?;
	profiles::switch_link(profile, &generation).map_err(|e| {
		format!(
			"generation \"{}\" was created, but the profile could not be switched to it: {e}",
			generation.display()
		)
	})
}

// Rollback.

/// Run `noxi system rollback`.
pub fn rollback(request: RollbackRequest, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let _span = noxi_telemetry::diag::span("noxi.system.operation");
	let console = &mut request.display.console(err);
	let report = perform_rollback(&request, false, console);
	conclude(&report, out, console, request.json)
}

/// Roll back and report it, without printing the report. `alone` when the
/// caller made sure already that no other activation goes on.
pub(crate) fn perform_rollback(
	request: &RollbackRequest,
	alone: bool,
	console: &mut Console<'_>,
) -> Report {
	let action = Action::Rollback;
	let profile = request.profile.clone();
	let default_profile = profile == Path::new(DEFAULT_PROFILE);
	let mut report = Report::new(action, &profile, &request.current_system);
	if let Some(message) = refusal(
		action,
		request.euid,
		request.profile_diverted,
		request.activation_program.is_some(),
	) {
		report.outcome = Outcome::not_applied(Some(Phase::PrepareActivation), message);
		report.hint = Some("run 'noxi system rollback' as root".to_owned());
		report.code = Some(codes::ACTIVATION_REFUSED);
		report.snapshot_note = Some("refused before recording".to_owned());
		return report;
	}

	// Resolve: the target generation.
	let fail_resolve = |report: &mut Report, message: String, hint: &str| {
		report.outcome = Outcome::failed(Phase::Resolve, message);
		report.hint = Some(hint.to_owned());
		report.snapshot_note = Some("failed before recording".to_owned());
	};
	let (generations, current) = match profiles::find_generations(&profile) {
		Ok(found) => found,
		Err(e) => {
			fail_resolve(
				&mut report,
				format!("cannot read profile \"{}\": {e}", profile.display()),
				"check the --profile argument",
			);
			return report;
		}
	};
	let target = match request.to {
		Some(number) => generations.iter().find(|g| g.number == number),
		None => generations
			.iter()
			.rev()
			.find(|g| current.is_some_and(|current| g.number < current)),
	};
	let Some(target) = target else {
		let message = match (request.to, current) {
			(Some(number), _) => format!(
				"generation {number} of profile \"{}\" does not exist",
				profile.display()
			),
			(None, Some(current)) => format!(
				"profile \"{}\" has no generation older than the current one ({current})",
				profile.display()
			),
			(None, None) => format!(
				"profile \"{}\" has no current generation",
				profile.display()
			),
		};
		fail_resolve(
			&mut report,
			message,
			"list the generations with `nix-env -p PROFILE --list-generations`; nothing was changed",
		);
		return report;
	};
	if Some(target.number) == current {
		fail_resolve(
			&mut report,
			format!(
				"generation {} is already the current generation",
				target.number
			),
			"choose another generation with --to",
		);
		return report;
	}
	let number = target.number;
	let link = target.path.clone();
	let Some(closure) = read_link(&link) else {
		fail_resolve(
			&mut report,
			format!("cannot read generation link \"{}\"", link.display()),
			"choose another generation with --to",
		);
		return report;
	};
	report.closure = Some(closure.clone());

	// The snapshot that recorded this generation, if any.
	let journal = open_journal(&request.journal);
	let mut journal_error = None;
	let journal = match journal {
		None => {
			report.snapshot_note = Some("--no-snapshot".to_owned());
			console.notice(false, "--no-snapshot: no snapshot record is written");
			None
		}
		Some(Ok(journal)) => Some(journal),
		Some(Err(e)) => {
			journal_error = Some(e.to_string());
			None
		}
	};
	let recorded = journal
		.as_ref()
		.and_then(|journal| journal.source_of(&profile, number, &closure));
	report.source = recorded.as_ref().map(|record| {
		json!({
			"kind": record.source.kind.as_str(),
			"path": record.source.path,
			"attribute": record.source.attribute,
			"revision": record.source.revision,
			"dirty": record.source.dirty,
		})
	});
	console.end(
		"resolve",
		"Resolved",
		format!(
			"rollback profile {} from {} to generation {number} ({}){}",
			profile.display(),
			current.map_or_else(|| "no generation".to_owned(), |n| format!("generation {n}")),
			closure.display(),
			recorded.as_ref().map_or_else(
				|| ", recorded by no snapshot".to_owned(),
				|record| format!(", recorded by snapshot {}", record.id)
			)
		),
	);

	let mut pending = None;
	if let Some(journal) = &journal {
		match journal.begin_from(
			action,
			recorded.as_ref(),
			&closure,
			&profile,
			&request.current_system,
		) {
			Ok(record) => pending = Some(record),
			Err(e) => journal_error = Some(e.to_string()),
		}
	}
	if journal_error.is_some() {
		report.snapshot_note = Some("the journal could not be written".to_owned());
	}

	report.before = Some(observe(&profile, &request.current_system));
	let outcome = rollback_phases(
		request,
		&Target {
			number,
			closure: &closure,
			link: &link,
			recorded: recorded.as_ref(),
			alone,
		},
		journal.as_ref(),
		journal_error.as_deref(),
		&mut report,
		console,
	);
	report.outcome = outcome;
	report.after = Some(observe(&profile, &request.current_system));
	if report.outcome.status != Status::Success
		&& let (Some(before), Some(after)) = (&report.before, &report.after)
	{
		let impact = impact(before, after);
		report.impact = Some(impact.clone());
		let message = report.outcome.message.take().unwrap_or_default();
		report.outcome.message = Some(format!("{message}; {impact}"));
	}
	if let Some(record) = pending {
		match record.finish(
			Observed {
				closure: Some(closure.clone()),
			},
			report.outcome.clone(),
		) {
			Ok(record) => report.snapshot = Some(record.id),
			Err(e) => {
				report.snapshot_note = Some("the record could not be finished".to_owned());
				if report.outcome.status == Status::Success {
					report.outcome = Outcome::failed(
						Phase::Verify,
						format!(
							"the rollback was applied, but its snapshot record could not be finished: {e}"
						),
					);
					report.hint = Some(
						"check the snapshot directory; the system state above is accurate"
							.to_owned(),
					);
				}
			}
		}
	}
	report.rollback = rollback_hint(&report, journal.as_ref(), default_profile);
	report
}

/// The generation a rollback selects.
struct Target<'a> {
	number: u64,
	closure: &'a Path,
	link: &'a Path,
	recorded: Option<&'a snapshot::Snapshot>,
	/// The caller holds the lock on activations.
	alone: bool,
}

fn rollback_phases(
	request: &RollbackRequest,
	target: &Target<'_>,
	journal: Option<&SnapshotStore>,
	journal_error: Option<&str>,
	report: &mut Report,
	console: &mut Console<'_>,
) -> Outcome {
	let &Target {
		number,
		closure,
		link,
		recorded,
		alone,
	} = target;
	if let Some(message) = journal_error {
		report.hint = Some(
			"set NOXI_SNAPSHOT_DIR to a writable directory, run as root, or pass --no-snapshot"
				.to_owned(),
		);
		return Outcome::not_applied(
			Some(Phase::PrepareActivation),
			format!("cannot write the snapshot journal: {message}; nothing was changed"),
		);
	}
	let program = request
		.activation_program
		.clone()
		.unwrap_or_else(|| link.join("bin/switch-to-configuration"));
	if !program.is_file() {
		report.hint = Some(
			"the generation's closure may have been collected; choose another generation with --to"
				.to_owned(),
		);
		return Outcome::not_applied(
			Some(Phase::PrepareActivation),
			format!(
				"activation program \"{}\" does not exist; nothing was changed",
				program.display()
			),
		);
	}
	let _alone = match (!alone).then(|| recovery::alone(journal)) {
		Some(Ok(alone)) => Some(alone),
		Some(Err(message)) => return occupied(report, &message, "nothing was changed"),
		None => None,
	};
	let tree = CompatBuilder.tree();
	let planned = Planned {
		profile: &request.profile,
		current_system: &request.current_system,
		action: Action::Rollback,
		to: closure,
		program: &program,
		install_bootloader: false,
		tree: &tree,
	};
	let asked = Asked {
		generation: number,
		recorded,
		restore_source: request.restore_source,
		data: request.data,
		activate: true,
		profile_flag: &rollback::profile_flag(&request.profile),
	};
	let begun = rollback::prepare(journal, &planned, &asked).and_then(|ready| {
		for (warning, note) in ready.notes() {
			console.notice(warning, &note);
		}
		ready.begin(journal, &planned)
	});
	let going = match begun {
		Ok(going) => going,
		Err(stop) => {
			report.code = Some(stop.code);
			report.hint = stop.help;
			return Outcome::not_applied(
				Some(Phase::PrepareActivation),
				format!("{}; generation {number} was not activated", stop.message),
			);
		}
	};
	if let Some(notice) = &going.notice {
		console.notice(true, notice);
	}
	console.begin(
		"prepare-activation",
		"Preparing",
		format!(
			"switching profile {} to generation {number}",
			request.profile.display()
		),
	);
	let mut log = |_: &str| {};
	if let Err(e) = profiles::switch_generation(&request.profile, Some(number), false, &mut log) {
		for problem in going.abort() {
			console.notice(true, &problem);
		}
		report.hint = Some("check permissions on the profile directory".to_owned());
		return Outcome::failed(
			Phase::PrepareActivation,
			format!("cannot switch the profile to generation {number}: {e}"),
		);
	}
	console.begin(
		"activate",
		"Activating",
		format!("running {} switch", program.display()),
	);
	let activation = activation::run(&program, Action::Rollback, false, console);
	let after = going.finish(
		(!activation.succeeded()).then(|| activation.code()),
		&activation.observed.failed_units,
	);
	for (warning, note) in &after.notes {
		console.notice(*warning, note);
	}
	check_services(
		after.services.clone(),
		report,
		&request.current_system,
		console,
	);
	report.aftermath = Some(after);
	if !activation.succeeded() {
		return activation_failure(report, console, &program, Action::Switch, &activation, "");
	}
	let before = report.before.clone().unwrap_or_default();
	let after = observe(&request.profile, &request.current_system);
	console.end(
		"verify",
		"Verified",
		format!(
			"running system {}, boot default {}",
			if before.running != after.running {
				"changed"
			} else {
				"unchanged"
			},
			if before.boot != after.boot {
				"changed"
			} else {
				"unchanged"
			}
		),
	);
	if after.generation != Some(number) {
		report.hint = Some(format!("inspect {}", request.profile.display()));
		return Outcome::failed(
			Phase::Verify,
			format!("the profile is not at generation {number} after the rollback"),
		);
	}
	if after.running.as_deref() != Some(closure) {
		report.hint = Some(format!(
			"inspect {} and the activation output above",
			request.current_system.display()
		));
		return Outcome::failed(
			Phase::Verify,
			format!(
				"the activation program succeeded, but {} does not point at {}",
				request.current_system.display(),
				closure.display()
			),
		);
	}
	Outcome::success(Some(format!("selected and activated generation {number}")))
}

// Command line.

/// Run a parsed invocation.
pub fn execute(invocation: Invocation, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	match invocation {
		Invocation::Help => {
			let _ = writeln!(out, "{USAGE}");
			ExitCode::SUCCESS
		}
		Invocation::Rebuild(options) => rebuild(*options, out, err),
		Invocation::Rollback(request) => rollback(request, out, err),
	}
}

/// Run `noxi system ARGS` with the process environment, writing the final
/// report to `out` and phase lines and diagnostics to `err`.
pub fn run(args: Vec<String>, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
	let args = match tool(args, false, out, err) {
		Ok(code) => return code,
		Err(args) => args,
	};
	match parse(args, &|name| std::env::var(name).ok()) {
		Ok(invocation) => execute(invocation, out, err),
		Err(message) => {
			let _ = writeln!(err, "error: {message}\n{USAGE}");
			ExitCode::from(2)
		}
	}
}

/// Run the `noxi system` subcommands that replace the `nixos-*` tools, or
/// hand `args` back when the subcommand is a rebuild action.
fn tool(
	args: Vec<String>,
	terminal: bool,
	out: &mut dyn Write,
	err: &mut dyn Write,
) -> Result<ExitCode, Vec<String>> {
	let rest = || args[1..].to_vec();
	match args.first().map(String::as_str) {
		Some("version") => Ok(crate::version::main(rest(), out, err)),
		Some("enter") => Ok(crate::enter::main(rest(), out, err)),
		Some("option") => Ok(crate::option::main(rest(), out, err)),
		Some("init") => Ok(crate::init::main(rest(), out, err)),
		Some("boot-space") => Ok(boot_space::main(rest(), out, err)),
		Some("fallback") => Ok(boot_space::fallback_main(rest(), out, err)),
		Some("recover") => Ok(recovery::main(rest(), terminal, out, err)),
		Some("source") => Ok(source::main(rest(), out, err)),
		Some("data") => Ok(data::main(rest(), out, err)),
		Some("candidate") => Ok(crate::candidate::run_command(rest(), terminal, out, err)),
		Some(
			command @ ("deploy" | "deploy-activate" | "deploy-reset" | "deploy-wait"
			| "deploy-confirm"),
		) => Ok(crate::deploy::main(command, &rest())),
		_ => Err(args),
	}
}

/// A second descriptor for standard error, which stays the terminal while
/// the engine's own writes are captured.
pub(crate) fn own_stderr() -> Box<dyn Write> {
	use std::os::fd::AsFd;
	match io::stderr().as_fd().try_clone_to_owned() {
		Ok(fd) => Box::new(fs::File::from(fd)),
		Err(_) => Box::new(io::stderr()),
	}
}

pub fn main(args: Vec<String>) -> ExitCode {
	let args = match tool(args, true, &mut io::stdout(), &mut own_stderr()) {
		Ok(code) => return code,
		Err(args) => args,
	};
	match parse(args, &|name| std::env::var(name).ok()) {
		// Unlocked handles: the build thread writes to standard error
		// while this one waits for it.
		Ok(mut invocation) => {
			match &mut invocation {
				Invocation::Rebuild(options) => options.display = options.display.detect(),
				Invocation::Rollback(request) => request.display = request.display.detect(),
				Invocation::Help => {}
			}
			execute(invocation, &mut io::stdout(), &mut own_stderr())
		}
		Err(message) => crate::usage(&format!("error: {message}\n{USAGE}")),
	}
}
