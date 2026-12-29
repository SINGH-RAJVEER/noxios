//! Editing and building the configuration in a staged copy.
//!
//! `noxi system candidate` keeps the copy: it builds it, compares the result
//! with the running system, and replaces the original only when that did not
//! change meanwhile and evaluates to what was built. While a
//! [`Draft`] is in [`Config::draft`], every operation edits the copy, so a
//! configuration that does not build never reaches the user's files.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use noxios_settings_config::{Config, Draft, RunOptions, Target, files};
use noxios_settings_engine::build::{BuildEvent, engine_program, flake_dir, rebuild, system_host};
use noxios_settings_engine::nix_log::NixLog;
use noxios_settings_engine::noxi_log::{NoxiLog, errors};
use noxios_settings_engine::preflight::ConfigKind;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::rebuild::{self, Escalation, RebuildCommand};
use crate::{Activation, PersistedState, profile};

/// Shown once when edits start to go to a staged copy.
pub const STAGED_NOTE: &str =
	"Editing a copy of the configuration; it is saved once the copy builds.";

/// Begins the error of a rebuild that stopped because the copy and the
/// configuration both changed the files it names; [`settle`] resolves it.
const CONFLICT: &str = "both the edited copy and your configuration changed";

/// Begins the error of an activation that found another configuration than
/// the one that was built and saved. Repeating it helps only when something
/// edited the configuration meanwhile.
pub const NOT_AS_BUILT: &str =
	"nothing was activated, because the saved configuration is not what was built";

/// Where edits go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staging {
	/// To this copy.
	Draft(Draft, Filed),
	/// The configuration cannot be edited in a copy, for this reason.
	Direct(String),
}

/// What the user has to know about their files besides what was edited in them,
/// a line each.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filed {
	/// Where versions of files are that were put aside.
	pub kept: Vec<String>,
	/// Everything else, such as that a file has another owner now.
	pub notes: Vec<String>,
}

impl Filed {
	fn of(outcome: &Value) -> Self {
		Self {
			kept: kept(outcome),
			notes: strings(&outcome["notes"]),
		}
	}

	/// All of them.
	#[must_use]
	pub fn lines(self) -> Vec<String> {
		self.kept.into_iter().chain(self.notes).collect()
	}
}

fn candidate_args(args: &[&str]) -> Vec<String> {
	["system", "candidate"]
		.iter()
		.chain(args)
		.map(ToString::to_string)
		.collect()
}

/// A `noxi` that cannot keep a staged copy: missing, or older than
/// `noxi system candidate`.
#[derive(Debug)]
struct Unsupported(String);

impl std::fmt::Display for Unsupported {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(&self.0)
	}
}

impl std::error::Error for Unsupported {}

/// Runs a `noxi system candidate` command that takes no time.
fn candidate(args: &[&str]) -> Result<Value> {
	let report = candidate_report(args)?;
	if report["outcome"]["status"] == "success" {
		return Ok(report);
	}
	bail!("{}", failure(&report["outcome"]))
}

/// The report of a `noxi system candidate` command, also if it failed.
fn candidate_report(args: &[&str]) -> Result<Value> {
	let program = engine_program("noxi");
	let mut args = candidate_args(args);
	// Ahead of the names of files, which can begin with a dash.
	args.insert(3, "--json".into());
	let output = match Command::new(&program).args(&args).output() {
		Ok(output) => output,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
			return Err(Unsupported(format!("{program} is not installed")).into());
		}
		Err(error) => return Err(error).with_context(|| format!("running {program}")),
	};
	// A usage error: this noxi does not know the command.
	if output.status.code() == Some(2) && !output.stdout.starts_with(b"{") {
		return Err(Unsupported(format!(
			"{program} cannot stage a copy of the configuration"
		))
		.into());
	}
	serde_json::from_slice(&output.stdout).with_context(|| {
		format!(
			"`noxi {}`: {}",
			args.join(" "),
			String::from_utf8_lossy(&output.stderr).trim()
		)
	})
}

fn strings(value: &Value) -> Vec<String> {
	value
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(Value::as_str)
		.map(str::to_string)
		.collect()
}

