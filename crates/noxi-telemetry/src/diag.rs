//! Diagnostics for the user's own OpenTelemetry endpoint.
//!
//! Off unless `NOXI_OTEL=1` or a telemetry file turns it on. Everything is
//! kept in memory and sent once by [`finish`], with a short deadline. No
//! threads are started, so a process may still `fork` afterwards.
//!
//! Names and attribute values are `&'static str`, so paths, URLs, arguments
//! and error text cannot be recorded by accident. The one exception is
//! [`Span::artifact`], which records nothing without the names opt-in.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::consent::{self, Consent};
use crate::otlp::{self, Any, Attributes, Msg, Val};

const MAX_SPANS: usize = 2048;
const MAX_EVENTS: usize = 512;
const MAX_SERIES: usize = 2000;
const BOUNDS: [f64; 7] = [0.01, 0.1, 1.0, 10.0, 60.0, 300.0, 1800.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
	Internal = 1,
	Server = 2,
	Client = 3,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Signal {
	Traces,
	Metrics,
	Logs,
}

impl Signal {
	const ALL: [Self; 3] = [Self::Traces, Self::Metrics, Self::Logs];

	fn name(self) -> &'static str {
		match self {
			Self::Traces => "TRACES",
			Self::Metrics => "METRICS",
			Self::Logs => "LOGS",
		}
	}

	fn path(self) -> &'static str {
		match self {
			Self::Traces => "v1/traces",
			Self::Metrics => "v1/metrics",
			Self::Logs => "v1/logs",
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
	Protobuf,
	Json,
}

#[derive(Debug, Clone, PartialEq)]
enum Target {
	Otlp {
		url: String,
		protocol: Protocol,
		headers: Vec<(String, String)>,
		timeout: Duration,
	},
	Console(String),
	Off(String),
}

struct Settings {
	names: bool,
	/// Traces, metrics, logs.
	targets: [Target; 3],
	budget: Duration,
	resource: Attributes,
}

struct SpanData {
	id: u64,
	parent: u64,
	name: String,
	kind: Kind,
	start: u64,
	end: u64,
	attributes: Attributes,
	failed: bool,
}

struct Event {
	time: u64,
	name: &'static str,
	error: bool,
	span: u64,
	attributes: Attributes,
}

#[derive(Default)]
struct Histogram {
	count: u64,
	sum: f64,
	buckets: [u64; BOUNDS.len() + 1],
}

type Series = (&'static str, Vec<(&'static str, &'static str)>);

#[derive(Default)]
struct State {
	open: HashMap<u64, SpanData>,
	spans: Vec<SpanData>,
	events: Vec<Event>,
	counters: BTreeMap<Series, i64>,
	histograms: BTreeMap<Series, Histogram>,
	root: u64,
	next: u64,
	dropped: i64,
}

struct Recorder {
	settings: Settings,
	trace_id: [u8; 16],
	/// The span of the caller, from `TRACEPARENT`.
	remote_parent: u64,
	started: u64,
	state: Mutex<State>,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static RECORDER: Mutex<Option<Arc<Recorder>>> = Mutex::new(None);

thread_local! {
	static STACK: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |elapsed| {
			u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
		})
}

fn recorder() -> Option<Arc<Recorder>> {
	if !ENABLED.load(Ordering::Relaxed) {
		return None;
	}
	RECORDER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

impl Recorder {
	fn state(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(|e| e.into_inner())
	}
}

pub fn enabled() -> bool {
	ENABLED.load(Ordering::Relaxed)
}

fn random<const N: usize>() -> [u8; N] {
	let mut bytes = [0; N];
	let read = fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut bytes));
	if read.is_err() {
		let seed = now() ^ u64::from(std::process::id()) << 32;
		for (byte, value) in bytes.iter_mut().zip(seed.to_le_bytes().into_iter().cycle()) {
			*byte = value | 1;
		}
	}
	bytes
}

fn parse_traceparent(value: &str) -> Option<([u8; 16], u64)> {
	let mut parts = value.split('-');
	let (version, trace, span) = (parts.next()?, parts.next()?, parts.next()?);
	let hex = |text: &str, length: usize| {
		text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
	};
	if !hex(version, 2) || version == "ff" || !hex(trace, 32) || !hex(span, 16) {
		return None;
	}
	let trace = u128::from_str_radix(trace, 16).ok().filter(|id| *id != 0)?;
	let span = u64::from_str_radix(span, 16).ok().filter(|id| *id != 0)?;
	Some((trace.to_be_bytes(), span))
}

fn percent_decode(text: &str) -> String {
	let bytes = text.as_bytes();
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		let escaped = (bytes[i] == b'%')
			.then(|| text.get(i + 1..i + 3))
			.flatten()
			.and_then(|hex| u8::from_str_radix(hex, 16).ok());
		match escaped {
			Some(byte) => {
				out.push(byte);
				i += 3;
			}
			None => {
				out.push(bytes[i]);
				i += 1;
			}
		}
	}
	String::from_utf8_lossy(&out).into_owned()
}

