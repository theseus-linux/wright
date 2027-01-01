//! Package — slicing staged files into outputs and packing `.wright.tar.zst` archives.
//!
//! Package is step 3 of the flat four-step Delivery pipeline (ADR-0072):
//! `resolve → fetch → build (forge) → package (mold + archive) → install`.
//!
//! Package exclusively owns output slicing ([`Mold::slice`]), FHS validation,
//! provenance projection, and archive creation. Build/Forge never slices
//! `staging/` or interprets `[[output]]` rules.

mod execute;
pub mod mold;

pub use execute::{
    PackageArchive, create_package, create_package_with_isolation, package_manifest,
};
pub use mold::{Mold, MoldResult};
