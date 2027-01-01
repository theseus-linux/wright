use std::collections::HashSet;
use std::path::Path;

use crate::config::GlobalConfig;
use crate::error::{Diagnostic, Result, WrightError};
use crate::operations::install::{InstallRequest, execute_install, manifest_part_names};
use crate::resolve::{
    DepDomain, MatchPolicy, ResolveOptions, format_missing_target, plan_search_dirs,
    resolve_build_set,
};
use wright_model::version::Version;
use wright_package::store::LocalPackageStore;
use wright_plan::discovery::PlanIndex;
use wright_plan::manifest::PlanManifest;
use wright_registry::database::{Origin, PlanRecord, ReadOnlyDb, SourceKind};

pub struct UpgradeRequest<'a> {
    pub targets: Vec<String>,
    pub switching: bool,
    pub force: bool,
    pub fresh: bool,
    pub no_cache: bool,
    pub dry_run: bool,
    pub assume_yes: bool,
    pub rdeps: DepDomain,
    pub deps_depth: Option<usize>,
    pub rdeps_depth: Option<usize>,
    pub no_inhibit_rebuild: bool,
    pub config: &'a GlobalConfig,
    pub db_path: &'a Path,
    pub root_dir: &'a Path,
    pub verbose: u8,
    pub quiet: bool,
    pub part_store: &'a LocalPackageStore,
}

pub async fn execute_upgrade(request: UpgradeRequest<'_>) -> Result<()> {
    let UpgradeRequest {
        mut targets,
        switching,
        force,
        fresh,
        no_cache,
        dry_run,
        assume_yes,
        rdeps,
        deps_depth,
        rdeps_depth,
        no_inhibit_rebuild,
        config,
        db_path,
        root_dir,
        verbose,
        quiet,
        part_store,
    } = request;

    if targets.is_empty() || targets.len() > 1 && targets.iter().any(|t| t == "all") {
        return Err(WrightError::ValidationError(
            "expected plan names or all".into(),
        ));
    }
    if targets == ["all"] {
        targets = select_all(config, db_path, switching, no_cache || force).await?;
    } else if !switching && !force && !no_cache {
        targets = filter_outdated_targets(&targets, config, db_path).await?;
    } else {
        validate_upgrade_targets(&targets, config, db_path).await?;
    }
    if targets.is_empty() {
        if !quiet {
            crate::cli_action!(
                if dry_run { "dry-run" } else { "done" },
                "no source plans selected for update"
            );
        }
        return Ok(());
    }
    if switching {
        targets = installed_consumers(db_path, targets).await?;
    }

    // Resolve build set including link reverse-dependencies.
    // preserve_targets=true so the outdated explicit targets are always rebuilt.
    // If deps_depth is Some, user explicitly requested forward dependency traversal/upgrade.
    let dep_match_policies = if deps_depth.is_some() {
        if force {
            vec![MatchPolicy::All]
        } else {
            vec![MatchPolicy::Outdated]
        }
    } else {
        vec![MatchPolicy::Missing]
    };

    let resolve_opts = ResolveOptions {
        deps: DepDomain::ALL,
        rdeps,
        match_policies: vec![MatchPolicy::Outdated],
        dep_match_policies: Some(dep_match_policies),
        deps_depth,
        rdeps_depth,
        include_targets: true,
        preserve_targets: true,
    };

    let build_set = resolve_build_set(config, db_path, targets.clone(), resolve_opts)
        .await
        .map_err(|e| WrightError::context("resolve upgrade set", e))?;

    if !switching && !rdeps.is_empty() {
        // A consumer missing from the current checkout cannot participate in
        // link expansion. Report it before changing its installed provider.
        let db = ReadOnlyDb::open_read_only(db_path).await?;
        let index = PlanIndex::discover(&plan_search_dirs(config))?;
        for name in &build_set.names {
            for part in db.get_packages_by_plan(name).await? {
                for consumer in db.get_dependents(&part.name).await? {
                    if let Some(owner) = db.get_package_with_plan(&consumer).await?
                        && index.path_for(&owner.plan_name)?.is_none()
                    {
                        return Err(WrightError::ValidationError(format!(
                            "missing plan for installed consumer {consumer} of {}",
                            part.name
                        )));
                    }
                }
            }
        }
    }

    if build_set.names.is_empty() {
        if !quiet {
            crate::cli_action!(
                if dry_run { "dry-run" } else { "done" },
                "nothing to upgrade"
            );
        }
        return Ok(());
    }

    // Run the full install workflow (resolve → preview → forge → seal → deploy)
    // for the resolved set. `--dry-run` reuses the exact same flat preview.
    execute_install(InstallRequest {
        switching,
        targets: build_set.names.clone(),
        deps: DepDomain::ALL,
        rdeps: DepDomain::empty(),
        match_policies: vec![],
        dep_match_policies: None,
        deps_depth: None,
        rdeps_depth: None,
        force,
        clean: force || fresh || no_cache,
        no_cache,
        config,
        db_path,
        root_dir,
        verbose,
        quiet,
        part_store,
        build_opts: None,
        run_hooks: true,
        dry_run,
        assume_yes,
        resolved_build_set: Some(build_set),
        inhibit_rebuild: !no_inhibit_rebuild && config.build.inhibit_abi_rebuild && !no_cache,
        reject_outdated_targets: false,
        package_sets: Vec::new(),
        no_build: false,
    })
    .await
}

