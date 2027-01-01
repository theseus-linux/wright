use tracing::info;

use crate::config::GlobalConfig;
use crate::error::{Result, WrightError};
use wright_model::isolation::IsolationLevel;
use wright_package::archive;
use wright_package::fhs;
use wright_plan::manifest::{OutputConfig, PlanManifest};

/// Compatibility packaging entry point that derives isolation from explicit
/// stage declarations. Runtime engine paths should pass their resolved policy
/// to [`create_package_with_isolation`].
pub fn create_package(
    part_dir: &std::path::Path,
    manifest: &PlanManifest,
    output_path: &std::path::Path,
    source_plan: Option<&PlanManifest>,
) -> Result<std::path::PathBuf> {
    let plan = source_plan.unwrap_or(manifest);
    create_package_with_isolation(
        part_dir,
        manifest,
        output_path,
        source_plan,
        weakest_declared_isolation(plan),
    )
}

/// Project plan metadata into the archive format and write one part.
pub fn create_package_with_isolation(
    part_dir: &std::path::Path,
    manifest: &PlanManifest,
    output_path: &std::path::Path,
    source_plan: Option<&PlanManifest>,
    isolation: IsolationLevel,
) -> Result<std::path::PathBuf> {
    package_part(
        part_dir,
        manifest,
        output_path,
        source_plan,
        isolation,
        None,
        None,
    )
}

fn package_part(
    part_dir: &std::path::Path,
    manifest: &PlanManifest,
    output_path: &std::path::Path,
    source_plan: Option<&PlanManifest>,
    isolation: IsolationLevel,
    epoch: Option<u32>,
    config: Option<&GlobalConfig>,
) -> Result<std::path::PathBuf> {
    let plan = source_plan.unwrap_or(manifest);
    let hooks = manifest
        .deploy_scripts
        .as_ref()
        .map(|hooks| archive::PackageHooks {
            pre_install: hooks.pre_install.clone(),
            post_install: hooks.post_install.clone(),
            post_upgrade: hooks.post_upgrade.clone(),
            pre_remove: hooks.pre_remove.clone(),
            post_remove: hooks.post_remove.clone(),
        })
        .unwrap_or_default();
    let (recipe_repo, recipe_path) =
        crate::operations::provenance::recipe_location(config, plan.plan_dir.as_deref())?.unzip();
    let spec = archive::PackageSpec {
        archive_name: manifest.package_filename(),
        name: manifest.metadata.name.clone(),
        // Expand `${VERSION}` etc. against the source plan so split outputs
        // can pin siblings (e.g. `optics:flux = ${VERSION}`) without
        // hardcoding a version that goes stale on the next bump.
        runtime_deps: manifest
            .runtime_deps
            .iter()
            .map(|dep| wright_plan::variables::expand_metadata(dep, plan))
            .collect(),
        replaces: manifest.relations.replaces.clone(),
        conflicts: manifest.relations.conflicts.clone(),
        backup_files: manifest
            .backup
            .as_ref()
            .map(|backup| backup.files.clone())
            .unwrap_or_default(),
        plan: archive::PlanMetadata {
            name: plan.metadata.name.clone(),
            version: plan.metadata.version.clone().unwrap_or_default(),
            release: plan.metadata.release,
            epoch: plan.metadata.epoch,
            arch: plan.metadata.arch.clone(),
        },
        provenance: archive::Provenance {
            recipe_repo,
            recipe_path,
            plan_checksum: plan.plan_checksum.clone(),
            // Content-addressed per-source audit lines (ADR-0055): what was
            // actually built, not merely what the plan declared.
            source_checksums: crate::builder::fetch::source_provenance_lines(plan)?,
            wright_version: env!("CARGO_PKG_VERSION").to_string(),
            isolation: isolation.to_string(),
        },
        plan_source: plan.plan_source.clone(),
        // Probe the sealing host so the archive carries the platform facts
        // needed to diagnose "installed but doesn't run" reports (CPU
        // microarchitecture mismatch, kernel too old, wrong machine).
        build_info: epoch.is_none().then(|| archive::BuildInfo {
            wright_version: env!("CARGO_PKG_VERSION").to_string(),
            host: wright_package::platform::HostInfo::probe(true),
        }),
        hooks,
    };
    // Package into the per-plan subdirectory of packages_dir (Debian pool style):
    // several plans may ship same-named outputs, and the plan-qualified
    // layout keeps their archives from overwriting each other. The store
    // scans recursively, so identity still comes from .PKGINFO alone.
    let output_dir = output_path.join(manifest.plan_name());
    std::fs::create_dir_all(&output_dir).map_err(WrightError::IoError)?;
    Ok(archive::write_package_at(
        part_dir,
        &spec,
        &output_dir,
        epoch,
    )?)
}

