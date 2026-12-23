use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use wright::action::{
    ActionGraph, ActionId, ActionKind, ActionNode, ActionPlanner, ActionScheduler, PlannerOptions,
    SchedulerConfig,
};
use wright::config::GlobalConfig;
use wright::foundry::Foundry;
use wright::resolve::BuildExecutionPlan;
use wright_cache::BuildCache;
use wright_part::store::LocalPartStore;
use wright_registry::database::{InstalledDb, SessionContext};

#[test]
fn test_dual_dag_point_to_point_pipelining() {
    let mut build_set = HashSet::new();
    let mut deps_map = HashMap::new();
    let mut name_to_path = HashMap::new();

    // 3 packages: zlib (no deps), openssl (depends on zlib), curl (depends on openssl)
    build_set.insert("zlib".to_string());
    build_set.insert("openssl".to_string());
    build_set.insert("curl".to_string());

    deps_map.insert("zlib".to_string(), vec![]);
    deps_map.insert("openssl".to_string(), vec!["zlib".to_string()]);
    deps_map.insert("curl".to_string(), vec!["openssl".to_string()]);

    name_to_path.insert("zlib".to_string(), PathBuf::from("/plans/zlib"));
    name_to_path.insert("openssl".to_string(), PathBuf::from("/plans/openssl"));
    name_to_path.insert("curl".to_string(), PathBuf::from("/plans/curl"));

    let exec_plan = BuildExecutionPlan::for_testing(build_set, deps_map, name_to_path);

    let graph = ActionPlanner::plan(&exec_plan, &PlannerOptions::default()).unwrap();

    // 6 action atoms per package * 3 packages = 18 action nodes
    assert_eq!(graph.len(), 18);

    // Verify intra-package causal order: Fetch -> Build -> Seal -> VerifyAbi -> Deploy -> Commit
    let zlib_fetch = ActionId::fetch("zlib");
    let zlib_build = ActionId::build("zlib");
    let zlib_seal = ActionId::seal("zlib");
    let zlib_verify = ActionId::verify_abi("zlib");
    let zlib_deploy = ActionId::deploy("zlib");
    let zlib_commit = ActionId::commit("zlib");

    assert!(
        graph
            .dependencies_of(&zlib_build)
            .unwrap()
            .contains(&zlib_fetch)
    );
    assert!(
        graph
            .dependencies_of(&zlib_seal)
            .unwrap()
            .contains(&zlib_build)
    );
    assert!(
        graph
            .dependencies_of(&zlib_verify)
            .unwrap()
            .contains(&zlib_seal)
    );
    assert!(
        graph
            .dependencies_of(&zlib_deploy)
            .unwrap()
            .contains(&zlib_verify)
    );
    assert!(
        graph
            .dependencies_of(&zlib_commit)
            .unwrap()
            .contains(&zlib_deploy)
    );

    // Fetch(openssl) and Fetch(curl) have zero cross-package prerequisites so
    // source materialization can overlap with upstream compilation (ADR-0072).
    let openssl_fetch = ActionId::fetch("openssl");
    let curl_fetch = ActionId::fetch("curl");
    assert!(graph.dependencies_of(&openssl_fetch).unwrap().is_empty());
    assert!(graph.dependencies_of(&curl_fetch).unwrap().is_empty());

    // Verify point-to-point cross-package pipelining edge:
    // Build(openssl) depends on Fetch(openssl) AND Deploy(zlib)
    let openssl_build = ActionId::build("openssl");
    let openssl_deps = graph.dependencies_of(&openssl_build).unwrap();
    assert!(openssl_deps.contains(&openssl_fetch));
    assert!(openssl_deps.contains(&zlib_deploy));

    // Build(curl) depends on Fetch(curl) AND Deploy(openssl)
    let openssl_deploy = ActionId::deploy("openssl");
    let curl_build = ActionId::build("curl");
    let curl_deps = graph.dependencies_of(&curl_build).unwrap();
    assert!(curl_deps.contains(&curl_fetch));
    assert!(curl_deps.contains(&openssl_deploy));

    // Topological sort must succeed with zero cycles
    let order = graph.topological_sort().unwrap();
    assert_eq!(order.len(), 18);
    // zlib build must be before openssl build
    let zlib_build_idx = order.iter().position(|id| id == &zlib_build).unwrap();
    let openssl_build_idx = order.iter().position(|id| id == &openssl_build).unwrap();
    let curl_build_idx = order.iter().position(|id| id == &curl_build).unwrap();
    assert!(zlib_build_idx < openssl_build_idx);
    assert!(openssl_build_idx < curl_build_idx);
}

