use clap::Args;

#[cfg(with_handlers)]
use crate::cli::common::Context;
#[cfg(with_handlers)]
use crate::error::Result;

#[derive(Args)]
#[command(
    long_about = "Synchronize remote-backed repositories declared in config.toml or repos.d/, \
                  or verify and update the configured TUF-v1 [binary] channel with `--binary`.\n\n\
                  Plan sync uses Wright's built-in gitoxide (gix) transport with optional \
                  Ed25519 SSHSIG commit verification and fast-forward enforcement. \
                  Binary sync (`--binary`) verifies the signed Ed25519 trust root chain, \
                  channel expiry, monotonic sequence (anti-rollback), revocations, and \
                  release signatures without touching installed packages."
)]
pub struct SyncArgs {
    /// Repository names to synchronize (all configured `[[repos]]` if omitted)
    #[arg(value_name = "REPO", conflicts_with = "binary")]
    pub repos: Vec<String>,

    /// Verify and synchronize the configured [binary] repository channel (ADR-0088)
    #[arg(long, conflicts_with_all = ["force", "rollback"])]
    pub binary: bool,

    /// Select one exact approval ID during `wright sync --binary`
    #[arg(long, value_name = "SHA256", requires = "binary")]
    pub approval_id: Option<String>,

    /// Fetch and validate candidates without changing configured repositories or local trust state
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
pub async fn run(args: SyncArgs, ctx: &Context<'_>) -> Result<()> {
    if args.binary {
        let options = crate::operations::binary::BinarySyncOptions {
            dry_run: args.dry_run,
            json: args.json,
            approval_id: args.approval_id,
        };
        crate::operations::binary::sync_binary(options, ctx.config(), &ctx.db_path, &ctx.root_dir)
            .await?;
        return Ok(());
    }
    let options = crate::operations::sync::SyncOptions {
        repos: args.repos,
        dry_run: args.dry_run,
        force: args.force,
        rollback: args.rollback,
        json: args.json,
    };
    crate::operations::sync::execute_sync(options, ctx.config()).await?;
    Ok(())
}
