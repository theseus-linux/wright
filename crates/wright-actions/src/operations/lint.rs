use crate::config::GlobalConfig;
use crate::error::Result;
use crate::resolve;
use crate::util::timing::WorkflowTiming;
use serde_json::json;

/// Validate plan manifests and dependency graphs without opening a database.
pub async fn execute_lint(
    targets: Vec<String>,
    strict: bool,
    json: bool,
    config: &GlobalConfig,
) -> Result<()> {
    let t0 = WorkflowTiming::new();
    if !json {
        if targets.is_empty() {
            crate::cli_action!("lint", "all plans");
        } else {
            crate::cli_action!("lint", "{} target(s)", targets.len());
        }
    }
    let report = resolve::lint_with_policy(config, &targets, strict)
        .unwrap_or_else(|e| resolve::LintReport::failure(e.to_string()));
    if json {
        let diagnostics: Vec<_> = report
            .diagnostics
            .iter()
            .map(|finding| {
                let d = &finding.diagnostic;
                json!({
                    "plan": finding.plan,
                    "code": d.code,
                    "level": d.level.to_string(),
                    "message": d.message,
                    "help": d.help,
                })
            })
            .collect();
        crate::operations::print_json(&json!({
            "strict": strict,
            "linted": report.linted,
            "error_count": report.error_count,
            "warning_count": report.warning_count,
            "diagnostics": diagnostics,
            "cycles": report.cycles,
        }))?;
    } else {
        for line in &report.lines {
            crate::outln!("{line}");
        }
    }
    if report.error_count > 0 {
        return Err(crate::error::WrightError::ValidationError(format!(
            "lint failed: lint found {} error(s)",
            report.error_count
        )));
    }
    if !json {
        crate::cli_action!(
            "done",
            "{} plans checked  {} warning(s)  {}",
            report.linted,
            report.warning_count,
            crate::util::timing::format_duration(t0.elapsed()),
        );
    }
    Ok(())
}
