use std::fs;
use std::process::Command;
use wright::cli::common::{Context, DomainArg};
use wright::cli::install::{self, InstallArgs};
use wright::config::GlobalConfig;

#[tokio::test]
async fn test_install_with_dependency_in_cwd() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let plans = temp.path().join("plans");
    let parts = temp.path().join("parts");
    let state = temp.path().join("wright");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&plans).unwrap();
    fs::create_dir_all(&parts).unwrap();
    fs::create_dir_all(&state).unwrap();

    let db_path = state.join("wright.db");

    // Create a dependency plan 'wayland' in CWD (actually in the temp dir where we'll run)
    let wayland_dir = plans.join("wayland");
    fs::create_dir_all(&wayland_dir).unwrap();
    fs::write(
        wayland_dir.join("plan.toml"),
        r#"
name = "wayland"
version = "1.22.0"
release = 1
description = "Wayland"
license = "MIT"
arch = "x86_64"
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "mkdir -p ${STAGING_DIR}/usr/lib"
"#,
    )
    .unwrap();

    // Create a target plan 'wayland-utils' that depends on 'wayland'
    let utils_dir = plans.join("wayland-utils");
    fs::create_dir_all(&utils_dir).unwrap();
    fs::write(
        utils_dir.join("plan.toml"),
        r#"
name = "wayland-utils"
version = "1.2.0"
release = 1
description = "Wayland utils"
license = "MIT"
arch = "x86_64"
link_deps = []
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "mkdir -p ${STAGING_DIR}/usr/bin"

[[output]]
name = "wayland-utils"
runtime_deps = ["wayland"]
"#,
    )
    .unwrap();

    let mut config = GlobalConfig::default();
    config.general.packages_dir = parts;
    config.general.db_path = db_path.clone();
    config.general.plans_dir = plans;

    let cmd = InstallArgs {
        binary: false,
        prefer_binary: false,
        package_set: None,
        targets: vec!["wayland-utils".to_string()],
        deps: Some(DomainArg::All),
        deps_depth: Some(0),
        no_build: false,
        nodeps: false,
        force: false,
        fresh: false,
        no_cache: false,
        dry_run: true,
        yes: true,
    };

    let ctx = Context::new_borrowed(&config, db_path.clone(), root.clone(), 2, false);
    let result = install::run(cmd, &ctx).await;

    assert!(result.is_ok(), "Install failed: {:?}", result.err());
}

