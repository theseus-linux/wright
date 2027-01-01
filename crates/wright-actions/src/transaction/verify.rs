use crate::error::{Result, WrightError};
use crate::util::checksum;
use std::path::Path;
use wright_registry::database::{FileType, ReadOnlyDb};

pub async fn verify_package(db: &ReadOnlyDb, name: &str, root_dir: &Path) -> Result<Vec<String>> {
    let part = db
        .get_package(name)
        .await?
        .ok_or_else(|| WrightError::PackageNotFound(name.to_string()))?;

    let files = db.get_files(part.id).await?;
    let mut issues = Vec::new();

    for file in &files {
        let full_path = root_dir.join(file.path.trim_start_matches('/'));

        // Use `symlink_metadata` rather than `exists()` so valid symlinks whose
        // targets live on runtime filesystems (e.g. `/var/lock -> ../run/lock`
        // or `/etc/mtab -> /proc/self/mounts`) or optional config files are not
        // misreported as MISSING when inspecting an unbooted `--root`.
        if tokio::fs::symlink_metadata(&full_path).await.is_err() {
            issues.push(format!("MISSING: {}", file.path));
            continue;
        }

        if file.file_type == FileType::File {
            if let Some(ref expected_hash) = file.file_hash {
                // checksum::sha256_file is blocking, but it's okay for now.
                match checksum::sha256_file(&full_path) {
                    Ok(actual_hash) => {
                        if &actual_hash != expected_hash {
                            issues.push(format!("MODIFIED: {}", file.path));
                        }
                    }
                    Err(_) => {
                        issues.push(format!("UNREADABLE: {}", file.path));
                    }
                }
            }
        } else if file.file_type == FileType::Symlink
            && let Some(ref expected_target) = file.file_hash
        {
            match tokio::fs::read_link(&full_path).await {
                Ok(actual_target) => {
                    let actual_str = actual_target.to_string_lossy();
                    if &actual_str != expected_target {
                        issues.push(format!("MODIFIED: {}", file.path));
                    }
                }
                Err(_) => {
                    issues.push(format!("UNREADABLE: {}", file.path));
                }
            }
        }
    }

    Ok(issues)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wright_registry::database::{FileEntry, InstalledDb, NewPackage, NewPlan};

    #[tokio::test]
    async fn verify_part_accepts_valid_dangling_symlink_and_detects_target_drift() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("var")).unwrap();
        std::os::unix::fs::symlink("../run/lock", root.join("var/lock")).unwrap();

        let db = InstalledDb::open_in_memory().await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "filesystem",
                version: "1.0",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        let package_id = db
            .insert_package(NewPackage {
                name: "filesystem",
                plan_id,
                ..Default::default()
            })
            .await
            .unwrap();
        db.insert_files(
            package_id,
            &[FileEntry {
                path: "/var/lock".to_string(),
                file_hash: Some("../run/lock".to_string()),
                file_type: FileType::Symlink,
                file_mode: Some(0o777),
                file_size: None,
                is_config: false,
            }],
        )
        .await
        .unwrap();

        let issues = verify_package(&db, "filesystem", root).await.unwrap();
        assert!(issues.is_empty(), "expected no issues, got {issues:?}");

        std::fs::remove_file(root.join("var/lock")).unwrap();
        std::os::unix::fs::symlink("../run/other", root.join("var/lock")).unwrap();
        let drifted = verify_package(&db, "filesystem", root).await.unwrap();
        assert_eq!(drifted, vec!["MODIFIED: /var/lock"]);
    }
}
