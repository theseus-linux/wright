use crate::config::GlobalConfig;
use crate::error::Result;
use crate::resolve;
use crate::util::timing::WorkflowTiming;

/// Validate `plan.toml` manifests and dependency graphs statically (zero DB access).
pub async fn execute_lint(targets: Vec<String>, config: &GlobalConfig) -> Result<()> {
    let t0 = WorkflowTiming::new();
    if targets.is_empty() {
        crate::cli_action!("lint", "all plans");
    } else {
        crate::cli_action!("lint", "{} plan(s)", targets.len());
    }
    let report = resolve::lint_dependency_graph_for_targets(config, &targets)
        .map_err(|e| crate::error::WrightError::ValidationError(format!("lint failed: {}", e)))?;
    for line in &report.lines {
        crate::outln!("{line}");
    }
    if report.error_count > 0 {
        return Err(crate::error::WrightError::ValidationError(format!(
            "lint failed: lint found {} error(s)",
            report.error_count
        )));
    }
    crate::cli_action!(
        "done",
        "{} plans clean  {}",
        report.linted,
        crate::util::timing::format_duration(t0.elapsed()),
    );
    Ok(())
}