#[tokio::test]
async fn test_action_scheduler_dry_run() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config = GlobalConfig::default();
    config.general.db_path = tmp.path().join("wright.db");
    let config = Arc::new(config);

    let db = Arc::new(InstalledDb::open_in_memory().await.unwrap());
    let cache = Arc::new(BuildCache::new(tmp.path().join("store")));
    let part_store = Arc::new(LocalPartStore::new());
    let foundry = Arc::new(Foundry::new((*config).clone()));

    let scheduler = ActionScheduler::new(
        config,
        db,
        cache,
        part_store,
        foundry,
        SchedulerConfig {
            dry_run: true,
            ..Default::default()
        },
        tmp.path().join("root"),
        tmp.path().join("ledger"),
        SessionContext {
            id: "test-session".into(),
            command: "test".into(),
        },
    );

    let mut graph = ActionGraph::new();
    let a_fetch = ActionId::fetch("pkgA");
    let a_build = ActionId::build("pkgA");
    graph.add_node(ActionNode::new(
        a_fetch.clone(),
        "pkgA",
        ActionKind::Fetch {
            plan_name: "pkgA".into(),
            clean: false,
            no_cache: false,
        },
    ));
    graph.add_node(ActionNode::new(
        a_build.clone(),
        "pkgA",
        ActionKind::Build {
            plan_name: "pkgA".into(),
            force: false,
            no_cache: false,
            mvp: false,
        },
    ));
    graph.add_dependency(&a_build, &a_fetch).unwrap();

    let exec_plan = BuildExecutionPlan::for_testing(
        HashSet::from(["pkgA".to_string()]),
        HashMap::from([("pkgA".to_string(), vec![])]),
        HashMap::from([("pkgA".to_string(), PathBuf::from("/plans/pkgA"))]),
    );

    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    let result = scheduler.execute(&mut graph, &exec_plan, cancel_rx).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_action_scheduler_executes_flat_fetch_build_seal_pipeline() {
    let tmp = tempfile::tempdir().unwrap();
    let plan_dir = tmp.path().join("plans/demo");
    std::fs::create_dir_all(&plan_dir).unwrap();
    std::fs::write(plan_dir.join("greeting.txt"), "hello flat pipeline\n").unwrap();
    let plan_file = plan_dir.join("plan.toml");
    std::fs::write(
        &plan_file,
        r#"
name = "demo"
version = "1.0.0"
release = 1
description = "flat pipeline test"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "local"
path = "greeting.txt"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 greeting.txt ${STAGING_DIR}/usr/share/demo/greeting.txt"
"#,
    )
    .unwrap();

    let mut config = GlobalConfig::default();
    config.general.db_path = tmp.path().join("wright.db");
    config.general.source_dir = tmp.path().join("sources");
    config.general.parts_dir = tmp.path().join("parts");
    config.build.forge_dir = tmp.path().join("forge");
    std::fs::create_dir_all(&config.build.forge_dir).unwrap();
    let config = Arc::new(config);

    let db = Arc::new(InstalledDb::open_in_memory().await.unwrap());
    let cache = Arc::new(BuildCache::new(tmp.path().join("store")));
    let mut store = LocalPartStore::new();
    store.add_search_dir(config.general.parts_dir.clone());
    let part_store = Arc::new(store);
    let foundry = Arc::new(Foundry::new((*config).clone()));

    let scheduler = ActionScheduler::new(
        config.clone(),
        db,
        cache,
        part_store,
        foundry,
        SchedulerConfig::default(),
        PathBuf::from("/"),
        tmp.path().join("ledger"),
        SessionContext {
            id: "test-flat-session".into(),
            command: "test".into(),
        },
    );

    let exec_plan = BuildExecutionPlan::for_testing(
        HashSet::from(["demo".to_string()]),
        HashMap::from([("demo".to_string(), vec![])]),
        HashMap::from([("demo".to_string(), plan_file)]),
    );

    let mut graph = ActionPlanner::plan(
        &exec_plan,
        &PlannerOptions {
            skip_deploy: true,
            ..Default::default()
        },
    )
    .unwrap();

    let (_cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    scheduler
        .execute(&mut graph, &exec_plan, cancel_rx)
        .await
        .unwrap();

    assert!(graph.is_finished());
    assert!(!graph.has_failures());

    // Verify the sealed part archive was produced by Seal (including Mold slice).
    let archive = config
        .general
        .parts_dir
        .join("demo/demo-1.0.0-1-x86_64.wright.tar.zst");
    assert!(
        archive.exists(),
        "expected sealed archive at {}",
        archive.display()
    );
}
