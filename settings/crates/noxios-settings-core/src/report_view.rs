//! A finished answer about a package, in the shape every front-end shows.
//!
//! The command line prints a report, the terminal interface scrolls it in a
//! popup, and the desktop interface shows it in a dialog. Each feature builds
//! its own typed result and turns it into one of these, so the wording and the
//! offered next steps are the same everywhere.

use std::fmt::Write as _;

use noxios_settings_engine::search::SearchHit;
use noxios_settings_engine::source::PackageSource;

use crate::Op;
use crate::applications::{Change, Owner, Plan};

/// One answer, with what the user can do next.
#[derive(Debug, Clone, Default)]
pub struct ReportView {
	pub title: String,
	pub sections: Vec<Section>,
	pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Section {
	pub heading: String,
	pub lines: Vec<String>,
}

/// A next step the interactive front-ends offer under a report.
#[derive(Debug, Clone)]
pub struct Action {
	pub label: String,
	pub step: Step,
}

#[derive(Debug, Clone)]
pub enum Step {
	/// Queue a configuration change.
	Queue(Op),
	/// Carry out a planned change of the user application scope, which switches
	/// no configuration.
	Apply(Box<Plan>),
	/// Go back one generation of the user application scope, declaration
	/// included.
	Rollback,
	/// Queue the configuration change that puts the user application scope on
	/// PATH for the active target.
	Connect,
	/// Show another report.
	Ask(Question),
}

/// A question the interactive front-ends can ask about a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Question {
	/// Availability and maintenance of an attribute.
	Status(String),
	/// Which package provides an executable.
	Provides {
		executable: String,
		/// Download the index of this revision when there is none.
		fetch: bool,
	},
	/// Which installed profile provides a package or executable, and why.
	Why {
		name: String,
		/// Evaluate the configuration too, which finds packages modules add.
		evaluate: bool,
	},
	/// Which other versions of an attribute can be pinned.
	Versions {
		attr: String,
		/// Ask the channel in Settings and GitHub, not only what is locked.
		everywhere: bool,
	},
	/// What installing a package found in `source` would build, when the
	/// configuration does not take its packages from there.
	Install {
		hit: SearchHit,
		source: PackageSource,
	},
	/// Whether an attribute can be pinned to a nixpkgs commit.
	Pin { attr: String, revision: String },
	/// What a change to the user application scope would do.
	PlanApplications(Change),
	/// What an application scope holds.
	Applications(Owner),
}

/// `text` without control characters, which could move the cursor or change
/// colours. Reports quote commit messages, descriptions, and nix output.
#[must_use]
pub fn printable(text: &str) -> String {
	text.chars()
		.map(|c| match c {
			'\t' | '\n' => ' ',
			c if c.is_control() => '\u{fffd}',
			c => c,
		})
		.collect()
}

impl ReportView {
	#[must_use]
	pub fn new(title: impl Into<String>) -> Self {
		Self {
			title: printable(&title.into()),
			..Self::default()
		}
	}

	/// Adds a section unless it has nothing to say.
	pub fn section(&mut self, heading: &str, lines: Vec<String>) {
		if !lines.is_empty() {
			self.sections.push(Section {
				heading: printable(heading),
				lines: lines.iter().map(|line| printable(line)).collect(),
			});
		}
	}

	pub fn action(&mut self, label: impl Into<String>, step: Step) {
		self.actions.push(Action {
			label: printable(&label.into()),
			step,
		});
	}

	/// The report as the command line prints it. Actions are left out: they
	/// are commands there.
	#[must_use]
	pub fn to_text(&self) -> String {
		let mut out = format!("{}\n", self.title);
		for section in &self.sections {
			let _ = write!(out, "\n{}\n", section.heading);
			for line in &section.lines {
				let _ = writeln!(out, "  {line}");
			}
		}
		out
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn quoted_text_cannot_reach_the_terminal_as_control_characters() {
		let mut view = ReportView::new("ripgrep\u{1b}[2J");
		view.section(
			"Candidates",
			vec!["16.0.0: \u{1b}[31mRED\u{1b}[0m \u{9b}31m\u{7}".into()],
		);
		let text = view.to_text();
		assert!(
			!text.chars().any(|c| c.is_control() && c != '\n'),
			"{text:?}"
		);
		assert!(text.contains("\u{fffd}[31mRED"), "{text}");
	}
}
