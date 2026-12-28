//! Derivation builds for the noxi engine, following CppNix 2.35.2's
//! `src/libstore/build` and `src/libstore/unix/build`.
//!
//! The crate is a preview. [`options`] is checked against the reference's
//! fixtures, and [`local::LocalBuilder`] builds derivations in the
//! [`sandbox`] with results compared against the reference, and is connected to the experimental diverted-store commands. It is not
//! qualified as a system build engine.

pub mod adaptive;
pub mod artifact_diff;
pub mod backend;
pub mod buildenv;
pub mod cache_store;
pub mod config_values;
pub mod error;
mod fetchurl;
pub mod hook;
pub mod interrupt;
pub mod local;
pub mod missing;
pub mod options;
pub mod recursive;
pub mod refscan;
pub mod replay;
pub mod running;
pub mod sandbox;
pub mod seccomp;
pub mod second_build;
pub mod settings;
pub mod state_file;
pub mod structured;
pub mod user_lock;

pub use error::{BuildError, FailureStatus, Result};

mod unpack_channel;
