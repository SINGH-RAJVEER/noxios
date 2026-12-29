//! The remedies that need more than queueing an op: rebuilding with
//! one-off options, pinning and prioritizing packages, undoing a failed
//! batch, bisecting one, and remembering what failed at which nixpkgs.

use std::collections::BTreeMap;
use std::path::PathBuf;

use noxios_settings_config::{CheckLevel, Target};
use noxios_settings_engine::failure::{FailureKind, RebuildFailure, pname};
use noxios_settings_engine::preflight::read_locked_nixpkgs;
use noxios_settings_engine::search::SearchHit;

use super::{BuildEnded, Enqueued, Session};
use crate::draft::{self, Side};
use crate::failure::{BACKUP_EXTENSION, Bisect, FailedRebuild, FailureRecord, RemedyContext};
use crate::op::Op;
use crate::progress::Outcome;
use crate::report::LogReporter;
use crate::telemetry;

/// What the batch being rebuilt changed, kept until it succeeds so a failure
/// can be undone.
#[derive(Debug, Clone)]
pub(super) struct BatchRecord {
	pub scope: Target,
	/// Packages the batch installed.
	pub packages: Vec<String>,
	/// Every file an op may change, as it was before the batch.
	pub files: BTreeMap<PathBuf, Option<Vec<u8>>>,
	/// The VCS journal's length before the batch.
	pub journal: usize,
	pub written: BTreeMap<PathBuf, Option<Vec<u8>>>,
	pub written_journal: usize,
}

impl BatchRecord {
	/// Renames the files of `draft` to the ones it replaced.
	pub fn leave(&mut self, draft: &noxios_settings_config::Draft) {
		for files in [&mut self.files, &mut self.written] {
			*files = std::mem::take(files)
				.into_iter()
				.map(|(path, bytes)| (draft.live_path(&path), bytes))
				.collect();
		}
	}

	fn can_undo(&self, config: &noxios_settings_config::Config) -> bool {
		!self.files.is_empty()
			&& crate::vcs::journal_len(config) == self.written_journal
			&& self.files.keys().all(|path| {
				path.symlink_metadata()
					.is_ok_and(|metadata| metadata.is_file())
					&& std::fs::read(path)
						.is_ok_and(|now| self.written.get(path) == Some(&Some(now)))
			})
	}
}

impl Session {
	/// What the session knows that the remedies depend on.
	pub(super) fn remedy_context(&self, scope: Target) -> RemedyContext {
		let current = read_locked_nixpkgs(&self.engine.config.config_root());
		RemedyContext {
			// Dropping the staged copy undoes whatever is in it.
			can_undo: self.engine.config.draft.is_some()
				|| self.batch.as_ref().is_some_and(|batch| {
					batch.scope == scope && batch.can_undo(&self.engine.config)
				}),
			last_good: self
				.last_good
				.clone()
				.filter(|good| current.as_ref().is_none_or(|now| now.rev != good.rev)),
			retried: self.network_retried,
		}
	}

	/// Why the changes that failed cannot be undone, when they were written to
	/// the configuration itself.
	#[must_use]
	pub fn undo_refused(&self) -> Option<String> {
		let failed = self.last_failure.as_ref()?;
		let batch = self.batch.as_ref()?;
		if self.is_building()
			|| self.engine.config.draft.is_some()
			|| failed.activation == crate::Activation::Update
			|| batch.scope != failed.scope
			|| batch.files.is_empty()
			|| batch.can_undo(&self.engine.config)
		{
			return None;
		}
		let edited: Vec<String> = batch
			.files
			.keys()
			.filter(|path| {
				noxios_settings_config::files::read(path)
					.map_or(true, |now| batch.written.get(*path) != Some(&now))
			})
			.map(|path| path.display().to_string())
			.collect();
		Some(if edited.is_empty() {
			"The changes that failed cannot be undone here, because the configuration was changed again since.".into()
		} else {
			format!(
				"The changes that failed cannot be undone here, because {} was edited since and keeps that edit. Take them out there yourself.",
				edited.join(", ")
			)
		})
	}

	/// Refuses a remedy that has to start a rebuild while one runs, or that
	/// could not be saved.
	fn ready_to_rebuild(&self) -> Result<(), String> {
		if self.is_building() {
			return Err("Wait for the running rebuild to end first.".into());
		}
		if !self.context_available() {
			return Err("The configuration identity changed; select its target first.".into());
		}
		Ok(())
	}