/// A failed outcome in words, with the files it names, where versions of them
/// were put aside, and what else happened to them.
fn failure(outcome: &Value) -> String {
	let mut text = outcome["message"]
		.as_str()
		.unwrap_or("the operation did not complete")
		.to_string();
	let files = strings(&outcome["files"]);
	if !files.is_empty() {
		text.push_str(&format!(": {}", files.join(", ")));
	}
	for line in Filed::of(outcome).lines() {
		text.push_str(&format!("; {line}"));
	}
	text
}

/// Which versions of files an outcome put aside, and where they are.
fn kept(outcome: &Value) -> Vec<String> {
	outcome["kept"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|kept| {
			Some(format!(
				"{} is kept in {}",
				kept["path"].as_str()?,
				kept["file"].as_str()?
			))
		})
		.collect()
}

/// Whether the configuration is a flake. Otherwise it is one that
/// `<nixpkgs/nixos>` reads through `<nixos-config>`.
#[must_use]
pub fn is_flake(config: &Config) -> bool {
	config.flake_file().exists()
}

/// Copies the configuration that `config` selects.
pub fn stage(config: &Config) -> Result<Staging> {
	ensure!(
		config.draft.is_none(),
		"the configuration is already staged"
	);
	let live = std::path::absolute(config.live_root())?;
	let report = if is_flake(config) {
		let host = config.nixos_host.clone().unwrap_or_else(system_host);
		candidate(&["new", "--flake", &format!("path:{}#{host}", live.display())])
	} else {
		let main = config.main_file_for(Target::NixosSystem);
		candidate(&[
			"new",
			"--file",
			rebuild::CHANNEL_FILE,
			"--nixos-config",
			&main.display().to_string(),
		])
	};
	let report = match report {
		Ok(report) => report,
		Err(error) => match error.downcast::<Unsupported>() {
			Ok(Unsupported(reason)) => {
				return Ok(Staging::Direct(format!(
					"{reason}, so the configuration is edited in place."
				)));
			}
			Err(error) => return Err(error),
		},
	};
	let field = |name: &str| report["candidate"][name].as_str().map(PathBuf::from);
	let id = report["candidate"]["id"]
		.as_str()
		.context("noxi named no candidate")?
		.to_string();
	// The directory the main file or the flake really is in.
	let staged = field("entry")
		.or_else(|| field("nixos_config").and_then(|file| file.parent().map(Path::to_path_buf)));
	let staged = staged.context("noxi named no staged copy")?;
	let source = field("source").context("noxi named no staged copy")?;
	// The same directory in what was copied, which is no link.
	let root = field("root");
	let real = root
		.as_ref()
		.zip(staged.strip_prefix(&source).ok())
		.map(|(root, inside)| root.join(inside).components().collect::<PathBuf>());
	let draft = Draft {
		id,
		real: real.filter(|real| *real != live),
		live,
		staged,
	};
	let mut filed = Filed::of(&report["outcome"]);
	match uncovered(config, &draft, &source) {
		None => {
			filed.notes.extend(linked(&draft));
			let candidate = &report["candidate"];
			let own = draft.real.as_ref().unwrap_or(&draft.live);
			if root.is_some_and(|root| root != *own)
				&& let Some(copied) = candidate["copied"].as_str()
			{
				filed.notes.push(format!("The copy has {copied}."));
			}
			Ok(Staging::Draft(draft, filed))
		}
		Some(mut reason) => {
			let mut lines = filed.lines();
			lines.extend(discard(&draft)?.lines());
			for line in lines {
				reason.push_str(&format!(" {line}."));
			}
			Ok(Staging::Direct(reason))
		}
	}
}

/// Says that the configuration is in another place than its name says.
fn linked(draft: &Draft) -> Option<String> {
	let real = draft.real.as_ref()?;
	if draft.live.is_symlink() {
		return Some(format!(
			"{} is a link to {}, and its files are changed there.",
			draft.live.display(),
			real.display()
		));
	}
	let flake = draft.live.join("flake.nix");
	flake.is_symlink().then(|| {
		format!(
			"{} is a link into {}, and the files there are changed.",
			flake.display(),
			real.display()
		)
	})
}

