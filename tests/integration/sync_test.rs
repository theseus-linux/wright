use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use wright::config::{GlobalConfig, RepoConfig, RepoSyncConfig, RepoSyncKind};
use wright::operations::sync::{SyncOptions, SyncStatus, execute_sync};
use wright::resolve::plan_search_dirs;
use wright_plan::discovery::PlanIndex;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Wright Test")
        .env("GIT_AUTHOR_EMAIL", "test@wright.local")
        .env("GIT_COMMITTER_NAME", "Wright Test")
        .env("GIT_COMMITTER_EMAIL", "test@wright.local")
        .output()
        .expect("git command should execute in test fixture");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn create_upstream_repo(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let bare = root.join("upstream.git");
    let seed = root.join("seed");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::create_dir_all(&seed).unwrap();

    run_git(&bare, &["init", "--bare", "-b", "main"]);
    run_git(&seed, &["init", "-b", "main"]);
    run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);

    write_plan(&seed, "hello", "1.0.0");
    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "initial hello 1.0.0"]);
    run_git(&seed, &["push", "-u", "origin", "main"]);

    (bare, seed)
}

fn write_plan(repo_root: &Path, name: &str, version: &str) {
    let plan_dir = repo_root.join("plans").join(name);
    std::fs::create_dir_all(&plan_dir).unwrap();
    std::fs::write(
        plan_dir.join("plan.toml"),
        format!(
            "name = \"{name}\"\nversion = \"{version}\"\nrelease = 1\n\
             description = \"test plan\"\nlicense = \"MIT\"\narch = \"x86_64\"\n"
        ),
    )
    .unwrap();
}

fn make_config(base: &Path, repos: Vec<RepoConfig>) -> GlobalConfig {
    let mut cfg = GlobalConfig {
        repos,
        ..Default::default()
    };
    cfg.general.db_path = base.join("wright.db");
    cfg.general.logs_dir = base.join("logs");
    cfg
}

