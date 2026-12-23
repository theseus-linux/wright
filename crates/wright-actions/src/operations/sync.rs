//! Declarative plan repository synchronization (`wright sync`, ADR-0070).
//!
//! Synchronizes remote-backed `[[repos]]` entries into their configured local
//! directories using Wright's pure-Rust `gix` transport (ADR-0035), while
//! skipping purely local repositories and protecting against accidental data
//! loss (non-git directories, uncommitted edits, or local commit drift).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wright_config::{GlobalConfig, RepoConfig, RepoSyncConfig, RepoSyncKind};
use wright_lock::{LockMode, acquire_lock_path_with_timeout};

use crate::error::{Result, WrightError};
use crate::foundry::charge::git::{
    apply_repo_non_interactive_defaults, fetch_refs, is_commit_hash, is_terminal_fetch_error,
    local_fetch_ref, mirror_refspecs, os_str_from_bytes,
};
use crate::util::progress;

const SYNC_STATE_FILE: &str = "wright-sync-state.json";
const SYNC_IN_PROGRESS_FILE: &str = "wright-sync-in-progress";

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    /// Specific repository names to synchronize; empty means all configured `[[repos]]`.
    pub repos: Vec<String>,
    /// Preview planned synchronization actions without modifying disk.
    pub dry_run: bool,
    /// Allow resetting managed repositories with uncommitted edits or diverged HEAD.
    pub force: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncState {
    url: String,
    git_ref: String,
    commit: String,
}