/// Why edits to the copy would not stay in it, or would miss a file.
fn uncovered(config: &Config, draft: &Draft, source: &Path) -> Option<String> {
	let copy = source.canonicalize().ok()?;
	let staged = Config {
		draft: Some(draft.clone()),
		..config.clone()
	};
	let mut files = vec![(config.flake_file(), staged.flake_file())];
	for scope in [Target::HomeManager, Target::NixosSystem] {
		files.push((config.main_file_for(scope), staged.main_file_for(scope)));
	}
	files.into_iter().find_map(|(live, staged)| {
		let inside = staged
			.canonicalize()
			.map_or(true, |staged| staged.starts_with(&copy));
		(!inside || std::fs::read(&live).ok() != std::fs::read(&staged).ok()).then(|| {
			format!(
				"{} is outside the configuration directory, so it is edited in place.",
				live.display()
			)
		})
	})
}

/// Gives up the copy and what was edited in it. Returns what happened to files
/// before that and was not said yet.
pub fn discard(draft: &Draft) -> Result<Filed> {
	forget_journal(draft);
	candidate(&["discard", &draft.id]).map(|report| Filed::of(&report["outcome"]))
}

/// Which version of a file stays when both the copy and the configuration
/// changed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
	/// The configuration's.
	Original,
	/// The edited copy's.
	Staged,
}

impl Side {
	pub const BOTH: [Self; 2] = [Self::Original, Self::Staged];

	/// What choosing it does to the files of a conflict.
	#[must_use]
	pub const fn effect(self) -> &'static str {
		match self {
			Self::Original => {
				"Your files stay as they are. The copy's version of them is put aside; its other edits stay."
			}
			Self::Staged => {
				"The copy's version replaces your files once it builds. Your version is put aside."
			}
		}
	}
}

/// What [`settle`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
	/// Files that still need a choice: they were not among those named, or
	/// were edited again since they were reported.
	pub open: Vec<String>,
	/// Where the versions that were given up are, and what else happened.
	pub filed: Filed,
}

/// Settles `files`, which both the copy and the configuration changed since
/// it was made, with the version of `side`; all that were reported if
/// `files` is empty. The other edits in the copy stay.
pub fn settle(draft: &Draft, side: Side, files: &[String]) -> Result<Settled> {
	let side = match side {
		Side::Original => "--keep-original",
		Side::Staged => "--keep-staged",
	};
	let mut args = vec!["refresh", &draft.id, side, "--"];
	args.extend(files.iter().map(String::as_str));
	let report = candidate_report(&args)?;
	let outcome = &report["outcome"];
	let open = conflict(outcome);
	if outcome["status"] != "success" && open.is_empty() {
		bail!("{}", failure(outcome));
	}
	Ok(Settled {
		open,
		filed: Filed::of(outcome),
	})
}

/// The files that a refresh could not carry over.
fn conflict(outcome: &Value) -> Vec<String> {
	if outcome["code"] == "R0003" {
		strings(&outcome["files"])
	} else {
		Vec::new()
	}
}

/// One sentence about the files of the configuration after a rebuild that
/// stopped before it said that it saved the copy. The files are compared, since
/// a save can have been interrupted.
#[must_use]
pub fn state(draft: &Draft) -> String {
	match saved(draft) {
		Ok((_, 0)) => "Your configuration has everything that the edited copy has.".into(),
		Ok((files, _)) if files.is_empty() => "Your configuration was not changed.".into(),
		Ok((files, _)) => format!(
			"These files of your configuration already have the text of the edited copy: {}. The next rebuild saves the rest.",
			files.join(", ")
		),
		Err(error) => {
			format!("Whether your configuration was changed is not known: {error:#}.")
		}
	}
}