fn weakest_declared_isolation(plan: &PlanManifest) -> IsolationLevel {
    plan.pipeline
        .values()
        .filter_map(|stage| stage.isolation.as_deref()?.parse::<IsolationLevel>().ok())
        .min()
        .unwrap_or(IsolationLevel::Strict)
}

/// Exact result for one named output. Consumers never select a replacement
/// by searching the inventory for its name or version.
#[derive(Debug, Clone)]
pub struct PackageArchive {
    pub output: String,
    pub path: std::path::PathBuf,
}

/// Package the sliced output directories for a plan into `.wright.tar.zst` archives.
pub async fn package_outputs(
    manifest: &PlanManifest,
    config: &GlobalConfig,
    staging_dir: &std::path::Path,
    mold_result: &super::mold::MoldResult,
    isolation: IsolationLevel,
) -> Result<Vec<PackageArchive>> {
    tokio::fs::create_dir_all(&config.general.packages_dir)
        .await
        .map_err(WrightError::IoError)?;
    let output_dir = config.general.packages_dir.clone();
    let epoch = config.build.source_date_epoch()?;
    let mut packages = Vec::new();

    match manifest.outputs {
        Some(OutputConfig::Multi(ref parts)) => {
            for (sub_name, sub_part) in parts {
                let part_dir = if sub_part.include.is_none() {
                    &mold_result.default_dir
                } else {
                    mold_result.split_dirs.get(sub_name).ok_or_else(|| {
                        WrightError::BuildError(format!("missing output dir for '{}'", sub_name))
                    })?
                };
                if !manifest.options.skip_fhs_check {
                    fhs::validate(part_dir, sub_name)?;
                }
                let sub_manifest = sub_part.to_manifest(sub_name, manifest);
                let sub_part_path = package_part(
                    part_dir,
                    &sub_manifest,
                    &output_dir,
                    Some(manifest),
                    isolation,
                    epoch,
                    Some(config),
                )?;
                let file_name = sub_part_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                // Rule B: no completion line for the package step; the next
                // package's "Building …" announces implicit success.
                info!(
                    event = "package.packed",
                    plan_name = %sub_name,
                    part_path = %sub_part_path.display(),
                    file_name = %file_name,
                    "packed"
                );
                packages.push(PackageArchive {
                    output: sub_name.clone(),
                    path: sub_part_path,
                });
            }
        }
        _ => {
            if !manifest.options.skip_fhs_check {
                fhs::validate(staging_dir, &manifest.metadata.name)?;
            }
            let part_path = package_part(
                staging_dir,
                manifest,
                &output_dir,
                None,
                isolation,
                epoch,
                Some(config),
            )?;
            let file_name = part_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            info!(
                event = "package.packed",
                plan_name = %manifest.metadata.name,
                part_path = %part_path.display(),
                file_name = %file_name,
                "packed"
            );
            packages.push(PackageArchive {
                output: manifest.metadata.name.clone(),
                path: part_path,
            });
        }
    }

    Ok(packages)
}

