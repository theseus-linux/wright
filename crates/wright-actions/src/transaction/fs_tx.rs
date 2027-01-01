//! The single filesystem-transaction engine, shared by install, upgrade, and
//! remove.
//!
//! Every operation that mutates the target root does so through one
//! [`FsTransaction`]: it write-ahead journals each intent, preserves overwritten
//! content into a per-transaction backup store under the root, and can undo
//! the whole thing. There is exactly one such engine — no operation rolls its
//! own.
//!
//! # Invariants
//!
//! - **One journal per transaction**, under `<root>/var/lib/wright/rollback/`,
//!   never a process-global path. A batch's transaction can never replay
//!   another's entries.
//! - **Backups live under the root**, not in `/tmp`, so a crashed
//!   transaction's data survives a reboot for recovery.
//! - Replacements keep the live inode reachable until rename publishes its
//!   successor. Removals move the old name aside. A cross-mount copy is
//!   completed privately before either the backup or the payload is published.
//! - **Write-ahead**: adjacent creations of absent paths can share a sync.
//!   Their individual journal lines are durable before the first creation.
//! - **Directories are never relocated.** Ownership is per exact path, so a
//!   directory entry says nothing about its contents; a directory is only
//!   removed when empty, and only created-emptiness is rolled back.
//! - **Recovery decides from the registry, never from the journal alone.** A
//!   journal whose intents are all reflected in the registry describes a
//!   committed operation and is discarded; one that is not is undone. This is
//!   what makes a crash between the database write and journal cleanup safe.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::error::{Result, WrightError};
use wright_registry::database::{FileType, HistoryStatus, InstalledDb};

/// Directory (relative to the target root) holding in-flight transaction
/// journals and their backup stores.
pub(super) const ROLLBACK_SUBDIR: &str = "var/lib/wright/rollback";

/// What a transaction does to one part, recorded in the journal header so
/// recovery can resolve it against the registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsIntent {
    /// `install`, `upgrade`, or `remove`.
    pub action: String,
    #[serde(alias = "part_name")]
    pub package_name: String,
    /// The hash this transaction produces (install/upgrade) or removes
    /// (remove). Recovery compares it against the registry.
    #[serde(alias = "part_hash")]
    pub package_hash: Option<String>,
}

impl FsIntent {
    pub fn install(package_name: &str, hash: Option<&str>) -> Self {
        Self {
            action: "install".into(),
            package_name: package_name.into(),
            package_hash: hash.map(str::to_string),
        }
    }

    pub fn upgrade(package_name: &str, new_hash: Option<&str>) -> Self {
        Self {
            action: "upgrade".into(),
            package_name: package_name.into(),
            package_hash: new_hash.map(str::to_string),
        }
    }

    pub fn remove(package_name: &str, hash: Option<&str>) -> Self {
        Self {
            action: "remove".into(),
            package_name: package_name.into(),
            package_hash: hash.map(str::to_string),
        }
    }

