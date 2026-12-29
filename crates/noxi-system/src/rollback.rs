//! What `noxi system rollback` and `noxi snapshot rollback` do besides
//! selecting and activating a generation: decide about the data of services
//! and the configuration source before anything changes, and look at the
//! services afterwards.

use std::path::Path;

use noxi_events::codes;
use serde_json::{Value, json};

use crate::boot_space;
use crate::data::{self, Policy, Prepared};
use crate::data_restore::{Restoration, unwritten};
use crate::pause;
use crate::recovery::{Planned, Services, Watch};
use crate::snapshot::{Snapshot, SnapshotStore};
use crate::source::{self, Found, Restored};

/// Why a rollback stops before it changes anything.
#[derive(Debug)]
pub(crate) struct Stop {
	pub code: &'static str,
	pub message: String,
	pub help: Option<String>,
}

/// What was asked for.
pub(crate) struct Asked<'a> {
	pub generation: u64,
	/// The snapshot with the source of the generation.
	pub recorded: Option<&'a Snapshot>,
	pub restore_source: bool,
	pub data: Policy,
	/// The activation program runs, which installs the boot loader too.
	pub activate: bool,
	/// How the profile is named in a command; empty for the system's.
	pub profile_flag: &'a str,
}

/// A rollback that can begin.
pub(crate) struct Ready {
	data: Prepared,
	source: Result<Found, String>,
	/// The boot partition has no room for it.
	boot: Option<String>,
	restore_source: bool,
	generation: u64,
	profile_flag: String,
}

/// Look at everything. Nothing is changed.
pub(crate) fn prepare(
	journal: Option<&SnapshotStore>,
	planned: &Planned<'_>,
	asked: &Asked<'_>,
) -> Result<Ready, Stop> {
	let data = data::prepare(
		&data::Question {
			target: planned.to,
			profile: planned.profile,
			current_system: planned.current_system,
			journal,
			tree: planned.tree,
		},
		asked.data,
	)
	.map_err(|refusal| Stop {
		code: codes::DATA_INCOMPATIBLE,
		message: refusal.message,
		help: Some(refusal.help),
	})?;
	let source = match (journal, asked.recorded) {
		(Some(journal), Some(recorded)) => source::find(journal, recorded),
		_ => Err(format!(
			"no snapshot recorded what generation {} was built from",
			asked.generation
		)),
	};
	if asked.restore_source
		&& let Err(reason) = &source
	{
		return Err(Stop {
			code: codes::SOURCE_RESTORE,
			message: format!("the source cannot be restored: {reason}"),
			help: Some("leave out --restore-source to roll back without it".to_owned()),
		});
	}
	let boot = asked
		.activate
		.then(|| {
			boot_space::assess(
				&boot_space::Machine {
					profile: planned.profile,
					current_system: planned.current_system,
					booted_system: &boot_space::booted_system(),
					tree: planned.tree,
					fallbacks: journal.map_or_else(|| Ok(Vec::new()), boot_space::fallbacks),
				},
				planned.to,
			)
			.warning()
		})
		.flatten();
	Ok(Ready {
		data,
		source,
		boot,
		restore_source: asked.restore_source,
		generation: asked.generation,
		profile_flag: asked.profile_flag.to_owned(),
	})
}

impl Ready {
	/// What the user should know before, as warnings and notes.
	pub fn notes(&self) -> Vec<(bool, String)> {
		let mut notes: Vec<(bool, String)> = self
			.data
			.check
			.warnings()
			.into_iter()
			.chain(self.boot.clone())
			.map(|line| (true, line))
			.collect();
		if let Some(what) = self.data.restores() {
			notes.push((false, format!("restoring the data of {what}")));
		}
		let passed_over = self.data.passed_over().iter();
		notes.extend(passed_over.map(|line| (true, line.clone())));
		if !self.restore_source {
			notes.push((
				false,
				match &self.source {
					Ok(found) => found.advice(self.generation, &self.profile_flag),
					Err(reason) => format!("the configuration is not changed: {reason}"),
				},
			));
		}
		notes
	}

	/// What a dry run shows about the source.
	pub fn plan(&self) -> Result<Vec<String>, Stop> {
		let mut lines: Vec<String> = self.notes().into_iter().map(|(_, line)| line).collect();
		if let (true, Ok(found)) = (self.restore_source, &self.source) {
			let restored = source::restore(found, false, true).map_err(stop)?;
			lines.extend(restored.lines());
		}
		Ok(lines)
	}

