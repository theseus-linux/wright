//! Independent Git checkouts for sync, rollback and offline launch mirrors.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{CWD, RenameFlags, renameat_with};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use wright_config::RepoSyncConfig;

use super::{
    SYNC_IN_PROGRESS_FILE, SyncState, apply_repo_non_interactive_defaults, read_sync_state,
    update_head, write_sync_state,
};
use crate::builder::fetch::git::os_str_from_bytes;
use crate::error::{Result, WrightError};

const PREVIOUS: &str = "refs/wright-rollback/previous";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Current {
    pub head: gix::ObjectId,
    pub state: Option<SyncState>,
    pub interrupted: bool,
    git_metadata: [u8; 32],
}

fn invalid(message: impl Into<String>) -> WrightError {
    WrightError::ValidationError(message.into())
}

/// Check both the index and the filesystem. A staged change need not be
/// visible in the working tree. A legacy interrupted checkout may be missing
/// tracked files, but never excuse a changed file or an untracked addition.
pub(super) fn inspect(path: &Path, force: bool) -> Result<Option<Current>> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if !meta.is_dir() {
        return Err(invalid(format!(
            "{} must be a real directory",
            path.display()
        )));
    }
    if fs::read_dir(path)?.next().transpose()?.is_none() {
        return Ok(None);
    }
    let git = path.join(".git");
    if !git.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Err(invalid(format!(
            "{} is not a git repository with a private .git directory; refusing to overwrite non-empty directory",
            path.display()
        )));
    }
    for name in [
        "commondir",
        "worktrees",
        "objects/info/alternates",
        "index.lock",
    ] {
        if git.join(name).try_exists()? {
            return Err(invalid(format!(
                "unsupported shared or busy Git metadata: {}",
                git.join(name).display()
            )));
        }
    }
    let git_metadata = metadata_fingerprint(&git)?;
    let repo =
        gix::open(path).map_err(|e| WrightError::context("failed to open Git checkout", e))?;
    if repo.workdir().map(Path::canonicalize).transpose()? != Some(path.canonicalize()?) {
        return Err(invalid(format!(
            "{} is not a standalone worktree",
            path.display()
        )));
    }
    let head = repo
        .head_id()
        .map_err(|e| WrightError::context("cannot read checkout HEAD", e))?
        .detach();
    let state = read_sync_state(&git)?;
    let interrupted = state.is_some() && git.join(SYNC_IN_PROGRESS_FILE).is_file();
    if !force || state.is_none() {
        if let Some(saved) = &state
            && saved.commit != head.to_string()
        {
            return Err(invalid(format!(
                "{} HEAD ({head}) differs from last synced commit ({}); move local commits to a local repo or pass --force to reset",
                path.display(),
                saved.commit
            )));
        }
        let tree = repo
            .head_tree_id()
            .map_err(|e| WrightError::context("cannot read HEAD tree", e))?;
        let index = repo
            .index()
            .map_err(|e| WrightError::context("cannot read Git index", e))?;
        let expected = repo
            .index_from_tree(&tree)
            .map_err(|e| WrightError::context("cannot read HEAD index", e))?;
        let staged = !index
            .entries()
            .iter()
            .map(|e| (e.path(&index), e.mode, e.id))
            .eq(expected
                .entries()
                .iter()
                .map(|e| (e.path(&expected), e.mode, e.id)));
        let dirty = find_worktree_modifications(&repo, path, &expected, interrupted)?;
        if staged || !dirty.is_empty() {
            let sample = if staged {
                "staged changes".into()
            } else {
                dirty.into_iter().take(5).collect::<Vec<_>>().join(", ")
            };
            let advice = if state.is_some() {
                "Move edits to a local repository or pass --force to reset."
            } else {
                "Preserve this checkout and use a separate managed directory."
            };
            return Err(invalid(format!(
                "{} has local uncommitted modifications: {sample}. {advice}",
                path.display()
            )));
        }
    }
    Ok(Some(Current {
        head,
        state,
        interrupted,
        git_metadata,
    }))
}

