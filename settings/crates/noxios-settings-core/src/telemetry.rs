//! Usage counts and local diagnostics, shared with `noxi` through
//! `noxi-telemetry`: one set of switches covers both.

use std::time::Instant;

use noxios_settings_config::Target;

pub use noxi_telemetry::consent::{load as consent, set};
pub use noxi_telemetry::usage::{
	RECIPIENT, acknowledge, notice, run_sender_if_asked, status as status_label,
};
pub use noxi_telemetry::{Category, Consent};

use noxi_telemetry::{diag, usage};

/// Everything a front end shows about the diagnostics export.
#[must_use]
pub fn diagnostics_status() -> String {
	diag::status()
}

/// Hand the one-time notice to `show`, if it is due, and remember that it was
/// shown. Nothing is counted before this.
pub fn announce(show: impl FnOnce(String)) {
	if let Some(notice) = notice() {
		show(notice);
		acknowledge();
	}
}

/// Choose where diagnostics go; `None` is the OpenTelemetry default.
///
/// # Errors
/// If the choice cannot be saved.
pub fn set_endpoint(endpoint: Option<String>) -> std::io::Result<Consent> {
	noxi_telemetry::consent::update(|consent| consent.endpoint = endpoint)
}

/// The front end that is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interface {
	Cli,
	Tui,
	Gui,
}

impl Interface {
	const fn name(self) -> &'static str {
		match self {
			Self::Cli => "cli",
			Self::Tui => "tui",
			Self::Gui => "gui",
		}
	}
}

/// How a rebuild or profile update ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
	Succeeded,
	Failed,
	Cancelled,
}

impl Outcome {
	const fn name(self) -> &'static str {
		match self {
			Self::Succeeded => "success",
			Self::Failed => "failure",
			Self::Cancelled => "interrupted",
		}
	}
}

/// Inert by default. Only a front end that was started counts anything.
#[derive(Debug, Clone, Copy, Default)]
pub struct Telemetry {
	interface: Option<Interface>,
}

/// Consumed on completion, so an attempt cannot be reported twice.
pub struct ActivationAttempt {
	interface: Interface,
	target: &'static str,
	activation: &'static str,
	started: Instant,
	span: diag::Span,
}

impl std::fmt::Debug for ActivationAttempt {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter
			.debug_struct("ActivationAttempt")
			.finish_non_exhaustive()
	}
}

impl ActivationAttempt {
	pub fn finish(self, outcome: Outcome) {
		self.span.str("noxi.outcome", outcome.name());
		if outcome == Outcome::Failed {
			self.span.fail(outcome.name());
		}
		usage::record(usage::Event::activation(
			self.interface.name(),
			self.target,
			self.activation,
			outcome.name(),
			self.started.elapsed(),
		));
	}
}

impl Telemetry {
	#[must_use]
	pub fn new(interface: Interface) -> Self {
		usage::set_release(env!("CARGO_PKG_VERSION"));
		diag::init("noxios-settings");
		Self {
			interface: Some(interface),
		}
	}

	/// Count a start, after the front end showed any notice that was due.
	pub fn started(self) {
		if let Some(interface) = self.interface {
			usage::record(usage::Event::start(interface.name()));
		}
	}

	#[must_use]
	pub fn begin_activation(
		self,
		scope: Target,
		activation: crate::Activation,
	) -> Option<ActivationAttempt> {
		let interface = self.interface?;
		let target = match scope {
			Target::HomeManager => "home_manager",
			Target::NixosSystem => "nixos",
		};
		let activation = match activation {
			crate::Activation::Configuration => "configuration",
			crate::Activation::Packages => "packages",
			crate::Activation::Update => "update",
		};
		let span = diag::detached("noxios.settings.activation");
		span.str("noxios.settings.target", target);
		span.str("noxios.settings.activation", activation);
		Some(ActivationAttempt {
			interface,
			target,
			activation,
			started: Instant::now(),
			span,
		})
	}

	/// Send local diagnostics, if they are on. Call once, when the front end
	/// exits.
	pub fn shutdown(self) {
		if self.interface.is_some() {
			diag::finish();
		}
	}
}

/// Exactly what the next send would carry, or why there is nothing to show.
#[must_use]
pub fn preview() -> String {
	usage::pending().unwrap_or_else(|| "Nothing is waiting to be sent.".to_owned())
}