    /// Whether this intent is reflected in the registry.
    async fn is_committed(&self, db: &InstalledDb) -> Result<bool> {
        let installed = db.get_package(&self.package_name).await?;
        match self.action.as_str() {
            "remove" => match installed {
                // Gone from the registry: the removal committed.
                None => Ok(true),
                // Still present. If we recorded the identity we were removing,
                // a different hash means the part was re-installed afterward
                // (so the removal did commit). If we have no recorded hash, the
                // only safe reading is "still here ⇒ not done".
                Some(p) => match &self.package_hash {
                    Some(h) => Ok(p.package_hash.as_deref() != Some(h.as_str())),
                    None => Ok(false),
                },
            },
            // install / upgrade: the part must exist carrying the hash this
            // transaction produced.
            _ => Ok(match installed {
                None => false,
                Some(p) => p.package_hash.is_some() && p.package_hash == self.package_hash,
            }),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum JournalLine {
    /// First line: what this transaction covers.
    Header {
        intents: Vec<FsIntent>,
        #[serde(default)]
        root: Option<PathBuf>,
        #[serde(default)]
        upgrade_id: Option<i64>,
    },
    /// A file or symlink was created. Undo: remove it.
    FileCreated { path: PathBuf },
    /// A directory was created. Undo: remove it (if empty).
    DirCreated { path: PathBuf },
    /// An empty directory was removed. Undo: recreate it.
    DirRemoved { path: PathBuf },
    /// `from` was moved to `to` (backup store or divert sibling). Undo: move back.
    Moved { from: PathBuf, to: PathBuf },
    /// An existing symlink was replaced; remember its old target. Undo: recreate.
    SymlinkReplaced { path: PathBuf, target: String },
}

/// In-memory mirror of the journal, driving the (common) non-crash rollback.
enum Entry {
    FileCreated(PathBuf),
    DirCreated(PathBuf),
    DirRemoved(PathBuf),
    Moved { from: PathBuf, to: PathBuf },
    SymlinkReplaced { path: PathBuf, target: String },
}

/// A write-ahead, crash-safe filesystem transaction under a single root.
pub struct FsTransaction {
    dir: PathBuf,
    journal_path: PathBuf,
    backup_root: PathBuf,
    root: PathBuf,
    entries: Vec<Entry>,
    active: bool,
}

impl FsTransaction {
    pub fn begin(root_dir: &Path, label: &str, intents: &[FsIntent]) -> Result<Self> {
        Self::begin_inner(root_dir, label, intents, None)
    }

    pub(super) fn begin_upgrade(root_dir: &Path, id: i64, intent: FsIntent) -> Result<Self> {
        Self::begin_inner(root_dir, &id.to_string(), &[intent], Some(id))
    }

    fn begin_inner(
        root_dir: &Path,
        label: &str,
        intents: &[FsIntent],
        upgrade_id: Option<i64>,
    ) -> Result<Self> {
        let dir = root_dir.join(ROLLBACK_SUBDIR).join(format!("tx-{label}"));
        let backup_root = dir.join("backup");
        let journal_path = dir.join("journal.jsonl");

        // Never destroy an earlier recovery record on a label collision.
        std::fs::create_dir_all(root_dir.join(ROLLBACK_SUBDIR))?;
        std::fs::create_dir(&dir)?;
        std::fs::create_dir(&backup_root).map_err(|e| {
            WrightError::context(
                format!("failed to create transaction dir {}", dir.display()),
                e,
            )
        })?;

        let tx = Self {
            dir,
            journal_path,
            backup_root,
            root: root_dir.to_path_buf(),
            entries: Vec::new(),
            active: true,
        };
        tx.append(&JournalLine::Header {
            intents: intents.to_vec(),
            root: Some(root_dir.to_owned()),
            upgrade_id,
        })?;
        if upgrade_id.is_some() {
            // Make the write-ahead record discoverable after power loss.
            for dir in tx.dir.ancestors().take(3) {
                std::fs::File::open(dir)?.sync_all()?;
            }
        }
        Ok(tx)
    }

    fn append(&self, line: &JournalLine) -> Result<()> {
        self.append_lines(std::iter::once(line))
    }

    fn append_lines<'a>(&self, lines: impl Iterator<Item = &'a JournalLine>) -> Result<()> {
        let mut bytes = Vec::new();
        for line in lines {
            serde_json::to_writer(&mut bytes, line)
                .map_err(|e| WrightError::context("failed to serialize journal line", e))?;
            bytes.push(b'\n');
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.journal_path)
            .map_err(|e| {
                WrightError::context(
                    format!(
                        "failed to open transaction journal {}",
                        self.journal_path.display()
                    ),
                    e,
                )
            })?;
        f.write_all(&bytes)
            .map_err(|e| WrightError::context("failed to write transaction journal", e))?;
        f.sync_data()
            .map_err(|e| WrightError::context("failed to fsync transaction journal", e))?;
        Ok(())
    }

    /// Write ahead only for paths known absent. A crash may leave a suffix
    /// uncreated: recovery's unlink/rmdir of missing names is a no-op.
    pub(super) fn prepare_creations(&self, paths: Vec<(PathBuf, bool)>) -> Result<()> {
        let lines: Vec<_> = paths
            .into_iter()
            .map(|(path, is_dir)| {
                if is_dir {
                    JournalLine::DirCreated { path }
                } else {
                    JournalLine::FileCreated { path }
                }
            })
            .collect();
        self.append_lines(lines.iter())
    }

    /// Record that `path` was created. `is_dir` selects the undo verb.
    pub fn record_created(&mut self, path: PathBuf, is_dir: bool) -> Result<()> {
        if is_dir {
            self.append(&JournalLine::DirCreated { path: path.clone() })?;
            self.entries.push(Entry::DirCreated(path));
        } else {
            self.append(&JournalLine::FileCreated { path: path.clone() })?;
            self.entries.push(Entry::FileCreated(path));
        }
        Ok(())
    }

    /// In-process rollback only undoes completed creations, even if a
    /// later path in a prepared batch failed or was never attempted.
    pub(super) fn finish_creation(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        prepared: bool,
    ) -> Result<()> {
        if !prepared {
            return self.record_created(path, is_dir);
        }
        self.entries.push(if is_dir {
            Entry::DirCreated(path)
        } else {
            Entry::FileCreated(path)
        });
        Ok(())
    }

    /// Record that an existing symlink at `path` was replaced, so it can be
    /// recreated on rollback. Call *before* overwriting.
    pub fn record_symlink_replaced(&mut self, path: PathBuf, target: String) -> Result<()> {
        self.append(&JournalLine::SymlinkReplaced {
            path: path.clone(),
            target: target.clone(),
        })?;
        self.entries.push(Entry::SymlinkReplaced { path, target });
        Ok(())
    }

    /// Move `path` into the backup store (if it exists), journaling the intent
    /// before the move. A no-op when nothing exists there. Never moves
    /// directories — that is the invariant that keeps untracked content safe.
    pub async fn back_up(&mut self, path: &Path) -> Result<()> {
        let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
            return Ok(());
        };
        if meta.is_dir() {
            return Ok(());
        }

        let rel = path
            .strip_prefix(&self.root)
            .map_err(|_| {
                WrightError::ValidationError(format!(
                    "path {} is not under root {}",
                    path.display(),
                    self.root.display()
                ))
            })?
            .to_path_buf();
        let backup = self.backup_root.join(&rel);
        if let Some(parent) = backup.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                WrightError::context(
                    format!("failed to create backup dir {}", parent.display()),
                    e,
                )
            })?;
        }

        self.append(&JournalLine::Moved {
            from: path.to_path_buf(),
            to: backup.clone(),
        })?;
        move_path(path, &backup).await.map_err(|e| {
            WrightError::context(format!("failed to back up {}", path.display()), e)
        })?;
        self.entries.push(Entry::Moved {
            from: path.to_path_buf(),
            to: backup,
        });
        Ok(())
    }

    /// Save a name without vacating it. Moved is also the undo record for
    /// an overwrite: rename the saved inode back over the replacement.
    /// Never follow a symlink, including a dangling one.
    pub(super) async fn preserve_for_replace(
        &mut self,
        path: &Path,
        diversion: Option<&Path>,
    ) -> Result<()> {
        let saved = match diversion {
            Some(target) => {
                match tokio::fs::symlink_metadata(target).await {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Ok(_) => {
                        return Err(WrightError::InstallError(format!(
                            "diversion already exists: {}",
                            target.display()
                        )));
                    }
                    Err(e) => return Err(WrightError::context("inspect diversion", e)),
                }
                target.to_path_buf()
            }
            None => self.dir.join(format!("replace-{}", self.entries.len())),
        };
        self.append(&JournalLine::Moved {
            from: path.to_path_buf(),
            to: saved.clone(),
        })?;
        match tokio::fs::hard_link(path, &saved).await {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::EXDEV | libc::EMLINK | libc::EPERM | libc::EOPNOTSUPP)
                ) =>
            {
                staged_copy(path, &saved).await.map_err(|e| {
                    WrightError::context(format!("failed to preserve {}", path.display()), e)
                })?;
            }
            Err(e) => {
                return Err(WrightError::context(
                    format!("failed to preserve {}", path.display()),
                    e,
                ));
            }
        }
        self.entries.push(Entry::Moved {
            from: path.to_path_buf(),
            to: saved.clone(),
        });
        if let Some(parent) = saved.parent() {
            std::fs::File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| WrightError::context("sync replacement backup directory", e))?;
        }
        Ok(())
    }

    /// Move `from` aside to `to` (a sibling path such as a divert target),
    /// journaling the intent first. Used when the destination is where the new
    /// content will land.
    pub async fn move_aside(&mut self, from: &Path, to: &Path) -> Result<()> {
        self.append(&JournalLine::Moved {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        })?;
        move_path(from, to).await.map_err(|e| {
            WrightError::context(
                format!("failed to move {} to {}", from.display(), to.display()),
                e,
            )
        })?;
        self.entries.push(Entry::Moved {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        });
        Ok(())
    }

    /// Remove `path` when it is an empty directory, journaling the removal so
    /// rollback recreates it. A no-op when absent or non-empty — never
    /// recurses, so foreign content is left untouched.
    pub async fn remove_empty_dir(&mut self, path: &Path) -> Result<()> {
        let Ok(meta) = tokio::fs::symlink_metadata(path).await else {
            return Ok(());
        };
        if !meta.is_dir() {
            return Ok(());
        }
        if tokio::fs::remove_dir(path).await.is_ok() {
            self.append(&JournalLine::DirRemoved {
                path: path.to_path_buf(),
            })?;
            self.entries.push(Entry::DirRemoved(path.to_path_buf()));
        }
        Ok(())
    }

    /// Convenience for the remove path: back up a registry file unless it is a
    /// directory (directories are handled by [`Self::remove_empty_dir`]).
    pub async fn back_up_entry(&mut self, rel: &str, file_type: FileType) -> Result<()> {
        if file_type == FileType::Directory {
            return Ok(());
        }
        let full = self.root.join(rel.trim_start_matches('/'));
        self.back_up(&full).await
    }

    /// Flush the installed payload and its directory entries before publishing
    /// the upgrade in SQLite. A rename alone does not make new data durable.
    pub(super) fn sync_upgrade(&self) -> Result<()> {
        let mut dirs = std::collections::BTreeSet::new();
        for entry in &self.entries {
            let path = match entry {
                Entry::FileCreated(path)
                | Entry::DirCreated(path)
                | Entry::DirRemoved(path)
                | Entry::SymlinkReplaced { path, .. } => path,
                Entry::Moved { from, .. } => from,
            };
            match path.symlink_metadata() {
                Ok(meta) if meta.is_file() => std::fs::File::open(path)?.sync_all()?,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            if let Some(parent) = path.parent() {
                dirs.insert(parent);
            }
        }
        for dir in dirs {
            match std::fs::File::open(dir) {
                Ok(file) => file.sync_all()?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Undo every recorded mutation, most recent first. Synchronous so it can
    /// run from `Drop`.
    pub fn rollback_blocking(&mut self) {
        for entry in self.entries.iter().rev() {
            match entry {
                Entry::FileCreated(path) | Entry::DirCreated(path) => {
                    let _ = std::fs::remove_file(path);
                    let _ = std::fs::remove_dir(path);
                }
                Entry::DirRemoved(path) => {
                    let _ = std::fs::create_dir_all(path);
                }
                Entry::Moved { from, to } => {
                    if let Err(e) = restore_path_blocking(to, from) {
                        warn!(event = "fs_tx.rollback_restore_failed", from = ?from, to = ?to,
                              error = %e, "Retaining transaction for recovery");
                        self.active = false;
                        return;
                    }
                }
                Entry::SymlinkReplaced { path, target } => {
                    let _ = std::fs::remove_file(path);
                    let _ = std::os::unix::fs::symlink(target, path);
                }
            }
        }
        self.discard();
    }

    /// Commit: the registry has been updated; the backup store is garbage.
    pub fn commit(&mut self) {
        self.discard();
    }

    fn discard(&mut self) {
        if self.active {
            let _ = std::fs::remove_dir_all(&self.dir);
            self.active = false;
        }
    }
}

impl Drop for FsTransaction {
    fn drop(&mut self) {
        // A transaction dropped without commit is an error path the caller did
        // not finalise: restore the filesystem and drop the journal, so the
        // next run sees a clean slate. The registry (settled by the caller's
        // explicit rollback, or by startup recovery) is the authority.
        if self.active {
            self.rollback_blocking();
        }
    }
}

/// Copy across mounts without exposing a partially written payload or
/// following a destination symlink. The final rename stays on one mount.
fn staged_copy_blocking(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let parent = dst.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let stage = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .prefix(".wright-")
        .tempdir_in(parent)?;
    let file = stage.path().join("payload");
    let meta = std::fs::symlink_metadata(src)?;
    if meta.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(src)?, &file)?;
    } else if meta.is_file() {
        std::fs::copy(src, &file)?;
        std::fs::File::open(&file)?.sync_all()?;
    } else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    std::fs::rename(file, dst)?;
    // Persist the destination directory entry on cross-mount copies (such as
    // FAT32 EFI partitions) immediately after atomic replacement.
    std::fs::File::open(parent)?.sync_all()
}

async fn staged_copy(src: &Path, dst: &Path) -> std::io::Result<()> {
    let (src, dst) = (src.to_owned(), dst.to_owned());
    tokio::task::spawn_blocking(move || staged_copy_blocking(&src, &dst)).await?
}

pub(super) async fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(src, dst).await {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            staged_copy(src, dst).await?;
            tokio::fs::remove_file(src).await
        }
        result => result,
    }
}

