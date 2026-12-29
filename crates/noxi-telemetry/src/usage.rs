//! Anonymous counts for the project.
//!
//! A command only appends a line to `$XDG_STATE_HOME/noxi/usage.log`. At most
//! once a day a detached copy of the program adds the lines up and sends them
//! as OTLP/HTTP JSON metrics. Nothing is recorded unless this build names a
//! recipient, the category is on and the notice has been shown.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::consent::{self, Category};
use crate::otlp::{self, Any, Attributes};

/// Where counts go: the base URL of a `telemetry-server`, fixed when noxi is
/// built. There is no runtime override, so consent names the only recipient.
pub const RECIPIENT: Option<&str> = option_env!("NOXI_TELEMETRY_RECIPIENT");

/// The argument that makes a noxi program the sender.
pub const SEND_ARGUMENT: &str = "__telemetry-send";

const SPOOL_LIMIT: u64 = 256 * 1024;
const MAX_COUNT: i64 = 1000;
const MAX_POINTS: usize = 256;
const MAX_AGE_DAYS: u64 = 30;
const DAY: u64 = 86400;

/// This process showed the notice, so it counts nothing: whoever reads it can
/// still turn the count off first.
static ANNOUNCED: AtomicBool = AtomicBool::new(false);

static RELEASE: OnceLock<&'static str> = OnceLock::new();

/// The release of the running program, which every program states first. The
/// counts of `noxi` and Settings share one file, so each line carries its own.
pub fn set_release(version: &'static str) {
	let _ = RELEASE.set(version);
}

pub(crate) fn release() -> &'static str {
	RELEASE.get().copied().unwrap_or("0.0.0")
}

/// One thing that happened, holding only values from fixed sets.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Event {
	metric: String,
	attributes: BTreeMap<String, String>,
}

impl Event {
	fn new(metric: &str, attributes: &[(&str, &str)]) -> Self {
		Self {
			metric: metric.to_owned(),
			attributes: attributes
				.iter()
				.map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
				.collect(),
		}
	}

	/// `noxi`, `cli`, `tui` or `gui` started.
	pub fn start(interface: &'static str) -> Self {
		Self::new("noxi.starts", &[("noxi.interface", interface)])
	}

	pub fn command(command: &'static str, outcome: &'static str, duration: Duration) -> Self {
		Self::new(
			"noxi.cli.commands",
			&[
				("noxi.command", command),
				("noxi.outcome", outcome),
				("noxi.duration_bucket", bucket(duration)),
			],
		)
	}

	pub fn system(
		action: &'static str,
		outcome: &'static str,
		phase: Option<&'static str>,
		code: Option<&'static str>,
		duration: Duration,
	) -> Self {
		let mut event = Self::new(
			"noxi.system.operations",
			&[
				("noxi.system.action", action),
				("noxi.outcome", outcome),
				("noxi.duration_bucket", bucket(duration)),
			],
		);
		if let Some(phase) = phase {
			event
				.attributes
				.insert("noxi.system.phase".into(), phase.into());
		}
		if let Some(code) = code {
			event.attributes.insert("error.type".into(), code.into());
		}
		event
	}

	pub fn activation(
		interface: &'static str,
		target: &'static str,
		activation: &'static str,
		outcome: &'static str,
		duration: Duration,
	) -> Self {
		Self::new(
			"noxios.settings.activations",
			&[
				("noxi.interface", interface),
				("noxios.settings.target", target),
				("noxios.settings.activation", activation),
				("noxi.outcome", outcome),
				("noxi.duration_bucket", bucket(duration)),
			],
		)
	}

	fn category(&self) -> Option<Category> {
		match self.metric.as_str() {
			"noxi.starts" => Some(Category::Basic),
			"noxi.cli.commands" | "noxi.system.operations" => Some(Category::Commands),
			"noxios.settings.activations" => Some(Category::Activations),
			_ => None,
		}
	}
}

pub fn bucket(duration: Duration) -> &'static str {
	match duration.as_secs() {
		0 => "lt_1s",
		1..10 => "lt_10s",
		10..60 => "lt_1m",
		60..600 => "lt_10m",
		_ => "ge_10m",
	}
}

#[derive(Serialize, Deserialize)]
struct Line {
	day: u64,
	#[serde(flatten)]
	event: Event,
}

fn state_dir() -> Option<PathBuf> {
	consent::user_dir("XDG_STATE_HOME", ".local/state").filter(|path| consent::owned(path))
}

fn today() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |elapsed| elapsed.as_secs() / DAY)
}

/// Whether a category is being counted on this machine right now.
pub fn recording(category: Category) -> bool {
	RECIPIENT.is_some()
		&& !ANNOUNCED.load(Ordering::Relaxed)
		&& consent::suppressed().is_none()
		&& allowed(&consent::load(), category)
}

