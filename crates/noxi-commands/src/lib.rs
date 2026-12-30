//! CppNix-compatible commands built on the noxi evaluator.
//!
//! Each module implements one legacy command's supported subset. Anything
//! outside it fails with an explicit error rather than behaving differently.

#[cfg(feature = "eval-allocation-diagnostics")]
mod allocation_diagnostics;
mod allocator;

pub mod build;
pub mod build_remote;
mod builder_pool;
mod builder_waits;
pub mod channel;
pub mod cli;
pub mod collect_garbage;
pub mod instantiate;
mod instantiate_lints;
pub mod legacy_environment;
mod machine;
pub mod maintenance;
pub mod nix;
pub mod nix_build;
pub mod nix_env;
pub mod nix_shell;
pub mod nix_store;
mod nix_store_ops;
pub mod paths;
pub mod prefetch_url;
mod reuse;
pub mod search_pattern;
mod serve;
pub mod store;
mod suggestions;
pub mod user_env;

// Evaluation allocates and frees millions of small values, which mimalloc
// serves faster than the system allocator.
#[cfg(not(feature = "eval-allocation-diagnostics"))]
#[global_allocator]
static GLOBAL: allocator::Allocator = allocator::Allocator;

#[cfg(feature = "eval-allocation-diagnostics")]
#[global_allocator]
static GLOBAL: allocation_diagnostics::CountingMiMalloc = allocation_diagnostics::CountingMiMalloc;
