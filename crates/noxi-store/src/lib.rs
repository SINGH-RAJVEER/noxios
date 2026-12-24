//! A local Nix store that shares CppNix 2.35.2's on-disk format.
//!
//! [`LocalStore`] opens or creates the same directories, SQLite database,
//! schema file and lock files as CppNix's `local` store, so either
//! implementation can use a store the other one wrote. The behavior follows
//! `src/libstore/local-store.cc` and its helpers in the pinned reference.

pub mod api;
mod archive;
pub use archive::unpack_zip;
mod auto_gc;
pub mod binary_cache;
mod cache_mldsa;
pub mod build_derivation;
pub mod ca;
pub mod canonicalise;
mod capture;
pub mod closure;
pub mod config;
mod db;
pub mod download;
pub mod error;
pub mod gc;
pub mod git;
pub mod keys;
pub mod liveness;
mod local;
pub mod local_overlay;
pub mod lock;
pub mod logs;
pub mod nar;
pub mod nar_listing;
pub mod narinfo_disk_cache;
pub mod netrc;
pub mod optimise;
pub mod path_info;
pub mod profiles;
pub mod quick_ack;
pub mod trace;
pub mod unix_socket;
mod xz;

pub use api::{BuildMode, DerivedPath, ImpureOutputs, KeyedBuildResults, Missing, Store};
pub use capture::{CapturedSource, SourceCapture};
pub use config::LocalStoreConfig;
pub use error::{Error, Result};
pub use local::{
	FileIngestionMethod, LocalStore, Realisation, RepairPath, ca_hash_of, delete_path,
};
pub use path_info::ValidPathInfo;