	/// What a remedy's rebuild runs: a failed update runs again, so the fix
	/// lands on the new lock. Anything else rebuilds the configuration, whose
	/// switch also sets a profile-mode target's profile.
	pub(super) fn remedy_activation(&self) -> crate::Activation {
		match self.last_failure.as_ref().map(|failed| failed.activation) {
			Some(crate::Activation::Update) => crate::Activation::Update,
			_ => crate::Activation::Configuration,
		}
	}

	/// Starts a rebuild of `scope` and reports whether it did.
	fn rebuild_now(&mut self, scope: Target, label: String) -> Result<Enqueued, String> {
		let activation = self.remedy_activation();
		self.last_failure = None;
		self.start_activation(scope, label.clone(), activation);
		if self.is_building() {
			Ok(Enqueued::Started(label))
		} else {
			Err(self
				.last_error
				.clone()
				.unwrap_or_else(|| format!("Could not start {label}.")))
		}
	}

	pub(super) fn replace_package(
		&mut self,
		scope: Target,
		from: String,
		to: String,
	) -> Result<Enqueued, String> {
		self.last_failure = None;
		Ok(self.enqueue_all(vec![
			Op::Uninstall { name: from, scope },
			Op::Install {
				hit: SearchHit {
					attr: to.clone(),
					pname: to,
					version: String::new(),
					description: String::new(),
				},
				scope,
			},
		]))
	}

	/// Rebuilds `scope` once with `options`.
	pub(super) fn rebuild_with(
		&mut self,
		scope: Target,
		label: String,
		options: noxios_settings_config::RunOptions,
	) -> Result<Enqueued, String> {
		self.ready_to_rebuild()?;
		self.next_run = options;
		self.rebuild_now(scope, label)
	}

	pub(super) fn retry(&mut self, scope: Target, fallback: bool) -> Result<Enqueued, String> {
		let label = format!("retry {}", scope.label());
		self.rebuild_with(
			scope,
			label,
			noxios_settings_config::RunOptions {
				fallback,
				..Default::default()
			},
		)
	}

	pub(super) fn backup_and_rebuild(&mut self, scope: Target) -> Result<Enqueued, String> {
		self.rebuild_with(
			scope,
			format!("rebuild {} moving files aside", scope.label()),
			noxios_settings_config::RunOptions {
				backup_extension: Some(BACKUP_EXTENSION.into()),
				..Default::default()
			},
		)
	}

	pub(super) fn collect_garbage_and_rebuild(
		&mut self,
		scope: Target,
	) -> Result<Enqueued, String> {
		self.rebuild_with(
			scope,
			format!("collect garbage and rebuild {}", scope.label()),
			noxios_settings_config::RunOptions {
				collect_garbage: true,
				..Default::default()
			},
		)
	}

	/// Changes `scope`'s overrides module and package list with `edit`.
	fn edit_overrides(
		&mut self,
		scope: Target,
		label: &str,
		edit: impl FnOnce(
			&mut noxios_settings_engine::overrides::Overrides,
			&mut noxios_settings_engine::Manifest,
		),
	) -> Result<(), String> {
		self.engine
			.reload()
			.map_err(|error| format!("Could not read the configuration: {error:#}"))?;
		let mut reporter = LogReporter::new();
		let written =
			self.engine
				.edit_overrides(scope, label, &mut reporter, |overrides, manifest| {
					edit(overrides, manifest);
					Ok(())
				});
		self.note_files(reporter.take_files());
		self.log.extend(reporter.into_lines());
		written.map_err(|error| format!("{error:#}"))
	}

	pub(super) fn pin(
		&mut self,
		scope: Target,
		package: String,
		locked: noxios_settings_engine::preflight::LockedNixpkgs,
	) -> Result<Enqueued, String> {
		self.ready_to_rebuild()?;
		self.begin_draft()?;
		let rev = locked.rev.get(..7).unwrap_or(&locked.rev).to_string();
		let name = package.clone();
		let label = format!(
			"rebuild {} with {package} from nixpkgs {rev}",
			scope.label()
		);
		self.edit_overrides(scope, &label, move |overrides, manifest| {
			manifest.remove(&name);
			overrides.pins.insert(name, locked);
		})?;
		self.rebuild_now(scope, label)
	}