/// An interrupted write-ahead record can precede its backup. A previous
/// recovery attempt can also have consumed the backup already.
fn restore_path_blocking(to: &Path, from: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let saved = match std::fs::symlink_metadata(to) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if let Some(parent) = from.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Ok(live) = std::fs::symlink_metadata(from)
        && (saved.dev(), saved.ino()) == (live.dev(), live.ino())
    {
        // rename of two names for the same inode is a no-op. Drop the
        // redundant link, including an unpublished diversion.
        return std::fs::remove_file(to);
    }
    // A failed publication (e.g. a bind-mounted UKI returning EBUSY) can
    // leave an identical cross-device backup. Attempting to replace the
    // still-live original would fail again and block subsequent recovery.
    if let Ok(live) = std::fs::symlink_metadata(from)
        && live.is_file()
        && saved.is_file()
        && live.len() == saved.len()
        && (live.mode(), live.uid(), live.gid()) == (saved.mode(), saved.uid(), saved.gid())
        && let (Ok(a), Ok(b)) = (
            crate::util::checksum::sha256_file(from),
            crate::util::checksum::sha256_file(to),
        )
        && a == b
    {
        return std::fs::remove_file(to);
    }
    match std::fs::rename(to, from) {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            staged_copy_blocking(to, from)?;
            std::fs::remove_file(to)
        }
        result => result,
    }
}

