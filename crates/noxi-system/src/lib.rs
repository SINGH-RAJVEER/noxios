//! Native `noxi` operations with no CppNix counterpart: flake input updates,
//! system generation builds and activation, the snapshot journal that ties
//! a generation to the source and lock it was built from, and the native
//! equivalents of the NixOS `nixos-*` tools.
//!
//! Each module exposes `main(args)` for the `noxi` binary, where `args` are
//! the arguments after the subcommand name.

pub mod activation;
pub mod boot_space;
pub mod candidate;
pub mod changes;
pub mod confirm;
pub mod data;
mod data_restore;
mod data_version;
pub mod deploy;
pub mod engine;
pub mod enter;
pub mod explain;
pub mod flake;
pub mod init;
pub mod install;
pub mod option;
pub mod origin;
mod pause;
pub mod preview;
pub mod progress;
pub mod rebuild;
pub mod recovery;
mod rollback;
pub mod snapshot;
pub mod source;
pub mod units;
pub mod version;

use std::io::Write;
use std::process::ExitCode;

pub use pause::interruptible;

use noxi_events::{Diagnostic, Styling};

/// Print a usage error and return the usage exit status.
pub(crate) fn usage(message: &str) -> ExitCode {
	eprintln!("{message}");
	ExitCode::from(2)
}

/// Render `message` as a rustc-style `error:` diagnostic with an
/// optional code and return the failure exit status.
pub(crate) fn fail(
	err: &mut dyn Write,
	styling: &Styling,
	code: Option<&'static str>,
	message: &str,
) -> ExitCode {
	let _ = write!(err, "{}", Diagnostic::error(code, message).render(styling));
	ExitCode::FAILURE
}
