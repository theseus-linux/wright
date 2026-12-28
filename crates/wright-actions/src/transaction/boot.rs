//! Opt-in counted boots for packages shipping a systemd-boot UKI.
//! The immutable image and fallback are registered. systemd-boot owns
//! the mutable attempt counter, including its rename on a successful boot.
use super::{fs::publish, fs_tx::FsTransaction, modules};
use crate::error::{Result, WrightError};
use crate::util::checksum::sha256_file;
use std::fs;
use std::path::{Path, PathBuf};
use wright_registry::database::{FileEntry, FileType};

const MARKER: &str = "/usr/lib/wright/boot/uki";
const LOADER: &str = "/boot/efi/loader/loader.conf";
const ENTRIES: &str = "boot/efi/loader/entries";
const IMAGES: &str = "/boot/efi/EFI/Linux/";

fn invalid(reason: impl Into<String>) -> WrightError {
    WrightError::UpgradeError(reason.into())
}

pub(super) struct Activation {
    id: String,
    image: String,
}

impl Activation {
    fn trial(&self) -> String {
        format!(
            "title {} (trial)\nuki /EFI/Linux/{}.efi\n",
            self.id, self.id
        )
    }

    fn counter(&self, suffix: &str) -> PathBuf {
        Path::new(ENTRIES).join(format!("{}-trial{suffix}.conf", self.id))
    }

    pub(super) fn prepare(
        root: &Path,
        stage: &Path,
        old: &[FileEntry],
        new: &[FileEntry],
    ) -> Result<Option<Self>> {
        if !new.iter().any(|e| e.path == MARKER) {
            if old.iter().any(|e| e.path == MARKER) {
                return Err(invalid("upgrade would remove the counted boot policy"));
            }
            return Ok(None);
        }
        crate::operations::binary::check_esp(root)?;
        Self::stage(root, stage, old, new).map(Some)
    }

    fn stage(root: &Path, stage: &Path, old: &[FileEntry], new: &[FileEntry]) -> Result<Self> {
        modules::check_trial(root)?;
        let krel = modules::release(&stage.join(&MARKER[1..]))?;
        if modules::release(&root.join("usr/lib/wright/boot/kernel"))? != krel
            || modules::release(&root.join(format!("usr/lib/modules/{krel}/kernelrelease")))?
                != krel
        {
            return Err(invalid("UKI requires its matching installed kernel"));
        }
        let mut images = new
            .iter()
            .filter(|e| e.path.starts_with(IMAGES) && e.path.ends_with(".efi"));
        let entry = images.next().ok_or_else(|| invalid("missing UKI"))?;
        let image = &entry.path;
        let id = &image[IMAGES.len()..image.len() - 4];
        if images.next().is_some()
            || entry.file_type != FileType::File
            || id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            || matches!(id, "linux" | "boot" | "systemd")
        {
            return Err(invalid(
                "expected one stable UKI with a safe entry identifier",
            ));
        }
        let activation = Self {
            id: id.to_owned(),
            image: image.clone(),
        };
        let expected = fs::read_to_string(stage.join("usr/lib/wright/boot/uki.sha256"))?;
        if entry.file_hash.as_deref() != expected.strip_suffix('\n') || entry.file_hash.is_none() {
            return Err(invalid("incoming UKI digest mismatch"));
        }
        let loader = fs::read_to_string(stage.join(&LOADER[1..]))?;
        for (key, name) in [("preferred", "trial"), ("default", "previous")] {
            let want = format!("{key} {id}-{name}.conf");
            let mut lines = loader
                .lines()
                .filter(|l| l.split_whitespace().next() == Some(key));
            if lines.next() != Some(&want) || lines.next().is_some() {
                return Err(invalid(
                    "loader configuration does not select the counted boot entries",
                ));
            }
        }
        // Never adopt an untracked image, overwrite a local entry, or copy
        // a damaged current UKI over the last working fallback.
        let previous = format!("/boot/efi/EFI/{id}/previous.efi");
        let fallback = format!("/{ENTRIES}/{id}-previous.conf");
        for path in [image, &previous, &fallback] {
            let file = root.join(&path[1..]);
            let registered = old.iter().find(|e| &e.path == path);
            if let Some(e) = registered {
                if e.file_type != FileType::File
                    || !file.symlink_metadata()?.is_file()
                    || e.file_hash.as_ref() != Some(&sha256_file(&file)?)
                {
                    return Err(invalid(format!("changed boot file: {path}")));
                }
            } else if path == image || file.try_exists()? {
                return Err(invalid(format!("unowned boot file: {path}")));
            }
        }
        if new.iter().any(|file| {
            file.path
                .to_ascii_lowercase()
                .starts_with(&format!("/{ENTRIES}/{id}-trial"))
        }) {
            return Err(invalid("archive must not own mutable boot counters"));
        }
        let blessed = root.join(activation.counter(""));
        if blessed.try_exists()? && fs::read_to_string(&blessed)? != activation.trial() {
            return Err(invalid("refusing to replace a foreign boot entry"));
        }
        for path in [&previous, &fallback] {
            let dest = stage.join(&path[1..]);
            if dest.try_exists()? {
                return Err(invalid(
                    "incoming archive collides with a generated boot file",
                ));
            }
            fs::create_dir_all(dest.parent().unwrap())?;
        }
        fs::copy(root.join(&image[1..]), stage.join(&previous[1..]))?;
        fs::write(
            stage.join(&fallback[1..]),
            format!("title {id} (previous)\nuki /EFI/{id}/previous.efi\n"),
        )?;
        Ok(activation)
    }

