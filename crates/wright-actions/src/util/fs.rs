//! Filesystem and permission utilities for public and diagnostic artifacts (ADR-0050).
//!
//! Provides deterministic permission sanitization immune to ambient process umask:
//! - Diagnostic logs and public workspaces are ensured to be world-readable/traversable (0755 / 0644).
//! - Special bits (like sticky bit on `/var/tmp`) and owner rights are preserved via bitwise OR.

use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
use rustix::io::Errno;
use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path};

/// Minimum permissions for Wright's public directories and diagnostics.
pub const DIR_PUBLIC_MODE: u32 = 0o755;
pub const FILE_PUBLIC_MODE: u32 = 0o644;

/// Only change the opened inode. Never resolve the pathname again for chmod.
fn relax_permissions(file: &File, target_mode: u32) -> io::Result<()> {
    let mode = file.metadata()?.permissions().mode();
    if mode | target_mode != mode {
        file.set_permissions(Permissions::from_mode(mode | target_mode))?;
    }
    Ok(())
}

/// Create the path, granting traversal only from the explicit managed root
/// down. An absolute build path may have a relative configured forge root.
/// Refuse links at every step, including intermediate directory components.
fn open_public_tree(path: &Path, root: &Path) -> io::Result<File> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid public directory boundary",
        )
    };
    if root.file_name().is_none() {
        return Err(invalid());
    }
    let path = std::path::absolute(path)?;
    let root = std::path::absolute(root)?;
    let suffix = path.strip_prefix(&root).map_err(|_| invalid())?;
    if suffix
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid());
    }

    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = File::from(openat(CWD, "/", flags | OFlags::PATH, Mode::empty())?);
    let first_managed = root.components().count() - 1;
    for (index, part) in path.components().enumerate().skip(1) {
        let name = part.as_os_str();
        // A private ancestor may be searchable but unreadable. O_PATH lets
        // us descend without opening it for read or changing its mode.
        let managed = index >= first_managed;
        let access = if managed {
            OFlags::RDONLY
        } else {
            OFlags::PATH
        };
        let open = || openat(&dir, name, flags | access, Mode::empty());
        let child = match open() {
            Err(Errno::NOENT) => {
                match mkdirat(&dir, name, Mode::from_raw_mode(DIR_PUBLIC_MODE)) {
                    Ok(()) | Err(Errno::EXIST) => (),
                    Err(error) => return Err(error.into()),
                }
                open()?
            }
            result => result?,
        };
        dir = child.into();
        if managed {
            relax_permissions(&dir, DIR_PUBLIC_MODE)?;
        }
    }
    Ok(dir)
}

/// Publish only the leaf, even when its parents also had to be created.
pub fn ensure_public_dir(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    ensure_public_tree(path, path)
}

pub async fn ensure_public_dir_async(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    ensure_public_tree_async(path, path).await
}

/// Both ends of the managed range are inclusive (ADR-0050).
pub fn ensure_public_tree(path: impl AsRef<Path>, root: &Path) -> io::Result<()> {
    open_public_tree(path.as_ref(), root).map(drop)
}

pub async fn ensure_public_tree_async(path: impl AsRef<Path>, root: &Path) -> io::Result<()> {
    let path = path.as_ref().to_owned();
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || ensure_public_tree(path, &root)).await?
}

/// Keep log writes and mode changes on a single regular file. In particular,
/// check the link count before truncating an existing stage log.
pub fn open_log(path: &Path, append: bool) -> io::Result<File> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "expected a private log inode");
    let parent = path.parent().ok_or_else(invalid)?;
    let dir = open_public_tree(parent, parent)?;
    let flags = OFlags::CREATE
        | OFlags::WRONLY
        | OFlags::APPEND
        | OFlags::CLOEXEC
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK;
    let file = File::from(openat(
        dir,
        path.file_name().ok_or_else(invalid)?,
        flags,
        Mode::from_raw_mode(FILE_PUBLIC_MODE),
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(invalid());
    }
    if !append {
        file.set_len(0)?;
    }
    relax_permissions(&file, FILE_PUBLIC_MODE)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn private(path: &Path) {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn only_explicitly_managed_directories_gain_access() {
        let home = tempdir().unwrap();
        let private_workspace = home.path().join("private");
        let forge = private_workspace.join("workshop");
        let package = forge.join("pkg-1");
        let logs = package.join("logs");
        for path in [home.path(), &private_workspace, &forge, &package, &logs] {
            private(path);
        }

        ensure_public_dir_async(&logs).await.unwrap();
        assert_eq!(mode(&logs), 0o755);
        assert_eq!(mode(&package), 0o700);
        assert_eq!(mode(&forge), 0o700);

        fs::set_permissions(&forge, Permissions::from_mode(0o1700)).unwrap();
        ensure_public_tree_async(&package, &forge).await.unwrap();
        assert_eq!(mode(&package), 0o755);
        assert_eq!(mode(&forge), 0o1755);
        assert_eq!(mode(&private_workspace), 0o700);
        assert_eq!(mode(home.path()), 0o700);
    }

    #[test]
    fn invalid_boundary_never_falls_back_to_the_filesystem_root() {
        let tmp = tempdir().unwrap();
        let forge = tmp.path().join("forge");
        let outside = tmp.path().join("outside");
        private(&forge);
        private(&outside);
        assert!(ensure_public_tree(&outside, &forge).is_err());
        assert!(ensure_public_tree(forge.join("../outside"), &forge).is_err());
        assert!(ensure_public_tree(&outside, Path::new("/")).is_err());
        assert!(ensure_public_dir(forge.join("..")).is_err());
        assert_eq!(mode(&outside), 0o700);
        assert_eq!(mode(&forge), 0o700);
    }

    #[test]
    fn reject_directory_links_before_creating_or_relaxing_their_targets() {
        let tmp = tempdir().unwrap();
        let private_dir = tmp.path().join("private");
        let link = tmp.path().join("link");
        private(&private_dir);
        symlink(&private_dir, &link).unwrap();
        assert!(ensure_public_dir(&link).is_err());
        assert!(ensure_public_dir(link.join("logs")).is_err());
        assert!(!private_dir.join("logs").exists());
        assert_eq!(mode(&private_dir), 0o700);
    }

    #[test]
    fn log_permissions_are_limited_to_regular_unshared_files() {
        let tmp = tempdir().unwrap();
        let logs = tmp.path().join("logs");
        private(&logs);
        let secret = tmp.path().join("private");
        fs::write(&secret, "secret").unwrap();
        fs::set_permissions(&secret, Permissions::from_mode(0o600)).unwrap();
        let log = logs.join("compile.log");
        symlink(&secret, &log).unwrap();
        assert!(open_log(&log, false).is_err());
        fs::remove_file(&log).unwrap();
        fs::hard_link(&secret, &log).unwrap();
        assert!(open_log(&log, false).is_err());
        assert_eq!(mode(&secret), 0o600);
        assert_eq!(fs::read_to_string(&secret).unwrap(), "secret");

        fs::remove_file(&log).unwrap();
        fs::write(&log, "prior").unwrap();
        fs::set_permissions(&log, Permissions::from_mode(0o600)).unwrap();
        open_log(&log, true).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "prior");
        assert_eq!(mode(&log), 0o644);
        assert_eq!(mode(&logs), 0o755);
        open_log(&log, false).unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "");
    }
}