#[test]
fn test_install_resume_continues_after_partial_success() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let plans = temp.path().join("plans");
    let parts = temp.path().join("parts");
    let sources = temp.path().join("sources");
    let state = temp.path().join("wright");
    let logs = temp.path().join("logs");
    let build = temp.path().join("build");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&plans).unwrap();
    fs::create_dir_all(&parts).unwrap();
    fs::create_dir_all(&sources).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&build).unwrap();

    let signal_path = temp.path().join("allow-main");

    let dep_dir = plans.join("install-resume-dep");
    fs::create_dir_all(&dep_dir).unwrap();
    fs::write(
        dep_dir.join("plan.toml"),
        r#"
name = "install-resume-dep"
version = "1.0.0"
release = 1
description = "dep"
license = "MIT"
arch = "x86_64"
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 /dev/null ${STAGING_DIR}/usr/share/install-resume-dep"
"#,
    )
    .unwrap();

    let main_dir = plans.join("install-resume-main");
    fs::create_dir_all(&main_dir).unwrap();
    fs::write(
        main_dir.join("plan.toml"),
        format!(
            r#"
name = "install-resume-main"
version = "1.0.0"
release = 1
description = "main"
license = "MIT"
arch = "x86_64"
link_deps = []
[pipeline.staging]
executor = "shell"
isolation = "none"
script = """
test -f "{}"
install -Dm644 /dev/null ${{STAGING_DIR}}/usr/share/install-resume-main
"""

[[output]]
name = "install-resume-main"
runtime_deps = ["install-resume-dep"]
"#,
            signal_path.display()
        ),
    )
    .unwrap();

    let config_path = temp.path().join("wright.toml");
    fs::write(
        &config_path,
        format!(
            r#"[general]
arch = "x86_64"
plans_dir = "{}"
packages_dir = "{}"
source_dir = "{}"
db_path = "{}"
logs_dir = "{}"
executors_dir = "/etc/wright/executors"

[build]
work_dir = "{}"
default_isolation = "none"
ccache = false

[network]
download_timeout = 300
retry_count = 3
"#,
            plans.display(),
            parts.display(),
            sources.display(),
            state.join("wright.db").display(),
            logs.display(),
            build.display(),
        ),
    )
    .unwrap();

    let first = Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&config_path)
        .arg("install")
        .arg("--root")
        .arg(&root)
        .arg("install-resume-main")
        .arg("--deps")
        .output()
        .unwrap();

    assert!(
        !first.status.success(),
        "first install should fail to leave a resumable session"
    );
    assert!(
        root.join("usr/share/install-resume-dep").exists(),
        "dependency batch should have been installed before failure"
    );
    assert!(
        !root.join("usr/share/install-resume-main").exists(),
        "main target should not be installed before resume"
    );

    fs::write(&signal_path, "ok").unwrap();

    // Rerunning the same command auto-resumes — no --resume flag needed
    // under the workflow model.
    let second = Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&config_path)
        .arg("install")
        .arg("--root")
        .arg(&root)
        .arg("install-resume-main")
        .arg("--deps")
        .output()
        .unwrap();

    assert!(
        second.status.success(),
        "resume install failed: stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(root.join("usr/share/install-resume-main").exists());
}

#[tokio::test]
async fn test_install_resolve_build_set_includes_runtime_deps() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let plans = temp.path().join("plans");
    let parts = temp.path().join("parts");
    let state = temp.path().join("wright");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&plans).unwrap();
    fs::create_dir_all(&parts).unwrap();
    fs::create_dir_all(&state).unwrap();

    let db_path = state.join("wright.db");

    let wayland_dir = plans.join("wayland");
    fs::create_dir_all(&wayland_dir).unwrap();
    fs::write(
        wayland_dir.join("plan.toml"),
        r#"
name = "wayland"
version = "1.22.0"
release = 1
description = "Wayland"
license = "MIT"
arch = "x86_64"
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "mkdir -p ${STAGING_DIR}/usr/lib"
"#,
    )
    .unwrap();

    let utils_dir = plans.join("wayland-utils");
    fs::create_dir_all(&utils_dir).unwrap();
    fs::write(
        utils_dir.join("plan.toml"),
        r#"
name = "wayland-utils"
version = "1.2.0"
release = 1
description = "Wayland utils"
license = "MIT"
arch = "x86_64"
link_deps = []
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "mkdir -p ${STAGING_DIR}/usr/bin"

[[output]]
name = "wayland-utils"
runtime_deps = ["wayland"]
"#,
    )
    .unwrap();

    let mut config = GlobalConfig::default();
    config.general.packages_dir = parts;
    config.general.db_path = db_path.clone();
    config.general.plans_dir = plans.clone();

    let opts = wright::resolve::ResolveOptions {
        deps: wright::resolve::DepDomain::ALL,
        rdeps: wright::resolve::DepDomain::empty(),
        match_policies: vec![wright::resolve::MatchPolicy::Missing],
        deps_depth: Some(0),
        rdeps_depth: Some(0),
        include_targets: true,
        preserve_targets: false,
        ..Default::default()
    };

    let build_set = wright::resolve::resolve_build_set(
        &config,
        &config.general.db_path,
        vec!["wayland-utils".to_string()],
        opts,
    )
    .await
    .unwrap()
    .names;

    println!("Build set: {:?}", build_set);
    assert!(
        build_set.contains(&"wayland".to_string()),
        "wayland (runtime dep) should be in build set, got: {:?}",
        build_set
    );
    assert!(
        build_set.contains(&"wayland-utils".to_string()),
        "wayland-utils should be in build set"
    );
}

