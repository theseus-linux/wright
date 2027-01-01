//! Opt-in kernel upgrades keep the last bootable module tree under its
//! original owner. Rotation is part of the normal package transaction.
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::error::{Result, WrightError};
use crate::util::checksum;
use wright_registry::database::{FileEntry, FileType};

const KERNEL: &str = "/usr/lib/wright/boot/kernel";
const UKI: &str = "/usr/lib/wright/boot/uki";
const MODULES: &str = "/usr/lib/modules/";

fn invalid(reason: impl Into<String>) -> WrightError {
    WrightError::UpgradeError(reason.into())
}

/// Markers and kernelrelease must contain one Linux release, a single
/// path component followed by LF. Never interpret links as markers.
pub(super) fn release(path: &Path) -> Result<String> {
    let bad = || invalid(format!("invalid kernel release in {}", path.display()));
    let metadata = path.symlink_metadata().map_err(|_| bad())?;
    if !metadata.is_file() || metadata.len() > 65 {
        return Err(bad());
    }
    let contents = fs::read_to_string(path)?;
    let value = contents.strip_suffix('\n').ok_or_else(bad)?;
    if !value
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+._-".contains(&b))
    {
        return Err(bad());
    }
    Ok(value.to_owned())
}

/// Counted entries may already have exhausted their tries. In that case
/// the machine may be running the fallback that a new upgrade would prune.
pub(super) fn check_trial(root: &Path) -> Result<()> {
    let entries = root.join("boot/efi/loader/entries");
    let dir = match fs::read_dir(&entries) {
        Ok(dir) => dir,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut previous = Vec::new();
    let mut confirmed = BTreeSet::new();
    for entry in dir {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".conf") && name.contains("-trial+") {
            return Err(invalid(format!("unconfirmed boot trial: {name}")));
        }
        if let Some(id) = name.strip_suffix("-previous.conf") {
            previous.push(id.to_owned());
        }
        if let Some(id) = name.strip_suffix("-trial.conf")
            && entry.file_type()?.is_file()
        {
            confirmed.insert(id.to_owned());
        }
    }
    // Removing an exhausted entry must not count as blessing it.
    if let Some(id) = previous.iter().find(|id| !confirmed.contains(*id)) {
        return Err(invalid(format!(
            "missing confirmed boot entry: {id}-trial.conf"
        )));
    }
    Ok(())
}

fn generation(file: &FileEntry) -> Option<&str> {
    file.path.strip_prefix(MODULES)?.split('/').next()
}

fn check_inventory(root: &Path, entries: &[FileEntry], krel: &str) -> Result<()> {
    let dir = format!("{MODULES}{krel}");
    for name in ["kernelrelease", "vmlinuz", "modules.dep.bin"] {
        let path = format!("{dir}/{name}");
        if !entries
            .iter()
            .any(|f| f.path == path && f.file_type == FileType::File && f.file_size != Some(0))
        {
            return Err(invalid(format!(
                "incomplete kernel package: missing {path}"
            )));
        }
    }
    if release(&root.join(&dir[1..]).join("kernelrelease"))? != krel {
        return Err(invalid("module directory does not match kernelrelease"));
    }
    Ok(())
}

// A successful rename of the new kernel must never bless a damaged
// previous generation. Compare the actual files to the original manifest.
fn verify_installed(root: &Path, file: &FileEntry) -> Result<()> {
    let path = root.join(&file.path[1..]);
    let meta = path.symlink_metadata().map_err(|e| {
        WrightError::context(format!("inspect installed kernel file {}", file.path), e)
    })?;
    let matches = match file.file_type {
        FileType::Directory => meta.is_dir(),
        FileType::File => meta.is_file() && Some(checksum::sha256_file(&path)?) == file.file_hash,
        FileType::Symlink => {
            meta.is_symlink()
                && file.file_hash.as_deref().is_some_and(|expected| {
                    path.read_link()
                        .is_ok_and(|actual| actual.as_os_str() == expected)
                })
        }
    };
    if !matches {
        return Err(invalid(format!(
            "installed kernel file differs: {}",
            file.path
        )));
    }
    Ok(())
}