/// Decide whether an installed plan is outdated relative to its current plan
/// manifest, taking the manifest as the source of truth. A plan is outdated
/// when the deployed (epoch, version, release) differs, when the manifest
/// content changed since deploy (the recorded checksum covers added/removed
/// outputs, include-pattern edits, dependency changes, etc.), or — for plans
/// deployed before provenance was recorded, which have no checksum — when
/// the declared outputs no longer match the parts registered for the plan.
pub(crate) async fn plan_is_outdated(
    db: &ReadOnlyDb,
    manifest: &PlanManifest,
    plan: &PlanRecord,
) -> Result<bool> {
    let triple_changed = plan.epoch != manifest.metadata.epoch as i64
        || plan.release != manifest.metadata.release as i64
        || plan.version != manifest.metadata.version.as_deref().unwrap_or("");
    if triple_changed {
        return Ok(true);
    }

    if let (Some(deployed), Some(current)) = (&plan.plan_checksum, &manifest.plan_checksum) {
        if deployed != current {
            return Ok(true);
        }

        // `plan.toml` is byte-identical, but a plan is more than its plan.toml:
        // `[[sources]] type = "local"` files live beside it and are build inputs
        // (ADR-0055). Without this check the plan reports "already up to date"
        // while its installed parts still carry the previous file's bytes.
        if let Some(recorded) = &plan.source_checksums
            && let Ok(current_sources) =
                crate::operations::doctor::plan_drift::current_source_provenance(manifest)
            && crate::operations::doctor::plan_drift::source_provenance_drifted(
                recorded,
                &current_sources,
            ) == Some(true)
        {
            return Ok(true);
        }

        return Ok(false);
    }

    // Legacy deployments carry no plan checksum: fall back to comparing the
    // manifest's declared outputs against the registered parts.
    let expected: HashSet<String> = manifest_part_names(manifest).into_iter().collect();
    let installed: HashSet<String> = db
        .get_packages_by_plan(&plan.name)
        .await?
        .into_iter()
        .map(|p| p.name)
        .collect();
    Ok(expected != installed)
}

async fn validate_upgrade_targets(
    targets: &[String],
    config: &GlobalConfig,
    db_path: &Path,
) -> Result<()> {
    let db = ReadOnlyDb::open_read_only(db_path)
        .await
        .map_err(|e| WrightError::context("open database", e))?;

    let plan_dirs = plan_search_dirs(config);
    let index = PlanIndex::discover(&plan_dirs)?;

    for target in targets {
        let plan_path = match index.path_for(target)? {
            Some(p) => p,
            None => {
                return Err(WrightError::ValidationError(format!(
                    "Target not found: {}",
                    format_missing_target(target, config)
                )));
            }
        };

        let manifest = match PlanManifest::from_file_for_arch(&plan_path, &config.general.arch) {
            Ok(m) => m,
            Err(e) => {
                return Err(WrightError::context(
                    format!("failed to parse plan {target}"),
                    e,
                ));
            }
        };

        if db.get_plan(&manifest.metadata.name).await?.is_none() {
            return Err(WrightError::diagnostic(
                Diagnostic::new(format!("plan '{target}' is not installed"))
                    .help(format!("run `wright install {target}` to install it")),
            ));
        }
    }

    Ok(())
}

