//! A pinned local mirror exercises the native CLI without any network or builder.
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};
use wright::database::{Origin, ReadOnlyDb};
use wright::part::archive::{PartHooks, PartSpec, PlanMetadata, Provenance, write_part_at};
use wright::util::checksum::{sha256_bytes, sha256_file};

use super::support::TestRoot;

struct Mirror {
    test: TestRoot,
    config: String,
}

impl Mirror {
    fn new() -> Self {
        let test = TestRoot::new();
        let config = fs::read_to_string(&test.config).unwrap();
        Self { test, config }
    }

    fn package(&self, name: &str, release: u32, deps: &[&str], payload: &str) -> Value {
        self.package_in("usr/share", name, release, deps, payload)
    }

    fn package_in(
        &self,
        dir: &str,
        name: &str,
        release: u32,
        deps: &[&str],
        payload: &str,
    ) -> Value {
        let stage = tempfile::tempdir().unwrap();
        fs::create_dir_all(stage.path().join(dir)).unwrap();
        fs::write(stage.path().join(dir).join(name), payload).unwrap();
        let source = format!(
            r#"name = "{name}"
version = "1.0"
release = {release}
arch = "x86_64"
license = "MIT"
description = "Binary repository fixture"
[[output]]
name = "{name}"
runtime_deps = {deps:?}
[pipeline.staging]
script = "exit 1"
"#
        );
        let checksum = sha256_bytes(source.as_bytes());
        let part = PartSpec {
            archive_name: format!("{name}-1.0-{release}-x86_64.wright.tar.zst"),
            name: name.into(),
            runtime_deps: deps.iter().map(|s| s.to_string()).collect(),
            replaces: vec![],
            conflicts: vec![],
            backup_files: vec![],
            plan: PlanMetadata {
                name: name.into(),
                version: "1.0".into(),
                release,
                epoch: 0,
                arch: "x86_64".into(),
            },
            provenance: Provenance {
                plan_checksum: Some(checksum.clone()),
                source_checksums: vec![],
                wright_version: env!("CARGO_PKG_VERSION").into(),
                isolation: "strict".into(),
            },
            plan_source: Some(source),
            build_info: None,
            hooks: PartHooks::default(),
        };
        let base = self.test.dir.path();
        let file = write_part_at(stage.path(), &part, base, Some(946684800)).unwrap();
        let digest = sha256_file(&file).unwrap();
        let size = file.metadata().unwrap().len();
        fs::rename(file, base.join(&digest)).unwrap();
        json!({"name": name, "version": "1.0", "release": release, "epoch": 0,
               "sha256": digest, "size": size, "plan_checksum": checksum,
               "runtime_deps": deps, "link_deps": []})
    }

    fn publish(&self, packages: &[Value]) -> PathBuf {
        let index = serde_json::to_vec(&json!({
            "format": 1, "repo": "theseus-core", "arch": "x86_64", "packages": packages
        }))
        .unwrap();
        let sums = format!("{}  binary-index.json\n", sha256_bytes(&index));
        let release = sha256_bytes(sums.as_bytes());
        let base = self.test.dir.path().join("webroot");
        let dir = base.join("releases").join(&release);
        fs::create_dir_all(dir.join("parts")).unwrap();
        fs::write(dir.join("SHA256SUMS"), sums).unwrap();
        fs::write(dir.join("binary-index.json"), index).unwrap();
        for package in packages {
            let hash = package["sha256"].as_str().unwrap();
            fs::copy(
                self.test.dir.path().join(hash),
                dir.join(format!("parts/{hash}.wright.tar.zst")),
            )
            .unwrap();
        }
        fs::write(
            &self.test.config,
            format!(
                "{}\n[binary]\nrepo = \"theseus-core\"\nbase = {:?}\nrelease = \"{release}\"\n",
                self.config, base,
            ),
        )
        .unwrap();
        dir
    }

    fn run(&self, command: &str, name: &str, flag: &str, success: bool) {
        let args = [
            "--root",
            self.test.root.to_str().unwrap(),
            command,
            "--binary",
            name,
            flag,
        ];
        if success {
            self.test.run_ok(&args);
        } else {
            let output = self.test.run(&args);
            assert!(!output.status.success(), "unexpected success: {args:?}");
        }
    }

    async fn check(&self, name: &str, origin: Origin, payload: &str) {
        let path = self.test.root.join("var/lib/wright/wright.db");
        let db = ReadOnlyDb::open_read_only(&path).await.unwrap();
        assert_eq!(db.get_part(name).await.unwrap().unwrap().origin, origin);
        assert_eq!(
            fs::read_to_string(self.test.root.join("usr/share").join(name)).unwrap(),
            payload
        );
    }
}

