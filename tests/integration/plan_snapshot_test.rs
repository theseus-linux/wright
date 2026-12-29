use std::path::{Path, PathBuf};

use wright::database::{InstalledDb, SessionContext};
use wright::part::archive;
use wright::plan::manifest::PlanManifest;
use wright::{ledger, transaction};

fn session() -> SessionContext {
    SessionContext {
        id: "test".into(),
        command: "test".into(),
    }
}

/// Write a minimal valid plan.toml into `dir` and return its path.
fn write_plan(dir: &Path, release: u32) -> PathBuf {
    let path = dir.join("plan.toml");
    std::fs::write(
        &path,
        format!(
            r#"
name = "snap"
version = "1.0.0"
release = {release}
description = "plan snapshot integration test"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "true"
"#
        ),
    )
    .unwrap();
    path
}

/// Seal a one-file part for the plan at `plan_path` into a persistent file.
fn seal_archive(manifest: &PlanManifest) -> PathBuf {
    let staging = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(staging.path().join("usr/bin")).unwrap();
    std::fs::write(staging.path().join("usr/bin/snap"), "#!/bin/sh\n").unwrap();
    let out = tempfile::tempdir().unwrap();
    let archive = archive::create_part(staging.path(), manifest, out.path(), None).unwrap();

    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let persistent = std::env::temp_dir().join(format!(
        "plan-snapshot-integration-{}-{}.wright.tar.zst",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::copy(&archive, &persistent).unwrap();
    persistent
}

#[tokio::test]
async fn sealed_plan_source_survives_source_edit_and_deletion() {
    let workspace = tempfile::tempdir().unwrap();
    let plan_path = write_plan(workspace.path(), 1);
    let manifest = PlanManifest::from_file(&plan_path).unwrap();
    let expected_source = std::fs::read_to_string(&plan_path).unwrap();
    let checksum = manifest.plan_checksum.clone().unwrap();

    // The sealed archive carries the snapshot as a member.
    let archive_path = seal_archive(&manifest);
    let extract = tempfile::tempdir().unwrap();
    let _ = archive::extract_part(&archive_path, extract.path()).unwrap();
    assert_eq!(
        archive::read_plan_source(extract.path()).as_deref(),
        Some(expected_source.as_str())
    );

    // Deploy records the snapshot in the file ledger, keyed by plan checksum.
    let db = InstalledDb::open_in_memory().await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let ledger_dir = tempfile::tempdir().unwrap();
    transaction::deploy_part(
        &db,
        &archive_path,
        root.path(),
        false,
        session(),
        ledger_dir.path(),
    )
    .await
    .unwrap();
    assert_eq!(
        ledger::plan_snapshot_source(ledger_dir.path(), "snap", &checksum).as_deref(),
        Some(expected_source.as_str())
    );

    // The snapshot file lives under the plan's ledger directory, named by
    // recording time and checksum.
    let snapshots_dir = ledger_dir.path().join("snap/snapshots");
    let names: Vec<String> = std::fs::read_dir(&snapshots_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 1);
    assert!(
        names[0].ends_with(&format!("-{}.toml", checksum)),
        "unexpected snapshot filename: {}",
        names[0]
    );

    // The snapshot member is metadata, not payload: it never lands on disk.
    assert!(!root.path().join(".PLANSRC").exists());
    let part = db.get_part("snap").await.unwrap().unwrap();
    let files = db.get_files(part.id).await.unwrap();
    assert!(!files.iter().any(|f| f.path.contains(".PLANSRC")));

    // The plan source is edited and then deleted; the ledger still answers.
    std::fs::write(&plan_path, "release = 99\n").unwrap();
    std::fs::remove_file(&plan_path).unwrap();
    assert_eq!(
        ledger::plan_snapshot_source(ledger_dir.path(), "snap", &checksum).as_deref(),
        Some(expected_source.as_str())
    );
}

#[tokio::test]
async fn upgrade_registers_new_snapshot_and_retains_old() {
    let workspace = tempfile::tempdir().unwrap();
    let plan_path = write_plan(workspace.path(), 1);
    let manifest_v1 = PlanManifest::from_file(&plan_path).unwrap();
    let source_v1 = std::fs::read_to_string(&plan_path).unwrap();
    let archive_v1 = seal_archive(&manifest_v1);

    let db = InstalledDb::open_in_memory().await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let ledger_dir = tempfile::tempdir().unwrap();
    transaction::deploy_part(
        &db,
        &archive_v1,
        root.path(),
        false,
        session(),
        ledger_dir.path(),
    )
    .await
    .unwrap();

    // Bump the release and re-seal; the plan text changed, so the checksum
    // and snapshot must change with it.
    let plan_path = write_plan(workspace.path(), 2);
    let manifest_v2 = PlanManifest::from_file(&plan_path).unwrap();
    let source_v2 = std::fs::read_to_string(&plan_path).unwrap();
    let archive_v2 = seal_archive(&manifest_v2);

    transaction::upgrade_part(
        &db,
        &archive_v2,
        root.path(),
        false,
        false,
        session(),
        ledger_dir.path(),
    )
    .await
    .unwrap();

    let checksum_v1 = manifest_v1.plan_checksum.as_deref().unwrap();
    let checksum_v2 = manifest_v2.plan_checksum.as_deref().unwrap();
    assert_ne!(checksum_v1, checksum_v2);
    assert_eq!(
        ledger::plan_snapshot_source(ledger_dir.path(), "snap", checksum_v2).as_deref(),
        Some(source_v2.as_str())
    );
    // The ledger keeps history: the superseded snapshot stays retrievable.
    assert_eq!(
        ledger::plan_snapshot_source(ledger_dir.path(), "snap", checksum_v1).as_deref(),
        Some(source_v1.as_str())
    );

    // The plan row tracks the newest provenance.
    let plan = db.get_plan("snap").await.unwrap().unwrap();
    assert_eq!(plan.plan_checksum.as_deref(), Some(checksum_v2));
}

#[tokio::test]
async fn info_accepts_split_output_and_rejects_corrupted_snapshot() {
    use super::support::TestRoot;
    use wright::database::NewPlanProvenance;
    let test = TestRoot::new();
    test.seed(&[("sdk", &["sdk-lib", "sdk-bin"])]).await;
    let raw = "name = \"sdk\"\n";
    let digest = wright::util::checksum::sha256_bytes(raw.as_bytes());
    let db = InstalledDb::open(&test.db_path).await.unwrap();
    let plan = db.get_plan("sdk").await.unwrap().unwrap();
    db.set_plan_provenance(
        plan.id,
        NewPlanProvenance {
            plan_checksum: Some(&digest),
            source_checksums: &[],
            wright_version: "test",
            isolation: "strict",
        },
    )
    .await
    .unwrap();
    drop(db);
    let dir = test.dir.path().join("ledger");
    ledger::record_plan_snapshot(&dir, "sdk", &digest, raw, None).unwrap();
    for target in ["sdk-lib", "sdk:sdk-bin", "sdk:*"] {
        let out = test.run_ok(&["info", target, "--plan", "--json"]);
        let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(info["plan"], "sdk");
        assert_eq!(info["checksum"], digest);
        assert_eq!(info["source"], raw);
    }
    let out = test.run_ok(&["info", "sdk-lib", "--source", "--json"]);
    let info: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info["kind"], "unknown");
    assert_eq!(info["plan"], "sdk");
    assert_eq!(info["part"], "sdk-lib");
    let snapshot = std::fs::read_dir(dir.join("sdk/snapshots"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(snapshot, "corrupt").unwrap();
    assert!(!test.run(&["info", "sdk-lib", "--plan"]).status.success());
}

#[tokio::test]
async fn inspect_standalone_archive_without_trusting_its_builder() {
    let test = super::support::TestRoot::new();
    let repo = tempfile::tempdir().unwrap();
    std::fs::write(repo.path().join("repo.toml"), "name = \"recipes\"\n").unwrap();
    let dir = repo.path().join("plans/snap");
    std::fs::create_dir_all(&dir).unwrap();
    let plan = write_plan(&dir, 1);
    let raw = std::fs::read(&plan).unwrap();
    let archive = seal_archive(&PlanManifest::from_file(&plan).unwrap());
    drop(repo);
    let path = archive.to_str().unwrap();
    let out = test.run_ok(&["info", path, "--source", "--json"]);
    let record: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(record["part"], "snap");
    assert_eq!(record["kind"], "archive");
    assert_eq!(record["declared"], true);
    assert_eq!(record["repo"], "recipes");
    assert_eq!(record["path"], "plans/snap/plan.toml");
    assert!(record["revision"].is_null());
    assert_eq!(
        record["part_hash"],
        wright::util::checksum::sha256_file(&archive).unwrap()
    );
    assert_eq!(test.run_ok(&["info", path, "--plan"]).stdout, raw);
    assert!(!test.db_path.exists());

    let db = InstalledDb::open_in_memory().await.unwrap();
    transaction::deploy_part(
        &db,
        &archive,
        test.root(),
        false,
        session(),
        &test.dir.path().join("ledger"),
    )
    .await
    .unwrap();
    let source = db.get_part_source("snap").await.unwrap().unwrap();
    assert_eq!(source.repo, None);
    assert_eq!(source.path, None);
    std::fs::remove_file(archive).unwrap();
}
