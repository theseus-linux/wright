//! Declarative plan repository synchronization (`wright sync`, ADR-0070).
//!
//! Synchronizes remote-backed `[[repos]]` entries into their configured local
//! directories using Wright's pure-Rust `gix` transport (ADR-0035), while
//! skipping purely local repositories and protecting against accidental data
//! loss (non-git directories, uncommitted edits, or local commit drift).

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wright_config::{GlobalConfig, RepoConfig, RepoSyncConfig};
use wright_lock::{LockIdentity, LockMode, acquire_lock_with_timeout};

use crate::builder::fetch::git::{
    apply_repo_non_interactive_defaults, fetch_refs, is_commit_hash, is_terminal_fetch_error,
    local_fetch_ref,
};
use crate::error::{Result, WrightError};
use crate::util::progress;

mod checkout;
mod verify;
pub(super) use checkout::seed_provision;

/// Only a complete, unmodified checkout can identify a source revision.
pub(super) fn clean_revision(root: &Path) -> Option<String> {
    if !root.join(".git").is_dir() {
        return None;
    }
    let state = checkout::inspect(root, false).ok()??;
    (!state.interrupted).then(|| state.head.to_string())
}

const SYNC_STATE_FILE: &str = "wright-sync-state.json";
const SYNC_IN_PROGRESS_FILE: &str = "wright-sync-in-progress";

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// Specific repository names to synchronize; empty means all configured `[[repos]]`.
    pub repos: Vec<String>,
    /// Stage and validate without changing the configured repositories.
    pub dry_run: bool,
    /// Allow resetting managed repositories with uncommitted edits or diverged HEAD.
    pub force: bool,
    /// Restore the previous local checkout offline.
    pub rollback: bool,
    /// Emit structured JSON output instead of human-readable lines.
    pub json: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SyncStatus {
    Cloned,
    Updated,
    UpToDate,
    SkippedLocal,
    WouldClone,
    WouldUpdate,
    RolledBack,
    WouldRollBack,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoSyncReport {
    pub name: String,
    pub path: PathBuf,
    pub status: SyncStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncReport {
    pub dry_run: bool,
    pub repos: Vec<RepoSyncReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SyncState {
    url: String,
    git_ref: String,
    commit: String,
    #[serde(default)]
    previous: Option<String>,
    /// True when `commit` is a deterministic offline baseline created by
    /// `wright provision` (`seed_provision`) rather than a fetched upstream commit.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    seeded: bool,
    /// True when `previous` (retained under `refs/wright-rollback/previous`)
    /// is a synthetic `wright provision` baseline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    previous_seeded: bool,
}

/// Read-only audit of configured remote plan repositories for `wright doctor`.
///
/// Missing or empty directories and offline launch baselines are reported as
/// advisory notes so offline installation verification succeeds cleanly, while
/// invalid signer configurations, interrupted syncs, or non-Git blocking
/// directories fail health checks.
pub(crate) fn doctor_check(config: &GlobalConfig) -> crate::operations::doctor::DoctorCheck {
    let mut check = crate::operations::doctor::DoctorCheck::default();
    for repo in &config.repos {
        let Some(sync) = &repo.sync else {
            continue;
        };
        if sync.requires_signature_verification()
            && let Err(e) = verify::load_allowed_signers(sync)
        {
            check.issues.push(format!(
                "remote plan repository `{}` signer configuration invalid: {e}",
                repo.name
            ));
        }
        match checkout::inspect(&repo.path, false) {
            Ok(None) => check.notes.push(format!(
                "remote plan repository `{}` at {} has not been synced yet (run `wright sync {}`)",
                repo.name,
                repo.path.display(),
                repo.name
            )),
            Ok(Some(current)) => {
                if current.interrupted {
                    check.issues.push(format!(
                        "remote plan repository `{}` at {} has an interrupted sync (run `wright sync {}`)",
                        repo.name,
                        repo.path.display(),
                        repo.name
                    ));
                } else if current.state.as_ref().is_some_and(|s| s.seeded) {
                    check.notes.push(format!(
                        "remote plan repository `{}` at {} is still on its offline launch baseline (run `wright sync {}` when online)",
                        repo.name,
                        repo.path.display(),
                        repo.name
                    ));
                }
            }
            Err(e) => check.issues.push(format!(
                "remote plan repository `{}` at {} is not ready for sync: {e}",
                repo.name,
                repo.path.display()
            )),
        }
    }
    check
}

/// Synchronize configured repositories. All selected checkouts are prepared
/// and linted together, then activated one directory at a time (ADR-0079).
pub async fn execute_sync(options: SyncOptions, config: &GlobalConfig) -> Result<SyncReport> {
    let dry_run = options.dry_run;
    let emit_json = options.json;
    let mut config = config.clone();
    let result = tokio::task::spawn_blocking(move || sync_selected(&options, &mut config))
        .await
        .map_err(|e| WrightError::context("sync task panicked", e))?;
    match &result {
        Ok(report) if emit_json => super::print_json(report)?,
        Ok(report) => print_human_report(report),
        Err(error) if emit_json => super::print_json(&serde_json::json!({
            "dry_run": dry_run,
            "error": error.to_string(),
        }))?,
        Err(_) => {}
    }
    result
}

struct Candidate {
    path: PathBuf,
    directory: tempfile::TempDir,
    before: Option<checkout::Current>,
}

/// Keep managed trees on the same checkout from resolution through deployment.
/// A preview never creates locks or lock directories.
pub fn hold_plan_repositories(
    config: &GlobalConfig,
    dry_run: bool,
) -> Result<Vec<wright_lock::ProcessLock>> {
    lock_repositories(config, &config.repos, LockMode::Shared, dry_run)
}

fn lock_repositories(
    config: &GlobalConfig,
    repos: &[RepoConfig],
    mode: LockMode,
    dry_run: bool,
) -> Result<Vec<wright_lock::ProcessLock>> {
    if dry_run {
        return Ok(Vec::new());
    }
    let lock_dir = wright_lock::lock_dir_from_db(&config.general.db_path);
    let keys: BTreeSet<_> = repos
        .iter()
        .filter(|r| r.sync.is_some())
        .map(|r| sync_lock_key(&r.path))
        .collect();
    keys.iter()
        .map(|key| {
            acquire_lock_with_timeout(
                &lock_dir,
                LockIdentity::Sync(key),
                mode,
                Duration::from_secs(30),
            )
            .map_err(|e| WrightError::context("failed to acquire repository sync lock", e))
        })
        .collect()
}

fn sync_selected(options: &SyncOptions, config: &mut GlobalConfig) -> Result<SyncReport> {
    if options.rollback && (options.repos.len() != 1 || options.force) {
        return Err(WrightError::ValidationError(
            "--rollback requires exactly one repository name and cannot be combined with --force"
                .into(),
        ));
    }
    // The library entry point also accepts programmatically constructed
    // configurations. Check aliases and nested paths before creating anything.
    config.validate_repos()?;
    let selected = select_repos(config, &options.repos)?;
    let _locks = lock_repositories(config, &selected, LockMode::Exclusive, options.dry_run)?;
    let mut repos = Vec::new();
    let mut candidates = Vec::new();
    for repo in selected {
        let mut report = RepoSyncReport {
            name: repo.name.clone(),
            path: repo.path.clone(),
            status: SyncStatus::SkippedLocal,
            url: None,
            git_ref: None,
            previous_commit: None,
            commit: None,
        };
        if let Some(sync) = &repo.sync {
            let candidate = prepare(&mut report, sync, options, config.network.download_timeout)
                .map_err(|e| WrightError::context(format!("repository '{}'", repo.name), e))?;
            if let Some(candidate) = candidate {
                config
                    .repos
                    .iter_mut()
                    .find(|r| r.name == repo.name)
                    .expect("selected from config")
                    .path = candidate.directory.path().to_owned();
                candidates.push(candidate);
            }
        } else if options.rollback {
            return Err(WrightError::ValidationError(format!(
                "repository '{}' is local and has no rollback state",
                repo.name
            )));
        }
        repos.push(report);
    }
    if !candidates.is_empty() {
        let lint = crate::resolve::lint_dependency_graph_for_targets(config, &[])
            .map_err(|e| WrightError::context("candidate lint failed", e))?;
        if lint.error_count != 0 {
            return Err(WrightError::ValidationError(format!(
                "candidate lint failed with {} error(s)\n{}",
                lint.error_count,
                lint.lines.join("\n")
            )));
        }
        if !options.dry_run {
            // Recheck after the network and lint work. Editors do not
            // necessarily participate in Wright's advisory locks.
            for candidate in &candidates {
                if checkout::inspect(&candidate.path, options.force)? != candidate.before {
                    return Err(WrightError::ValidationError(format!(
                        "{} changed during sync",
                        candidate.path.display()
                    )));
                }
            }
            for candidate in &candidates {
                checkout::activate(
                    &candidate.directory,
                    &candidate.path,
                    candidate.before.is_some(),
                )?;
            }
        }
    }
    Ok(SyncReport {
        dry_run: options.dry_run,
        repos,
    })
}

fn prepare(
    report: &mut RepoSyncReport,
    sync: &RepoSyncConfig,
    options: &SyncOptions,
    timeout: u64,
) -> Result<Option<Candidate>> {
    let path = &report.path;
    let before = checkout::inspect(path, options.force)?;
    let prev_state = before.as_ref().and_then(|b| b.state.as_ref());
    let fast_forward_base = if options.rollback {
        None
    } else if let Some(old) = &before {
        if old.state.is_none() {
            // Adopting an existing unmanaged Git checkout always proves ancestry (ADR-0079).
            Some(old.head)
        } else if !sync.require_fast_forward {
            None
        } else if prev_state.is_some_and(|s| s.seeded) {
            // A synthetic `wright provision` baseline has no upstream ancestry.
            // If the user rolled back to that baseline from a real upstream
            // commit, enforce fast-forward against that recorded upstream commit
            // so rollback-to-seed cannot weaken anti-rollback protection (ADR-0090).
            match prev_state
                .filter(|s| !s.previous_seeded)
                .and_then(|s| s.previous.as_deref())
            {
                Some(hex) => Some(
                    gix::ObjectId::from_hex(hex.as_bytes())
                        .map_err(|e| WrightError::context("invalid saved previous commit", e))?,
                ),
                None => None,
            }
        } else {
            Some(old.head)
        }
    } else {
        None
    };
    let (tmp, repo) = checkout::stage(path, before.is_some(), options.dry_run)?;
    let target = if options.rollback {
        checkout::rollback_target(&repo, before.as_ref())?
    } else {
        // Proving ancestry requires full history; fresh clones and initial
        // transitions off a synthetic launch baseline retain configured depth.
        let depth = (fast_forward_base.is_none() && sync.depth > 0).then_some(sync.depth);
        fetch_target_commit(&repo, &report.name, sync, depth, timeout)?
    };
    report.url = Some(sync.url.clone());
    report.git_ref = Some(sync.git_ref.clone());
    report.commit = Some(target.to_string());
    let rolling_back_to_seed = options.rollback && prev_state.is_some_and(|s| s.previous_seeded);
    if sync.requires_signature_verification() && !rolling_back_to_seed {
        let signers = verify::load_allowed_signers(sync)?;
        verify::verify_commit_signature(&repo, target, &signers)?;
    }
    if let Some(old) = &before {
        report.previous_commit = Some(old.head.to_string());
        if let Some(base) = fast_forward_base
            && !is_ancestor(&repo, base, target)
        {
            return Err(WrightError::ValidationError(format!(
                "checkout diverged from {} ({} -> {} is not a fast-forward); refusing rollback or force-pushed history",
                sync.git_ref, base, target
            )));
        }
        if old.head == target && !options.force && !old.interrupted && old.state.is_some() {
            report.status = SyncStatus::UpToDate;
            return Ok(None);
        }
    }
    let tree = repo
        .find_commit(target)
        .map_err(|e| WrightError::context("failed to load candidate commit", e))?
        .tree_id()
        .map_err(|e| WrightError::context("failed to load candidate tree", e))?
        .detach();
    checkout_tree_into_empty_dir(&repo, tree, tmp.path())?;
    checkout::record(&repo, sync, before.as_ref(), target, rolling_back_to_seed)?;
    checkout::inspect(tmp.path(), false)?;
    let index = wright_plan::PlanIndex::discover(&[tmp.path().to_owned()])?;
    let catalog = index.catalog()?;
    if catalog.is_empty() && catalog.folios().next().is_none() && catalog.issues().is_empty() {
        return Err(WrightError::ValidationError(
            "candidate contains no plans or folios".into(),
        ));
    }
    report.status = match (options.rollback, before.is_some(), options.dry_run) {
        (true, _, true) => SyncStatus::WouldRollBack,
        (true, _, false) => SyncStatus::RolledBack,
        (false, false, true) => SyncStatus::WouldClone,
        (false, false, false) => SyncStatus::Cloned,
        (false, true, true) => SyncStatus::WouldUpdate,
        (false, true, false) => SyncStatus::Updated,
    };
    Ok(Some(Candidate {
        path: path.clone(),
        directory: tmp,
        before,
    }))
}

fn select_repos(config: &GlobalConfig, requested: &[String]) -> Result<Vec<RepoConfig>> {
    if requested.is_empty() {
        return Ok(config.repos.clone());
    }

    if config.repos.is_empty() {
        return Err(WrightError::ValidationError(format!(
            "unknown repository '{}': no repositories configured in config.toml or repos.d/",
            requested[0]
        )));
    }

    let mut seen = HashSet::new();
    let mut selected = Vec::with_capacity(requested.len());
    for name in requested {
        if !seen.insert(name.as_str()) {
            continue;
        }
        let Some(repo) = config.repos.iter().find(|r| r.name == *name) else {
            let available: Vec<&str> = config.repos.iter().map(|r| r.name.as_str()).collect();
            return Err(WrightError::ValidationError(format!(
                "unknown repository '{name}' (configured repositories: {})",
                available.join(", ")
            )));
        };
        selected.push(repo.clone());
    }
    Ok(selected)
}

fn fetch_target_commit(
    repo: &gix::Repository,
    repo_name: &str,
    sync_cfg: &RepoSyncConfig,
    depth: Option<u32>,
    timeout_secs: u64,
) -> Result<gix::ObjectId> {
    let label = progress::source_label(&sync_cfg.url);
    let git_ref = sync_cfg.git_ref.as_str();

    let resolve_target = if is_commit_hash(git_ref) {
        let local_ref = local_fetch_ref(git_ref);
        let shallow = fetch_refs(
            repo,
            &sync_cfg.url,
            &[format!("+{git_ref}:{local_ref}")],
            depth,
            gix::remote::fetch::Tags::None,
            &label,
            repo_name,
            timeout_secs,
        );
        if let Err(e) = shallow {
            if is_terminal_fetch_error(&e) {
                return Err(e);
            }
            // Some servers refuse direct object requests. Fetch advertised
            // history without moving local branches or importing their tags
            // into a checkout that may contain the user's own refs.
            fetch_refs(
                repo,
                &sync_cfg.url,
                &[
                    "+refs/heads/*:refs/wright-mirror/heads/*".into(),
                    "+refs/tags/*:refs/wright-mirror/tags/*".into(),
                ],
                None,
                gix::remote::fetch::Tags::None,
                &label,
                repo_name,
                timeout_secs,
            )?;
        }
        git_ref.to_string()
    } else {
        let local_ref = local_fetch_ref(git_ref);
        fetch_refs(
            repo,
            &sync_cfg.url,
            &[format!("+{git_ref}:{local_ref}")],
            depth,
            gix::remote::fetch::Tags::None,
            &label,
            repo_name,
            timeout_secs,
        )?;
        local_ref
    };

    let id = repo
        .rev_parse_single(resolve_target.as_str())
        .map_err(|e| {
            WrightError::context(
                format!("failed to resolve git ref '{git_ref}' in repository '{repo_name}'"),
                e,
            )
        })?;
    let commit = id
        .object()
        .map_err(|e| WrightError::context("failed to load git object", e))?
        .peel_to_commit()
        .map_err(|e| WrightError::context("failed to peel git ref to commit", e))?;
    Ok(commit.id)
}

fn checkout_tree_into_empty_dir(
    repo: &gix::Repository,
    tree_id: gix::ObjectId,
    dest: &Path,
) -> Result<()> {
    let mut index = repo
        .index_from_tree(&tree_id)
        .map_err(|e| WrightError::context("failed to build git index", e))?;
    let mut checkout_options = repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(|e| WrightError::context("git checkout setup failed", e))?;
    checkout_options.destination_is_initially_empty = true;
    checkout_options.overwrite_existing = true;

    let interrupt = AtomicBool::new(false);
    gix::worktree::state::checkout(
        &mut index,
        dest,
        repo.objects
            .clone()
            .into_arc()
            .map_err(|e| WrightError::context("git object store error", e))?,
        &gix::progress::Discard,
        &gix::progress::Discard,
        &interrupt,
        checkout_options,
    )
    .map_err(|e| WrightError::context("git checkout failed", e))?;

    index
        .write(Default::default())
        .map_err(|e| WrightError::context("failed to write git index", e))?;
    Ok(())
}

fn update_head(repo: &gix::Repository, commit_id: gix::ObjectId) -> Result<()> {
    repo.edit_reference(gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange::default(),
            expected: gix::refs::transaction::PreviousValue::Any,
            new: gix::refs::Target::Object(commit_id),
        },
        name: "HEAD".try_into().expect("HEAD is a valid reference name"),
        deref: false,
    })
    .map_err(|e| WrightError::context("failed to update HEAD", e))?;
    Ok(())
}

fn is_ancestor(repo: &gix::Repository, ancestor: gix::ObjectId, descendant: gix::ObjectId) -> bool {
    if ancestor == descendant {
        return true;
    }
    let Ok(walk) = repo.rev_walk([descendant]).all() else {
        return false;
    };
    for info in walk.flatten() {
        if info.id == ancestor {
            return true;
        }
    }
    false
}

fn sync_lock_key(repo_path: &Path) -> String {
    let canonical = repo_path.canonicalize().unwrap_or_else(|_| {
        match (repo_path.parent(), repo_path.file_name()) {
            (Some(parent), Some(name)) => parent
                .canonicalize()
                .map(|p| p.join(name))
                .unwrap_or_else(|_| repo_path.to_path_buf()),
            _ => repo_path.to_path_buf(),
        }
    });
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn read_sync_state(git_dir: &Path) -> Result<Option<SyncState>> {
    match std::fs::read(git_dir.join(SYNC_STATE_FILE)) {
        Ok(raw) => serde_json::from_slice(&raw)
            .map(Some)
            .map_err(|e| WrightError::context("invalid sync state", e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn write_sync_state(git_dir: &Path, state: &SyncState) -> Result<()> {
    let text = serde_json::to_string_pretty(state)
        .map_err(|e| WrightError::context("failed to serialize sync state", e))?;
    std::fs::write(git_dir.join(SYNC_STATE_FILE), text).map_err(WrightError::IoError)?;
    Ok(())
}

fn short_sha(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

fn short_sha_opt(sha: Option<&str>) -> &str {
    sha.map(short_sha).unwrap_or("<unborn>")
}

fn print_human_report(report: &SyncReport) {
    if report.repos.is_empty() {
        crate::outln!("No repositories configured in config.toml or repos.d/; nothing to sync.");
        return;
    }

    for entry in &report.repos {
        match entry.status {
            SyncStatus::Cloned => {
                crate::cli_action!(
                    "Cloned",
                    "{} -> {} ({})",
                    entry.name,
                    entry.path.display(),
                    short_sha_opt(entry.commit.as_deref())
                );
            }
            SyncStatus::Updated => {
                crate::cli_action!(
                    "Updated",
                    "{} ({}..{})",
                    entry.name,
                    short_sha_opt(entry.previous_commit.as_deref()),
                    short_sha_opt(entry.commit.as_deref())
                );
            }
            SyncStatus::UpToDate => {
                crate::cli_action!(
                    "Up-to-date",
                    "{} ({})",
                    entry.name,
                    short_sha_opt(entry.commit.as_deref())
                );
            }
            SyncStatus::SkippedLocal => {
                crate::cli_action!(
                    "Skipped",
                    "{} (local: {})",
                    entry.name,
                    entry.path.display()
                );
            }
            SyncStatus::WouldClone => {
                crate::cli_action!(
                    "dry-run",
                    "would clone {} -> {} ({})",
                    entry.name,
                    entry.path.display(),
                    short_sha_opt(entry.commit.as_deref())
                );
            }
            SyncStatus::RolledBack | SyncStatus::WouldRollBack => {
                crate::cli_action!(
                    "Rollback",
                    "{}{} ({}..{})",
                    if report.dry_run {
                        "would roll back "
                    } else {
                        ""
                    },
                    entry.name,
                    short_sha_opt(entry.previous_commit.as_deref()),
                    short_sha_opt(entry.commit.as_deref())
                );
            }
            SyncStatus::WouldUpdate => {
                crate::cli_action!(
                    "dry-run",
                    "would update {} ({}..{})",
                    entry.name,
                    short_sha_opt(entry.previous_commit.as_deref()),
                    short_sha_opt(entry.commit.as_deref())
                );
            }
        }
    }
}