#[test]
fn test_install_installs_runtime_dependencies() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let plans = temp.path().join("plans");
    let parts = temp.path().join("parts");
    let sources = temp.path().join("sources");
    let state = temp.path().join("wright");
    let logs = temp.path().join("logs");
    let build = temp.path().join("build");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&plans).unwrap();
    fs::create_dir_all(&parts).unwrap();
    fs::create_dir_all(&sources).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&build).unwrap();

    let wayland_dir = plans.join("wayland");
    fs::create_dir_all(&wayland_dir).unwrap();
    fs::write(
        wayland_dir.join("plan.toml"),
        r#"
name = "wayland"
version = "1.22.0"
release = 1
description = "Wayland"
license = "MIT"
arch = "x86_64"
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 /dev/null ${STAGING_DIR}/usr/share/wayland-installed"
"#,
    )
    .unwrap();

    let utils_dir = plans.join("wayland-utils");
    fs::create_dir_all(&utils_dir).unwrap();
    fs::write(
        utils_dir.join("plan.toml"),
        r#"
name = "wayland-utils"
version = "1.2.0"
release = 1
description = "Wayland utils"
license = "MIT"
arch = "x86_64"
link_deps = []
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 /dev/null ${STAGING_DIR}/usr/share/wayland-utils-installed"

[[output]]
name = "wayland-utils"
runtime_deps = ["wayland"]
"#,
    )
    .unwrap();

    let config_path = temp.path().join("wright.toml");
    fs::write(
        &config_path,
        format!(
            r#"[general]
arch = "x86_64"
plans_dir = "{}"
packages_dir = "{}"
source_dir = "{}"
db_path = "{}"
logs_dir = "{}"
executors_dir = "/etc/wright/executors"

[build]
work_dir = "{}"
default_isolation = "none"
ccache = false

[network]
download_timeout = 300
retry_count = 3
"#,
            plans.display(),
            parts.display(),
            sources.display(),
            state.join("wright.db").display(),
            logs.display(),
            build.display(),
        ),
    )
    .unwrap();

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_wright"))
        .arg("--config")
        .arg(&config_path)
        .arg("install")
        .arg("--root")
        .arg(&root)
        .arg("wayland-utils")
        .arg("--deps")
        .output()
        .unwrap();

    println!("stdout: {}", String::from_utf8_lossy(&output.stdout));
    println!("stderr: {}", String::from_utf8_lossy(&output.stderr));

    assert!(
        output.status.success(),
        "install failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        root.join("usr/share/wayland-installed").exists(),
        "runtime dependency 'wayland' should be installed"
    );
    assert!(
        root.join("usr/share/wayland-utils-installed").exists(),
        "target 'wayland-utils' should be installed"
    );
}

/// The whole family, end to end and through the real CLI: a plan whose only
/// change is a file bundled beside `plan.toml`.
///
/// `wright upgrade` must select it (ADR-0055), the source tree must be
/// re-materialized rather than reused from the charge marker (ADR-0054), the
/// CAS and every stage checkpoint must miss, and the new bytes must reach the
/// target root. The final revert is the sharpest case: the reverted content is
/// already a warm CAS entry, and publishing it must *replace* the archive
/// sitting in `parts_dir` under the same version-triple name rather than trust
/// it.
#[test]
fn test_editing_a_bundled_source_file_is_rebuilt_and_redeployed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let plans = temp.path().join("plans");
    let parts = temp.path().join("parts");
    let sources = temp.path().join("sources");
    let store = temp.path().join("store");
    let state = temp.path().join("wright");
    let logs = temp.path().join("logs");
    let build = temp.path().join("build");
    for dir in [
        &root, &plans, &parts, &sources, &store, &state, &logs, &build,
    ] {
        fs::create_dir_all(dir).unwrap();
    }

    let plan_dir = plans.join("unit-pkg");
    fs::create_dir_all(&plan_dir).unwrap();
    let unit = plan_dir.join("unit.svc");
    fs::write(&unit, "ExecStart=/bin/old\n").unwrap();
    // plan.toml is written once and never touched again.
    fs::write(
        plan_dir.join("plan.toml"),
        r#"
name = "unit-pkg"
version = "1.0.0"
release = 1
description = "packages a bundled unit file"
license = "MIT"
arch = "x86_64"

[[sources]]
type = "local"
path = "unit.svc"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 unit.svc ${STAGING_DIR}/etc/unit.svc"
"#,
    )
    .unwrap();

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
executors_dir = "/etc/wright/executors"