fn pairs(text: &str) -> impl Iterator<Item = (String, String)> + '_ {
	text.split(',').filter_map(|pair| {
		let (key, value) = pair.split_once('=')?;
		let key = key.trim();
		(!key.is_empty()).then(|| (key.to_owned(), percent_decode(value.trim())))
	})
}

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

fn env(name: &str) -> Option<String> {
	std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn target(signal: Signal, endpoint: Option<&str>, env: Env<'_>) -> Target {
	match env(&format!("OTEL_{}_EXPORTER", signal.name())).as_deref() {
		None | Some("otlp") => {}
		Some("console") => {
			return match env("NOXI_OTEL_CONSOLE_FILE") {
				Some(path) => Target::Console(path),
				None => Target::Off("console needs NOXI_OTEL_CONSOLE_FILE".into()),
			};
		}
		Some("none") => return Target::Off("none".into()),
		Some(other) => return Target::Off(format!("unsupported exporter '{other}'")),
	}
	let option = |name: &str| {
		env(&format!("OTEL_EXPORTER_OTLP_{}_{name}", signal.name()))
			.or_else(|| env(&format!("OTEL_EXPORTER_OTLP_{name}")))
	};
	let protocol = match option("PROTOCOL").as_deref() {
		None | Some("http/protobuf") => Protocol::Protobuf,
		Some("http/json") => Protocol::Json,
		Some(other) => return Target::Off(format!("unsupported protocol '{other}'")),
	};
	// A signal's own endpoint is used as it is; a general one gets the path.
	let url = env(&format!("OTEL_EXPORTER_OTLP_{}_ENDPOINT", signal.name())).unwrap_or_else(|| {
		let base = env("OTEL_EXPORTER_OTLP_ENDPOINT")
			.or_else(|| endpoint.map(str::to_owned))
			.unwrap_or_else(|| "http://localhost:4318".to_owned());
		format!("{}/{}", base.trim_end_matches('/'), signal.path())
	});
	if !(url.starts_with("http://") || url.starts_with("https://")) {
		return Target::Off("the endpoint is not an HTTP URL".into());
	}
	Target::Otlp {
		url,
		protocol,
		headers: option("HEADERS").map_or_else(Vec::new, |headers| pairs(&headers).collect()),
		timeout: Duration::from_millis(
			option("TIMEOUT")
				.and_then(|ms| ms.parse().ok())
				.unwrap_or(10_000),
		),
	}
}

fn os_type() -> &'static str {
	if cfg!(target_os = "macos") {
		"darwin"
	} else {
		"linux"
	}
}

fn arch() -> &'static str {
	match std::env::consts::ARCH {
		"x86_64" => "amd64",
		"aarch64" => "arm64",
		other => other,
	}
}

fn resource(service: &str, env: Env<'_>) -> Attributes {
	let mut resource = BTreeMap::<String, Any>::new();
	let mut set = |key: &str, value: &str| {
		resource.insert(key.to_owned(), Any::Str(value.to_owned()));
	};
	set("service.name", service);
	set("service.namespace", "noxios");
	set("service.version", crate::usage::release());
	set(
		"service.instance.id",
		&random::<16>()
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect::<String>(),
	);
	set("os.type", os_type());
	set("host.arch", arch());
	for (key, value) in pairs(&env("OTEL_RESOURCE_ATTRIBUTES").unwrap_or_default()) {
		set(&key, &value);
	}
	if let Some(name) = env("OTEL_SERVICE_NAME") {
		set("service.name", &name);
	}
	resource.insert(
		"process.pid".to_owned(),
		Any::Int(i64::from(std::process::id())),
	);
	resource.into_iter().collect()
}

