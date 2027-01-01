//! Wright application engine.
//!
//! This crate orchestrates plan resolution, builds, packaging, installation,
//! provisioning, and system queries. It contains no clap argument definitions or
//! binary entry point.

pub use wright_config as config;
pub use wright_resolve as resolve;
pub use wright_sandbox as isolation;
pub use wright_sandbox::cancellation;
pub mod builder;
pub mod error;
pub mod identify;
pub mod ledger;
pub mod operations;
pub mod package;
pub mod transaction;
pub mod util;