[build]
work_dir = "{}"
default_isolation = "none"
ccache = false

[network]
download_timeout = 300
retry_count = 3
"#,
            plans.display(),
            parts.display(),
            store.display(),
            sources.display(),
            state.join("wright.db").display(),
            logs.display(),
            build.display(),
        ),
    )
    .unwrap();

    let wright = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_wright"))
            .arg("--config")
            .arg(&config_path)
            .args(args)
            .output()
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    let root_arg = root.display().to_string();
    let deployed = root.join("etc/unit.svc");

    // 1. Install the plan as authored.
    let (ok, stdout, stderr) = wright(&["install", "--root", &root_arg, "unit-pkg"]);
    assert!(ok, "install failed: stdout={stdout} stderr={stderr}");
    assert_eq!(
        fs::read_to_string(&deployed).unwrap(),
        "ExecStart=/bin/old\n"
    );

    // 2. Change only the bytes of the file bundled with the plan.
    fs::write(&unit, "ExecStart=/bin/new\n").unwrap();
    let (ok, stdout, stderr) = wright(&["upgrade", "--root", &root_arg, "unit-pkg"]);
    assert!(ok, "upgrade failed: stdout={stdout} stderr={stderr}");
    assert!(
        !stdout.contains("already up to date"),
        "a changed bundled source must select the plan: {stdout}"
    );
    assert_eq!(
        fs::read_to_string(&deployed).unwrap(),
        "ExecStart=/bin/new\n",
        "the edited file must reach the target root; stdout={stdout} stderr={stderr}"
    );

    // 3. Revert the edit. This content is already a warm CAS entry, so the
    //    delivery takes the cached path: the archive published into parts_dir
    //    must be the cached one, not the same-named archive from step 2.
    fs::write(&unit, "ExecStart=/bin/old\n").unwrap();
    let (ok, stdout, stderr) = wright(&["upgrade", "--root", &root_arg, "unit-pkg"]);
    assert!(ok, "revert upgrade failed: stdout={stdout} stderr={stderr}");
    assert_eq!(
        fs::read_to_string(&deployed).unwrap(),
        "ExecStart=/bin/old\n",
        "a warm cache hit must publish the cached archive over the stale one; stdout={stdout} stderr={stderr}"
    );
}

mod folio_providers {
    use super::super::support::{Pty, TestRoot};
    use std::fs;
    use std::process::Command;
    use wright::database::{Origin, ReadOnlyDb};

    fn fixture() -> TestRoot {
        let root = TestRoot::new();
        let plans = root.dir.path().join("plans");
        for name in ["consumer", "host-lib"] {
            let dir = plans.join(name);
            fs::create_dir_all(&dir).unwrap();
            let deps = if name == "consumer" {
                r#"build_deps = ["host-lib"]"#
            } else {
                ""
            };
            fs::write(
                dir.join("plan.toml"),
                format!(
                    r#"
name = "{name}"
version = "1.0.0"
release = 1
description = "{name}"
license = "MIT"
arch = "x86_64"
{deps}
[pipeline.staging]
executor = "shell"
isolation = "none"
script = "install -Dm644 /dev/null ${{STAGING_DIR}}/usr/share/{name}"
"#
                ),
            )
            .unwrap();
        }
        fs::create_dir_all(plans.join("folios")).unwrap();
        write_folio(&root, "1.0", "");
        root
    }

