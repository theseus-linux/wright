use crate::error::{Result, WrightError};
use crate::transaction::fs_tx::FsTransaction;
use crate::util::checksum;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;
use wright_part::archive::{PartInfo, is_archive_metadata};
use wright_registry::database::{FileEntry, FileType};

pub(super) fn collect_file_entries(
    extract_dir: &Path,
    partinfo: &PartInfo,
) -> Result<Vec<FileEntry>> {
    // Collect paths first (serial, preserves deterministic order).
    let raw: Vec<_> = WalkDir::new(extract_dir)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let rel = e.path().strip_prefix(extract_dir).unwrap_or(e.path());
            !rel.as_os_str().is_empty() && !is_archive_metadata(rel)
        })
        .collect();

    // Still using serial or rayon for checksums because it's CPU bound.
    // For now, let's keep it simple.
    let backup_set: HashSet<&str> = partinfo
        .backup_files
        .iter()
        .map(|s| s.trim_start_matches('/'))
        .filter(|s| !s.is_empty())
        .collect();
    let mut entries = Vec::new();

    for entry in raw {
        let relative = entry
            .path()
            .strip_prefix(extract_dir)
            .unwrap_or(entry.path());
        let relative_str = relative.to_string_lossy().to_string();
        let file_path = format!("/{}", relative_str);

        let metadata = entry
            .path()
            .symlink_metadata()
            .map_err(|e| WrightError::context("failed to get metadata", e))?;

        let file_type = if metadata.is_dir() {
            FileType::Directory
        } else if metadata.file_type().is_symlink() {
            FileType::Symlink
        } else {
            FileType::File
        };

        let file_hash = match file_type {
            FileType::File => checksum::sha256_file(entry.path()).ok(),
            FileType::Symlink => std::fs::read_link(entry.path())
                .ok()
                .map(|t| t.to_string_lossy().to_string()),
            FileType::Directory => None,
        };

        let is_config = backup_set.contains(relative_str.as_str());

        let mode = metadata.permissions().mode();
        let file_mode = match file_type {
            FileType::Directory => {
                Some(wright_part::compression::canonicalize_dir_mode(mode) as i64)
            }
            FileType::File => Some(wright_part::compression::canonicalize_file_mode(mode) as i64),
            FileType::Symlink => Some(mode as i64),
        };

        entries.push(FileEntry {
            path: file_path,
            file_hash,
            file_size: if file_type == FileType::File {
                Some(metadata.len() as i64)
            } else {
                None
            },
            file_type,
            file_mode,
            is_config,
        });
    }

    Ok(entries)
}

pub(super) fn collect_config_paths(new_entries: &[FileEntry]) -> HashSet<String> {
    new_entries
        .iter()
        .filter(|e| e.is_config && e.file_type == FileType::File)
        .map(|e| e.path.clone())
        .collect()
}

fn wnew_side_path(dest_path: &Path) -> PathBuf {
    let mut new_name = dest_path.as_os_str().to_owned();
    new_name.push(".wnew");
    PathBuf::from(new_name)
}

/// Remove a stale `<path>.wnew` regular file inside the transaction so that
/// rollback restores it if the operation later fails.
async fn remove_obsolete_wnew(dest_path: &Path, tx: &mut FsTransaction) -> Result<()> {
    let side_path = wnew_side_path(dest_path);
    if let Ok(side_meta) = tokio::fs::symlink_metadata(&side_path).await
        && side_meta.is_file()
    {
        tx.back_up(&side_path).await?;
    }
    Ok(())
}

