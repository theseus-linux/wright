//! Seal — slicing staged files into outputs and packing `.wright.tar.zst` archives.
//!
//! Seal is step 3 of the flat four-step Delivery pipeline (ADR-0072):
//! `resolve → fetch → build (forge) → seal (mold + pack) → deploy`.
//!
//! Seal exclusively owns output slicing ([`Mold::slice`]), FHS validation,
//! provenance projection, and archive creation. Build/Forge never slices
//! `staging/` or interprets `[[output]]` rules.

mod execute;
pub mod mold;

pub use execute::{create_part, create_part_with_isolation, package_manifest};
pub use mold::{Mold, MoldResult};