// Extraction starts before we know the package name and can open its
// journal. Use a private namespace under the same writer lock so even a
// kill during extraction cannot strand a whole package in generic staging.
const UNPACK_PREFIX: &str = "unpack-";
const UNPACK_SUFFIX: usize = 12;

pub(super) fn unpack_upgrade(root: &Path) -> Result<tempfile::TempDir> {
    let base = root.join(ROLLBACK_SUBDIR);
    std::fs::create_dir_all(&base)?;
    Ok(tempfile::Builder::new()
        .prefix(UNPACK_PREFIX)
        .rand_bytes(UNPACK_SUFFIX)
        .tempdir_in(base)?)
}

/// Scan `<root>/var/lib/wright/rollback` and resolve every leftover
/// transaction against the registry. Returns the number handled.
///
/// A journal whose intents are not all reflected in the registry describes an
/// interrupted operation and is undone; one whose intents are committed is
/// discarded. This ordering — decide from the registry, never the journal
/// alone — is what makes a crash between the database write and journal
/// cleanup safe.
pub async fn recover_all(root_dir: &Path, db: &InstalledDb) -> Result<usize> {
    let base = root_dir.join(ROLLBACK_SUBDIR);
    let entries = match std::fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(WrightError::context(
                format!("failed to scan transaction rollback dir {}", base.display()),
                e,
            ));
        }
    };

    let mut handled = 0usize;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.starts_with(b"tx-") {
            recover_one(root_dir, &entry.path(), db).await?;
            handled += 1;
        } else if name
            .strip_prefix(UNPACK_PREFIX.as_bytes())
            .is_some_and(|suffix| {
                suffix.len() == UNPACK_SUFFIX && suffix.iter().all(u8::is_ascii_alphanumeric)
            })
        {
            // Only recovery under the exclusive command lock reaches here.
            // Payloads are disposable. Undo only needs the tx-* backups.
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(handled)
}

