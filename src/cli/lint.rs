use clap::Args;

#[cfg(with_handlers)]
use crate::config::GlobalConfig;
#[cfg(with_handlers)]
use crate::error::Result;

#[derive(Args)]
#[command(
    long_about = "Validate plan.toml syntax, schema, and dependency graph invariants statically.\n\n\
                  Purely static: never touches the installed-state database or live filesystem. \
                  For live installed-file checksum verification, use `wright doctor --verify`."
)]
pub struct LintArgs {
    /// Plan names, paths or @folios to validate (all plans if omitted)
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Require pinned sources on targets and a resolvable dependency closure
    #[arg(long)]
    pub strict: bool,

    /// Emit one machine-readable report, including when lint finds errors
    #[arg(long)]
    pub json: bool,
}

#[cfg(with_handlers)]
pub async fn run(args: LintArgs, config: &GlobalConfig) -> Result<()> {
    crate::operations::lint::execute_lint(args.targets, args.strict, args.json, config).await
}