#[tokio::test]
async fn binary_closure_preserves_origins_through_upgrades() {
    let repo = Mirror::new();
    let dep = repo.package("libdemo", 1, &[], "lib1");
    let app = repo.package("demo", 1, &["libdemo"], "app1");
    repo.publish(&[app, dep.clone()]);
    repo.run("install", "demo", "--dry-run", true);
    assert!(repo.test.root.read_dir().unwrap().next().is_none());
    assert!(!repo.test.db_path.exists());
    repo.run("install", "demo", "-y", true);
    repo.check("libdemo", Origin::Dependency, "lib1").await;
    repo.check("demo", Origin::Manual, "app1").await;

    let next = repo.package("demo", 2, &["libdemo"], "app2");
    repo.publish(&[next.clone(), dep]);
    repo.run("upgrade", "demo", "--dry-run", true);
    repo.check("demo", Origin::Manual, "app1").await;
    repo.run("upgrade", "demo", "-y", true);
    repo.check("demo", Origin::Manual, "app2").await;
    repo.publish(&[next, repo.package("libdemo", 2, &[], "lib2")]);
    repo.run("upgrade", "all", "-y", true);
    repo.check("libdemo", Origin::Dependency, "lib2").await;
    repo.check("demo", Origin::Manual, "app2").await;
}

#[tokio::test]
async fn binary_upgrade_rejects_downgrade_and_resealed_revision() {
    let repo = Mirror::new();
    repo.publish(&[repo.package("demo", 2, &[], "original")]);
    repo.run("install", "demo", "-y", true);
    for revision in [1, 2] {
        repo.publish(&[repo.package("demo", revision, &[], "other")]);
        repo.run("upgrade", "demo", "-y", false);
        repo.check("demo", Origin::Manual, "original").await;
    }
}

#[test]
fn binary_tampering_cannot_leave_a_dependency_installed() {
    let repo = Mirror::new();
    let app = repo.package("demo", 1, &["libdemo"], "app1");
    let digest = app["sha256"].as_str().unwrap().to_owned();
    let dir = repo.publish(&[repo.package("libdemo", 1, &[], "lib1"), app]);
    let file = dir.join(format!("parts/{digest}.wright.tar.zst"));
    let mut bytes = fs::read(&file).unwrap();
    bytes[0] ^= 1;
    fs::write(file, bytes).unwrap();
    repo.run("install", "demo", "-y", false);
    assert!(!repo.test.root.join("usr/share/libdemo").exists());
    assert!(!repo.test.root.join("usr/share/demo").exists());
}

#[test]
fn binary_requires_authenticated_index_and_never_falls_back_to_plans() {
    let repo = Mirror::new();
    let plan = repo.test.dir.path().join("plans/local");
    fs::create_dir_all(&plan).unwrap();
    fs::write(
        plan.join("plan.toml"),
        r#"name = "local"
version = "1"
release = 1
description = "Source fallback"
license = "MIT"
arch = "x86_64"
[pipeline.staging]
script = "exit 1"
"#,
    )
    .unwrap();
    let dir = repo.publish(&[repo.package("demo", 1, &[], "app")]);
    repo.run("install", "local", "--dry-run", false);
    let index = dir.join("binary-index.json");
    let content = fs::read_to_string(&index).unwrap();
    fs::write(&index, format!("{content}\n")).unwrap();
    repo.run("install", "demo", "--dry-run", false);
    // A mirror can edit both files, but it cannot change the operator's pin.
    fs::write(
        dir.join("SHA256SUMS"),
        format!("{}  binary-index.json\n", sha256_file(&index).unwrap()),
    )
    .unwrap();
    repo.run("install", "demo", "--dry-run", false);
}

#[test]
fn binary_checks_the_index_against_the_sealed_part() {
    let repo = Mirror::new();
    let mut package = repo.package("demo", 1, &["libdemo"], "app");
    package["runtime_deps"] = json!([]);
    repo.publish(&[package]);
    repo.run("install", "demo", "-y", false);
    assert!(!repo.test.root.join("usr/share/demo").exists());
}

#[test]
fn binary_rejects_incomplete_or_unsatisfied_runtime_dependencies() {
    let repo = Mirror::new();
    let demo = repo.package("demo", 1, &["libdemo >= 2.0"], "app");
    repo.publish(std::slice::from_ref(&demo));
    repo.run("install", "demo", "-y", false);
    repo.publish(&[demo, repo.package("libdemo", 1, &[], "lib1")]);
    repo.run("install", "demo", "-y", false);
    assert!(!repo.test.root.join("usr/share/libdemo").exists());
    assert!(!repo.test.root.join("usr/share/demo").exists());
}

