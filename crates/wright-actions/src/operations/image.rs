//! `wright image` — export a provisioned root into a read-only rootfs image.
//!
//! This operation is deliberately downstream of `wright provision`. Provisioning owns
//! the root filesystem and the boot contract; `wright image` owns the rootfs
//! artifact format, build-state exclusions, and output manifest. Bootable
//! media assembly (ISO9660, GRUB/UEFI layout, live boot menus) belongs to
//! downstream distribution tooling such as `theseus-live` (ADR-0071).

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{Result, WrightError};
use wright_package::system::SystemManifest;

/// RootFS output format requested by the operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// A squashfs image of the root filesystem.
    Squashfs,
}

impl ImageFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Squashfs => "squashfs",
        }
    }
}

/// Host tools used for rootfs image export. Paths are explicit so tests and
/// non-standard hosts can override them without mutating process-global state.
#[derive(Debug, Clone)]
pub struct ImageTools {
    pub mksquashfs: PathBuf,
}

impl Default for ImageTools {
    fn default() -> Self {
        Self {
            mksquashfs: PathBuf::from("mksquashfs"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageRequest {
    pub root: PathBuf,
    pub source_date_epoch: Option<u32>,
    pub output: PathBuf,
    pub format: ImageFormat,
    /// Keep parts/store/source/ledger/workshop directories in the image.
    pub keep_build_state: bool,
    /// Where to write the image manifest. Defaults to `<output>.wright-image.toml`.
    pub manifest: Option<PathBuf>,
    pub dry_run: bool,
    /// Replace an existing output file.
    pub force: bool,
    pub tools: ImageTools,
}

#[derive(Debug)]
pub struct ImageOutcome {
    pub output: PathBuf,
    pub manifest: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

const IMAGE_MANIFEST_FORMAT: u32 = 1;
const IMAGE_REGISTRY: &str = "var/lib/wright/wright.db";

#[derive(Debug, Serialize)]
struct ImageManifest {
    format: u32,
    image_format: String,
    built_at: String,
    output: String,
    output_sha256: String,
    output_size: u64,
    system: SystemManifest,
}

const BUILD_STATE_DIRS: &[&str] = &[
    "var/lib/wright/packages",
    "var/lib/wright/store",
    "var/lib/wright/sources",
    "var/lib/wright/ledger",
    "var/lib/wright/hooks",
    "var/lib/wright/staging",
    "var/lib/wright/locks",
    "var/log/wright",
    "var/tmp/wright/work",
];

pub async fn execute_image(request: ImageRequest) -> Result<ImageOutcome> {
    if request.root == Path::new("/") {
        return Err(WrightError::ValidationError(
            "wright image refuses to read `/`; point --root at a provisioned staging root".into(),
        ));
    }
    let root = absolute(&request.root);
    if root == Path::new("/") {
        return Err(WrightError::ValidationError(
            "wright image refuses to read `/`; point --root at a provisioned staging root".into(),
        ));
    }
    if !root.is_dir() {
        return Err(WrightError::ValidationError(format!(
            "image root {} is not a directory",
            root.display()
        )));
    }
    let root = root
        .canonicalize()
        .map_err(|e| WrightError::context(format!("resolve image root {}", root.display()), e))?;
    if root == Path::new("/") {
        return Err(WrightError::ValidationError(
            "image root resolves to `/`; refusing to read the live system".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let target = fs::metadata(&root)
            .map_err(|e| WrightError::context(format!("stat image root {}", root.display()), e))?;
        let live = fs::metadata("/").map_err(|e| WrightError::context("stat live root", e))?;
        if target.dev() == live.dev() && target.ino() == live.ino() {
            return Err(WrightError::ValidationError(
                "image root is a bind mount of `/`; refusing to read the live system".into(),
            ));
        }
    }

    let mut system = SystemManifest::load(&root)?.ok_or_else(|| {
        WrightError::ValidationError(format!(
            "{} has no {} — run `wright provision` first",
            root.display(),
            wright_package::system::SYSTEM_MANIFEST_PATH
        ))
    })?;
    let boot = SystemManifest::boot_contract(&root)?;
    system.boot = boot.clone();

    if let Some(boot) = &boot {
        let issues = boot.verify(&root);
        if !issues.is_empty() {
            return Err(WrightError::ValidationError(format!(
                "boot contract is not satisfied:\n  {}",
                issues.join("\n  ")
            )));
        }
    }

    let output = absolute(&request.output);
    if output == Path::new("/") || output == root {
        return Err(WrightError::ValidationError(
            "image output must be a file outside the source root".into(),
        ));
    }
    if output.starts_with(&root) {
        return Err(WrightError::ValidationError(format!(
            "image output {} must be outside the source root {}",
            output.display(),
            root.display()
        )));
    }
    if output.is_dir() {
        return Err(WrightError::ValidationError(format!(
            "image output {} is a directory",
            output.display()
        )));
    }
    if !request.dry_run && output.exists() && !request.force {
        return Err(WrightError::ValidationError(format!(
            "image output {} already exists; pass --force to replace it",
            output.display()
        )));
    }
    let manifest = manifest_path(&request, &output);
    if manifest == output || manifest.is_dir() {
        return Err(WrightError::ValidationError(format!(
            "image manifest {} must be a separate file from the output",
            manifest.display()
        )));
    }
    if manifest.starts_with(&root) {
        return Err(WrightError::ValidationError(format!(
            "image manifest {} must be outside the source root {}",
            manifest.display(),
            root.display()
        )));
    }
    if !request.dry_run && manifest.exists() && !request.force {
        return Err(WrightError::ValidationError(format!(
            "image manifest {} already exists; pass --force to replace it",
            manifest.display()
        )));
    }

    let epoch = request.source_date_epoch;
    let registry = root.join(IMAGE_REGISTRY);
    let include_registry = epoch.is_some() && registry.try_exists()?;
    if include_registry && (registry.canonicalize()? != registry || !registry.is_file()) {
        return Err(WrightError::ValidationError(
            "image registry must be a regular file under the launched root".into(),
        ));
    }
    if request.dry_run {
        let work =
            tempfile::tempdir().map_err(|e| WrightError::context("create preview workspace", e))?;
        let rootfs = work.path().join("rootfs.squashfs");
        let squash_args = squashfs_args(
            &root,
            &rootfs,
            request.keep_build_state,
            epoch,
            include_registry,
        )?;
        print_command(&request.tools.mksquashfs, &squash_args);
        crate::cli_action!(
            "dry-run",
            "move {} -> {}",
            rootfs.display(),
            output.display()
        );
        crate::cli_action!("dry-run", "write image manifest {}", manifest.display());
        return Ok(ImageOutcome {
            output,
            manifest,
            sha256: String::new(),
            bytes: 0,
        });
    }

    if let Some(parent) = output.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            WrightError::context(
                format!("failed to create output directory {}", parent.display()),
                e,
            )
        })?;
    }

    let work = tempfile::Builder::new()
        .prefix("wright-image-")
        .tempdir_in(output.parent().unwrap_or_else(|| Path::new(".")))
        .map_err(|e| WrightError::context("create image workspace", e))?;

    let rootfs = work.path().join("rootfs.squashfs");

    match request.format {
        ImageFormat::Squashfs => {
            let squash_args = squashfs_args(
                &root,
                &rootfs,
                request.keep_build_state,
                epoch,
                include_registry,
            )?;
            let snapshot = work.path().join("wright.db");
            if let Some(epoch) = epoch.filter(|_| include_registry) {
                wright_registry::database::export_image_registry(&registry, &snapshot, epoch)
                    .map_err(|e| WrightError::context("export image registry", e))?;
            }
            if let Err(error) = run_tool(
                &request.tools.mksquashfs,
                &squash_args,
                "mksquashfs",
                epoch,
                include_registry.then_some(snapshot.as_path()),
            )
            .await
            {
                let _ = fs::remove_file(&rootfs);
                return Err(error);
            }
            require_nonempty_file(&rootfs, "rootfs squashfs")?;
            fs::rename(&rootfs, &output).map_err(|e| {
                WrightError::context(
                    format!("move {} to {}", rootfs.display(), output.display()),
                    e,
                )
            })?;
        }
    }

    let bytes = fs::metadata(&output)
        .map_err(|e| WrightError::context(format!("stat {}", output.display()), e))?
        .len();
    let sha256 = crate::util::checksum::sha256_file(&output)?;
    let image_manifest = ImageManifest {
        format: IMAGE_MANIFEST_FORMAT,
        image_format: request.format.as_str().to_string(),
        built_at: wright_package::artifact_time(epoch).to_rfc3339(),
        output: match (epoch, output.file_name()) {
            (Some(_), Some(name)) => name.to_string_lossy().into_owned(),
            _ => output.display().to_string(),
        },
        output_sha256: sha256.clone(),
        output_size: bytes,
        system,
    };
    let manifest_body = toml::to_string_pretty(&image_manifest)
        .map_err(|e| WrightError::context("serialize image manifest", e))?;
    if let Some(parent) = manifest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| {
            WrightError::context(
                format!("failed to create manifest directory {}", parent.display()),
                e,
            )
        })?;
    }
    fs::write(&manifest, manifest_body).map_err(|e| {
        WrightError::context(
            format!("failed to write image manifest {}", manifest.display()),
            e,
        )
    })?;

    Ok(ImageOutcome {
        output,
        manifest,
        sha256,
        bytes,
    })
}

fn squashfs_args(
    root: &Path,
    dest: &Path,
    keep_build_state: bool,
    epoch: Option<u32>,
    include_registry: bool,
) -> Result<Vec<OsString>> {
    let mut args = vec![
        root.as_os_str().to_os_string(),
        dest.as_os_str().to_os_string(),
        OsString::from("-noappend"),
        OsString::from("-comp"),
        OsString::from("zstd"),
    ];
    if let Some(epoch) = epoch {
        args.extend([
            // A failed pseudo-file producer must never turn into a
            // successful export with an empty registry.
            "-exit-on-error".into(),
            "-mkfs-time".into(),
            epoch.to_string().into(),
            "-all-time".into(),
            epoch.to_string().into(),
        ]);
    }
    if include_registry {
        // Use mksquashfs's pseudo-file support to overlay the private
        // snapshot without editing or copying the entire launch root.
        // Never interpolate an operator-supplied path into shell syntax.
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.join(IMAGE_REGISTRY))?
            .permissions()
            .mode()
            & 0o777;
        args.push("-p".into());
        args.push(
            format!(r#"{IMAGE_REGISTRY} f {mode:04o} 0 0 cat "$WRIGHT_IMAGE_REGISTRY""#).into(),
        );
    }
    if !keep_build_state || include_registry {
        args.push("-e".into());
    }
    if !keep_build_state {
        args.extend(BUILD_STATE_DIRS.iter().map(OsString::from));
    }
    if include_registry {
        args.push(IMAGE_REGISTRY.into());
        let parent = Path::new(IMAGE_REGISTRY).parent().expect("registry parent");
        // The exported snapshot is self-contained. Existing SQLite
        // sidecars belong only to the launch registry.
        let mut sidecars: Vec<OsString> = ["-wal", "-shm", "-journal"]
            .into_iter()
            .map(|suffix| format!("{IMAGE_REGISTRY}{suffix}").into())
            .collect();
        for entry in fs::read_dir(root.join(parent))? {
            let name = entry?.file_name();
            let s = name.to_string_lossy();
            if s.starts_with("wright.db.pre-migrate-") && s.ends_with(".bak") {
                sidecars.push(parent.join(name).into_os_string());
            }
        }
        sidecars.sort();
        args.extend(sidecars);
    }
    Ok(args)
}

fn manifest_path(request: &ImageRequest, output: &Path) -> PathBuf {
    request
        .manifest
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{}.wright-image.toml", output.display())))
}

fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn print_command(tool: &Path, args: &[OsString]) {
    let rendered = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    crate::cli_action!("dry-run", "{} {}", tool.display(), rendered);
}

async fn run_tool(
    tool: &Path,
    args: &[OsString],
    label: &str,
    epoch: Option<u32>,
    registry: Option<&Path>,
) -> Result<()> {
    let mut command = tokio::process::Command::new(tool);
    if epoch.is_some() {
        // SquashFS rejects SOURCE_DATE_EPOCH combined with -all-time.
        command.env_remove("SOURCE_DATE_EPOCH");
    }
    if let Some(registry) = registry {
        command.env("WRIGHT_IMAGE_REGISTRY", registry);
    }
    let output = command
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| WrightError::context(format!("spawn {label} ({})", tool.display()), e))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(WrightError::BuildError(format!(
            "{label} failed (exit {}): {detail}",
            output.status.code().unwrap_or(-1)
        )));
    }
    Ok(())
}