/// The changed files of the copy that the configuration has as well, and how
/// many changed files there are.
fn saved(draft: &Draft) -> Result<(Vec<String>, usize)> {
	let report = candidate(&["show", &draft.id])?;
	let candidate = &report["candidate"];
	let field = |name: &str| {
		candidate[name]
			.as_str()
			.map(PathBuf::from)
			.with_context(|| format!("noxi did not name the {name} of the copy"))
	};
	let (root, source) = (field("root")?, field("source")?);
	let changes = candidate["changes"]
		.as_array()
		.context("noxi did not name the changes of the copy")?;
	let mut files = Vec::new();
	for change in changes {
		let path = change["path"]
			.as_str()
			.context("noxi named a change without a path")?;
		if files::read(&root.join(path))? == files::read(&source.join(path))? {
			files.push(root.join(path).display().to_string());
		}
	}
	Ok((files, changes.len()))
}

/// Whether the copy still exists.
#[must_use]
pub fn exists(draft: &Draft) -> bool {
	draft.staged.is_dir()
}

/// The configuration with a staged copy: the one a failed rebuild left, or
/// a new one. A VM build saves nothing, so it needs none. Also returns what
/// to tell the user, beginning with [`STAGED_NOTE`] for a new one.
pub fn ensure(mut config: Config) -> Result<(Config, Vec<String>)> {
	if config.draft.is_some() || rebuild::builds_vm() {
		return Ok((config, Vec::new()));
	}
	if let Some(draft) = PersistedState::load()
		.filter(|saved| saved.context.as_ref() == Some(&config.identity()))
		.and_then(|saved| saved.draft)
		.filter(exists)
	{
		config.draft = Some(draft);
		return Ok((
			config,
			vec!["Continuing with the edited copy that did not build last time.".into()],
		));
	}
	Ok(match stage(&config)? {
		Staging::Draft(draft, filed) => {
			config.draft = Some(draft);
			let notes = std::iter::once(STAGED_NOTE.into()).chain(filed.lines());
			(config, notes.collect())
		}
		Staging::Direct(reason) => (config, vec![reason]),
	})
}

fn forget_journal(draft: &Draft) {
	let _ = crate::vcs::take_journal(&draft.staged);
}

/// Moves the operations recorded against the copy to the configuration it
/// replaced, for the next commit message.
pub fn adopt_journal(config: &Config, draft: &Draft) -> Result<()> {
	let entries = crate::vcs::take_journal(&draft.staged)?;
	crate::vcs::append_journal(config, entries, |path| {
		// The journal has resolved paths.
		draft
			.staged
			.canonicalize()
			.ok()
			.and_then(|staged| path.strip_prefix(staged).map(Path::to_path_buf).ok())
			.map_or_else(
				|| draft.live_path(path),
				|relative| draft.live.join(relative),
			)
	})
}

/// How one command of a run ended.
enum Ended {
	Done(Value),
	/// The report of a command that failed, or why there is none.
	Failed(Value, String),
	Cancelled,
}

/// Runs commands and reports what they do.
struct Runner<'a> {
	tx: &'a mpsc::Sender<BuildEvent>,
	cancel: &'a mut oneshot::Receiver<()>,
	log: NoxiLog,
	/// How the running command said that the configuration is not the one
	/// that was built. An activation prints its report as text.
	mismatch: Option<String>,
}

