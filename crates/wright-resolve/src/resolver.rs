use std::collections::HashSet;
use std::path::PathBuf;

use crate::error::{ResolveError, Result};
use wright_config::GlobalConfig;
use wright_package::store::LocalPackageStore;
use wright_plan::discovery::PlanIndex;
use wright_plan::manifest::PlanManifest;

pub fn plan_search_dirs(config: &GlobalConfig) -> Vec<PathBuf> {
    config.plan_dirs()
}

/// Remote-backed `[[repos]]` entries whose local checkout directory is missing
/// or empty (meaning `wright sync` has not materialized them yet).
pub fn unsynced_remote_repos(config: &GlobalConfig) -> Vec<&str> {
    config
        .repos
        .iter()
        .filter(|repo| repo.sync.is_some())
        .filter(|repo| {
            std::fs::read_dir(&repo.path)
                .ok()
                .and_then(|mut entries| entries.next())
                .is_none()
        })
        .map(|repo| repo.name.as_str())
        .collect()
}

/// Append an actionable `wright sync` hint when a missing target may live in
/// one or more configured remote repositories that have not been synced yet.
pub fn format_missing_target(target: &str, config: &GlobalConfig) -> String {
    let unsynced = unsynced_remote_repos(config);
    if unsynced.is_empty() {
        return target.to_string();
    }
    let label = if unsynced.len() == 1 {
        "unsynced remote repository"
    } else {
        "unsynced remote repositories"
    };
    format!(
        "{target} ({label}: {}; run `wright sync`)",
        unsynced.join(", ")
    )
}

pub fn enrich_target_not_found(err: ResolveError, config: &GlobalConfig) -> ResolveError {
    match err {
        ResolveError::TargetNotFound(target) => {
            ResolveError::TargetNotFound(format_missing_target(&target, config))
        }
        other => other,
    }
}

/// Folio search directories: `<root>/folios` of every plan root, in plan
/// root precedence order (ADR-0067).
pub fn folio_search_dirs(config: &GlobalConfig) -> Vec<PathBuf> {
    wright_plan::repo::folio_dirs(&plan_search_dirs(config))
}

pub fn setup_part_store(config: &GlobalConfig) -> Result<LocalPackageStore> {
    let mut store = LocalPackageStore::for_arch(&config.general.arch);
    store.add_search_dir(config.general.packages_dir.clone());
    Ok(store)
}

pub fn resolve_targets(
    targets: &[String],
    index: &PlanIndex,
    plan_dirs: &[PathBuf],
) -> Result<HashSet<PathBuf>> {
    let mut plans_to_build = HashSet::new();

    for target in targets {
        let clean_target = target.trim();
        if clean_target.is_empty() {
            continue;
        }

        if let Some(path) = index.path_for(clean_target)? {
            plans_to_build.insert(path);
        } else {
            let plan_path = PathBuf::from(clean_target);
            let manifest_path = if plan_path.is_file() {
                plan_path
            } else {
                plan_path.join("plan.toml")
            };

            if manifest_path.exists() {
                plans_to_build.insert(manifest_path);
            } else {
                let mut found = false;
                for plans_dir in plan_dirs {
                    let candidate = plans_dir.join(clean_target).join("plan.toml");
                    if candidate.exists() {
                        PlanManifest::from_file(&candidate).map_err(|e| {
                            ResolveError::context(
                                format!("failed to parse plan '{}'", clean_target),
                                e,
                            )
                        })?;
                        plans_to_build.insert(candidate);
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Err(ResolveError::TargetNotFound(clean_target.to_string()));
                }
            }
        }
    }

    Ok(plans_to_build)
}
