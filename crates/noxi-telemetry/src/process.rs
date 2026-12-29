//! The life of one command: its root span, its usage counts and the flush
//! before the process ends or becomes another program.

use std::io::IsTerminal as _;
use std::sync::Mutex;
use std::time::Instant;

use crate::{diag, usage};

struct Command {
	name: &'static str,
	started: Instant,
	span: diag::Span,
}

static CURRENT: Mutex<Option<Command>> = Mutex::new(None);

fn current() -> std::sync::MutexGuard<'static, Option<Command>> {
	CURRENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Start a command of a noxi program. `notice` lets a native command show the
/// usage notice on a terminal; compatibility commands print nothing extra.
/// Calling it again keeps the first.
pub fn begin(name: &'static str, notice: bool) {
	let mut command = current();
	if command.is_some() {
		return;
	}
	if notice
		&& std::io::stderr().is_terminal()
		&& let Some(text) = usage::notice()
	{
		eprintln!("note: {text}");
		usage::acknowledge();
	}
	usage::record(usage::Event::start("noxi"));
	diag::init("noxi");
	*command = Some(Command {
		name,
		started: Instant::now(),
		span: diag::span("noxi"),
	});
}

/// Name the command from a fixed table, never from the arguments.
pub fn set_command(name: &'static str) {
	if let Some(command) = current().as_mut() {
		command.name = name;
	}
}

/// End the command and flush. Only the first call counts.
pub fn finish(outcome: &'static str) {
	let Some(command) = current().take() else {
		return;
	};
	let elapsed = command.started.elapsed();
	usage::record(usage::Event::command(command.name, outcome, elapsed));
	command.span.str("noxi.command", command.name);
	command.span.str("noxi.outcome", outcome);
	if outcome == "failure" || outcome == "usage_error" {
		command.span.fail(outcome);
	}
	diag::observe(
		"noxi.command.duration",
		&[("noxi.command", command.name), ("noxi.outcome", outcome)],
		elapsed,
	);
	drop(command.span);
	diag::finish();
}

/// The process is about to `exec` another program.
pub fn hand_off() {
	finish("handed_off");
}

/// Record nothing for this process: the listening daemon, which forks.
pub fn abandon() {
	current().take();
	diag::disable();
}

/// The outcome of a command that returned `code`.
pub fn outcome_of(code: std::process::ExitCode) -> &'static str {
	// `ExitCode` cannot be compared, only printed.
	if format!("{code:?}") == format!("{:?}", std::process::ExitCode::SUCCESS) {
		"success"
	} else {
		"failure"
	}
}