	pub(super) fn prioritize(
		&mut self,
		scope: Target,
		package: String,
	) -> Result<Enqueued, String> {
		self.ready_to_rebuild()?;
		self.begin_draft()?;
		let label = format!("rebuild {} with {package} first", scope.label());
		self.edit_overrides(scope, &label, move |overrides, _| {
			overrides.priorities.insert(package);
		})?;
		self.rebuild_now(scope, label)
	}

	/// Takes `side`'s version of `files`, which stopped the rebuild of the
	/// staged copy, and rebuilds.
	pub(super) fn settle(
		&mut self,
		scope: Target,
		files: &[String],
		side: Side,
	) -> Result<Enqueued, String> {
		self.ready_to_rebuild()?;
		let Some(draft) = self.engine.config.draft.clone() else {
			return Err("There is no edited copy to settle.".into());
		};
		let settled = draft::settle(&draft, side, files).map_err(|error| {
			let error = format!("The choice was not applied: {error:#}");
			// It names what was put aside before it failed, and a status line
			// is too short for that.
			self.last_error = Some(error.clone());
			error
		})?;
		// Whatever happens from here on, the user has to find them.
		self.note_filed(&draft.id, settled.filed);
		// The copy may have the configuration's version now.
		self.engine
			.reload()
			.map_err(|error| format!("Could not read the edited copy: {error:#}"))?;
		// Files that changed again are reported by the rebuild.
		self.rebuild_now(scope, format!("rebuild {}", scope.label()))
	}

	/// Puts back every file the failed batch changed and forgets its journal
	/// entries. Nothing is rebuilt: the system still runs what it ran before.
	/// Work queued behind the failure then resumes.
	pub(super) fn undo(&mut self, scope: Target) -> Result<Enqueued, String> {
		if self.is_building() {
			return Err("Wait for the running rebuild to end first.".into());
		}
		if self.engine.config.draft.is_some() {
			self.drop_draft()
				.map_err(|error| format!("Reading the configuration failed: {error:#}"))?;
			return Ok(self.undone(scope));
		}
		let Some(batch) = self
			.batch
			.as_ref()
			.filter(|batch| batch.scope == scope && batch.can_undo(&self.engine.config))
		else {
			return Err("There is nothing to undo.".into());
		};
		// Undo is all or nothing.
		let paths: Vec<PathBuf> = batch.files.keys().cloned().collect();
		noxios_settings_config::files::together(&paths, || {
			for (path, bytes) in &batch.files {
				let written = batch.written.get(path).and_then(Option::as_deref);
				match (bytes, written) {
					(Some(bytes), written) => {
						noxios_settings_config::files::write(path, written, bytes)?;
					}
					(None, Some(written)) => noxios_settings_config::files::remove(path, written)?,
					(None, None) => {}
				}
			}
			Ok(())
		})
		.map_err(|error| format!("Could not undo the change: {error:#}"))?;
		if let Err(error) = crate::vcs::truncate_journal(&self.engine.config, batch.journal) {
			self.log.push(format!(
				"Warning: the VCS journal was not rewound: {error:#}"
			));
		}
		match crate::engine::Engine::with_config(self.engine.config.clone()) {
			Ok(engine) => self.engine = engine,
			Err(error) => return Err(format!("Files restored, but reloading failed: {error:#}")),
		}
		Ok(self.undone(scope))
	}

	/// Forgets the failure whose changes are gone, and goes on with the queue.
	fn undone(&mut self, scope: Target) -> Enqueued {
		self.batch = None;
		self.last_failure = None;
		self.last_error = None;
		// Starting the queue clears the log, so the note follows it.
		let next = self.drain();
		self.log.push(format!(
			"Undid the failed {} changes; the files are as they were before them.",
			scope.label()
		));
		self.persist();
		next.map_or(Enqueued::NotWritten, Enqueued::Started)
	}

