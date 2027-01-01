use crate::error::{Result, WrightError};
use crate::transaction::fs_tx::{FsTransaction, move_path};
use crate::util::checksum;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;
use wright_package::archive::{PackageInfo, is_archive_metadata};
use wright_registry::database::{FileEntry, FileType};

pub(super) fn collect_file_entries(
    extract_dir: &Path,
    pkginfo: &PackageInfo,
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
    let backup_set: HashSet<&str> = pkginfo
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
                Some(wright_package::compression::canonicalize_dir_mode(mode) as i64)
            }
            FileType::File => {
                Some(wright_package::compression::canonicalize_file_mode(mode) as i64)
            }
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

/// Replacements have one undo record. A FileCreated record here would
/// unlink the live name during rollback before the old inode is restored.
pub(super) async fn publish(
    tx: &mut FsTransaction,
    src: &Path,
    dst: &Path,
    existing: Option<&std::fs::Metadata>,
    prepared: bool,
    diversion: Option<&Path>,
) -> Result<()> {
    let replacing = match existing {
        Some(meta) if meta.is_file() || meta.is_symlink() => {
            tx.preserve_for_replace(dst, diversion).await?;
            true
        }
        Some(meta) if meta.is_dir() => {
            tx.remove_empty_dir(dst).await?;
            if destination_metadata(dst).await?.is_some() {
                return Err(WrightError::InstallError(format!(
                    "cannot replace nonempty directory {}",
                    dst.display()
                )));
            }
            false
        }
        Some(_) => {
            return Err(WrightError::InstallError(format!(
                "cannot replace special file {}",
                dst.display()
            )));
        }
        None => false,
    };
    if !replacing && !prepared {
        tx.prepare_creations(vec![(dst.to_owned(), false)])?;
    }
    move_path(src, dst).await.map_err(|e| {
        WrightError::context(
            format!("failed to install {} to {}", src.display(), dst.display()),
            e,
        )
    })?;
    if !replacing {
        tx.finish_creation(dst.to_owned(), false, true)?;
    }
    Ok(())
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
/// Retain the old inode in the transaction store up to commit. The
/// extracted payload is private until its final mode has been applied.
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
            return Err(WrightError::InstallError(format!(
                "destination appeared during deploy: {}",
                dest_path.display()
            )));
        }
        if entry.file_type == FileType::Directory {
            if existing.as_ref().is_some_and(|m| m.is_file()) {
                if !original_hashes.contains_key(&entry.path) {
                    return Err(WrightError::InstallError(format!(
                        "cannot replace unowned file {} with a directory",
                        dest_path.display()
                    )));
                }
                tx.back_up(&dest_path).await?;
            }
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
                Some(m) => wright_package::compression::canonicalize_dir_mode(m as u32),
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

        if entry.file_type == FileType::File
            && let Some(mode) = entry.file_mode
        {
            let sanitized = wright_package::compression::canonicalize_file_mode(mode as u32);
            tokio::fs::set_permissions(&src_path, std::fs::Permissions::from_mode(sanitized))
                .await
                .map_err(|e| {
                    WrightError::context(
                        format!("failed to set permissions on {}", src_path.display()),
                        e,
                    )
                })?;
        }

        if entry.file_type == FileType::File
            && config_paths.contains(&entry.path)
            && let Some(meta) = existing.as_ref()
        {
            let incoming = entry.file_hash.as_deref();
            let original = original_hashes.get(&entry.path).map(String::as_str);
            let current = if meta.is_file() {
                checksum::sha256_file(&dest_path).ok()
            } else {
                None
            };
            if current.is_some() && current.as_deref() == incoming {
                remove_obsolete_wnew(&dest_path, tx).await?;
            } else if original.is_some() && current.as_deref() == original {
                publish(tx, &src_path, &dest_path, existing.as_ref(), prepared, None).await?;
                remove_obsolete_wnew(&dest_path, tx).await?;
            } else if !meta.is_file() || original.is_none() || incoming != original {
                // Both sides changed, or an unmanaged file already exists.
                let side = wnew_side_path(&dest_path);
                let old = destination_metadata(&side).await?;
                if old.as_ref().is_some_and(|meta| meta.is_dir()) {
                    return Err(WrightError::InstallError(format!(
                        "refusing to replace directory {} with a configuration default",
                        side.display()
                    )));
                }
                publish(tx, &src_path, &side, old.as_ref(), false, None).await?;
                preserved_configs.push(entry.path.clone());
            }
            // An unchanged default leaves the user's edits and .wnew alone.
            continue;
        }

        let diversion = divert_paths.contains(&entry.path).then(|| {
            let mut name = dest_path.as_os_str().to_owned();
            name.push(".wright-diverted");
            PathBuf::from(name)
        });
        publish(
            tx,
            &src_path,
            &dest_path,
            existing.as_ref(),
            prepared,
            diversion.as_deref(),
        )
        .await?;
    }

    Ok(preserved_configs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::{FsIntent, recover_transactions};
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;
    use wright_package::archive::{ARCHIVE_METADATA_FILES, PackageInfo, PlanMetadata};
    use wright_registry::database::InstalledDb;

    fn dummy_partinfo() -> PackageInfo {
        PackageInfo {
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
        let pkginfo = dummy_partinfo();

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
        let entries = collect_file_entries(extract.path(), &pkginfo).expect("collect_file_entries");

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
    async fn overwrites_restore_without_journaling_an_unlink() {
        let root = tempdir().unwrap();
        let extract = tempdir().unwrap();
        let path = root.path().join("loader");
        std::fs::write(&path, b"original").unwrap();
        let source = extract.path().join("loader");
        symlink("new-runtime", &source).unwrap();
        let mut tx = FsTransaction::begin(root.path(), "overwrite", &[]).unwrap();
        let meta = path.symlink_metadata().unwrap();
        publish(&mut tx, &source, &path, Some(&meta), false, None)
            .await
            .unwrap();
        let journal = root
            .path()
            .join("var/lib/wright/rollback/tx-overwrite/journal.jsonl");
        let log = std::fs::read_to_string(journal).unwrap();
        assert_eq!(log.lines().count(), 2);
        assert!(log.contains(r#""moved""#));
        assert_eq!(std::fs::read_link(&path).unwrap(), Path::new("new-runtime"));
        tx.rollback_blocking();
        assert_eq!(std::fs::read(path).unwrap(), b"original");
    }

    #[tokio::test]
    async fn overwrite_cannot_remove_untracked_directory_contents() {
        let root = tempdir().unwrap();
        let path = root.path().join("existing");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("unrelated"), b"keep").unwrap();
        let source = root.path().join("incoming");
        std::fs::write(&source, b"new").unwrap();
        let mut tx = FsTransaction::begin(root.path(), "foreign", &[]).unwrap();
        let meta = path.symlink_metadata().unwrap();
        assert!(
            publish(&mut tx, &source, &path, Some(&meta), false, None)
                .await
                .is_err()
        );
        tx.rollback_blocking();
        assert_eq!(std::fs::read(path.join("unrelated")).unwrap(), b"keep");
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
