//! noxi's event stream, `--events`: one JSON object per stderr line, in the
//! schema of noxi's `docs/logging.md`. The events are read into the ones a
//! rebuild already reports, so every front-end shows a native build the same
//! way as one that nix runs.

use std::collections::HashMap;

use serde_json::Value;

use crate::build::BuildEvent;
use crate::nix_log::{Activity, Field, INFO, NixLog, Report};

/// The major version of the schema this reads.
const SCHEMA_VERSION: u64 = 1;

/// Ids of one operation stay below this, so that adding a multiple of it
/// keeps the ids of several operations apart.
const OPERATION_IDS: u64 = 1 << 40;

const REALISE: u64 = OPERATION_IDS - 1;
const BUILDS: u64 = OPERATION_IDS - 2;
const COPIES: u64 = OPERATION_IDS - 3;
/// Added to the id of a substitution for its download.
const TRANSFER: u64 = 1 << 39;

#[derive(Debug, Clone, Copy, Default)]
struct Count {
	done: u64,
	expected: u64,
	running: u64,
	failed: u64,
}

/// Reads the events of one or more noxi operations in turn.
#[derive(Debug, Default)]
pub struct NoxiLog {
	operation: String,
	offset: u64,
	/// What each running activity does.
	running: HashMap<u64, Activity>,
	builds: Count,
	copies: Count,
	/// The realisation is reported as running.
	open: bool,
}

/// How a phase reads as it starts and once it ended.
fn verb(phase: &str, finished: bool) -> String {
	let known = match (phase, finished) {
		("evaluate", false) => "Evaluating",
		("evaluate", true) => "Evaluated",
		("build", false) => "Building",
		("build", true) => "Built",
		("compare", _) => "Compared",
		("publish", false) => "Saving",
		("publish", true) => "Saved",
		("resolve", _) => "Resolved",
		("activate", false) => "Activating",
		("activate", true) => "Activated",
		_ => {
			let mut chars = phase.chars();
			return chars.next().map_or_else(String::new, |first| {
				first
					.to_uppercase()
					.chain(chars)
					.collect::<String>()
					.replace('-', " ")
			});
		}
	};
	known.to_string()
}

impl NoxiLog {
	/// Reads one line, or returns `None` when it is not an event.
	pub fn read(&mut self, line: &str) -> Option<Vec<BuildEvent>> {
		if !line.starts_with('{') {
			return None;
		}
		let event: Value = serde_json::from_str(line).ok()?;
		if event.get("schema_version")?.as_u64()? != SCHEMA_VERSION {
			return None;
		}
		let kind = event.get("kind")?.as_str()?;
		let text = |key: &str| event.get(key).and_then(Value::as_str).unwrap_or_default();
		let count = |key: &str| event.get(key).and_then(Value::as_u64).unwrap_or(0);
		let list = |key: &str| -> Vec<String> {
			event
				.get(key)
				.and_then(Value::as_array)
				.into_iter()
				.flatten()
				.filter_map(Value::as_str)
				.map(str::to_string)
				.collect()
		};
		if self.operation != text("operation_id") {
			self.operation = text("operation_id").to_string();
			self.offset += OPERATION_IDS;
		}
		let id = self.offset + count("activity");
		let mut out = Vec::new();
		match kind {
			"phase-started" | "phase-finished" => out.push(BuildEvent::Line(format!(
				"{} {}",
				verb(text("phase"), kind == "phase-finished"),
				text("text")
			))),
			"plan" => {
				out.push(BuildEvent::Line(format!("Planned {}", text("text"))));
				out.extend(
					list("details")
						.into_iter()
						.map(|line| BuildEvent::Line(format!("  {line}"))),
				);
				self.plan(
					count("builds") + count("fetches"),
					count("downloads"),
					count("download_size"),
					&mut out,
				);
			}
			"activity-started" => self.start(
				id,
				text("activity_kind"),
				text("name"),
				text("artifact"),
				&mut out,
			),
			"activity-step" => match self.running.get(&id) {
				Some(Activity::Build) => out.push(BuildEvent::Nix(NixLog::Result {
					id,
					report: Report::SetPhase,
					fields: vec![Field::Str(text("step").into())],
				})),
				_ => out.push(BuildEvent::Line(format!(
					"Activation step: {}",
					text("step")
				))),
			},
			"progress" if text("unit") == "bytes" => {
				out.push(BuildEvent::Nix(NixLog::Result {
					id: id + TRANSFER,
					report: Report::Progress,
					fields: vec![Field::Int(count("done")), Field::Int(count("expected"))],
				}));
			}
			"output" => match self.running.get(&id) {
				Some(Activity::Build) => out.push(BuildEvent::Nix(NixLog::Result {
					id,
					report: Report::BuildLogLine,
					fields: vec![Field::Str(text("line").into())],
				})),
				_ => out.push(BuildEvent::Line(text("line").into())),
			},
			"activity-finished" => self.stop(id, text("outcome") == "failed", &mut out),
			"units" => out.push(BuildEvent::Line(format!(
				"Units to {}: {}",
				text("action"),
				list("units").join(", ")
			))),
			"message" => out.push(BuildEvent::Line(if text("severity") == "warning" {
				format!("Warning: {}", text("text"))
			} else {
				text("text").to_string()
			})),
			"diagnostic" => {
				let mut lines = vec![format!("error: {}", text("title"))];
				lines.extend(
					list("notes")
						.into_iter()
						.map(|note| format!("note: {note}")),
				);
				lines.extend(list("help").into_iter().map(|help| format!("help: {help}")));
				out.push(BuildEvent::Nix(NixLog::Message {
					level: u8::from(text("severity") != "error"),
					text: lines.join("\n"),
				}));
			}
			_ => {}
		}
		Some(out)
	}

