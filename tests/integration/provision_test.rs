use std::fs;
use std::path::PathBuf;
use std::process::Command;

use wright::config::GlobalConfig;
use wright::database::InstalledDb;
use wright::operations::provision::{self, ProvisionRequest, ProvisionSource};

// ── Fixtures ─────────────────────────────────────────────────────────

/// Minimal plan content for a shell-only plan (no compiler required).
fn simple_plan_toml(name: &str) -> String {
    format!(
        r#"
name = "{name}"
version = "1.0.0"
release = 1
description = "simple test plan"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 /dev/null ${{STAGING_DIR}}/usr/share/{name}"
"#
    )
}

#[derive(Default)]
struct FolioOpts<'a> {
    assumes: &'a [(&'a str, &'a str)],
    hooks: &'a [&'a str],
}

fn folio_content(name: &str, version: &str, plans: &[&str], opts: &FolioOpts) -> String {
    let mut out = format!(
        r#"[folio]
name = "{name}"
version = "{version}"
description = "test folio"

plans = [{}]
"#,
        plans
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(", "),
    );

    for (an, av) in opts.assumes {
        out.push_str(&format!(
            "\n[[provide]]\nname = \"{an}\"\nversion = \"{av}\"\n"
        ));
    }
    for script in opts.hooks {
        out.push_str(&format!(
            "\n[[hook]]\nstage = \"post-provision\"\nscript = \"{script}\"\n"
        ));
    }
    out
}

fn write_plan(plans_dir: &std::path::Path, name: &str) {
    let dir = plans_dir.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("plan.toml"), simple_plan_toml(name)).unwrap();
}

fn test_config(temp: &std::path::Path) -> GlobalConfig {
    let plans = temp.join("plans");
    let folios = plans.join("folios");
    let parts = temp.join("parts");
    let store = temp.join("store");
    let sources = temp.join("sources");
    let db_path = temp.join("wright.db");
    let logs = temp.join("logs");
    let forge = temp.join("forge");

    for d in [&plans, &folios, &parts, &store, &sources, &logs, &forge] {
        fs::create_dir_all(d).unwrap();
    }

    let mut config = GlobalConfig::default();
    config.general.plans_dir = plans;
    config.general.packages_dir = parts;
    config.general.store_dir = store;
    config.general.source_dir = sources;
    config.general.db_path = db_path;
    config.general.logs_dir = logs;
    config.build.work_dir = forge;
    config.build.default_isolation = "none".to_string();
    config
}

fn folio_req(path: PathBuf, dry_run: bool, force: bool) -> ProvisionRequest {
    ProvisionRequest {
        source: ProvisionSource::Folio(path),
        dry_run,
        json: false,
        force,
        fresh: false,
        no_cache: false,
        allow_directory: true,
        allow_nonempty: true,
        min_free_mib: 0,
        exact: false,
        prune: false,
        package_sets: Vec::new(),
        no_build: false,
        sysroot: None,
        cross_sysroot: false,
    }
}

/// Folios directory of the test plan repository.
fn folios_of(config: &GlobalConfig) -> PathBuf {
    config.general.plans_dir.join("folios")
}

fn targets_req(
    plans_dir: Option<PathBuf>,
    targets: Vec<String>,
    dry_run: bool,
    force: bool,
) -> ProvisionRequest {
    ProvisionRequest {
        source: ProvisionSource::Targets {
            plans_dirs: plans_dir.into_iter().collect(),
            isolated_plans: false,
            targets,
        },
        dry_run,
        json: false,
        force,
        fresh: false,
        no_cache: false,
        allow_directory: true,
        allow_nonempty: true,
        min_free_mib: 0,
        exact: false,
        prune: false,
        package_sets: Vec::new(),
        no_build: false,
        sysroot: None,
        cross_sysroot: false,
    }
}

// ── Tests ────────────────────────────────────────────────────────────

#[tokio::test]
async fn refuses_root_slash() {
    let config = GlobalConfig::default();
    let db_path = PathBuf::from("/tmp/wright-launch-test-does-not-exist.db");
    let root_dir = PathBuf::from("/");

    let err = provision::execute_provision(
        targets_req(None, vec!["x".into()], false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("refuses to fill `/`"), "{err}");
}

#[tokio::test]
async fn dry_run_has_no_side_effects() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-a");
    write_plan(&config.general.plans_dir, "simple-b");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content(
            "test",
            "1",
            &["simple-a", "simple-b"],
            &FolioOpts::default(),
        ),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path, true, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    // Dry-run must not touch the target.
    assert!(
        !root_dir.exists(),
        "dry-run must not create the target root"
    );
    assert!(!db_path.exists(), "dry-run must not create the target db");
}

#[tokio::test]
async fn launches_folio() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-a");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content("test", "1", &["simple-a"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(root_dir.join("usr/share/simple-a").exists());
    assert!(
        root_dir
            .join("var/lib/wright/repo/plans/si/simple-a/plan.toml")
            .exists()
    );

    let cfg = fs::read_to_string(root_dir.join("etc/wright/config.toml")).unwrap();
    assert!(cfg.contains("plans_dir     = \"/var/lib/wright/repo\""));
    assert!(cfg.contains("store_dir     = \"/var/lib/wright/store\""));
    assert!(cfg.contains("source_dir    = \"/var/lib/wright/sources\""));

    assert!(
        root_dir
            .join("var/lib/wright/repo/folios/test.toml")
            .exists()
    );
}

#[tokio::test]
async fn no_cache_launch_purges_only_the_target_root() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-nc");

    // Host caches must survive a target-root cold launch.
    let host_source = config.general.source_dir.join("host-source.bin");
    let host_store = config.general.store_dir.join("host.part");
    fs::write(&host_source, b"host").unwrap();
    fs::write(&host_store, b"host").unwrap();

    let root_dir = temp.path().join("target");
    let target_source = root_dir.join("var/lib/wright/sources/seed.bin");
    let target_store = root_dir.join("var/lib/wright/store/seed.part");
    let target_parts = root_dir.join("var/lib/wright/packages/keepme.txt");
    for path in [&target_source, &target_store, &target_parts] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"seed").unwrap();
    }

    provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: Vec::new(),
                isolated_plans: false,
                targets: vec!["simple-nc".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: true,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: false,
            prune: false,
            package_sets: Vec::new(),
            no_build: false,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &temp.path().join("target-db.db"),
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(root_dir.join("usr/share/simple-nc").exists());
    assert!(!target_source.exists(), "target source cache is purged");
    assert!(!target_store.exists(), "target CAS is purged");
    assert!(target_parts.exists(), "target parts inventory survives");
    assert!(host_source.exists(), "host source cache is untouched");
    assert!(host_store.exists(), "host CAS is untouched");
}

#[tokio::test]
async fn launches_plans_mode() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-c");

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        targets_req(
            Some(config.general.plans_dir.clone()),
            vec!["simple-c".into()],
            false,
            false,
        ),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(root_dir.join("usr/share/simple-c").exists());
    assert!(
        root_dir
            .join("var/lib/wright/repo/plans/si/simple-c/plan.toml")
            .exists()
    );
}

