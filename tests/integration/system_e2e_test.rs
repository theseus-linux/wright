//! End-to-end install -> query -> remove in a disposable target root.
//!
//! This is the CLI system path without a host mutation: the plan tree, build
//! workspace, registry, and deployed files all live under a temporary root.

use std::fs;

use super::support::TestRoot;

const PLAN: &str = r#"
name = "hello-e2e"
version = "1.0.0"
release = 1
arch = "x86_64"
description = "system e2e fixture"
license = "MIT"

[pipeline.staging]
executor = "shell"
isolation = "none"
script = """
install -Dm755 /bin/true ${STAGING_DIR}/usr/bin/hello-e2e
"""
"#;

#[test]
fn install_query_remove_in_a_target_root() {
    let harness = TestRoot::new();
    let root = harness.root();
    // `install --root` reads plan sources from the host config but writes
    // artifacts, the registry, and deployed files into the target root.
    let plan_dir = harness.dir.path().join("plans/hello-e2e");
    fs::create_dir_all(&plan_dir).unwrap();
    fs::write(plan_dir.join("plan.toml"), PLAN).unwrap();
    let root_arg = root.to_str().expect("temporary root is UTF-8");

    let install = harness.run_ok(&["install", "hello-e2e", "--root", root_arg, "--yes"]);
    let install_log = String::from_utf8_lossy(&install.stderr);
    assert!(
        root.join("usr/bin/hello-e2e").exists(),
        "install did not deploy the file; log:\n{install_log}"
    );

    assert!(
        install_log.contains("installed   hello-e2e  1.0.0-1"),
        "{install_log}"
    );
    assert!(
        install_log.contains("\ndone        1 installed in "),
        "{install_log}"
    );
    assert!(!install_log.contains("\n\ndone        "), "{install_log}");
    assert!(!install_log.contains("built       "), "{install_log}");

    fs::write(plan_dir.join("plan.toml"), PLAN.replace("1.0.0", "1.1.0")).unwrap();
    let upgrade = harness.run_ok(&["upgrade", "hello-e2e", "--root", root_arg, "--yes"]);
    let log = String::from_utf8_lossy(&upgrade.stderr);
    assert!(
        log.contains("upgraded    hello-e2e  1.0.0-1 -> 1.1.0-1"),
        "{log}"
    );
    assert!(!log.contains("upgrading   "), "{log}");
    assert!(log.contains("\ndone        1 upgraded in "), "{log}");
    assert!(!log.contains("\n\ndone        "), "{log}");
    assert_eq!(log.matches("done        ").count(), 1, "{log}");

    // A single output named after its plan is listed as the bare plan name.
    let list = harness.run_ok(&["list", "--root", root_arg]);
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(
        listed.lines().any(|line| line.trim() == "hello-e2e"),
        "list did not report the deployed target: {listed}"
    );

    let files = harness.run_ok(&["info", "--root", root_arg, "hello-e2e", "--files"]);
    assert!(
        String::from_utf8_lossy(&files.stdout).contains("/usr/bin/hello-e2e"),
        "files did not report the deployed path: {}",
        String::from_utf8_lossy(&files.stdout)
    );

    let remove = harness.run_ok(&["remove", "--root", root_arg, "--yes", "hello-e2e"]);
    let remove_log = String::from_utf8_lossy(&remove.stderr);
    assert!(
        remove_log.contains("\ndone        1 removed in "),
        "{remove_log}"
    );
    assert!(!remove_log.contains("\n\ndone        "), "{remove_log}");
    assert!(
        !root.join("usr/bin/hello-e2e").exists(),
        "remove left the deployed file behind; log:\n{remove_log}"
    );

    let list = harness.run_ok(&["list", "--root", root_arg]);
    assert!(
        list.stdout.is_empty(),
        "registry still reports deployed parts: {}",
        String::from_utf8_lossy(&list.stdout)
    );
}