	fn plan(&mut self, builds: u64, copies: u64, bytes: u64, out: &mut Vec<BuildEvent>) {
		self.open = true;
		self.builds = Count {
			expected: builds,
			..Count::default()
		};
		self.copies = Count {
			expected: copies,
			..Count::default()
		};
		for (id, activity) in [
			(REALISE, Activity::Realise),
			(BUILDS, Activity::Builds),
			(COPIES, Activity::CopyPaths),
		] {
			out.push(BuildEvent::Nix(NixLog::Start {
				id: self.offset + id,
				parent: 0,
				level: INFO + 1,
				activity,
				text: String::new(),
				fields: Vec::new(),
			}));
		}
		out.push(BuildEvent::Nix(NixLog::Result {
			id: self.offset + REALISE,
			report: Report::SetExpected,
			// The number nix gives file transfers.
			fields: vec![Field::Int(101), Field::Int(bytes)],
		}));
		self.report(BUILDS, self.builds, out);
		self.report(COPIES, self.copies, out);
	}

	fn report(&self, id: u64, count: Count, out: &mut Vec<BuildEvent>) {
		if !self.open {
			return;
		}
		out.push(BuildEvent::Nix(NixLog::Result {
			id: self.offset + id,
			report: Report::Progress,
			fields: [
				count.done,
				count
					.expected
					.max(count.done + count.failed + count.running),
				count.running,
				count.failed,
			]
			.map(Field::Int)
			.to_vec(),
		}));
	}

	fn start(
		&mut self,
		id: u64,
		kind: &str,
		name: &str,
		artifact: &str,
		out: &mut Vec<BuildEvent>,
	) {
		let (activity, text) = match kind {
			"build" => (Activity::Build, format!("building '{name}'")),
			// A source is fetched by a derivation, which nix counts as a build.
			"fetch" => (Activity::Build, format!("fetching '{name}'")),
			"substitute" | "copy" => (Activity::CopyPath, format!("copying path '{artifact}'")),
			"activation" => {
				self.running.insert(id, Activity::Unknown);
				out.push(BuildEvent::Line("activating the configuration...".into()));
				return;
			}
			_ => return,
		};
		self.running.insert(id, activity);
		out.push(BuildEvent::Nix(NixLog::Start {
			id,
			parent: 0,
			level: INFO,
			activity,
			text,
			fields: vec![Field::Str(name.into())],
		}));
		if activity == Activity::CopyPath {
			out.push(BuildEvent::Nix(NixLog::Start {
				id: id + TRANSFER,
				parent: id,
				level: INFO + 1,
				activity: Activity::FileTransfer,
				text: String::new(),
				fields: Vec::new(),
			}));
			self.copies.running += 1;
			self.report(COPIES, self.copies, out);
		} else {
			self.builds.running += 1;
			self.report(BUILDS, self.builds, out);
		}
	}

	fn stop(&mut self, id: u64, failed: bool, out: &mut Vec<BuildEvent>) {
		let Some(activity) = self.running.remove(&id) else {
			return;
		};
		if activity == Activity::Unknown {
			return;
		}
		out.push(BuildEvent::Nix(NixLog::Stop { id }));
		let copy = activity == Activity::CopyPath;
		let count = if copy {
			&mut self.copies
		} else {
			&mut self.builds
		};
		count.running = count.running.saturating_sub(1);
		if failed {
			count.failed += 1;
		} else {
			count.done += 1;
		}
		let count = *count;
		self.report(if copy { COPIES } else { BUILDS }, count, out);
	}