/// The settings in effect, or `None` when diagnostics are off.
fn settings(
	service: &str,
	user: &Consent,
	system: Option<&Consent>,
	root: bool,
	env: Env<'_>,
) -> Option<Settings> {
	// A process in a build has no home; only the derivation may turn it on.
	let in_build = env("HOME").as_deref() == Some("/homeless-shelter");
	let system = system.filter(|system| root || (system.all_users && !in_build));
	let configured = user.diagnostics || system.is_some_and(|system| system.diagnostics);
	let on = match env("NOXI_OTEL").as_deref() {
		Some("1") => true,
		Some("0") => false,
		_ => configured,
	};
	if !on || env("OTEL_SDK_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
		return None;
	}
	let endpoint = user
		.endpoint
		.as_deref()
		.or_else(|| system.and_then(|system| system.endpoint.as_deref()));
	Some(Settings {
		names: env("NOXI_OTEL_INCLUDE_NAMES").as_deref() == Some("1")
			|| user.diagnostics_names
			|| system.is_some_and(|system| system.diagnostics_names),
		targets: Signal::ALL.map(|signal| target(signal, endpoint, env)),
		budget: Duration::from_millis(
			env("NOXI_OTEL_FLUSH_TIMEOUT_MS")
				.and_then(|ms| ms.parse().ok())
				.unwrap_or(250),
		),
		resource: resource(service, env),
	})
}

fn current_settings(service: &str) -> Option<Settings> {
	let root = consent::euid() == 0;
	settings(
		service,
		&consent::load(),
		consent::system().as_ref(),
		root,
		&env,
	)
}

fn install(settings: Settings) {
	let parent = env("TRACEPARENT").and_then(|value| parse_traceparent(&value));
	let (trace_id, remote_parent) = parent.unwrap_or_else(|| (random(), 0));
	let recorder = Recorder {
		settings,
		trace_id,
		remote_parent,
		started: now(),
		state: Mutex::new(State {
			next: u64::from_le_bytes(random()) | 1,
			..State::default()
		}),
	};
	*RECORDER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(recorder));
	ENABLED.store(true, Ordering::Relaxed);
}

/// Start recording if diagnostics are on. Calling it again keeps the first.
pub fn init(service: &str) {
	if enabled() {
		return;
	}
	if let Some(settings) = current_settings(service) {
		install(settings);
	}
}