impl Runner<'_> {
	async fn line(&self, text: impl Into<String>) {
		let _ = self.tx.send(BuildEvent::Line(text.into())).await;
	}

	/// Runs `command`, forwarding its events. `stoppable` is false for what
	/// must not be interrupted once it began.
	async fn run(&mut self, command: RebuildCommand, stoppable: bool) -> Ended {
		if self.cancelled() {
			return Ended::Cancelled;
		}
		self.line(format!("$ {}", command.display())).await;
		let (step_tx, mut step_rx) = mpsc::channel(64);
		let (stop_tx, stop_rx) = oneshot::channel();
		let mut stop_tx = Some(stop_tx);
		let task = tokio::spawn(async move {
			let args = command.arg_refs();
			if let Err(error) = rebuild(
				&command.program,
				&args,
				&command.envs,
				step_tx.clone(),
				stop_rx,
			)
			.await
			{
				let _ = step_tx
					.send(BuildEvent::Finished(Err(format!("{error:#}"))))
					.await;
			}
		});
		self.mismatch = None;
		let mut report = Value::Null;
		let ended = loop {
			tokio::select! {
				_ = &mut *self.cancel, if stoppable && stop_tx.is_some() => {
					if let Some(stop) = stop_tx.take() {
						let _ = stop.send(());
					}
				}
				event = step_rx.recv() => match event {
					Some(BuildEvent::Line(line)) => {
						if let Some(message) = read_mismatch(&line) {
							self.mismatch = Some(message);
						}
						if let Some(events) = self.log.read(&line) {
							for event in events {
								let _ = self.tx.send(event).await;
							}
						} else if let Some(value) = read_report(&line) {
							report = value;
						} else {
							self.line(line).await;
						}
					}
					Some(BuildEvent::Finished(Ok(()))) if stop_tx.is_some() => {
						break Ended::Done(report);
					}
					Some(BuildEvent::Finished(Ok(())) | BuildEvent::Cancelled) => {
						break Ended::Cancelled;
					}
					Some(BuildEvent::Finished(Err(error))) => break Ended::Failed(report, error),
					Some(event) => {
						let _ = self.tx.send(event).await;
					}
					None => {
						break Ended::Failed(report, "the command ended without a verdict".into());
					}
				}
			}
		};
		let _ = task.await;
		ended
	}

	fn cancelled(&mut self) -> bool {
		self.cancel.try_recv() != Err(oneshot::error::TryRecvError::Empty)
	}

	async fn candidate(&mut self, args: &[&str], stoppable: bool) -> Ended {
		self.candidate_with(args, Vec::new(), stoppable).await
	}

	async fn candidate_with(
		&mut self,
		args: &[&str],
		envs: Vec<(String, String)>,
		stoppable: bool,
	) -> Ended {
		let mut args = candidate_args(args);
		args.push("--json".into());
		let command = RebuildCommand {
			program: engine_program("noxi"),
			args,
			envs,
			via_nixos_fallback: false,
		};
		let ended = self.run(command, stoppable).await;
		// The error of one that failed names them.
		if let Ended::Done(report) = &ended {
			self.filed(&report["outcome"]).await;
		}
		ended
	}

	/// Says what `outcome` did to files besides their text.
	async fn filed(&self, outcome: &Value) {
		let Filed { kept, notes } = Filed::of(outcome);
		if !kept.is_empty() {
			let _ = self.tx.send(BuildEvent::Kept(kept)).await;
		}
		if !notes.is_empty() {
			let _ = self.tx.send(BuildEvent::Files(notes)).await;
		}
	}
}

/// The JSON report of a noxi command, which is the only thing it prints to
/// standard output.
fn read_report(line: &str) -> Option<Value> {
	line.starts_with('{').then_some(())?;
	let value: Value = serde_json::from_str(line).ok()?;
	(value.get("outcome").is_some()).then_some(value)
}

/// The message of an event that says that the configuration evaluates to
/// something else than what was built.
fn read_mismatch(line: &str) -> Option<String> {
	line.contains("\"E0002\"").then_some(())?;
	let event: Value = serde_json::from_str(line).ok()?;
	(event["kind"] == "diagnostic" && event["code"] == "E0002").then_some(())?;
	event["title"].as_str().map(str::to_string)
}

/// One thing to build and then activate.
struct Step {
	/// The flake output to build; `None` for the system.
	attribute: Option<String>,
	/// What activates it, given what was built.
	activate: RebuildCommand,
}

/// Turns a command that switches the copy into one that activates what was
/// built from it, in the configuration it replaced.
fn step(command: RebuildCommand, draft: &Draft, activation: Activation) -> Result<Step> {
	let attribute = if activation == Activation::Packages {
		command
			.args
			.last()
			.and_then(|installable| installable.split_once('#'))
			.map(|(_, attribute)| attribute.to_string())
	} else {
		rebuild::config_ref(&command)
			.filter(|target| target.kind == ConfigKind::Home)
			.map(|target| target.toplevel_attr())
	};
	// It stays a `path:` flake, so that files are seen that Git does not
	// know yet, as they were in the copy.
	let mut activate = command;
	for arg in &mut activate.args {
		*arg = draft.real_text(arg);
	}
	Ok(Step {
		attribute,
		activate,
	})
}