	/// Ends the realisation: what follows is no longer part of the build.
	pub fn end_builds(&mut self) -> Vec<BuildEvent> {
		if !std::mem::take(&mut self.open) {
			return Vec::new();
		}
		[COPIES, BUILDS, REALISE]
			.map(|id| {
				BuildEvent::Nix(NixLog::Stop {
					id: self.offset + id,
				})
			})
			.to_vec()
	}
}

/// The errors of a failed candidate build, from its report, each worded as
/// nix words it so that [`crate::failure::classify`] recognises the cause.
#[must_use]
pub fn errors(report: &Value) -> Vec<String> {
	let outcome = &report["outcome"];
	let mut errors: Vec<String> = outcome["failures"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(|failure| failure["kind"] != "activation")
		.map(|failure| {
			let artifact = failure["artifact"]
				.as_str()
				.or_else(|| failure["name"].as_str())
				.unwrap_or_default();
			let mut text = match failure["kind"].as_str() {
				Some("build") => {
					format!("error: Cannot build '{artifact}'.\nReason: builder failed")
				}
				_ => format!("error: unable to download '{artifact}'"),
			};
			if let Some(step) = failure["step"].as_str() {
				text.push_str(&format!(" in {step}"));
			}
			for line in failure["log_tail"].as_array().into_iter().flatten() {
				text.push_str(&format!("\n> {}", line.as_str().unwrap_or_default()));
			}
			text
		})
		.collect();
	if let Some(detail) = outcome["detail"].as_str() {
		// It names a cause that a failed step does not, such as a hash.
		errors.insert(0, detail.trim().to_string());
	}
	if errors.is_empty()
		&& let Some(message) = outcome["message"].as_str()
	{
		errors.push(format!("error: {message}"));
	}
	errors
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::failure::{FailureKind, classify};

	fn read(log: &mut NoxiLog, seq: u64, rest: &str) -> Vec<BuildEvent> {
		log.read(&format!(
			r#"{{"schema_version":1,"operation_id":"op","seq":{seq},"elapsed_ms":1,"severity":"info",{rest}}}"#
		))
		.expect("an event")
	}

	#[test]
	fn builds_and_downloads_are_counted_as_nix_counts_them() {
		let mut log = NoxiLog::default();
		assert!(log.read("plain text").is_none());
		assert!(
			log.read(r#"{"schema_version":2,"kind":"message","text":"x"}"#)
				.is_none()
		);
		read(
			&mut log,
			0,
			r#""kind":"plan","builds":1,"fetches":1,"downloads":0,"download_size":0,"text":"2 builds","details":["a: changed"]"#,
		);
		read(
			&mut log,
			1,
			r#""kind":"activity-started","activity":1,"activity_kind":"build","name":"a-1.0","artifact":"/nix/store/x-a-1.0.drv""#,
		);
		let events = read(
			&mut log,
			2,
			r#""kind":"activity-finished","activity":1,"outcome":"failed","log":null"#,
		);
		let last = events.last().unwrap();
		assert!(
			matches!(last, BuildEvent::Nix(NixLog::Result { report: Report::Progress, fields, .. })
				if *fields == [0, 2, 0, 1].map(Field::Int)),
			"{last:?}"
		);
		assert_eq!(log.end_builds().len(), 3);
		assert!(log.end_builds().is_empty());
	}

	#[test]
	fn a_failed_report_is_classified_like_nixs_errors() {
		let report = serde_json::json!({ "outcome": {
			"message": "build of `crash-2.0` failed",
			"failures": [{
				"kind": "build",
				"name": "crash-2.0",
				"artifact": "/nix/store/00000000000000000000000000000000-crash-2.0.drv",
				"step": "buildPhase",
				"log_tail": ["boom"],
			}],
		}});
		assert_eq!(
			classify(&errors(&report)).unwrap().kind,
			FailureKind::BuildFailed {
				package: "crash-2.0".into()
			}
		);
		let report = serde_json::json!({ "outcome": {
			"message": "evaluation failed",
			"detail": "error:\n       … while evaluating\n\n       error: undefined variable 'jqq'",
			"failures": [],
		}});
		assert_eq!(
			classify(&errors(&report)).unwrap().kind,
			FailureKind::UndefinedVariable { name: "jqq".into() }
		);
	}
}