pub(super) fn retain(
    root: &Path,
    unpacked: &Path,
    installed: &[FileEntry],
    incoming: &[FileEntry],
) -> Result<Vec<FileEntry>> {
    if !incoming.iter().any(|f| f.path == KERNEL) {
        if installed.iter().any(|f| f.path == KERNEL) {
            return Err(invalid("upgrade would remove the kernel release marker"));
        }
        return Ok(Vec::new());
    }
    crate::operations::binary::check_esp(root)?;
    rotation(root, unpacked, installed, incoming)
}

fn rotation(
    root: &Path,
    unpacked: &Path,
    installed: &[FileEntry],
    incoming: &[FileEntry],
) -> Result<Vec<FileEntry>> {
    check_trial(root)?;
    let next = release(&unpacked.join(&KERNEL[1..]))?;
    if incoming
        .iter()
        .filter_map(generation)
        .any(|name| name != next)
    {
        return Err(invalid("kernel archive contains a foreign module tree"));
    }
    check_inventory(unpacked, incoming, &next)?;

    let trees: BTreeSet<_> = installed.iter().filter_map(generation).collect();
    let kernel = root.join(&KERNEL[1..]);
    let uki = root.join(&UKI[1..]);
    let current = if let Some(marker) = installed.iter().find(|f| f.path == KERNEL) {
        verify_installed(root, marker)?;
        let current = release(&kernel)?;
        if !trees.contains(current.as_str()) || release(&uki)? != current {
            return Err(invalid("installed kernel and UKI releases do not match"));
        }
        current
    } else {
        // Migrate only an unambiguous old installation. Unregistered trees
        // must not influence which files the package manager keeps or owns.
        if kernel.try_exists()? || uki.try_exists()? || trees.len() != 1 {
            return Err(invalid("expected one legacy kernel without boot markers"));
        }
        let legacy = *trees.first().unwrap();
        for entry in fs::read_dir(root.join(&MODULES[1..]))? {
            let entry = entry?;
            if entry.file_name() != legacy && entry.path().join("kernelrelease").try_exists()? {
                return Err(invalid("ambiguous legacy kernel releases"));
            }
        }
        legacy.to_owned()
    };

    let mut keep = Vec::new();
    for file in installed {
        if let Some(name) = generation(file) {
            verify_installed(root, file)?;
            // Same-release reinstalls refresh the active tree in place and
            // leave the previous generation intact.
            if name != next && (name == current || current == next) {
                keep.push(file.clone());
            }
        }
    }
    check_inventory(root, installed, &current)?;
    Ok(keep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    fn write(root: &Path, relative: &str, value: &str) -> FileEntry {
        let path = root.join(relative.trim_start_matches('/'));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value).unwrap();
        FileEntry {
            path: relative.to_owned(),
            file_type: FileType::File,
            file_hash: Some(checksum::sha256_bytes(value.as_bytes())),
            file_size: Some(value.len() as i64),
            file_mode: Some(0o644),
            is_config: false,
        }
    }

    fn payload(names: &[&str], marked: bool) -> (TempDir, Vec<FileEntry>) {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let mut files = Vec::new();
        for krel in names {
            let tree = format!("{MODULES}{krel}");
            for name in [
                "kernelrelease",
                "vmlinuz",
                "modules.dep.bin",
                "kernel/driver.ko",
            ] {
                files.push(write(root, &format!("{tree}/{name}"), &format!("{krel}\n")));
            }
            files.push(FileEntry {
                path: tree,
                file_type: FileType::Directory,
                file_hash: None,
                file_size: None,
                file_mode: Some(0o755),
                is_config: false,
            });
        }
        if marked {
            files.push(write(root, KERNEL, &format!("{}\n", names[0])));
        }
        (dir, files)
    }

    #[test]
    fn only_marked_upgrades_require_an_esp() {
        let (root, old) = payload(&["1"], false);
        let (next, new) = payload(&["2"], true);
        assert!(
            retain(root.path(), next.path(), &old, &old)
                .unwrap()
                .is_empty()
        );
        let err = retain(root.path(), next.path(), &old, &new).unwrap_err();
        assert!(err.to_string().contains("mount the EFI system partition"));
        assert!(retain(next.path(), root.path(), &new, &old).is_err());
    }

    #[test]
    fn legacy_upgrade_preserves_all_registered_modules_but_never_adopts_local_files() {
        let (root, old) = payload(&["1"], false);
        let (next, new) = payload(&["2"], true);
        write(root.path(), "/usr/lib/modules/1/local.ko", "external");
        let kept = rotation(root.path(), next.path(), &old, &new).unwrap();
        assert_eq!(kept.len(), old.len());
        for (file, original) in kept.iter().zip(&old) {
            assert_eq!(file.path, original.path);
            assert_eq!(file.file_hash, original.file_hash);
            assert_eq!(file.file_type, original.file_type);
        }
        write(root.path(), "/usr/lib/modules/10/kernelrelease", "10\n");
        assert!(rotation(root.path(), next.path(), &old, &new).is_err());
    }

    #[test]
    fn rotation_retires_only_the_oldest_generation_and_reinstalls_keep_the_fallback() {
        let (root, old) = payload(&["10", "1"], true);
        let (next, new) = payload(&["11"], true);
        let (same, reinstall) = payload(&["10"], true);
        let advance = || rotation(root.path(), next.path(), &old, &new);
        assert!(advance().is_err(), "UKI commit still pending");
        write(root.path(), UKI, "1\n");
        assert!(advance().is_err(), "stale UKI release");
        write(root.path(), UKI, "10\n");
        let kept = advance().unwrap();
        assert_eq!(kept.len(), 5);
        assert!(kept.iter().all(|f| generation(f) == Some("10")));
        let kept = rotation(root.path(), same.path(), &old, &reinstall).unwrap();
        assert_eq!(kept.len(), 5);
        assert!(kept.iter().all(|f| generation(f) == Some("1")));
    }

    #[tokio::test]
    async fn pruning_a_retired_tree_rolls_back_on_failure_then_removes_every_owned_directory() {
        use crate::transaction::{install_package, upgrade_package, verify_package};
        use wright_plan::manifest::PlanManifest;
        use wright_registry::database::{InstalledDb, SessionContext};

        // Exercise the ordinary transaction's deletion pass with the
        // inventories before and after rotation, independent of ESP policy.
        let tmp = tempdir().unwrap();
        let seal = |names: &[&str], revision: u32| {
            let (stage, _) = payload(names, false);
            let plan = PlanManifest::parse(&format!(
                r#"
name = "kernel-test"
version = "1"
release = {revision}
description = "Kernel module test"
license = "MIT"
arch = "x86_64"
[pipeline.staging]
script = "true"
"#
            ))
            .unwrap();
            crate::package::create_package(stage.path(), &plan, tmp.path(), None).unwrap()
        };
        let old = seal(&["1", "2"], 1);
        let next = seal(&["2", "3"], 2);
        let root = tmp.path().join("target");
        let db = InstalledDb::open_in_memory().await.unwrap();
        let session = SessionContext {
            id: "test".into(),
            command: "upgrade kernel-test".into(),
        };
        install_package(&db, &old, &root, false, session.clone(), tmp.path())
            .await
            .unwrap();
        db.write(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER stop BEFORE DELETE ON files
                BEGIN SELECT RAISE(ABORT, 'forced rollback'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let err = upgrade_package(&db, &next, &root, false, false, session.clone(), tmp.path())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("forced rollback"), "{err}");
        let trees = root.join("usr/lib/modules");
        assert!(trees.join("1/kernel/driver.ko").is_file());
        assert!(!trees.join("3").exists());
        assert!(
            verify_package(&db, "kernel-test", &root)
                .await
                .unwrap()
                .is_empty()
        );
        db.write(|conn| {
            conn.execute_batch("DROP TRIGGER stop")?;
            Ok(())
        })
        .await
        .unwrap();
        upgrade_package(&db, &next, &root, false, false, session, tmp.path())
            .await
            .unwrap();
        assert!(!trees.join("1").exists());
        assert!(trees.join("2/kernel/driver.ko").is_file());
        assert!(trees.join("3/kernel/driver.ko").is_file());
        assert!(
            verify_package(&db, "kernel-test", &root)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn trials_block_rotation_until_blessed_even_when_exhausted() {
        let (root, old) = payload(&["1"], true);
        let (next, new) = payload(&["2"], true);
        write(root.path(), UKI, "1\n");
        let advance = || rotation(root.path(), next.path(), &old, &new);
        let dir = root.path().join("boot/efi/loader/entries");
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "test-trial+3.conf",
            "test-trial+2-1.conf",
            "TEST-TRIAL+0-3.CONF",
        ] {
            fs::write(dir.join(name), "entry").unwrap();
            assert!(
                advance()
                    .unwrap_err()
                    .to_string()
                    .contains("unconfirmed boot trial")
            );
            fs::remove_file(dir.join(name)).unwrap();
        }
        fs::write(dir.join("test-trial.conf"), "blessed").unwrap();
        advance().unwrap();
    }

    #[test]
    fn every_previous_entry_requires_its_own_confirmed_trial() {
        let root = tempdir().unwrap();
        let dir = root.path().join("boot/efi/loader/entries");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("test-previous.conf"), "fallback").unwrap();
        fs::write(dir.join("other-trial.conf"), "other").unwrap();
        assert!(check_trial(root.path()).is_err());
        let confirmed = dir.join("TEST-TRIAL.CONF");
        fs::write(&confirmed, "blessed").unwrap();
        check_trial(root.path()).unwrap();
        fs::remove_file(&confirmed).unwrap();
        assert!(check_trial(root.path()).is_err());
        fs::create_dir(&confirmed).unwrap();
        assert!(check_trial(root.path()).is_err());
    }

    #[test]
    fn a_damaged_or_incomplete_kernel_cannot_become_the_fallback() {
        let (root, old) = payload(&["1"], false);
        let (next, mut new) = payload(&["2"], true);
        let driver = root.path().join("usr/lib/modules/1/kernel/driver.ko");
        fs::write(&driver, "replaced").unwrap();
        assert!(rotation(root.path(), next.path(), &old, &new).is_err());
        fs::remove_file(&driver).unwrap();
        std::os::unix::fs::symlink("../kernelrelease", &driver).unwrap();
        assert!(rotation(root.path(), next.path(), &old, &new).is_err());
        fs::remove_file(&driver).unwrap();
        fs::write(&driver, "1\n").unwrap();
        new.retain(|f| !f.path.ends_with("modules.dep.bin"));
        assert!(rotation(root.path(), next.path(), &old, &new).is_err());
    }

    #[test]
    fn release_is_one_safe_component_and_never_a_link() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("release");
        for value in [
            "",
            "foo",
            "foo\r\n",
            "../escape\n",
            "a/b\n",
            "foo\nbar\n",
            "..\n",
        ] {
            fs::write(&path, value).unwrap();
            assert!(release(&path).is_err());
        }
        fs::write(&path, "6.18.71-v1+custom_2\n").unwrap();
        assert_eq!(release(&path).unwrap(), "6.18.71-v1+custom_2");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(release(&link).is_err());
    }
}
