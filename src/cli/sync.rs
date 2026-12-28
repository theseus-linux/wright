use clap::Args;

#[cfg(with_handlers)]
use crate::config::GlobalConfig;
#[cfg(with_handlers)]
use crate::error::Result;

#[derive(Args)]
#[command(
    long_about = "Synchronize remote-backed repositories declared in config.toml or repos.d/.\n\n\
                  Uses Wright's built-in gitoxide (gix) transport with no external git dependency. \
                  Purely local repositories (entries without a `sync` table) are skipped and never \
                  mutated. Stages and lints checkouts before activating them. \
                  Never opens wright.db or modifies the live rootfs."
)]
pub struct SyncArgs {
    /// Repository names to synchronize (all configured `[[repos]]` if omitted)
    #[arg(value_name = "REPO")]
    pub repos: Vec<String>,

    /// Fetch and validate candidates without changing configured repositories
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Allow resetting managed repositories with uncommitted edits or diverged HEAD
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Restore the previous checkout of one named repository without fetching
    #[arg(long, conflicts_with = "force", requires = "repos")]
    pub rollback: bool,

    /// Output structured JSON report
    #[arg(long)]
    pub json: bool,
}

#[cfg(with_handlers)]
pub async fn run(args: SyncArgs, config: &GlobalConfig) -> Result<()> {
    let options = crate::operations::sync::SyncOptions {
        repos: args.repos,
        dry_run: args.dry_run,
        force: args.force,
        rollback: args.rollback,
        json: args.json,
    };
    crate::operations::sync::execute_sync(options, config).await?;
    Ok(())
}