fn allowed(consent: &consent::Consent, category: Category) -> bool {
	consent.notice == consent::VERSION && consent.get(category)
}

/// The status of a category in words, for front ends.
pub fn status(category: Category) -> String {
	let consent = consent::load();
	if !consent.get(category) {
		"Off".to_owned()
	} else if let Some(reason) = consent::suppressed() {
		format!("Off: {reason}")
	} else if RECIPIENT.is_none() {
		"On, but nothing is sent: this build has no receiver".to_owned()
	} else {
		"On".to_owned()
	}
}

/// The one-time notice to show before anything is counted, if it is due.
/// [`acknowledge`] says that it was shown; counting starts with the next
/// program and sending a day later.
pub fn notice() -> Option<String> {
	let recipient = RECIPIENT?;
	if consent::suppressed().is_some() {
		return None;
	}
	notice_for(&consent::load(), recipient)
}

fn notice_for(consent: &consent::Consent, recipient: &str) -> Option<String> {
	if consent.notice == consent::VERSION {
		return None;
	}
	let outcomes = consent.get(Category::Commands) || consent.get(Category::Activations);
	let what = match (consent.get(Category::Basic), outcomes) {
		(true, false) => "that it was started (release, OS, CPU architecture; no IDs)",
		(true, true) => {
			"that it was started (release, OS, CPU architecture; no IDs) and the outcomes you turned on"
		}
		(false, true) => "the outcomes you turned on",
		(false, false) => return None,
	};
	Some(format!(
		"From its next start, noxi counts {what}, and sends that at most once a day, first tomorrow, to {recipient}, which sees your IP address then and does not store it.\nTurn it off with `noxi telemetry disable basic|commands|activations` or in Settings under Privacy. `noxi telemetry show` prints what would be sent."
	))
}

pub fn acknowledge() {
	ANNOUNCED.store(true, Ordering::Relaxed);
	if let Some(directory) = state_dir()
		&& fs::create_dir_all(&directory).is_ok()
	{
		let _ = stamp(&directory);
	}
	let _ = consent::update(|consent| consent.notice = consent::VERSION);
}

/// Count `event` if its category allows it, and start the daily sender when it
/// is due. Never fails and never waits for the network.
pub fn record(mut event: Event) {
	let Some(category) = event.category() else {
		return;
	};
	if !recording(category) {
		return;
	}
	let Some(directory) = state_dir() else { return };
	event
		.attributes
		.insert("noxi.release".into(), release().into());
	if append(&directory, today(), event).is_some() && due(&directory) {
		spawn_sender();
	}
}

fn spool(directory: &Path) -> PathBuf {
	directory.join("usage.log")
}

fn append(directory: &Path, day: u64, event: Event) -> Option<()> {
	fs::create_dir_all(directory).ok()?;
	let mut line = serde_json::to_vec(&Line { day, event }).ok()?;
	line.push(b'\n');
	let _lock = consent::lock(&directory.join("usage.lock"), false).ok()?;
	let path = spool(directory);
	if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= SPOOL_LIMIT) {
		return None;
	}
	OpenOptions::new()
		.append(true)
		.create(true)
		.mode(0o600)
		.open(path)
		.ok()?
		.write_all(&line)
		.ok()
}

/// Claim today's send. The stamp is written first, so parallel commands start
/// one sender.
fn due(directory: &Path) -> bool {
	let recent = fs::metadata(directory.join("usage.sent"))
		.and_then(|metadata| metadata.modified())
		.ok()
		.and_then(|modified| modified.elapsed().ok())
		.is_some_and(|age| age < Duration::from_secs(DAY));
	!recent && stamp(directory).is_ok()
}

fn stamp(directory: &Path) -> std::io::Result<()> {
	fs::write(directory.join("usage.sent"), today().to_string())
}

fn spawn_sender() {
	let Ok(program) = std::env::current_exe() else {
		return;
	};
	let mut command = Command::new(program);
	command
		.arg(SEND_ARGUMENT)
		.current_dir("/")
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	// SAFETY: only async-signal-safe calls between `fork` and `exec`.
	unsafe {
		command.pre_exec(|| {
			libc::setsid();
			// A second fork, so nothing has to wait for the sender.
			match libc::fork() {
				-1 => return Err(std::io::Error::last_os_error()),
				0 => {}
				_ => libc::_exit(0),
			}
			// Nothing else the parent holds open may stay open, or a
			// `$(...)` around the command would wait for the sender.
			#[cfg(target_os = "linux")]
			libc::syscall(
				libc::SYS_close_range,
				3u32,
				u32::MAX,
				4u32, /* CLOEXEC */
			);
			Ok(())
		});
	}
	if let Ok(mut child) = command.spawn() {
		let _ = child.wait();
	}
}

