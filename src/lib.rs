pub mod cli;

pub use wright_actions::{
    builder, config, error, identify, isolation, ledger, operations, resolve, transaction,
};
pub use wright_actions::{cli_action, cli_output, cli_span, cli_warn, errln, out, outln};

pub use wright_plan as plan;
pub use wright_registry as registry;
pub use wright_registry::database;
pub use wright_sandbox as sandbox;

pub mod delivery {
    pub use wright_registry::delivery::*;
}

/// Package slicing, archive formats, folios, stores, and verification helpers.
pub mod package {
    pub use wright_actions::package::*;
    pub use wright_package::{
        PackageError, Result, Version, VersionConstraint, VersionOp, abi, compression, elf, error,
        fhs, folio, soname, store, system, version,
    };

    pub mod archive {
        pub use wright_actions::package::{create_package, create_package_with_isolation};
        pub use wright_package::archive::*;
    }

    pub use archive::*;
}

/// Application utilities plus compatibility paths for helpers now owned by
/// lower-level crates.
pub mod util {
    pub use wright_actions::util::{
        checksum, compact_path, diagnostic, display, download, logging, output, panel, progress,
        stdin, term, timing,
    };

    pub mod lock {
        pub use wright_lock::*;
    }
}