/// Drop what was recorded and record nothing more, as a process that forks
/// workers does.
pub fn disable() {
	ENABLED.store(false, Ordering::Relaxed);
	RECORDER.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// A new recording for a forked worker.
pub fn init_forked(service: &str) {
	disable();
	STACK.with(|stack| stack.borrow_mut().clear());
	init(service);
}

/// The `traceparent` of the current span, for noxi's own helper programs.
pub fn traceparent() -> Option<String> {
	let recorder = recorder()?;
	let span = current(&recorder.state());
	if span == 0 {
		return None;
	}
	let trace: String = recorder
		.trace_id
		.iter()
		.map(|b| format!("{b:02x}"))
		.collect();
	Some(format!("00-{trace}-{span:016x}-01"))
}

fn current(state: &State) -> u64 {
	STACK
		.with(|stack| stack.borrow().last().copied())
		.unwrap_or(state.root)
}

/// A span that ends when dropped. It does nothing while diagnostics are off.
#[must_use]
pub struct Span(u64);

pub fn span(name: &str) -> Span {
	span_of(name, Kind::Internal)
}

pub fn span_of(name: &str, kind: Kind) -> Span {
	start(name, kind, true)
}

/// A span that is kept across `await` points or threads, so it never becomes
/// the parent of another one.
pub fn detached(name: &str) -> Span {
	start(name, Kind::Internal, false)
}

fn start(name: &str, kind: Kind, entered: bool) -> Span {
	let Some(recorder) = recorder() else {
		return Span(0);
	};
	let mut state = recorder.state();
	if state.open.len() + state.spans.len() >= MAX_SPANS {
		state.dropped += 1;
		return Span(0);
	}
	let id = state.next;
	state.next = state.next.wrapping_add(1).max(1);
	let mut parent = current(&state);
	if entered && state.root == 0 {
		state.root = id;
		parent = recorder.remote_parent;
	}
	state.open.insert(
		id,
		SpanData {
			id,
			parent,
			name: name.to_owned(),
			kind,
			start: now(),
			end: 0,
			attributes: Vec::new(),
			failed: false,
		},
	);
	if entered {
		STACK.with(|stack| stack.borrow_mut().push(id));
	}
	Span(id)
}

impl Span {
	fn edit(&self, change: impl FnOnce(&mut SpanData, bool)) {
		if self.0 == 0 {
			return;
		}
		if let Some(recorder) = recorder()
			&& let Some(span) = recorder.state().open.get_mut(&self.0)
		{
			change(span, recorder.settings.names);
		}
	}

	fn attribute(&self, key: &str, value: Any) {
		self.edit(|span, _| {
			span.attributes.retain(|(existing, _)| existing != key);
			span.attributes.push((key.to_owned(), value));
		});
	}

	pub fn str(&self, key: &str, value: &'static str) {
		self.attribute(key, Any::Str(value.to_owned()));
	}

	pub fn int(&self, key: &str, value: u64) {
		self.attribute(key, Any::Int(i64::try_from(value).unwrap_or(i64::MAX)));
	}

	pub fn flag(&self, key: &str, value: bool) {
		self.attribute(key, Any::Bool(value));
	}

	/// A derivation or unit name, only with the names opt-in.
	pub fn artifact(&self, key: &str, name: &str) {
		if self.0 != 0 && recorder().is_some_and(|recorder| recorder.settings.names) {
			self.attribute(key, Any::Str(name.to_owned()));
		}
	}

	/// Mark the span failed with a fixed error type.
	pub fn fail(&self, error_type: &'static str) {
		self.str("error.type", error_type);
		self.edit(|span, _| span.failed = true);
	}
}

impl Drop for Span {
	fn drop(&mut self) {
		if self.0 == 0 {
			return;
		}
		STACK.with(|stack| stack.borrow_mut().retain(|id| *id != self.0));
		if let Some(recorder) = recorder() {
			let mut state = recorder.state();
			if let Some(mut span) = state.open.remove(&self.0) {
				span.end = now();
				state.spans.push(span);
			}
		}
	}
}

type Labels = [(&'static str, &'static str)];

pub fn count(name: &'static str, labels: &Labels, value: u64) {
	let Some(recorder) = recorder() else { return };
	let mut state = recorder.state();
	let key = (name, labels.to_vec());
	if state.counters.len() >= MAX_SERIES && !state.counters.contains_key(&key) {
		state.dropped += 1;
		return;
	}
	*state.counters.entry(key).or_default() += i64::try_from(value).unwrap_or(i64::MAX);
}

/// Record a duration in a histogram of seconds.
pub fn observe(name: &'static str, labels: &Labels, duration: Duration) {
	let Some(recorder) = recorder() else { return };
	let mut state = recorder.state();
	let key = (name, labels.to_vec());
	if state.histograms.len() >= MAX_SERIES && !state.histograms.contains_key(&key) {
		state.dropped += 1;
		return;
	}
	let seconds = duration.as_secs_f64();
	let histogram = state.histograms.entry(key).or_default();
	histogram.count += 1;
	histogram.sum += seconds;
	let bucket = BOUNDS
		.iter()
		.position(|bound| seconds <= *bound)
		.unwrap_or(BOUNDS.len());
	histogram.buckets[bucket] += 1;
}

/// Times until dropped, then [`observe`]s.
#[must_use]
pub struct Timer {
	name: &'static str,
	labels: Vec<(&'static str, &'static str)>,
	start: Option<Instant>,
}

pub fn timer(name: &'static str, labels: &Labels) -> Timer {
	Timer {
		name,
		labels: if enabled() {
			labels.to_vec()
		} else {
			Vec::new()
		},
		start: enabled().then(Instant::now),
	}
}

impl Drop for Timer {
	fn drop(&mut self) {
		if let Some(start) = self.start {
			observe(self.name, &self.labels, start.elapsed());
		}
	}
}

/// A log record that is an event.
pub fn event(name: &'static str, error: bool, labels: &Labels) {
	let Some(recorder) = recorder() else { return };
	let mut state = recorder.state();
	if state.events.len() >= MAX_EVENTS {
		state.dropped += 1;
		return;
	}
	let span = current(&state);
	state.events.push(Event {
		time: now(),
		name,
		error,
		span,
		attributes: labels
			.iter()
			.map(|(k, v)| ((*k).to_owned(), Any::Str((*v).to_owned())))
			.collect(),
	});
}

fn labels(values: &[(&'static str, &'static str)]) -> Attributes {
	values
		.iter()
		.map(|(k, v)| ((*k).to_owned(), Any::Str((*v).to_owned())))
		.collect()
}

fn span_msg(trace_id: &[u8; 16], span: SpanData) -> Val {
	let mut message = Msg::new()
		.with(1, "traceId", Val::Id(trace_id.to_vec()))
		.with(2, "spanId", Val::Id(span.id.to_be_bytes().to_vec()))
		.with(5, "name", Val::Str(span.name))
		.with(6, "kind", Val::Uint(span.kind as u64))
		.with(7, "startTimeUnixNano", Val::Fixed64(span.start))
		.with(8, "endTimeUnixNano", Val::Fixed64(span.end))
		.with(9, "attributes", otlp::key_values(&span.attributes));
	if span.parent != 0 {
		message = message.with(
			4,
			"parentSpanId",
			Val::Id(span.parent.to_be_bytes().to_vec()),
		);
	}
	if span.failed {
		message = message.with(
			15,
			"status",
			Val::Msg(Msg::new().with(3, "code", Val::Uint(2))),
		);
	}
	Val::Msg(message)
}

fn histogram_msg(name: &str, points: Vec<(Attributes, Histogram)>, start: u64, end: u64) -> Val {
	let points = points
		.into_iter()
		.map(|(attributes, histogram)| {
			Val::Msg(
				Msg::new()
					.with(9, "attributes", otlp::key_values(&attributes))
					.with(2, "startTimeUnixNano", Val::Fixed64(start))
					.with(3, "timeUnixNano", Val::Fixed64(end))
					.with(4, "count", Val::Fixed64(histogram.count))
					.with(5, "sum", Val::Double(histogram.sum))
					.with(
						6,
						"bucketCounts",
						Val::PackedFixed64(histogram.buckets.to_vec()),
					)
					.with(7, "explicitBounds", Val::PackedDouble(BOUNDS.to_vec())),
			)
		})
		.collect();
	let histogram = Msg::new().with(1, "dataPoints", Val::List(points)).with(
		2,
		"aggregationTemporality",
		Val::Uint(1),
	);
	Val::Msg(
		Msg::new()
			.with(1, "name", Val::Str(name.to_owned()))
			.with(3, "unit", Val::Str("s".to_owned()))
			.with(9, "histogram", Val::Msg(histogram)),
	)
}

/// The requests for what was recorded, one per signal that has something.
fn requests(recorder: &Recorder, state: State) -> [Option<Msg>; 3] {
	let end = now();
	let mut spans = state.spans;
	spans.extend(state.open.into_values().map(|mut span| {
		span.end = end;
		span
	}));
	let resource = &recorder.settings.resource;
	let traces = (!spans.is_empty()).then(|| {
		let spans = spans
			.into_iter()
			.map(|span| span_msg(&recorder.trace_id, span))
			.collect();
		otlp::request(otlp::TRACES, resource, spans)
	});
	let mut counters = BTreeMap::<&str, Vec<(Attributes, u64, u64, i64)>>::new();
	for ((name, values), value) in state.counters {
		counters
			.entry(name)
			.or_default()
			.push((labels(&values), recorder.started, end, value));
	}
	if state.dropped > 0 {
		counters.insert(
			"noxi.telemetry.dropped",
			vec![(Vec::new(), recorder.started, end, state.dropped)],
		);
	}
	let mut histograms = BTreeMap::<&str, Vec<(Attributes, Histogram)>>::new();
	for ((name, values), histogram) in state.histograms {
		histograms
			.entry(name)
			.or_default()
			.push((labels(&values), histogram));
	}
	let metrics: Vec<Val> = counters
		.into_iter()
		.map(|(name, points)| otlp::sum(name, points))
		.chain(
			histograms
				.into_iter()
				.map(|(name, points)| histogram_msg(name, points, recorder.started, end)),
		)
		.collect();
	let metrics = (!metrics.is_empty()).then(|| otlp::request(otlp::METRICS, resource, metrics));
	let events: Vec<Val> = state
		.events
		.into_iter()
		.map(|event| {
			let (number, text) = if event.error {
				(17, "ERROR")
			} else {
				(9, "INFO")
			};
			let mut message = Msg::new()
				.with(1, "timeUnixNano", Val::Fixed64(event.time))
				.with(11, "observedTimeUnixNano", Val::Fixed64(event.time))
				.with(2, "severityNumber", Val::Uint(number))
				.with(3, "severityText", Val::Str(text.to_owned()))
				.with(6, "attributes", otlp::key_values(&event.attributes))
				.with(12, "eventName", Val::Str(event.name.to_owned()));
			if event.span != 0 {
				message = message
					.with(9, "traceId", Val::Id(recorder.trace_id.to_vec()))
					.with(10, "spanId", Val::Id(event.span.to_be_bytes().to_vec()));
			}
			Val::Msg(message)
		})
		.collect();
	let logs = (!events.is_empty()).then(|| otlp::request(otlp::LOGS, resource, events));
	[traces, metrics, logs]
}

/// Send everything, within the flush budget, and stop recording. Safe to call
/// more than once; open spans end now.
pub fn finish() {
	let Some(recorder) = recorder() else { return };
	ENABLED.store(false, Ordering::Relaxed);
	let state = std::mem::take(&mut *recorder.state());
	let deadline = Instant::now() + recorder.settings.budget;
	let mut results = Vec::new();
	for (signal, request) in Signal::ALL.into_iter().zip(requests(&recorder, state)) {
		let Some(request) = request else { continue };
		let [traces, metrics, logs] = &recorder.settings.targets;
		let target = match signal {
			Signal::Traces => traces,
			Signal::Metrics => metrics,
			Signal::Logs => logs,
		};
		let result = export(target, &request, deadline);
		results.push(format!("{}: {result}", signal.name().to_lowercase()));
	}
	remember(&results);
}

fn export(target: &Target, request: &Msg, deadline: Instant) -> String {
	match target {
		Target::Off(reason) => format!("not sent ({reason})"),
		Target::Console(path) => {
			let written = OpenOptions::new()
				.append(true)
				.create(true)
				.open(path)
				.and_then(|mut file| writeln!(file, "{}", request.json()));
			match written {
				Ok(()) => "written".to_owned(),
				Err(error) => error.to_string(),
			}
		}
		Target::Otlp {
			url,
			protocol,
			headers,
			timeout,
		} => {
			let remaining = deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return "not sent (out of time)".to_owned();
			}
			let (content_type, body) = match protocol {
				Protocol::Protobuf => ("application/x-protobuf", request.protobuf()),
				Protocol::Json => ("application/json", request.json().to_string().into_bytes()),
			};
			match crate::http::post(url, content_type, headers, &body, remaining.min(*timeout)) {
				Ok(status) => format!("HTTP {status}"),
				Err(error) => error,
			}
		}
	}
}

