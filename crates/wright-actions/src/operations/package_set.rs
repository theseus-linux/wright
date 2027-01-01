//! A local package set transfers one complete build between processes.
//! The operator must trust the set just as they would trust explicit files.
//! Its hashes pin bytes. They never identify a verified binary publisher.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use rustix::fs::{CWD, Mode, OFlags, RenameFlags, ResolveFlags, openat2, renameat_with};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tracing::info;
use wright_package::archive;

use crate::config::GlobalConfig;
use crate::error::{Result, WrightError};
use crate::operations::install::manifest_part_names;
use crate::package::PackageArchive;
use crate::resolve::BuildExecutionPlan;
use crate::util::checksum::sha256_file;

const MANIFEST: &str = "manifest.json";
const MAX_MANIFEST: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u32,
    architecture: String,
    packages: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    plan: String,
    output: String,
    epoch: u32,
    version: String,
    release: u32,
    path: PathBuf,
    size: u64,
    sha256: String,
}

fn invalid(message: impl Into<String>) -> WrightError {
    WrightError::ValidationError(message.into())
}

impl Manifest {
    fn validate(&self, arch: &str) -> Result<()> {
        if self.format != 1 || self.architecture != arch || self.packages.is_empty() {
            return Err(invalid(format!(
                "expected a non-empty format 1 package set for {arch}"
            )));
        }
        let mut seen = HashSet::new();
        for entry in &self.packages {
            // The same output cannot be installed twice, even across plans.
            if !seen.insert(&entry.output) {
                return Err(invalid(format!(
                    "duplicate package output {}",
                    entry.output
                )));
            }
            let path = entry
                .path
                .to_str()
                .ok_or_else(|| invalid("invalid package path"))?;
            let (parent, file) = path
                .split_once('/')
                .ok_or_else(|| invalid("missing plan directory"))?;
            if parent != entry.plan
                || matches!(parent, "" | "." | "..")
                || file.contains('/')
                || !file.ends_with(".wright.tar.zst")
                || path.chars().any(char::is_control)
            {
                return Err(invalid(format!("invalid package path {path:?}")));
            }
        }
        Ok(())
    }
}

/// Produce directly into a private sibling directory. No dependency on the
/// current inventory, and no second copy of a potentially large package set.
pub(super) struct PendingSet {
    stage: TempDir,
    destination: PathBuf,
}

impl PendingSet {
    pub(super) fn new(path: &Path, config: &GlobalConfig) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        let name = path
            .file_name()
            .ok_or_else(|| invalid("expected a new package set directory"))?;
        let destination = parent.join(name);
        if destination.try_exists()? || destination.is_symlink() {
            return Err(invalid(format!(
                "package set destination exists: {}",
                path.display()
            )));
        }
        // Do not export into locations managed by clean or cache purges.
        for managed in [
            &config.general.source_dir,
            &config.general.store_dir,
            &config.general.packages_dir,
            &config.build.work_dir,
            &config.general.ledger_dir,
            &config.general.logs_dir,
        ] {
            if destination.starts_with(managed)
                || managed
                    .canonicalize()
                    .is_ok_and(|p| destination.starts_with(p))
            {
                return Err(invalid(format!(
                    "package set must be outside {}",
                    managed.display()
                )));
            }
        }
        let stage = tempfile::Builder::new()
            .prefix(".wright-set-")
            .tempdir_in(parent)?;
        Ok(Self { stage, destination })
    }

    pub(super) fn directory(&self) -> &Path {
        self.stage.path()
    }

    pub(super) fn publish(self, outputs: &[PackageArchive], arch: &str) -> Result<()> {
        let mut packages = Vec::with_capacity(outputs.len());
        for archive in outputs {
            let path = archive
                .path
                .strip_prefix(self.directory())
                .map_err(|_| invalid("archive outside package set"))?
                .to_owned();
            let info = archive::read_pkginfo(&archive.path)?;
            if info.name != archive.output || info.plan.arch != arch {
                return Err(invalid(format!(
                    "wrong package identity for {}",
                    archive.output
                )));
            }
            packages.push(Entry {
                plan: info.plan.name,
                output: info.name,
                epoch: info.plan.epoch,
                version: info.plan.version,
                release: info.plan.release,
                path,
                size: archive.path.metadata()?.len(),
                sha256: sha256_file(&archive.path)?,
            });
        }
        packages.sort_by(|a, b| a.output.cmp(&b.output));
        let manifest = Manifest {
            format: 1,
            architecture: arch.to_owned(),
            packages,
        };
        manifest.validate(arch)?;
        let bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| WrightError::context("serialize package set", e))?;
        if bytes.len() > MAX_MANIFEST {
            return Err(invalid("package set manifest too large"));
        }
        File::create_new(self.directory().join(MANIFEST))?.write_all(&bytes)?;
        renameat_with(
            CWD,
            self.directory(),
            CWD,
            &self.destination,
            RenameFlags::NOREPLACE,
        )
        .map_err(|e| WrightError::context("publish package set", e))?;
        let _ = self.stage.keep();
        for entry in manifest.packages {
            crate::outln!("{}", self.destination.join(entry.path).display());
        }
        Ok(())
    }
}

