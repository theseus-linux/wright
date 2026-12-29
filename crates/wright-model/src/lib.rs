//! Stable domain primitives shared by Wright's internal crates.
//!
//! This crate deliberately contains no filesystem, database, network, CLI, or
//! process-execution code. Keeping the dependency-free model small prevents it
//! from becoming a generic `common` crate.

pub mod diagnostic;
pub mod isolation;
pub mod pipeline;
pub mod version;

use std::fmt;

/// Architecture identifiers are also used in artifact and state file names.
pub fn is_target_arch(arch: &str) -> bool {
    arch != "any"
        && arch.starts_with(|c: char| c.is_ascii_alphanumeric())
        && arch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_+.-".contains(&b))
}

/// Local archives may be explicitly architecture-independent.
pub fn arch_matches(artifact: &str, target: &str) -> bool {
    artifact == target || artifact == "any"
}

/// Errors produced while parsing or validating domain primitives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelError {
    VersionError(String),
    ValidationError(String),
    IsolationError(String),
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VersionError(message) => write!(f, "version error: {message}"),
            Self::ValidationError(message) => write!(f, "validation error: {message}"),
            Self::IsolationError(message) => write!(f, "isolation error: {message}"),
        }
    }
}

impl std::error::Error for ModelError {}

pub type Result<T> = std::result::Result<T, ModelError>;
