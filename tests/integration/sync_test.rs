use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use wright::config::{GlobalConfig, RepoConfig, RepoSyncConfig};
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

pub(super) fn create_upstream_repo(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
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
                    url: bare.to_str().unwrap().to_string(),
                    ..Default::default()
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
    assert_eq!(
        dry.repos[1].commit.as_ref().unwrap(),
        &run_git(&seed, &["rev-parse", "HEAD"])
    );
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

    let cfg = managed_config(tmp.path(), &bare);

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
                url: bare.to_str().unwrap().to_string(),
                ..Default::default()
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

    let cfg = managed_config(tmp.path(), &bare);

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

    let cfg = managed_config(tmp.path(), &bare);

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
    let cfg = managed_config(tmp.path(), &bare);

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
    let (bare, seed) = create_upstream_repo(tmp.path());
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
    let sync = |flags: &[&str], success: bool| {
        let output = Command::new(bin)
            .args([
                "--config",
                config_path.to_str().unwrap(),
                "sync",
                "--json",
                "official",
            ])
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("one JSON document")
    };
    assert!(
        sync(&["--rollback"], false)["error"]
            .as_str()
            .unwrap()
            .contains("no previous")
    );
    write_plan(&seed, "hello", "2.0.0");
    let next = push_changes(&seed);
    let preview = sync(&["-n"], true);
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["repos"][0]["commit"], next);
    assert_eq!(sync(&[], true)["repos"][0]["status"], "updated");
    std::fs::rename(&bare, tmp.path().join("offline.git")).unwrap();
    assert_eq!(
        sync(&["--rollback", "-n"], true)["repos"][0]["status"],
        "would-roll-back"
    );
    assert_eq!(run_git(&official_dir, &["rev-parse", "HEAD"]), next);
    assert_eq!(
        sync(&["--rollback"], true)["repos"][0]["status"],
        "rolled-back"
    );
    assert_eq!(
        run_git(&official_dir, &["rev-parse", "HEAD"]),
        report["repos"][1]["commit"]
    );
    assert!(!db_path.exists());
}

fn managed_config(tmp: &Path, bare: &Path) -> GlobalConfig {
    make_config(
        tmp,
        vec![RepoConfig {
            name: "official".into(),
            path: tmp.join("official"),
            sync: Some(RepoSyncConfig {
                url: bare.to_str().unwrap().to_string(),
                ..Default::default()
            }),
        }],
    )
}

fn push_changes(seed: &Path) -> String {
    run_git(seed, &["add", "."]);
    run_git(seed, &["commit", "-m", "change plans"]);
    run_git(seed, &["push", "origin", "main"]);
    run_git(seed, &["rev-parse", "HEAD"])
}

fn rollback(dry_run: bool) -> SyncOptions {
    SyncOptions {
        repos: vec!["official".into()],
        rollback: true,
        dry_run,
        ..Default::default()
    }
}