fn open_root(directory: &Path) -> Result<OwnedFd> {
    openat2(
        CWD,
        directory,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::empty(),
    )
    .map_err(|e| WrightError::IoError(io::Error::from(e)))
}

fn open_member(root: &OwnedFd, name: &Path) -> Result<File> {
    let fd = openat2(
        root,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )
    .map_err(|e| WrightError::context(format!("open package set member {}", name.display()), e))?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular package set member"));
    }
    Ok(file)
}

fn read_manifest(root: &OwnedFd, arch: &str) -> Result<Manifest> {
    let mut bytes = Vec::new();
    open_member(root, Path::new(MANIFEST))?
        .take(MAX_MANIFEST as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_MANIFEST {
        return Err(invalid("package set manifest too large"));
    }
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|e| WrightError::context("read package set manifest", e))?;
    manifest.validate(arch)?;
    Ok(manifest)
}

fn copy_verified_member(
    root: &OwnedFd,
    entry: &Entry,
    arch: &str,
    dest: &Path,
) -> Result<archive::PackageInfo> {
    let source = open_member(root, &entry.path)?;
    if source.metadata()?.len() != entry.size
        || io::copy(
            &mut source.take(entry.size.saturating_add(1)),
            &mut File::create_new(dest)?,
        )? != entry.size
        || sha256_file(dest)? != entry.sha256
    {
        return Err(invalid(format!(
            "package size or SHA-256 mismatch for {}",
            entry.output
        )));
    }
    let info = archive::read_pkginfo(dest)?;
    if info.name != entry.output
        || info.plan.name != entry.plan
        || info.plan.arch != arch
        || info.plan.epoch != entry.epoch
        || info.plan.version != entry.version
        || info.plan.release != entry.release
    {
        return Err(invalid(format!(
            "package metadata mismatch for {}",
            entry.output
        )));
    }
    Ok(info)
}

/// Keep a private, verified copy alive across all the transaction's reads.
/// An unrelated rename or write in the original directory cannot change what
/// will be installed after preflight.
pub(super) struct VerifiedSet {
    _private: TempDir,
    pub(super) archives: Vec<PathBuf>,
    pub(super) originals: Vec<PathBuf>,
}

impl VerifiedSet {
    pub(super) fn read(directory: &Path, arch: &str) -> Result<Self> {
        let root = open_root(directory)?;
        let manifest = read_manifest(&root, arch)?;
        let private = tempfile::tempdir()?;
        let mut archives = Vec::new();
        let mut originals = Vec::new();
        for entry in manifest.packages {
            let path = private
                .path()
                .join(format!("{}.wright.tar.zst", archives.len()));
            copy_verified_member(&root, &entry, arch, &path)?;
            originals.push(directory.join(entry.path));
            archives.push(path);
        }
        Ok(Self {
            _private: private,
            archives,
            originals,
        })
    }
}