/// Walk actual files without traversing symlinks. The index derived from
/// HEAD is authoritative even if the on-disk index was edited locally.
fn find_worktree_modifications(
    repo: &gix::Repository,
    root: &Path,
    expected: &gix::index::File,
    allow_missing: bool,
) -> Result<Vec<String>> {
    use gix::index::entry::Mode;
    let mut remaining: BTreeMap<_, _> = expected
        .entries()
        .iter()
        .filter(|e| e.mode != Mode::COMMIT)
        .map(|e| (Path::new(os_str_from_bytes(e.path(expected))), e))
        .collect();
    let mut dirty = BTreeSet::new();
    for entry in walkdir::WalkDir::new(root)
        .min_depth(1)
        .into_iter()
        .filter_entry(|e| e.depth() != 1 || e.file_name() != ".git")
    {
        let entry = entry.map_err(|e| WrightError::context("failed to scan worktree", e))?;
        if entry.file_type().is_dir() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .expect("entry within worktree");
        let Some(tracked) = remaining.remove(rel) else {
            dirty.insert(rel.display().to_string());
            continue;
        };
        let blob = repo
            .find_blob(tracked.id)
            .map_err(|e| WrightError::context("cannot read tracked blob", e))?;
        let matches = match tracked.mode {
            Mode::SYMLINK if entry.file_type().is_symlink() => {
                fs::read_link(entry.path())?.as_os_str().as_bytes() == blob.data
            }
            Mode::FILE | Mode::FILE_EXECUTABLE if entry.file_type().is_file() => {
                let executable = entry.path().symlink_metadata()?.mode() & 0o111 != 0;
                executable == (tracked.mode == Mode::FILE_EXECUTABLE)
                    && fs::read(entry.path())? == blob.data
            }
            _ => false,
        };
        if !matches {
            dirty.insert(rel.display().to_string());
        }
    }
    if !allow_missing {
        dirty.extend(remaining.keys().map(|path| path.display().to_string()));
    }
    Ok(dirty.into_iter().collect())
}

/// Detect edits to refs, config or other Git data during the fetch. Checking
/// HEAD alone would discard a concurrently created local branch on exchange.
fn metadata_fingerprint(git: &Path) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    for entry in walkdir::WalkDir::new(git)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|e| WrightError::context("cannot inspect Git metadata", e))?;
        let meta = entry.path().symlink_metadata()?;
        if !meta.is_dir() && !meta.is_file() {
            return Err(invalid(format!(
                "unsupported Git metadata link or special file: {}",
                entry.path().display()
            )));
        }
        hash.update(entry.path().as_os_str().as_bytes());
        hash.update(meta.ino().to_le_bytes());
        hash.update(meta.ctime().to_le_bytes());
        hash.update(meta.ctime_nsec().to_le_bytes());
    }
    Ok(hash.finalize().into())
}