fn last_export_path() -> Option<std::path::PathBuf> {
	consent::user_dir("XDG_STATE_HOME", ".local/state")
		.filter(|path| consent::owned(path))
		.map(|directory| directory.join("diagnostics.last"))
}

/// Errors are never printed; `telemetry status` shows them from here.
fn remember(results: &[String]) {
	if let Some(path) = last_export_path()
		&& !results.is_empty()
		&& path
			.parent()
			.is_some_and(|parent| fs::create_dir_all(parent).is_ok())
	{
		let _ = fs::write(path, results.join("\n"));
	}
}

/// What diagnostics would do now, for `telemetry status`.
pub fn status() -> String {
	let Some(settings) = current_settings("noxi") else {
		return "Off".to_owned();
	};
	let mut out = "On".to_owned();
	for (signal, target) in Signal::ALL.into_iter().zip(&settings.targets) {
		let to = match target {
			Target::Otlp { url, protocol, .. } => format!("{url} ({protocol:?})"),
			Target::Console(path) => path.clone(),
			Target::Off(reason) => format!("off: {reason}"),
		};
		out.push_str(&format!("\n  {}: {to}", signal.name().to_lowercase()));
	}
	if settings.names {
		out.push_str("\n  derivation and unit names are included");
	}
	if let Some(last) = last_export_path().and_then(|path| fs::read_to_string(path).ok()) {
		out.push_str("\nLast export:");
		for line in last.lines() {
			out.push_str("\n  ");
			out.push_str(line);
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	fn lookup<'a>(values: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
		|name| {
			values
				.iter()
				.find(|(key, _)| *key == name)
				.map(|(_, value)| (*value).to_owned())
		}
	}

	#[test]
	fn an_endpoint_variable_alone_turns_nothing_on() {
		let env = lookup(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318")]);
		assert!(settings("noxi", &Consent::default(), None, false, &env).is_none());
	}

	#[test]
	fn a_system_file_covers_other_users_only_when_it_says_so() {
		let env = lookup(&[]);
		let mut system = Consent {
			diagnostics: true,
			..Consent::default()
		};
		let user = Consent::default();
		assert!(settings("noxi", &user, Some(&system), true, &env).is_some());
		assert!(settings("noxi", &user, Some(&system), false, &env).is_none());
		system.all_users = true;
		assert!(settings("noxi", &user, Some(&system), false, &env).is_some());
		let build = lookup(&[("HOME", "/homeless-shelter")]);
		assert!(settings("noxi", &user, Some(&system), false, &build).is_none());
	}

	#[test]
	fn endpoints_follow_the_specification() {
		let env = lookup(&[
			("OTEL_EXPORTER_OTLP_ENDPOINT", "http://host:4318/"),
			("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "http://logs/custom"),
			("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "grpc"),
		]);
		let url = |signal| match target(signal, Some("http://file"), &env) {
			Target::Otlp { url, .. } => url,
			other => format!("{other:?}"),
		};
		assert_eq!(url(Signal::Traces), "http://host:4318/v1/traces");
		assert_eq!(url(Signal::Logs), "http://logs/custom");
		assert!(url(Signal::Metrics).contains("unsupported protocol"));
	}

	#[test]
	fn traceparent_is_validated() {
		let good = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
		assert_eq!(parse_traceparent(good).unwrap().1, 0x00f0_67aa_0ba9_02b7);
		for bad in [
			"",
			"00-00000000000000000000000000000000-00f067aa0ba902b7-01",
			"ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
			"00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
		] {
			assert!(parse_traceparent(bad).is_none(), "{bad}");
		}
	}

	/// One test owns the process-wide recorder.
	#[test]
	fn records_and_exports_spans_metrics_and_events() {
		let directory = tempfile::tempdir().unwrap();
		let file = directory.path().join("console.json");
		let path = file.to_str().unwrap();
		let values = [
			("NOXI_OTEL", "1"),
			("NOXI_OTEL_CONSOLE_FILE", path),
			("OTEL_TRACES_EXPORTER", "console"),
			("OTEL_METRICS_EXPORTER", "console"),
			("OTEL_LOGS_EXPORTER", "console"),
		];
		assert!(traceparent().is_none());
		install(settings("noxi", &Consent::default(), None, false, &lookup(&values)).unwrap());
		{
			let root = span("noxi");
			let child = span("noxi.build");
			child.artifact("noxi.derivation.name", "secret-package");
			child.fail("B0001");
			count("noxi.builds", &[("noxi.outcome", "failure")], 1);
			observe("noxi.build.duration", &[], Duration::from_secs(2));
			event("noxi.diagnostic", true, &[("error.type", "B0001")]);
			drop(child);
			drop(root);
		}
		let _unfinished = span("noxi.eval");
		finish();
		let written = fs::read_to_string(file).unwrap();
		assert_eq!(written.lines().count(), 3);
		for expected in [
			"noxi.build",
			"noxi.eval",
			"noxi.builds",
			"bucketCounts",
			"eventName",
		] {
			assert!(written.contains(expected), "{expected}");
		}
		assert!(!written.contains("secret-package"));
		assert!(!enabled());
	}
}
