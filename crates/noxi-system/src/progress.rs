//! Progress of a system operation: the [event stream] every producer
//! reports into, and the [`Console`] that renders it on standard error as
//! status lines or as one JSON object per line.
//!
//! The evaluator, the store and the builder report through CppNix's logger
//! interface. [`EngineSink`] turns those activities into [`noxi_events`]
//! events: a substitution, a source fetch, or a build with the step it is
//! in. Nothing here reads human-readable text to find out what happened.
//!
//! [event stream]: noxi_events::event

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::Write;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use nix_compat::log::logger::{BuildEnd, LogField, LogSink};
use nix_compat::log::{ActivityType, ResultType, VerbosityLevel};
use noxi_events::event::new_operation_id;
use noxi_events::status::{plural, timed};
use noxi_events::{
	ActivityId, ActivityKind, ActivityOutcome, Emitter, Event, Kind, LogExcerpt, Severity, Sink,
	Styling, Tone, Unit, codes, format_bytes, format_duration, status, style,
};

use crate::rebuild::STACK_SIZE;

/// Lines of each build's output kept for a failure's excerpt.
const TAIL_LINES: usize = 25;
/// How long the console waits for an event before it looks again whether
/// the work has ended.
const TICK: Duration = Duration::from_millis(100);

/// How standard error is rendered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
	/// Status lines and diagnostics for a person.
	#[default]
	Text,
	/// One event object per line.
	Json,
}

/// An activity that failed, with what a diagnostic needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedActivity {
	pub kind: ActivityKind,
	/// A short name, such as `openssl-3.4.1`.
	pub name: String,
	/// The derivation, store path or URL.
	pub artifact: Option<String>,
	/// The step it failed in, such as `buildPhase`.
	pub step: Option<String>,
	pub host: Option<String>,
	pub elapsed: Duration,
	/// The last lines of its output, and the line number of the first.
	pub tail: Vec<String>,
	pub tail_start: usize,
}

impl FailedActivity {
	/// The stable code for this kind of failure.
	pub fn code(&self) -> &'static str {
		match self.kind {
			ActivityKind::Fetch => codes::FETCH_SOURCE,
			ActivityKind::Substitute | ActivityKind::Copy => codes::SUBSTITUTION,
			_ => codes::BUILD,
		}
	}

	/// The tail as an excerpt of the log at `path`.
	pub fn excerpt(&self, path: String) -> Option<LogExcerpt> {
		(!self.tail.is_empty()).then(|| LogExcerpt {
			path,
			line_start: self.tail_start,
			lines: self.tail.clone(),
			highlight: Vec::new(),
		})
	}

	pub fn json(&self) -> serde_json::Value {
		serde_json::json!({
			"kind": self.kind,
			"code": self.code(),
			"name": self.name,
			"artifact": self.artifact,
			"step": self.step,
			"host": self.host,
			"elapsed_ms": u64::try_from(self.elapsed.as_millis()).unwrap_or(u64::MAX),
			"log_tail": self.tail,
		})
	}
}

// The engine's side.

struct ChannelSink(Mutex<Sender<Event>>);

impl Sink for ChannelSink {
	fn emit(&self, event: &Event) {
		let _ = lock(&self.0).send(event.clone());
	}
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
	mutex
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Outcomes of one kind of goal. The worker reports counts of finished
/// goals, and the activity of each goal separately; which of the two comes
/// first differs between builds and substitutions.
#[derive(Default)]
struct Outcomes {
	done: u64,
	failed: u64,
	/// Counted, but no activity has stopped for it yet.
	unclaimed: VecDeque<ActivityOutcome>,
	/// Stopped, but not counted yet.
	pending: VecDeque<ActivityId>,
}

impl Outcomes {
	/// Take the counters of a progress report. Returns the stopped
	/// activities it settles.
	fn count(&mut self, done: u64, failed: u64) -> Vec<(ActivityId, ActivityOutcome)> {
		let new = |now: u64, before: u64| usize::try_from(now.saturating_sub(before)).unwrap_or(0);
		let failures = new(failed, self.failed);
		let successes = new(done, self.done);
		self.done = done;
		self.failed = failed;
		for (outcome, count) in [
			(ActivityOutcome::Failed, failures),
			(ActivityOutcome::Succeeded, successes),
		] {
			self.unclaimed.extend(std::iter::repeat_n(outcome, count));
		}
		let mut settled = Vec::new();
		while !self.pending.is_empty() && !self.unclaimed.is_empty() {
			settled.extend(self.pending.pop_front().zip(self.unclaimed.pop_front()));
		}
		settled
	}
}

#[derive(Default)]
struct EngineState {
	/// Logger activity ids and the event activities they belong to.
	activities: HashMap<u64, (ActivityId, ActivityType)>,
	builds: Option<u64>,
	copies: Option<u64>,
	build_outcomes: Outcomes,
	copy_outcomes: Outcomes,
	/// How the builds of this process ended, which a daemon does not say.
	/// Once one is known, the counters are not needed for builds: they also
	/// count failures that no activity belongs to.
	ended: HashMap<u64, ActivityOutcome>,
	knows_ends: bool,
	/// Derivations that download a source, reported as fetches.
	fetches: BTreeSet<String>,
	/// The derivations of the running builds, and the first that failed.
	derivations: HashMap<ActivityId, String>,
	failed: Option<String>,
	/// Fetches of the evaluator, by the observer's id.
	evaluation_fetches: HashMap<u64, ActivityId>,
}

/// Turns the engine's logger calls into events.
pub struct EngineSink {
	emitter: Arc<Emitter>,
	state: Mutex<EngineState>,
}

/// `/nix/store/HASH-NAME[.drv]` as `NAME`.
pub(crate) fn short_name(path: &str) -> String {
	let base = path.rsplit('/').next().unwrap_or(path);
	let name = match base.split_once('-') {
		Some((hash, name)) if hash.len() == 32 => name,
		_ => base,
	};
	name.strip_suffix(".drv").unwrap_or(name).to_owned()
}

fn text_field(fields: &[LogField], index: usize) -> Option<&str> {
	match fields.get(index) {
		Some(LogField::Str(text)) if !text.is_empty() => Some(text),
		_ => None,
	}
}

fn count_field(fields: &[LogField], index: usize) -> u64 {
	match fields.get(index) {
		Some(LogField::Int(count)) => *count,
		_ => 0,
	}
}

fn plain(text: &str) -> String {
	String::from_utf8_lossy(&nix_compat::log::filter_ansi_escapes(text.as_bytes(), true))
		.into_owned()
}

impl EngineSink {
	pub fn new(emitter: Arc<Emitter>) -> Arc<Self> {
		Arc::new(EngineSink {
			emitter,
			state: Mutex::default(),
		})
	}