	/// Record the activation, and restore the source and the data. When it
	/// fails, nothing but the source is different, and the message says so.
	/// The record comes first: what is changed from here on is known to
	/// `noxi system recover`, wherever this is interrupted.
	pub fn begin<'a>(
		self,
		journal: Option<&'a SnapshotStore>,
		planned: &Planned<'_>,
	) -> Result<Going<'a>, Stop> {
		let unrecorded = |message: String| Stop {
			code: codes::PREPARE_ACTIVATION,
			message: format!("cannot record the activation: {message}"),
			help: None,
		};
		let (mut watch, notice) = Watch::prepare(journal, planned);
		watch.begin().map_err(unrecorded)?;
		let mut restored = None;
		if let (true, Ok(found)) = (self.restore_source, &self.source) {
			let text = found.interrupted();
			if let Err(message) = watch.source(text) {
				watch.cancel();
				return Err(unrecorded(message));
			}
			match source::restore(found, false, false) {
				Ok(done) => {
					// Not to be able to write this down only leaves the text
					// above, which asks for a second look.
					let _ = watch.source(done.sentence());
					restored = Some(done);
				}
				Err(error) => {
					watch.cancel();
					return Err(stop(error));
				}
			}
		}
		let after = |message: String| match &restored {
			Some(restored) if !restored.changes.is_empty() => {
				format!("{message}; {}", restored.sentence())
			}
			_ => message,
		};
		// A signal that came late still means that nothing is to follow.
		let applied = self
			.data
			.apply(planned.current_system, planned.to)
			.and_then(|data| match (data, pause::interrupted()) {
				(Some(mut data), Err(e)) => Err(format!(
					"{e}; {}",
					back(&mut data, planned.current_system).join("; ")
				)),
				(data, _) => Ok(data),
			});
		let data = match applied {
			Ok(data) => data,
			Err(message) => {
				watch.cancel();
				return Err(Stop {
					code: codes::DATA_BACKUP,
					message: after(message),
					help: None,
				});
			}
		};
		Ok(Going {
			watch,
			data,
			check: self.data,
			source: self.source,
			restored,
			notice,
			current_system: planned.current_system.to_owned(),
			to: planned.to.to_owned(),
		})
	}
}

/// Put the data back, and say what there is to say about it.
fn back(data: &mut Restoration, current_system: &Path) -> Vec<String> {
	match data.back(current_system) {
		Ok(undone) => std::iter::once("the data was put back".to_owned())
			.chain(undone.notes())
			.collect(),
		Err(e) => vec![format!(
			"the data could not be put back: {e}; `noxi system data undo` tries again"
		)],
	}
}

fn stop(error: crate::candidate::Error) -> Stop {
	let mut message = error.message.clone();
	if !error.files.is_empty() {
		message.push_str(&format!(": {}", error.files.join(", ")));
	}
	for kept in &error.kept {
		message.push_str(&format!(
			"; a version of {} is in {}",
			kept.path,
			kept.file.display()
		));
	}
	for note in &error.notes {
		message.push_str(&format!("; {note}"));
	}
	Stop {
		code: error.code,
		message,
		help: error.help.map(Into::into),
	}
}

/// A rollback whose generation is about to be activated.
pub(crate) struct Going<'a> {
	watch: Watch<'a>,
	data: Option<Restoration>,
	check: Prepared,
	source: Result<Found, String>,
	restored: Option<Restored>,
	/// About an earlier activation.
	pub notice: Option<String>,
	current_system: std::path::PathBuf,
	to: std::path::PathBuf,
}

/// What a rollback left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aftermath {
	pub(crate) services: Services,
	pub(crate) data: Value,
	pub(crate) source: Value,
	/// What to print, and whether it is a warning.
	pub(crate) notes: Vec<(bool, String)>,
}

impl Going<'_> {
	/// The profile could not be switched. Returns what there is to say
	/// besides: what was changed already, and what was put back.
	pub fn abort(mut self) -> Vec<String> {
		self.watch.cancel();
		let mut notes = Vec::new();
		if let Some(data) = &mut self.data {
			notes.extend(back(data, &self.current_system));
		}
		if let Some(restored) = &self.restored {
			notes.extend(restored.lines());
			// They are printed next.
			crate::candidate::told(&restored.kept);
		}
		notes
	}

	/// The activation program is done; `code` is that of its failure, and
	/// `failed` has the units it said had failed.
	pub fn finish(mut self, code: Option<&str>, failed: &[String]) -> Aftermath {
		let mut notes = Vec::new();
		let mut data = self.check.check.json();
		// Only that counts, also when the program says that it succeeded.
		let runs = std::fs::read_link(&self.current_system).ok().as_ref() == Some(&self.to);
		if let Some(restoration) = &mut self.data {
			notes.extend(restoration.conclude(runs, &self.current_system));
			if runs {
				data["restored"] = restoration.json();
			}
			if let Err(e) = pause::interrupted() {
				notes.push((
					true,
					format!(
						"{e} while the services of the restored data were stopped; noxi went on until the activation was over, and ends now"
					),
				));
			}
		}
		if runs && let Err(e) = self.check.settle(self.data.as_ref()) {
			notes.push((true, unwritten(&e)));
		}
		if let Some(restored) = &self.restored {
			notes.extend(restored.lines().into_iter().map(|line| (false, line)));
			// They are printed next.
			crate::candidate::told(&restored.kept);
		}
		let services = self.watch.finish(code, failed).unwrap_or_else(|e| {
			notes.push((true, format!("the activation could not be recorded: {e}")));
			Services::default()
		});
		Aftermath {
			services,
			data,
			source: json!({
				"found": self.source.as_ref().ok().map(Found::json),
				"unknown": self.source.as_ref().err(),
				"restored": self.restored.as_ref().map(Restored::json),
			}),
			notes,
		}
	}
}

/// `--profile PATH` for a command, unless it is the system's.
pub(crate) fn profile_flag(profile: &Path) -> String {
	if profile == Path::new(crate::snapshot::DEFAULT_PROFILE) {
		String::new()
	} else {
		format!(" --profile {}", profile.display())
	}
}
