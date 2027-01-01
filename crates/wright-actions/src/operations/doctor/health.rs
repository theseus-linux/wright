use std::collections::BTreeMap;
use std::path::{Component, Path};

use crate::error::{Result, WrightError};
use wright_package::elf;
use wright_registry::database::{FileType, InstalledPackage, Origin, ReadOnlyDb};

/// A single structured finding from the standard checks. Serialized as an
/// element of the `issues` array in `wright doctor --json` output; the `check`
/// tag names the check that produced the finding.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "check", rename_all = "kebab-case")]
pub(super) enum CheckIssue {
    /// Database referential-integrity problem reported by SQLite.
    DatabaseIntegrity { message: String },
    /// A file owned by more than one part (shadowing conflict).
    ShadowedFileConflict { message: String },
    /// An archive-internal protocol metadata file leaked into the installed payload or root.
    ProtocolLeak { message: String },
    /// A check itself failed to run; counts as one issue.
    CheckError { message: String },
    /// A deployed file is missing from disk or has the wrong type.
    MissingFile {
        package: String,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// A package's recorded dependency edge is not satisfied.
    BrokenDependency {
        package: String,
        requires: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        constraint: Option<String>,
    },
    /// An ELF binary needs a SONAME that no installed package provides.
    UnresolvedSoname {
        package: String,
        binary: String,
        soname: String,
    },
}

/// Outcome of the standard checks: the issue count that drives the exit
/// code, plus the structured findings behind `--json` output.
pub(super) struct CheckOutcome {
    pub total_issues: usize,
    pub issues: Vec<CheckIssue>,
}

/// Run the standard suite of system health checks. Callers format their own
/// final messages (e.g. `check` vs `doctor` branding).
pub(super) async fn run_standard_checks(
    db: &ReadOnlyDb,
    root_dir: &Path,
    only_parts: Option<&[String]>,
    deep: bool,
    integrity_only: bool,
    check_files: bool,
) -> Result<CheckOutcome> {
    let mut total_issues = 0usize;
    let mut issues: Vec<CheckIssue> = Vec::new();

    let (integrity_issues, mut found) = integrity_check(db).await?;
    total_issues += integrity_issues;
    issues.append(&mut found);

    let (leak_issues, mut found_leaks) = metadata_leak_check(db, root_dir).await?;
    total_issues += leak_issues;
    issues.append(&mut found_leaks);
    if integrity_only {
        return Ok(CheckOutcome {
            total_issues,
            issues,
        });
    }

    if check_files {
        let (file_issues, mut found) = files_check(db, root_dir, only_parts).await?;
        total_issues += file_issues;
        issues.append(&mut found);
    }

    let registry_findings = registry_check(db, only_parts).await?;
    let elf_findings = if deep {
        elf_check(db, root_dir, only_parts).await?
    } else {
        DeepReport::default()
    };

    report_registry_findings(&registry_findings);
    if deep {
        report_elf_findings(&elf_findings);
    }

    issues.extend(
        registry_findings
            .iter()
            .map(|b| CheckIssue::BrokenDependency {
                package: b.part.clone(),
                requires: b.required_name.clone(),
                constraint: b.version_constraint.clone(),
            }),
    );
    issues.extend(
        elf_findings
            .missing
            .iter()
            .map(|m| CheckIssue::UnresolvedSoname {
                package: m.part.clone(),
                binary: m.binary.clone(),
                soname: m.soname.clone(),
            }),
    );

    total_issues +=
        registry_findings.len() + elf_findings.missing.len() + elf_findings.unmapped.len();

    Ok(CheckOutcome {
        total_issues,
        issues,
    })
}

/// Emit a list of bullet findings indented under a verb line.
fn emit_bullets<I, S>(lines: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    for line in lines {
        // 13 spaces lines up with the 12-col verb column + 1 pivot space.
        crate::util::progress::term_println(&format!(
            "             - {}",
            crate::util::term::sanitize_single_line(line.as_ref())
        ));
    }
}

// ── integrity ───────────────────────────────────────────────────────────

async fn integrity_check(db: &ReadOnlyDb) -> Result<(usize, Vec<CheckIssue>)> {
    let mut issues = 0usize;
    let mut found = Vec::new();

    crate::cli_action!("check", "database integrity");
    match db.integrity_check().await {
        Ok(list) if list.is_empty() => {}
        Ok(list) => {
            crate::cli_warn!("{} database integrity issue(s)", list.len());
            issues += list.len();
            emit_bullets(&list);
            found.extend(
                list.into_iter()
                    .map(|message| CheckIssue::DatabaseIntegrity { message }),
            );
        }
        Err(e) => {
            crate::cli_warn!("integrity check failed: {}", e);
            issues += 1;
            found.push(CheckIssue::CheckError {
                message: format!("integrity check failed: {}", e),
            });
        }
    }

    crate::cli_action!("check", "file shadowing conflicts");
    match db.get_shadowed_conflicts().await {
        Ok(list) if list.is_empty() => {}
        Ok(list) => {
            crate::cli_warn!("{} shadowed file conflict(s)", list.len());
            issues += list.len();
            emit_bullets(&list);
            found.extend(
                list.into_iter()
                    .map(|message| CheckIssue::ShadowedFileConflict { message }),
            );
        }
        Err(e) => {
            crate::cli_warn!("shadow check failed: {}", e);
            issues += 1;
            found.push(CheckIssue::CheckError {
                message: format!("shadow check failed: {}", e),
            });
        }
    }

    Ok((issues, found))
}

// ── protocol metadata isolation ──────────────────────────────────────────

pub(super) async fn metadata_leak_check(
    db: &ReadOnlyDb,
    root_dir: &Path,
) -> Result<(usize, Vec<CheckIssue>)> {
    let mut issues = 0usize;
    let mut found = Vec::new();

    crate::cli_action!("check", "protocol metadata isolation");

    match db
        .get_leaked_metadata_conflicts(wright_package::archive::ARCHIVE_METADATA_FILES)
        .await
    {
        Ok(list) if list.is_empty() => {}
        Ok(list) => {
            crate::cli_warn!(
                "{} leaked archive protocol metadata record(s) in registry (run `wright db repair` to fix)",
                list.len()
            );
            issues += list.len();
            emit_bullets(&list);
            found.extend(
                list.into_iter()
                    .map(|message| CheckIssue::ProtocolLeak { message }),
            );
        }
        Err(e) => {
            crate::cli_warn!("metadata isolation check failed: {}", e);
            issues += 1;
            found.push(CheckIssue::CheckError {
                message: format!("metadata isolation check failed: {}", e),
            });
        }
    }

    let mut root_leaks = Vec::new();
    for name in wright_package::archive::ARCHIVE_METADATA_FILES {
        let path = root_dir.join(name.trim_start_matches('/'));
        if path.is_file() || path.is_symlink() {
            root_leaks.push(format!(
                "Leaked metadata file '{}' present at destination root (run `wright db repair` to clean)",
                path.display()
            ));
        }
    }

    if !root_leaks.is_empty() {
        crate::cli_warn!(
            "{} leaked archive protocol metadata file(s) on disk (run `wright db repair` to clean)",
            root_leaks.len()
        );
        issues += root_leaks.len();
        emit_bullets(&root_leaks);
        found.extend(
            root_leaks
                .into_iter()
                .map(|message| CheckIssue::ProtocolLeak { message }),
        );
    }

    Ok((issues, found))
}

// ── registry deps ───────────────────────────────────────────────────────

/// One unsatisfied runtime dependency edge — a part declared a need the
/// registry cannot resolve (directly or via `replaces`).
#[derive(Debug, Clone)]
struct BrokenDep {
    part: String,
    required_name: String,
    version_constraint: Option<String>,
}

async fn registry_check(db: &ReadOnlyDb, only_parts: Option<&[String]>) -> Result<Vec<BrokenDep>> {
    crate::cli_action!("check", "registry dependencies");
    let mut broken = check_dependencies_structured(db).await?;
    if let Some(names) = only_parts {
        broken.retain(|b| names.iter().any(|name| name == &b.part));
    }
    Ok(broken)
}

/// Check all deployed parts for unsatisfied runtime dependencies (ADR-0016).
async fn check_dependencies_structured(db: &ReadOnlyDb) -> Result<Vec<BrokenDep>> {
    let all_parts = db.list_packages().await?;
    let mut broken = Vec::new();

    for part in all_parts {
        let deps = db.get_dependencies(part.id).await?;
        for dep in deps {
            if !is_dep_satisfied(db, &dep.name).await? {
                broken.push(BrokenDep {
                    part: part.name.clone(),
                    required_name: dep.name,
                    version_constraint: dep.version_constraint,
                });
            }
        }
    }
    Ok(broken)
}

async fn is_dep_satisfied(db: &ReadOnlyDb, required: &str) -> Result<bool> {
    let target = wright_model::version::dep_output_name(required);
    if db.get_package(target).await?.is_some() {
        return Ok(true);
    }
    if !required.contains(':')
        && let Some(plan_id) = db.get_plan_id_by_name(target).await?
        && !db.get_packages_by_plan_id(plan_id).await?.is_empty()
    {
        return Ok(true);
    }
    let parts = db.list_packages().await?;
    for p in parts {
        let replaces = db.get_replaces(p.id).await?;
        if replaces.iter().any(|n| n == target) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn report_registry_findings(broken: &[BrokenDep]) {
    if broken.is_empty() {
        return;
    }
    crate::cli_warn!("{} unsatisfied registry edge(s)", broken.len());
    let lines: Vec<String> = broken
        .iter()
        .map(|b| {
            let vc = b
                .version_constraint
                .as_deref()
                .map(|c| format!(" ({})", c))
                .unwrap_or_default();
            format!("{} -> {}{}", b.part, b.required_name, vc)
        })
        .collect();
    emit_bullets(&lines);
}

// ── ELF deep check ──────────────────────────────────────────────────────

#[derive(Default)]
struct DeepReport {
    missing: Vec<DeepMissing>,
    unmapped: Vec<DeepMissing>,
}

struct DeepMissing {
    part: String,
    binary: String,
    soname: String,
}

async fn elf_check(
    db: &ReadOnlyDb,
    root_dir: &Path,
    only_parts: Option<&[String]>,
) -> Result<DeepReport> {
    crate::cli_action!("check", "ELF dynamic loads");
    let mut report = DeepReport::default();

    let parts: Vec<(i64, String)> = match only_parts {
        Some(names) => {
            let mut selected = Vec::with_capacity(names.len());
            for name in names {
                match db.get_package(name).await? {
                    Some(p) => selected.push((p.id, p.name)),
                    None => return Err(WrightError::PackageNotFound(name.clone())),
                }
            }
            selected
        }
        None => db
            .list_packages()
            .await?
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect(),
    };

    let mut soname_owner_cache: BTreeMap<String, Option<String>> = BTreeMap::new();

    for (package_id, package_name) in &parts {
        let files = db.get_files(*package_id).await?;
        for f in &files {
            if f.file_type != FileType::File || is_device_firmware(&f.path) {
                continue;
            }
            let abs = root_dir.join(f.path.trim_start_matches('/'));
            if !abs.exists() {
                continue;
            }
            let needed = match elf::read_dt_needed(&abs) {
                Ok(Some(libs)) => libs,
                Ok(None) | Err(_) => continue,
            };
            for soname in needed {
                let owner = match soname_owner_cache.get(&soname) {
                    Some(cached) => cached.clone(),
                    None => {
                        let owner = resolve_soname_owner(db, root_dir, &soname).await?;
                        soname_owner_cache.insert(soname.clone(), owner.clone());
                        owner
                    }
                };
                match owner {
                    Some(owner_name) if owner_name != *package_name => {}
                    Some(_) => {}
                    None => report.missing.push(DeepMissing {
                        part: package_name.clone(),
                        binary: f.path.clone(),
                        soname,
                    }),
                }
            }
        }
    }

    Ok(report)
}

// Firmware ELFs are loaded by devices. Use their installed location, since
// a machine-type filter would hide multilib or cross-root user programs.
fn is_device_firmware(path: &str) -> bool {
    let path = Path::new(path.trim_start_matches('/'));
    path.starts_with("usr/lib/firmware") || path.starts_with("lib/firmware")
}

// The dynamic loader interprets a DT_NEEDED containing a slash as a path.
// A relative load depends on the process's working directory, which doctor
// cannot infer. Resolve absolute symlinks against the inspected root too.
fn resolve_needed_path(root: &Path, path: &Path) -> Option<String> {
    use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};
    use std::fs::File;
    use std::os::fd::AsRawFd;

    if !path.is_absolute() || path.components().any(|p| p == Component::ParentDir) {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let fd = openat2(
        File::open(&root).ok()?,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
    )
    .ok()?;
    let file = File::from(fd);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    // Query ownership of the inode we opened, without following the input
    // path a second time or resolving a guest link on the host.
    let target = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
    Some(format!("/{}", target.strip_prefix(root).ok()?.to_str()?))
}

async fn resolve_soname_owner(
    db: &ReadOnlyDb,
    root: &Path,
    soname: &str,
) -> Result<Option<String>> {
    if soname.contains('/') {
        let Some(target) = resolve_needed_path(root, Path::new(soname)) else {
            return Ok(None);
        };
        // Both the requested path and the final file must be registered.
        let owners = db.find_owners_batch(&[soname, &target]).await?;
        return Ok(owners
            .get(&target)
            .and_then(|_| owners.get(soname))
            .cloned());
    }
    let parts = db.list_packages().await?;
    for p in parts {
        let files = db.get_files(p.id).await?;
        for f in files {
            if let Some(base) = f.path.rsplit('/').next()
                && base == soname
            {
                return Ok(Some(p.name));
            }
        }
    }
    Ok(None)
}

fn report_elf_findings(report: &DeepReport) {
    if report.missing.is_empty() {
        return;
    }
    crate::cli_warn!(
        "{} ELF binary load(s) cannot be resolved",
        report.missing.len()
    );
    let lines: Vec<String> = report
        .missing
        .iter()
        .map(|m| {
            format!(
                "{} ({}) needs {} — no part provides this SONAME",
                m.part, m.binary, m.soname
            )
        })
        .collect();
    emit_bullets(&lines);
}

// ── file existence ──────────────────────────────────────────────────────

struct FilesReport {
    missing: Vec<PartMissing>,
}

struct PartMissing {
    package_name: String,
    paths: Vec<MissingPath>,
}

struct MissingPath {
    path: String,
    detail: Option<&'static str>,
}

async fn files_check(
    db: &ReadOnlyDb,
    root_dir: &Path,
    only_parts: Option<&[String]>,
) -> Result<(usize, Vec<CheckIssue>)> {
    crate::cli_action!("check", "installed file existence");

    let parts: Vec<InstalledPackage> = match only_parts {
        Some(names) => {
            let mut selected = Vec::with_capacity(names.len());
            for name in names {
                match db.get_package(name).await? {
                    Some(p) => selected.push(p),
                    None => return Err(WrightError::PackageNotFound(name.clone())),
                }
            }
            selected
        }
        None => db
            .list_packages()
            .await?
            .into_iter()
            .map(|p| InstalledPackage {
                id: p.id,
                name: p.name,
                plan_id: p.plan_id,
                installed_at: p.installed_at,
                package_hash: p.package_hash,
                deploy_scripts: p.deploy_scripts,
                origin: p.origin,
            })
            .collect(),
    };

    let mut report = FilesReport {
        missing: Vec::new(),
    };
    let mut total_missing = 0usize;

    for part in &parts {
        if part.origin == Origin::External {
            continue;
        }

        let files = db.get_files(part.id).await?;
        let mut missing_paths: Vec<MissingPath> = Vec::new();

        for f in &files {
            let abs = root_dir.join(f.path.trim_start_matches('/'));
            match f.file_type {
                FileType::File => {
                    if !abs.is_file() {
                        let detail = if abs.exists() {
                            Some("wrong type")
                        } else {
                            None
                        };
                        missing_paths.push(MissingPath {
                            path: abs.display().to_string(),
                            detail,
                        });
                    }
                }
                FileType::Symlink => {
                    if !abs.is_symlink() {
                        let detail = if abs.exists() {
                            Some("expected symlink")
                        } else {
                            None
                        };
                        missing_paths.push(MissingPath {
                            path: abs.display().to_string(),
                            detail,
                        });
                    }
                }
                FileType::Directory => {
                    if !abs.is_dir() {
                        let detail = if abs.exists() {
                            Some("expected directory")
                        } else {
                            None
                        };
                        missing_paths.push(MissingPath {
                            path: abs.display().to_string(),
                            detail,
                        });
                    }
                }
            }
        }

        if !missing_paths.is_empty() {
            total_missing += missing_paths.len();
            report.missing.push(PartMissing {
                package_name: part.name.clone(),
                paths: missing_paths,
            });
        }
    }

    if total_missing == 0 {
        return Ok((0, Vec::new()));
    }

    let part_count = report.missing.len();
    crate::cli_warn!(
        "{} missing file(s) across {} part(s) — run `wright install --force <part>` to repair",
        total_missing,
        part_count
    );
    let mut lines: Vec<String> = Vec::new();
    for pm in &report.missing {
        let count = pm.paths.len();
        let render = |mp: &MissingPath| {
            let suffix = mp.detail.map(|d| format!(" ({})", d)).unwrap_or_default();
            format!("{}: {}{}", pm.package_name, mp.path, suffix)
        };
        if count <= 5 {
            for mp in &pm.paths {
                lines.push(render(mp));
            }
        } else {
            for mp in pm.paths.iter().take(3) {
                lines.push(render(mp));
            }
            lines.push(format!("{}: ... and {} more", pm.package_name, count - 3));
        }
    }
    emit_bullets(&lines);

    let found = report
        .missing
        .into_iter()
        .flat_map(|pm| {
            pm.paths.into_iter().map(move |mp| CheckIssue::MissingFile {
                package: pm.package_name.clone(),
                path: mp.path,
                detail: mp.detail.map(str::to_string),
            })
        })
        .collect();

    Ok((total_missing, found))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use wright_registry::database::{FileEntry, InstalledDb, NewPackage, NewPlan};

    #[test]
    fn firmware_is_distinct_from_multilib_and_cross_root_userspace() {
        assert!(is_device_firmware("/usr/lib/firmware/ath10k/wlanmdsp.mbn"));
        assert!(is_device_firmware("/lib/firmware/other/device.elf"));
        for path in [
            "/usr/lib/firmware-tools/loader.so",
            "/usr/lib32/libc.so.6",
            "/usr/lib/aarch64-linux-gnu/libexample.so",
            "/usr/bin/wlanmdsp.mbn",
        ] {
            assert!(!is_device_firmware(path), "{path}");
        }
    }

    #[tokio::test]
    async fn needed_paths_require_owned_files_inside_the_inspected_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let lib = root.join("usr/lib");
        fs::create_dir_all(&lib).unwrap();
        let name = "/usr/lib/libsqlite3.so";
        let link = lib.join("libsqlite3.so");
        let target = lib.join("libsqlite3.so.3");
        fs::write(&target, "library").unwrap();
        symlink("libsqlite3.so.3", &link).unwrap();

        let db = InstalledDb::open_in_memory().await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "sqlite",
                version: "3",
                release: 1,
                epoch: 0,
                arch: "x86_64",
            })
            .await
            .unwrap();
        let package_id = db
            .insert_package(NewPackage {
                name: "sqlite",
                plan_id,
                ..Default::default()
            })
            .await
            .unwrap();
        let entry = |path: &str, file_type| FileEntry {
            path: path.into(),
            file_type,
            file_hash: None,
            file_mode: None,
            file_size: None,
            is_config: false,
        };
        db.insert_files(
            package_id,
            &[
                entry(name, FileType::Symlink),
                entry("/usr/lib/libsqlite3.so.3", FileType::File),
            ],
        )
        .await
        .unwrap();
        let owner = |path| resolve_soname_owner(&db, &root, path);

        assert_eq!(owner(name).await.unwrap().as_deref(), Some("sqlite"));
        assert_eq!(
            owner("libsqlite3.so.3").await.unwrap().as_deref(),
            Some("sqlite")
        );
        assert_eq!(owner("/other/libsqlite3.so").await.unwrap(), None);
        assert_eq!(owner("usr/lib/libsqlite3.so").await.unwrap(), None);
        assert_eq!(owner("/usr/lib/../lib/libsqlite3.so").await.unwrap(), None);

        fs::remove_file(&link).unwrap();
        symlink("/usr/lib/libsqlite3.so.3", &link).unwrap();
        assert_eq!(owner(name).await.unwrap().as_deref(), Some("sqlite"));
        symlink("libsqlite3.so.3", lib.join("unowned.so")).unwrap();
        assert_eq!(owner("/usr/lib/unowned.so").await.unwrap(), None);

        fs::remove_file(&target).unwrap();
        assert_eq!(owner(name).await.unwrap(), None);
        fs::write(lib.join("unowned"), "library").unwrap();
        fs::remove_file(&link).unwrap();
        symlink("unowned", &link).unwrap();
        assert_eq!(owner(name).await.unwrap(), None);

        fs::write(tmp.path().join("outside"), "host library").unwrap();
        fs::remove_file(&link).unwrap();
        symlink("../../../outside", &link).unwrap();
        assert_eq!(owner(name).await.unwrap(), None);
    }

    #[test]
    fn check_issue_serializes_package_field() {
        for issue in [
            CheckIssue::MissingFile {
                package: "zlib".into(),
                path: "/usr/lib/libz.so".into(),
                detail: None,
            },
            CheckIssue::BrokenDependency {
                package: "curl".into(),
                requires: "zlib".into(),
                constraint: None,
            },
            CheckIssue::UnresolvedSoname {
                package: "curl".into(),
                binary: "/usr/bin/curl".into(),
                soname: "libz.so.1".into(),
            },
        ] {
            let value = serde_json::to_value(&issue).unwrap();
            assert!(value.get("package").is_some(), "{value}");
            assert!(value.get("part").is_none(), "{value}");
        }
    }
}
