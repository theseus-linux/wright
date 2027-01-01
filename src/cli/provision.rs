use clap::Args;
use std::path::PathBuf;

#[cfg(with_handlers)]
use crate::cli::common::Context;
#[cfg(with_handlers)]
use crate::error::Result;

pub const PROVISION_AFTER_HELP: &str = "\
Examples:
  wright provision --root /mnt/new --folio ./core.toml
  wright provision --root /mnt/new --plans ./repo bash coreutils glibc
  wright provision --root /mnt/new --plans ./repo --isolated-plans @core
  wright provision --root /mnt/new --plans ./repo --isolated-plans --package-set ./release --no-build @core
  wright provision --root /mnt/new @base @maintenance @desktop

Provision fills a target root from a folio manifest or from explicit plan
names.  --folio takes a single manifest path.  Positional arguments are
plan names, or folio names prefixed with '@', resolved from the folios/
directory of each plan repository (--plans first, then configured
[[repos]] / repos.d/ or plans_dir/extra_plans_dirs unless --isolated-plans
is set; the first match wins).
Re-running on the same root converges drift rather than erroring.";

#[derive(Args, Debug)]
#[command(after_help = PROVISION_AFTER_HELP)]
pub struct ProvisionArgs {
    /// Path to a single folio manifest. Mutually exclusive with positional targets.
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["plans", "isolated_plans", "plan_targets"],
    )]
    pub folio: Option<PathBuf>,

    /// Plan repository root searched before the configured ones (repeatable;
    /// covers both plans and folios).
    #[arg(long, value_name = "DIR")]
    pub plans: Vec<PathBuf>,

    /// Search only `--plans` repositories without appending host-configured
    /// repositories (`[[repos]]` or `general.plans_dir`).
    #[arg(long, requires = "plans")]
    pub isolated_plans: bool,

    /// Plan names, or folio names prefixed with '@'.
    #[arg(value_name = "TARGET")]
    pub plan_targets: Vec<String>,

    /// Preview selected plans and config actions without touching the target.
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Emit a versioned JSON preview on stdout (requires --dry-run).
    #[arg(long, requires = "dry_run")]
    pub json: bool,

    /// Rebuild and reinstall packages that already exist in the target root.
    #[arg(long, short = 'f')]
    pub force: bool,

    /// Wipe the build workspace (source and working trees) before building,
    /// so plans that need building are built from scratch. Unlike `--force`,
    /// this does not reinstall packages that are already present. Composable
    /// with `--force`.
    #[arg(long, short = 'c')]
    pub fresh: bool,

    /// Cold provisioning: transactionally purge the target root's source cache and
    /// CAS store (verified pinned http inputs are kept), then rebuild from
    /// freshly fetched sources. Host caches are untouched. Preview with `-n`.
    #[arg(long)]
    pub no_cache: bool,

    /// Permit a plain directory that is not a mount point (image staging and
    /// tests). Production targets should be mounted first.
    #[arg(long)]
    pub allow_directory: bool,

    /// Permit a non-empty directory that is not already a Wright target.
    #[arg(long)]
    pub allow_nonempty: bool,

    /// Minimum free space required before provisioning, in MiB (0 disables).
    #[arg(long, default_value_t = 64, value_name = "MIB")]
    pub min_free_mib: u64,

    /// Fail if the target contains installed plans outside the folio closure.
    #[arg(long)]
    pub exact: bool,

    /// Remove installed plans outside the folio closure, then verify exactness.
    #[arg(long)]
    pub prune: bool,

    /// Read-only verified package-set directories (format-1 `manifest.json` +
    /// `.wright.tar.zst` archives) used to satisfy plans without compiling from
    /// source (repeatable).
    #[arg(long = "package-set", value_name = "DIR")]
    pub package_sets: Vec<PathBuf>,

    /// Offline provisioning: refuse to fetch or build from source; every missing
    /// plan must be satisfied by `--package-set` archives or existing caches.
    #[arg(long)]
    pub no_build: bool,

    /// Isolated build sysroot used as the OverlayFS lower layer instead of host `/`
    #[arg(long, value_name = "DIR", conflicts_with = "cross_sysroot")]
    pub sysroot: Option<PathBuf>,

    /// Cross-bootstrap mode: mount `--root` read-only at `/sysroot`
    /// (`WRIGHT_SYSROOT=/sysroot`) inside host-tool isolation so each wave
    /// builds against previously installed target libraries and headers
    #[arg(long, conflicts_with = "sysroot")]
    pub cross_sysroot: bool,
}

#[cfg(with_handlers)]
pub async fn run(args: ProvisionArgs, ctx: &Context<'_>) -> Result<()> {
    use crate::operations::provision::{ProvisionRequest, ProvisionSource, execute_provision};

    let source = match args.folio {
        Some(path) => ProvisionSource::Folio(path),
        None => ProvisionSource::Targets {
            plans_dirs: args.plans,
            isolated_plans: args.isolated_plans,
            targets: args.plan_targets,
        },
    };

    let _repos = crate::operations::sync::hold_plan_repositories(ctx.config(), args.dry_run)?;
    execute_provision(
        ProvisionRequest {
            source,
            dry_run: args.dry_run,
            json: args.json,
            force: args.force,
            fresh: args.fresh,
            no_cache: args.no_cache,
            allow_directory: args.allow_directory,
            allow_nonempty: args.allow_nonempty,
            min_free_mib: args.min_free_mib,
            exact: args.exact,
            prune: args.prune,
            package_sets: args.package_sets,
            no_build: args.no_build,
            sysroot: args.sysroot,
            cross_sysroot: args.cross_sysroot,
        },
        ctx.config(),
        &ctx.db_path,
        &ctx.root_dir,
        ctx.verbose,
        ctx.quiet,
    )
    .await
}
