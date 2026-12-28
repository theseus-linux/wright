//! Binary delivery must never write boot files to an unmounted directory.
//! Check the installed files during resolution and the actual incoming tar
//! members after authentication, before the first package commits.
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use nix::sys::statfs::{MSDOS_SUPER_MAGIC, statfs};
use nix::sys::statvfs::{FsFlags, Statvfs, statvfs};

use super::invalid;
use crate::error::{Result, WrightError};

const MISSING: &str = "mount the EFI system partition before upgrading boot files";

fn fstab_device(fstab: &str) -> Result<Option<PathBuf>> {
    let mut device = None;
    for line in fstab.lines() {
        let mut fields = line.split('#').next().unwrap_or("").split_whitespace();
        let Some(source) = fields.next() else {
            continue;
        };
        if fields.next() != Some("/boot/efi") {
            continue;
        }
        if device.is_some() {
            return Err(invalid("ambiguous /boot/efi in fstab"));
        }
        let path = if let Some((kind, id)) = source.split_once('=') {
            let dir = match kind {
                "UUID" => "by-uuid",
                "PARTUUID" => "by-partuuid",
                "LABEL" => "by-label",
                "PARTLABEL" => "by-partlabel",
                _ => return Err(invalid("unsupported EFI partition identifier in fstab")),
            };
            if Path::new(id).file_name().and_then(|s| s.to_str()) != Some(id) {
                return Err(invalid("invalid EFI partition identifier in fstab"));
            }
            Path::new("/dev/disk").join(dir).join(id)
        } else if source.starts_with("/dev/") {
            PathBuf::from(source)
        } else {
            return Err(invalid("expected an EFI block device in fstab"));
        };
        device = Some(path);
    }
    Ok(device)
}

fn mounted(root: &Path) -> Result<Statvfs> {
    let boot = root.join("boot");
    let esp = boot.join("efi");
    if !boot.symlink_metadata().is_ok_and(|m| m.is_dir())
        || !esp.symlink_metadata().is_ok_and(|m| m.is_dir())
    {
        return Err(invalid(MISSING));
    }
    let dev = esp.metadata()?.dev();
    if dev == boot.metadata()?.dev()
        || !statfs(&esp).is_ok_and(|fs| fs.filesystem_type() == MSDOS_SUPER_MAGIC)
    {
        return Err(invalid(MISSING));
    }
    let stats = statvfs(&esp).map_err(|e| WrightError::context("inspect EFI partition", e))?;
    if stats.flags().contains(FsFlags::ST_RDONLY) {
        return Err(invalid("EFI system partition is read-only"));
    }
    // Resolve the target's device identifiers in the running system's /dev,
    // including when the target is offline under --root.
    let fstab = root.join("etc/fstab");
    if fstab.try_exists()?
        && let Some(expected) = fstab_device(&fs::read_to_string(fstab)?)?
        && !expected
            .metadata()
            .is_ok_and(|m| m.file_type().is_block_device() && m.rdev() == dev)
    {
        return Err(invalid(format!(
            "EFI system partition does not match {}",
            expected.display()
        )));
    }
    Ok(stats)
}

pub(crate) fn check_esp(root: &Path) -> Result<()> {
    mounted(root).map(|_| ())
}

pub(super) fn check_incoming(root: &Path, packages: &[PathBuf]) -> Result<()> {
    let mut stats = None;
    let mut required = 0_u64;
    for package in packages {
        let mut archive = tar::Archive::new(zstd::Decoder::new(fs::File::open(package)?)?);
        for entry in archive.entries()? {
            let entry = entry?;
            let path = entry.path()?;
            let path = path.strip_prefix(".").unwrap_or(&path);
            if !path.starts_with("boot/efi") {
                continue;
            }
            let fs = match stats {
                None => stats.insert(mounted(root)?),
                Some(ref mut fs) => fs,
            };
            let kind = entry.header().entry_type();
            if !kind.is_file() && !kind.is_dir() {
                return Err(invalid("unsupported entry on the EFI system partition"));
            }
            // Staged replacements coexist with old files until publication.
            // Round each file separately and allow a cluster per directory.
            let block = fs.fragment_size().max(1);
            required = required.saturating_add(entry.size().max(1).div_ceil(block));
            if required > fs.blocks_available() {
                return Err(invalid("insufficient space on the EFI system partition"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_device_selection_is_unambiguous() {
        let fstab = "# UUID=old /boot/efi vfat defaults\nUUID=root / ext4 defaults\nUUID=ACED-1234 /boot/efi vfat quiet,nofail 0 2\n";
        assert_eq!(
            fstab_device(fstab).unwrap(),
            Some(PathBuf::from("/dev/disk/by-uuid/ACED-1234"))
        );
        assert_eq!(fstab_device("UUID=root / ext4 defaults").unwrap(), None);
        assert!(fstab_device(&fstab.repeat(2)).is_err());
        assert!(fstab_device("UUID=../bad /boot/efi vfat").is_err());
    }

    #[test]
    fn another_directory_is_not_an_esp() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("boot/efi")).unwrap();
        assert!(check_esp(dir.path()).is_err());
        fs::remove_dir(dir.path().join("boot/efi")).unwrap();
        std::os::unix::fs::symlink("/", dir.path().join("boot/efi")).unwrap();
        assert!(check_esp(dir.path()).is_err());
    }
}