/// What a build of the copy gave.
struct Built {
	closure: String,
	derivation: String,
	/// What `<nixpkgs>` and the like stood for, when it is not a flake.
	lookup_path: Vec<String>,
}

/// Adds what was built to the command that activates it.
fn with_closure(mut step: Step, activation: Activation, built: &Built) -> RebuildCommand {
	let closure = built.closure.as_str();
	match (&step.attribute, activation) {
		(None, _) => {
			// The noxi that built and verified the copy activates it: the
			// running system's may predate `--store-path`.
			let own = engine_program("noxi");
			if step.activate.program == "sudo"
				&& Path::new(&own).is_absolute()
				&& let Some(program) = step.activate.args.first_mut()
				&& program.ends_with("/noxi")
			{
				*program = own;
			}
			// The saved source has to be what it was built from, also if
			// someone edited it after the publish.
			step.activate.args.extend([
				"--store-path".into(),
				closure.into(),
				"--expect-derivation".into(),
				built.derivation.clone(),
				"--events".into(),
			]);
			// Another user, such as root, can have other channels.
			for entry in &built.lookup_path {
				step.activate.args.extend(["-I".into(), entry.clone()]);
			}
		}
		(Some(_), Activation::Packages) => {
			if let Some(installable) = step.activate.args.last_mut() {
				*installable = closure.into();
			}
		}
		// `home-manager switch` builds what is already built.
		(Some(_), _) => {}
	}
	step.activate
}

/// Builds the staged copy in `config`, saves it, and activates the result.
/// Sends one closing event, like
/// [`run_activation_for`](crate::rebuild::run_activation_for), and
/// [`BuildEvent::Saved`] when the copy has replaced the configuration.
pub(crate) async fn run(
	config: &Config,
	draft: &Draft,
	scope: Target,
	activation: Activation,
	escalation: &Escalation,
	tx: &mpsc::Sender<BuildEvent>,
	cancel: &mut oneshot::Receiver<()>,
) {
	let mut runner = Runner {
		tx,
		cancel,
		log: NoxiLog::default(),
		mismatch: None,
	};
	let verdict = match perform(config, draft, scope, activation, escalation, &mut runner).await {
		Ok(true) => BuildEvent::Finished(Ok(())),
		Ok(false) => BuildEvent::Cancelled,
		Err(error) => BuildEvent::Finished(Err(format!("{error:#}"))),
	};
	let _ = tx.send(verdict).await;
}

/// Fails when a changed file of the copy could not be saved, so that nobody
/// waits for a build that is of no use.
fn savable(candidate: &Value) -> Result<()> {
	let blocked: Vec<&str> = candidate["blocked"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|blocked| blocked["reason"].as_str())
		.collect();
	ensure!(
		blocked.is_empty(),
		"nothing was built, because the changes cannot be saved: {}",
		blocked.join("; ")
	);
	Ok(())
}