#[tokio::test]
async fn sync_rejects_invalid_candidates_before_any_checkout_changes() {
    let temp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(temp.path());
    let mut cfg = managed_config(temp.path(), &bare);
    let active = cfg.repos[0].path.clone();
    let original = execute_sync(Default::default(), &cfg)
        .await
        .unwrap()
        .repos
        .remove(0)
        .commit
        .unwrap();
    let state = active.join(".git/wright-sync-state.json");
    let original_state = std::fs::read(&state).unwrap();
    write_plan(&seed, "hello", "2.0.0");
    push_changes(&seed);

    let second = temp.path().join("other");
    let (bad, bad_seed) = create_upstream_repo(&second);
    std::fs::write(bad_seed.join("plans/hello/plan.toml"), "invalid = [").unwrap();
    push_changes(&bad_seed);
    let mut other = managed_config(&second, &bad).repos.remove(0);
    other.name = "broken".into();
    cfg.repos.push(other);
    for dry_run in [true, false] {
        let error = execute_sync(
            SyncOptions {
                dry_run,
                ..Default::default()
            },
            &cfg,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("candidate lint failed"),
            "{error}"
        );
        assert_eq!(run_git(&active, &["rev-parse", "HEAD"]), original);
        assert_eq!(std::fs::read(&state).unwrap(), original_state);
        assert!(!cfg.repos[1].path.exists());
    }
    // Invalid updates to an existing checkout are rejected even with --force.
    cfg.repos.pop();
    std::fs::write(seed.join("plans/hello/plan.toml"), "name = 'hello'\n").unwrap();
    push_changes(&seed);
    let error = execute_sync(
        SyncOptions {
            force: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("candidate lint failed"),
        "{error}"
    );
    assert_eq!(run_git(&active, &["rev-parse", "HEAD"]), original);
    assert_eq!(std::fs::read(&state).unwrap(), original_state);
    assert!(!cfg.general.db_path.exists());
}

#[tokio::test]
async fn sync_rollback_is_offline_validated_and_reversible() {
    let temp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(temp.path());
    let cfg = managed_config(temp.path(), &bare);
    let active = &cfg.repos[0].path;
    execute_sync(Default::default(), &cfg).await.unwrap();
    assert!(
        execute_sync(rollback(false), &cfg)
            .await
            .unwrap_err()
            .to_string()
            .contains("no previous")
    );
    write_plan(&seed, "hello", "2.0.0");
    let previous = push_changes(&seed);
    execute_sync(Default::default(), &cfg).await.unwrap();
    write_plan(&seed, "hello", "3.0.0");
    let latest = push_changes(&seed);
    execute_sync(Default::default(), &cfg).await.unwrap();
    execute_sync(Default::default(), &cfg).await.unwrap();
    std::fs::rename(&bare, temp.path().join("offline.git")).unwrap();
    let preview = execute_sync(rollback(true), &cfg).await.unwrap();
    assert_eq!(preview.repos[0].status, SyncStatus::WouldRollBack);
    assert_eq!(preview.repos[0].commit.as_ref().unwrap(), &previous);
    assert_eq!(run_git(active, &["rev-parse", "HEAD"]), latest);
    std::fs::write(active.join("untracked"), "keep").unwrap();
    assert!(execute_sync(rollback(false), &cfg).await.is_err());
    assert_eq!(std::fs::read(active.join("untracked")).unwrap(), b"keep");
    std::fs::remove_file(active.join("untracked")).unwrap();
    let report = execute_sync(rollback(false), &cfg).await.unwrap();
    assert_eq!(report.repos[0].status, SyncStatus::RolledBack);
    assert_eq!(run_git(active, &["rev-parse", "HEAD"]), previous);
    assert!(
        std::fs::read_to_string(active.join("plans/hello/plan.toml"))
            .unwrap()
            .contains("2.0.0")
    );
    execute_sync(rollback(false), &cfg).await.unwrap();
    assert_eq!(run_git(active, &["rev-parse", "HEAD"]), latest);
    run_git(
        active,
        &["update-ref", "refs/wright-rollback/previous", &latest],
    );
    assert!(
        execute_sync(rollback(false), &cfg)
            .await
            .unwrap_err()
            .to_string()
            .contains("rollback reference differs")
    );
    assert_eq!(run_git(active, &["rev-parse", "HEAD"]), latest);
}

#[tokio::test]
async fn sync_protects_index_metadata_and_untracked_files_during_recovery() {
    let temp = TempDir::new().unwrap();
    let (bare, _seed) = create_upstream_repo(temp.path());
    let cfg = managed_config(temp.path(), &bare);
    let active = &cfg.repos[0].path;
    execute_sync(Default::default(), &cfg).await.unwrap();
    write_plan(active, "hello", "2.0.0");
    run_git(active, &["add", "."]);
    write_plan(active, "hello", "1.0.0");
    assert!(
        execute_sync(Default::default(), &cfg)
            .await
            .unwrap_err()
            .to_string()
            .contains("staged changes")
    );
    run_git(active, &["reset", "HEAD"]);
    std::fs::write(active.join(".git/wright-sync-in-progress"), "deadbeef").unwrap();
    std::fs::write(active.join("untracked"), "keep").unwrap();
    assert!(execute_sync(Default::default(), &cfg).await.is_err());
    assert_eq!(std::fs::read(active.join("untracked")).unwrap(), b"keep");
    std::fs::remove_file(active.join("untracked")).unwrap();
    std::os::unix::fs::symlink(&bare, active.join(".git/external")).unwrap();
    assert!(
        execute_sync(Default::default(), &cfg)
            .await
            .unwrap_err()
            .to_string()
            .contains("metadata link")
    );
    assert!(active.join(".git/external").is_symlink());
}

#[tokio::test]
async fn sync_rejects_nested_paths_and_preserves_repository_access() {
    use std::os::unix::fs::PermissionsExt;
    let temp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(temp.path());
    let parent = temp.path().join("public");
    std::fs::create_dir(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = managed_config(&parent, &bare);
    let active = cfg.repos[0].path.clone();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(&parent, &alias).unwrap();
    cfg.repos.push(RepoConfig {
        name: "local".into(),
        path: alias.join("official/local"),
        sync: None,
    });
    assert!(
        execute_sync(Default::default(), &cfg)
            .await
            .unwrap_err()
            .to_string()
            .contains("overlap")
    );
    assert!(!active.exists());
    cfg.repos.pop();
    execute_sync(Default::default(), &cfg).await.unwrap();
    assert_eq!(
        active.metadata().unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(
        active.join(".git").metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    std::fs::set_permissions(&active, std::fs::Permissions::from_mode(0o750)).unwrap();
    write_plan(&seed, "hello", "2.0.0");
    push_changes(&seed);
    execute_sync(Default::default(), &cfg).await.unwrap();
    assert_eq!(
        active.metadata().unwrap().permissions().mode() & 0o777,
        0o750
    );
}

#[tokio::test]
async fn sync_cannot_force_overwrite_an_unmanaged_checkout() {
    let temp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(temp.path());
    let mut cfg = managed_config(temp.path(), &bare);
    cfg.repos[0].path = seed.clone();
    std::fs::write(seed.join("work"), "precious").unwrap();
    let error = execute_sync(
        SyncOptions {
            force: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("local uncommitted modifications"),
        "{error}"
    );
    assert_eq!(std::fs::read(seed.join("work")).unwrap(), b"precious");
    assert!(!seed.join(".git/wright-sync-state.json").exists());
}

#[tokio::test]
async fn sync_proves_fast_forward_before_adopting_an_existing_checkout() {
    let temp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(temp.path());
    let mut cfg = managed_config(temp.path(), &bare);
    let path = cfg.repos[0].path.clone();
    run_git(
        temp.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            bare.to_str().unwrap(),
            "official",
        ],
    );
    let initial = run_git(&path, &["rev-parse", "HEAD"]);
    write_plan(&seed, "hello", "1.1.0");
    push_changes(&seed);
    write_plan(&seed, "hello", "1.2.0");
    let target = push_changes(&seed);

    // The release profile pins a commit at depth one. The first sync must
    // still verify ancestry across every intermediate commit.
    cfg.repos[0].sync.as_mut().unwrap().git_ref = target.clone();
    execute_sync(SyncOptions::default(), &cfg).await.unwrap();
    assert_eq!(run_git(&path, &["rev-parse", "HEAD"]), target);
    execute_sync(
        SyncOptions {
            rollback: true,
            repos: vec!["official".into()],
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap();
    assert_eq!(run_git(&path, &["rev-parse", "HEAD"]), initial);
}

#[tokio::test]
async fn sync_refuses_to_adopt_divergent_history_even_with_force() {
    let temp = TempDir::new().unwrap();
    let (bare, seed) = create_upstream_repo(temp.path());
    let mut cfg = managed_config(temp.path(), &bare);
    cfg.repos[0].path = seed.clone();
    write_plan(&seed, "private", "1.0.0");
    run_git(&seed, &["add", "."]);
    run_git(&seed, &["commit", "-m", "local work"]);
    let head = run_git(&seed, &["rev-parse", "HEAD"]);
    let error = execute_sync(
        SyncOptions {
            force: true,
            ..Default::default()
        },
        &cfg,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not a fast-forward"), "{error}");
    assert_eq!(run_git(&seed, &["rev-parse", "HEAD"]), head);
    assert!(!seed.join(".git/wright-sync-state.json").exists());
}

#[test]
fn sync_pinned_fetch_fallback_preserves_local_branches_and_tags() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let (bare, seed) = create_upstream_repo(root);
    run_git(
        root,
        &["clone", "-q", "--no-local", "upstream.git", "official"],
    );
    let path = root.join("official");
    run_git(&path, &["checkout", "-b", "topic"]);
    run_git(&path, &["commit", "--allow-empty", "-m", "unpublished"]);
    run_git(&path, &["update-ref", "refs/tags/localtest", "HEAD"]);
    run_git(&path, &["checkout", "--detach", "main"]);
    let refs = || run_git(&path, &["show-ref", "--heads", "--tags"]);
    let before = refs();

    // Pin a non-tip commit. The remote also has a branch and tag with
    // the same names as the only local references to unpublished work.
    write_plan(&seed, "hello", "1.1.0");
    let target = push_changes(&seed);
    write_plan(&seed, "hello", "1.2.0");
    push_changes(&seed);
    run_git(&bare, &["branch", "topic"]);
    run_git(&bare, &["update-ref", "refs/tags/localtest", "HEAD"]);

    // Simulate a server refusing the direct SHA fetch. Only the Wright
    // subprocess sees this wrapper. The retry uses the real Git server.
    let wrapper = root.join("git-upload-pack");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
if [ ! -f "$HOME/refused" ]; then
    touch "$HOME/refused"
    exit 1
fi
exec git upload-pack "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = root.join("wright.toml");
    let base = root.display();
    std::fs::write(
        &config,
        format!(
            r#"[general]
db_path = "{base}/wright.db"
logs_dir = "{base}/logs"
[[repos]]
name = "official"
path = "{base}/official"
[repos.sync]
url = "{base}/upstream.git"
ref = "{target}"
depth = 1
"#
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_wright"))
        .env_clear()
        .env("PATH", format!("{base}:{}", std::env::var("PATH").unwrap()))
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("--config")
        .arg(config)
        .args(["sync", "official"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(root.join("refused").exists());
    assert_eq!(run_git(&path, &["rev-parse", "HEAD"]), target);
    assert_eq!(refs(), before);
}

#[test]
fn sync_transport_policy_rejects_plaintext_by_default_and_enforces_require_https() {
    let tmp = tempfile::tempdir().unwrap();
    let check = |sync: RepoSyncConfig| {
        make_config(
            tmp.path(),
            vec![RepoConfig {
                name: "official".into(),
                path: tmp.path().join("official"),
                sync: Some(sync),
            }],
        )
        .validate_repos()
    };

    // Plaintext http:// and git:// rejected by default
    for bad in [
        "http://mirror.example.invalid/repo.git",
        "git://mirror.example.invalid/repo.git",
    ] {
        assert!(
            check(RepoSyncConfig {
                url: bad.into(),
                ..Default::default()
            })
            .is_err(),
            "expected plaintext rejection for {bad}"
        );
        // Explicit opt-in allows plaintext
        assert!(
            check(RepoSyncConfig {
                url: bad.into(),
                allow_insecure_transport: true,
                ..Default::default()
            })
            .is_ok()
        );
    }

    // require_https rejects everything except https://
    for non_https in [
        "ssh://git@example.invalid/repo.git",
        "file:///tmp/repo.git",
        "/tmp/local-repo",
        "http://example.invalid/repo.git",
    ] {
        assert!(
            check(RepoSyncConfig {
                url: non_https.into(),
                require_https: true,
                ..Default::default()
            })
            .is_err(),
            "expected require_https rejection for {non_https}"
        );
    }
    assert!(
        check(RepoSyncConfig {
            url: "https://example.invalid/repo.git".into(),
            require_https: true,
            ..Default::default()
        })
        .is_ok()
    );

    // verify_signatures without signers fails closed
    assert!(
        check(RepoSyncConfig {
            url: "https://example.invalid/repo.git".into(),
            verify_signatures: true,
            ..Default::default()
        })
        .is_err()
    );
}

#[tokio::test]
async fn sync_verifies_real_git_sshsig_commits_and_enforces_fast_forward() {
    // Requires ssh-keygen + git 2.34+ with gpg.format=ssh support.
    let tmp = tempfile::tempdir().unwrap();
    let key1 = tmp.path().join("maintainer1");
    let key2 = tmp.path().join("maintainer2");
    for k in [&key1, &key2] {
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(k)
            .status()
            .expect("ssh-keygen must be available");
        assert!(status.success());
    }
    let pub1 = fs::read_to_string(key1.with_extension("pub"))
        .unwrap()
        .trim()
        .to_string();
    let pub2 = fs::read_to_string(key2.with_extension("pub"))
        .unwrap()
        .trim()
        .to_string();
    let signers_file = tmp.path().join("allowed_signers");
    fs::write(
        &signers_file,
        format!("# Official maintainers\nmaintainer@example.invalid {pub1}\n"),
    )
    .unwrap();

    let (bare, seed) = create_upstream_repo(tmp.path());
    let dest = tmp.path().join("official");

    // 1. Explicitly unsigned commit is rejected when verify_signatures / allowed_signers is set.
    fs::write(seed.join("plans/hello/note"), "unsigned").unwrap();
    run_git(&seed, &["add", "."]);
    run_git(
        &seed,
        &[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "unsigned commit",
        ],
    );
    run_git(&seed, &["push", "origin", "main"]);
    let cfg_signed = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official".into(),
            path: dest.clone(),
            sync: Some(RepoSyncConfig {
                url: bare.to_str().unwrap().to_string(),
                verify_signatures: true,
                allowed_signers_file: Some(signers_file.clone()),
                require_fast_forward: true,
                ..Default::default()
            }),
        }],
    );
    let err = execute_sync(SyncOptions::default(), &cfg_signed)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("unsigned"),
        "unexpected error: {err}"
    );
    assert!(!dest.exists());

    // 2. Commit signed by unauthorized key2 is rejected.
    fs::write(seed.join("plans/hello/note"), "by key2").unwrap();
    run_git(&seed, &["add", "."]);
    run_git(
        &seed,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={}", key2.display()),
            "commit",
            "-S",
            "-m",
            "signed by unauthorized key",
        ],
    );
    run_git(&seed, &["push", "origin", "main"]);
    let err = execute_sync(SyncOptions::default(), &cfg_signed)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("authorized"),
        "unexpected error: {err}"
    );
    assert!(!dest.exists());

    // 3. Commit signed by authorized key1 succeeds!
    fs::write(seed.join("plans/hello/note"), "by key1 v1").unwrap();
    run_git(&seed, &["add", "."]);
    run_git(
        &seed,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={}", key1.display()),
            "commit",
            "-S",
            "-m",
            "signed by maintainer1 v1",
        ],
    );
    run_git(&seed, &["push", "origin", "main"]);
    let commit_v1 = run_git(&seed, &["rev-parse", "HEAD"]);
    let report = execute_sync(SyncOptions::default(), &cfg_signed)
        .await
        .unwrap();
    assert_eq!(report.repos[0].status, SyncStatus::Cloned);
    assert_eq!(report.repos[0].commit.as_deref(), Some(commit_v1.as_str()));

    // 4. Fast-forward signed commit v2 succeeds.
    fs::write(seed.join("plans/hello/note"), "by key1 v2").unwrap();
    run_git(&seed, &["add", "."]);
    run_git(
        &seed,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={}", key1.display()),
            "commit",
            "-S",
            "-m",
            "signed by maintainer1 v2",
        ],
    );
    run_git(&seed, &["push", "origin", "main"]);
    let commit_v2 = run_git(&seed, &["rev-parse", "HEAD"]);
    let report = execute_sync(SyncOptions::default(), &cfg_signed)
        .await
        .unwrap();
    assert_eq!(report.repos[0].status, SyncStatus::Updated);
    assert_eq!(report.repos[0].commit.as_deref(), Some(commit_v2.as_str()));

    // 5. Force-pushing upstream back to signed v1 (remote rollback!) is REJECTED by require_fast_forward!
    run_git(&seed, &["reset", "--hard", &commit_v1]);
    run_git(&seed, &["push", "--force", "origin", "main"]);
    let err = execute_sync(SyncOptions::default(), &cfg_signed)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not a fast-forward"),
        "expected rollback rejection, got: {err}"
    );
    assert_eq!(run_git(&dest, &["rev-parse", "HEAD"]), commit_v2);

    // 6. Inline allowed_signers also works directly.
    let cfg_inline = make_config(
        tmp.path(),
        vec![RepoConfig {
            name: "official2".into(),
            path: tmp.path().join("official2"),
            sync: Some(RepoSyncConfig {
                url: bare.to_str().unwrap().to_string(),
                allowed_signers: vec![pub1, pub2],
                ..Default::default()
            }),
        }],
    );
    let report = execute_sync(SyncOptions::default(), &cfg_inline)
        .await
        .unwrap();
    assert_eq!(report.repos[0].status, SyncStatus::Cloned);
}