    pub(super) fn order(&self, files: &mut [FileEntry]) {
        // Publish the previous image, its entry and the health check before
        // redirecting the loader. The current image is installed separately.
        files.sort_by_key(|e| {
            if e.path == self.image {
                2
            } else if e.path == LOADER {
                1
            } else {
                0
            }
        });
    }

    pub(super) async fn activate(
        &self,
        root: &Path,
        stage: &Path,
        tx: &mut FsTransaction,
    ) -> Result<()> {
        tx.sync_upgrade()?;
        let blessed = root.join(self.counter(""));
        let had_blessing = blessed.try_exists()?;
        if had_blessing {
            tx.back_up(&blessed).await?;
        }
        let image = &self.image[1..];
        let dest = root.join(image);
        publish(
            tx,
            &stage.join(image),
            &dest,
            Some(&dest.symlink_metadata()?),
            false,
            None,
        )
        .await?;
        tx.sync_upgrade()?;
        // Firmware can rename the counter before an interrupted database
        // commit is recovered. Include its possible successors in the undo log.
        let mut aliases = Vec::new();
        if !had_blessing {
            aliases.push((blessed, false));
        }
        for suffix in ["+2-1", "+1-2", "+0-3"] {
            let next = root.join(self.counter(suffix));
            if next.try_exists()? {
                return Err(invalid("unexpected boot counter"));
            }
            aliases.push((next, false));
        }
        tx.prepare_creations(aliases)?;
        let trial = self.counter("+3");
        let source = stage.join(&trial);
        fs::write(&source, self.trial())?;
        publish(tx, &source, &root.join(trial), None, false, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transaction::{FsIntent, recover_transactions};
    use wright_registry::database::InstalledDb;

    fn write(root: &Path, path: &str, content: &str) -> FileEntry {
        let file = root.join(&path[1..]);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, content).unwrap();
        FileEntry {
            path: path.to_string(),
            file_hash: Some(sha256_file(&file).unwrap()),
            file_type: FileType::File,
            file_mode: None,
            file_size: None,
            is_config: false,
        }
    }

    const IMAGE: &str = "/boot/efi/EFI/Linux/example.efi";
    fn fixture(root: &Path, stage: &Path) -> (Vec<FileEntry>, Vec<FileEntry>) {
        let current = write(root, IMAGE, "known-good");
        write(root, "/usr/lib/wright/boot/kernel", "6.18.71-6\n");
        write(
            root,
            "/usr/lib/modules/6.18.71-6/kernelrelease",
            "6.18.71-6\n",
        );
        fs::create_dir_all(root.join(ENTRIES)).unwrap();
        let next = write(stage, IMAGE, "candidate");
        let digest = format!("{}\n", next.file_hash.as_ref().unwrap());
        (
            vec![current],
            vec![
                next,
                write(stage, MARKER, "6.18.71-6\n"),
                write(stage, "/usr/lib/wright/boot/uki.sha256", &digest),
                write(
                    stage,
                    LOADER,
                    "preferred example-trial.conf\ndefault example-previous.conf\n",
                ),
            ],
        )
    }

    #[test]
    fn refuses_mismatched_kernel_modified_uki_and_local_fallback() {
        for (name, content) in [
            ("/usr/lib/wright/boot/kernel", "wrong\n"),
            (IMAGE, "damaged"),
            ("/boot/efi/EFI/example/previous.efi", "private"),
            ("/boot/efi/loader/entries/example-trial.conf", "local"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let stage = tempfile::tempdir().unwrap();
            let (old, new) = fixture(root.path(), stage.path());
            write(root.path(), name, content);
            assert!(Activation::stage(root.path(), stage.path(), &old, &new).is_err());
        }
    }

    #[tokio::test]
    async fn firmware_renames_before_registry_commit_can_be_undone() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        for suffix in ["+3", "+2-1", "+1-2", "+0-3", ""] {
            let root = tempfile::tempdir().unwrap();
            let stage = tempfile::tempdir().unwrap();
            let (old, new) = fixture(root.path(), stage.path());
            let boot = Activation::stage(root.path(), stage.path(), &old, &new).unwrap();
            assert_eq!(
                fs::read(stage.path().join("boot/efi/EFI/example/previous.efi")).unwrap(),
                b"known-good"
            );
            let mut tx =
                FsTransaction::begin(root.path(), "test", &[FsIntent::install("image", None)])
                    .unwrap();
            boot.activate(root.path(), stage.path(), &mut tx)
                .await
                .unwrap();
            std::mem::forget(tx);
            let counted = root.path().join(boot.counter("+3"));
            let renamed = root.path().join(boot.counter(suffix));
            fs::rename(counted, &renamed).unwrap();
            recover_transactions(root.path(), &db).await.unwrap();
            assert!(!renamed.exists());
            assert_eq!(
                fs::read(root.path().join(&IMAGE[1..])).unwrap(),
                b"known-good"
            );
        }
    }
}
