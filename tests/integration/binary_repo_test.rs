//! A pinned local mirror exercises the native CLI without any network or builder.
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};
use wright::database::{Origin, ReadOnlyDb};
use wright::package::archive::{
    PackageHooks, PackageSpec, PlanMetadata, Provenance, write_package_at,
};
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
        let part = PackageSpec {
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
                recipe_repo: Some("theseus-repo".into()),
                recipe_path: Some(format!("plans/{name}/plan.toml")),
                plan_checksum: Some(checksum.clone()),
                source_checksums: vec![],
                wright_version: env!("CARGO_PKG_VERSION").into(),
                isolation: "strict".into(),
            },
            plan_source: Some(source),
            build_info: None,
            hooks: PackageHooks::default(),
        };
        let base = self.test.dir.path();
        let file = write_package_at(stage.path(), &part, base, Some(946684800)).unwrap();
        let digest = sha256_file(&file).unwrap();
        let size = file.metadata().unwrap().len();
        fs::rename(file, base.join(&digest)).unwrap();
        json!({"name": name, "version": "1.0", "release": release, "epoch": 0,
               "sha256": digest, "size": size, "plan_checksum": checksum,
               "runtime_deps": deps, "link_deps": []})
    }

    fn publish(&self, packages: &[Value]) -> PathBuf {
        let index = serde_json::to_vec(&json!({
            "format": 1, "repo": "theseus-repo", "arch": "x86_64", "packages": packages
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
                "{}\n[binary]\nrepo = \"theseus-repo\"\nbase = {:?}\nrelease = \"{release}\"\n",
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
        assert_eq!(db.get_package(name).await.unwrap().unwrap().origin, origin);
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
    local_recipe(&repo, "extra", 1, &[]);
    let res = repo.test.run(&[
        "--root",
        repo.test.root.to_str().unwrap(),
        "install",
        "--prefer-binary",
        "extra",
        "-y",
    ]);
    assert!(!res.status.success());
    assert!(String::from_utf8_lossy(&res.stderr).contains("installed base plan target-base"));
    assert!(!repo.test.root.join("usr/share/extra").exists());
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

mod tuf_channel_tests {
    use super::*;
    use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};

    fn hex_lower(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn key_id(kp: &Ed25519KeyPair) -> (String, String) {
        let pub_hex = hex_lower(kp.public_key().as_ref());
        let kid = sha256_bytes(format!("ed25519:{pub_hex}").as_bytes());
        (kid, pub_hex)
    }

    fn canonical(value: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        fn write(v: &Value, out: &mut Vec<u8>) {
            match v {
                Value::Null => out.extend_from_slice(b"null"),
                Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
                Value::Number(n) => out.extend_from_slice(n.to_string().as_bytes()),
                Value::String(s) => {
                    out.extend_from_slice(serde_json::to_string(s).unwrap().as_bytes())
                }
                Value::Array(items) => {
                    out.push(b'[');
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(b',');
                        }
                        write(item, out);
                    }
                    out.push(b']');
                }
                Value::Object(map) => {
                    out.push(b'{');
                    let mut keys: Vec<_> = map.keys().collect();
                    keys.sort();
                    for (i, k) in keys.iter().enumerate() {
                        if i > 0 {
                            out.push(b',');
                        }
                        out.extend_from_slice(serde_json::to_string(k).unwrap().as_bytes());
                        out.push(b':');
                        write(&map[*k], out);
                    }
                    out.push(b'}');
                }
            }
        }
        write(value, &mut out);
        out
    }

    fn sign_envelope(kind: &str, signed: Value, keys: &[&Ed25519KeyPair]) -> Value {
        let mut msg = format!("theseus-tuf-v1\n{kind}\n").into_bytes();
        msg.extend_from_slice(&canonical(&signed));
        let mut sigs = Vec::new();
        for kp in keys {
            let (kid, _) = key_id(kp);
            let sig = hex_lower(kp.sign(&msg).as_ref());
            sigs.push(json!({"key_id": kid, "sig": sig}));
        }
        json!({"signed": signed, "signatures": sigs})
    }

    fn write_json(path: &std::path::Path, value: &Value) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut bytes = canonical(value);
        bytes.push(b'\n');
        fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn tuf_channel_sync_root_rotation_rollback_revocation_and_doctor() {
        let repo = Mirror::new();
        let base = repo.test.dir.path().join("tuf-mirror");
        let mirror_url = "https://mirror.example.invalid/theseus";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let root1 = Ed25519KeyPair::generate().unwrap();
        let root2 = Ed25519KeyPair::generate().unwrap();
        let rel_kp = Ed25519KeyPair::generate().unwrap();
        let app1 = Ed25519KeyPair::generate().unwrap();
        let app2 = Ed25519KeyPair::generate().unwrap();

        let (r1_id, r1_pub) = key_id(&root1);
        let (r2_id, r2_pub) = key_id(&root2);
        let (rel_id, rel_pub) = key_id(&rel_kp);
        let (a1_id, a1_pub) = key_id(&app1);
        let (a2_id, a2_pub) = key_id(&app2);

        // Root v1
        let root_v1_signed = json!({
            "format": 1, "kind": "root", "version": 1,
            "repo": "theseus-repo", "arch": "x86_64", "mirror": mirror_url,
            "issued": now - 60, "expires": now + 86400 * 30, "max_channel_ttl": 14 * 86400,
            "keys": {
                r1_id.clone(): {"type": "ed25519", "public": r1_pub},
                rel_id.clone(): {"type": "ed25519", "public": rel_pub},
                a1_id.clone(): {"type": "ed25519", "public": a1_pub},
            },
            "roles": {
                "root": {"threshold": 1, "key_ids": [r1_id.clone()]},
                "release": {"threshold": 1, "key_ids": [rel_id.clone()]},
                "approval": {"threshold": 1, "key_ids": [a1_id.clone()]},
            },
            "revoked_releases": [],
            "min_channel_seq": {}
        });
        let root_v1 = sign_envelope("root", root_v1_signed, &[&root1]);
        let anchor_path = repo.test.dir.path().join("anchor-root.v1.json");
        write_json(&anchor_path, &root_v1);
        write_json(&base.join("trust/root.v1.json"), &root_v1);
        write_json(&base.join("trust/root.json"), &root_v1);

        let publish_release = |packages: &[Value],
                               seq: u64,
                               prev: Option<&str>,
                               root_ver: u64,
                               app_kp: &Ed25519KeyPair,
                               issued: i64,
                               expires: i64|
         -> (String, String, Value) {
            let index = serde_json::to_vec(&json!({
                "format": 2, "repo": "theseus-repo", "arch": "x86_64", "packages": packages
            }))
            .unwrap();
            let sums = format!("{}  binary-index.json\n", sha256_bytes(&index));
            let release_id = sha256_bytes(sums.as_bytes());
            let rdir = base.join("releases").join(&release_id);
            fs::create_dir_all(rdir.join("parts")).unwrap();
            fs::write(rdir.join("SHA256SUMS"), &sums).unwrap();
            fs::write(rdir.join("binary-index.json"), &index).unwrap();
            for p in packages {
                let h = p["sha256"].as_str().unwrap();
                fs::copy(
                    repo.test.dir.path().join(h),
                    rdir.join(format!("parts/{h}.wright.tar.zst")),
                )
                .unwrap();
            }
            let rel_sig = sign_envelope(
                "release",
                json!({"format": 1, "kind": "release", "repo": "theseus-repo", "arch": "x86_64", "release": release_id}),
                &[&rel_kp],
            );
            write_json(&rdir.join("release.sig.json"), &rel_sig);

            let app_signed = json!({
                "format": 1, "kind": "approval", "repo": "theseus-repo", "arch": "x86_64",
                "mirror": mirror_url, "channel": "stable", "seq": seq, "previous": prev,
                "issued": issued, "expires": expires, "release": release_id,
                "release_signers": [rel_id.clone()],
                "report": {"format": 1, "repo": "theseus-repo", "arch": "x86_64", "status": "PASS",
                           "release": release_id, "profiles": {"minimal": 1, "core": 1, "desktop": 1},
                           "upgrade_from": null},
                "reproduced_by": 2
            });
            let aid = sha256_bytes(&canonical(&app_signed));
            let app_env = sign_envelope("approval", app_signed, &[app_kp]);
            write_json(
                &base.join(format!("approvals/{aid}/approval.json")),
                &app_env,
            );

            let ch_signed = json!({
                "format": 1, "kind": "channel", "repo": "theseus-repo", "arch": "x86_64",
                "mirror": mirror_url, "channel": "stable", "root_version": root_ver,
                "seq": seq, "approval_id": aid, "release": release_id,
                "issued": issued, "expires": expires
            });
            let ch_env = sign_envelope("channel", ch_signed, &[app_kp]);
            write_json(&base.join("channels/stable.json"), &ch_env);
            (release_id, aid, ch_env)
        };

        // Configure Wright in Channel Discovery Mode!
        fs::write(
            &repo.test.config,
            format!(
                "{}\n[binary]\nrepo = \"theseus-repo\"\nbase = {:?}\nchannel = \"stable\"\ntrust_root = {:?}\n",
                repo.config, base, anchor_path
            ),
        )
        .unwrap();

        let pkg1 = repo.package("demo", 1, &[], "v1");
        let (rel1, aid1, ch1_env) =
            publish_release(&[pkg1], 1, None, 1, &app1, now - 60, now + 86400);

        // 1. Before `wright sync --binary`, install MUST fail closed (No Magic Behavior!).
        repo.run("install", "demo", "-y", false);

        // 2. Dry-run sync validates without persisting state.
        let dry = repo.test.run_ok(&[
            "--root",
            repo.test.root.to_str().unwrap(),
            "sync",
            "--binary",
            "-n",
            "--json",
        ]);
        let dry_json: Value = serde_json::from_slice(&dry.stdout).unwrap();
        assert_eq!(dry_json["status"], "would-update");
        assert_eq!(dry_json["seq"], 1);
        assert_eq!(dry_json["release"], rel1);
        repo.run("install", "demo", "-y", false);

        // 3. Real `wright sync --binary` persists verified state; then `install --binary` works!
        let sync1 = repo.test.run_ok(&[
            "--root",
            repo.test.root.to_str().unwrap(),
            "sync",
            "--binary",
            "--json",
        ]);
        let sync1_json: Value = serde_json::from_slice(&sync1.stdout).unwrap();
        assert_eq!(sync1_json["status"], "updated");
        assert_eq!(sync1_json["reproduced_by"], 2);
        // Simulate the unqualified state path written by older clients.
        let states = repo.test.root.join("var/lib/wright/binary-state");
        let state = states.join("theseus-repo@x86_64.json");
        let legacy = states.join("theseus-repo.json");
        fs::rename(&state, &legacy).unwrap();
        repo.run("install", "demo", "-y", true);
        repo.check("demo", Origin::Manual, "v1").await;

        // 4. Rotate Root v1 -> v2 (new root2 + new approval key app2) and publish seq=2!
        let root_v2_signed = json!({
            "format": 1, "kind": "root", "version": 2,
            "repo": "theseus-repo", "arch": "x86_64", "mirror": mirror_url,
            "issued": now - 30, "expires": now + 86400 * 30, "max_channel_ttl": 14 * 86400,
            "keys": {
                r2_id.clone(): {"type": "ed25519", "public": r2_pub},
                rel_id.clone(): {"type": "ed25519", "public": rel_pub},
                a2_id.clone(): {"type": "ed25519", "public": a2_pub},
            },
            "roles": {
                "root": {"threshold": 1, "key_ids": [r2_id.clone()]},
                "release": {"threshold": 1, "key_ids": [rel_id.clone()]},
                "approval": {"threshold": 1, "key_ids": [a2_id.clone()]},
            },
            "revoked_releases": [],
            "min_channel_seq": {}
        });
        let root_v2 = sign_envelope("root", root_v2_signed, &[&root1, &root2]);
        write_json(&base.join("trust/root.v2.json"), &root_v2);
        write_json(&base.join("trust/root.json"), &root_v2);

        let pkg2 = repo.package("demo", 2, &[], "v2");
        let (rel2, _aid2, ch2_env) =
            publish_release(&[pkg2], 2, Some(&aid1), 2, &app2, now - 30, now + 86400);

        let sync2 = repo.test.run_ok(&[
            "--root",
            repo.test.root.to_str().unwrap(),
            "sync",
            "--binary",
            "--json",
        ]);
        let sync2_json: Value = serde_json::from_slice(&sync2.stdout).unwrap();
        assert_eq!(sync2_json["root_version"], 2);
        assert_eq!(sync2_json["seq"], 2);
        assert_eq!(sync2_json["previous_seq"], 1);
        assert!(state.is_file());
        assert!(!legacy.exists());
        assert_eq!(sync2_json["release"], rel2);

        repo.run("upgrade", "all", "-y", true);
        repo.check("demo", Origin::Manual, "v2").await;

        // 5. Rollback attack: compromised mirror restores valid seq=1 signed by app2 -> REJECTED!
        let (_, _, rollback_ch1) = publish_release(
            &[repo.package("demo", 1, &[], "v1")],
            1,
            None,
            2,
            &app2,
            now - 10,
            now + 86400,
        );
        let _ = ch1_env;
        write_json(&base.join("channels/stable.json"), &rollback_ch1);
        let res = repo.test.run(&[
            "--root",
            repo.test.root.to_str().unwrap(),
            "sync",
            "--binary",
        ]);
        assert!(!res.status.success(), "rollback to seq=1 must be rejected");
        assert!(String::from_utf8_lossy(&res.stderr).contains("rollback"));

        // 6. Staging marker rejection!
        write_json(&base.join("channels/stable.json"), &ch2_env);
        fs::write(base.join(".staging-only"), "staging-only\n").unwrap();
        let res = repo.test.run(&[
            "--root",
            repo.test.root.to_str().unwrap(),
            "sync",
            "--binary",
        ]);
        assert!(!res.status.success());
        assert!(String::from_utf8_lossy(&res.stderr).contains("staging-only"));
        fs::remove_file(base.join(".staging-only")).unwrap();

        // 7. Root v3 revokes rel2 -> sync rejects AND pinned mode with trust_root rejects!
        let root_v3_signed = json!({
            "format": 1, "kind": "root", "version": 3,
            "repo": "theseus-repo", "arch": "x86_64", "mirror": mirror_url,
            "issued": now - 10, "expires": now + 86400 * 30, "max_channel_ttl": 14 * 86400,
            "keys": {
                r2_id.clone(): {"type": "ed25519", "public": r2_pub},
                rel_id.clone(): {"type": "ed25519", "public": rel_pub},
                a2_id.clone(): {"type": "ed25519", "public": a2_pub},
            },
            "roles": {
                "root": {"threshold": 1, "key_ids": [r2_id.clone()]},
                "release": {"threshold": 1, "key_ids": [rel_id.clone()]},
                "approval": {"threshold": 1, "key_ids": [a2_id.clone()]},
            },
            "revoked_releases": [rel2.clone()],
            "min_channel_seq": {}
        });
        let root_v3 = sign_envelope("root", root_v3_signed, &[&root2]);
        write_json(&base.join("trust/root.v3.json"), &root_v3);
        write_json(&base.join("trust/root.json"), &root_v3);
        let res = repo.test.run(&[
            "--root",
            repo.test.root.to_str().unwrap(),
            "sync",
            "--binary",
        ]);
        assert!(!res.status.success(), "revoked release must be rejected");
        assert!(String::from_utf8_lossy(&res.stderr).contains("revoked"));

        // Static pinned mode with updated trust_root v3 also blocks revoked release & doctor flags it!
        let v3_anchor = repo.test.dir.path().join("anchor-root.v3.json");
        write_json(&v3_anchor, &root_v3);
        fs::write(
            &repo.test.config,
            format!(
                "{}\n[binary]\nrepo = \"theseus-repo\"\nbase = {:?}\nrelease = \"{rel2}\"\ntrust_root = {:?}\n",
                repo.config, base, v3_anchor
            ),
        )
        .unwrap();
        repo.run("upgrade", "all", "--dry-run", false);
        let doc = repo
            .test
            .run(&["--root", repo.test.root.to_str().unwrap(), "doctor"]);
        assert!(
            !doc.status.success(),
            "doctor must fail when pinned release is revoked"
        );
    }
}

#[test]
fn source_is_bound_to_authenticated_metadata_and_survives_offline() {
    let repo = Mirror::new();
    let app = repo.package("demo", 1, &[], "v1");
    let dir = repo.publish(std::slice::from_ref(&app));
    let old = dir.file_name().unwrap().to_str().unwrap().to_owned();
    let index_hash = sha256_file(&dir.join("binary-index.json")).unwrap();
    let metadata = serde_json::to_vec(&json!({
        "format": 1, "repo": "theseus-repo", "arch": "x86_64",
        "index_sha256": index_hash,
        "inputs": {"core": {"revision": "b".repeat(40), "sha256": "c".repeat(64)}}
    }))
    .unwrap();
    let sums = format!(
        "{index_hash}  binary-index.json\n{}  packages.json\n",
        sha256_bytes(&metadata)
    );
    fs::write(dir.join("SHA256SUMS"), &sums).unwrap();
    let release = sha256_bytes(sums.as_bytes());
    let new = dir.with_file_name(&release);
    fs::rename(&dir, &new).unwrap();
    let config = fs::read_to_string(&repo.test.config).unwrap();
    fs::write(&repo.test.config, config.replace(&old, &release)).unwrap();
    // An advertised descriptor cannot be missing or corrupted, even when
    // every archive still matches the index.
    repo.run("install", "demo", "-y", false);
    fs::write(new.join("packages.json"), b"{}").unwrap();
    repo.run("install", "demo", "-y", false);
    assert!(!repo.test.root.join("usr/share/demo").exists());
    fs::write(new.join("packages.json"), metadata).unwrap();
    repo.run("install", "demo", "-y", true);
    fs::remove_dir_all(new).unwrap();
    fs::write(&repo.test.config, &repo.config).unwrap();
    let root = repo.test.root.to_str().unwrap();
    let info = |flag| {
        let output = repo
            .test
            .run_ok(&["--root", root, "info", "demo", flag, "--json"]);
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let source = info("--source");
    assert_eq!(source["kind"], "binary");
    assert_eq!(source["arch"], "x86_64");
    assert_eq!(source["repo"], "theseus-repo");
    assert_eq!(source["path"], "plans/demo/plan.toml");
    assert_eq!(source["revision"], "b".repeat(40));
    assert_eq!(source["snapshot"], "c".repeat(64));
    assert_eq!(source["release"], release);
    assert_eq!(source["package_hash"], app["sha256"]);
    assert_eq!(source["plan_checksum"], app["plan_checksum"]);
    let plan = info("--plan");
    assert_eq!(plan["checksum"], app["plan_checksum"]);
    assert_eq!(plan["plan"], "demo");
    assert!(plan["source"].as_str().unwrap().contains("name = \"demo\""));
}

#[test]
fn bare_archive_does_not_inherit_configured_repository() {
    let repo = Mirror::new();
    let pkg = repo.package("demo", 1, &[], "manual");
    let dir = repo.publish(std::slice::from_ref(&pkg));
    let archive = dir.join("parts").join(format!(
        "{}.wright.tar.zst",
        pkg["sha256"].as_str().unwrap()
    ));
    let root = repo.test.root.to_str().unwrap();
    repo.test
        .run_ok(&["--root", root, "install", archive.to_str().unwrap()]);
    let output = repo
        .test
        .run_ok(&["--root", root, "info", "demo", "--source", "--json"]);
    let source: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(source["kind"], "archive");
    assert!(source["repo"].is_null());
    assert!(source["revision"].is_null());
    assert!(source["release"].is_null());
}

fn local_recipe(repo: &Mirror, name: &str, release: u32, deps: &[&str]) {
    let base = repo.test.dir.path().join("plans");
    fs::write(base.join("repo.toml"), "name = \"theseus-repo\"\n").unwrap();
    let dir = base.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plan.toml"),
        format!(
            r#"
name = "{name}"
version = "1.0"
release = {release}
arch = ["x86_64", "aarch64"]
description = "Local build"
license = "MIT"

[[output]]
name = "{name}"
runtime_deps = {deps:?}

[pipeline.staging]
executor = "sh"
isolation = "none"
script = "mkdir -p $STAGING_DIR/usr/share && echo local > $STAGING_DIR/usr/share/{name}"
"#
        ),
    )
    .unwrap();
    fs::write(
        repo.test.dir.path().join("executors/sh.toml"),
        "[executor]\nname = \"sh\"\ncommand = \"/bin/sh\"\nargs = [\"-eu\"]\n",
    )
    .unwrap();
}

#[tokio::test]
async fn switch_round_trip_includes_installed_consumers_and_preserves_reasons() {
    let repo = Mirror::new();
    let root = repo.test.root.to_str().unwrap();
    repo.publish(&[
        repo.package("demo", 1, &["libdemo"], "official"),
        repo.package("libdemo", 1, &[], "lib"),
    ]);
    repo.run("install", "demo", "-y", true);
    local_recipe(&repo, "libdemo", 1, &[]);
    // An installed consumer whose recipe has vanished must block even the preview.
    let preview = ["--root", root, "switch", "--source", "libdemo", "-n"];
    assert!(!repo.test.run(&preview).status.success());
    local_recipe(&repo, "demo", 1, &["libdemo"]);
    repo.test.run_ok(&preview);
    repo.check("libdemo", Origin::Dependency, "lib").await;
    repo.test.run_ok(&["--root", root, "upgrade", "all", "-y"]);
    repo.check("demo", Origin::Manual, "official").await;
    repo.test
        .run_ok(&["--root", root, "switch", "--source", "libdemo", "-y"]);
    repo.check("libdemo", Origin::Dependency, "local\n").await;
    repo.check("demo", Origin::Manual, "local\n").await;
    repo.run("upgrade", "all", "-y", true);
    repo.check("demo", Origin::Manual, "local\n").await;
    repo.run("switch", "all", "--dry-run", true);
    repo.check("demo", Origin::Manual, "local\n").await;
    repo.run("switch", "libdemo", "-y", true);
    repo.check("libdemo", Origin::Dependency, "lib").await;
    repo.check("demo", Origin::Manual, "official").await;
}

#[tokio::test]
async fn switch_preflight_rejects_downgrade_shadow_and_missing_build_inputs() {
    let repo = Mirror::new();
    let root = repo.test.root.to_str().unwrap();
    repo.publish(&[repo.package("demo", 2, &[], "official")]);
    repo.run("install", "demo", "-y", true);
    let preview = ["--root", root, "switch", "--source", "all", "-n"];
    local_recipe(&repo, "demo", 1, &[]);
    let plans = repo.test.dir.path().join("plans");
    assert!(!repo.test.run(&preview).status.success());
    local_recipe(&repo, "demo", 2, &[]);
    repo.test.run_ok(&preview);
    fs::write(plans.join("repo.toml"), "name = \"other\"\n").unwrap();
    assert!(!repo.test.run(&preview).status.success());
    local_recipe(&repo, "demo", 2, &[]);
    let plan = plans.join("demo/plan.toml");
    fs::write(
        &plan,
        fs::read_to_string(&plan).unwrap()
            + "\n[[sources]]\ntype = \"local\"\npath = \"missing.patch\"\n",
    )
    .unwrap();
    assert!(!repo.test.run(&preview).status.success());
    repo.check("demo", Origin::Manual, "official").await;
}

#[tokio::test]
async fn prefer_binary_only_builds_after_verified_absence() {
    let repo = Mirror::new();
    let root = repo.test.root.to_str().unwrap();
    let dir = repo.publish(&[repo.package("demo", 1, &[], "official")]);
    local_recipe(&repo, "demo", 1, &[]);
    local_recipe(&repo, "extra", 1, &[]);
    local_recipe(&repo, "more", 1, &[]);
    let install = |name: &str| {
        repo.test
            .run(&["--root", root, "install", "--prefer-binary", name, "-y"])
    };
    assert!(install("demo").status.success());
    repo.check("demo", Origin::Manual, "official").await;
    assert!(install("extra").status.success());
    repo.check("extra", Origin::Manual, "local\n").await;
    fs::write(dir.join("binary-index.json"), "{}").unwrap();
    assert!(!install("more").status.success());
    assert!(!repo.test.root.join("usr/share/more").exists());
}

#[tokio::test]
async fn switch_retry_reconciles_a_consumer_after_a_failed_build() {
    let repo = Mirror::new();
    let root = repo.test.root.to_str().unwrap();
    repo.publish(&[
        repo.package("demo", 1, &["libdemo"], "official"),
        repo.package("libdemo", 1, &[], "lib"),
    ]);
    repo.run("install", "demo", "-y", true);
    local_recipe(&repo, "libdemo", 1, &[]);
    local_recipe(&repo, "demo", 1, &["libdemo"]);
    let manifest = repo.test.dir.path().join("plans/demo/plan.toml");
    let marker = repo.test.dir.path().join("allow");
    let text = fs::read_to_string(&manifest).unwrap().replace(
        "mkdir -p",
        &format!("test -f {} || exit 1; mkdir -p", marker.display()),
    );
    fs::write(manifest, text).unwrap();
    let request = ["--root", root, "switch", "--source", "libdemo", "-y"];
    assert!(!repo.test.run(&request).status.success());
    repo.check("demo", Origin::Manual, "official").await;
    fs::write(marker, "ready").unwrap();
    repo.test.run_ok(&request);
    repo.check("libdemo", Origin::Dependency, "local\n").await;
    repo.check("demo", Origin::Manual, "local\n").await;
    // The requested consumer also needs a matching prebuilt provider.
    repo.run("switch", "demo", "-y", true);
    repo.check("libdemo", Origin::Dependency, "lib").await;
    repo.check("demo", Origin::Manual, "official").await;
}

#[test]
fn legacy_part_can_explicitly_adopt_only_matching_binary_bytes_at_same_version() {
    let repo = Mirror::new();
    let pkg = repo.package("demo", 1, &[], "old");
    repo.publish(std::slice::from_ref(&pkg));
    repo.run("install", "demo", "-y", true);
    let db = repo.test.root.join("var/lib/wright/wright.db");
    rusqlite::Connection::open(db)
        .unwrap()
        .execute("UPDATE packages SET package_source=NULL", [])
        .unwrap();
    repo.publish(&[repo.package("demo", 1, &[], "changed")]);
    repo.run("switch", "demo", "-y", false);
    repo.publish(&[pkg]);
    repo.run("switch", "demo", "-y", true);
    let output = repo.test.run_ok(&[
        "--root",
        repo.test.root.to_str().unwrap(),
        "info",
        "demo",
        "--source",
        "--json",
    ]);
    let source: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(source["kind"], "binary");
    assert_eq!(source["repo"], "theseus-repo");
    assert_eq!(source["path"], "plans/demo/plan.toml");
}