/// Copy metadata into independent storage. A symlink or shared object store
/// could make a preview write through to the original repository.
fn copy_git(source: &Path, target: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(source).follow_root_links(false) {
        let entry = entry.map_err(|e| WrightError::context("cannot read Git metadata", e))?;
        let rel = entry
            .path()
            .strip_prefix(source)
            .expect("entry within .git");
        let dest = target.join(rel);
        if entry.file_type().is_dir() {
            fs::create_dir(dest)?;
        } else if entry.file_type().is_file() {
            if rel != Path::new(SYNC_IN_PROGRESS_FILE) {
                fs::copy(entry.path(), dest)?;
            }
        } else {
            return Err(invalid(format!(
                "unsupported Git metadata link or special file: {}",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

pub(super) fn stage(
    path: &Path,
    existing: bool,
    dry_run: bool,
) -> Result<(TempDir, gix::Repository)> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(".wright-sync-");
    let tmp = if dry_run {
        builder.tempdir()?
    } else {
        let parent = path
            .parent()
            .ok_or_else(|| invalid("missing repository parent"))?;
        fs::create_dir_all(parent)?;
        builder.tempdir_in(parent)?
    };
    let mut repo = if existing {
        if tmp.path().canonicalize()?.starts_with(path.canonicalize()?) {
            return Err(invalid("temporary directory must be outside the checkout"));
        }
        copy_git(&path.join(".git"), &tmp.path().join(".git"))?;
        gix::open(tmp.path())
            .map_err(|e| WrightError::context("cannot open staged Git checkout", e))?
    } else {
        gix::init(tmp.path())
            .map_err(|e| WrightError::context("cannot initialize staged Git checkout", e))?
    };
    apply_repo_non_interactive_defaults(&mut repo);
    repo.committer_or_set_generic_fallback()
        .map_err(|e| WrightError::context("git identity setup failed", e))?;
    Ok((tmp, repo))
}

pub(super) fn rollback_target(
    repo: &gix::Repository,
    current: Option<&Current>,
) -> Result<gix::ObjectId> {
    let recorded = current
        .and_then(|c| c.state.as_ref())
        .and_then(|s| s.previous.as_deref())
        .ok_or_else(|| invalid("no previous synced commit available for rollback"))?;
    let target = repo
        .rev_parse_single(PREVIOUS)
        .map_err(|e| WrightError::context("cannot resolve saved rollback commit", e))?
        .detach();
    if target.to_string() != recorded {
        return Err(invalid(
            "rollback reference differs from recorded previous commit",
        ));
    }
    Ok(target)
}

pub(super) fn record(
    repo: &gix::Repository,
    sync: &RepoSyncConfig,
    current: Option<&Current>,
    commit: gix::ObjectId,
    seeded: bool,
) -> Result<()> {
    let mut previous = None;
    let mut previous_seeded = false;
    if let Some(old) = current {
        let saved = if let Some(state) = &old.state {
            gix::ObjectId::from_hex(state.commit.as_bytes())
                .map_err(|e| WrightError::context("invalid saved commit", e))?
        } else {
            old.head
        };
        if saved != commit {
            repo.find_commit(saved)
                .map_err(|e| WrightError::context("cannot retain previous commit", e))?;
            repo.reference(
                PREVIOUS,
                saved,
                gix::refs::transaction::PreviousValue::Any,
                "wright sync",
            )
            .map_err(|e| WrightError::context("cannot retain previous commit", e))?;
            previous = Some(saved.to_string());
            previous_seeded = old.state.as_ref().is_some_and(|s| s.seeded);
        } else if let Some(state) = &old.state {
            previous.clone_from(&state.previous);
            previous_seeded = state.previous_seeded;
        }
    }
    update_head(repo, commit)?;
    write_sync_state(
        repo.git_dir(),
        &SyncState {
            url: sync.url.clone(),
            git_ref: sync.git_ref.clone(),
            commit: commit.to_string(),
            previous,
            seeded,
            previous_seeded,
        },
    )
}

/// One namespace operation publishes the checkout, including HEAD, index and
/// rollback state. TempDir now owns the displaced tree. No non-atomic fallback.
pub(super) fn activate(tmp: &TempDir, path: &Path, existing: bool) -> Result<()> {
    // TempDir starts private. Publish plans with the original directory's
    // mode or the parent directory's read/search permissions. Keep Git
    // credentials and fetch state private to the owner.
    let permissions = match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => meta.permissions(),
        Ok(_) => return Err(invalid("repository path changed type during sync")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !existing => {
            let parent = tmp.path().parent().expect("sibling temporary directory");
            let mode = fs::metadata(parent)?.mode();
            fs::Permissions::from_mode(0o700 | (mode & 0o055))
        }
        Err(e) => return Err(e.into()),
    };
    fs::set_permissions(tmp.path().join(".git"), fs::Permissions::from_mode(0o700))?;
    fs::set_permissions(tmp.path(), permissions)?;
    if existing {
        renameat_with(CWD, tmp.path(), CWD, path, RenameFlags::EXCHANGE).map_err(|e| {
            WrightError::context(
                format!("cannot atomically exchange {}", path.display()),
                std::io::Error::from(e),
            )
        })?;
    } else {
        // POSIX rename can replace an empty directory but never a populated one.
        fs::rename(tmp.path(), path)?;
    }
    Ok(())
}

/// Build an independent, deterministic Git baseline from the *generated*
/// mirror. Never import host history, hooks, credentials or untracked files.
pub(in crate::operations) fn seed_provision(
    path: &Path,
    sync: &RepoSyncConfig,
    mirror: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let current = inspect(path, false)?;
    if current.as_ref().is_some_and(|old| old.state.is_none()) {
        return Err(invalid(format!(
            "refusing to replace unmanaged checkout {}",
            path.display()
        )));
    }
    let (tmp, mut repo) = stage(path, current.is_some(), false)?;
    // Reflogs embed the builder's Git identity and wall clock, even when the
    // synthetic commit itself has a deterministic author and timestamp.
    repo.refs.write_reflog = gix::refs::store::WriteReflog::Disable;
    mirror(tmp.path())?;
    let tree = write_tree(&repo, tmp.path())?;
    let identity = gix::actor::Signature {
        name: "Wright".into(),
        email: "launch@wright.invalid".into(),
        time: Default::default(),
    };
    let commit = repo
        .write_object(&gix::objs::Commit {
            tree,
            parents: Default::default(),
            author: identity.clone(),
            committer: identity,
            encoding: None,
            message: "Wright launch mirror\n".into(),
            extra_headers: Vec::new(),
        })
        .map_err(|e| WrightError::context("cannot commit offline mirror", e))?
        .detach();
    repo.index_from_tree(&tree)
        .map_err(|e| WrightError::context("cannot index offline mirror", e))?
        .write(Default::default())
        .map_err(|e| WrightError::context("cannot write offline mirror index", e))?;
    record(&repo, sync, current.as_ref(), commit, true)?;
    inspect(tmp.path(), false)?;
    if inspect(path, false)? != current {
        return Err(invalid(
            "launch destination changed while preparing the mirror",
        ));
    }
    activate(&tmp, path, current.is_some())
}

fn write_tree(repo: &gix::Repository, dir: &Path) -> Result<gix::ObjectId> {
    use gix::objs::tree::{Entry, EntryKind};
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            if entry.path() == repo.git_dir() {
                continue;
            }
            return Err(invalid("nested .git directory in launch mirror"));
        }
        let kind = entry.file_type()?;
        let (mode, oid) = if kind.is_dir() {
            (EntryKind::Tree, write_tree(repo, &entry.path())?)
        } else {
            let (mode, bytes) = if kind.is_symlink() {
                (
                    EntryKind::Link,
                    fs::read_link(entry.path())?.as_os_str().as_bytes().to_vec(),
                )
            } else if kind.is_file() {
                let executable = entry.metadata()?.permissions().mode() & 0o111 != 0;
                (
                    if executable {
                        EntryKind::BlobExecutable
                    } else {
                        EntryKind::Blob
                    },
                    fs::read(entry.path())?,
                )
            } else {
                return Err(invalid("unsupported file in launch mirror"));
            };
            (
                mode,
                repo.write_blob(bytes)
                    .map_err(|e| WrightError::context("cannot write offline mirror blob", e))?
                    .detach(),
            )
        };
        entries.push(Entry {
            mode: mode.into(),
            filename: entry.file_name().as_bytes().into(),
            oid,
        });
    }
    entries.sort();
    Ok(repo
        .write_object(&gix::objs::Tree { entries })
        .map_err(|e| WrightError::context("cannot write offline mirror tree", e))?
        .detach())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_metadata_is_independent_of_the_build_directory_and_host_clock() {
        let temp = tempfile::tempdir().unwrap();
        let sync = RepoSyncConfig {
            url: "https://example.invalid/plans.git".into(),
            ..Default::default()
        };
        let snapshot = |name: &str| {
            let path = temp.path().join(name);
            seed_provision(&path, &sync, |root| {
                fs::write(
                    root.join("repo.toml"),
                    "name = 'test'\nlayout = 'sharded-v1'\n",
                )?;
                Ok(())
            })
            .unwrap();
            let repo = gix::open(&path).unwrap();
            let git = repo.git_dir();
            assert!(
                !git.join("logs/HEAD").exists(),
                "reflog would capture host identity and time"
            );
            let index = repo.index().unwrap();
            assert_eq!(index.entries().len(), 1);
            assert_eq!(index.entries()[0].stat, gix::index::entry::Stat::default());
            let head = repo.head_commit().unwrap();
            let identity = head.committer().unwrap();
            assert_eq!(identity.name, "Wright");
            assert_eq!(identity.email, "launch@wright.invalid");
            assert_eq!(identity.time().unwrap().seconds, 0);
            walkdir::WalkDir::new(git)
                .into_iter()
                .map(|e| e.unwrap())
                .filter(|e| e.file_type().is_file())
                .map(|e| {
                    (
                        e.path().strip_prefix(git).unwrap().to_owned(),
                        fs::read(e.path()).unwrap(),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(snapshot("first"), snapshot("other-build"));
    }
}