/// Synchronize configured `[[repos]]` entries according to `options`.
pub async fn execute_sync(options: SyncOptions, config: &GlobalConfig) -> Result<SyncReport> {
    let selected = select_repos(config, &options.repos)?;
    let timeout_secs = config.network.download_timeout;
    let lock_dir = config.general.logs_dir.join("locks");
    let emit_json = options.json;

    let report = tokio::task::spawn_blocking(move || -> Result<SyncReport> {
        let mut results = Vec::with_capacity(selected.len());
        for repo in selected {
            let entry = sync_one_repo(&repo, &options, timeout_secs, &lock_dir)?;
            results.push(entry);
        }
        Ok(SyncReport {
            dry_run: options.dry_run,
            repos: results,
        })
    })
    .await
    .map_err(|e| WrightError::context("sync task panicked", e))??;

    if emit_json {
        super::print_json(&report)?;
    } else {
        print_human_report(&report);
    }

    Ok(report)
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

fn sync_one_repo(
    repo_cfg: &RepoConfig,
    options: &SyncOptions,
    timeout_secs: u64,
    lock_dir: &Path,
) -> Result<RepoSyncReport> {
    let Some(sync_cfg) = &repo_cfg.sync else {
        return Ok(RepoSyncReport {
            name: repo_cfg.name.clone(),
            path: repo_cfg.path.clone(),
            status: SyncStatus::SkippedLocal,
            url: None,
            git_ref: None,
            previous_commit: None,
            commit: None,
        });
    };

    match sync_cfg.kind {
        RepoSyncKind::Git => sync_git_repo(repo_cfg, sync_cfg, options, timeout_secs, lock_dir),
    }
}

fn sync_git_repo(
    repo_cfg: &RepoConfig,
    sync_cfg: &RepoSyncConfig,
    options: &SyncOptions,
    timeout_secs: u64,
    lock_dir: &Path,
) -> Result<RepoSyncReport> {
    let path = &repo_cfg.path;
    let parent = path.parent().ok_or_else(|| {
        WrightError::ValidationError(format!(
            "repository '{}' path '{}' has no parent directory",
            repo_cfg.name,
            path.display()
        ))
    })?;

    // Acquire a per-repository-path advisory lock in Wright's state lock dir
    // (avoids littering user parent directories and works for both root and non-root).
    let _lock = if !options.dry_run {
        std::fs::create_dir_all(parent).map_err(WrightError::IoError)?;
        let lock_path = sync_lock_path(lock_dir, path);
        Some(
            acquire_lock_path_with_timeout(
                &lock_path,
                LockMode::Exclusive,
                Duration::from_secs(30),
            )
            .map_err(|e| {
                WrightError::context(
                    format!(
                        "failed to acquire sync lock for repository '{}'",
                        repo_cfg.name
                    ),
                    e,
                )
            })?,
        )
    } else {
        None
    };

    // Case 1: Target path does not exist yet (or is an empty directory).
    let needs_initial_clone = if !path.exists() {
        true
    } else {
        if !path.is_dir() {
            return Err(WrightError::ValidationError(format!(
                "repository '{}' path '{}' exists and is not a directory",
                repo_cfg.name,
                path.display()
            )));
        }
        if !path.join(".git").exists() {
            let is_empty = std::fs::read_dir(path)
                .map_err(WrightError::IoError)?
                .next()
                .is_none();
            if is_empty {
                true
            } else {
                return Err(WrightError::ValidationError(format!(
                    "repository '{}' path '{}' already exists and is not a git repository; refusing to overwrite non-empty directory",
                    repo_cfg.name,
                    path.display()
                )));
            }
        } else {
            false
        }
    };

    if needs_initial_clone {
        if options.dry_run {
            return Ok(RepoSyncReport {
                name: repo_cfg.name.clone(),
                path: path.clone(),
                status: SyncStatus::WouldClone,
                url: Some(sync_cfg.url.clone()),
                git_ref: Some(sync_cfg.git_ref.clone()),
                previous_commit: None,
                commit: None,
            });
        }
        let commit_id = clone_atomically(repo_cfg, sync_cfg, parent, timeout_secs)?;
        return Ok(RepoSyncReport {
            name: repo_cfg.name.clone(),
            path: path.clone(),
            status: SyncStatus::Cloned,
            url: Some(sync_cfg.url.clone()),
            git_ref: Some(sync_cfg.git_ref.clone()),
            previous_commit: None,
            commit: Some(commit_id.to_string()),
        });
    }

    // Case 2: Existing Git repository.
    let mut repo = gix::open(path).map_err(|e| {
        WrightError::context(
            format!(
                "failed to open git repository '{}' at '{}'",
                repo_cfg.name,
                path.display()
            ),
            e,
        )
    })?;
    apply_repo_non_interactive_defaults(&mut repo);
    repo.committer_or_set_generic_fallback()
        .map_err(|e| WrightError::context("git identity setup failed", e))?;

    let old_oid = repo.head_id().ok().map(|id| id.detach());
    let old_commit_str = old_oid.map(|id| id.to_string());
    let prev_state = read_sync_state(repo.git_dir());
    let interrupted_sync = repo.git_dir().join(SYNC_IN_PROGRESS_FILE).exists();

    // Safety guards before mutating or previewing update.
    // If a previous `wright sync` crashed mid-checkout (`SYNC_IN_PROGRESS_FILE`
    // is present), allow automatic crash recovery without requiring `--force`.
    if !options.force && !interrupted_sync {
        if let Some(state) = &prev_state
            && old_commit_str.as_deref() != Some(state.commit.as_str())
        {
            return Err(WrightError::ValidationError(format!(
                "repository '{}' HEAD ({}) differs from last synced commit ({}); \
                 local commits or branch changes detected. Move local edits to a local repo or pass --force to reset.",
                repo_cfg.name,
                short_sha_opt(old_commit_str.as_deref()),
                short_sha(&state.commit),
            )));
        }

        if let Some(head_oid) = old_oid {
            let head_tree_id = repo
                .find_commit(head_oid)
                .map_err(|e| WrightError::context("failed to read current HEAD commit", e))?
                .tree_id()
                .map_err(|e| WrightError::context("failed to read current HEAD tree", e))?
                .detach();
            let dirty = find_worktree_modifications(&repo, path, head_tree_id)?;
            if !dirty.is_empty() {
                let sample: Vec<String> = dirty.iter().take(5).cloned().collect();
                let suffix = if dirty.len() > 5 {
                    format!(" (and {} more)", dirty.len() - 5)
                } else {
                    String::new()
                };
                return Err(WrightError::ValidationError(format!(
                    "repository '{}' at '{}' has local uncommitted modifications: {}{}. \
                     Move local edits to a local repo or pass --force to reset.",
                    repo_cfg.name,
                    path.display(),
                    sample.join(", "),
                    suffix,
                )));
            }
        }
    }

    // Dry-run fetches into a disposable bare repo so the managed repository is never written.
    if options.dry_run {
        let probe_tmp = tempfile::tempdir().map_err(WrightError::IoError)?;
        let mut probe_repo = gix::init_bare(probe_tmp.path())
            .map_err(|e| WrightError::context("git probe init failed", e))?;
        apply_repo_non_interactive_defaults(&mut probe_repo);
        let new_oid = fetch_target_commit(&probe_repo, &repo_cfg.name, sync_cfg, timeout_secs)?;
        let new_commit_str = new_oid.to_string();
        let status = if old_oid == Some(new_oid) {
            SyncStatus::UpToDate
        } else {
            SyncStatus::WouldUpdate
        };
        return Ok(RepoSyncReport {
            name: repo_cfg.name.clone(),
            path: path.clone(),
            status,
            url: Some(sync_cfg.url.clone()),
            git_ref: Some(sync_cfg.git_ref.clone()),
            previous_commit: old_commit_str,
            commit: Some(new_commit_str),
        });
    }

    // Real fetch into the existing repository.
    let new_oid = fetch_target_commit(&repo, &repo_cfg.name, sync_cfg, timeout_secs)?;
    let new_commit_str = new_oid.to_string();

    // Adopting a pre-existing manually cloned git repository without a sync state marker:
    // require fast-forward ancestry when HEAD differs, unless --force is passed.
    if prev_state.is_none()
        && !options.force
        && let Some(prev_oid) = old_oid
        && prev_oid != new_oid
        && !is_ancestor(&repo, prev_oid, new_oid)
    {
        return Err(WrightError::ValidationError(format!(
            "repository '{}' at '{}' diverged from {} ({} -> {} is not a fast-forward); \
             pass --force to reset.",
            repo_cfg.name,
            path.display(),
            sync_cfg.git_ref,
            short_sha(&prev_oid.to_string()),
            short_sha(&new_commit_str),
        )));
    }

    if old_oid == Some(new_oid) && !options.force && !interrupted_sync {
        write_sync_state(
            repo.git_dir(),
            &SyncState {
                url: sync_cfg.url.clone(),
                git_ref: sync_cfg.git_ref.clone(),
                commit: new_commit_str.clone(),
            },
        )?;
        return Ok(RepoSyncReport {
            name: repo_cfg.name.clone(),
            path: path.clone(),
            status: SyncStatus::UpToDate,
            url: Some(sync_cfg.url.clone()),
            git_ref: Some(sync_cfg.git_ref.clone()),
            previous_commit: old_commit_str,
            commit: Some(new_commit_str),
        });
    }

    // Replace working tree cleanly from new_oid's tree and update HEAD.
    // Write a crash-recovery journal marker before mutating the worktree and
    // remove it only once checkout, HEAD, and sync state are all committed.
    let new_tree_id = repo
        .find_commit(new_oid)
        .map_err(|e| WrightError::context("failed to read fetched commit", e))?
        .tree_id()
        .map_err(|e| WrightError::context("failed to read fetched tree", e))?
        .detach();

    let journal_path = repo.git_dir().join(SYNC_IN_PROGRESS_FILE);
    std::fs::write(&journal_path, &new_commit_str).map_err(WrightError::IoError)?;

    clear_worktree_except_git(path)?;
    checkout_tree_into_empty_dir(&repo, new_tree_id, path)?;
    update_head(&repo, new_oid)?;
    write_sync_state(
        repo.git_dir(),
        &SyncState {
            url: sync_cfg.url.clone(),
            git_ref: sync_cfg.git_ref.clone(),
            commit: new_commit_str.clone(),
        },
    )?;
    let _ = std::fs::remove_file(&journal_path);

    let status = if old_oid == Some(new_oid) && !interrupted_sync {
        SyncStatus::UpToDate
    } else {
        SyncStatus::Updated
    };

    Ok(RepoSyncReport {
        name: repo_cfg.name.clone(),
        path: path.clone(),
        status,
        url: Some(sync_cfg.url.clone()),
        git_ref: Some(sync_cfg.git_ref.clone()),
        previous_commit: old_commit_str,
        commit: Some(new_commit_str),
    })
}

fn clone_atomically(
    repo_cfg: &RepoConfig,
    sync_cfg: &RepoSyncConfig,
    parent: &Path,
    timeout_secs: u64,
) -> Result<gix::ObjectId> {
    let tmp = tempfile::Builder::new()
        .prefix(&format!(".wright-sync-{}-", repo_cfg.name))
        .tempdir_in(parent)
        .map_err(WrightError::IoError)?;

    let mut repo =
        gix::init(tmp.path()).map_err(|e| WrightError::context("local git init failed", e))?;
    apply_repo_non_interactive_defaults(&mut repo);
    repo.committer_or_set_generic_fallback()
        .map_err(|e| WrightError::context("git identity setup failed", e))?;

    let commit_id = fetch_target_commit(&repo, &repo_cfg.name, sync_cfg, timeout_secs)?;
    let tree_id = repo
        .find_commit(commit_id)
        .map_err(|e| WrightError::context("failed to load fetched commit", e))?
        .tree_id()
        .map_err(|e| WrightError::context("failed to load fetched tree", e))?
        .detach();

    checkout_tree_into_empty_dir(&repo, tree_id, tmp.path())?;
    update_head(&repo, commit_id)?;
    write_sync_state(
        repo.git_dir(),
        &SyncState {
            url: sync_cfg.url.clone(),
            git_ref: sync_cfg.git_ref.clone(),
            commit: commit_id.to_string(),
        },
    )?;

    // If an empty directory already sat at destination, remove it before atomic rename.
    if repo_cfg.path.exists() {
        std::fs::remove_dir(&repo_cfg.path).map_err(WrightError::IoError)?;
    }

    let staged_path = tmp.keep();
    if let Err(err) = std::fs::rename(&staged_path, &repo_cfg.path) {
        let _ = std::fs::remove_dir_all(&staged_path);
        return Err(WrightError::IoError(err));
    }

    Ok(commit_id)
}

fn fetch_target_commit(
    repo: &gix::Repository,
    repo_name: &str,
    sync_cfg: &RepoSyncConfig,
    timeout_secs: u64,
) -> Result<gix::ObjectId> {
    let label = progress::source_label(&sync_cfg.url);
    let git_ref = sync_cfg.git_ref.as_str();
    let depth = (sync_cfg.depth > 0).then_some(sync_cfg.depth);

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
            fetch_refs(
                repo,
                &sync_cfg.url,
                &mirror_refspecs(),
                None,
                gix::remote::fetch::Tags::All,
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

fn clear_worktree_except_git(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root).map_err(WrightError::IoError)? {
        let entry = entry.map_err(WrightError::IoError)?;
        if entry.file_name() == ".git" {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type().map_err(WrightError::IoError)?;
        if file_type.is_dir() {
            std::fs::remove_dir_all(&path).map_err(WrightError::IoError)?;
        } else {
            std::fs::remove_file(&path).map_err(WrightError::IoError)?;
        }
    }
    Ok(())
}

/// Compare working tree files on disk against `tree_id` (pure Rust, no `git` binary).
///
/// Reports modified, deleted, type-changed, mode-changed, and untracked paths
/// relative to `root` (excluding `.git`).
fn find_worktree_modifications(
    repo: &gix::Repository,
    root: &Path,
    tree_id: gix::ObjectId,
) -> Result<Vec<String>> {
    #[derive(Debug)]
    enum ExpectedEntry {
        File {
            oid: gix::ObjectId,
            executable: bool,
        },
        Symlink {
            target: Vec<u8>,
        },
    }

    fn collect_tree(
        repo: &gix::Repository,
        tree_id: gix::ObjectId,
        prefix: &Path,
        out: &mut BTreeMap<PathBuf, ExpectedEntry>,
    ) -> Result<()> {
        use gix::objs::tree::EntryKind;
        let tree = repo
            .find_tree(tree_id)
            .map_err(|e| WrightError::context("failed to read git tree", e))?;
        for entry in tree.iter() {
            let entry = entry.map_err(|e| WrightError::context("failed to decode git tree", e))?;
            let rel = prefix.join(os_str_from_bytes(entry.filename()));
            match entry.mode().kind() {
                EntryKind::Blob => {
                    out.insert(
                        rel,
                        ExpectedEntry::File {
                            oid: entry.oid().to_owned(),
                            executable: false,
                        },
                    );
                }
                EntryKind::BlobExecutable => {
                    out.insert(
                        rel,
                        ExpectedEntry::File {
                            oid: entry.oid().to_owned(),
                            executable: true,
                        },
                    );
                }
                EntryKind::Link => {
                    let blob = repo
                        .find_blob(entry.oid().to_owned())
                        .map_err(|e| WrightError::context("failed to read symlink blob", e))?;
                    out.insert(
                        rel,
                        ExpectedEntry::Symlink {
                            target: blob.data.clone(),
                        },
                    );
                }
                EntryKind::Tree => {
                    collect_tree(repo, entry.oid().to_owned(), &rel, out)?;
                }
                EntryKind::Commit => {}
            }
        }
        Ok(())
    }

    let mut expected = BTreeMap::new();
    collect_tree(repo, tree_id, Path::new(""), &mut expected)?;

    let mut dirty = BTreeSet::new();

    // 1. Check every expected tracked entry exists and matches content & mode.
    for (rel, spec) in &expected {
        let full = root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            dirty.insert(rel.display().to_string());
            continue;
        };
        match spec {
            ExpectedEntry::File { oid, executable } => {
                if !meta.file_type().is_file() {
                    dirty.insert(rel.display().to_string());
                    continue;
                }
                let is_exec = (meta.permissions().mode() & 0o111) != 0;
                if is_exec != *executable {
                    dirty.insert(rel.display().to_string());
                    continue;
                }
                let blob = repo
                    .find_blob(*oid)
                    .map_err(|e| WrightError::context("failed to read git blob", e))?;
                let disk_bytes = std::fs::read(&full).map_err(WrightError::IoError)?;
                if disk_bytes != blob.data {
                    dirty.insert(rel.display().to_string());
                }
            }
            ExpectedEntry::Symlink { target } => {
                if !meta.file_type().is_symlink() {
                    dirty.insert(rel.display().to_string());
                    continue;
                }
                let link_target = std::fs::read_link(&full).map_err(WrightError::IoError)?;
                if link_target.as_os_str() != os_str_from_bytes(target) {
                    dirty.insert(rel.display().to_string());
                }
            }
        }
    }

    // 2. Check for untracked files or symlinks on disk (skipping `.git`).
    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| e.file_name() != ".git")
    {
        let entry = entry.map_err(|e| WrightError::context("failed to scan worktree", e))?;
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .expect("walkdir entry is under root");
        if !expected.contains_key(rel) {
            dirty.insert(rel.display().to_string());
        }
    }

    Ok(dirty.into_iter().collect())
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

fn sync_lock_path(lock_dir: &Path, repo_path: &Path) -> PathBuf {
    let canonical = repo_path
        .canonicalize()
        .unwrap_or_else(|_| repo_path.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    lock_dir.join(format!("sync-{hex}.lock"))
}

fn read_sync_state(git_dir: &Path) -> Option<SyncState> {
    let raw = std::fs::read_to_string(git_dir.join(SYNC_STATE_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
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
                    "would clone {} -> {}",
                    entry.name,
                    entry.path.display()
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