/// Runs every step of [`run`]. False when it was cancelled.
async fn perform(
	config: &Config,
	draft: &Draft,
	scope: Target,
	activation: Activation,
	escalation: &Escalation,
	runner: &mut Runner<'_>,
) -> Result<bool> {
	// Edits made to the original since it was copied come along.
	match runner.candidate(&["refresh", &draft.id], true).await {
		Ended::Done(report) if !config.run.preview => savable(&report["candidate"])?,
		Ended::Done(_) => {}
		Ended::Cancelled => return Ok(false),
		Ended::Failed(report, error) if report.is_null() => bail!(error),
		Ended::Failed(report, _) if !conflict(&report["outcome"]).is_empty() => {
			let files = conflict(&report["outcome"]);
			let _ = runner.tx.send(BuildEvent::Conflict(files)).await;
			let mut outcome = report["outcome"].clone();
			outcome["message"] = CONFLICT.into();
			bail!(failure(&outcome))
		}
		Ended::Failed(report, _) => bail!(failure(&report["outcome"])),
	}
	let commands = tokio::select! {
		commands = commands(config, scope, activation) => commands?,
		_ = &mut *runner.cancel => return Ok(false),
	};
	let staged = flake_dir(&draft.staged);
	let flake = PathBuf::from(format!("path:{}", staged.display()));
	let lock = draft.staged.join("flake.lock");
	// The same for the lock file, before anything writes it in the copy.
	let live_lock = draft
		.real
		.as_ref()
		.unwrap_or(&draft.live)
		.join("flake.lock");
	if is_flake(config)
		&& !config.run.preview
		&& let Err(error) = files::check(&live_lock)
	{
		if activation != Activation::Update {
			// Building would add what is missing in it.
			match runner.run(profile::lock_command(&flake), true).await {
				Ended::Done(_) => {}
				Ended::Cancelled => return Ok(false),
				Ended::Failed(_, error) => bail!(error),
			}
		}
		if activation == Activation::Update || files::read(&lock)? != files::read(&live_lock)? {
			return Err(error.context("nothing was built, because the lock file cannot be saved"));
		}
	}
	let before = std::fs::read(&lock).ok();
	if activation == Activation::Update {
		match runner.run(profile::update_command(&flake), true).await {
			Ended::Done(_) => {}
			Ended::Cancelled => return Ok(false),
			Ended::Failed(_, error) => bail!(error),
		}
	}

	// An edit from here on is told from what the update wrote.
	let updated = std::fs::read(&lock).ok();

	let mut steps = Vec::new();
	let mut added = Vec::new();
	for command in commands {
		if command.via_nixos_fallback {
			runner.line(rebuild::HOME_FALLBACK_NOTE).await;
		}
		// The build decides about falling back; what activates it does not.
		let options = RunOptions {
			fallback: false,
			..config.run.clone()
		};
		let command = rebuild::adjusted(command, &options);
		let target = rebuild::config_ref(&command);
		let step = step(command.clone(), draft, activation)?;
		let mut args = vec!["build", draft.id.as_str(), "--events"];
		if let Some(attribute) = &step.attribute {
			args.extend(["--attr", attribute]);
		}
		let mut envs = Vec::new();
		if config.run.fallback {
			let settings = std::env::var("NIX_CONFIG").unwrap_or_default();
			envs.push(("NIX_CONFIG".into(), format!("{settings}\nfallback = true")));
		}
		let report = match runner.candidate_with(&args, envs, true).await {
			Ended::Done(report) => report,
			ended => {
				if activation == Activation::Update {
					if matches!(ended, Ended::Failed(..)) {
						rebuild::report_broken_after_update(config, &command, runner.tx).await;
					}
					// The update is what failed; other edits may still build.
					if std::fs::read(&lock).ok() == updated {
						let put = match (&before, &updated) {
							(Some(before), updated) => {
								files::write(&lock, updated.as_deref(), before)
							}
							(None, Some(updated)) => files::remove(&lock, updated),
							(None, None) => Ok(()),
						};
						match put {
							Ok(()) => runner.line(rebuild::UPDATE_RESTORED_NOTE).await,
							Err(error) => {
								runner
									.line(format!("The lock file was not put back: {error:#}"))
									.await;
							}
						}
					} else {
						// Someone edited it, and that is not ours to undo.
						let kept = "flake.lock in the copy changed since the update, so it was left as it is.";
						runner.line(kept).await;
					}
				}
				let Ended::Failed(report, error) = ended else {
					return Ok(false);
				};
				if report.is_null() {
					bail!(error);
				}
				for text in errors(&report["report"]) {
					let _ = runner
						.tx
						.send(BuildEvent::Nix(NixLog::Message { level: 0, text }))
						.await;
				}
				bail!(failure(&report["outcome"]));
			}
		};
		if activation != Activation::Packages
			&& config.run.backup_extension.is_none()
			&& let Some(target) = &target
			&& !rebuild::warn_clobbered(target, runner.tx, runner.cancel).await
		{
			return Ok(false);
		}
		let candidate = &report["candidate"];
		let built = candidate["builds"]
			.as_array()
			.into_iter()
			.flatten()
			.find(|build| build["attribute"].as_str() == step.attribute.as_deref());
		let field = |name: &str| {
			built
				.and_then(|build| build[name].as_str())
				.map(str::to_string)
				.context("noxi named no build result")
		};
		let built = Built {
			closure: field("closure")?,
			derivation: field("derivation")?,
			lookup_path: strings(&candidate["lookup_path"]),
		};
		let root = candidate["root"].as_str().map(PathBuf::from);
		added = candidate["changes"]
			.as_array()
			.into_iter()
			.flatten()
			.filter(|change| change["kind"] == "added")
			.filter_map(|change| Some(root.as_ref()?.join(change["path"].as_str()?)))
			.collect();
		let summary: Vec<String> = report["summary"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(Value::as_str)
			.map(|line| draft.live_text(line))
			.collect();
		let _ = runner.tx.send(BuildEvent::Preview(summary)).await;
		steps.push((step, built));
	}
	if config.run.preview {
		return Ok(true);
	}
	if runner.cancelled() {
		return Ok(false);
	}

	match runner
		.candidate(&["publish", &draft.id, "--events"], false)
		.await
	{
		Ended::Done(_) => {}
		Ended::Cancelled => return Ok(false),
		Ended::Failed(report, error) if report.is_null() => {
			// It was killed, maybe with some files replaced. noxi puts those
			// back when it opens the copy again.
			match candidate(&["refresh", &draft.id]) {
				Ok(report) => runner.filed(&report["outcome"]).await,
				Err(undo) => bail!("{error}; what it had saved was not undone: {undo:#}"),
			}
			bail!(error)
		}
		Ended::Failed(report, _) => bail!(failure(&report["outcome"])),
	}
	let _ = runner.tx.send(BuildEvent::Saved).await;
	for event in runner.log.end_builds() {
		let _ = runner.tx.send(event).await;
	}

	// The copy's result links keep what was built until it is activated.
	let mut result = Ok(true);
	for (step, built) in steps {
		let command = with_closure(step, activation, &built).escalated(escalation);
		match runner.run(command, true).await {
			Ended::Done(_) => {}
			Ended::Cancelled => result = Ok(false),
			Ended::Failed(report, error) => {
				result = Err(if let Some(message) = runner.mismatch.take() {
					format!(
						"{NOT_AS_BUILT}: {message}. If it was edited meanwhile, rebuild to build it as it is now; if not, it reads something that differs between users or places, and repeating the rebuild does not help"
					)
				} else if report.is_null() {
					error
				} else {
					failure(&report["outcome"])
				});
			}
		}
		if !matches!(result, Ok(true)) {
			break;
		}
	}
	// Only now, since the index of the repository is part of a `path:` flake
	// and so of what was built.
	let mut tracked = crate::LogReporter::new();
	for path in &added {
		crate::engine::git_track(path, &mut tracked);
	}
	let refused = tracked.take_files();
	if !refused.is_empty() {
		let _ = runner.tx.send(BuildEvent::Files(refused)).await;
	}
	match candidate(&["discard", &draft.id]) {
		Ok(report) => runner.filed(&report["outcome"]).await,
		Err(error) => {
			let warning = format!("Warning: the staged copy was not removed: {error:#}");
			runner.line(warning).await;
		}
	}
	result.map_err(anyhow::Error::msg)
}

/// What activates `scope`, worded for the copy.
async fn commands(
	config: &Config,
	scope: Target,
	activation: Activation,
) -> Result<Vec<RebuildCommand>> {
	let commands = match activation {
		Activation::Packages => {
			rebuild::profile_parent(scope)?;
			vec![profile::command_for(config, scope).await?]
		}
		Activation::Configuration => vec![rebuild::resolve_for(config, scope).await?],
		// The first one updates the lock file, which is done apart.
		Activation::Update => rebuild::update_commands_for(config).await?.split_off(1),
	};
	Ok(commands.into_iter().map(as_path).collect())
}

/// Names the flake by its path, so that files in the copy are seen that Git
/// does not know yet.
pub(crate) fn as_path(mut command: RebuildCommand) -> RebuildCommand {
	if let Some(at) = command.args.iter().position(|arg| arg == "--flake")
		&& let Some(flake) = command.args.get_mut(at + 1)
		&& flake.starts_with('/')
	{
		flake.insert_str(0, "path:");
	}
	command
}