	/// Report the builds of these derivations as source fetches.
	pub fn fetch_derivations(&self, derivations: BTreeSet<String>) {
		lock(&self.state).fetches = derivations;
	}

	/// The first derivation whose build failed.
	pub fn failed_derivation(&self) -> Option<String> {
		lock(&self.state).failed.clone()
	}

	fn finish(&self, activity: ActivityId, outcome: ActivityOutcome) {
		let failed = outcome == ActivityOutcome::Failed;
		let mut state = lock(&self.state);
		if let Some(derivation) = state.derivations.remove(&activity)
			&& failed
		{
			state.failed.get_or_insert(derivation);
		}
		drop(state);
		self.emitter.emit(
			if failed {
				Severity::Error
			} else {
				Severity::Info
			},
			None,
			Kind::ActivityFinished {
				activity,
				outcome,
				log: None,
			},
		);
	}

	/// End the activities whose outcome the engine never counted: it
	/// stopped before they completed.
	pub fn settle(&self) {
		let mut state = lock(&self.state);
		let mut open: Vec<ActivityId> = Vec::new();
		open.extend(state.build_outcomes.pending.drain(..));
		open.extend(state.copy_outcomes.pending.drain(..));
		drop(state);
		for activity in open {
			self.finish(activity, ActivityOutcome::Cancelled);
		}
	}
}

impl LogSink for EngineSink {
	fn log(&self, level: VerbosityLevel, message: &str) {
		let severity = match level {
			VerbosityLevel::Error => Severity::Error,
			VerbosityLevel::Warn => Severity::Warning,
			VerbosityLevel::Notice => Severity::Notice,
			VerbosityLevel::Info => Severity::Info,
			_ => Severity::Debug,
		};
		self.emitter.emit(
			severity,
			None,
			Kind::Message {
				text: message.to_owned(),
			},
		);
	}

	fn start_activity(
		&self,
		id: u64,
		level: VerbosityLevel,
		kind: ActivityType,
		text: &str,
		fields: &[LogField],
		parent: u64,
	) {
		let mut state = lock(&self.state);
		let (activity_kind, name, artifact, host) = match kind {
			ActivityType::Build => {
				let drv = text_field(fields, 0).unwrap_or_default().to_owned();
				let kind = if state.fetches.contains(&drv) {
					ActivityKind::Fetch
				} else {
					ActivityKind::Build
				};
				(kind, short_name(&drv), Some(drv), text_field(fields, 1))
			}
			ActivityType::Substitute => {
				let path = text_field(fields, 0).unwrap_or_default().to_owned();
				(
					ActivityKind::Substitute,
					short_name(&path),
					Some(path),
					text_field(fields, 1),
				)
			}
			ActivityType::CopyPath => {
				if let Some(&(activity, _)) = state.activities.get(&parent) {
					// The bytes of the substitution it belongs to.
					state.activities.insert(id, (activity, kind));
					return;
				}
				let path = text_field(fields, 0).unwrap_or_default().to_owned();
				(
					ActivityKind::Copy,
					short_name(&path),
					Some(path),
					text_field(fields, 1),
				)
			}
			ActivityType::Builds => {
				state.builds = Some(id);
				return;
			}
			ActivityType::CopyPaths => {
				state.copies = Some(id);
				return;
			}
			ActivityType::PostBuildHook => (
				ActivityKind::Other,
				"post-build-hook".to_owned(),
				text_field(fields, 0).map(str::to_owned),
				None,
			),
			ActivityType::BuildWaiting => {
				drop(state);
				return self.log(level, text);
			}
			_ => return,
		};
		let activity = self.emitter.activity();
		if kind == ActivityType::Build
			&& let Some(derivation) = &artifact
		{
			state.derivations.insert(activity, derivation.clone());
		}
		state.activities.insert(id, (activity, kind));
		drop(state);
		self.emitter.info(Kind::ActivityStarted {
			activity,
			parent: None,
			activity_kind,
			name,
			artifact,
			host: host.map(str::to_owned),
		});
	}

