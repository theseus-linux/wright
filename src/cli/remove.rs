use clap::Args;

#[cfg(with_handlers)]
use crate::cli::common::Context;
#[cfg(with_handlers)]
use crate::error::Result;

const WRIGHT_REMOVE_AFTER_HELP: &str = "\
Examples:
  wright remove zlib
  wright remove llvm              # every installed output of plan llvm
  wright remove llvm:clang        # one output, absolute form
  wright remove llvm --yes        # skip the multi-package confirmation
  wright remove zlib --recursive
  wright remove zlib --cascade
  wright remove zlib --dry-run";

#[derive(Args)]
#[command(
    long_about = "Remove installed packages.\n\nTargets follow the universal plan/output identifier: `plan` or `plan:*` removes every installed output of a plan, `output` or `plan:output` removes a single output. A bare name that is also one of the plan's own outputs selects the plan; a bare name shared with a different plan's output is rejected as ambiguous.\n\nBy default, removal is blocked when another installed package depends on the target. Use `--recursive` to remove dependents too, or `--force` to bypass safety checks. When a target expands to multiple packages, an interactive terminal asks for confirmation; `--yes` skips the prompt and non-interactive stdin proceeds without one.",
    after_help = WRIGHT_REMOVE_AFTER_HELP
)]
pub struct RemoveArgs {
    /// Plan or output targets to remove (`plan`, `plan:*`, `output`, or `plan:output`)
    #[arg(required = true, value_name = "TARGET")]
    pub packages: Vec<String>,

    /// Force removal even if other packages depend on this one
    #[arg(long, short = 'f')]
    pub force: bool,

    /// Recursively remove all packages that depend on the target
    #[arg(long)]
    pub recursive: bool,

    /// Also remove orphan dependencies (auto-installed deps no longer needed)
    #[arg(long)]
    pub cascade: bool,

    /// Preview which packages would be removed without making any changes
    #[arg(long, short = 'n')]
    pub dry_run: bool,

    /// Assume yes for the multi-package removal confirmation
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[cfg(with_handlers)]
pub async fn run(args: RemoveArgs, ctx: &Context<'_>) -> Result<()> {
    let parts_refs: Vec<&str> = args.packages.iter().map(|s| s.as_str()).collect();
    if args.dry_run {
        let db = ctx.open_read_only().await?;
        return crate::operations::remove::preview_remove(
            &db,
            &parts_refs,
            args.force,
            args.recursive,
            args.cascade,
            &ctx.root_dir,
        )
        .await;
    }
    let _lock = ctx.lock_and_recover().await?;
    let db = ctx.open_db().await?;
    crate::operations::remove::execute_remove(
        &db,
        &parts_refs,
        args.force,
        args.recursive,
        args.cascade,
        false,
        args.yes,
        &ctx.root_dir,
    )
    .await
}
