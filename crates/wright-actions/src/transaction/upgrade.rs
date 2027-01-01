use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use tracing::{debug, info, warn};

use crate::error::{Result, WrightError};
use crate::transaction::context::TransactionContext;
use crate::transaction::fs::{collect_config_paths, collect_file_entries, copy_entries_to_root};
use crate::transaction::hooks::{log_running_hook, read_hooks, run_deploy_script};
use wright_model::version::Version;
use wright_package::archive;
use wright_registry::database::{FileType, HistoryAction, InstalledDb, PackageUpgrade};

pub async fn upgrade_package(
    db: &InstalledDb,
    part_path: &Path,
    root_dir: &Path,
    force: bool,
    run_hooks: bool,
    session: impl Into<super::InstallSession>,
    ledger_dir: &Path,
) -> Result<()> {
    let temp_dir = super::fs_tx::unpack_upgrade(root_dir)?;

    // Blocking call to extract_package, but it's mainly I/O.
    // We could wrap it in spawn_blocking if it's too slow.
    let (pkginfo, package_hash) = archive::extract_package(part_path, temp_dir.path())?;
    let session = session.into();
    let source = session.source(&pkginfo)?;

    let installed_part = db.get_package(&pkginfo.name).await?.ok_or_else(|| {
        WrightError::UpgradeError(format!(
            "part '{}' is not installed, use install instead",
            pkginfo.name
        ))
    })?;

    let installed_plan = db
        .get_plan_by_id(installed_part.plan_id)
        .await?
        .ok_or_else(|| {
            WrightError::UpgradeError(format!(
                "plan for part '{}' not found in database",
                pkginfo.name
            ))
        })?;

    let installed_epoch = installed_plan.epoch as u32;
    let new_epoch = pkginfo.plan.epoch;
    if !force {
        let is_newer = if new_epoch != installed_epoch {
            new_epoch > installed_epoch
        } else {
            match (
                Version::parse(&installed_plan.version).ok(),
                Version::parse(&pkginfo.plan.version).ok(),
            ) {
                (Some(installed_v), Some(new_v)) => {
                    if new_v != installed_v {
                        new_v > installed_v
                    } else {
                        pkginfo.plan.release > installed_plan.release as u32
                    }
                }
                _ => {
                    // Fallback to string comparison when versions can't be parsed
                    // (e.g., empty versions)
                    let ord = pkginfo.plan.version.cmp(&installed_plan.version);
                    if ord != std::cmp::Ordering::Equal {
                        ord == std::cmp::Ordering::Greater
                    } else {
                        pkginfo.plan.release > installed_plan.release as u32
                    }
                }
            }
        };
        if !is_newer {
            let installed_ver_rel = if installed_plan.version.is_empty() {
                format!("{}", installed_plan.release)
            } else {
                format!("{}-{}", installed_plan.version, installed_plan.release)
            };
            let new_ver_rel = if pkginfo.plan.version.is_empty() {
                format!("{}", pkginfo.plan.release)
            } else {
                format!("{}-{}", pkginfo.plan.version, pkginfo.plan.release)
            };
            return Err(WrightError::UpgradeError(format!(
                "{} {} is not newer than installed {}",
                pkginfo.name, new_ver_rel, installed_ver_rel,
            )));
        }
    }

    let (hooks_content, hooks) = read_hooks(temp_dir.path());
    let mut new_entries = collect_file_entries(temp_dir.path(), &pkginfo)?;
    let existing_files = db.get_files(installed_part.id).await?;
    let activation =
        super::boot::Activation::prepare(root_dir, temp_dir.path(), &existing_files, &new_entries)?;
    if let Some(boot) = &activation {
        new_entries = collect_file_entries(temp_dir.path(), &pkginfo)?;
        boot.order(&mut new_entries);
    }
    let retained =
        super::modules::retain(root_dir, temp_dir.path(), &existing_files, &new_entries)?;

    let incoming_ver_rel = if pkginfo.plan.version.is_empty() {
        pkginfo.plan.release.to_string()
    } else {
        format!("{}-{}", pkginfo.plan.version, pkginfo.plan.release)
    };
    debug!(
        event = "upgrade.upgrading",
        plan_name = %pkginfo.name,
        version = %incoming_ver_rel,
        file_count = new_entries.len(),
        "Upgrading {} to {} ({} files)",
        pkginfo.name,
        incoming_ver_rel,
        new_entries.len(),
    );

    let config_paths = collect_config_paths(&new_entries);

    let file_paths: Vec<&str> = new_entries
        .iter()
        .filter(|e| e.file_type == FileType::File)
        .map(|e| e.path.as_str())
        .collect();
    let owners = db.find_owners_batch(&file_paths).await?;
    let mut shadows = Vec::new();
    let mut divert_paths = HashSet::new();
    let mut diverted_by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in &new_entries {
        if entry.file_type == FileType::File
            && let Some(owner) = owners.get(&entry.path)
            && *owner != pkginfo.name
        {
            if config_paths.contains(&entry.path)
                && tokio::fs::symlink_metadata(root_dir.join(entry.path.trim_start_matches('/')))
                    .await
                    .is_ok()
            {
                // Live config file is handled by three-way merge in `copy_entries_to_root`,
                // so no diversion occurs.
                continue;
            }
            debug!(
                event = "upgrade.file_diverted",
                plan_name = pkginfo.name,
                path = crate::util::compact_path(&entry.path),
                owner,
                "File diverted"
            );
            shadows.push((entry.path.clone(), owner.clone()));
            divert_paths.insert(entry.path.clone());
            diverted_by_owner
                .entry(owner.clone())
                .or_default()
                .push(crate::util::compact_path(&entry.path));
        }
    }

    for (owner, paths) in &diverted_by_owner {
        if paths.len() == 1 {
            warn!(
                event = "upgrade.files_diverted",
                plan_name = pkginfo.name,
                owner = %owner,
                count = 1,
                "Diverted {} from '{owner}' to '{}'",
                paths[0],
                pkginfo.name
            );
        } else {
            warn!(
                event = "upgrade.files_diverted",
                plan_name = pkginfo.name,
                owner = %owner,
                count = paths.len(),
                "Diverted {} files from '{owner}' to '{}' (e.g. {})",
                paths.len(),
                pkginfo.name,
                paths[0]
            );
        }
    }

    let mut tx = TransactionContext::begin(
        db,
        root_dir,
        HistoryAction::Upgrade,
        &pkginfo.name,
        Some(&installed_plan.version),
        Some(&pkginfo.plan.version),
        session.history,
        installed_part.package_hash.as_deref(),
        Some(&package_hash),
    )
    .await?;

    // Hooks and other processes still need the old executables and loader.
    // Journal each replacement at publication time in copy_entries_to_root.
    if run_hooks && let Some(ref script) = hooks.pre_install {
        log_running_hook(&pkginfo.name, "pre_install");
        if let Err(e) = run_deploy_script(script, root_dir, &pkginfo.name, "pre_install").await {
            warn!(event = "upgrade.hook_failed", plan_name = pkginfo.name, hook = "pre_install", error = %e, "Hook failed");
        }
    }

    let original_hashes: std::collections::HashMap<String, String> = existing_files
        .iter()
        .filter(|f| f.file_type == FileType::File)
        .filter_map(|f| f.file_hash.as_ref().map(|h| (f.path.clone(), h.clone())))
        .collect();

    let staged = new_entries.len() - usize::from(activation.is_some());
    let preserved_configs = match copy_entries_to_root(
        &new_entries[..staged],
        temp_dir.path(),
        root_dir,
        tx.fs(),
        &config_paths,
        &original_hashes,
        &divert_paths,
    )
    .await
    {
        Ok(paths) => paths,
        Err(e) => {
            warn!(event = "upgrade.failed_rollback", plan_name = pkginfo.name, error = %e, "Upgrade failed, rolling back");
            tx.rollback().await?;
            return Err(e);
        }
    };

    if let Some(boot) = activation {
        boot.activate(root_dir, temp_dir.path(), tx.fs()).await?;
    }
    for path in preserved_configs {
        warn!(
            event = "upgrade.config_preserved",
            plan_name = pkginfo.name,
            path = %path,
            "Preserved {} (new default saved as .wnew)",
            path
        );
    }

    // Retained files stay in place. Their existing ownership and checksums
    // join the new inventory in the same registry commit as the upgrade.
    new_entries.extend(retained);
    let new_paths: HashSet<&str> = new_entries.iter().map(|e| e.path.as_str()).collect();
    let to_delete_paths: Vec<&str> = existing_files
        .iter()
        .filter(|f| !new_paths.contains(f.path.as_str()) && !f.is_config)
        .map(|f| f.path.as_str())
        .collect();
    let other_owners_map = db
        .get_other_owners_batch(installed_part.id, &to_delete_paths)
        .await?;

    for file in existing_files.iter().rev() {
        if new_paths.contains(file.path.as_str()) {
            continue;
        }

        if file.is_config {
            info!(
                event = "upgrade.config_preserved",
                path = file.path,
                "Preserving config"
            );
            continue;
        }

        let other_owners = other_owners_map
            .get(&file.path)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        if !other_owners.is_empty() {
            debug!(
                event = "upgrade.skip_shared_path",
                path = file.path,
                other_owners = other_owners.join(", "),
                "Path is also owned by others, skipping deletion"
            );
            continue;
        }

        let full_path = root_dir.join(file.path.trim_start_matches('/'));
        match file.file_type {
            FileType::File | FileType::Symlink => {
                // Journal the deletion so a later failure in this same upgrade
                // restores the file instead of leaving it gone.
                tx.fs().back_up(&full_path).await?;
            }
            FileType::Directory => {
                tx.fs().remove_empty_dir(&full_path).await?;
            }
        }
    }

    let plan_source = archive::read_plan_source(temp_dir.path());
    let shadows = shadows
        .into_iter()
        .map(|(path, owner)| {
            let diverted = super::diversion_path(&path, &divert_paths);
            (path, owner, diverted)
        })
        .collect();
    tx.commit_upgrade(PackageUpgrade {
        plan: super::plan_registration(&pkginfo),
        package_id: installed_part.id,
        name: pkginfo.name.clone(),
        hash: package_hash,
        source,
        deploy_scripts: hooks_content,
        files: new_entries,
        dependencies: super::parse_runtime_deps(&pkginfo.runtime_deps),
        conflicts: pkginfo.conflicts.clone(),
        replaces: pkginfo.replaces.clone(),
        shadows,
    })
    .await?;
    super::record_plan_snapshot(&pkginfo, plan_source.as_deref(), ledger_dir);

    if run_hooks && let Some(ref script) = hooks.post_upgrade {
        log_running_hook(&pkginfo.name, "post_upgrade");
        if let Err(e) = run_deploy_script(script, root_dir, &pkginfo.name, "post_upgrade").await {
            warn!(event = "upgrade.hook_failed", plan_name = pkginfo.name, hook = "post_upgrade", error = %e, "Hook failed");
        }
    }

    let installed_ver_rel = if installed_plan.version.is_empty() {
        format!("{}", installed_plan.release)
    } else {
        format!("{}-{}", installed_plan.version, installed_plan.release)
    };
    let new_ver_rel = if pkginfo.plan.version.is_empty() {
        format!("{}", pkginfo.plan.release)
    } else {
        format!("{}-{}", pkginfo.plan.version, pkginfo.plan.release)
    };
    // Rule B: no completion line — the next package's "Upgrading …"
    // (or the workflow's terminal "Finished") implies success.
    info!(
        event = "upgrade.completed",
        plan_name = %pkginfo.name,
        old_version = %installed_ver_rel,
        new_version = %new_ver_rel,
        "upgrade completed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wright_plan::manifest::PlanManifest;
    use wright_registry::database::HistoryStatus;

    fn package(path: &Path, release: u32) -> std::path::PathBuf {
        let manifest = PlanManifest::parse(&format!(
            r#"
name = "runtime"
version = "1.0"
release = {release}
description = "Upgrade test"
license = "MIT"
arch = "x86_64"

[[output]]
name = "runtime"
runtime_deps = ["provider-{release}"]

[pipeline.staging]
script = "true"
"#
        ))
        .unwrap();
        let stage = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(stage.path().join("usr/lib")).unwrap();
        std::fs::write(stage.path().join("usr/lib/runtime"), release.to_string()).unwrap();
        crate::package::create_package(stage.path(), &manifest, path, None).unwrap()
    }

    #[tokio::test]
    async fn errors_at_each_registry_boundary_restore_payload_and_allow_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let db = InstalledDb::open(&dir.path().join("registry.db"))
            .await
            .unwrap();
        let session = wright_registry::database::SessionContext {
            id: "test".into(),
            command: "upgrade runtime".into(),
        };
        let old = package(dir.path(), 1);
        let new = package(dir.path(), 2);
        let file = root.join("usr/lib/runtime");
        crate::transaction::install_package(&db, &old, &root, false, session.clone(), dir.path())
            .await
            .unwrap();
        let original = db.get_package("runtime").await.unwrap().unwrap();
        let original_files = db.get_files(original.id).await.unwrap();
        let original_plan = db.get_plan("runtime").await.unwrap().unwrap();
        let deps = db.get_dependencies(original.id).await.unwrap();
        for failure in [
            "UPDATE ON packages",
            "DELETE ON files",
            "DELETE ON dependencies",
            "UPDATE ON history WHEN NEW.status='completed'",
        ] {
            db.write(move |conn| {
                conn.execute_batch(&format!(
                    "CREATE TEMP TRIGGER interrupt_upgrade BEFORE {failure}
                     BEGIN SELECT RAISE(ABORT, 'injected error'); END;"
                ))?;
                Ok(())
            })
            .await
            .unwrap();
            let err = upgrade_package(&db, &new, &root, false, false, session.clone(), dir.path())
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("injected error"),
                "{failure}: {err}"
            );
            db.write(|conn| {
                conn.execute_batch("DROP TRIGGER interrupt_upgrade")?;
                Ok(())
            })
            .await
            .unwrap();
            let plan = db.get_plan("runtime").await.unwrap().unwrap();
            assert_eq!(plan.release, 1);
            assert_eq!(plan.plan_checksum, original_plan.plan_checksum);
            assert_eq!(
                db.get_package("runtime")
                    .await
                    .unwrap()
                    .unwrap()
                    .package_hash,
                original.package_hash
            );
            let files = db.get_files(original.id).await.unwrap();
            assert_eq!(files.len(), original_files.len());
            for (before, after) in original_files.iter().zip(files) {
                assert_eq!(before.file_hash, after.file_hash);
            }
            assert_eq!(
                db.get_dependencies(original.id).await.unwrap()[0].name,
                deps[0].name
            );
            assert_eq!(std::fs::read(&file).unwrap(), b"1");
            assert!(
                db.get_history(Some("runtime"))
                    .await
                    .unwrap()
                    .iter()
                    .filter(|record| record.action == HistoryAction::Upgrade)
                    .all(|record| record.status == HistoryStatus::RolledBack)
            );
        }
        upgrade_package(&db, &new, &root, false, false, session, dir.path())
            .await
            .unwrap();
        assert_eq!(std::fs::read(file).unwrap(), b"2");
        assert_eq!(db.get_plan("runtime").await.unwrap().unwrap().release, 2);
        assert_eq!(
            db.get_dependencies(original.id).await.unwrap()[0].name,
            "provider-2"
        );
        assert_eq!(
            crate::transaction::recover_transactions(&root, &db)
                .await
                .unwrap(),
            0
        );
    }
}