/// Slice a plan's `staging/` directory via [`super::mold::Mold`] and package the
/// resulting outputs into `.wright.tar.zst` archives (ADR-0072).
///
/// Slicing always runs freshly from `staging/` using hard links so `outputs/`
/// can never drift from `staging/` or from edited `[[output]]` rules.
pub async fn package_manifest(
    manifest: &PlanManifest,
    config: &GlobalConfig,
) -> Result<Vec<PackageArchive>> {
    let foundry = crate::builder::Builder::new(config.clone());
    let build_root = foundry.build_root(manifest)?;
    let isolation = foundry.effective_isolation(manifest, None)?;
    let staging_dir = build_root.join("staging");
    let mold_result = super::mold::Mold::slice(manifest, &build_root).await?;

    package_outputs(manifest, config, &staging_dir, &mold_result, isolation).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealing_projects_plan_metadata_at_the_engine_boundary() {
        let mut manifest = PlanManifest::parse(
            r#"
name = "demo"
version = "1.2.3"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "http"
url = "https://example.org/demo-${VERSION}.tar.gz"
sha256 = "abc123"

[pipeline.compile]
executor = "shell"
isolation = "none"
script = "true"
"#,
        )
        .unwrap();
        manifest.plan_checksum = Some("deadbeef".to_string());

        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(staging.path().join("usr/bin")).unwrap();
        std::fs::write(staging.path().join("usr/bin/demo"), "payload").unwrap();
        let output = tempfile::tempdir().unwrap();

        let path = create_package(staging.path(), &manifest, output.path(), None).unwrap();
        let info = archive::read_pkginfo(&path).unwrap();
        let provenance = info.provenance.unwrap();

        assert_eq!(info.plan.name, "demo");
        assert_eq!(info.plan.version, "1.2.3");
        assert_eq!(provenance.plan_checksum.as_deref(), Some("deadbeef"));
        assert_eq!(
            provenance.source_checksums,
            vec!["http https://example.org/demo-1.2.3.tar.gz sha256=abc123"]
        );
        assert_eq!(provenance.isolation, "none");
        assert!(!staging.path().join(".PKGINFO").exists());
        assert!(!staging.path().join(".FILELIST").exists());
    }

    /// ADR-0055: a `local` source is recorded by content address, so the ledger
    /// can answer "did a file bundled with the plan change?" — a question
    /// `plan_checksum` cannot answer, because it covers `plan.toml` alone.
    #[test]
    fn sealing_records_local_sources_by_content_address() {
        let plan_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            plan_dir.path().join("demo.service"),
            "ExecStart=/bin/true\n",
        )
        .unwrap();
        let plan_path = plan_dir.path().join("plan.toml");
        std::fs::write(
            &plan_path,
            r#"
name = "demo"
version = "1.2.3"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "local"
path = "demo.service"

[pipeline.compile]
executor = "shell"
isolation = "none"
script = "true"
"#,
        )
        .unwrap();
        let manifest = PlanManifest::from_file(&plan_path).unwrap();

        let staging = tempfile::tempdir().unwrap();
        std::fs::write(staging.path().join("payload"), "x").unwrap();
        let output = tempfile::tempdir().unwrap();

        let path = create_package(staging.path(), &manifest, output.path(), None).unwrap();
        let provenance = archive::read_pkginfo(&path).unwrap().provenance.unwrap();

        let expected_hash = crate::util::checksum::sha256_bytes("ExecStart=/bin/true\n".as_bytes());
        assert_eq!(
            provenance.source_checksums,
            vec![format!("local demo.service sha256={expected_hash}")],
            "a local source must be recorded by the hash of its bytes"
        );
    }

    #[test]
    fn sealing_embeds_plan_source_snapshot() {
        let mut manifest = PlanManifest::parse(
            r#"
name = "demo"
version = "1.2.3"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[pipeline.compile]
executor = "shell"
isolation = "none"
script = "true"
"#,
        )
        .unwrap();
        // Production manifests get both from PlanManifest::from_file; a
        // string-parsed manifest simulates that here.
        manifest.plan_checksum = Some("deadbeef".to_string());
        manifest.plan_source = Some("name = \"demo\"\nrelease = 1\n".to_string());

        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(staging.path().join("usr/bin")).unwrap();
        std::fs::write(staging.path().join("usr/bin/demo"), "payload").unwrap();
        let output = tempfile::tempdir().unwrap();

        let path = create_package(staging.path(), &manifest, output.path(), None).unwrap();
        let extract = tempfile::tempdir().unwrap();
        let _ = archive::extract_package(&path, extract.path()).unwrap();
        assert_eq!(
            archive::read_plan_source(extract.path()).as_deref(),
            Some("name = \"demo\"\nrelease = 1\n")
        );
        assert!(!staging.path().join(".PLANSRC").exists());
    }

    #[test]
    fn sealing_embeds_build_host_audit() {
        let manifest = PlanManifest::parse(
            r#"
name = "demo"
version = "1.2.3"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[pipeline.compile]
executor = "shell"
isolation = "none"
script = "true"
"#,
        )
        .unwrap();

        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(staging.path().join("usr/bin")).unwrap();
        std::fs::write(staging.path().join("usr/bin/demo"), "payload").unwrap();
        let output = tempfile::tempdir().unwrap();

        let path = create_package(staging.path(), &manifest, output.path(), None).unwrap();
        let extract = tempfile::tempdir().unwrap();
        let _ = archive::extract_package(&path, extract.path()).unwrap();
        let info = archive::read_build_info(extract.path()).expect("sealed .BUILDINFO");
        assert_eq!(info.host.os, "Linux");
        assert!(!info.host.cpu_model.is_empty());
        assert!(info.host.cpu_cores >= 1);
        assert!(info.host.memory_bytes > 0);
        assert!(!staging.path().join(".BUILDINFO").exists());
    }

    #[test]
    fn sealing_writes_archive_into_plan_subdirectory() {
        // Single-output manifest: the archive lands in `<parts>/<plan>/`.
        let manifest = PlanManifest::parse(
            r#"
name = "demo"
version = "1.2.3"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[pipeline.compile]
executor = "shell"
isolation = "none"
script = "true"
"#,
        )
        .unwrap();

        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(staging.path().join("usr/bin")).unwrap();
        std::fs::write(staging.path().join("usr/bin/demo"), "payload").unwrap();
        let output = tempfile::tempdir().unwrap();

        let path = create_package(staging.path(), &manifest, output.path(), None).unwrap();
        assert_eq!(path, output.path().join(manifest.package_rel_path()));
        assert_eq!(
            path,
            output
                .path()
                .join("demo/demo-1.2.3-1-x86_64.wright.tar.zst")
        );

        // Sub-output manifest: the subdirectory is the originating plan,
        // not the output name, so two plans may ship same-named outputs.
        let parent = PlanManifest::parse(
            r#"
name = "optics"
version = "0.0.11"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "true"

[[output]]
name = "flux"
"#,
        )
        .unwrap();
        let Some(OutputConfig::Multi(ref parts)) = parent.outputs else {
            panic!("expected multi-output manifest");
        };
        let (sub_name, sub_part) = parts.iter().find(|(n, _)| n == "flux").unwrap();
        let sub_manifest = sub_part.to_manifest(sub_name, &parent);

        let sub_path = create_package_with_isolation(
            staging.path(),
            &sub_manifest,
            output.path(),
            Some(&parent),
            IsolationLevel::None,
        )
        .unwrap();
        assert_eq!(
            sub_path,
            output.path().join(sub_manifest.package_rel_path())
        );
        assert_eq!(sub_path.parent().unwrap().file_name().unwrap(), "optics");
    }

    #[test]
    fn sealing_expands_metadata_variables_in_output_runtime_deps() {
        // Regression: a split output pinning a sibling with
        // `optics:flux = ${VERSION}` must seal with the plan's current
        // version, not the literal `${VERSION}` string (which never
        // satisfies a constraint check at deploy time).
        let manifest = PlanManifest::parse(
            r#"
name = "optics"
version = "0.0.11"
release = 1
description = "demo"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "true"

[[output]]
name = "flux"

[[output]]
name = "flux-text"
description = "text shaping sibling"
include = ["/usr/lib/libflux_text.so"]
runtime_deps = ['optics:flux = ${VERSION}', 'glibc']
"#,
        )
        .unwrap();

        let Some(OutputConfig::Multi(ref parts)) = manifest.outputs else {
            panic!("expected multi-output manifest");
        };
        let (sub_name, sub_part) = parts.iter().find(|(n, _)| n == "flux-text").unwrap();
        let sub_manifest = sub_part.to_manifest(sub_name, &manifest);

        let staging = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(staging.path().join("usr/lib")).unwrap();
        std::fs::write(staging.path().join("usr/lib/libflux_text.so"), "payload").unwrap();
        let output = tempfile::tempdir().unwrap();

        let path = create_package_with_isolation(
            staging.path(),
            &sub_manifest,
            output.path(),
            Some(&manifest),
            IsolationLevel::None,
        )
        .unwrap();
        let info = archive::read_pkginfo(&path).unwrap();

        assert_eq!(info.runtime_deps, vec!["optics:flux = 0.0.11", "glibc"]);
    }

    /// ADR-0072: In a multi-output plan with a catch-all output (`include = None`),
    /// `package_manifest` must pack the catch-all output from `MoldResult::default_dir`
    /// (unclaimed files only), never from `staging_dir` (which still contains files
    /// claimed by split outputs).
    #[tokio::test]
    async fn package_manifest_slices_catchall_from_default_dir_not_staging() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.build.work_dir = root.path().join("forge");
        config.general.packages_dir = root.path().join("parts");

        let manifest = PlanManifest::parse(
            r#"
name = "split-demo"
version = "1.0.0"
release = 1
description = "multi-output catchall test"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "true"

[[output]]
name = "split-demo"

[[output]]
name = "split-demo-doc"
description = "documentation"
include = ["/usr/share/doc/**"]
"#,
        )
        .unwrap();

        let foundry = crate::builder::Builder::new(config.clone());
        let staging_dir = foundry.build_root(&manifest).unwrap().join("staging");
        std::fs::create_dir_all(staging_dir.join("usr/bin")).unwrap();
        std::fs::create_dir_all(staging_dir.join("usr/share/doc/split-demo")).unwrap();
        std::fs::write(staging_dir.join("usr/bin/demo"), "bin").unwrap();
        std::fs::write(staging_dir.join("usr/share/doc/split-demo/README"), "doc").unwrap();

        package_manifest(&manifest, &config).await.unwrap();

        let main_archive = config
            .general
            .packages_dir
            .join("split-demo/split-demo-1.0.0-1-x86_64.wright.tar.zst");
        let doc_archive = config
            .general
            .packages_dir
            .join("split-demo/split-demo-doc-1.0.0-1-x86_64.wright.tar.zst");
        assert!(main_archive.exists());
        assert!(doc_archive.exists());

        let main_extract = root.path().join("extract-main");
        std::fs::create_dir_all(&main_extract).unwrap();
        archive::extract_package(&main_archive, &main_extract).unwrap();
        assert!(main_extract.join("usr/bin/demo").exists());
        assert!(
            !main_extract
                .join("usr/share/doc/split-demo/README")
                .exists(),
            "catch-all archive must not include files claimed by split outputs"
        );

        let doc_extract = root.path().join("extract-doc");
        std::fs::create_dir_all(&doc_extract).unwrap();
        archive::extract_package(&doc_archive, &doc_extract).unwrap();
        assert!(doc_extract.join("usr/share/doc/split-demo/README").exists());
        assert!(!doc_extract.join("usr/bin/demo").exists());
    }

    /// ADR-0072: `package_manifest` always slices freshly from `staging/`, so
    /// editing `[[output]]` rules and re-sealing immediately reflects the new
    /// split without stale `outputs/` or a `force` flag.
    #[tokio::test]
    async fn package_manifest_always_reslices_when_output_rules_change() {
        let root = tempfile::tempdir().unwrap();
        let mut config = GlobalConfig::default().rooted_for_target(root.path());
        config.build.work_dir = root.path().join("forge");
        config.general.packages_dir = root.path().join("parts");

        let manifest_v1 = PlanManifest::parse(
            r#"
name = "reslice-demo"
version = "1.0.0"
release = 1
description = "reslice test"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "true"
"#,
        )
        .unwrap();

        let foundry = crate::builder::Builder::new(config.clone());
        let staging_dir = foundry.build_root(&manifest_v1).unwrap().join("staging");
        std::fs::create_dir_all(staging_dir.join("usr/bin")).unwrap();
        std::fs::create_dir_all(staging_dir.join("usr/share/doc/reslice-demo")).unwrap();
        std::fs::write(staging_dir.join("usr/bin/tool"), "bin").unwrap();
        std::fs::write(staging_dir.join("usr/share/doc/reslice-demo/README"), "doc").unwrap();

        package_manifest(&manifest_v1, &config).await.unwrap();

        // Now add a split doc output without touching staging/.
        let manifest_v2 = PlanManifest::parse(
            r#"
name = "reslice-demo"
version = "1.0.0"
release = 1
description = "reslice test"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "true"

[[output]]
name = "reslice-demo"

[[output]]
name = "reslice-demo-doc"
description = "documentation"
include = ["/usr/share/doc/**"]
"#,
        )
        .unwrap();

        package_manifest(&manifest_v2, &config).await.unwrap();

        let doc_archive = config
            .general
            .packages_dir
            .join("reslice-demo/reslice-demo-doc-1.0.0-1-x86_64.wright.tar.zst");
        assert!(
            doc_archive.exists(),
            "re-sealing with updated [[output]] rules must produce the new split archive"
        );
    }
}