	/// Starts searching `packages` for the one that breaks `scope`'s
	/// rebuild. Every step only checks the configuration; nothing switches.
	pub(super) fn start_bisect(
		&mut self,
		scope: Target,
		packages: Vec<String>,
	) -> Result<Enqueued, String> {
		self.ready_to_rebuild()?;
		self.begin_draft()?;
		let build = self.last_failure.as_ref().is_none_or(|failed| {
			matches!(
				failed.failure.kind,
				FailureKind::Other
					| FailureKind::BuildFailed { .. }
					| FailureKind::HashMismatch { .. }
					| FailureKind::Collision { .. }
			)
		});
		self.last_failure = None;
		self.bisect = Some(Bisect {
			scope,
			suspects: packages,
			testing: Vec::new(),
			build,
			confirming: false,
		});
		self.bisect_step()
	}

	/// Leaves the next half of the suspects out and checks the rest.
	fn bisect_step(&mut self) -> Result<Enqueued, String> {
		let Some(bisect) = self.bisect.as_mut() else {
			return Err("No search is running.".into());
		};
		if bisect.suspects.len() == 1 {
			bisect.confirming = true;
		}
		bisect.testing = if bisect.confirming {
			bisect.suspects.clone()
		} else {
			bisect.suspects[..bisect.suspects.len() / 2].to_vec()
		};
		let (scope, testing, build) = (bisect.scope, bisect.testing.clone(), bisect.build);
		self.save_recovery()
			.map_err(|error| format!("Could not save package check: {error:#}"))?;
		let written = self.engine.reload().and_then(|()| {
			for package in &testing {
				self.engine.manifest_for_mut(scope).remove(package);
			}
			self.engine.write_manifest(scope)
		});
		if let Err(error) = written {
			self.end_bisect();
			return Err(format!("Could not leave packages out: {error:#}"));
		}
		self.next_run = noxios_settings_config::RunOptions {
			check: Some(if build {
				CheckLevel::Build
			} else {
				CheckLevel::Evaluate
			}),
			..Default::default()
		};
		self.checking = true;
		let label = format!("check {} without {}", scope.label(), testing.join(", "));
		self.start_rebuild(scope, label.clone());
		if self.is_building() {
			Ok(Enqueued::Started(label))
		} else {
			self.checking = false;
			self.end_bisect();
			Err(self
				.last_error
				.clone()
				.unwrap_or_else(|| format!("Could not start {label}.")))
		}
	}

	/// Puts the packages of the current step back and drops the search.
	pub(super) fn end_bisect(&mut self) {
		let Some(bisect) = self.bisect.take() else {
			return;
		};
		if let Err(error) = bisect.put_back(&mut self.engine) {
			self.log.push(format!(
				"Could not add {} back: {error:#}",
				bisect.testing.join(", ")
			));
			self.bisect = Some(bisect);
		}
		self.persist();
	}

	/// Ends a check-only step: narrows the search and runs the next step,
	/// or reports the package it found.
	pub(super) fn finish_check(&mut self, result: Result<(), String>) -> BuildEnded {
		self.checking = false;
		self.progress.finish(if result.is_ok() {
			Outcome::Succeeded
		} else {
			Outcome::Failed
		});
		let label = self.finish_build(if result.is_ok() {
			telemetry::Outcome::Succeeded
		} else {
			telemetry::Outcome::Failed
		});
		self.errors.clear();
		let Some(mut bisect) = self.bisect.clone() else {
			return BuildEnded::Succeeded { label, next: None };
		};
		// The checked packages go back before anything else happens.
		self.end_bisect();
		if self.bisect.is_some() {
			return BuildEnded::Failed {
				label,
				error: "Could not restore the packages from the diagnostic build.".into(),
				next: None,
			};
		}
		let passed = result.is_ok();
		if bisect.confirming {
			let message = if passed {
				let package = bisect.suspects[0].clone();
				self.last_failure = Some(FailedRebuild {
					scope: bisect.scope,
					failure: RebuildFailure {
						kind: FailureKind::BuildFailed {
							package: package.clone(),
						},
						summary: format!("{package} breaks the {} rebuild", bisect.scope.label()),
					},
					batch: Vec::new(),
					activation: crate::Activation::Configuration,
				});
				format!(
					"Found it: {package} breaks the {} rebuild.",
					bisect.scope.label()
				)
			} else {
				"The rebuild still fails without any one package of the batch; the cause is elsewhere."
					.to_string()
			};
			self.last_error = Some(message.clone());
			self.log.push(message.clone());
			self.persist();
			// A culprit's recovery actions run before the queue, as after
			// any failure that offers them.
			let next = if self.remedies().is_empty() {
				self.drain()
			} else {
				None
			};
			return BuildEnded::Failed {
				label,
				error: message,
				next,
			};
		}
		bisect.suspects = if passed {
			bisect.testing.clone()
		} else {
			bisect
				.suspects
				.iter()
				.filter(|package| !bisect.testing.contains(package))
				.cloned()
				.collect()
		};
		bisect.testing.clear();
		self.bisect = Some(bisect);
		let next = match self.bisect_step() {
			Ok(Enqueued::Started(next)) => Some(next),
			Ok(_) => None,
			Err(error) => {
				self.log.push(error);
				None
			}
		};
		BuildEnded::Succeeded { label, next }
	}