fn require_nonempty_file(path: &Path, label: &str) -> Result<()> {
    let meta = fs::metadata(path)
        .map_err(|e| WrightError::context(format!("stat {label} {}", path.display()), e))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(WrightError::BuildError(format!(
            "{label} {} is missing or empty",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use wright_package::folio::BootManifest;
    use wright_package::system::{SYSTEM_MANIFEST_FORMAT, SystemManifest};

    fn fake_tool(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn staged_root(temp: &Path) -> PathBuf {
        let root = temp.join("root");
        std::fs::create_dir_all(root.join("boot")).unwrap();
        std::fs::create_dir_all(root.join("var/lib/wright/packages")).unwrap();
        std::fs::create_dir_all(root.join("var/tmp/wright/work")).unwrap();
        std::fs::write(root.join("boot/vmlinuz"), b"kernel").unwrap();
        std::fs::write(root.join("boot/initramfs.img"), b"initramfs").unwrap();
        std::fs::write(root.join("var/lib/wright/packages/part"), b"part").unwrap();
        SystemManifest {
            format: SYSTEM_MANIFEST_FORMAT,
            name: "rescue".into(),
            version: "1".into(),
            arch: "x86_64".into(),
            wright_version: "test".into(),
            built_at: "now".into(),
            plans: vec![],
            provides: vec![],
            boot: Some(BootManifest {
                kernel: Some("/boot/vmlinuz".into()),
                initramfs: vec!["/boot/initramfs.img".into()],
                ..Default::default()
            }),
        }
        .save(&root)
        .unwrap();
        root
    }

    #[test]
    fn release_epoch_exports_the_registry_snapshot_and_excludes_transient_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = staged_root(temp.path());
        let db = root.join(IMAGE_REGISTRY);
        fs::write(&db, b"registry").unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();
        let backup = "var/lib/wright/wright.db.pre-migrate-v0-to-v20.bak";
        fs::write(root.join(backup), b"backup").unwrap();
        let output = temp.path().join("image.squashfs");
        let args = squashfs_args(&root, &output, false, Some(0), true).unwrap();
        for arg in [
            "-exit-on-error",
            "-all-time",
            "-mkfs-time",
            "0",
            IMAGE_REGISTRY,
            backup,
            "var/lib/wright/wright.db-shm",
            "var/lib/wright/wright.db-wal",
            r#"var/lib/wright/wright.db f 0600 0 0 cat "$WRIGHT_IMAGE_REGISTRY""#,
        ] {
            assert!(args.contains(&OsString::from(arg)), "{arg}");
        }
        let ordinary = squashfs_args(&root, &output, false, None, false).unwrap();
        assert!(!ordinary.contains(&OsString::from("-all-time")));
        assert!(!ordinary.contains(&OsString::from(IMAGE_REGISTRY)));
    }

    #[tokio::test]
    async fn squashfs_excludes_build_state_and_writes_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let root = staged_root(temp.path());
        let output = temp.path().join("rootfs.squashfs");
        let tools = ImageTools {
            mksquashfs: fake_tool(
                temp.path(),
                "mksquashfs",
                r#"printf '%s\n' "$@" > "${0}.args"; printf squashfs > "$2""#,
            ),
        };
        let outcome = execute_image(ImageRequest {
            source_date_epoch: None,
            root: root.clone(),
            output: output.clone(),
            format: ImageFormat::Squashfs,
            keep_build_state: false,
            manifest: None,
            dry_run: false,
            force: false,
            tools: tools.clone(),
        })
        .await
        .unwrap();

        assert!(output.is_file());
        assert!(outcome.manifest.is_file());
        let args = std::fs::read_to_string(format!("{}.args", tools.mksquashfs.display())).unwrap();
        assert!(args.contains("-e"));
        assert!(args.contains("var/lib/wright/packages"));
        assert!(args.contains("var/tmp/wright/work"));
        let manifest = std::fs::read_to_string(outcome.manifest).unwrap();
        assert!(manifest.contains("output_sha256"));
        assert!(manifest.contains("rescue"));
    }

    #[tokio::test]
    async fn output_must_be_outside_the_source_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = staged_root(temp.path());
        let error = execute_image(ImageRequest {
            source_date_epoch: None,
            root: root.clone(),
            output: root.join("rootfs.squashfs"),
            format: ImageFormat::Squashfs,
            keep_build_state: false,
            manifest: None,
            dry_run: false,
            force: false,
            tools: ImageTools::default(),
        })
        .await
        .unwrap_err();
        assert!(
            format!("{error}").contains("outside the source root"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn dry_run_does_not_create_output_or_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let root = staged_root(temp.path());
        let output = temp.path().join("rootfs.squashfs");
        let mksquashfs = fake_tool(temp.path(), "mksquashfs", r#"echo tool > "$0.ran""#);
        execute_image(ImageRequest {
            source_date_epoch: None,
            root,
            output: output.clone(),
            format: ImageFormat::Squashfs,
            keep_build_state: false,
            manifest: None,
            dry_run: true,
            force: false,
            tools: ImageTools {
                mksquashfs: mksquashfs.clone(),
            },
        })
        .await
        .unwrap();
        assert!(!output.exists());
        assert!(!PathBuf::from(format!("{}.wright-image.toml", output.display())).exists());
        assert!(!PathBuf::from(format!("{}.ran", mksquashfs.display())).exists());
    }

    #[tokio::test]
    async fn existing_output_requires_force() {
        let temp = tempfile::tempdir().unwrap();
        let root = staged_root(temp.path());
        let output = temp.path().join("rescue.squashfs");
        std::fs::write(&output, b"old").unwrap();
        let request = ImageRequest {
            source_date_epoch: None,
            root: root.clone(),
            output: output.clone(),
            format: ImageFormat::Squashfs,
            keep_build_state: false,
            manifest: None,
            dry_run: false,
            force: false,
            tools: ImageTools {
                mksquashfs: fake_tool(temp.path(), "mksquashfs", r#"printf squashfs > "$2""#),
            },
        };
        let error = execute_image(request.clone()).await.unwrap_err();
        assert!(format!("{error}").contains("--force"), "{error}");
        assert_eq!(std::fs::read(&output).unwrap(), b"old");

        let mut forced = request;
        forced.force = true;
        execute_image(forced).await.unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"squashfs");
    }

    #[tokio::test]
    async fn declared_boot_contract_artifacts_are_verified() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("var/lib/wright")).unwrap();
        SystemManifest {
            format: SYSTEM_MANIFEST_FORMAT,
            name: "broken-boot".into(),
            version: "1".into(),
            arch: "x86_64".into(),
            wright_version: "test".into(),
            built_at: "now".into(),
            plans: vec![],
            provides: vec![],
            boot: Some(BootManifest {
                kernel: Some("/boot/missing-vmlinuz".into()),
                initramfs: vec![],
                ..Default::default()
            }),
        }
        .save(&root)
        .unwrap();

        let error = execute_image(ImageRequest {
            source_date_epoch: None,
            root,
            output: temp.path().join("rootfs.squashfs"),
            format: ImageFormat::Squashfs,
            keep_build_state: false,
            manifest: None,
            dry_run: false,
            force: false,
            tools: ImageTools::default(),
        })
        .await
        .unwrap_err();
        assert!(format!("{error}").contains("boot contract"), "{error}");
    }
}