	fn stop_activity(&self, id: u64) {
		let mut state = lock(&self.state);
		let Some((activity, kind)) = state.activities.remove(&id) else {
			return;
		};
		let outcomes = match kind {
			ActivityType::Build if state.knows_ends => {
				let outcome = state.ended.remove(&id);
				drop(state);
				return self.finish(activity, outcome.unwrap_or(ActivityOutcome::Cancelled));
			}
			ActivityType::Build => &mut state.build_outcomes,
			ActivityType::Substitute => &mut state.copy_outcomes,
			ActivityType::PostBuildHook => {
				drop(state);
				return self.finish(activity, ActivityOutcome::Succeeded);
			}
			_ => return,
		};
		let Some(outcome) = outcomes.unclaimed.pop_front() else {
			outcomes.pending.push_back(activity);
			return;
		};
		drop(state);
		self.finish(activity, outcome);
	}

	fn build_ended(&self, id: u64, end: BuildEnd) {
		let outcome = match end {
			BuildEnd::Succeeded => ActivityOutcome::Succeeded,
			BuildEnd::Failed => ActivityOutcome::Failed,
			BuildEnd::Stopped => ActivityOutcome::Cancelled,
		};
		let mut state = lock(&self.state);
		state.knows_ends = true;
		state.ended.insert(id, outcome);
	}

	fn result(&self, id: u64, kind: ResultType, fields: &[LogField]) {
		let mut state = lock(&self.state);
		if kind == ResultType::Progress && (state.builds == Some(id) || state.copies == Some(id)) {
			if state.builds == Some(id) && state.knows_ends {
				return;
			}
			let outcomes = if state.builds == Some(id) {
				&mut state.build_outcomes
			} else {
				&mut state.copy_outcomes
			};
			let settled = outcomes.count(count_field(fields, 0), count_field(fields, 3));
			drop(state);
			for (activity, outcome) in settled {
				self.finish(activity, outcome);
			}
			return;
		}
		let Some(&(activity, _)) = state.activities.get(&id) else {
			return;
		};
		drop(state);
		match kind {
			ResultType::BuildLogLine | ResultType::PostBuildLogLine => {
				let line = plain(text_field(fields, 0).unwrap_or_default());
				self.emitter
					.emit(Severity::Debug, None, Kind::Output { activity, line });
			}
			ResultType::SetPhase => {
				if let Some(step) = text_field(fields, 0) {
					self.emitter.info(Kind::ActivityStep {
						activity,
						step: step.to_owned(),
					});
				}
			}
			ResultType::Progress => {
				let expected = count_field(fields, 1);
				self.emitter.emit(
					Severity::Debug,
					None,
					Kind::Progress {
						activity,
						done: count_field(fields, 0),
						expected: (expected > 0).then_some(expected),
						unit: Unit::Bytes,
					},
				);
			}
			_ => {}
		}
	}
}

impl noxi_glue::fetch::FetchObserver for EngineSink {
	fn started(&self, id: u64, url: &str) {
		let activity = self.emitter.activity();
		lock(&self.state).evaluation_fetches.insert(id, activity);
		self.emitter.info(Kind::ActivityStarted {
			activity,
			parent: None,
			activity_kind: ActivityKind::Fetch,
			name: url.to_owned(),
			artifact: Some(url.to_owned()),
			host: None,
		});
	}

	fn finished(&self, id: u64, bytes: Option<u64>, error: Option<&str>) {
		let Some(activity) = lock(&self.state).evaluation_fetches.remove(&id) else {
			return;
		};
		if let Some(done) = bytes {
			self.emitter.info(Kind::Progress {
				activity,
				done,
				expected: Some(done),
				unit: Unit::Bytes,
			});
		}
		if let Some(error) = error {
			self.emitter.emit(
				Severity::Debug,
				None,
				Kind::Output {
					activity,
					line: plain(error),
				},
			);
		}
		self.finish(
			activity,
			if error.is_some() {
				ActivityOutcome::Failed
			} else {
				ActivityOutcome::Succeeded
			},
		);
	}