/// Filter explicit targets to only those whose plan manifest differs from the
/// deployed version.
async fn filter_outdated_targets(
    targets: &[String],
    config: &GlobalConfig,
    db_path: &Path,
) -> Result<Vec<String>> {
    let db = ReadOnlyDb::open_read_only(db_path)
        .await
        .map_err(|e| WrightError::context("open database", e))?;

    let plan_dirs = plan_search_dirs(config);
    let index = PlanIndex::discover(&plan_dirs)?;

    let mut outdated = Vec::new();
    for target in targets {
        let plan_path = match index.path_for(target)? {
            Some(p) => p,
            None => {
                return Err(WrightError::ValidationError(format!(
                    "Target not found: {}",
                    format_missing_target(target, config)
                )));
            }
        };

        let manifest = PlanManifest::from_file_for_arch(&plan_path, &config.general.arch)?;

        // Look up the registered plan record (not a part). For multi-output
        // plans the output parts are named after their `[[output]]` entries
        // (e.g. `gcc-libs`, `gcc-dev`) and need not include the plan name
        // itself, so a part lookup keyed on the plan name would miss them and
        // wrongly report the target as not installed. The `plans` table is
        // keyed by plan name and tracks the deployed version regardless of how
        // many outputs the plan produces.
        let plan = match db.get_plan(&manifest.metadata.name).await? {
            Some(p) => p,
            None => {
                return Err(WrightError::diagnostic(
                    Diagnostic::new(format!("plan '{target}' is not installed"))
                        .help(format!("run `wright install {target}` to install it")),
                ));
            }
        };

        if plan_is_outdated(&db, &manifest, &plan).await? {
            outdated.push(target.clone());
        }
    }

    Ok(outdated)
}

/// The active checkout cannot describe an old consumer that was removed or
/// renamed. Use the installed edges as well as the resolver's new link graph.
async fn installed_consumers(db_path: &Path, mut targets: Vec<String>) -> Result<Vec<String>> {
    let db = ReadOnlyDb::open_read_only(db_path).await?;
    let owners: std::collections::HashMap<_, _> = db
        .list_packages()
        .await?
        .into_iter()
        .map(|p| (p.name, p.plan_name))
        .collect();
    let mut selected: HashSet<_> = targets.iter().cloned().collect();
    let mut i = 0;
    while i < targets.len() {
        for part in db.get_packages_by_plan(&targets[i]).await? {
            for dependent in db.get_dependents(&part.name).await? {
                let owner = owners.get(&dependent).ok_or_else(|| {
                    WrightError::ValidationError(format!(
                        "unresolved installed consumer {dependent}"
                    ))
                })?;
                if selected.insert(owner.clone()) {
                    targets.push(owner.clone());
                }
            }
        }
        i += 1;
    }
    Ok(targets)
}

async fn select_all(
    config: &GlobalConfig,
    db_path: &Path,
    switching: bool,
    rebuild: bool,
) -> Result<Vec<String>> {
    let db = ReadOnlyDb::open_read_only(db_path).await?;
    let index = PlanIndex::discover(&plan_search_dirs(config))?;
    let mut names = Vec::new();
    for plan in db.list_plans().await? {
        let parts = db.get_packages_by_plan(&plan.name).await?;
        if parts.iter().all(|p| p.origin == Origin::External) {
            continue;
        }
        let mut binary = false;
        let mut tracked = false;
        for part in parts {
            if let Some(source) = db.get_package_source(&part.name).await? {
                binary |= source.kind == SourceKind::Binary;
                tracked |= source.kind == SourceKind::Source;
            }
        }
        if binary && !switching {
            continue;
        }
        let Some(path) = index.path_for(&plan.name)? else {
            if switching || tracked {
                return Err(WrightError::ValidationError(format!(
                    "missing plan for installed {}",
                    plan.name
                )));
            }
            tracing::warn!(plan_name = %plan.name, "skipping untracked package without local plan");
            continue;
        };
        let manifest = PlanManifest::from_file_for_arch(&path, &config.general.arch)?;
        if rebuild || plan_is_outdated(&db, &manifest, &plan).await? {
            names.push(plan.name);
        }
    }
    Ok(names)
}