#[test]
fn binary_requires_matching_installed_system_when_configured() {
    let mut repo = Mirror::new();
    let package = repo.package("demo", 1, &[], "data");
    repo.publish(std::slice::from_ref(&package));
    repo.config = fs::read_to_string(&repo.test.config).unwrap();
    fs::write(
        &repo.test.config,
        format!("{}require_plan = \"target-base\"\n", repo.config),
    )
    .unwrap();
    repo.run("install", "demo", "-y", false);
    assert!(!repo.test.root.join("usr/share/demo").exists());
}

#[test]
fn binary_upgrade_protects_local_configuration_and_unmounted_esp() {
    for dir in ["etc", "boot/efi/EFI/Linux"] {
        let repo = Mirror::new();
        let pkg = repo.package_in(dir, "demo", 1, &[], "original");
        let dir_on_mirror = repo.publish(std::slice::from_ref(&pkg));
        let file = repo.test.root.join(dir).join("demo");
        if dir == "etc" {
            repo.run("install", "demo", "-y", true);
            fs::write(&file, "local edits").unwrap();
        } else {
            // Initial binary installation and a newly introduced EFI path
            // must fail before writing to a plain directory.
            repo.run("install", "demo", "-y", false);
            assert!(!file.exists());
            // Model an existing deployment after its ESP was unmounted.
            let path = dir_on_mirror.join(format!(
                "parts/{}.wright.tar.zst",
                pkg["sha256"].as_str().unwrap()
            ));
            repo.test.run_ok(&[
                "--root",
                repo.test.root.to_str().unwrap(),
                "install",
                path.to_str().unwrap(),
                "-y",
            ]);
        }
        let before = fs::read(&file).unwrap();
        repo.publish(&[repo.package_in(dir, "demo", 2, &[], "updated")]);
        if dir.starts_with("boot/") {
            repo.run("upgrade", "all", "--dry-run", false);
        }
        repo.run("upgrade", "all", "-y", false);
        assert_eq!(fs::read(file).unwrap(), before);
    }
}

#[test]
fn binary_rejects_build_mix_and_missing_pin() {
    let repo = Mirror::new();
    for args in [
        vec!["install", "--binary", "--force", "demo"],
        vec!["install", "--binary", "--nodeps", "demo"],
        vec!["upgrade", "--binary", "--no-rdeps", "all"],
        vec!["install", "--binary", "demo", "--dry-run"],
    ] {
        assert!(!repo.test.run(&args).status.success());
    }
}

#[tokio::test]
async fn binary_named_retry_finishes_the_consumer_of_a_committed_provider() {
    let repo = Mirror::new();
    let provider = repo.package("kernel", 2, &[], "new kernel");
    let middle = repo.package("initrd", 2, &["kernel"], "new initrd");
    let old = repo.package("uki", 1, &["initrd"], "old uki");
    let other = repo.package("other", 1, &[], "other");
    repo.publish(&[provider.clone(), middle.clone(), old, other]);
    repo.run("install", "uki", "-y", true);
    repo.run("install", "other", "-y", true);
    repo.publish(&[
        provider,
        middle,
        repo.package("uki", 2, &["initrd"], "new uki"),
        repo.package("other", 2, &[], "unrelated change"),
    ]);
    repo.run("upgrade", "kernel", "--dry-run", true);
    repo.check("uki", Origin::Manual, "old uki").await;
    repo.run("upgrade", "kernel", "-y", true);
    repo.check("kernel", Origin::Dependency, "new kernel").await;
    repo.check("uki", Origin::Manual, "new uki").await;
    repo.check("other", Origin::Manual, "other").await;
}

#[test]
fn binary_recovery_error_blocks_changes_but_not_inspection() {
    let repo = Mirror::new();
    repo.publish(&[repo.package("demo", 1, &[], "original")]);
    repo.run("install", "demo", "-y", true);
    repo.publish(&[repo.package("demo", 2, &[], "new")]);
    let rollback = repo.test.root.join("var/lib/wright/rollback");
    fs::remove_dir_all(&rollback).unwrap();
    fs::write(&rollback, "cannot scan this rollback directory").unwrap();
    repo.run("upgrade", "demo", "--dry-run", true);
    repo.run("upgrade", "demo", "-y", false);
    assert_eq!(
        fs::read_to_string(repo.test.root.join("usr/share/demo")).unwrap(),
        "original"
    );
    assert!(rollback.is_file());
    fs::remove_file(rollback).unwrap();
    repo.run("upgrade", "demo", "-y", true);
}