    fn write_folio(root: &TestRoot, version: &str, extra: &str) {
        fs::write(
            root.dir.path().join("plans/folios/base.toml"),
            format!(
                r#"
[folio]
name = "base"
version = "1"
plans = ["consumer"]
[[provide]]
name = "host-lib"
version = "{version}"
{extra}
"#
            ),
        )
        .unwrap();
    }

    fn args(root: &TestRoot) -> [&str; 6] {
        [
            "--root",
            root.root().to_str().unwrap(),
            "--db",
            root.db_path.to_str().unwrap(),
            "install",
            "@base",
        ]
    }

    fn decline(root: &TestRoot) {
        let mut pty = Pty::open(100, 24);
        let mut child = Command::new(env!("CARGO_BIN_EXE_wright"))
            .arg("--config")
            .arg(&root.config)
            .args(args(root))
            .stdin(pty.stdio())
            .stdout(pty.stdio())
            .stderr(pty.stdio())
            .spawn()
            .unwrap();
        pty.close_slave();
        pty.write(b"n\n");
        let bytes = pty.read_all();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!child.wait().unwrap().success(), "{text}");
        assert!(text.contains("1 external declaration"), "{text}");
        assert!(text.contains("Transaction cancelled"), "{text}");
    }

    #[tokio::test]
    async fn preview_cancel_and_confirm_share_the_provider_overlay() {
        let root = fixture();
        let mut preview = args(&root).to_vec();
        preview.push("--dry-run");
        let output = root.run_ok(&preview);
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(
            text.contains("consumer") && text.contains("1 plan"),
            "{text}"
        );
        assert!(text.contains("provide     host-lib  1.0"), "{text}");
        assert!(!root.db_path.exists());

        decline(&root);
        assert!(!root.db_path.exists());
        assert!(!root.root().join("usr/share/consumer").exists());

        root.run_ok(&args(&root));
        assert!(root.root().join("usr/share/consumer").is_file());
        assert!(!root.root().join("usr/share/host-lib").exists());
        let db = ReadOnlyDb::open_read_only(&root.db_path).await.unwrap();
        let provider = db.get_package_with_plan("host-lib").await.unwrap().unwrap();
        assert_eq!(provider.origin, Origin::External);
        assert_eq!(provider.version, "1.0");

        // The external version can be the only change in a converged system.
        write_folio(&root, "2.0", "");
        decline(&root);
        assert_eq!(
            db.get_plan("host-lib").await.unwrap().unwrap().version,
            "1.0"
        );
        root.run_ok(&args(&root));
        assert_eq!(
            db.get_plan("host-lib").await.unwrap().unwrap().version,
            "2.0"
        );
        let unchanged = root.run_ok(&preview);
        assert!(!String::from_utf8_lossy(&unchanged.stderr).contains("provide     host-lib"));
    }

    #[test]
    fn failed_resolution_never_registers_providers() {
        let root = fixture();
        let mut targets = args(&root).to_vec();
        targets.push("not-found");
        let failed = root.run(&targets);
        assert!(!failed.status.success());
        assert!(!root.db_path.exists());

        write_folio(&root, "1", "[[provide]]\nname = 'host-lib'\nversion = '2'");
        let conflict = root.run(&args(&root));
        assert!(!conflict.status.success());
        assert!(
            String::from_utf8_lossy(&conflict.stderr).contains("conflicting external versions")
        );
        assert!(!root.db_path.exists());
    }

    #[tokio::test]
    async fn collision_is_rejected_in_preview_and_execution_without_partial_changes() {
        let root = fixture();
        root.seed(&[("installed", &["owned"])]).await;
        write_folio(&root, "1", "[[provide]]\nname = 'installed'\nversion = '2'");
        for dry_run in [true, false] {
            let mut cmd = args(&root).to_vec();
            if dry_run {
                cmd.push("--dry-run");
            }
            let failed = root.run(&cmd);
            assert!(!failed.status.success());
            let text = String::from_utf8_lossy(&failed.stderr);
            assert!(text.contains("before providing"), "{text}");
            let db = ReadOnlyDb::open_read_only(&root.db_path).await.unwrap();
            assert!(db.get_provided_packages().await.unwrap().is_empty());
            assert_eq!(
                db.get_plan("installed").await.unwrap().unwrap().version,
                "1.0.0"
            );
        }
    }
}

