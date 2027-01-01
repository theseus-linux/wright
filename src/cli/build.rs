use clap::Args;
use std::path::PathBuf;

#[cfg(with_handlers)]
use crate::cli::common::Context;
#[cfg(with_handlers)]
use crate::error::Result;

pub const BUILD_AFTER_HELP: &str = "\
Examples:
  wright build zlib
  wright build --package zlib
  wright build --package --package-set ./release zlib openssl
  wright build zlib --force --fresh
  wright build zlib --no-cache
  wright build zlib --no-cache --dry-run
  wright build freetype --mvp --stage=configure
  wright build freetype --until-stage=staging
  wright info openssl --rdeps | wright build
  echo -e 'curl\nwget' | wright build --force

Resume is automatic via build file-system checkpoints keyed by plan content hash.";

#[derive(Args, Debug, Clone)]
#[command(after_help = BUILD_AFTER_HELP)]
pub struct BuildArgs {
    /// Paths to plan directories or plan names
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Run only the specified pipeline stages, in pipeline order; may be repeated.
    /// Skips fetch/verify/extract — requires a previous full build.
    /// Example: --stage=check --stage=staging
    #[arg(long, conflicts_with = "until_stage")]
    pub stage: Vec<String>,

    /// Force re-run of a specific stage even if its checkpoint is valid.
    /// Other stages still obey normal checkpoint rules.
    /// Example: --force-stage=check
    #[arg(long)]
    pub force_stage: Vec<String>,

    /// Run a normal build pipeline and stop after the specified pipeline stage.
    /// Unlike `--stage`, this still runs all prior stages in order.
    #[arg(long, conflicts_with = "stage")]
    pub until_stage: Option<String>,

    /// Skip the pipeline `check` stage during a normal full build.
    /// Unlike `--stage`, this still runs the full pipeline (including fetch/verify/extract).
    #[arg(long, conflicts_with = "stage")]
    pub skip_check: bool,

    /// Wipe the build workspace — source tree, intermediates, and stage
    /// checkpoints — before building, so the build starts from scratch.
    /// Without --fresh, work/ is preserved for incremental builds when the
    /// build key is unchanged. Composable with --force.
    #[arg(long, short = 'c')]
    pub fresh: bool,

    /// Rebuild from scratch: bypass stage checkpoints and re-run all
    /// pipeline stages. Use this when you have modified a plan's build
    /// script or dependencies and need a clean rebuild.
    #[arg(long, short = 'f')]
    pub force: bool,

    /// Cold build: transactionally purge the source cache and the build cache
    /// (verified pinned http inputs are kept), then rebuild from freshly
    /// fetched sources, bypassing every cached artifact (source cache, source
    /// marker, stage checkpoints, staging cache, layers). Stronger than
    /// `--fresh`, which clears only the per-plan build workspace. Mutually
    /// exclusive with `--stage` and `--force-stage`, which depend on existing
    /// checkpoints.
    #[arg(long, conflicts_with_all = ["stage", "force_stage"])]
    pub no_cache: bool,

    /// Preview what a cold build would purge and build, then exit without
    /// changing anything
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Build using the MVP dependency set from mvp.toml without
    /// requiring a dependency cycle to trigger it
    #[arg(long)]
    pub mvp: bool,

    /// Download sources only; skip the build
    #[arg(long)]
    pub fetch: bool,

    /// Package staged outputs without installing. Print the archive paths after all builds succeed
    #[arg(long, conflicts_with_all = ["fetch", "until_stage"])]
    pub package: bool,

    /// Write archives and manifest.json to a new directory outside the inventory
    #[arg(long, value_name = "DIR", requires = "package")]
    pub package_set: Option<PathBuf>,

    /// Isolated build sysroot used as the OverlayFS lower layer instead of host `/`
    #[arg(long, value_name = "DIR", conflicts_with = "target_sysroot")]
    pub sysroot: Option<PathBuf>,

    /// Read-only target sysroot mounted at `/sysroot` inside host-tool isolation
    #[arg(long, value_name = "DIR", conflicts_with = "sysroot")]
    pub target_sysroot: Option<PathBuf>,
}

#[cfg(with_handlers)]
pub async fn run(args: BuildArgs, ctx: &Context<'_>) -> Result<()> {
    let _repos = crate::operations::sync::hold_plan_repositories(ctx.config(), args.dry_run)?;
    let request = crate::operations::build::BuildRequest {
        targets: args.targets,
        stages: args.stage,
        force_stages: args.force_stage,
        until_stage: args.until_stage,
        skip_check: args.skip_check,
        clean: args.fresh,
        force: args.force,
        no_cache: args.no_cache,
        mvp: args.mvp,
        fetch_only: args.fetch,
        package: args.package,
        package_set: args.package_set,
        dry_run: args.dry_run,
        sysroot: args.sysroot,
        target_sysroot: args.target_sysroot,
    };
    crate::operations::build::execute_build(
        request,
        ctx.config(),
        &ctx.db_path,
        ctx.verbose,
        ctx.quiet,
    )
    .await
}