/// Move `src` to `dst`, using rename(2) when possible (same filesystem) and
/// falling back to copy+delete when crossing filesystem boundaries (EXDEV).
async fn move_or_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(src, dst).await {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            if tokio::fs::metadata(dst).await.is_ok()
                || tokio::fs::symlink_metadata(dst).await.is_ok()
            {
                let _ = tokio::fs::remove_file(dst).await;
            }
            tokio::fs::copy(src, dst).await?;
            let _ = tokio::fs::remove_file(src).await;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

// Bound both journal buffering and how far we look ahead. Never prewrite
// across an overwrite: its backup, diversion or .wnew may change later paths.
const CREATE_BATCH_SIZE: usize = 256;

/// A dangling link is an existing destination. Only ENOENT permits
/// journaling a new name.
async fn destination_metadata(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(WrightError::context(
            format!("failed to inspect {}", path.display()),
            e,
        )),
    }
}

async fn prepare_absent_prefix<'a>(
    entries: impl Iterator<Item = &'a FileEntry>,
    root: &Path,
    tx: &FsTransaction,
) -> Result<usize> {
    let mut paths = Vec::new();
    for entry in entries.take(CREATE_BATCH_SIZE) {
        let path = root.join(entry.path.trim_start_matches('/'));
        if destination_metadata(&path).await?.is_some() {
            break;
        }
        paths.push((path, entry.file_type == FileType::Directory));
        // Creating a symlink can change where a later path resolves. Never
        // give crash recovery an unchecked name to unlink through that link.
        if entry.file_type == FileType::Symlink {
            break;
        }
    }
    let count = paths.len();
    if count != 0 {
        tx.prepare_creations(paths)?;
    }
    Ok(count)
}

