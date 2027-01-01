mod boot;
mod context;
mod fs;
mod fs_tx;
mod hooks;
mod install;
mod modules;
mod remove;
mod upgrade;
mod verify;

use crate::error::{Result, WrightError};
use std::collections::HashMap;
use std::sync::Arc;
use wright_package::archive::PackageInfo;
use wright_registry::database::{InstalledDb, Origin, PackageSource, SessionContext};

pub use context::TransactionContext;
pub use fs_tx::{FsIntent, FsTransaction, recover_all as recover_transactions};
pub use hooks::get_hook;
pub(crate) use install::constraint_satisfied;
pub use install::{
    InstallPlan, install_package, install_package_with_origin, install_packages,
    install_packages_with_explicit_targets,
};
pub use remove::{
    PackageRef, RemovalBatch, cascade_remove_list, order_removal_batch, remove_package,
};
pub use upgrade::upgrade_package;
pub use verify::verify_package;

/// Delivery facts are supplied by the resolver, never by an archive's own
/// claims or by parsing the history command. Direct archives use the default.
#[derive(Clone)]
pub struct InstallSession {
    history: SessionContext,
    sources: Arc<HashMap<String, PackageSource>>,
    binary: Option<PackageSource>,
}

impl From<SessionContext> for InstallSession {
    fn from(history: SessionContext) -> Self {
        Self {
            history,
            sources: Arc::default(),
            binary: None,
        }
    }
}

impl InstallSession {
    pub(crate) fn plans(history: SessionContext, sources: HashMap<String, PackageSource>) -> Self {
        Self {
            history,
            sources: Arc::new(sources),
            binary: None,
        }
    }

    pub(crate) fn archives(history: SessionContext, binary: Option<PackageSource>) -> Self {
        Self {
            history,
            sources: Arc::default(),
            binary,
        }
    }

    fn source(&self, info: &PackageInfo) -> Result<PackageSource> {
        let recorded = info
            .provenance
            .as_ref()
            .and_then(|p| p.plan_checksum.clone());
        let mut source = if let Some(binary) = &self.binary {
            // The selected release authenticated these archive bytes. Keep
            // the relative locator only for that release's own repository.
            // Never obtain the update authority from a package.
            let mut verified = binary.clone();
            if let Some(recipe) = &info.provenance
                && recipe.recipe_repo.is_some()
                && recipe.recipe_repo == binary.repo
                && let Some(path) = &recipe.recipe_path
                && !path.chars().any(char::is_control)
                && path.split('/').all(|c| !matches!(c, "" | "." | ".."))
                && path.rsplit('/').next() == Some("plan.toml")
            {
                verified.path = Some(path.clone());
            }
            verified
        } else if let Some(source) = self.sources.get(&info.plan.name) {
            if source.kind == wright_registry::database::SourceKind::Archive && recorded.is_none() {
                // Legacy unbound pools may still deploy but cannot
                // establish the identity of a recipe repository.
                return Ok(PackageSource::archive(&info.plan.arch));
            }
            if recorded.is_none() || source.plan_checksum != recorded {
                return Err(WrightError::ValidationError(format!(
                    "plan checksum changed for {}",
                    info.name
                )));
            }
            source.clone()
        } else {
            PackageSource::archive(&info.plan.arch)
        };
        source.plan_checksum = recorded;
        if source.arch != info.plan.arch && info.plan.arch != "any" {
            return Err(WrightError::ValidationError(format!(
                "source architecture mismatch for {}",
                info.name
            )));
        }
        source.arch.clone_from(&info.plan.arch);
        Ok(source)
    }
}

/// Persist the plan-level projection carried by a part archive.
///
/// The mapping belongs to the engine: archive and persistence types remain
/// independent sibling boundaries. `plan_source` is the raw `.PLANSRC`
/// member read back from the extracted archive (ADR-0033); when both it and
/// a plan checksum are present, the snapshot is recorded into the file
/// ledger (ADR-0041) so the exact plan content survives later source edits.
pub(super) async fn ensure_plan_registered(
    db: &InstalledDb,
    pkginfo: &PackageInfo,
    plan_source: Option<&str>,
    ledger_dir: &std::path::Path,
) -> Result<i64> {
    let id = db
        .ensure_plan_registered(plan_registration(pkginfo))
        .await?;
    record_plan_snapshot(pkginfo, plan_source, ledger_dir);
    Ok(id)
}