#[test]
fn build_reports_only_the_final_requested_result() {
    let harness = TestRoot::new();
    let plan_dir = harness.dir.path().join("plans/hello-e2e");
    fs::create_dir_all(&plan_dir).unwrap();
    fs::write(plan_dir.join("plan.toml"), PLAN).unwrap();
    for (args, verb) in [
        (vec!["build", "--fetch", "hello-e2e"], "fetched"),
        (
            vec!["build", "--fetch", plan_dir.to_str().unwrap()],
            "fetched",
        ),
        (vec!["build", "hello-e2e"], "built"),
        (vec!["build", "--package", "hello-e2e"], "packaged"),
        (
            vec!["build", "--package", plan_dir.to_str().unwrap()],
            "packaged",
        ),
    ] {
        let out = harness.run_ok(&args);
        let log = String::from_utf8_lossy(&out.stderr);
        let results: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|word| {
                matches!(
                    *word,
                    "fetched" | "built" | "packaged" | "installed" | "done"
                )
            })
            .collect();
        assert_eq!(results, [verb, "done"], "{log}");
        assert!(
            log.contains(&format!("\ndone        1 {verb} in ")),
            "{log}"
        );
        assert!(!log.contains("\n\ndone        "), "{log}");
    }
    let quiet = harness.run_ok(&["build", "--quiet", "hello-e2e"]);
    assert!(quiet.stderr.is_empty(), "{:?}", quiet.stderr);
    let preview = harness.run_ok(&["build", "--dry-run", "hello-e2e"]);
    assert!(!String::from_utf8_lossy(&preview.stderr).contains("done        "));
}

#[test]
fn seal_failure_never_publishes_success() {
    let harness = TestRoot::new();
    let plan_dir = harness.dir.path().join("plans/hello-e2e");
    fs::create_dir_all(&plan_dir).unwrap();
    let broken = PLAN.replace(
        "[pipeline.staging]",
        r#"[[output]]
name = "missing"
description = "does not claim the staged binary"
include = ["/usr/share/**"]

[pipeline.staging]"#,
    );
    fs::write(plan_dir.join("plan.toml"), broken).unwrap();
    for target in ["hello-e2e", plan_dir.to_str().unwrap()] {
        let out = harness.run(&["build", "--package", target]);
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{log}");
        assert!(log.contains("package     hello-e2e"), "{log}");
        assert!(log.contains("failed      1 failed in "), "{log}");
        assert!(
            !log.lines().any(|line| matches!(
                line.split_whitespace().next(),
                Some("packaged" | "built" | "done")
            )),
            "{log}"
        );
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn mixed_archive_install_counts_actual_changes() {
    let harness = TestRoot::new();
    let root = harness.root().to_str().unwrap();
    let build = |name: &str, version: &str| {
        let dir = harness.dir.path().join("plans").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("plan.toml"),
            PLAN.replace("hello-e2e", name).replace("1.0.0", version),
        )
        .unwrap();
        let out = harness.run_ok(&["build", "--package", name]);
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let first = build("first", "1.0.0");
    harness.run_ok(&["install", &first, "--root", root]);
    let upgraded = build("first", "2.0.0");
    let second = build("second", "1.0.0");
    let out = harness.run_ok(&["install", &upgraded, &second, "--root", root]);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        log.contains("upgraded    first  1.0.0-1 -> 2.0.0-1"),
        "{log}"
    );
    assert!(!log.contains("upgrading   "), "{log}");
    assert!(log.contains("installed   second  1.0.0-1"), "{log}");
    assert!(
        log.contains("done        1 installed, 1 upgraded in "),
        "{log}"
    );

    let same = harness.run_ok(&["install", &second, "--root", root]);
    let same_log = String::from_utf8_lossy(&same.stderr);
    assert!(
        same_log.contains("unchanged   second  1.0.0-1"),
        "{same_log}"
    );
    assert!(
        same_log.contains("\ndone        1 unchanged in "),
        "{same_log}"
    );
    assert!(!same_log.contains("\n\ndone        "), "{same_log}");

    let forced = harness.run_ok(&["install", "--force", &second, "--root", root]);
    let forced_log = String::from_utf8_lossy(&forced.stderr);
    assert!(
        forced_log.contains("replaced    second  1.0.0-1"),
        "{forced_log}"
    );
    assert!(!forced_log.contains("upgrading   "), "{forced_log}");
    assert!(
        forced_log.contains("\ndone        1 replaced in "),
        "{forced_log}"
    );
    assert!(!forced_log.contains("\n\ndone        "), "{forced_log}");
}