#[tokio::test]
async fn sync_clones_updates_is_idempotent_and_skips_local_repos() {
    let tmp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(tmp.path());

    let local_dir = tmp.path().join("local-plans");
    write_plan(&local_dir, "hello", "9.9.9");
    let official_dir = tmp.path().join("repos").join("official");

    let cfg = make_config(
        tmp.path(),
        vec![
            RepoConfig {
                name: "local".into(),
                path: local_dir.clone(),
                sync: None,
            },
            RepoConfig {
                name: "official".into(),
                path: official_dir.clone(),
                sync: Some(RepoSyncConfig {
                    kind: RepoSyncKind::Git,
                    url: bare.to_str().unwrap().to_string(),
                    git_ref: "main".into(),
                    depth: 1,
                }),
            },
        ],
    );

    // 1. Dry-run before initial clone does not create the directory.
    let dry = execute_sync(
        SyncOptions {
            dry_run: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(dry.repos.len(), 2);
    assert_eq!(dry.repos[0].status, SyncStatus::SkippedLocal);
    assert_eq!(dry.repos[1].status, SyncStatus::WouldClone);
    assert!(!official_dir.exists());

    // 2. Real initial sync clones official and skips local.
    let first = execute_sync(SyncOptions::default(), &cfg).await.unwrap();
    assert_eq!(first.repos[0].status, SyncStatus::SkippedLocal);
    assert_eq!(first.repos[1].status, SyncStatus::Cloned);
    assert!(official_dir.join("plans/hello/plan.toml").is_file());

    // Local repo precedes official repo in plan_search_dirs (shadowing works).
    let dirs = plan_search_dirs(&cfg);
    assert_eq!(dirs, vec![local_dir.clone(), official_dir.clone()]);
    let index = PlanIndex::discover(&dirs).unwrap();
    assert_eq!(
        index.path_for("hello").unwrap().unwrap(),
        local_dir.join("plans/hello/plan.toml")
    );

    // 3. Second sync with no upstream changes is up-to-date.
    let second = execute_sync(SyncOptions::default(), &cfg).await.unwrap();
    assert_eq!(second.repos[1].status, SyncStatus::UpToDate);
    assert_eq!(second.repos[1].commit, first.repos[1].commit);

    // 4. Push a new commit upstream, dry-run reports WouldUpdate without changing disk.
    write_plan(&seed, "hello", "2.0.0");
    write_plan(&seed, "world", "1.0.0");
    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "bump hello 2.0.0 and add world"]);
    run_git(&seed, &["push", "origin", "main"]);

    let dry_update = execute_sync(
        SyncOptions {
            repos: vec!["official".into()],
            dry_run: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(dry_update.repos.len(), 1);
    assert_eq!(dry_update.repos[0].status, SyncStatus::WouldUpdate);
    assert!(!official_dir.join("plans/world/plan.toml").exists());

    // 5. Real update brings in new files and updates existing ones.
    let updated = execute_sync(
        SyncOptions {
            repos: vec!["official".into()],
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(updated.repos[0].status, SyncStatus::Updated);
    assert_ne!(updated.repos[0].previous_commit, updated.repos[0].commit);
    assert!(official_dir.join("plans/world/plan.toml").is_file());
    let content = std::fs::read_to_string(official_dir.join("plans/hello/plan.toml")).unwrap();
    assert!(content.contains("2.0.0"), "{content}");
}

#[tokio::test]
async fn sync_protects_dirty_worktree_and_allows_force_reset() {
    let tmp = TempDir::new().unwrap();
    let (bare, _seed) = create_upstream_repo(tmp.path());
    let official_dir = tmp.path().join("official");

    let cfg = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official".into(),
            path: official_dir.clone(),
            sync: Some(RepoSyncConfig {
                kind: RepoSyncKind::Git,
                url: bare.to_str().unwrap().to_string(),
                git_ref: "main".into(),
                depth: 1,
            }),
        }],
    );

    execute_sync(SyncOptions::default(), &cfg).await.unwrap();

    // Introduce both a tracked edit and an untracked file.
    std::fs::write(official_dir.join("plans/hello/plan.toml"), "dirty = true\n").unwrap();
    std::fs::write(official_dir.join("untracked.txt"), "stray").unwrap();

    // Default sync refuses to overwrite local modifications.
    let err = execute_sync(SyncOptions::default(), &cfg)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("local uncommitted modifications"), "{err}");

    // `--force` resets the managed repository cleanly.
    execute_sync(
        SyncOptions {
            force: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap();
    assert!(!official_dir.join("untracked.txt").exists());
    let restored = std::fs::read_to_string(official_dir.join("plans/hello/plan.toml")).unwrap();
    assert!(restored.contains("1.0.0"), "{restored}");
}

#[tokio::test]
async fn sync_refuses_non_empty_non_git_directory_even_with_force() {
    let tmp = TempDir::new().unwrap();
    let (bare, _seed) = create_upstream_repo(tmp.path());
    let unmanaged = tmp.path().join("unmanaged");
    std::fs::create_dir_all(&unmanaged).unwrap();
    std::fs::write(unmanaged.join("important.txt"), "do not delete").unwrap();

    let cfg = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official".into(),
            path: unmanaged.clone(),
            sync: Some(RepoSyncConfig {
                kind: RepoSyncKind::Git,
                url: bare.to_str().unwrap().to_string(),
                git_ref: "main".into(),
                depth: 1,
            }),
        }],
    );

    let err = execute_sync(
        SyncOptions {
            force: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("not a git repository"), "{err}");
    assert_eq!(
        std::fs::read_to_string(unmanaged.join("important.txt")).unwrap(),
        "do not delete"
    );
}

#[tokio::test]
async fn sync_rejects_unknown_repo_name() {
    let tmp = TempDir::new().unwrap();
    let cfg = make_config(tmp.path(), vec![]);
    let err = execute_sync(
        SyncOptions {
            repos: vec!["missing".into()],
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("unknown repository 'missing'"), "{err}");
}

#[tokio::test]
async fn sync_detects_local_commit_drift_and_allows_force_reset() {
    let tmp = TempDir::new().unwrap();
    let (bare, _seed) = create_upstream_repo(tmp.path());
    let official_dir = tmp.path().join("official");

    let cfg = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official".into(),
            path: official_dir.clone(),
            sync: Some(RepoSyncConfig {
                kind: RepoSyncKind::Git,
                url: bare.to_str().unwrap().to_string(),
                git_ref: "main".into(),
                depth: 1,
            }),
        }],
    );

    let initial = execute_sync(SyncOptions::default(), &cfg).await.unwrap();

    // User creates a local commit inside the managed repository.
    write_plan(&official_dir, "local-hack", "0.1.0");
    run_git(&official_dir, &["add", "."]);
    run_git(&official_dir, &["commit", "-m", "local experiment"]);

    let err = execute_sync(SyncOptions::default(), &cfg)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("differs from last synced commit"), "{err}");

    let reset = execute_sync(
        SyncOptions {
            force: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(reset.repos[0].status, SyncStatus::Updated);
    assert_eq!(reset.repos[0].commit, initial.repos[0].commit);
    assert!(!official_dir.join("plans/local-hack/plan.toml").exists());
}

#[tokio::test]
async fn sync_recovers_automatically_from_interrupted_checkout() {
    let tmp = TempDir::new().unwrap();
    let (bare, _seed) = create_upstream_repo(tmp.path());
    let official_dir = tmp.path().join("official");

    let cfg = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official".into(),
            path: official_dir.clone(),
            sync: Some(RepoSyncConfig {
                kind: RepoSyncKind::Git,
                url: bare.to_str().unwrap().to_string(),
                git_ref: "main".into(),
                depth: 1,
            }),
        }],
    );

    execute_sync(SyncOptions::default(), &cfg).await.unwrap();

    // Simulate a crash mid-checkout: journal exists and worktree was wiped.
    std::fs::write(
        official_dir.join(".git/wright-sync-in-progress"),
        "deadbeef",
    )
    .unwrap();
    std::fs::remove_dir_all(official_dir.join("plans")).unwrap();

    // Next sync heals automatically without requiring `--force`.
    let healed = execute_sync(SyncOptions::default(), &cfg).await.unwrap();
    assert_eq!(healed.repos[0].status, SyncStatus::Updated);
    assert!(official_dir.join("plans/hello/plan.toml").is_file());
    assert!(!official_dir.join(".git/wright-sync-in-progress").exists());
}