	fn recovered(&self, id: u64, warning: &str) {
		let Some(activity) = lock(&self.state).evaluation_fetches.remove(&id) else {
			return;
		};
		self.finish(activity, ActivityOutcome::Cached);
		self.emitter.emit(
			Severity::Warning,
			None,
			Kind::Message {
				text: format!("warning: {}", plain(warning)),
			},
		);
	}
}

/// Sends everything the engine logs to `sink` until dropped.
pub struct EngineLogging(Arc<EngineSink>);

impl EngineLogging {
	pub fn new(sink: Arc<EngineSink>) -> Self {
		nix_compat::log::logger::set_sink(Some(sink.clone()));
		noxi_glue::fetch::set_fetch_observer(Some(sink.clone()));
		EngineLogging(sink)
	}
}

impl Drop for EngineLogging {
	fn drop(&mut self) {
		nix_compat::log::logger::set_sink(None);
		noxi_glue::fetch::set_fetch_observer(None);
		self.0.settle();
	}
}

// The terminal's side.

struct Running {
	kind: ActivityKind,
	name: String,
	artifact: Option<String>,
	host: Option<String>,
	started: Instant,
	step: Option<String>,
	bytes: u64,
	lines: usize,
	tail: VecDeque<String>,
}

#[derive(Default)]
struct Substituted {
	paths: usize,
	bytes: u64,
	hosts: BTreeSet<String>,
	since: Option<Instant>,
}

/// Renders an operation on standard error and collects what failed.
pub struct Console<'a> {
	err: &'a mut dyn Write,
	pub styling: Styling,
	format: Format,
	/// Keep one status line at the bottom of a terminal.
	live: bool,
	/// Print the builds' own output.
	build_logs: bool,
	emitter: Arc<Emitter>,
	events: Receiver<Event>,
	running: BTreeMap<ActivityId, Running>,
	substituted: Substituted,
	/// Builds expected and finished in this operation.
	expected_builds: usize,
	plan: Option<serde_json::Value>,
	/// The derivations that are finished. One that is built on another
	/// machine has an activity here and one there.
	finished_builds: BTreeSet<String>,
	failures: Vec<FailedActivity>,
	/// What the last source fetch failed with, if it did.
	last_fetch_error: Option<String>,
	/// The live status line is on the screen.
	area: Option<String>,
	phase: Option<&'static str>,
	phase_started: Instant,
	/// The diagnostics span of the phase that is running.
	phase_span: Option<noxi_telemetry::diag::Span>,
}

impl<'a> Console<'a> {
	pub fn new(err: &'a mut dyn Write, styling: Styling, format: Format) -> Self {
		let (sender, events) = channel();
		Console {
			err,
			styling,
			format,
			live: false,
			build_logs: false,
			emitter: Arc::new(Emitter::new(
				new_operation_id(),
				Arc::new(ChannelSink(Mutex::new(sender))),
			)),
			events,
			running: BTreeMap::new(),
			substituted: Substituted::default(),
			expected_builds: 0,
			plan: None,
			finished_builds: BTreeSet::new(),
			failures: Vec::new(),
			last_fetch_error: None,
			area: None,
			phase: None,
			phase_started: Instant::now(),
			phase_span: None,
		}
	}

	/// Show a live status line, for a terminal.
	pub fn live(mut self, live: bool) -> Self {
		self.live = live && self.format == Format::Text;
		self
	}

	pub fn build_logs(mut self, show: bool) -> Self {
		self.build_logs = show;
		self
	}

	pub fn format(&self) -> Format {
		self.format
	}

	pub fn emitter(&self) -> Arc<Emitter> {
		self.emitter.clone()
	}

	/// Whether `error` is the failure of the last source fetch, rather than
	/// something that happened after a fetch that failed.
	pub fn is_fetch_error(&self, error: &str) -> bool {
		self.last_fetch_error
			.as_deref()
			.is_some_and(|fetch| !fetch.is_empty() && error.contains(fetch))
	}

	/// The expected work, once it is known.
	pub fn plan(&self) -> Option<&serde_json::Value> {
		self.plan.as_ref()
	}

	/// What failed so far, in order.
	pub fn failures(&self) -> &[FailedActivity] {
		&self.failures
	}

	fn clear(&mut self) {
		if self.area.take().is_some() {
			let _ = self.err.write_all(b"\r\x1b[K");
		}
	}

	fn draw(&mut self) {
		if !self.live {
			return;
		}
		let names: Vec<String> = self
			.running
			.values()
			.map(|running| match &running.step {
				Some(step) => format!("{} ({step})", running.name),
				None => running.name.clone(),
			})
			.collect();
		if names.is_empty() {
			return self.clear();
		}
		let counts = if self.expected_builds > 0 {
			format!("[{}/{}] ", self.finished_builds.len(), self.expected_builds)
		} else {
			String::new()
		};
		let mut text: String = format!("{counts}{}", names.join(", "));
		let room = self.styling.width.saturating_sub(14);
		if text.chars().count() > room {
			text = text.chars().take(room.saturating_sub(3)).collect();
			text.push_str("...");
		}
		if self.area.as_deref() == Some(&text) {
			return;
		}
		self.clear();
		let verb = self
			.styling
			.paint(style::VERB, &format!("{:>12}", "Running"));
		let _ = write!(self.err, "{verb} {text}");
		let _ = self.err.flush();
		self.area = Some(text);
	}