mod package_set_handoff {
    use super::super::support::TestRoot;
    use std::fs;
    use wright::database::ReadOnlyDb;

    fn write_split_plan(root: &TestRoot, name: &str, version: &str, tag: &str) {
        let dir = root.dir.path().join("plans").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plan.toml"),
            format!(
                r#"
name = "{name}"
version = "{version}"
release = 1
description = "split handoff fixture"
license = "MIT"
arch = "x86_64"

[[output]]
name = "{name}"
description = "primary binary"
include = ["/usr/bin/**"]

[[output]]
name = "{name}-doc"
description = "documentation"
include = ["/usr/share/**"]

[pipeline.staging]
executor = "shell"
isolation = "none"
script = """
install -dm755 "${{STAGING_DIR}}/usr/bin" "${{STAGING_DIR}}/usr/share/{name}"
printf '%s\n' "{tag}" > "${{STAGING_DIR}}/usr/bin/{name}"
printf '%s\n' "{tag}-doc" > "${{STAGING_DIR}}/usr/share/{name}/README"
"""
"#
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn package_set_installs_exact_digest_ignoring_newer_inventory_and_rejects_tampering() {
        let root = TestRoot::new();
        write_split_plan(&root, "widget", "1.0.0", "from-set-v1");

        // Reject exporting inside managed storage directories.
        let inside_parts = root.dir.path().join("parts/bad-set");
        let rejected = root.run(&[
            "build",
            "--package",
            "--package-set",
            inside_parts.to_str().unwrap(),
            "widget",
        ]);
        assert!(!rejected.status.success());
        assert!(!inside_parts.exists());

        // Export a format-1 package set outside managed directories.
        let set_dir = root.dir.path().join("release-v1");
        let built = root.run_ok(&[
            "build",
            "--package",
            "--package-set",
            set_dir.to_str().unwrap(),
            "widget",
        ]);
        let stdout = String::from_utf8_lossy(&built.stdout);
        assert!(
            stdout.contains("widget-1.0.0-1-x86_64.wright.tar.zst"),
            "{stdout}"
        );
        assert!(
            stdout.contains("widget-doc-1.0.0-1-x86_64.wright.tar.zst"),
            "{stdout}"
        );
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(set_dir.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(manifest["format"], 1);
        assert_eq!(manifest["architecture"], "x86_64");
        assert_eq!(manifest["packages"].as_array().unwrap().len(), 2);

        // Re-exporting to the same existing directory must fail closed.
        let duplicate = root.run(&[
            "build",
            "--package",
            "--package-set",
            set_dir.to_str().unwrap(),
            "widget",
        ]);
        assert!(!duplicate.status.success());

        // Build a newer version of the same plan directly into parts_dir.
        write_split_plan(&root, "widget", "2.0.0", "from-inventory-v2");
        root.run_ok(&["build", "--package", "widget"]);
        assert!(
            root.dir
                .path()
                .join("parts/widget/widget-2.0.0-1-x86_64.wright.tar.zst")
                .is_file()
        );

        // Dry-run validates the set without creating the database or writing root.
        let preview = root.run_ok(&[
            "--root",
            root.root().to_str().unwrap(),
            "--db",
            root.db_path.to_str().unwrap(),
            "install",
            "--dry-run",
            "--package-set",
            set_dir.to_str().unwrap(),
        ]);
        let preview_err = String::from_utf8_lossy(&preview.stderr);
        assert!(preview_err.contains("install 2 archives"), "{preview_err}");
        assert!(!root.db_path.exists());

        // Installing the package set must install the exact v1 archives, never v2 from parts_dir.
        root.run_ok(&[
            "--root",
            root.root().to_str().unwrap(),
            "--db",
            root.db_path.to_str().unwrap(),
            "install",
            "--package-set",
            set_dir.to_str().unwrap(),
        ]);
        assert_eq!(
            fs::read_to_string(root.root().join("usr/bin/widget")).unwrap(),
            "from-set-v1\n"
        );
        assert_eq!(
            fs::read_to_string(root.root().join("usr/share/widget/README")).unwrap(),
            "from-set-v1-doc\n"
        );
        let db = ReadOnlyDb::open_read_only(&root.db_path).await.unwrap();
        assert_eq!(
            db.get_plan("widget").await.unwrap().unwrap().version,
            "1.0.0"
        );

        // Tampering with an archive in a fresh target must fail closed before DB creation.
        let target2 = root.dir.path().join("root2");
        let db2 = root.dir.path().join("db2/wright.db");
        fs::create_dir_all(&target2).unwrap();
        let archive = set_dir.join("widget/widget-1.0.0-1-x86_64.wright.tar.zst");
        let mut bytes = fs::read(&archive).unwrap();
        bytes[0] ^= 0xff;
        fs::write(&archive, &bytes).unwrap();
        let tampered = root.run(&[
            "--root",
            target2.to_str().unwrap(),
            "--db",
            db2.to_str().unwrap(),
            "install",
            "--package-set",
            set_dir.to_str().unwrap(),
        ]);
        assert!(!tampered.status.success());
        assert!(
            String::from_utf8_lossy(&tampered.stderr).contains("SHA-256 mismatch"),
            "{}",
            String::from_utf8_lossy(&tampered.stderr)
        );
        assert!(!db2.exists());
        assert!(!target2.join("usr/bin/widget").exists());

        // Symlinked package set root must also be rejected.
        let link = root.dir.path().join("set-link");
        std::os::unix::fs::symlink(&set_dir, &link).unwrap();
        let via_link = root.run(&[
            "--root",
            target2.to_str().unwrap(),
            "--db",
            db2.to_str().unwrap(),
            "install",
            "--package-set",
            link.to_str().unwrap(),
        ]);
        assert!(!via_link.status.success());
        assert!(!db2.exists());
    }

    #[test]
    fn partial_multi_output_package_set_does_not_count_as_complete_hit() {
        let root = TestRoot::new();
        write_split_plan(&root, "split", "1.0.0", "fresh");
        let full_set = root.dir.path().join("full-set");
        root.run_ok(&[
            "build",
            "--package",
            "--package-set",
            full_set.to_str().unwrap(),
            "split",
        ]);

        // Build a valid format-1 package set containing only one of the two outputs.
        let partial_dir = root.dir.path().join("partial-set");
        fs::create_dir_all(partial_dir.join("split")).unwrap();
        let archive_rel = "split/split-1.0.0-1-x86_64.wright.tar.zst";
        fs::copy(full_set.join(archive_rel), partial_dir.join(archive_rel)).unwrap();
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(full_set.join("manifest.json")).unwrap()).unwrap();
        manifest["packages"]
            .as_array_mut()
            .unwrap()
            .retain(|entry| entry["output"] == "split");
        fs::write(
            partial_dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let target = root.dir.path().join("offline-root");
        let repo = root.dir.path().join("plans");
        fs::create_dir_all(&target).unwrap();
        let failed = root.run(&[
            "provision",
            "--root",
            target.to_str().unwrap(),
            "--plans",
            repo.to_str().unwrap(),
            "--isolated-plans",
            "--allow-directory",
            "--allow-nonempty",
            "--min-free-mib",
            "0",
            "--package-set",
            partial_dir.to_str().unwrap(),
            "--no-build",
            "split",
        ]);
        assert!(
            !failed.status.success(),
            "missing second output must fail --no-build: {}",
            String::from_utf8_lossy(&failed.stderr)
        );
        assert!(!target.join("usr/bin/split").exists());
    }
}
