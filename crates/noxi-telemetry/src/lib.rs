//! Telemetry for noxi and noxios Settings. See `docs/telemetry.md`.
//!
//! Two systems share nothing but this crate:
//!
//! - [`usage`] counts, sent to the project. Only the start count is on by
//!   default, and nothing is recorded before the notice has been shown.
//! - [`diag`]nostics, sent to the user's own OTLP endpoint. Off by default.
//!
//! Nothing here writes to standard output or changes an exit status.

pub mod consent;
pub mod diag;
mod http;
mod otlp;
pub mod process;
pub mod usage;

pub use consent::{Category, Consent};