#[tokio::test]
async fn sync_removes_deleted_upstream_files_and_tracks_exec_and_symlinks() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(tmp.path());

    // Add an executable script and a symlink in commit 2.
    let script = seed.join("helper.sh");
    std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("helper.sh", seed.join("helper-link")).unwrap();
    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "add script and symlink"]);
    run_git(&seed, &["push", "origin", "main"]);

    let official_dir = tmp.path().join("official");
    let cfg = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official".into(),
            path: official_dir.clone(),
            sync: Some(RepoSyncConfig {
                kind: RepoSyncKind::Git,
                url: bare.to_str().unwrap().to_string(),
                git_ref: "main".into(),
                depth: 1,
            }),
        }],
    );

    execute_sync(SyncOptions::default(), &cfg).await.unwrap();
    let mode = std::fs::metadata(official_dir.join("helper.sh"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "executable bit should be preserved");
    assert_eq!(
        std::fs::read_link(official_dir.join("helper-link")).unwrap(),
        std::path::PathBuf::from("helper.sh")
    );

    // Delete helper.sh and helper-link upstream and sync again.
    run_git(&seed, &["rm", "helper.sh", "helper-link"]);
    run_git(&seed, &["commit", "-m", "remove helper"]);
    run_git(&seed, &["push", "origin", "main"]);

    let updated = execute_sync(SyncOptions::default(), &cfg).await.unwrap();
    assert_eq!(updated.repos[0].status, SyncStatus::Updated);
    assert!(!official_dir.join("helper.sh").exists());
    assert!(!official_dir.join("helper-link").exists());
}

#[test]
fn cli_binary_sync_json_and_lint_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let (bare, _seed) = create_upstream_repo(tmp.path());
    let local_dir = tmp.path().join("local");
    let official_dir = tmp.path().join("official");
    let logs_dir = tmp.path().join("logs");
    let db_path = tmp.path().join("wright.db");
    write_plan(&local_dir, "local-only", "1.0.0");

    let config_path = tmp.path().join("wright.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"[general]
db_path = "{db}"
logs_dir = "{logs}"

[[repos]]
name = "local"
path = "{local}"

[[repos]]
name = "official"
path = "{official}"
[repos.sync]
type = "git"
url = "{url}"
ref = "main"
depth = 1
"#,
            db = db_path.display(),
            logs = logs_dir.display(),
            local = local_dir.display(),
            official = official_dir.display(),
            url = bare.display(),
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_wright");
    let out = Command::new(bin)
        .args(["--config", config_path.to_str().unwrap(), "sync", "--json"])
        .output()
        .expect("wright binary should run");
    assert!(
        out.status.success(),
        "wright sync --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON report on stdout");
    assert_eq!(report["dry_run"], false);
    assert_eq!(report["repos"][0]["name"], "local");
    assert_eq!(report["repos"][0]["status"], "skipped-local");
    assert_eq!(report["repos"][1]["name"], "official");
    assert_eq!(report["repos"][1]["status"], "cloned");

    // Verify no stray lock file was created in the user's parent directory.
    assert!(!tmp.path().join(".wright-sync-official.lock").exists());

    // `wright lint` seamlessly discovers plans from both `[[repos]]` entries.
    let lint = Command::new(bin)
        .args(["--config", config_path.to_str().unwrap(), "lint"])
        .output()
        .expect("wright lint should run");
    assert!(
        lint.status.success(),
        "wright lint failed: {}",
        String::from_utf8_lossy(&lint.stderr)
    );
}