fn plan_registration(pkginfo: &PackageInfo) -> wright_registry::database::RegisterPlan<'_> {
    let provenance = pkginfo.provenance.as_ref().map(|provenance| {
        wright_registry::database::NewPlanProvenance {
            plan_checksum: provenance.plan_checksum.as_deref(),
            source_checksums: &provenance.source_checksums,
            wright_version: &provenance.wright_version,
            isolation: &provenance.isolation,
        }
    });

    wright_registry::database::RegisterPlan {
        plan: wright_registry::database::NewPlan {
            name: &pkginfo.plan.name,
            version: &pkginfo.plan.version,
            release: pkginfo.plan.release,
            epoch: pkginfo.plan.epoch,
            arch: &pkginfo.plan.arch,
        },
        provenance,
    }
}

fn record_plan_snapshot(
    pkginfo: &PackageInfo,
    plan_source: Option<&str>,
    ledger_dir: &std::path::Path,
) {
    if let (Some(checksum), Some(source)) = (
        pkginfo
            .provenance
            .as_ref()
            .and_then(|p| p.plan_checksum.as_deref()),
        plan_source,
    ) {
        // Advisory like the rest of the ledger: a deploy must not fail
        // because an audit file could not be written.
        if let Err(e) = wright_ledger::record_plan_snapshot(
            ledger_dir,
            &pkginfo.plan.name,
            checksum,
            source,
            None,
        ) {
            tracing::warn!(
                event = "ledger.snapshot_failed",
                plan_name = %pkginfo.plan.name,
                error = %e,
                "could not record plan-source snapshot"
            );
        }
    }
}

/// Guard against silently re-parenting a deployed part onto another plan.
///
/// Part names and plan names are independent namespaces: an archive for part
/// `x` built from plan `b` would otherwise take over the record of a part `x`
/// deployed from plan `a`, rewriting its `plan_id` and leaving plan `a`
/// behind as an empty shell. Re-parenting proceeds only when the incoming
/// archive declares the part in `replaces` (the documented rename/migration
/// path) or when the operation is forced — and the forced path warns loudly.
/// External placeholders (`wright db provide`) are exempt: they carry no
/// provenance and exist to be replaced by a real deployment.
pub(super) async fn guard_plan_reparent(
    db: &InstalledDb,
    pkginfo: &PackageInfo,
    force: bool,
) -> Result<()> {
    let Some(installed) = db.get_package(&pkginfo.name).await? else {
        return Ok(());
    };
    if installed.origin == Origin::External {
        return Ok(());
    }
    let installed_plan = db.get_plan_by_id(installed.plan_id).await?.ok_or_else(|| {
        WrightError::InstallError(format!(
            "plan for part '{}' not found in database",
            pkginfo.name
        ))
    })?;
    if installed_plan.name == pkginfo.plan.name {
        return Ok(());
    }
    if pkginfo.replaces.iter().any(|name| name == &pkginfo.name) {
        return Ok(());
    }
    if force {
        crate::cli_warn!(
            "part '{}' is deployed from plan '{}'; forcibly re-parenting it to plan '{}'",
            pkginfo.name,
            installed_plan.name,
            pkginfo.plan.name
        );
        return Ok(());
    }
    Err(WrightError::InstallError(format!(
        "part '{}' is deployed from plan '{}'; refusing to re-parent it to plan '{}'. \
         Remove it first (`wright remove {}`) or declare `replaces = [\"{}\"]` in plan '{}'.",
        pkginfo.name,
        installed_plan.name,
        pkginfo.plan.name,
        pkginfo.name,
        pkginfo.name,
        pkginfo.plan.name,
    )))
}