/// Run the sender if `arguments` ask for it. Every noxi program calls this
/// first.
pub fn run_sender_if_asked() -> bool {
	if std::env::args_os()
		.nth(1)
		.is_none_or(|arg| arg != SEND_ARGUMENT)
	{
		return false;
	}
	if let (Some(recipient), Some(directory), None) =
		(RECIPIENT, state_dir(), consent::suppressed())
	{
		send(&directory, recipient, &consent::load(), today());
	}
	true
}

/// Send what is pending, once. A failure loses it: there is no backlog.
fn send(directory: &Path, recipient: &str, consent: &consent::Consent, today: u64) {
	let taken = directory.join("usage.sending");
	{
		let Ok(_lock) = consent::lock(&directory.join("usage.lock"), true) else {
			return;
		};
		if fs::rename(spool(directory), &taken).is_err() {
			return;
		}
	}
	let pending = fs::read_to_string(&taken).unwrap_or_default();
	let _ = fs::remove_file(&taken);
	let Some(body) = payload(&pending, consent, today) else {
		return;
	};
	let url = format!("{}/v1/metrics", recipient.trim_end_matches('/'));
	let _ = crate::http::post(
		&url,
		"application/json",
		&[],
		body.to_string().as_bytes(),
		Duration::from_secs(5),
	);
}

fn os_type() -> &'static str {
	match std::env::consts::OS {
		"linux" => "linux",
		"macos" => "darwin",
		_ => "other",
	}
}

fn arch() -> &'static str {
	match std::env::consts::ARCH {
		"x86_64" => "amd64",
		"aarch64" => "arm64",
		_ => "other",
	}
}

/// The request for the lines in `pending` that are still consented to.
fn payload(pending: &str, consent: &consent::Consent, today: u64) -> Option<serde_json::Value> {
	let mut counts = BTreeMap::<(u64, Event), i64>::new();
	for line in pending.lines() {
		let Ok(Line { day, event }) = serde_json::from_str(line) else {
			continue;
		};
		if day > today
			|| today - day > MAX_AGE_DAYS
			|| !event
				.category()
				.is_some_and(|category| allowed(consent, category))
		{
			continue;
		}
		let count = counts.entry((day, event)).or_default();
		*count = (*count + 1).min(MAX_COUNT);
	}
	let mut metrics = BTreeMap::<String, Vec<(Attributes, u64, u64, i64)>>::new();
	for ((day, event), count) in counts.into_iter().take(MAX_POINTS) {
		let attributes = event
			.attributes
			.into_iter()
			.map(|(key, value)| (key, Any::Str(value)))
			.collect();
		let start = day * DAY * 1_000_000_000;
		metrics.entry(event.metric).or_default().push((
			attributes,
			start,
			start + DAY * 1_000_000_000,
			count,
		));
	}
	if metrics.is_empty() {
		return None;
	}
	let resource: Attributes = [
		("service.name", "noxi"),
		("service.namespace", "noxios"),
		("os.type", os_type()),
		("host.arch", arch()),
	]
	.map(|(key, value)| (key.to_owned(), Any::Str(value.to_owned())))
	.to_vec();
	let metrics = metrics
		.into_iter()
		.map(|(name, points)| otlp::sum(&name, points))
		.collect();
	Some(otlp::request(otlp::METRICS, &resource, metrics).json())
}

/// Exactly what the next send would carry, or `None` if nothing is pending.
pub fn pending() -> Option<String> {
	let directory = state_dir()?;
	let pending = fs::read_to_string(spool(&directory)).ok()?;
	let body = payload(&pending, &consent::load(), today())?;
	serde_json::to_string_pretty(&body).ok()
}

/// Drop unsent counts of a category that was turned off.
pub(crate) fn discard(category: Category) {
	let Some(directory) = state_dir() else { return };
	discard_in(&directory, category);
}