#[tokio::test]
async fn resolves_folio_from_plan_repository() {
    // `@core` resolves from `<plans_dir>/folios/core.toml` (ADR-0067) and is
    // mirrored into the target repository.
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "plan-x");
    fs::write(
        folios_of(&config).join("core.toml"),
        folio_content("core", "1", &["plan-x"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        targets_req(None, vec!["@core".into()], false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(root_dir.join("usr/share/plan-x").exists());
    assert!(
        root_dir
            .join("var/lib/wright/repo/folios/core.toml")
            .exists()
    );
}

#[tokio::test]
async fn plans_override_repository_takes_folio_precedence() {
    // `--plans <DIR>` names a repository searched first: its folio shadows
    // the configured repository's folio of the same name.
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "plan-host");
    fs::write(
        folios_of(&config).join("core.toml"),
        folio_content("core", "1", &["plan-host"], &FolioOpts::default()),
    )
    .unwrap();

    let adhoc = temp.path().join("adhoc-repo");
    write_plan(&adhoc, "plan-y");
    fs::create_dir_all(adhoc.join("folios")).unwrap();
    fs::write(
        adhoc.join("folios/core.toml"),
        folio_content("core", "2", &["plan-y"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        targets_req(Some(adhoc), vec!["@core".into()], false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(root_dir.join("usr/share/plan-y").exists());
    assert!(!root_dir.join("usr/share/plan-host").exists());
    let mirrored =
        fs::read_to_string(root_dir.join("var/lib/wright/repo/folios/core.toml")).unwrap();
    assert!(mirrored.contains("plan-y"), "the winning folio is mirrored");
}

#[tokio::test]
async fn converges_on_rerun() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-d");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content("test", "1", &["simple-d"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path.clone(), false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(root_dir.join("usr/share/simple-d").exists());

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(root_dir.join("usr/share/simple-d").exists());
}

#[tokio::test]
async fn registers_provides() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-e");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content(
            "test",
            "1",
            &["simple-e"],
            &FolioOpts {
                assumes: &[("linux", "6.12.0"), ("bash", "5.2")],
                ..Default::default()
            },
        ),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    let db = InstalledDb::open(&db_path).await.unwrap();
    let linux = db.get_package("linux").await.unwrap().expect("linux part");
    assert_eq!(linux.origin, wright::database::Origin::External);
    assert_eq!(
        db.get_plan("linux").await.unwrap().unwrap().version,
        "6.12.0"
    );
    assert_eq!(db.get_plan("bash").await.unwrap().unwrap().version, "5.2");
}

#[tokio::test]
async fn runs_post_launch_hook() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-f");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content(
            "test",
            "1",
            &["simple-f"],
            &FolioOpts {
                hooks: &["mkdir -p $ROOT/var/service && ln -s /etc/sv/sshd $ROOT/var/service/sshd"],
                ..Default::default()
            },
        ),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    #[cfg(unix)]
    {
        let sshd = root_dir.join("var/service/sshd");
        assert!(std::fs::symlink_metadata(&sshd).is_ok());
        assert_eq!(
            std::fs::read_link(&sshd).unwrap().to_string_lossy(),
            "/etc/sv/sshd"
        );
    }
}

#[tokio::test]
async fn empty_targets_error() {
    let temp = tempfile::tempdir().unwrap();
    let config = GlobalConfig::default();
    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    let err = provision::execute_provision(
        targets_req(None, vec![], false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap_err();
    assert!(format!("{err}").contains("nothing to do"), "{err}");
}

#[tokio::test]
async fn launches_multiple_plans() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "p1");
    write_plan(&config.general.plans_dir, "p2");
    write_plan(&config.general.plans_dir, "p3");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content("test", "1", &["p1", "p2", "p3"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    for p in ["p1", "p2", "p3"] {
        assert!(root_dir.join(format!("usr/share/{p}")).exists());
    }
}

#[tokio::test]
async fn creates_target_skeleton() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "simple-g");

    let folio_path = temp.path().join("test.toml");
    fs::write(
        &folio_path,
        folio_content("test", "1", &["simple-g"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    for dir in [
        "var/lib/wright",
        "var/lib/wright/packages",
        "var/lib/wright/store",
        "var/lib/wright/staging",
        "var/lib/wright/locks",
        "var/lib/wright/repo",
        "var/lib/wright/sources",
        "var/log/wright",
        "var/tmp/wright",
        "etc/wright",
        "etc/wright/conf.d",
        "etc/wright/repos.d",
        "etc/wright/executors",
    ] {
        assert!(root_dir.join(dir).exists(), "missing skeleton dir: {dir}");
    }
}

#[tokio::test]
async fn concurrent_targets_dont_interfere() {
    let temp_a = tempfile::tempdir().unwrap();
    let temp_b = tempfile::tempdir().unwrap();

    let config_a = test_config(temp_a.path());
    let config_b = test_config(temp_b.path());

    write_plan(&config_a.general.plans_dir, "concurrent-a");
    write_plan(&config_b.general.plans_dir, "concurrent-b");

    let folio_a = temp_a.path().join("folio-a.toml");
    let folio_b = temp_b.path().join("folio-b.toml");
    fs::write(
        &folio_a,
        folio_content("fa", "1", &["concurrent-a"], &FolioOpts::default()),
    )
    .unwrap();
    fs::write(
        &folio_b,
        folio_content("fb", "1", &["concurrent-b"], &FolioOpts::default()),
    )
    .unwrap();

    let root_a = temp_a.path().join("target");
    let root_b = temp_b.path().join("target");
    let db_a = temp_a.path().join("target.db");
    let db_b = temp_b.path().join("target.db");

    let (res_a, res_b) = tokio::join!(
        provision::execute_provision(
            folio_req(folio_a, false, false),
            &config_a,
            &db_a,
            &root_a,
            0,
            false
        ),
        provision::execute_provision(
            folio_req(folio_b, false, false),
            &config_b,
            &db_b,
            &root_b,
            0,
            false
        ),
    );
    res_a.unwrap();
    res_b.unwrap();

    assert!(root_a.join("usr/share/concurrent-a").exists());
    assert!(root_b.join("usr/share/concurrent-b").exists());
    assert!(!root_a.join("usr/share/concurrent-b").exists());
    assert!(!root_b.join("usr/share/concurrent-a").exists());
}

#[tokio::test]
async fn incremental_convergence() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "incr-a");
    write_plan(&config.general.plans_dir, "incr-b");

    let folio_path = temp.path().join("folio.toml");
    fs::write(
        &folio_path,
        folio_content("incr", "1", &["incr-a"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target.db");

    provision::execute_provision(
        folio_req(folio_path.clone(), false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(root_dir.join("usr/share/incr-a").exists());
    assert!(!root_dir.join("usr/share/incr-b").exists());

    fs::write(
        &folio_path,
        folio_content("incr", "1", &["incr-a", "incr-b"], &FolioOpts::default()),
    )
    .unwrap();

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(root_dir.join("usr/share/incr-a").exists());
    assert!(root_dir.join("usr/share/incr-b").exists());
}

#[tokio::test]
async fn target_config_toml_loads_clean() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "cfg-plan");

    let folio_path = temp.path().join("folio.toml");
    fs::write(
        &folio_path,
        folio_content("cfg", "1", &["cfg-plan"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = root_dir.join("var/lib/wright/wright.db");

    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    let target_config = root_dir.join("etc/wright/config.toml");
    let loaded = GlobalConfig::load(Some(&target_config)).unwrap();
    assert_eq!(
        loaded.general.plans_dir,
        PathBuf::from("/var/lib/wright/repo")
    );
    assert_eq!(
        loaded.general.packages_dir,
        PathBuf::from("/var/lib/wright/packages")
    );
    assert_eq!(
        loaded.general.store_dir,
        PathBuf::from("/var/lib/wright/store")
    );
    assert_eq!(
        loaded.general.source_dir,
        PathBuf::from("/var/lib/wright/sources")
    );
    assert_eq!(
        loaded.general.db_path,
        PathBuf::from("/var/lib/wright/wright.db")
    );
    assert_eq!(
        loaded.general.ledger_dir,
        PathBuf::from("/var/lib/wright/ledger")
    );
    assert_eq!(loaded.build.work_dir, PathBuf::from("/var/tmp/wright/work"));
}

#[tokio::test]
async fn force_rebuild_succeeds() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    write_plan(&config.general.plans_dir, "force-plan");

    let folio_path = temp.path().join("folio.toml");
    fs::write(
        &folio_path,
        folio_content("force", "1", &["force-plan"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target.db");

    provision::execute_provision(
        folio_req(folio_path.clone(), false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(root_dir.join("usr/share/force-plan").exists());

    provision::execute_provision(
        folio_req(folio_path, false, true),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(root_dir.join("usr/share/force-plan").exists());
}

#[tokio::test]
async fn host_database_state_does_not_leak_into_launch_resolution() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "host-provided");

    // Simulate the trap: the host already satisfies the plan name. A target
    // launch must ignore that state and install into the empty target.
    let host_db = InstalledDb::open(&config.general.db_path).await.unwrap();
    host_db
        .provide_package("host-provided", "1.0.0")
        .await
        .unwrap();
    drop(host_db);

    let folio_path = temp.path().join("host-db.toml");
    fs::write(
        &folio_path,
        folio_content("host-db", "1", &["host-provided"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let target_db = temp.path().join("target-db.db");
    provision::execute_provision(
        folio_req(folio_path, false, false),
        &config,
        &target_db,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(
        root_dir.join("usr/share/host-provided").exists(),
        "target install must not be skipped because the host DB knows the name"
    );
}

#[test]
fn dry_run_through_cli_does_not_create_target_or_host_database() {
    let temp = tempfile::tempdir().unwrap();
    let plans = temp.path().join("plans");
    write_plan(&plans, "dry-plan");

    let parts = temp.path().join("parts");
    let store = temp.path().join("store");
    let sources = temp.path().join("sources");
    let logs = temp.path().join("logs");
    let forge = temp.path().join("forge");
    let executors = temp.path().join("executors");
    for dir in [&parts, &store, &sources, &logs, &forge, &executors] {
        fs::create_dir_all(dir).unwrap();
    }
    let host_db = temp.path().join("host.db");
    let config_path = temp.path().join("wright.toml");
    fs::write(
        &config_path,
        format!(
            r#"[general]
arch = "x86_64"
plans_dir = "{}"
packages_dir = "{}"
store_dir = "{}"
source_dir = "{}"
db_path = "{}"
logs_dir = "{}"
ledger_dir = "{}"
executors_dir = "{}"

[build]
work_dir = "{}"
default_isolation = "none"
"#,
            plans.display(),
            parts.display(),
            store.display(),
            sources.display(),
            host_db.display(),
            logs.display(),
            temp.path().join("ledger").display(),
            executors.display(),
            forge.display(),
        ),
    )
    .unwrap();

    let root = temp.path().join("target");
    let output = Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&config_path)
        .args(["provision", "--root"])
        .arg(&root)
        .args(["--plans"])
        .arg(&plans)
        .args(["--dry-run", "dry-plan"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.exists(), "dry-run must not create the target root");
    assert!(
        !host_db.exists(),
        "dry-run must not create the host database"
    );
}

#[tokio::test]
async fn post_launch_hooks_are_once_and_force_reruns_them() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "hook-plan");

    let folio_path = temp.path().join("hook.toml");
    fs::write(
        &folio_path,
        folio_content(
            "hook",
            "1",
            &["hook-plan"],
            &FolioOpts {
                hooks: &["echo run >> $ROOT/hook.log"],
                ..Default::default()
            },
        ),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");
    for force in [false, false, true] {
        provision::execute_provision(
            folio_req(folio_path.clone(), false, force),
            &config,
            &db_path,
            &root_dir,
            0,
            false,
        )
        .await
        .unwrap();
    }

    let lines = fs::read_to_string(root_dir.join("hook.log")).unwrap();
    assert_eq!(
        lines.lines().count(),
        2,
        "the hook runs once, is skipped on convergence, and runs again under --force"
    );
}

#[tokio::test]
async fn boot_contract_is_written_and_enforced() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "boot-plan");

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    let missing = temp.path().join("missing-boot.toml");
    fs::write(
        &missing,
        r#"[folio]
name = "missing"
version = "1"
plans = ["boot-plan"]

[boot]
kernel = "/boot/vmlinuz"
"#,
    )
    .unwrap();
    let error = provision::execute_provision(
        folio_req(missing, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap_err();
    assert!(
        format!("{error}").contains("boot contract is not satisfied"),
        "{error}"
    );

    let good = temp.path().join("good-boot.toml");
    fs::write(
        &good,
        r#"[folio]
name = "good"
version = "1"
plans = ["boot-plan"]

[boot]
kernel = "/boot/vmlinuz"
required_paths = ["/etc/fstab"]

[[hook]]
stage = "post-provision"
script = "mkdir -p $ROOT/boot && printf kernel > $ROOT/boot/vmlinuz && printf fstab > $ROOT/etc/fstab"
"#,
    )
    .unwrap();
    provision::execute_provision(
        folio_req(good, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(root_dir.join("etc/wright/boot.toml").is_file());
    let system_manifest = wright::package::system::SystemManifest::load(&root_dir)
        .unwrap()
        .unwrap();
    assert_eq!(system_manifest.name, "good");
    assert_eq!(system_manifest.plans[0].name, "boot-plan");

    let target_config = config.rooted_for_target(&root_dir);
    let db = wright::database::ReadOnlyDb::open_read_only(&db_path)
        .await
        .unwrap();
    wright::operations::doctor::execute_doctor(&db, &root_dir, &target_config)
        .await
        .unwrap();
}

#[tokio::test]
async fn non_mountpoint_target_requires_allow_directory() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "safety-plan");
    let folio_path = temp.path().join("safety.toml");
    fs::write(
        &folio_path,
        folio_content("safety", "1", &["safety-plan"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    fs::create_dir_all(&root_dir).unwrap();
    let db_path = temp.path().join("target-db.db");
    let mut request = folio_req(folio_path, false, false);
    request.allow_directory = false;
    request.min_free_mib = 0;
    let error = provision::execute_provision(request, &config, &db_path, &root_dir, 0, false)
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("not a mount point"), "{error}");
}

#[tokio::test]
async fn resolution_does_not_create_a_missing_database() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "resolve-only");
    assert!(!config.general.db_path.exists());

    let resolved = wright::resolve::resolve_build_set(
        &config,
        &config.general.db_path,
        vec!["resolve-only".to_string()],
        wright::resolve::ResolveOptions {
            match_policies: vec![wright::resolve::MatchPolicy::Outdated],
            include_targets: true,
            preserve_targets: false,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(resolved.names, vec!["resolve-only".to_string()]);
    assert!(
        !config.general.db_path.exists(),
        "resolution is read-only and must not create the registry"
    );
}

#[tokio::test]
async fn exact_and_prune_make_the_folio_closed_world() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "keep-a");
    write_plan(&config.general.plans_dir, "keep-b");

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");

    let first = temp.path().join("first.toml");
    fs::write(
        &first,
        folio_content(
            "first",
            "1",
            &["keep-a"],
            &FolioOpts {
                assumes: &[("stale-provide", "1")],
                ..Default::default()
            },
        ),
    )
    .unwrap();
    provision::execute_provision(
        folio_req(first, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    let second = temp.path().join("second.toml");
    fs::write(
        &second,
        folio_content("second", "1", &["keep-b"], &FolioOpts::default()),
    )
    .unwrap();

    let mut exact = folio_req(second.clone(), false, false);
    exact.exact = true;
    let error = provision::execute_provision(exact, &config, &db_path, &root_dir, 0, false)
        .await
        .unwrap_err();
    assert!(
        format!("{error}").contains("outside the folio closure"),
        "{error}"
    );

    let mut prune = folio_req(second, false, false);
    prune.prune = true;
    provision::execute_provision(prune, &config, &db_path, &root_dir, 0, false)
        .await
        .unwrap();
    assert!(!root_dir.join("usr/share/keep-a").exists());
    assert!(root_dir.join("usr/share/keep-b").exists());
    let db = InstalledDb::open(&db_path).await.unwrap();
    assert!(
        db.get_package("stale-provide").await.unwrap().is_none(),
        "prune must also remove stale external provides"
    );
}

#[tokio::test]
async fn foreign_nonempty_target_requires_allow_nonempty() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "nonempty-plan");
    let folio_path = temp.path().join("nonempty.toml");
    fs::write(
        &folio_path,
        folio_content("nonempty", "1", &["nonempty-plan"], &FolioOpts::default()),
    )
    .unwrap();

    let root_dir = temp.path().join("target");
    fs::create_dir_all(&root_dir).unwrap();
    fs::write(root_dir.join("keep.txt"), b"user data").unwrap();
    let mut request = folio_req(folio_path, false, false);
    request.allow_nonempty = false;
    request.min_free_mib = 0;
    let error = provision::execute_provision(
        request,
        &config,
        &temp.path().join("target-db.db"),
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap_err();
    assert!(format!("{error}").contains("not empty"), "{error}");
    assert_eq!(fs::read(root_dir.join("keep.txt")).unwrap(), b"user data");
}

#[test]
fn cli_rejects_an_unmounted_target_without_creating_state() {
    let test = super::support::TestRoot::new();
    write_plan(&test.dir.path().join("plans"), "unmounted-plan");
    let target = test.dir.path().join("fresh-target");

    let output = Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&test.config)
        .args(["provision", "--root"])
        .arg(&target)
        .arg("--plans")
        .arg(test.dir.path().join("plans"))
        .arg("unmounted-plan")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(
        !target.exists(),
        "an invalid target must not be created before validation"
    );
    assert!(!test.db_path.exists(), "host registry must not be touched");
}

#[test]
fn remove_dry_run_does_not_create_a_missing_registry() {
    let test = super::support::TestRoot::new();
    let target = test.dir.path().join("target-root");
    let output = Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&test.config)
        .args(["remove", "--root"])
        .arg(&target)
        .args(["--dry-run", "missing"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(!target.exists(), "dry-run must not create the target root");
    assert!(
        !target.join("var/lib/wright/wright.db").exists(),
        "dry-run must not create the target registry"
    );
}

#[tokio::test]
async fn target_plan_and_folio_mirror_prunes_stale_sources() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "mirror-a");
    write_plan(&config.general.plans_dir, "mirror-b");

    let root_dir = temp.path().join("target");
    let db_path = temp.path().join("target-db.db");
    let first = temp.path().join("first.toml");
    fs::write(
        &first,
        folio_content("first", "1", &["mirror-a"], &FolioOpts::default()),
    )
    .unwrap();
    provision::execute_provision(
        folio_req(first, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();
    assert!(
        root_dir
            .join("var/lib/wright/repo/folios/first.toml")
            .exists()
    );

    // Remove mirror-a's source and launch a second folio. The target mirror
    // must drop the stale plan source and stale folio file.
    fs::remove_dir_all(config.general.plans_dir.join("mirror-a")).unwrap();
    let second = temp.path().join("second.toml");
    fs::write(
        &second,
        folio_content("second", "1", &["mirror-b"], &FolioOpts::default()),
    )
    .unwrap();
    provision::execute_provision(
        folio_req(second, false, false),
        &config,
        &db_path,
        &root_dir,
        0,
        false,
    )
    .await
    .unwrap();

    assert!(
        !root_dir
            .join("var/lib/wright/repo/plans/mi/mirror-a")
            .exists()
    );
    assert!(
        root_dir
            .join("var/lib/wright/repo/plans/mi/mirror-b")
            .exists()
    );
    assert!(
        !root_dir
            .join("var/lib/wright/repo/folios/first.toml")
            .exists()
    );
    assert!(
        root_dir
            .join("var/lib/wright/repo/folios/second.toml")
            .exists()
    );
}

#[tokio::test]
async fn retry_reuses_successful_peer_after_batch_rollback() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    let plans = temp.path().join("override");
    let root = temp.path().join("root");
    let db = root.join("var/lib/wright/wright.db");
    let runs = temp.path().join("runs");
    for (name, prefix) in [
        ("costly", format!("echo ran >> {} && ", runs.display())),
        ("broken", "exit 1 && ".to_string()),
    ] {
        fs::create_dir_all(plans.join(name)).unwrap();
        fs::write(
            plans.join(name).join("plan.toml"),
            simple_plan_toml(name).replace("install -D", &format!("{prefix}install -D")),
        )
        .unwrap();
    }
    let request = || {
        targets_req(
            Some(plans.clone()),
            vec!["costly".into(), "broken".into()],
            false,
            false,
        )
    };
    provision::execute_provision(request(), &config, &db, &root, 0, false)
        .await
        .unwrap_err();
    assert!(!root.join("usr/share/costly").exists());
    assert_eq!(fs::read_to_string(&runs).unwrap(), "ran\n");
    // A clean workshop rules out accidentally relying on forge checkpoints.
    fs::remove_dir_all(root.join("var/tmp/wright/work")).unwrap();
    fs::remove_dir_all(root.join("var/lib/wright/packages")).unwrap();
    write_plan(&plans, "broken");
    provision::execute_provision(request(), &config, &db, &root, 0, false)
        .await
        .unwrap();
    for name in ["costly", "broken"] {
        assert!(root.join("usr/share").join(name).is_file());
    }
    assert_eq!(fs::read_to_string(runs).unwrap(), "ran\n");
    assert!(!config.general.db_path.exists());
}

#[tokio::test]
async fn launches_offline_from_prebuilt_archives_without_forging() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = test_config(temp.path());
    let repo = temp.path().join("target-repo");
    fs::create_dir_all(repo.join("folios")).unwrap();
    fs::write(
        repo.join("repo.toml"),
        "name = \"theseus-repo\"\nlayout = \"sharded-v1\"\n",
    )
    .unwrap();

    // This build-only executor is deliberately absent from the Live CLI
    // configuration below. A prebuilt deployment needs neither the executor
    // nor a matching source build cache on the installation medium.
    config.general.executors_dir = temp.path().join("executors");
    fs::create_dir_all(&config.general.executors_dir).unwrap();
    fs::write(
        config.general.executors_dir.join("app.toml"),
        r#"[executor]
name = "app"
command = "/bin/sh"
args = ["-eu"]
"#,
    )
    .unwrap();
    let forge_marker = temp.path().join("forged.count");
    let plan_dir = repo.join("plans/co/core-pkg");
    fs::create_dir_all(&plan_dir).unwrap();
    fs::write(
        plan_dir.join("plan.toml"),
        format!(
            r#"
name = "core-pkg"
version = "1.0.0"
release = 1
description = "prebuilt core package"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "app"
isolation = "none"
script = "echo forged >> {} && install -Dm644 /dev/null ${{STAGING_DIR}}/usr/share/core-pkg"
"#,
            forge_marker.display()
        ),
    )
    .unwrap();
    fs::write(
        repo.join("folios/core.toml"),
        folio_content("core", "1", &["core-pkg"], &FolioOpts::default()),
    )
    .unwrap();

    // 1. Build once into a staging root to produce sealed `.wright.tar.zst` archives.
    let staging = temp.path().join("staging");
    let staging_db = staging.join("var/lib/wright/wright.db");
    provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![repo.clone()],
                isolated_plans: true,
                targets: vec!["@core".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: true,
            prune: false,
            package_sets: Vec::new(),
            no_build: false,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &staging_db,
        &staging,
        0,
        true,
    )
    .await
    .unwrap();
    assert_eq!(fs::read_to_string(&forge_marker).unwrap(), "forged\n");

    let package_set_dir = temp.path().join("release-set");
    write_package_set_from_inventory(
        &staging.join("var/lib/wright/packages"),
        &package_set_dir,
        "x86_64",
    );

    // 2. Offline provision into a brand-new root must install strictly from the
    //    verified package set without building a second time.
    let offline_root = temp.path().join("offline-target");
    let offline_db = offline_root.join("var/lib/wright/wright.db");
    provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![repo.clone()],
                isolated_plans: true,
                targets: vec!["@core".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: true,
            prune: false,
            package_sets: vec![package_set_dir.clone()],
            no_build: true,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &offline_db,
        &offline_root,
        0,
        true,
    )
    .await
    .unwrap();

    assert!(offline_root.join("usr/share/core-pkg").is_file());
    for (path, kind) in [(&staging_db, "source"), (&offline_db, "archive")] {
        let db = wright::database::ReadOnlyDb::open_read_only(path)
            .await
            .unwrap();
        let source = db.get_package_source("core-pkg").await.unwrap().unwrap();
        assert_eq!(source.kind.as_str(), kind);
        assert_eq!(source.repo.as_deref(), Some("theseus-repo"));
        assert_eq!(source.path.as_deref(), Some("plans/co/core-pkg/plan.toml"));
        assert_eq!(source.revision, None);
    }
    assert_eq!(
        fs::read_to_string(&forge_marker).unwrap(),
        "forged\n",
        "offline provision must not invoke build"
    );
    let workshop_entries = fs::read_dir(offline_root.join("var/tmp/wright/work"))
        .unwrap()
        .count();
    assert_eq!(
        workshop_entries, 0,
        "offline provision must not create build workspaces"
    );

    // An installer can track the same offline provisioning on a pipe using
    // jsonl-v2. Neither progress nor diagnostics may disturb --json reports.
    let cli = super::support::TestRoot::new();
    let command = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wright"));
        cmd.env("WRIGHT_PROGRESS", "jsonl-v2")
            .arg("--config")
            .arg(&cli.config)
            .arg("--root")
            .arg(&cli.root);
        cmd
    };
    let provision = command()
        .args([
            "provision",
            "--allow-directory",
            "--isolated-plans",
            "--plans",
        ])
        .arg(&repo)
        .arg("--package-set")
        .arg(&package_set_dir)
        .args(["--no-build", "--exact", "@core"])
        .output()
        .unwrap();
    let verify = command().args(["doctor", "--verify"]).output().unwrap();
    for (phase, out) in [("install", provision), ("verify", verify)] {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        for (i, line) in lines.iter().enumerate() {
            assert_eq!(
                line,
                &serde_json::json!({
                    "phase": phase, "package": "core-pkg", "completed": i, "total": 1, "done": i == 1,
                })
            );
        }
    }
    // Legacy jsonl-v1 must no longer emit progress lines.
    let legacy_verify = Command::new(env!("CARGO_BIN_EXE_wright"))
        .env("WRIGHT_PROGRESS", "jsonl-v1")
        .arg("--config")
        .arg(&cli.config)
        .arg("--root")
        .arg(&cli.root)
        .args(["doctor", "--verify"])
        .output()
        .unwrap();
    assert!(legacy_verify.status.success());
    assert!(legacy_verify.stdout.is_empty());

    let json = command()
        .args(["doctor", "--verify", "--json"])
        .output()
        .unwrap();
    assert!(json.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&json.stdout).unwrap()["checked"],
        1
    );

    // 3. Offline provision with an unverified directory (missing manifest.json) fails fast.
    let empty_set = temp.path().join("empty-set");
    fs::create_dir_all(&empty_set).unwrap();
    let missing_root = temp.path().join("missing-target");
    let missing_db = missing_root.join("var/lib/wright/wright.db");
    let err = provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![repo.clone()],
                isolated_plans: true,
                targets: vec!["@core".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: true,
            prune: false,
            package_sets: vec![empty_set],
            no_build: true,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &missing_db,
        &missing_root,
        0,
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("manifest.json"), "{err}");

    // 4. Tampering with an archive inside a package set is caught by SHA-256 verification.
    let tampered_set = temp.path().join("tampered-set");
    write_package_set_from_inventory(
        &staging.join("var/lib/wright/packages"),
        &tampered_set,
        "x86_64",
    );
    let tampered_archive = tampered_set.join("core-pkg/core-pkg-1.0.0-1-x86_64.wright.tar.zst");
    let mut bytes = fs::read(&tampered_archive).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&tampered_archive, bytes).unwrap();
    let tampered_root = temp.path().join("tampered-target");
    let tampered_db = tampered_root.join("var/lib/wright/wright.db");
    let err = provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![repo.clone()],
                isolated_plans: true,
                targets: vec!["@core".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: true,
            prune: false,
            package_sets: vec![tampered_set],
            no_build: true,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &tampered_db,
        &tampered_root,
        0,
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("SHA-256"), "{err}");

    // 5. Editing plan.toml invalidates the package-set archive via plan_checksum.
    let edited = fs::read_to_string(plan_dir.join("plan.toml"))
        .unwrap()
        .replace("prebuilt core package", "modified core package");
    fs::write(plan_dir.join("plan.toml"), edited).unwrap();
    let stale_root = temp.path().join("stale-target");
    let stale_db = stale_root.join("var/lib/wright/wright.db");
    let err = provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![repo],
                isolated_plans: true,
                targets: vec!["@core".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: true,
            prune: false,
            package_sets: vec![package_set_dir],
            no_build: true,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &stale_db,
        &stale_root,
        0,
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("core-pkg"), "{err}");
}

#[tokio::test]
async fn isolated_plans_blocks_host_fallback_and_declarative_repos_preserve_repos_d_and_build_env()
{
    let temp = tempfile::tempdir().unwrap();
    let mut config = test_config(temp.path());
    write_plan(&config.general.plans_dir, "host-only");

    let isolated_repo = temp.path().join("isolated-repo");
    write_plan(&isolated_repo, "live-only");

    // 1. `--isolated-plans` refuses to see plans from host `plans_dir`.
    let root_a = temp.path().join("isolated-root");
    let db_a = root_a.join("var/lib/wright/wright.db");
    let err = provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![isolated_repo.clone()],
                isolated_plans: true,
                targets: vec!["host-only".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: false,
            prune: false,
            package_sets: Vec::new(),
            no_build: false,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &db_a,
        &root_a,
        0,
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("host-only"), "{err}");

    // 2. Declarative `[[repos]]` + `[build.env]` are preserved into target
    //    `/etc/wright/repos.d/*.toml`, `/var/lib/wright/repos/<name>/`, and
    //    `/etc/wright/config.toml`.
    let core_repo = temp.path().join("core-repo");
    fs::create_dir_all(core_repo.join("plans/en/env-check")).unwrap();
    fs::write(
        core_repo.join("repo.toml"),
        "name = \"theseus-repo\"\nlayout = \"sharded-v1\"\n",
    )
    .unwrap();
    fs::write(
        core_repo.join("plans/en/env-check/plan.toml"),
        r#"
name = "env-check"
version = "1.0.0"
release = 1
description = "records declarative build env"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "sh"
isolation = "none"
script = "printf '%s|%s\n' \"$CC\" \"$LDFLAGS\" > \"$WORKDIR/env.txt\" && install -Dm644 \"$WORKDIR/env.txt\" \"${STAGING_DIR}/usr/share/env-check\""
"#,
    )
    .unwrap();

    config.repos = vec![wright::config::RepoConfig {
        name: "theseus-repo".to_string(),
        path: core_repo,
        sync: Some(wright::config::RepoSyncConfig {
            url: temp.path().join("upstream.git").display().to_string(),
            ..Default::default()
        }),
    }];
    config
        .build
        .env
        .insert("CC".to_string(), "clang".to_string());
    config
        .build
        .env
        .insert("LDFLAGS".to_string(), "-fuse-ld=lld -flto=thin".to_string());

    let root_b = temp.path().join("declarative-root");
    let db_b = root_b.join("var/lib/wright/wright.db");
    provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: Vec::new(),
                isolated_plans: false,
                targets: vec!["env-check".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: false,
            prune: false,
            package_sets: Vec::new(),
            no_build: false,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &db_b,
        &root_b,
        0,
        true,
    )
    .await
    .unwrap();

    assert_eq!(
        fs::read_to_string(root_b.join("usr/share/env-check")).unwrap(),
        "clang|-fuse-ld=lld -flto=thin\n"
    );
    assert!(
        root_b
            .join("var/lib/wright/repos/theseus-repo/plans/en/env-check/plan.toml")
            .is_file()
    );
    let repo_dropin =
        fs::read_to_string(root_b.join("etc/wright/repos.d/10-theseus-repo.toml")).unwrap();
    assert!(repo_dropin.contains("name = \"theseus-repo\""));
    assert!(repo_dropin.contains("path = \"/var/lib/wright/repos/theseus-repo\""));
    assert!(repo_dropin.contains("upstream.git"));

    let target_cfg = fs::read_to_string(root_b.join("etc/wright/config.toml")).unwrap();
    assert!(target_cfg.contains("[build.env]"));
    assert!(target_cfg.contains("CC = \"clang\""));
    // The launch above had no network and no Git host checkout. Populate
    // the bare remote only now and resolve the installed declaration relative
    // to the fixture root, as if sync were run inside the launched system.
    use wright::operations::sync::{SyncOptions, SyncStatus, execute_sync};
    let (bare, _) = super::sync_test::create_upstream_repo(temp.path());
    let relocated = temp.path().join("guest.toml");
    fs::write(
        &relocated,
        format!(
            "[[repos]]\n{}",
            repo_dropin.replace("[sync]", "[repos.sync]")
        ),
    )
    .unwrap();
    let mut guest = GlobalConfig::load(Some(&relocated)).unwrap();
    guest.general.db_path = db_b;
    guest.repos[0].path = root_b.join(guest.repos[0].path.strip_prefix("/").unwrap());
    let active = &guest.repos[0].path;
    let original_plan = active.join("plans/en/env-check/plan.toml");
    let baseline = fs::read(&original_plan).unwrap();
    fs::write(&original_plan, "edited").unwrap();
    assert!(
        execute_sync(Default::default(), &guest)
            .await
            .unwrap_err()
            .to_string()
            .contains("local uncommitted modifications")
    );
    fs::write(&original_plan, &baseline).unwrap();
    let report = execute_sync(Default::default(), &guest).await.unwrap();
    assert_eq!(report.repos[0].status, SyncStatus::Updated);
    assert!(active.join("plans/hello/plan.toml").is_file());
    fs::rename(bare, temp.path().join("offline.git")).unwrap();
    execute_sync(
        SyncOptions {
            repos: vec!["theseus-repo".into()],
            rollback: true,
            ..Default::default()
        },
        &guest,
    )
    .await
    .unwrap();
    assert_eq!(fs::read(original_plan).unwrap(), baseline);
}

#[tokio::test]
async fn seeded_launch_transitions_under_sshsig_and_fast_forward_and_blocks_downgrade() {
    use std::process::Command;
    use wright::operations::sync::{SyncOptions, SyncStatus, execute_sync};

    if Command::new("ssh-keygen").arg("-?").output().is_err() {
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let mut config = test_config(temp.path());
    let key = temp.path().join("release_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(keygen.status.success(), "ssh-keygen failed");
    let pubkey = fs::read_to_string(key.with_extension("pub"))
        .unwrap()
        .trim()
        .to_string();
    let signers_file = temp.path().join("allowed_signers");
    fs::write(&signers_file, format!("release@example.org {pubkey}\n")).unwrap();

    let bare = temp.path().join("signed-upstream.git");
    let core_repo = temp.path().join("core-repo");
    fs::create_dir_all(core_repo.join("plans/se/seed-app")).unwrap();
    fs::write(
        core_repo.join("repo.toml"),
        "name = \"theseus-repo\"\nlayout = \"sharded-v1\"\n",
    )
    .unwrap();
    fs::write(
        core_repo.join("plans/se/seed-app/plan.toml"),
        r#"
name = "seed-app"
version = "1.0.0"
release = 1
description = "seeded launch test"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "sh"
isolation = "none"
script = "install -dm755 \"${STAGING_DIR}/usr/share\" && echo seed > \"${STAGING_DIR}/usr/share/seed-app\""
"#,
    )
    .unwrap();

    config.repos = vec![wright::config::RepoConfig {
        name: "theseus-repo".to_string(),
        path: core_repo,
        sync: Some(wright::config::RepoSyncConfig {
            url: bare.display().to_string(),
            verify_signatures: true,
            allowed_signers_file: Some(signers_file.clone()),
            require_fast_forward: true,
            ..Default::default()
        }),
    }];

    let root = temp.path().join("seeded-root");
    let db_path = root.join("var/lib/wright/wright.db");
    provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: Vec::new(),
                isolated_plans: false,
                targets: vec!["seed-app".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: false,
            prune: false,
            package_sets: Vec::new(),
            no_build: false,
            sysroot: None,
            cross_sysroot: false,
        },
        &config,
        &db_path,
        &root,
        0,
        true,
    )
    .await
    .unwrap();

    let run_git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.org")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.org")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // Create a signed upstream repository after offline launch.
    let work = temp.path().join("upstream-work");
    fs::create_dir_all(&bare).unwrap();
    fs::create_dir_all(work.join("plans/se/seed-app")).unwrap();
    run_git(&bare, &["init", "--bare", "--initial-branch=main"]);
    run_git(&work, &["init", "--initial-branch=main"]);
    run_git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    fs::write(
        work.join("repo.toml"),
        "name = \"theseus-repo\"\nlayout = \"sharded-v1\"\n",
    )
    .unwrap();
    fs::write(
        work.join("plans/se/seed-app/plan.toml"),
        r#"
name = "seed-app"
version = "1.0.1"
release = 1
description = "signed v0"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "sh"
isolation = "none"
script = "install -dm755 \"${STAGING_DIR}/usr/share\" && echo v0 > \"${STAGING_DIR}/usr/share/seed-app\""
"#,
    )
    .unwrap();
    run_git(&work, &["add", "."]);
    run_git(
        &work,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={}", key.display()),
            "commit",
            "-S",
            "-m",
            "signed v0",
        ],
    );
    let c0 = run_git(&work, &["rev-parse", "HEAD"]);

    fs::write(work.join("plans/se/seed-app/note"), "v1").unwrap();
    run_git(&work, &["add", "."]);
    run_git(
        &work,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={}", key.display()),
            "commit",
            "-S",
            "-m",
            "signed v1",
        ],
    );
    let c1 = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "main"]);

    let repo_dropin =
        fs::read_to_string(root.join("etc/wright/repos.d/10-theseus-repo.toml")).unwrap();
    let relocated = temp.path().join("seeded-guest.toml");
    fs::write(
        &relocated,
        format!(
            "[[repos]]\n{}",
            repo_dropin.replace("[sync]", "[repos.sync]")
        ),
    )
    .unwrap();
    let mut guest = GlobalConfig::load(Some(&relocated)).unwrap();
    guest.general.db_path = db_path;
    guest.repos[0].path = root.join(guest.repos[0].path.strip_prefix("/").unwrap());
    let active = guest.repos[0].path.clone();
    let seeded_baseline = fs::read(active.join("plans/se/seed-app/plan.toml")).unwrap();

    // 1. First sync from synthetic seeded launch baseline MUST succeed under SSHSIG + require_fast_forward!
    let report = execute_sync(SyncOptions::default(), &guest).await.unwrap();
    assert_eq!(report.repos[0].status, SyncStatus::Updated);
    assert_eq!(report.repos[0].commit.as_deref(), Some(c1.as_str()));
    assert_eq!(
        fs::read_to_string(active.join("plans/se/seed-app/note")).unwrap(),
        "v1"
    );

    // 2. Offline rollback to the unsigned synthetic launch baseline MUST succeed even with verify_signatures = true!
    let rolled = execute_sync(
        SyncOptions {
            repos: vec!["theseus-repo".into()],
            rollback: true,
            ..Default::default()
        },
        &guest,
    )
    .await
    .unwrap();
    assert_eq!(rolled.repos[0].status, SyncStatus::RolledBack);
    assert_eq!(
        fs::read(active.join("plans/se/seed-app/plan.toml")).unwrap(),
        seeded_baseline
    );

    // 3. Force-pushing upstream backward to older signed c0 while sitting on rolled-back seed MUST be rejected!
    run_git(&work, &["reset", "--hard", &c0]);
    run_git(&work, &["push", "--force", "origin", "main"]);
    let err = execute_sync(SyncOptions::default(), &guest)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("not a fast-forward"),
        "rollback-to-seed must not weaken fast-forward guard: {err}"
    );

    // 4. Fast-forwarding from c1 -> c2 and syncing forward from rolled-back seed MUST succeed!
    run_git(&work, &["reset", "--hard", &c1]);
    fs::write(work.join("plans/se/seed-app/note"), "v2").unwrap();
    run_git(&work, &["add", "."]);
    run_git(
        &work,
        &[
            "-c",
            "gpg.format=ssh",
            "-c",
            &format!("user.signingkey={}", key.display()),
            "commit",
            "-S",
            "-m",
            "signed v2",
        ],
    );
    let c2 = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "--force", "origin", "main"]);
    let synced2 = execute_sync(SyncOptions::default(), &guest).await.unwrap();
    assert_eq!(synced2.repos[0].status, SyncStatus::Updated);
    assert_eq!(synced2.repos[0].commit.as_deref(), Some(c2.as_str()));
    assert_eq!(
        fs::read_to_string(active.join("plans/se/seed-app/note")).unwrap(),
        "v2"
    );
}

#[tokio::test]
async fn cross_sysroot_exposes_wave1_outputs_read_only_to_wave2() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());
    let repo = temp.path().join("cross-repo");
    fs::create_dir_all(repo.join("plans/wa/wave1-hdr")).unwrap();
    fs::create_dir_all(repo.join("plans/wa/wave2-app")).unwrap();
    fs::write(
        repo.join("repo.toml"),
        "name = \"cross-test\"\nlayout = \"sharded-v1\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("plans/wa/wave1-hdr/plan.toml"),
        r#"
name = "wave1-hdr"
version = "1.0"
release = 1
description = "wave 1 target header"
license = "MIT"
arch = "x86_64"

[pipeline.staging]
executor = "sh"
isolation = "none"
script = "printf 'MAGIC=42\n' > \"$WORKDIR/h.txt\" && install -Dm644 \"$WORKDIR/h.txt\" \"${STAGING_DIR}/usr/include/wave1.h\""
"#,
    )
    .unwrap();
    fs::write(
        repo.join("plans/wa/wave2-app/plan.toml"),
        r#"
name = "wave2-app"
version = "1.0"
release = 1
description = "wave 2 consumer reading $WRIGHT_SYSROOT"
license = "MIT"
arch = "x86_64"
build_deps = ["wave1-hdr"]

[pipeline.staging]
executor = "sh"
isolation = "none"
script = "test -n \"$WRIGHT_SYSROOT\" && grep -q '^MAGIC=42$' \"$WRIGHT_SYSROOT/usr/include/wave1.h\" && cp \"$WRIGHT_SYSROOT/usr/include/wave1.h\" \"$WORKDIR/out.txt\" && install -Dm644 \"$WORKDIR/out.txt\" \"${STAGING_DIR}/usr/share/wave2.txt\""
"#,
    )
    .unwrap();

    let root = temp.path().join("target");
    let db = root.join("var/lib/wright/wright.db");
    provision::execute_provision(
        ProvisionRequest {
            source: ProvisionSource::Targets {
                plans_dirs: vec![repo],
                isolated_plans: true,
                targets: vec!["wave2-app".to_string()],
            },
            dry_run: false,
            json: false,
            force: false,
            fresh: false,
            no_cache: false,
            allow_directory: true,
            allow_nonempty: true,
            min_free_mib: 0,
            exact: true,
            prune: false,
            package_sets: Vec::new(),
            no_build: false,
            sysroot: None,
            cross_sysroot: true,
        },
        &config,
        &db,
        &root,
        0,
        true,
    )
    .await
    .unwrap();

    assert_eq!(
        fs::read_to_string(root.join("usr/share/wave2.txt")).unwrap(),
        "MAGIC=42\n"
    );
}

#[tokio::test]
async fn release_epoch_applies_to_fresh_builds_and_offline_launch() {
    let temp = tempfile::tempdir().unwrap();
    let mut config = test_config(temp.path());
    config
        .build
        .env
        .insert("SOURCE_DATE_EPOCH".into(), "946684800".into());
    let plans = &config.general.plans_dir;
    write_plan(plans, "demo");
    let source = simple_plan_toml("demo")
        .replace("executor = \"shell\"", "executor = \"sh\"")
        .replace(
            "script = \"install",
            "script = \"test $SOURCE_DATE_EPOCH = 946684800 && install",
        );
    fs::write(plans.join("demo/plan.toml"), source).unwrap();
    let mut parts = Vec::new();
    let mut systems = Vec::new();
    for name in ["first", "second", "offline"] {
        let root = temp.path().join(name);
        let state = root.join("var/lib/wright");
        let mut request = targets_req(None, vec!["demo".into()], false, false);
        if name == "offline" {
            let pkg_set = temp.path().join("epoch-set");
            write_package_set_from_inventory(
                &temp.path().join("first/var/lib/wright/packages"),
                &pkg_set,
                "x86_64",
            );
            request.no_build = true;
            request.package_sets.push(pkg_set);
        }
        provision::execute_provision(request, &config, &state.join("wright.db"), &root, 0, true)
            .await
            .unwrap();
        let settings = fs::read_to_string(root.join("etc/wright/config.toml")).unwrap();
        assert!(!settings.contains("SOURCE_DATE_EPOCH"));
        let system = fs::read_to_string(state.join("system.toml")).unwrap();
        assert!(system.contains("2000-01-01T00:00:00+00:00"));
        systems.push(system);
        if name != "offline" {
            let archive = fs::read_dir(state.join("packages/demo"))
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            parts.push(fs::read(archive.path()).unwrap());
        }
    }
    assert_eq!(parts[0], parts[1]);
    assert_eq!(systems[0], systems[1]);
    assert_eq!(systems[1], systems[2]);
}

fn write_package_set_from_inventory(
    inventory_dir: &std::path::Path,
    dest_dir: &std::path::Path,
    arch: &str,
) {
    fs::create_dir_all(dest_dir).unwrap();
    let mut packages = Vec::new();
    for plan_entry in fs::read_dir(inventory_dir).unwrap() {
        let plan_entry = plan_entry.unwrap();
        if !plan_entry.file_type().unwrap().is_dir() {
            continue;
        }
        let plan_name = plan_entry.file_name();
        let dest_plan = dest_dir.join(&plan_name);
        fs::create_dir_all(&dest_plan).unwrap();
        for file_entry in fs::read_dir(plan_entry.path()).unwrap() {
            let file_entry = file_entry.unwrap();
            let src = file_entry.path();
            if !src.to_string_lossy().ends_with(".wright.tar.zst") {
                continue;
            }
            let dst = dest_plan.join(file_entry.file_name());
            fs::copy(&src, &dst).unwrap();
            let info = wright::package::archive::read_pkginfo(&dst).unwrap();
            let rel = dst
                .strip_prefix(dest_dir)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            packages.push(serde_json::json!({
                "plan": info.plan.name,
                "output": info.name,
                "epoch": info.plan.epoch,
                "version": info.plan.version,
                "release": info.plan.release,
                "path": rel,
                "size": fs::metadata(&dst).unwrap().len(),
                "sha256": wright::util::checksum::sha256_file(&dst).unwrap(),
            }));
        }
    }
    let manifest = serde_json::json!({
        "format": 1,
        "architecture": arch,
        "packages": packages,
    });
    fs::write(
        dest_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

#[test]
fn provision_preview_is_structured_and_never_creates_the_root() {
    let test = super::support::TestRoot::new();
    let root = test.dir.path().join("future-root");
    let repo = test.dir.path().join("repo");
    std::fs::create_dir_all(repo.join("folios")).unwrap();
    std::fs::write(
        repo.join("folios/core.toml"),
        r#"
[folio]
name = "core"
version = "1"
plans = ["alpha", "beta"]
[[provide]]
name = "kernel"
version = "1"
[[hook]]
stage = "post-provision"
script = "exit 1"
[[hook]]
stage = "finalize"
script = "exit 1"
"#,
    )
    .unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_wright"));
    cmd.arg("--config")
        .arg(&test.config)
        .args(["provision", "--root"])
        .arg(&root)
        .arg("--plans")
        .arg(&repo)
        .args([
            "--isolated-plans",
            "--exact",
            "--no-build",
            "--json",
            "@core",
        ]);
    assert!(!cmd.output().unwrap().status.success());
    let output = cmd.arg("--dry-run").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let preview: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(preview["format"], 2);
    assert_eq!(preview["plans"], serde_json::json!(["alpha", "beta"]));
    assert_eq!(preview["provides"][0]["name"], "kernel");
    assert_eq!(preview["hooks"]["post_provision"], 1);
    assert_eq!(preview["hooks"]["finalize"], 1);
    assert_eq!(preview["no_build"], true);
    assert!(!root.exists());
    assert!(!test.db_path.exists());

    // Legacy `launch` command is removed (break clean).
    let legacy = std::process::Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&test.config)
        .args(["launch", "--root"])
        .arg(&root)
        .arg("--plans")
        .arg(&repo)
        .args(["--dry-run", "--json", "@core"])
        .output()
        .unwrap();
    assert!(!legacy.status.success(), "legacy `launch` must be rejected");
    assert!(!root.exists());
    assert!(!test.db_path.exists());
}

#[tokio::test]
async fn package_set_rejects_missing_plan_checksum_and_layers_multiple_sets() {
    let temp = tempfile::tempdir().unwrap();
    let config = test_config(temp.path());

    // 1. Build an archive whose .PKGINFO omits provenance.plan_checksum and place
    //    it in a valid format-1 package set. Provisioning with --no-build MUST
    //    fail closed rather than silently accepting missing provenance.
    write_plan(&config.general.plans_dir, "demo");
    let no_prov_set = temp.path().join("no-prov-set");
    let staging = temp.path().join("staging-noprov");
    fs::create_dir_all(staging.join("usr/share")).unwrap();
    fs::write(staging.join("usr/share/demo"), "forged").unwrap();
    fs::create_dir_all(no_prov_set.join("demo")).unwrap();
    let archive_path = wright::package::archive::write_package_at(
        &staging,
        &wright::package::archive::PackageSpec {
            archive_name: "demo-1.0.0-1-x86_64.wright.tar.zst".into(),
            name: "demo".into(),
            plan: wright::package::archive::PlanMetadata {
                name: "demo".into(),
                version: "1.0.0".into(),
                release: 1,
                epoch: 0,
                arch: "x86_64".into(),
            },
            runtime_deps: Vec::new(),
            conflicts: Vec::new(),
            replaces: Vec::new(),
            backup_files: Vec::new(),
            plan_source: None,
            provenance: wright::package::archive::Provenance {
                plan_checksum: None,
                source_checksums: Vec::new(),
                wright_version: "6.0.0".into(),
                isolation: "none".into(),
                recipe_repo: None,
                recipe_path: None,
            },
            build_info: None,
            hooks: wright::package::archive::PackageHooks::default(),
        },
        &no_prov_set.join("demo"),
        None,
    )
    .unwrap();
    let rel = archive_path
        .strip_prefix(&no_prov_set)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let manifest = serde_json::json!({
        "format": 1,
        "architecture": "x86_64",
        "packages": [{
            "plan": "demo",
            "output": "demo",
            "epoch": 0,
            "version": "1.0.0",
            "release": 1,
            "path": rel,
            "size": fs::metadata(&archive_path).unwrap().len(),
            "sha256": wright::util::checksum::sha256_file(&archive_path).unwrap(),
        }]
    });
    fs::write(
        no_prov_set.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let folio_path = temp.path().join("demo.toml");
    fs::write(
        &folio_path,
        folio_content("demo", "1", &["demo"], &FolioOpts::default()),
    )
    .unwrap();
    let mut bad_req = folio_req(folio_path.clone(), false, false);
    bad_req.package_sets = vec![no_prov_set.clone()];
    bad_req.no_build = true;
    let err = provision::execute_provision(
        bad_req,
        &config,
        &temp.path().join("bad-root/var/lib/wright/wright.db"),
        &temp.path().join("bad-root"),
        0,
        true,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("no-build")
            || err.to_string().contains("prebuilt")
            || err.to_string().contains("package"),
        "missing plan_checksum must fail closed under --no-build: {err}"
    );

    // 2. Layering multiple --package-set directories: first set carries the
    //    unverified/stale candidate, second set carries the real built package
    //    set for the current plan. Provisioning must skip the mismatched entry
    //    in set 1 and install the verified match from set 2.
    let good_set = temp.path().join("good-set");
    wright::operations::build::execute_build(
        wright::operations::build::BuildRequest {
            targets: vec!["demo".into()],
            stages: Vec::new(),
            force_stages: Vec::new(),
            until_stage: None,
            skip_check: false,
            clean: false,
            force: false,
            no_cache: false,
            mvp: false,
            fetch_only: false,
            package: true,
            package_set: Some(good_set.clone()),
            dry_run: false,
            sysroot: None,
            target_sysroot: None,
        },
        &config,
        &config.general.db_path,
        0,
        true,
    )
    .await
    .unwrap();

    let layered_root = temp.path().join("layered-root");
    let mut layered_req = folio_req(folio_path, false, false);
    layered_req.package_sets = vec![no_prov_set, good_set];
    layered_req.no_build = true;
    provision::execute_provision(
        layered_req,
        &config,
        &layered_root.join("var/lib/wright/wright.db"),
        &layered_root,
        0,
        true,
    )
    .await
    .unwrap();
    assert!(layered_root.join("usr/share/demo").is_file());
    assert_eq!(
        fs::read_to_string(layered_root.join("usr/share/demo")).unwrap(),
        ""
    );
}