/// Install `entries` into `root_dir`, journaling every mutation through the
/// unified [`FsTransaction`] so the whole operation can be undone.
///
/// Overwritten content is backed up via `fs.back_up` (a same-inode move into
/// the transaction's backup store under the root) rather than copied into a
/// temporary directory, so a crashed install's data survives a reboot.
pub(super) async fn copy_entries_to_root(
    entries: &[FileEntry],
    extract_dir: &Path,
    root_dir: &Path,
    tx: &mut FsTransaction,
    config_paths: &HashSet<String>,
    original_hashes: &HashMap<String, String>,
    divert_paths: &HashSet<String>,
) -> Result<Vec<String>> {
    // Create directories before files and links. Both phases retain their
    // original traversal order, so reverse replay visits children first.
    let dirs = entries
        .iter()
        .filter(|e| e.file_type == FileType::Directory);
    let files = entries
        .iter()
        .filter(|e| e.file_type != FileType::Directory);
    let mut ordered = dirs.chain(files);
    let mut preserved_configs = Vec::new();
    let mut remaining = 0;
    while let Some(entry) = ordered.next() {
        if remaining == 0 {
            remaining =
                prepare_absent_prefix(std::iter::once(entry).chain(ordered.clone()), root_dir, tx)
                    .await?;
        }
        let prepared = remaining > 0;
        remaining = remaining.saturating_sub(1);
        let relative = entry.path.trim_start_matches('/');
        let dest_path = root_dir.join(relative);
        let existing = destination_metadata(&dest_path).await?;
        if prepared && existing.is_some() {
            return Err(WrightError::DeployError(format!(
                "destination appeared during deploy: {}",
                dest_path.display()
            )));
        }
        if entry.file_type == FileType::Directory {
            if prepared || tokio::fs::metadata(&dest_path).await.is_err() {
                tokio::fs::create_dir_all(&dest_path).await.map_err(|e| {
                    WrightError::context(
                        format!("failed to create directory {}", dest_path.display()),
                        e,
                    )
                })?;
                tx.finish_creation(dest_path.clone(), true, prepared)?;
            }
            // Normalize directory permissions on rootfs to ensure traversability (0755),
            // preventing ambient sudo umask (0077) from polluting rootfs directories.
            let target_mode = match entry.file_mode {
                Some(m) => wright_part::compression::canonicalize_dir_mode(m as u32),
                None => 0o755,
            };
            let _ = tokio::fs::set_permissions(
                &dest_path,
                std::fs::Permissions::from_mode(target_mode),
            )
            .await;
            continue;
        }

        let src_path = extract_dir.join(relative);

        if entry.file_type == FileType::Symlink {
            let link_target: PathBuf = match entry.file_hash {
                Some(ref target) => PathBuf::from(target),
                None => match tokio::fs::read_link(&src_path).await {
                    Ok(t) => t,
                    Err(e) => {
                        return Err(WrightError::context(
                            format!("failed to read symlink {}", src_path.display()),
                            e,
                        ));
                    }
                },
            };

            if let Some(existing_meta) = existing {
                if existing_meta.file_type().is_symlink() {
                    if let Ok(target) = tokio::fs::read_link(&dest_path).await {
                        tx.record_symlink_replaced(
                            dest_path.clone(),
                            target.to_string_lossy().into_owned(),
                        )?;
                    }
                    if let Err(e) = tokio::fs::remove_file(&dest_path).await {
                        return Err(WrightError::context(
                            format!("failed to remove existing symlink {}", dest_path.display()),
                            e,
                        ));
                    }
                } else if existing_meta.is_file() {
                    tx.back_up(&dest_path).await?;
                } else if existing_meta.file_type().is_dir()
                    && let Err(e) = tokio::fs::remove_dir_all(&dest_path).await
                {
                    return Err(WrightError::context(
                        format!(
                            "failed to remove existing directory {}",
                            dest_path.display()
                        ),
                        e,
                    ));
                }
            }

            if let Err(e) = tokio::fs::symlink(&link_target, &dest_path).await {
                return Err(WrightError::context(
                    format!(
                        "failed to create symlink {} -> {}",
                        dest_path.display(),
                        link_target.display()
                    ),
                    e,
                ));
            }
            tx.finish_creation(dest_path, false, prepared)?;
        } else {
            // Regular file
            if config_paths.contains(&entry.path)
                && let Some(ref existing_meta) = existing
            {
                // Three-way config merge (original / current / incoming):
                // - current == incoming: already identical on disk -> silent no-op.
                // - current == original: untouched by user -> silently update in place.
                // - incoming == original: default unchanged -> silently keep user's file.
                // - otherwise (3-way conflict, fresh install over differing file, or
                //   non-regular file such as a user symlink): preserve live file and
                //   write the incoming default alongside as `<name>.wnew`.
                let new_hash = entry.file_hash.as_deref();
                let orig_hash = original_hashes.get(&entry.path).map(String::as_str);
                let curr_hash = if existing_meta.is_file() {
                    checksum::sha256_file(&dest_path).ok()
                } else {
                    None
                };

                if existing_meta.is_file()
                    && curr_hash.is_some()
                    && curr_hash.as_deref() == new_hash
                {
                    // On-disk file already matches incoming default; clean up any obsolete `.wnew`.
                    remove_obsolete_wnew(&dest_path, tx).await?;
                } else if existing_meta.is_file()
                    && orig_hash.is_some()
                    && curr_hash.as_deref() == orig_hash
                {
                    // User never modified this config file; silently update to new default.
                    tx.back_up(&dest_path).await?;
                    move_or_copy(&src_path, &dest_path).await.map_err(|e| {
                        WrightError::context(
                            format!(
                                "failed to install {} to {}",
                                src_path.display(),
                                dest_path.display()
                            ),
                            e,
                        )
                    })?;
                    if let Some(mode) = entry.file_mode {
                        let sanitized =
                            wright_part::compression::canonicalize_file_mode(mode as u32);
                        let _ = tokio::fs::set_permissions(
                            &dest_path,
                            std::fs::Permissions::from_mode(sanitized),
                        )
                        .await;
                    }
                    tx.record_created(dest_path.clone(), false)?;
                    remove_obsolete_wnew(&dest_path, tx).await?;
                } else if existing_meta.is_file() && orig_hash.is_some() && new_hash == orig_hash {
                    // Package default did not change; silently preserve user's edits
                    // (and leave any existing `.wnew` intact for the user to finish merging).
                } else {
                    // Genuine conflict: preserve live file and write `<name>.wnew`.
                    let side_path = wnew_side_path(&dest_path);
                    if let Ok(side_meta) = tokio::fs::symlink_metadata(&side_path).await {
                        if side_meta.is_file() {
                            tx.back_up(&side_path).await?;
                        } else if side_meta.file_type().is_symlink() {
                            if let Ok(target) = tokio::fs::read_link(&side_path).await {
                                tx.record_symlink_replaced(
                                    side_path.clone(),
                                    target.to_string_lossy().into_owned(),
                                )?;
                            }
                            let _ = tokio::fs::remove_file(&side_path).await;
                        }
                    }
                    move_or_copy(&src_path, &side_path).await.map_err(|e| {
                        WrightError::context(format!("failed to write {}", side_path.display()), e)
                    })?;
                    if let Some(mode) = entry.file_mode {
                        let sanitized =
                            wright_part::compression::canonicalize_file_mode(mode as u32);
                        let _ = tokio::fs::set_permissions(
                            &side_path,
                            std::fs::Permissions::from_mode(sanitized),
                        )
                        .await;
                    }
                    tx.record_created(side_path, false)?;
                    preserved_configs.push(entry.path.clone());
                }
            } else if divert_paths.contains(&entry.path) {
                let mut divert_name = dest_path.as_os_str().to_owned();
                divert_name.push(".wright-diverted");
                let divert_path = PathBuf::from(divert_name);

                if existing.is_some() {
                    tx.move_aside(&dest_path, &divert_path).await?;
                }

                move_or_copy(&src_path, &dest_path).await.map_err(|e| {
                    WrightError::context(
                        format!(
                            "failed to install {} to {}",
                            src_path.display(),
                            dest_path.display()
                        ),
                        e,
                    )
                })?;
                if let Some(mode) = entry.file_mode {
                    let sanitized = wright_part::compression::canonicalize_file_mode(mode as u32);
                    let _ = tokio::fs::set_permissions(
                        &dest_path,
                        std::fs::Permissions::from_mode(sanitized),
                    )
                    .await;
                }
                tx.finish_creation(dest_path, false, prepared)?;
            } else {
                if let Some(existing_meta) = existing {
                    if existing_meta.is_file() {
                        tx.back_up(&dest_path).await?;
                    } else if existing_meta.file_type().is_symlink() {
                        if let Ok(target) = tokio::fs::read_link(&dest_path).await {
                            tx.record_symlink_replaced(
                                dest_path.clone(),
                                target.to_string_lossy().into_owned(),
                            )?;
                        }
                        let _ = tokio::fs::remove_file(&dest_path).await;
                    } else if existing_meta.is_dir() {
                        let _ = tokio::fs::remove_dir_all(&dest_path).await;
                    }
                }

                move_or_copy(&src_path, &dest_path).await.map_err(|e| {
                    WrightError::context(
                        format!(
                            "failed to install {} to {}",
                            src_path.display(),
                            dest_path.display()
                        ),
                        e,
                    )
                })?;
                if let Some(mode) = entry.file_mode {
                    let sanitized = wright_part::compression::canonicalize_file_mode(mode as u32);
                    let _ = tokio::fs::set_permissions(
                        &dest_path,
                        std::fs::Permissions::from_mode(sanitized),
                    )
                    .await;
                }
                tx.finish_creation(dest_path, false, prepared)?;
            }
        }
    }

    Ok(preserved_configs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::{FsIntent, recover_transactions};
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;
    use wright_part::archive::{ARCHIVE_METADATA_FILES, PartInfo, PlanMetadata};
    use wright_registry::database::InstalledDb;

    fn dummy_partinfo() -> PartInfo {
        PartInfo {
            name: "test-pkg".to_string(),
            build_date: "2025-01-01".to_string(),
            runtime_deps: vec![],
            replaces: vec![],
            conflicts: vec![],
            backup_files: vec!["/etc/app.conf".to_string()],
            plan: PlanMetadata {
                name: "test-pkg".to_string(),
                version: "1.0.0".to_string(),
                release: 1,
                epoch: 0,
                arch: "x86_64".to_string(),
            },
            provenance: None,
        }
    }

    #[test]
    fn deploy_invariant_filters_all_root_metadata_and_preserves_payload() {
        let extract = tempdir().unwrap();
        let partinfo = dummy_partinfo();

        // 1. Populate normal payload
        std::fs::create_dir_all(extract.path().join("usr/bin")).unwrap();
        std::fs::write(extract.path().join("usr/bin/my-binary"), b"ELF content").unwrap();

        std::fs::create_dir_all(extract.path().join("etc")).unwrap();
        std::fs::write(extract.path().join("etc/app.conf"), "setting = 1").unwrap();

        // 2. Populate payload sharing name with metadata in subdirectory
        std::fs::create_dir_all(extract.path().join("usr/share/doc")).unwrap();
        std::fs::write(
            extract.path().join("usr/share/doc/.ABIINFO"),
            "nested abi docs",
        )
        .unwrap();

        // 3. Populate ALL root archive protocol metadata files in extract dir
        for name in ARCHIVE_METADATA_FILES {
            std::fs::write(
                extract.path().join(name),
                format!("metadata content for {}", name),
            )
            .unwrap();
        }

        // 4. Collect file entries
        let entries =
            collect_file_entries(extract.path(), &partinfo).expect("collect_file_entries");

        // Verify: None of the root metadata files are collected into entries
        for name in ARCHIVE_METADATA_FILES {
            let forbidden_path = format!("/{}", name);
            assert!(
                !entries.iter().any(|e| e.path == forbidden_path),
                "{} leaked into collected deploy FileEntry!",
                forbidden_path
            );
        }

        // Verify: No entry whatsoever matches is_archive_metadata
        assert!(
            !entries
                .iter()
                .any(|e| is_archive_metadata(Path::new(&e.path))),
            "no entry in FileEntry should match is_archive_metadata"
        );

        // Verify: Real payload is preserved
        assert!(entries.iter().any(|e| e.path == "/usr/bin/my-binary"));
        assert!(
            entries
                .iter()
                .any(|e| e.path == "/etc/app.conf" && e.is_config)
        );
        assert!(
            entries.iter().any(|e| e.path == "/usr/share/doc/.ABIINFO"),
            "nested file /usr/share/doc/.ABIINFO must be preserved as payload"
        );
    }

    #[tokio::test]
    async fn fresh_tree_journals_and_rolls_back_files_links_and_directories() {
        let root = tempdir().unwrap();
        let extract = tempdir().unwrap();
        let payload = extract.path().join("usr/share/data");
        std::fs::create_dir_all(&payload).unwrap();
        for i in 0..256 {
            std::fs::write(payload.join(format!("item-{i}")), b"new").unwrap();
        }
        symlink("item-0", payload.join("link")).unwrap();
        let entries = collect_file_entries(extract.path(), &dummy_partinfo()).unwrap();
        let mut tx = FsTransaction::begin(root.path(), "fresh", &[]).unwrap();
        copy_entries_to_root(
            &entries,
            extract.path(),
            root.path(),
            &mut tx,
            &HashSet::new(),
            &HashMap::new(),
            &HashSet::new(),
        )
        .await
        .unwrap();
        let journal = root
            .path()
            .join("var/lib/wright/rollback/tx-fresh/journal.jsonl");
        let lines = std::fs::read_to_string(journal).unwrap();
        assert_eq!(lines.lines().count(), 1 + entries.len());
        assert_eq!(
            std::fs::read(root.path().join("usr/share/data/link")).unwrap(),
            b"new"
        );
        tx.rollback_blocking();
        assert!(!root.path().join("usr").exists());
    }

    #[tokio::test]
    async fn journal_write_failure_prevents_the_first_creation() {
        let root = tempdir().unwrap();
        let extract = tempdir().unwrap();
        std::fs::create_dir(extract.path().join("new")).unwrap();
        std::fs::write(extract.path().join("new/data"), b"payload").unwrap();
        let entries = collect_file_entries(extract.path(), &dummy_partinfo()).unwrap();
        let mut tx = FsTransaction::begin(root.path(), "failed", &[]).unwrap();
        let journal = root
            .path()
            .join("var/lib/wright/rollback/tx-failed/journal.jsonl");
        std::fs::remove_file(&journal).unwrap();
        std::fs::create_dir(&journal).unwrap();

        let err = copy_entries_to_root(
            &entries,
            extract.path(),
            root.path(),
            &mut tx,
            &HashSet::new(),
            &HashMap::new(),
            &HashSet::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("transaction journal"));
        assert!(!root.path().join("new").exists());
        assert!(extract.path().join("new/data").exists());
    }

    #[tokio::test]
    async fn crash_recovers_partial_batch_and_earlier_overwrites() {
        let root = tempdir().unwrap();
        let extract = tempdir().unwrap();
        let dest = root.path();
        let src = extract.path();
        std::fs::write(dest.join("a"), b"original").unwrap();
        symlink("missing", dest.join("b")).unwrap();
        std::fs::write(dest.join("c"), b"diverted").unwrap();
        std::fs::create_dir(src.join("new")).unwrap();
        for path in ["a", "b", "c", "new/one", "new/two", "new/unreached"] {
            std::fs::write(src.join(path), b"incoming").unwrap();
        }
        let entries = collect_file_entries(src, &dummy_partinfo()).unwrap();
        std::fs::remove_file(src.join("new/two")).unwrap();
        let mut tx =
            FsTransaction::begin(dest, "partial", &[FsIntent::install("app", Some("new"))])
                .unwrap();
        let err = copy_entries_to_root(
            &entries,
            src,
            dest,
            &mut tx,
            &HashSet::new(),
            &HashMap::new(),
            &HashSet::from(["/c".to_string()]),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("new/two"));
        assert!(dest.join("new/one").is_file());
        assert!(!dest.join("new/unreached").exists());
        let journal = dest.join("var/lib/wright/rollback/tx-partial/journal.jsonl");
        assert!(
            std::fs::read_to_string(journal)
                .unwrap()
                .contains("new/unreached")
        );
        std::mem::forget(tx); // simulate a crash before rollback

        let db = InstalledDb::open_in_memory().await.unwrap();
        assert_eq!(recover_transactions(dest, &db).await.unwrap(), 1);
        assert_eq!(std::fs::read(dest.join("a")).unwrap(), b"original");
        assert_eq!(
            std::fs::read_link(dest.join("b")).unwrap(),
            Path::new("missing")
        );
        assert_eq!(std::fs::read(dest.join("c")).unwrap(), b"diverted");
        assert!(!dest.join("c.wright-diverted").exists());
        assert!(!dest.join("new").exists());
        assert_eq!(recover_transactions(dest, &db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn crash_after_new_link_cannot_unlink_an_existing_file_through_it() {
        let root = tempdir().unwrap();
        let dest = root.path();
        std::fs::create_dir(dest.join("saved")).unwrap();
        std::fs::write(dest.join("saved/data"), b"keep").unwrap();
        symlink("a", dest.join("b")).unwrap();
        let extract = tempdir().unwrap();
        symlink("saved", extract.path().join("a")).unwrap();
        std::fs::create_dir(extract.path().join("b")).unwrap();
        std::fs::write(extract.path().join("b/data"), b"new").unwrap();
        let entries = collect_file_entries(extract.path(), &dummy_partinfo()).unwrap();
        let files = entries
            .iter()
            .filter(|e| e.file_type != FileType::Directory);
        let tx =
            FsTransaction::begin(dest, "link", &[FsIntent::install("app", Some("new"))]).unwrap();
        assert!(!dest.join("b/data").exists());
        assert_eq!(prepare_absent_prefix(files, dest, &tx).await.unwrap(), 1);
        symlink("saved", dest.join("a")).unwrap();
        assert!(dest.join("b/data").exists());
        std::mem::forget(tx);

        let db = InstalledDb::open_in_memory().await.unwrap();
        assert_eq!(recover_transactions(dest, &db).await.unwrap(), 1);
        assert_eq!(std::fs::read(dest.join("saved/data")).unwrap(), b"keep");
        assert!(!dest.join("a").is_symlink());
        assert!(dest.join("b").is_symlink());
    }

    #[tokio::test]
    async fn copy_entries_three_way_config_emits_preserved_only_on_conflict() {
        let root = tempdir().unwrap();
        let etc = root.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();

        let make_extract = |content: &str| {
            let dir = tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("etc")).unwrap();
            std::fs::write(dir.path().join("etc/app.conf"), content).unwrap();
            let entries = collect_file_entries(dir.path(), &dummy_partinfo()).unwrap();
            (dir, entries)
        };

        let hash_of = |s: &str| {
            let dir = tempdir().unwrap();
            let p = dir.path().join("f");
            std::fs::write(&p, s).unwrap();
            checksum::sha256_file(&p).unwrap()
        };

        let config_paths: HashSet<String> = ["/etc/app.conf".to_string()].into_iter().collect();
        let divert_paths = HashSet::new();

        // 1. current == incoming -> empty preserved_configs (no warning)
        std::fs::write(etc.join("app.conf"), "v2").unwrap();
        let (ext, entries) = make_extract("v2");
        let mut tx = FsTransaction::begin(root.path(), "test", &[]).unwrap();
        let preserved = copy_entries_to_root(
            &entries,
            ext.path(),
            root.path(),
            &mut tx,
            &config_paths,
            &HashMap::new(),
            &divert_paths,
        )
        .await
        .unwrap();
        tx.commit();
        assert!(preserved.is_empty());

        // 2. current == original -> silent update, empty preserved_configs (no warning)
        std::fs::write(etc.join("app.conf"), "v1").unwrap();
        let (ext, entries) = make_extract("v2");
        let mut orig = HashMap::new();
        orig.insert("/etc/app.conf".to_string(), hash_of("v1"));
        let mut tx = FsTransaction::begin(root.path(), "test", &[]).unwrap();
        let preserved = copy_entries_to_root(
            &entries,
            ext.path(),
            root.path(),
            &mut tx,
            &config_paths,
            &orig,
            &divert_paths,
        )
        .await
        .unwrap();
        tx.commit();
        assert!(preserved.is_empty());
        assert_eq!(std::fs::read_to_string(etc.join("app.conf")).unwrap(), "v2");

        // 3. incoming == original -> silent preserve, empty preserved_configs (no warning)
        std::fs::write(etc.join("app.conf"), "custom").unwrap();
        let (ext, entries) = make_extract("v2");
        let mut orig = HashMap::new();
        orig.insert("/etc/app.conf".to_string(), hash_of("v2"));
        let mut tx = FsTransaction::begin(root.path(), "test", &[]).unwrap();
        let preserved = copy_entries_to_root(
            &entries,
            ext.path(),
            root.path(),
            &mut tx,
            &config_paths,
            &orig,
            &divert_paths,
        )
        .await
        .unwrap();
        tx.commit();
        assert!(preserved.is_empty());
        assert_eq!(
            std::fs::read_to_string(etc.join("app.conf")).unwrap(),
            "custom"
        );

        // 4. all three differ -> preserved_configs contains path (warning emitted)
        let (ext, entries) = make_extract("v3");
        let mut tx = FsTransaction::begin(root.path(), "test", &[]).unwrap();
        let preserved = copy_entries_to_root(
            &entries,
            ext.path(),
            root.path(),
            &mut tx,
            &config_paths,
            &orig,
            &divert_paths,
        )
        .await
        .unwrap();
        tx.commit();
        assert_eq!(preserved, vec!["/etc/app.conf".to_string()]);
        assert_eq!(
            std::fs::read_to_string(etc.join("app.conf.wnew")).unwrap(),
            "v3"
        );
    }
}