fn malformed(dir: &Path) -> WrightError {
    WrightError::InstallError(format!("invalid transaction journal in {}", dir.display()))
}

fn rebase(path: &mut PathBuf, original: &Path, root: &Path) -> Result<bool> {
    let relative = path.strip_prefix(original).map_err(|_| malformed(path))?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(malformed(path));
    }
    let esp = relative.starts_with("boot/efi");
    *path = root.join(relative);
    Ok(esp)
}

fn remove_created(path: &Path, dir: bool) -> std::io::Result<()> {
    let result = if dir {
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || (dir && e.kind() == std::io::ErrorKind::DirectoryNotEmpty) =>
        {
            Ok(())
        }
        other => other,
    }
}

async fn recover_one(root: &Path, dir: &Path, db: &InstalledDb) -> Result<()> {
    let content = std::fs::read_to_string(dir.join("journal.jsonl"))?;
    let mut records = content
        .lines()
        .map(|line| serde_json::from_str::<JournalLine>(line).map_err(|_| malformed(dir)));
    let Some(JournalLine::Header {
        intents,
        root: recorded,
        upgrade_id,
    }) = records.next().transpose()?
    else {
        return Err(malformed(dir));
    };
    if intents.is_empty() {
        return Err(malformed(dir));
    }
    let committed = if let Some(id) = upgrade_id {
        let [intent] = intents.as_slice() else {
            return Err(malformed(dir));
        };
        if intent.action != "upgrade" {
            return Err(malformed(dir));
        }
        db.upgrade_committed(id, &intent.package_name, intent.package_hash.as_deref())
            .await?
    } else {
        let mut done = true;
        for intent in &intents {
            if !intent.is_committed(db).await? {
                done = false;
                break;
            }
        }
        done
    };

    if committed {
        debug!(event = "fs_tx.recover_discard", dir = ?dir, "Discarding committed backups");
    } else {
        // The target may now be mounted at a different path, for instance
        // when recovery is run from Live. Validate the whole record before
        // mutating anything, including that boot files still land on the ESP.
        let old_root = recorded.as_deref().unwrap_or(root);
        let mut lines = records.collect::<Result<Vec<_>>>()?;
        let mut requires_esp = false;
        for line in &mut lines {
            requires_esp |= match line {
                JournalLine::Header { .. } => return Err(malformed(dir)),
                JournalLine::FileCreated { path }
                | JournalLine::DirCreated { path }
                | JournalLine::DirRemoved { path }
                | JournalLine::SymlinkReplaced { path, .. } => rebase(path, old_root, root)?,
                JournalLine::Moved { from, to } => {
                    rebase(from, old_root, root)? | rebase(to, old_root, root)?
                }
            };
        }
        if requires_esp && intents.iter().any(|intent| intent.action == "upgrade") {
            crate::operations::binary::check_esp(root)?;
        }
        info!(event = "fs_tx.recover_rollback", dir = ?dir, "Undoing interrupted transaction");
        for line in lines.iter().rev() {
            match line {
                JournalLine::FileCreated { path } => remove_created(path, false)?,
                JournalLine::DirCreated { path } => remove_created(path, true)?,
                JournalLine::DirRemoved { path } => std::fs::create_dir_all(path)?,
                JournalLine::Moved { from, to } => {
                    restore_path_blocking(to, from).map_err(|e| {
                        WrightError::context(
                            format!("failed to recover {} from {}", from.display(), to.display()),
                            e,
                        )
                    })?;
                }
                JournalLine::SymlinkReplaced { path, target } => {
                    remove_created(path, false)?;
                    std::os::unix::fs::symlink(target, path)?;
                }
                JournalLine::Header { .. } => unreachable!(),
            }
        }
        if let Some(id) = upgrade_id {
            db.update_history_status(id, HistoryStatus::RolledBack)
                .await?;
        }
    }

    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn recovery_reclaims_only_abandoned_upgrade_payloads() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("target");
        let payload = unpack_upgrade(&root).unwrap().keep();
        std::fs::write(payload.join("kernel"), b"unpacked").unwrap();
        let base = root.join(ROLLBACK_SUBDIR);
        let other = base.join("unpack-unrelated");
        std::fs::create_dir(&other).unwrap();
        let link = base.join("unpack-0123456789ab");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        // The next rescue boot mounts the same disk elsewhere.
        let mounted = dir.path().join("recovered");
        std::fs::rename(&root, &mounted).unwrap();
        assert_eq!(recover_all(&mounted, &db).await.unwrap(), 0);
        let after = mounted.join(ROLLBACK_SUBDIR);
        assert!(!after.join(payload.file_name().unwrap()).exists());
        assert!(after.join("unpack-unrelated").is_dir());
        assert!(after.join("unpack-0123456789ab").is_symlink());
    }

    #[tokio::test]
    async fn forced_upgrade_recovery_uses_commit_marker_and_current_mount() {
        use wright_registry::database::{HistoryAction, NewPackage, NewPlan};
        let db = InstalledDb::open_in_memory().await.unwrap();
        let id = db
            .insert_plan(NewPlan {
                name: "test",
                ..Default::default()
            })
            .await
            .unwrap();
        db.insert_package(NewPackage {
            name: "test",
            plan_id: id,
            package_hash: Some("same"),
            ..Default::default()
        })
        .await
        .unwrap();
        for (status, expected) in [
            (HistoryStatus::Pending, "before"),
            (HistoryStatus::Completed, "after"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("old-mount");
            let target = dir.path().join("new-mount");
            std::fs::create_dir(&root).unwrap();
            let path = root.join("file");
            std::fs::write(&path, "before").unwrap();
            let history = db
                .record_history(
                    "session",
                    "upgrade",
                    "test",
                    HistoryAction::Upgrade,
                    None,
                    None,
                    Some("same"),
                    Some("same"),
                    status,
                    None,
                )
                .await
                .unwrap();
            let mut tx = FsTransaction::begin_upgrade(
                &root,
                history,
                FsIntent::upgrade("test", Some("same")),
            )
            .unwrap();
            tx.back_up(&path).await.unwrap();
            std::fs::write(&path, "after").unwrap();
            std::mem::forget(tx);
            std::fs::rename(&root, &target).unwrap();
            std::fs::create_dir(&root).unwrap();
            std::fs::write(&path, "unrelated").unwrap();
            assert_eq!(recover_all(&target, &db).await.unwrap(), 1);
            assert_eq!(
                std::fs::read_to_string(target.join("file")).unwrap(),
                expected
            );
            assert_eq!(std::fs::read_to_string(path).unwrap(), "unrelated");
            assert_eq!(recover_all(&target, &db).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn missing_esp_stops_replay_before_any_path_is_changed() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("boot/efi/EFI/Linux/theseus.efi");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "old").unwrap();
        let later = root.path().join("later");
        let mut tx =
            FsTransaction::begin(root.path(), "esp", &[FsIntent::upgrade("uki", Some("new"))])
                .unwrap();
        tx.back_up(&path).await.unwrap();
        tx.record_created(later.clone(), false).unwrap();
        std::fs::write(&later, "keep").unwrap();
        let journal = tx.journal_path.clone();
        std::mem::forget(tx);
        assert!(recover_all(root.path(), &db).await.is_err());
        assert!(!path.exists());
        assert!(later.exists());
        assert!(journal.exists());
    }

    #[tokio::test]
    async fn interrupted_replacement_never_unlinks_the_original() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("loader");
        std::fs::write(&path, b"live").unwrap();
        let db = InstalledDb::open_in_memory().await.unwrap();
        for linked in [false, true] {
            let mut tx = FsTransaction::begin(
                root.path(),
                "replace",
                &[FsIntent::install("missing", Some("hash"))],
            )
            .unwrap();
            if linked {
                tx.preserve_for_replace(&path, None).await.unwrap();
            } else {
                tx.append(&JournalLine::Moved {
                    from: path.clone(),
                    to: tx.dir.join("not-created-yet"),
                })
                .unwrap();
            }
            std::mem::forget(tx);
            assert_eq!(recover_all(root.path(), &db).await.unwrap(), 1);
            assert_eq!(std::fs::read(&path).unwrap(), b"live");
        }
    }

    #[tokio::test]
    async fn restore_failure_retains_backup_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("loader");
        std::fs::write(&path, b"live").unwrap();
        let mut tx = FsTransaction::begin(
            root.path(),
            "retry",
            &[FsIntent::install("missing", Some("hash"))],
        )
        .unwrap();
        tx.preserve_for_replace(&path, None).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("unrelated"), b"keep").unwrap();
        tx.rollback_blocking();
        let db = InstalledDb::open_in_memory().await.unwrap();
        assert!(recover_all(root.path(), &db).await.is_err());
        assert_eq!(std::fs::read(path.join("unrelated")).unwrap(), b"keep");
        std::fs::remove_file(path.join("unrelated")).unwrap();
        std::fs::remove_dir(&path).unwrap();
        assert_eq!(recover_all(root.path(), &db).await.unwrap(), 1);
        assert_eq!(std::fs::read(path).unwrap(), b"live");
    }

    #[tokio::test]
    async fn cross_mount_overwrite_and_rollback_preserve_link_and_file() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
            return;
        };
        if root.path().metadata().unwrap().dev() == other.path().metadata().unwrap().dev() {
            return;
        }
        let first = other.path().join("file");
        let second = other.path().join("link");
        std::fs::write(&first, b"before").unwrap();
        symlink("dangling", &second).unwrap();
        let mut tx = FsTransaction::begin(root.path(), "exdev", &[]).unwrap();
        tx.preserve_for_replace(&first, None).await.unwrap();
        tx.preserve_for_replace(&second, None).await.unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"before");
        assert_eq!(std::fs::read_link(&second).unwrap(), Path::new("dangling"));
        let source = root.path().join("new");
        symlink("after", &source).unwrap();
        move_path(&source, &first).await.unwrap();
        std::fs::write(&source, b"replacement").unwrap();
        move_path(&source, &second).await.unwrap();
        assert_eq!(std::fs::read_link(&first).unwrap(), Path::new("after"));
        assert_eq!(std::fs::read(&second).unwrap(), b"replacement");
        assert!(!other.path().join("dangling").exists());
        tx.rollback_blocking();
        assert_eq!(std::fs::read(first).unwrap(), b"before");
        assert_eq!(std::fs::read_link(second).unwrap(), Path::new("dangling"));
    }

    #[tokio::test]
    async fn back_up_then_rollback_restores_bytes() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("etc/app.conf");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"original").unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t1", &[FsIntent::remove("app", None)]).unwrap();
        tx.back_up(&file).await.unwrap();
        assert!(!file.exists(), "backup should have moved the file away");

        tx.rollback_blocking();
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
    }

    #[tokio::test]
    async fn commit_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("usr/bin/tool");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"x").unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t2", &[FsIntent::remove("tool", None)]).unwrap();
        tx.back_up(&file).await.unwrap();
        tx.commit();

        assert!(!file.exists());
        assert!(!root.path().join(ROLLBACK_SUBDIR).join("tx-t2").exists());
    }

    #[tokio::test]
    async fn directories_are_never_backed_up() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("etc/sysctl.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("admin.conf"), b"foreign").unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t3", &[FsIntent::remove("p", None)]).unwrap();
        tx.back_up_entry("/etc/sysctl.d", FileType::Directory)
            .await
            .unwrap();

        assert!(dir.is_dir(), "directory must not be relocated");
        assert_eq!(std::fs::read(dir.join("admin.conf")).unwrap(), b"foreign");
    }

    #[tokio::test]
    async fn created_file_and_dir_roll_back() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("usr/share/new");
        let file = dir.join("data");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, b"new").unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t4", &[FsIntent::install("p", Some("h"))]).unwrap();
        tx.record_created(dir.clone(), true).unwrap();
        tx.record_created(file.clone(), false).unwrap();
        tx.rollback_blocking();

        assert!(!file.exists(), "created file must be removed on rollback");
        assert!(!dir.exists(), "created dir must be removed on rollback");
    }

    #[tokio::test]
    async fn empty_directory_removal_is_recreated_on_rollback() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("usr/share/empty");
        std::fs::create_dir_all(&dir).unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t5", &[FsIntent::remove("p", None)]).unwrap();
        tx.remove_empty_dir(&dir).await.unwrap();
        assert!(!dir.exists());

        tx.rollback_blocking();
        assert!(dir.is_dir(), "rollback must recreate the removed dir");
    }

    #[tokio::test]
    async fn non_empty_directory_is_left_in_place() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("etc/pkg.d");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("user.conf"), b"keep").unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t6", &[FsIntent::remove("p", None)]).unwrap();
        tx.remove_empty_dir(&dir).await.unwrap();

        assert!(dir.is_dir(), "non-empty dir must survive");
        assert!(dir.join("user.conf").exists());
    }

    #[tokio::test]
    async fn back_up_dangling_symlink_succeeds_and_restores() {
        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("usr/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let symlink = bin_dir.join("broken_link");
        // Point to a non-existent target to simulate a dangling symlink
        tokio::fs::symlink("target_that_does_not_exist", &symlink)
            .await
            .unwrap();

        let mut tx =
            FsTransaction::begin(root.path(), "t7", &[FsIntent::upgrade("p", Some("h"))]).unwrap();
        tx.back_up(&symlink).await.unwrap();
        assert!(!symlink.exists() && symlink.symlink_metadata().is_err());

        tx.rollback_blocking();
        assert!(symlink.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            tokio::fs::read_link(&symlink)
                .await
                .unwrap()
                .to_str()
                .unwrap(),
            "target_that_does_not_exist"
        );
    }
}
