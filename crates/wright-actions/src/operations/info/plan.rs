use std::path::Path;

use crate::error::{Result, WrightError};
use crate::identify::{Identifier, ResolvedTarget};
use wright_registry::database::ReadOnlyDb;

/// Print the plan-source snapshot recorded when the plan's parts were
/// sealed (ADR-0033, ledger layout ADR-0041). Text mode emits the exact
/// plan.toml bytes so the output can round-trip onto disk
/// (`wright info zlib --plan > plan.toml`).
pub async fn execute_plan(
    db: &ReadOnlyDb,
    ledger_dir: &Path,
    name: &str,
    json: bool,
) -> Result<()> {
    let target = crate::identify::resolve(db, &Identifier::parse(name)?).await?;
    let name = match &target {
        ResolvedTarget::Output { part } => &part.plan_name,
        ResolvedTarget::Plan { plan, .. } => &plan.name,
    };
    let mut checksums = std::collections::BTreeSet::new();
    for part in target.parts() {
        let checksum = match db.get_package_source(&part.name).await? {
            Some(delivery) => delivery.plan_checksum,
            None => db
                .get_plan_by_id(part.plan_id)
                .await?
                .and_then(|p| p.plan_checksum),
        };
        checksums.insert(checksum);
    }
    if checksums.len() > 1 {
        return Err(WrightError::ValidationError(format!(
            "installed outputs of '{name}' have different snapshots, specify {name}:<output>"
        )));
    }
    let (checksum, source) = plan_snapshot(ledger_dir, name, checksums.pop_first().flatten())?;
    print_snapshot(name, &checksum, &source, json)
}

pub fn execute_archive(path: &Path, json: bool) -> Result<()> {
    let info = wright_package::archive::read_pkginfo(path)?;
    let checksum = info
        .provenance
        .and_then(|p| p.plan_checksum)
        .ok_or_else(|| WrightError::ValidationError("archive lacks a plan checksum".into()))?;
    let source = wright_package::archive::read_archive_plansrc(path)?.ok_or_else(|| {
        WrightError::ValidationError("archive lacks a .PLANSRC plan snapshot".into())
    })?;
    print_snapshot(&info.plan.name, &checksum, &source, json)
}

fn print_snapshot(name: &str, checksum: &str, source: &str, json: bool) -> Result<()> {
    if crate::util::checksum::sha256_bytes(source.as_bytes()) != checksum {
        return Err(WrightError::ValidationError(format!(
            "plan snapshot checksum mismatch for '{name}'"
        )));
    }

    if json {
        #[derive(serde::Serialize)]
        struct PlanSnapshot<'a> {
            plan: &'a str,
            checksum: &'a str,
            source: &'a str,
        }
        crate::operations::print_json(&PlanSnapshot {
            plan: name,
            checksum,
            source,
        })
    } else {
        crate::out!("{}", source);
        Ok(())
    }
}

/// Look up the recorded plan-source snapshot for an installed plan.
/// Returns `(plan_checksum, plan_source)`.
fn plan_snapshot(
    ledger_dir: &Path,
    name: &str,
    checksum: Option<String>,
) -> Result<(String, String)> {
    let checksum = checksum.ok_or_else(|| {
        WrightError::ValidationError(format!(
            "plan '{}' has no recorded provenance (packages built before ADR-0023); \
             rebuild and reinstall to record one",
            name
        ))
    })?;

    let source =
        wright_ledger::plan_snapshot_source(ledger_dir, name, &checksum).ok_or_else(|| {
            WrightError::ValidationError(format!(
                "no plan-source snapshot recorded for '{}' (packages built before ADR-0033); \
                 rebuild and reinstall to record one",
                name
            ))
        })?;

    Ok((checksum, source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wright_registry::database::{InstalledDb, NewPlan, NewPlanProvenance, RegisterPlan};

    async fn lookup(db: &ReadOnlyDb, ledger: &Path, name: &str) -> Result<(String, String)> {
        let plan = db
            .get_plan(name)
            .await?
            .ok_or_else(|| WrightError::PackageNotFound(name.into()))?;
        plan_snapshot(ledger, name, plan.plan_checksum)
    }

    async fn register_plan(
        db: &InstalledDb,
        ledger_dir: &Path,
        name: &str,
        checksum: Option<&str>,
        snapshot: Option<&str>,
    ) {
        db.ensure_plan_registered(RegisterPlan {
            plan: NewPlan {
                name,
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            },
            provenance: checksum.map(|sum| NewPlanProvenance {
                plan_checksum: Some(sum),
                source_checksums: &[],
                wright_version: "test",
                isolation: "none",
            }),
        })
        .await
        .unwrap();
        if let (Some(sum), Some(source)) = (checksum, snapshot) {
            wright_ledger::record_plan_snapshot(ledger_dir, name, sum, source, None).unwrap();
        }
    }

    #[tokio::test]
    async fn snapshot_returns_recorded_source() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let ledger = tempfile::tempdir().unwrap();
        register_plan(
            &db,
            ledger.path(),
            "demo",
            Some("deadbeef"),
            Some("release = 1\n"),
        )
        .await;

        let (checksum, source) = lookup(&db, ledger.path(), "demo").await.unwrap();
        assert_eq!(checksum, "deadbeef");
        assert_eq!(source, "release = 1\n");
    }

    #[tokio::test]
    async fn unknown_plan_is_not_found() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let ledger = tempfile::tempdir().unwrap();
        let err = lookup(&db, ledger.path(), "ghost").await.unwrap_err();
        assert!(
            matches!(err, WrightError::PackageNotFound(_)),
            "got: {}",
            err
        );
    }

    #[tokio::test]
    async fn missing_checksum_or_snapshot_is_a_clear_error() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let ledger = tempfile::tempdir().unwrap();
        register_plan(&db, ledger.path(), "ancient", None, None).await;
        let err = lookup(&db, ledger.path(), "ancient").await.unwrap_err();
        assert!(
            matches!(err, WrightError::ValidationError(_)),
            "got: {}",
            err
        );

        register_plan(&db, ledger.path(), "pre-snapshot", Some("deadbeef"), None).await;
        let err = lookup(&db, ledger.path(), "pre-snapshot")
            .await
            .unwrap_err();
        assert!(
            matches!(err, WrightError::ValidationError(_)),
            "got: {}",
            err
        );
    }
}