	/// Write text that belongs to the terminal rendering only.
	pub fn text(&mut self, text: &str) {
		self.drain();
		if self.format == Format::Text {
			self.clear();
			let _ = self.err.write_all(text.as_bytes());
		}
	}

	/// A status line that begins `phase`.
	pub fn begin(&mut self, phase: &'static str, verb: &str, text: impl AsRef<str>) {
		self.line(phase, verb, text.as_ref(), false);
	}

	/// A status line that ends `phase`, saying what it produced.
	pub fn end(&mut self, phase: &'static str, verb: &str, text: impl AsRef<str>) {
		self.line(phase, verb, text.as_ref(), true);
	}

	fn line(&mut self, phase: &'static str, verb: &str, text: &str, finished: bool) {
		self.drain();
		self.phase = (!finished).then_some(phase);
		self.phase_started = Instant::now();
		if finished {
			self.phase_span = None;
		} else if noxi_telemetry::diag::enabled() {
			// The old phase ends before the new one starts.
			self.phase_span = None;
			self.phase_span = Some(noxi_telemetry::diag::span(&format!(
				"noxi.system.phase.{phase}"
			)));
		}
		match self.format {
			Format::Text => {
				self.summarize_substitutions();
				self.clear();
				let _ = status(self.err, &self.styling, verb, Tone::Progress, text);
			}
			Format::Json => {
				let (phase, text) = (phase.to_owned(), text.to_owned());
				self.emitter.info(if finished {
					Kind::PhaseFinished { phase, text }
				} else {
					Kind::PhaseStarted { phase, text }
				});
				self.drain();
			}
		}
	}