/// Verified package-set pool backing `wright provision --package-set`.
///
/// Validates every supplied `manifest.json` up front and copies matched
/// archives into a private directory verified by byte length, SHA-256,
/// `.PKGINFO`, and `plan_checksum`. Keeps `_private` alive until installation
/// completes so concurrent modifications to the source directory cannot race.
pub(in crate::operations) struct VerifiedPool {
    _private: Option<TempDir>,
    pub(in crate::operations) matches: HashMap<String, Vec<PackageArchive>>,
}

impl VerifiedPool {
    pub(in crate::operations) fn empty() -> Self {
        Self {
            _private: None,
            matches: HashMap::new(),
        }
    }

    pub(in crate::operations) fn read_for_plan(
        dirs: &[PathBuf],
        plan: &BuildExecutionPlan,
    ) -> Result<Self> {
        if dirs.is_empty() {
            return Ok(Self::empty());
        }
        let arch = plan.target_arch();
        let mut roots = Vec::with_capacity(dirs.len());
        let mut index: HashMap<(String, String), Vec<(usize, Entry)>> = HashMap::new();
        for (idx, dir) in dirs.iter().enumerate() {
            let root = open_root(dir)?;
            let manifest = read_manifest(&root, arch)?;
            for entry in manifest.packages {
                index
                    .entry((entry.plan.clone(), entry.output.clone()))
                    .or_default()
                    .push((idx, entry));
            }
            roots.push(root);
        }

        let private = tempfile::tempdir()?;
        let mut counter = 0usize;
        let mut matches = HashMap::new();
        let mut seen = HashSet::new();
        for batch in plan.batches() {
            for task in batch {
                let base = BuildExecutionPlan::task_base_name(task).to_string();
                if !seen.insert(base.clone()) {
                    continue;
                }
                let Some(plan_path) = plan
                    .plan_path_for_task(&base)
                    .or_else(|| plan.plan_path_for_task(task))
                else {
                    continue;
                };
                let manifest = plan
                    .manifest(plan_path)
                    .map_err(|e| WrightError::context(format!("read plan {base}"), e))?;
                let outputs = manifest_part_names(&manifest);
                if outputs.is_empty() {
                    continue;
                }
                let expected_ver = manifest.metadata.version.as_deref().unwrap_or("");
                let mut resolved = Vec::with_capacity(outputs.len());
                let mut all_matched = true;
                for output in &outputs {
                    let Some(entries) =
                        index.get(&(manifest.metadata.name.clone(), output.clone()))
                    else {
                        all_matched = false;
                        break;
                    };
                    let mut matched_path = None;
                    for (root_idx, entry) in entries {
                        if entry.version != expected_ver
                            || entry.release != manifest.metadata.release
                            || entry.epoch != manifest.metadata.epoch
                        {
                            continue;
                        }
                        let dest = private.path().join(format!("{counter}.wright.tar.zst"));
                        counter += 1;
                        let info = copy_verified_member(&roots[*root_idx], entry, arch, &dest)?;
                        if let Some(ref expected) = manifest.plan_checksum {
                            let recorded = info.provenance.and_then(|p| p.plan_checksum);
                            if recorded.as_deref() != Some(expected.as_str()) {
                                let _ = std::fs::remove_file(&dest);
                                continue;
                            }
                        }
                        matched_path = Some(dest);
                        break;
                    }
                    let Some(path) = matched_path else {
                        all_matched = false;
                        break;
                    };
                    resolved.push(PackageArchive {
                        output: output.clone(),
                        path,
                    });
                }
                if all_matched {
                    info!(
                        event = "package_set.hit",
                        plan_name = %base,
                        packages = resolved.len(),
                        "Using verified package-set archive(s)"
                    );
                    matches.insert(base, resolved);
                }
            }
        }
        Ok(Self {
            _private: Some(private),
            matches,
        })
    }
}