	/// Records a classified failure against the nixpkgs it happened on.
	pub(super) fn remember_failure(&mut self, failed: &FailedRebuild) {
		let Some(culprit) = failed.failure.kind.culprit() else {
			return;
		};
		let rev = read_locked_nixpkgs(&self.engine.config.config_root()).map(|locked| locked.rev);
		let record = FailureRecord {
			package: pname(culprit).to_string(),
			scope: failed.scope,
			summary: failed.failure.summary.clone(),
			rev,
		};
		self.history
			.retain(|old| !(old.package == record.package && old.scope == record.scope));
		self.history.push(record);
		const KEEP: usize = 50;
		if let Some(excess) = self.history.len().checked_sub(KEEP) {
			self.history.drain(..excess);
		}
	}

	/// Warns about queueing `op` when its package failed before on the
	/// nixpkgs the configuration still uses.
	#[must_use]
	pub fn history_warning(&self, op: &Op) -> Option<String> {
		let Op::Install { hit, scope } = op else {
			return None;
		};
		let rev = read_locked_nixpkgs(&self.engine.config.config_root()).map(|locked| locked.rev);
		self.history
			.iter()
			.find(|record| {
				record.scope == *scope
					&& (record.package == hit.attr
						|| hit.attr.rsplit('.').next() == Some(&record.package))
					&& record.rev == rev
			})
			.map(|record| {
				format!(
					"Warning: {} failed on this nixpkgs before: {}",
					hit.attr, record.summary
				)
			})
	}

	/// Notes a successful rebuild of the configuration: its nixpkgs becomes
	/// the last good one, and when that moved, packages that failed on the
	/// old one are worth trying again.
	pub(super) fn record_success(&mut self) {
		self.batch = None;
		self.network_retried = false;
		let Some(now) = read_locked_nixpkgs(&self.engine.config.config_root()) else {
			return;
		};
		let moved: Vec<String> = self
			.history
			.iter()
			.filter(|record| record.rev.as_deref() != Some(now.rev.as_str()))
			.map(|record| record.package.clone())
			.collect();
		if !moved.is_empty() {
			self.log.push(format!(
				"nixpkgs moved on; {} failed before and may work now.",
				moved.join(", ")
			));
			self.history
				.retain(|record| record.rev.as_deref() == Some(now.rev.as_str()));
		}
		self.last_good = Some(now);
	}

	/// Retries a network failure once after a short delay.
	pub(super) fn auto_retry(&mut self, failed: &FailedRebuild) -> Option<String> {
		if self.network_retried || failed.failure.kind != FailureKind::Network {
			return None;
		}
		self.network_retried = true;
		self.next_run = noxios_settings_config::RunOptions {
			retry_delay: std::time::Duration::from_secs(3),
			..Default::default()
		};
		let label = format!("retry {} after a network error", failed.scope.label());
		// Runs unasked, so it repeats exactly what failed: a profile build
		// never turns into a switch that asks for a password.
		self.start_activation(failed.scope, label.clone(), failed.activation);
		self.is_building().then_some(label)
	}

	/// Packages that `ops` install, for bisecting a failed batch.
	pub(super) fn installed_by(ops: &[Op]) -> Vec<String> {
		ops.iter()
			.filter_map(|op| match op {
				Op::Install { hit, .. } => Some(hit.attr.clone()),
				_ => None,
			})
			.collect()
	}
}
