// SPDX-FileCopyrightText: 2020 Serokell <https://serokell.io/>
// SPDX-FileCopyrightText: 2020 Andreas Fuchs <asf@boinkor.net>
// SPDX-FileCopyrightText: 2021 Yannik Sander <contact@ysndr.de>
//
// SPDX-License-Identifier: MPL-2.0

//! The confirm-or-roll-back protocol of
//! [deploy-rs](https://github.com/serokell/deploy-rs)'s magic rollback, on the
//! machine being deployed to.
//!
//! After activating a system, the machine creates a canary file and waits.
//! The deployer confirms by removing it over a new connection, which only
//! works if the new system still accepts one. If the canary is still there
//! when the time is up, the previous system is activated again.
//!
//! Adapted from `src/bin/activate.rs` and `src/lib.rs`: upstream watches the
//! directory with inotify on a Tokio runtime, this polls, and the removal of
//! the canary decides between confirmation and timeout.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often the canary and the status are looked at.
const POLL: Duration = Duration::from_millis(100);

/// Where one deployment keeps its canary and status, under `root`.
pub fn state_directory(root: &Path, closure: &str) -> Result<PathBuf, String> {
	let name = closure.rsplit('/').next().unwrap_or_default();
	match name.split_once('-') {
		Some((hash, _)) if !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_alphanumeric()) => {
			Ok(root.join(hash))
		}
		_ => Err(format!("'{closure}' is not a store path")),
	}
}

fn canary(state: &Path) -> PathBuf {
	state.join("canary")
}

/// Where a deployment stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
	Activating,
	/// Activated, and waiting for the deployer to confirm.
	Waiting,
	Confirmed,
	/// The previous system is active again; why.
	RolledBack(String),
	/// Neither the new system was kept nor the old one restored.
	Failed(String),
}

impl Status {
	pub fn finished(&self) -> bool {
		!matches!(self, Self::Activating | Self::Waiting)
	}

	pub fn encode(&self) -> String {
		match self {
			Self::Activating => "activating".into(),
			Self::Waiting => "waiting".into(),
			Self::Confirmed => "confirmed".into(),
			Self::RolledBack(why) => format!("rolled-back {why}"),
			Self::Failed(why) => format!("failed {why}"),
		}
	}

	pub fn decode(text: &str) -> Option<Self> {
		let text = text.trim();
		let (word, why) = text.split_once(' ').unwrap_or((text, ""));
		Some(match word {
			"activating" => Self::Activating,
			"waiting" => Self::Waiting,
			"confirmed" => Self::Confirmed,
			"rolled-back" => Self::RolledBack(why.to_owned()),
			"failed" => Self::Failed(why.to_owned()),
			_ => return None,
		})
	}

	pub fn read(state: &Path) -> Option<Self> {
		Self::decode(&fs::read_to_string(state.join("status")).ok()?)
	}

	fn write(&self, state: &Path) -> io::Result<()> {
		let partial = state.join("status.partial");
		fs::write(&partial, self.encode() + "\n")?;
		fs::rename(partial, state.join("status"))
	}
}

/// Removes the canary. `true` if this call removed it, so that exactly one of
/// the deployer and the timeout wins.
pub fn confirm(state: &Path) -> io::Result<bool> {
	match fs::remove_file(canary(state)) {
		Ok(()) => Ok(true),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
		Err(error) => Err(error),
	}
}

/// Creates the canary and waits for its removal. `false` if the time ran out,
/// in which case the canary is gone and can no longer be confirmed.
fn await_confirmation(state: &Path, timeout: Duration) -> io::Result<bool> {
	let path = canary(state);
	fs::write(&path, "")?;
	Status::Waiting.write(state)?;
	let deadline = Instant::now() + timeout;
	while Instant::now() < deadline {
		if !path.try_exists()? {
			return Ok(true);
		}
		std::thread::sleep(POLL);
	}
	// Nothing to remove means the confirmation arrived just now.
	Ok(!confirm(state)?)
}

/// Runs `activate`, waits to be confirmed, and runs `roll_back` if the
/// activation failed or nobody did. The status in `state` follows along.
pub fn run(
	state: &Path,
	timeout: Duration,
	activate: impl FnOnce() -> Result<(), String>,
	roll_back: impl FnOnce() -> Result<(), String>,
) -> io::Result<Status> {
	fs::create_dir_all(state)?;
	confirm(state)?;
	Status::Activating.write(state)?;
	let failure = match activate() {
		Err(why) => Some(why),
		Ok(()) => match await_confirmation(state, timeout) {
			Ok(true) => None,
			Ok(false) => Some(format!(
				"no confirmation within {} seconds",
				timeout.as_secs()
			)),
			// A machine that cannot wait to be confirmed is not confirmed.
			Err(error) => Some(format!("waiting for confirmation: {error}")),
		},
	};
	let status = match failure {
		None => Status::Confirmed,
		Some(why) => match roll_back() {
			Ok(()) => Status::RolledBack(why),
			Err(error) => Status::Failed(format!("{why}; rolling back also failed: {error}")),
		},
	};
	// Written after the rollback, so a deployer that reads it can leave.
	status.write(state)?;
	Ok(status)
}

/// Waits until the deployment in `state` is no longer activating, or for
/// `limit`.
pub fn await_activation(state: &Path, limit: Duration) -> Option<Status> {
	let deadline = Instant::now() + limit;
	loop {
		let status = Status::read(state);
		if !matches!(status, None | Some(Status::Activating)) || Instant::now() >= deadline {
			return status;
		}
		std::thread::sleep(POLL);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_removed_canary_keeps_the_new_system() {
		let directory = tempfile::tempdir().unwrap();
		let state = directory.path().to_path_buf();
		let waiting = std::thread::spawn({
			let state = state.clone();
			move || {
				run(
					&state,
					Duration::from_secs(30),
					|| Ok(()),
					|| panic!("must not roll back"),
				)
				.unwrap()
			}
		});
		assert_eq!(
			await_activation(&state, Duration::from_secs(10)),
			Some(Status::Waiting)
		);
		assert!(confirm(&state).unwrap());
		assert_eq!(waiting.join().unwrap(), Status::Confirmed);
	}

	#[test]
	fn silence_and_a_failed_activation_both_roll_back() {
		let directory = tempfile::tempdir().unwrap();
		let mut rolled_back = 0;
		let status = run(
			directory.path(),
			Duration::ZERO,
			|| Ok(()),
			|| {
				rolled_back += 1;
				Ok(())
			},
		)
		.unwrap();
		assert!(matches!(status, Status::RolledBack(_)), "{status:?}");
		// Too late to confirm.
		assert!(!confirm(directory.path()).unwrap());
		let status = run(
			directory.path(),
			Duration::from_secs(30),
			|| Err("broken".into()),
			|| Err("also broken".into()),
		)
		.unwrap();
		assert_eq!(
			status,
			Status::Failed("broken; rolling back also failed: also broken".into())
		);
		assert_eq!(Status::read(directory.path()), Some(status));
		assert_eq!(rolled_back, 1);
	}
}