	/// The phase that began and has not ended.
	pub fn phase(&self) -> Option<&'static str> {
		self.phase
	}

	/// A one-line `warning:` or `note:`.
	pub fn notice(&mut self, warning: bool, text: &str) {
		self.drain();
		match self.format {
			Format::Text => {
				self.clear();
				let (style, label) = if warning {
					(style::WARNING, "warning")
				} else {
					(style::NOTE, "note")
				};
				let _ = writeln!(self.err, "{}: {text}", self.styling.paint(style, label));
			}
			Format::Json => {
				self.emitter.emit(
					if warning {
						Severity::Warning
					} else {
						Severity::Notice
					},
					None,
					Kind::Message {
						text: text.to_owned(),
					},
				);
				self.drain();
			}
		}
	}

	/// A diagnostic, with the phase it stopped in.
	pub fn diagnostic(&mut self, diagnostic: &noxi_events::Diagnostic, phase: Option<&str>) {
		self.drain();
		match self.format {
			Format::Text => {
				self.clear();
				let _ = self
					.err
					.write_all(diagnostic.render(&self.styling).as_bytes());
			}
			Format::Json => {
				self.emitter.emit(
					match diagnostic.level {
						noxi_events::DiagnosticLevel::Error => Severity::Error,
						noxi_events::DiagnosticLevel::Warning => Severity::Warning,
					},
					diagnostic.code,
					Kind::Diagnostic {
						title: diagnostic.title.clone(),
						phase: phase.map(str::to_owned),
						notes: diagnostic.notes.clone(),
						help: diagnostic
							.help
							.iter()
							.map(|help| help.message.clone())
							.collect(),
					},
				);
				self.drain();
			}
		}
	}

	/// The closing status line, `Finished switch in 2.81s`.
	pub fn close(
		&mut self,
		verb: &str,
		tone: Tone,
		subject: &str,
		preposition: &str,
		elapsed: Duration,
	) {
		self.drain();
		self.clear();
		if self.format == Format::Text {
			let _ = timed(
				self.err,
				&self.styling,
				verb,
				tone,
				subject,
				preposition,
				elapsed,
			);
		}
	}

	/// Run `work` on a thread with the evaluator's stack, rendering its
	/// events until it ends.
	pub fn run<T: Send + 'static>(
		&mut self,
		work: impl FnOnce(Arc<Emitter>) -> T + Send + 'static,
	) -> Result<T, String> {
		let emitter = self.emitter();
		let thread = std::thread::Builder::new()
			.stack_size(STACK_SIZE)
			.spawn(move || work(emitter))
			.map_err(|e| format!("cannot start a thread: {e}"))?;
		loop {
			match self.events.recv_timeout(TICK) {
				Ok(event) => self.handle(event),
				Err(RecvTimeoutError::Timeout) if !thread.is_finished() => self.draw(),
				Err(_) => break,
			}
		}
		self.drain();
		self.clear();
		thread
			.join()
			.map_err(|_| "the engine thread panicked".to_owned())
	}

	/// Render the events received so far.
	pub fn drain(&mut self) {
		while let Ok(event) = self.events.try_recv() {
			self.handle(event);
		}
	}

	/// Say how much came from the caches since the last time.
	pub fn summarize_substitutions(&mut self) {
		let done = std::mem::take(&mut self.substituted);
		if done.paths == 0 || self.format == Format::Json {
			return;
		}
		let hosts: Vec<String> = done.hosts.into_iter().collect();
		let elapsed = done.since.map_or(Duration::ZERO, |since| since.elapsed());
		let text = format!(
			"{} from {} ({} in {})",
			plural(done.paths, "path", "paths"),
			hosts.join(", "),
			format_bytes(done.bytes),
			format_duration(elapsed)
		);
		self.clear();
		let _ = status(
			self.err,
			&self.styling,
			"Substituted",
			Tone::Progress,
			&text,
		);
	}

	fn status_line(&mut self, verb: &str, tone: Tone, text: &str) {
		if self.format == Format::Text {
			self.clear();
			let _ = status(self.err, &self.styling, verb, tone, text);
		}
	}

	fn handle(&mut self, mut event: Event) {
		if self.format == Format::Json
			&& let Kind::Message { text } = &mut event.kind
		{
			*text = plain(text);
		}
		self.track(&event);
		if self.format == Format::Json
			&& let Ok(mut line) = serde_json::to_vec(&event)
		{
			line.push(b'\n');
			let _ = self.err.write_all(&line);
			let _ = self.err.flush();
		}
		self.draw();
	}

	/// Follow the activity an event belongs to, and print its status line.
	fn track(&mut self, event: &Event) {
		match &event.kind {
			Kind::ActivityStarted {
				activity,
				activity_kind,
				name,
				artifact,
				host,
				..
			} => {
				let verb = match activity_kind {
					ActivityKind::Build => Some("Building"),
					ActivityKind::Fetch => Some("Fetching"),
					_ => None,
				};
				if *activity_kind == ActivityKind::Substitute {
					self.substituted.since.get_or_insert_with(Instant::now);
				}
				if let Some(verb) = verb {
					self.summarize_substitutions();
					let on = host
						.as_ref()
						.map_or_else(String::new, |host| format!(" on {host}"));
					self.status_line(verb, Tone::Progress, &format!("{name}{on}"));
				}
				self.running.insert(
					*activity,
					Running {
						kind: *activity_kind,
						name: name.clone(),
						artifact: artifact.clone(),
						host: host.clone(),
						started: Instant::now(),
						step: None,
						bytes: 0,
						lines: 0,
						tail: VecDeque::new(),
					},
				);
			}
			Kind::ActivityStep { activity, step } => {
				if let Some(running) = self.running.get_mut(activity) {
					running.step = Some(step.clone());
					// stdenv announces a phase with a line of its log.
					running.lines += 1;
				}
			}
			Kind::Progress { activity, done, .. } => {
				if let Some(running) = self.running.get_mut(activity) {
					running.bytes = *done;
				}
			}
			Kind::Output { activity, line } => {
				let Some(running) = self.running.get_mut(activity) else {
					return;
				};
				running.lines += 1;
				if running.tail.len() == TAIL_LINES {
					running.tail.pop_front();
				}
				running.tail.push_back(line.clone());
				if running.kind == ActivityKind::Activation {
					let line = format!("{line}\n");
					if self.format == Format::Text {
						self.clear();
						let _ = self.err.write_all(line.as_bytes());
					}
				} else if self.build_logs && self.format == Format::Text {
					let prefix = running.name.clone();
					self.clear();
					let _ = writeln!(self.err, "{prefix}> {line}");
				}
			}
			Kind::ActivityFinished {
				activity, outcome, ..
			} => self.finished(*activity, *outcome),
			Kind::PhaseFinished { phase, text } if phase == "evaluate" => {
				let elapsed = self.phase_started.elapsed();
				self.status_line(
					"Evaluated",
					Tone::Progress,
					&format!("{text} in {}", format_duration(elapsed)),
				);
			}
			Kind::Plan {
				builds,
				fetches,
				text,
				details,
				..
			} => {
				self.expected_builds = builds + fetches;
				let mut text = text.clone();
				for line in details {
					text.push('\n');
					text.push_str(line);
				}
				self.status_line("Planned", Tone::Progress, &text);
				self.plan = serde_json::to_value(&event.kind).ok();
				if let Some(plan) = self.plan.as_mut().and_then(|plan| plan.as_object_mut()) {
					plan.remove("kind");
					plan.remove("details");
				}
			}
			Kind::Message { text } if self.format == Format::Text => {
				// The store's chatter below the default verbosity.
				if event.severity >= Severity::Info {
					self.clear();
					let text = if self.styling.color {
						text.clone()
					} else {
						plain(text)
					};
					let _ = writeln!(self.err, "{text}");
				}
			}
			_ => {}
		}
	}

	fn finished(&mut self, activity: ActivityId, outcome: ActivityOutcome) {
		let Some(running) = self.running.remove(&activity) else {
			return;
		};
		let elapsed = running.started.elapsed();
		if running.kind == ActivityKind::Fetch {
			self.last_fetch_error = (outcome == ActivityOutcome::Failed)
				.then(|| running.tail.back().cloned().unwrap_or_default());
		}
		let built = matches!(running.kind, ActivityKind::Build);
		let derivation = running
			.artifact
			.as_ref()
			.is_some_and(|artifact| artifact.ends_with(".drv"));
		let mut again = false;
		if let Some(artifact) = running.artifact.as_ref().filter(|_| derivation)
			&& outcome == ActivityOutcome::Succeeded
		{
			again = !self.finished_builds.insert(artifact.clone());
		}
		match outcome {
			ActivityOutcome::Succeeded | ActivityOutcome::Cached => {
				if running.kind == ActivityKind::Substitute {
					self.substituted.paths += 1;
					self.substituted.bytes += running.bytes;
					self.substituted.hosts.extend(running.host);
				} else if built && !again {
					let count = if self.expected_builds > 0 {
						format!(" [{}/{}]", self.finished_builds.len(), self.expected_builds)
					} else {
						String::new()
					};
					self.status_line(
						"Completed",
						Tone::Progress,
						&format!("{} in {}{count}", running.name, format_duration(elapsed)),
					);
				}
			}
			ActivityOutcome::Failed => {
				if running.kind != ActivityKind::Activation {
					let step = running
						.step
						.as_ref()
						.map_or_else(String::new, |step| format!(" in {step}"));
					self.status_line(
						"Failed",
						Tone::Failure,
						&format!("{}{step} after {}", running.name, format_duration(elapsed)),
					);
				}
				let failed = FailedActivity {
					kind: running.kind,
					name: running.name,
					artifact: running.artifact,
					step: running.step,
					host: running.host,
					elapsed,
					tail_start: running.lines - running.tail.len() + 1,
					tail: running.tail.into(),
				};
				// A build on another machine has an activity here and one
				// there. They are one failure, and either has the log.
				let same = self.failures.iter_mut().find(|other| {
					derivation && other.kind == failed.kind && other.artifact == failed.artifact
				});
				match same {
					Some(other) => {
						let (more, less) = if other.tail.is_empty() {
							(failed, &*other)
						} else {
							(other.clone(), &failed)
						};
						*other = FailedActivity {
							step: more.step.clone().or_else(|| less.step.clone()),
							host: more.host.clone().or_else(|| less.host.clone()),
							elapsed: more.elapsed.max(less.elapsed),
							..more
						};
					}
					None => self.failures.push(failed),
				}
			}
			ActivityOutcome::Cancelled => {}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const DRV: &str = "/nix/store/00000000000000000000000000000000-hello-2.12.drv";

	fn build(sink: &EngineSink, id: u64, drv: &str) {
		sink.start_activity(
			id,
			VerbosityLevel::Info,
			ActivityType::Build,
			"building",
			&[drv.into(), "".into(), 1.into(), 1.into()],
			0,
		);
	}

	fn progress(sink: &EngineSink, id: u64, done: u64, failed: u64) {
		sink.result(
			id,
			ResultType::Progress,
			&[done.into(), 2.into(), 0.into(), failed.into()],
		);
	}

	#[test]
	fn a_build_on_another_machine_is_one_build() {
		let mut err = Vec::new();
		let mut console = Console::new(&mut err, Styling::PLAIN, Format::Text);
		let sink = EngineSink::new(console.emitter());
		let other = DRV.replace("hello", "other");
		// The inner activity has the log, and either can end first.
		for (id, drv, outer_first) in [(10, DRV, false), (20, other.as_str(), true)] {
			build(&sink, id, drv);
			build(&sink, id + 1, drv);
			sink.result(id + 1, ResultType::BuildLogLine, &["broken".into()]);
			let ends = if outer_first {
				[id, id + 1]
			} else {
				[id + 1, id]
			};
			for id in ends {
				sink.build_ended(id, BuildEnd::Failed);
				sink.stop_activity(id);
			}
		}
		let good = DRV.replace("hello", "good");
		for id in [30, 31] {
			build(&sink, id, &good);
			sink.build_ended(id, BuildEnd::Succeeded);
			sink.stop_activity(id);
		}
		console.drain();
		let failures: Vec<_> = console
			.failures()
			.iter()
			.map(|failure| (failure.name.as_str(), failure.tail.join(" ")))
			.collect();
		let broken = "broken".to_owned();
		assert_eq!(
			failures,
			[("hello-2.12", broken.clone()), ("other-2.12", broken)]
		);
		assert_eq!(console.finished_builds.len(), 1);
		drop(console);
		let shown = String::from_utf8(err).unwrap();
		assert_eq!(shown.matches("Completed").count(), 1, "{shown}");
	}

	/// A build's outcome comes from the worker's counters, which change
	/// before the build's activity stops; a substitution's change after.
	#[test]
	fn outcomes_follow_the_workers_counters() {
		let mut err = Vec::new();
		let mut console = Console::new(&mut err, Styling::PLAIN, Format::Text);
		let sink = EngineSink::new(console.emitter());
		sink.start_activity(1, VerbosityLevel::Error, ActivityType::Builds, "", &[], 0);
		sink.start_activity(
			2,
			VerbosityLevel::Error,
			ActivityType::CopyPaths,
			"",
			&[],
			0,
		);
		let path = "/nix/store/00000000000000000000000000000001-glibc-2.42";
		sink.start_activity(
			3,
			VerbosityLevel::Error,
			ActivityType::Substitute,
			"",
			&[path.into(), "https://cache.example".into()],
			0,
		);
		sink.start_activity(
			4,
			VerbosityLevel::Info,
			ActivityType::CopyPath,
			"copying",
			&[path.into(), "https://cache.example".into(), "auto".into()],
			3,
		);
		sink.result(4, ResultType::Progress, &[2048.into(), 2048.into()]);
		sink.stop_activity(4);
		sink.stop_activity(3);
		progress(&sink, 2, 1, 0);
		build(&sink, 5, DRV);
		sink.result(5, ResultType::SetPhase, &["buildPhase".into()]);
		sink.result(
			5,
			ResultType::BuildLogLine,
			&["\u{1b}[31mboom\u{1b}[0m".into()],
		);
		progress(&sink, 1, 0, 1);
		sink.stop_activity(5);
		console.drain();
		let failures = console.failures().to_vec();
		assert_eq!(failures.len(), 1);
		assert_eq!(failures[0].name, "hello-2.12");
		assert_eq!(failures[0].step.as_deref(), Some("buildPhase"));
		assert_eq!(failures[0].tail, ["boom"]);
		assert_eq!(failures[0].tail_start, 2);
		assert_eq!(failures[0].code(), codes::BUILD);
		let err = String::from_utf8(err).unwrap();
		assert!(
			err.contains(" Substituted 1 path from https://cache.example (2.0 KiB in "),
			"{err}"
		);
		assert!(err.contains("    Building hello-2.12\n"), "{err}");
		assert!(
			err.contains("      Failed hello-2.12 in buildPhase after "),
			"{err}"
		);
	}

	#[test]
	fn a_stopped_build_is_not_the_one_that_failed() {
		let other = "/nix/store/00000000000000000000000000000002-other-1.0.drv";
		let third = "/nix/store/00000000000000000000000000000003-third-1.0.drv";
		// The one that failed stops first, or last; and before either, one
		// that never started was counted as failed.
		for order in [[2, 3], [3, 2]] {
			let mut err = Vec::new();
			let mut console = Console::new(&mut err, Styling::PLAIN, Format::Text);
			let sink = EngineSink::new(console.emitter());
			sink.start_activity(1, VerbosityLevel::Error, ActivityType::Builds, "", &[], 0);
			build(&sink, 2, DRV);
			build(&sink, 3, other);
			build(&sink, 4, third);
			progress(&sink, 1, 0, 1);
			for id in order {
				let failed = id == 2;
				sink.build_ended(
					id,
					if failed {
						BuildEnd::Failed
					} else {
						BuildEnd::Stopped
					},
				);
				progress(&sink, 1, 0, 1 + u64::from(failed));
				sink.stop_activity(id);
			}
			sink.stop_activity(4);
			assert_eq!(sink.failed_derivation().as_deref(), Some(DRV));
			console.drain();
			let failures = console.failures();
			assert_eq!(failures.len(), 1, "{order:?}");
			assert_eq!(failures[0].name, "hello-2.12");
		}
	}

	#[test]
	fn json_events_are_one_object_per_line() {
		let mut err = Vec::new();
		let mut console = Console::new(&mut err, Styling::PLAIN, Format::Json);
		let sink = EngineSink::new(console.emitter());
		sink.fetch_derivations(BTreeSet::from([DRV.to_owned()]));
		console.begin("build", "Building", "x");
		sink.start_activity(1, VerbosityLevel::Error, ActivityType::Builds, "", &[], 0);
		build(&sink, 2, DRV);
		progress(&sink, 1, 1, 0);
		sink.stop_activity(2);
		console.end("build", "Built", "y");
		let text = String::from_utf8(err).unwrap();
		let events: Vec<serde_json::Value> = text
			.lines()
			.map(|line| serde_json::from_str(line).unwrap())
			.collect();
		let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
		assert_eq!(
			kinds,
			[
				"phase-started",
				"activity-started",
				"activity-finished",
				"phase-finished"
			]
		);
		assert_eq!(events[1]["activity_kind"], "fetch");
		assert_eq!(events[2]["outcome"], "succeeded");
		let sequence: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
		assert_eq!(sequence, [0, 1, 2, 3]);
	}
}