/// Apply the same checks to explicit targets and every implicit rebuild before
/// any build or deployment. A plan snapshot embedded in a part is never executed.
pub(crate) async fn check_candidate(
    db: &ReadOnlyDb,
    config: &GlobalConfig,
    path: &Path,
    switching: bool,
) -> Result<()> {
    let arch = &config.general.arch;
    let manifest = PlanManifest::from_file_for_arch(path, arch)?;
    let meta = &manifest.metadata;
    let name = &meta.name;
    if switching {
        crate::operations::doctor::plan_drift::current_source_provenance(&manifest)
            .map_err(|err| WrightError::context(format!("check source inputs for {name}"), err))?;
    }
    let outputs = manifest_part_names(&manifest);
    if switching {
        for output in &outputs {
            if let Some(owner) = db.get_package_with_plan(output).await?
                && owner.plan_name != *name
            {
                return Err(WrightError::ValidationError(format!(
                    "cannot transfer {name}: output {output} belongs to {}",
                    owner.plan_name
                )));
            }
        }
    }
    let Some(current) = db.get_plan(name).await? else {
        return Ok(());
    };
    let fail = |reason: &str| WrightError::ValidationError(format!("{name}: {reason}"));
    if current.arch != *arch {
        return Err(fail("installed architecture differs from build target"));
    }
    let version = meta.version.as_deref().unwrap_or("");
    let order = i64::from(meta.epoch).cmp(&current.epoch);
    if order.is_lt()
        || (order.is_eq()
            && if version == current.version {
                i64::from(meta.release) < current.release
            } else {
                (Version::parse(version)?, i64::from(meta.release))
                    < (Version::parse(&current.version)?, current.release)
            })
    {
        return Err(fail("refusing to downgrade installed plan"));
    }
    let repo_id = super::provenance::plan_repo(config, path)?;
    for part in db.get_packages_by_plan(name).await? {
        if part.origin == Origin::External {
            return Err(fail("cannot take over an external package"));
        }
        if switching && !outputs.contains(&part.name) {
            return Err(fail(&format!("missing installed output {}", part.name)));
        }
        if let Some(previous) = db.get_package_source(&part.name).await? {
            if previous.kind == SourceKind::Binary && !switching {
                return Err(fail("tracks binary releases; use wright switch --source"));
            }
            if let Some(repo) = previous.repo
                && repo_id.as_ref() != Some(&repo)
            {
                return Err(fail(&format!(
                    "expected plan repository {repo}, refusing repository change"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::filter_outdated_targets;
    use crate::config::GlobalConfig;
    use wright_registry::database::{InstalledDb, NewPackage, NewPlan};

    #[tokio::test]
    async fn explicit_multi_output_plan_is_detected_as_outdated() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("split-plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            plan_dir.join("plan.toml"),
            r#"
name = "split-plan"
version = "2.0.0"
release = 1
description = "split plan"
license = "MIT"
arch = "x86_64"

[[output]]
name = "split-runtime"
description = "runtime output"
include = ["/usr/lib/**"]

[[output]]
name = "split-devel"
description = "development output"
include = ["/usr/include/**"]
"#,
        )
        .unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "split-plan",
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        for output in ["split-runtime", "split-devel"] {
            db.insert_package(NewPackage {
                name: output,
                plan_id,
                ..Default::default()
            })
            .await
            .unwrap();
        }
        assert!(db.get_package("split-plan").await.unwrap().is_none());
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        let outdated = filter_outdated_targets(&["split-plan".to_string()], &config, &db_path)
            .await
            .unwrap();
        assert_eq!(outdated, ["split-plan"]);
    }

    #[tokio::test]
    async fn uninstalled_plan_target_fails_with_clear_error() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("my-app");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            plan_dir.join("plan.toml"),
            r#"
name = "my-app"
version = "1.0.0"
release = 1
description = "app"
license = "MIT"
arch = "x86_64"
"#,
        )
        .unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        let err = filter_outdated_targets(&["my-app".to_string()], &config, &db_path)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("is not installed"),
            "expected 'is not installed', got: {err}"
        );
    }

    /// Same manifest version as deployed, but the plan gained an output and
    /// the deployment predates provenance recording (no plan checksum): the
    /// output-set fallback must flag the plan as outdated.
    #[tokio::test]
    async fn added_output_without_version_bump_is_detected_as_outdated() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("split-plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            plan_dir.join("plan.toml"),
            r#"
name = "split-plan"
version = "1.0.0"
release = 1
description = "split plan"
license = "MIT"
arch = "x86_64"

[[output]]
name = "split-runtime"
description = "runtime output"
include = ["/usr/lib/**"]

[[output]]
name = "split-devel"
description = "development output"
include = ["/usr/include/**"]
"#,
        )
        .unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "split-plan",
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        // Only the runtime output is deployed; split-devel was added later.
        db.insert_package(NewPackage {
            name: "split-runtime",
            plan_id,
            ..Default::default()
        })
        .await
        .unwrap();
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        let outdated = filter_outdated_targets(&["split-plan".to_string()], &config, &db_path)
            .await
            .unwrap();
        assert_eq!(outdated, ["split-plan"]);
    }

    /// Same version triple, but the recorded plan checksum no longer matches
    /// the manifest on disk (e.g. an output was added): outdated.
    #[tokio::test]
    async fn changed_plan_checksum_is_detected_as_outdated() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("solo");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            plan_dir.join("plan.toml"),
            r#"
name = "solo"
version = "1.0.0"
release = 1
description = "solo plan"
license = "MIT"
arch = "x86_64"
"#,
        )
        .unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "solo",
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        db.insert_package(NewPackage {
            name: "solo",
            plan_id,
            ..Default::default()
        })
        .await
        .unwrap();
        db.set_plan_provenance(
            plan_id,
            wright_registry::database::NewPlanProvenance {
                plan_checksum: Some(
                    "0000000000000000000000000000000000000000000000000000000000000000",
                ),
                source_checksums: &[],
                wright_version: "test",
                isolation: "none",
            },
        )
        .await
        .unwrap();
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        let outdated = filter_outdated_targets(&["solo".to_string()], &config, &db_path)
            .await
            .unwrap();
        assert_eq!(outdated, ["solo"]);
    }

    /// ADR-0055: `plan.toml` is byte-identical, but a `[[sources]] type =
    /// "local"` file bundled with the plan changed. The plan is drift and must
    /// be selected, or `wright upgrade` would report "already up to date" and
    /// ship the previous bytes.
    #[tokio::test]
    async fn edited_local_source_is_detected_as_outdated() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("solo");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let plan_path = plan_dir.join("plan.toml");
        std::fs::write(
            &plan_path,
            r#"
name = "solo"
version = "1.0.0"
release = 1
description = "solo plan"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "local"
path = "solo.service"
"#,
        )
        .unwrap();
        std::fs::write(plan_dir.join("solo.service"), "ExecStart=/bin/old\n").unwrap();

        let manifest = wright_plan::manifest::PlanManifest::from_file(&plan_path).unwrap();
        let checksum = manifest.plan_checksum.clone().unwrap();
        // What the sealed parts recorded: the original file's content address.
        let recorded =
            crate::operations::doctor::plan_drift::current_source_provenance(&manifest).unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "solo",
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        db.insert_package(NewPackage {
            name: "solo",
            plan_id,
            ..Default::default()
        })
        .await
        .unwrap();
        db.set_plan_provenance(
            plan_id,
            wright_registry::database::NewPlanProvenance {
                plan_checksum: Some(&checksum),
                source_checksums: &recorded,
                wright_version: "test",
                isolation: "none",
            },
        )
        .await
        .unwrap();
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        // plan.toml untouched, source untouched: up to date.
        let outdated = filter_outdated_targets(&["solo".to_string()], &config, &db_path)
            .await
            .unwrap();
        assert!(outdated.is_empty(), "expected up to date, got {outdated:?}");

        // Only the bundled file's bytes move.
        std::fs::write(plan_dir.join("solo.service"), "ExecStart=/bin/new\n").unwrap();
        let outdated = filter_outdated_targets(&["solo".to_string()], &config, &db_path)
            .await
            .unwrap();
        assert_eq!(outdated, ["solo"]);
    }

    /// Same version triple and a matching plan checksum: up to date.
    #[tokio::test]
    async fn matching_plan_checksum_is_up_to_date() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("solo");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let plan_path = plan_dir.join("plan.toml");
        std::fs::write(
            &plan_path,
            r#"
name = "solo"
version = "1.0.0"
release = 1
description = "solo plan"
license = "MIT"
arch = "x86_64"
"#,
        )
        .unwrap();
        let checksum = wright_plan::manifest::PlanManifest::from_file(&plan_path)
            .unwrap()
            .plan_checksum
            .unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "solo",
                version: "1.0.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        db.insert_package(NewPackage {
            name: "solo",
            plan_id,
            ..Default::default()
        })
        .await
        .unwrap();
        db.set_plan_provenance(
            plan_id,
            wright_registry::database::NewPlanProvenance {
                plan_checksum: Some(&checksum),
                source_checksums: &[],
                wright_version: "test",
                isolation: "none",
            },
        )
        .await
        .unwrap();
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        let outdated = filter_outdated_targets(&["solo".to_string()], &config, &db_path)
            .await
            .unwrap();
        assert!(outdated.is_empty());
    }

    #[tokio::test]
    async fn install_rejects_outdated_installed_target_and_points_to_upgrade() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        let plan_dir = plans_dir.join("optics");
        std::fs::create_dir_all(&plan_dir).unwrap();
        std::fs::write(
            plan_dir.join("plan.toml"),
            r#"
name = "optics"
version = "0.0.81"
release = 1
description = "optics plan"
license = "MIT"
arch = "x86_64"
"#,
        )
        .unwrap();

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "optics",
                version: "0.0.80",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        db.insert_package(NewPackage {
            name: "optics",
            plan_id,
            ..Default::default()
        })
        .await
        .unwrap();
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;
        config.general.packages_dir = temp.path().join("parts");
        let part_store = wright_package::store::LocalPackageStore::new();

        let err = super::execute_install(super::InstallRequest {
            targets: vec!["optics".to_string()],
            deps: crate::resolve::DepDomain::ALL,
            rdeps: crate::resolve::DepDomain::empty(),
            match_policies: vec![crate::resolve::MatchPolicy::Missing],
            dep_match_policies: None,
            deps_depth: None,
            rdeps_depth: None,
            force: true,
            clean: true,
            no_cache: false,
            config: &config,
            db_path: &db_path,
            root_dir: temp.path(),
            verbose: 0,
            quiet: true,
            part_store: &part_store,
            build_opts: None,
            run_hooks: false,
            dry_run: true,
            assume_yes: true,
            switching: false,
            resolved_build_set: None,
            inhibit_rebuild: false,
            reject_outdated_targets: true,
            package_sets: Vec::new(),
            no_build: false,
        })
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("optics"), "unexpected error: {msg}");
        assert!(
            msg.contains("wright upgrade optics"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn upgrade_with_empty_rdeps_skips_link_dependents() {
        let temp = tempfile::tempdir().unwrap();
        let plans_dir = temp.path().join("plans");
        for (name, version, link_dep) in [
            ("optics", "0.0.81", None),
            ("sigil", "1.4.0", Some("optics")),
        ] {
            let dir = plans_dir.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let link_line = match link_dep {
                Some(dep) => format!("link_deps = [\"{dep}\"]\n"),
                None => String::new(),
            };
            std::fs::write(
                dir.join("plan.toml"),
                format!(
                    r#"
name = "{name}"
version = "{version}"
release = 1
description = "{name} plan"
license = "MIT"
arch = "x86_64"
{link_line}"#
                ),
            )
            .unwrap();
        }

        let db_path = temp.path().join("wright.db");
        let db = InstalledDb::open(&db_path).await.unwrap();
        for (name, version) in [("optics", "0.0.80"), ("sigil", "1.4.0")] {
            let plan_id = db
                .insert_plan(NewPlan {
                    name,
                    version,
                    release: 1,
                    epoch: 0,
                    arch: "x86_64",
                })
                .await
                .unwrap();
            db.insert_package(NewPackage {
                name,
                plan_id,
                ..Default::default()
            })
            .await
            .unwrap();
        }
        drop(db);

        let mut config = GlobalConfig::default();
        config.general.plans_dir = plans_dir;

        let with_rdeps = crate::resolve::resolve_build_set(
            &config,
            &db_path,
            vec!["optics".to_string()],
            crate::resolve::ResolveOptions {
                deps: crate::resolve::DepDomain::ALL,
                rdeps: crate::resolve::DepDomain::LINK,
                match_policies: vec![crate::resolve::MatchPolicy::Outdated],
                dep_match_policies: Some(vec![crate::resolve::MatchPolicy::Missing]),
                deps_depth: None,
                rdeps_depth: None,
                include_targets: true,
                preserve_targets: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(with_rdeps.names, vec!["optics", "sigil"]);

        let without_rdeps = crate::resolve::resolve_build_set(
            &config,
            &db_path,
            vec!["optics".to_string()],
            crate::resolve::ResolveOptions {
                deps: crate::resolve::DepDomain::ALL,
                rdeps: crate::resolve::DepDomain::empty(),
                match_policies: vec![crate::resolve::MatchPolicy::Outdated],
                dep_match_policies: Some(vec![crate::resolve::MatchPolicy::Missing]),
                deps_depth: None,
                rdeps_depth: None,
                include_targets: true,
                preserve_targets: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(without_rdeps.names, vec!["optics"]);
    }
}