fn discard_in(directory: &Path, category: Category) {
	let Ok(_lock) = consent::lock(&directory.join("usage.lock"), true) else {
		return;
	};
	let path = spool(directory);
	let Ok(pending) = fs::read_to_string(&path) else {
		return;
	};
	let kept: String = pending
		.lines()
		.filter(|line| {
			serde_json::from_str::<Line>(line)
				.is_ok_and(|line| line.event.category() != Some(category))
		})
		.map(|line| format!("{line}\n"))
		.collect();
	let _ = fs::write(path, kept);
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::consent::Consent;

	fn consent() -> Consent {
		let mut consent = Consent {
			notice: consent::VERSION,
			..Consent::default()
		};
		consent.set(Category::Commands, true);
		consent
	}

	#[test]
	fn pending_lines_become_delta_sums_of_consented_categories() {
		let directory = tempfile::tempdir().unwrap();
		let start = Event::start("noxi");
		let activation = Event::activation(
			"tui",
			"nixos",
			"packages",
			"success",
			Duration::from_secs(3),
		);
		for (day, event) in [
			(100, start.clone()),
			(100, start.clone()),
			(100, activation),
			(1, start),
		] {
			append(directory.path(), day, event).unwrap();
		}
		let pending = fs::read_to_string(spool(directory.path())).unwrap();
		let body = payload(&pending, &consent(), 101).unwrap().to_string();
		assert!(body.contains(r#""asInt":"2""#), "{body}");
		assert!(!body.contains("noxios.settings.activations"), "{body}");
		assert!(payload(&pending, &Consent::none(), 101).is_none());

		discard_in(directory.path(), Category::Basic);
		let left = fs::read_to_string(spool(directory.path())).unwrap();
		assert_eq!(left.lines().count(), 1);
		assert!(left.contains("noxios.settings.activations"));
	}

	/// The server's tests accept this same file, so the two cannot drift.
	#[test]
	fn the_request_is_the_one_the_server_tests_accept() {
		let mut consent = consent();
		consent.set(Category::Activations, true);
		let events = [
			Event::start("noxi"),
			Event::start("noxi"),
			Event::command("flake lock", "success", Duration::ZERO),
			Event::system(
				"switch",
				"failure",
				Some("resolve"),
				Some("R0001"),
				Duration::from_secs(2),
			),
			Event::activation(
				"tui",
				"nixos",
				"packages",
				"success",
				Duration::from_secs(30),
			),
		];
		let pending: String = events
			.into_iter()
			.map(|mut event| {
				event
					.attributes
					.insert("noxi.release".into(), "0.0.0".into());
				format!(
					"{}\n",
					serde_json::to_string(&Line { day: 100, event }).unwrap()
				)
			})
			.collect();
		let mut body = payload(&pending, &consent, 101).unwrap();
		let fixture: serde_json::Value =
			serde_json::from_str(include_str!("../fixtures/usage.json")).unwrap();
		// The only values that depend on the machine and the build.
		body["resourceMetrics"][0]["resource"]["attributes"][2] =
			fixture["resourceMetrics"][0]["resource"]["attributes"][2].clone();
		body["resourceMetrics"][0]["resource"]["attributes"][3] =
			fixture["resourceMetrics"][0]["resource"]["attributes"][3].clone();
		assert_eq!(body, fixture);
	}

	#[test]
	fn nothing_is_counted_before_the_notice() {
		assert!(!allowed(&Consent::default(), Category::Basic));
		let mut consent = Consent::default();
		consent.set(Category::Commands, false);
		consent.set(Category::Diagnostics, true);
		assert!(!allowed(&consent, Category::Basic));
		assert!(
			notice_for(&consent, "https://counts.example")
				.unwrap()
				.contains("https://counts.example")
		);
	}

	#[test]
	fn an_opt_in_without_the_basic_count_still_gets_its_notice() {
		let mut consent = Consent::none();
		assert_eq!(notice_for(&consent, "https://counts.example"), None);
		consent.set(Category::Commands, true);
		assert!(!allowed(&consent, Category::Commands));
		assert!(
			notice_for(&consent, "https://counts.example")
				.unwrap()
				.contains("the outcomes you turned on")
		);
		consent.notice = consent::VERSION;
		assert!(allowed(&consent, Category::Commands));
		assert_eq!(notice_for(&consent, "https://counts.example"), None);
	}

	#[test]
	fn a_send_posts_once_and_keeps_no_backlog() {
		use std::io::Read as _;
		let directory = tempfile::tempdir().unwrap();
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let url = format!("http://{}", listener.local_addr().unwrap());
		let server = std::thread::spawn(move || {
			let (mut stream, _) = listener.accept().unwrap();
			let mut request = Vec::new();
			let mut buffer = [0; 4096];
			while !String::from_utf8_lossy(&request).contains("isMonotonic") {
				let read = stream.read(&mut buffer).unwrap();
				assert_ne!(read, 0);
				request.extend_from_slice(&buffer[..read]);
			}
			stream
				.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
				.unwrap();
			String::from_utf8(request).unwrap()
		});
		append(directory.path(), 100, Event::start("cli")).unwrap();
		send(directory.path(), &url, &consent(), 100);
		let request = server.join().unwrap();
		assert!(request.starts_with("POST /v1/metrics "), "{request}");
		assert!(!spool(directory.path()).exists());
	}
}