fn diversion_path(path: &str, diverted: &std::collections::HashSet<String>) -> Option<String> {
    diverted
        .contains(path)
        .then(|| format!("{path}.wright-diverted"))
}

/// Record shadowed-file diversions and return parsed runtime dependencies for
/// a newly deployed or upgraded part.
pub(super) async fn record_shadowed_files(
    db: &InstalledDb,
    package_id: i64,
    shadows: &[(String, String)],
    divert_paths: &std::collections::HashSet<String>,
) -> Result<()> {
    for (path, owner_name) in shadows {
        if let Some(owner_part) = db.get_package(owner_name).await? {
            let diverted_to = diversion_path(path, divert_paths);
            if let Err(error) = db
                .record_shadowed_file(path, owner_part.id, package_id, diverted_to.as_deref())
                .await
            {
                tracing::warn!(
                    path = %path,
                    owner = %owner_name,
                    error = %error,
                    "failed to record shadowed file"
                );
            }
        }
    }
    Ok(())
}

/// Convert raw `PackageInfo::runtime_deps` strings into registry `Dependency` rows.
///
/// Edges key on the deployed part (output) name: `plan:output` deps are stored
/// as their output component so dependent/orphan queries match them literally.
pub(super) fn parse_runtime_deps(
    runtime_deps: &[String],
) -> Vec<wright_registry::database::Dependency> {
    runtime_deps
        .iter()
        .map(|d| {
            let (name, constraint) =
                wright_model::version::parse_dependency(d).unwrap_or_else(|_| (d.clone(), None));
            wright_registry::database::Dependency {
                name: wright_model::version::dep_output_name(&name).to_string(),
                version_constraint: constraint.map(|c| c.to_string()),
            }
        })
        .collect()
}

pub mod dag;

#[cfg(test)]
mod tests {
    use super::*;
    use wright_package::archive::PlanMetadata;
    use wright_registry::database::{NewPackage, NewPlan};

    fn reparent_partinfo(plan_name: &str, replaces: &[&str]) -> PackageInfo {
        PackageInfo {
            name: "x".to_string(),
            build_date: "1970-01-01".to_string(),
            runtime_deps: Vec::new(),
            replaces: replaces.iter().map(|name| name.to_string()).collect(),
            conflicts: Vec::new(),
            backup_files: Vec::new(),
            plan: PlanMetadata {
                name: plan_name.to_string(),
                version: "1.0.0".to_string(),
                release: 1,
                epoch: 0,
                arch: "x86_64".to_string(),
            },
            provenance: None,
        }
    }

    async fn db_with_deployed_part(plan_name: &str, package_name: &str) -> InstalledDb {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: plan_name,
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        db.insert_package(NewPackage {
            name: package_name,
            plan_id,
            ..Default::default()
        })
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn same_plan_redeploy_proceeds() {
        let db = db_with_deployed_part("a", "x").await;
        guard_plan_reparent(&db, &reparent_partinfo("a", &[]), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn different_plan_without_replaces_or_force_errors() {
        let db = db_with_deployed_part("a", "x").await;
        let err = guard_plan_reparent(&db, &reparent_partinfo("b", &[]), false)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("plan 'a'") && msg.contains("plan 'b'"),
            "error should name both plans, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn different_plan_with_replaces_proceeds() {
        let db = db_with_deployed_part("a", "x").await;
        guard_plan_reparent(&db, &reparent_partinfo("b", &["x"]), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn different_plan_with_force_proceeds() {
        let db = db_with_deployed_part("a", "x").await;
        guard_plan_reparent(&db, &reparent_partinfo("b", &[]), true)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn external_placeholder_is_exempt() {
        // A `wright db provide` placeholder carries no provenance; deploying the
        // real part over it is the intended un-provide flow.
        let db = InstalledDb::open_in_memory().await.unwrap();
        db.provide_package("x", "1.0").await.unwrap();
        guard_plan_reparent(&db, &reparent_partinfo("b", &[]), false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn uninstalled_part_proceeds() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        guard_plan_reparent(&db, &reparent_partinfo("b", &[]), false)
            .await
            .unwrap();
    }
}
