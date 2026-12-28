//! Plan repository layout and tier policy through the CLI (ADR-0066).

use std::fs;
use std::path::Path;

use super::support::TestRoot;

fn write_plan(path: &Path, name: &str, extra: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        format!(
            "name = \"{name}\"\nversion = \"1.0.0\"\nrelease = 1\ndescription = \"repository fixture\"\nlicense = \"MIT\"\narch = \"x86_64\"\n{extra}"
        ),
    )
    .unwrap();
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn lint_enforces_sharded_layout_and_tier_policy() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    fs::write(
        plans.join("repo.toml"),
        "name = \"official\"\nlayout = \"sharded-v1\"\n\n[tiers]\ncore = [\"core\"]\ntesting = [\"core\", \"testing\"]\n",
    )
    .unwrap();
    write_plan(
        &plans.join("plans/ex/exp/plan.toml"),
        "exp",
        "tier = \"testing\"\n",
    );
    let base = plans.join("plans/ba/base/plan.toml");
    write_plan(&base, "base", "tier = \"core\"\nbuild_deps = [\"exp\"]\n");

    let failed = harness.run(&["lint"]);
    assert!(!failed.status.success(), "tier violation must fail lint");
    let report = stdout(&failed);
    assert!(
        report.contains("[L007] error") && report.contains("'exp' (tier 'testing')"),
        "{report}"
    );

    // Fixing the edge makes the repository clean; a sharded point lookup
    // still resolves the target.
    write_plan(&base, "base", "tier = \"core\"\n");
    harness.run_ok(&["lint"]);
    harness.run_ok(&["lint", "base"]);

    // A plan outside its shard is invisible by name and a lint error.
    write_plan(
        &plans.join("plans/net/curl/plan.toml"),
        "curl",
        "tier = \"core\"\n",
    );
    let misplaced = harness.run(&["lint", "base"]);
    assert!(!misplaced.status.success());
    let report = stdout(&misplaced);
    assert!(
        report.contains("[L006] error") && report.contains("plans/cu/curl/plan.toml"),
        "{report}"
    );
}

#[test]
fn duplicate_plan_names_in_one_root_are_rejected() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    write_plan(&plans.join("a/dup/plan.toml"), "dup", "");
    write_plan(&plans.join("b/dup/plan.toml"), "dup", "");

    let output = harness.run(&["lint", "dup"]);
    assert!(!output.status.success());
    let combined = format!(
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("duplicate plan name 'dup'")
            && combined.contains("a/dup/plan.toml")
            && combined.contains("b/dup/plan.toml"),
        "{combined}"
    );
}

#[test]
fn lint_checks_folios_in_the_plan_repository() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    write_plan(&plans.join("glibc/plan.toml"), "glibc", "");
    let folio = plans.join("folios/base.toml");
    fs::create_dir_all(folio.parent().unwrap()).unwrap();
    fs::write(
        &folio,
        "[folio]\nname = \"base\"\nversion = \"1\"\nplans = [\"glibc\", \"ghost\"]\n",
    )
    .unwrap();

    let failed = harness.run(&["lint"]);
    assert!(
        !failed.status.success(),
        "unknown folio plan must fail lint"
    );
    let report = stdout(&failed);
    assert!(
        report.contains("[L011] error") && report.contains("'@base' lists 'ghost'"),
        "{report}"
    );

    fs::write(
        &folio,
        "[folio]\nname = \"base\"\nversion = \"1\"\nplans = [\"glibc\"]\n",
    )
    .unwrap();
    harness.run_ok(&["lint"]);
}

fn lint_json(harness: &TestRoot, args: &[&str], expected_success: bool) -> serde_json::Value {
    let mut argv = vec!["lint", "--json"];
    argv.extend_from_slice(args);
    let output = harness.run(&argv);
    assert_eq!(
        output.status.success(),
        expected_success,
        "stdout={} stderr={}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["error_count"] == 0, expected_success);
    report
}

fn codes(report: &serde_json::Value) -> Vec<&str> {
    report["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect()
}

#[test]
fn strict_lint_checks_source_pins_and_local_inputs_only_on_selected_plans() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    let legacy = plans.join("legacy/plan.toml");
    write_plan(
        &legacy,
        "legacy",
        r#"
[[sources]]
type = "http"
url = "https://example.invalid/archive"
sha256 = "SKIP"
[[sources]]
type = "http"
url = "https://example.invalid/other"
[[sources]]
type = "http"
url = "https://example.invalid/third"
sha256 = "xyz"
[[sources]]
type = "git"
url = "https://example.invalid/git"
ref = "main"
[[sources]]
type = "git"
url = "https://example.invalid/unpinned"
[[sources]]
type = "local"
path = "missing.patch"
[[sources]]
type = "local"
path = "link"
[[sources]]
type = "local"
path = "."
"#,
    );
    fs::write(plans.join("outside"), "").unwrap();
    std::os::unix::fs::symlink("../outside", plans.join("legacy/link")).unwrap();
    write_plan(
        &plans.join("app/plan.toml"),
        "app",
        r#"
build_deps = ["legacy"]
[[sources]]
type = "http"
url = "https://example.invalid/archive"
sha256 = "123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0"
[[sources]]
type = "git"
url = "https://example.invalid/git"
ref = "abcdef0123456789abcdef0123456789abcdef01"
[[sources]]
type = "local"
path = "${NAME}.patch"
"#,
    );
    fs::write(plans.join("app/app.patch"), "").unwrap();

    let ordinary = lint_json(&harness, &[], true);
    assert_eq!(ordinary["strict"], false);
    let selected = lint_json(&harness, &["--strict", "app"], true);
    assert_eq!(selected["linted"], 1);
    assert_eq!(selected["strict"], true);
    let all = lint_json(&harness, &["--strict"], false);
    assert_eq!(all["linted"], 2);
    assert_eq!(
        codes(&all),
        [
            "L014", "L014", "L014", "L015", "L015", "L016", "L016", "L016"
        ]
    );
    assert_eq!(all["diagnostics"][0]["plan"], "legacy");
    assert_eq!(all, lint_json(&harness, &["--strict"], false));
    assert!(!harness.db_path.exists());
}

#[test]
fn strict_lint_checks_transitive_and_incoming_edges_and_scopes_provides() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    let app = plans.join("app/plan.toml");
    write_plan(&app, "app", "build_deps = ['lib']\n");
    write_plan(
        &plans.join("lib/plan.toml"),
        "lib",
        "[[output]]\nruntime_deps = ['external >= 2']\n",
    );
    fs::create_dir_all(plans.join("folios")).unwrap();
    fs::write(
        plans.join("folios/base.toml"),
        r#"
[folio]
name = "base"
version = "1"
plans = ["app"]
[[provide]]
name = "external"
version = "2"
"#,
    )
    .unwrap();

    let ordinary = lint_json(&harness, &[], true);
    assert_eq!(ordinary["warning_count"], 1);
    assert_eq!(ordinary["diagnostics"][0]["level"], "warning");
    let strict = lint_json(&harness, &["--strict", "app"], false);
    assert_eq!(codes(&strict), ["L012"]);
    assert_eq!(strict["diagnostics"][0]["plan"], "lib");
    assert_eq!(strict["diagnostics"][0]["level"], "error");
    lint_json(&harness, &["--strict", "@base"], true);
    write_plan(
        &plans.join("caller/plan.toml"),
        "caller",
        "link_deps = ['app:old', 'app >= 2']\n",
    );
    let incoming = lint_json(&harness, &["--strict", "@base"], false);
    assert_eq!(codes(&incoming), ["L013", "L013"]);
    assert_eq!(incoming["diagnostics"][0]["plan"], "caller");
}

#[test]
fn strict_lint_rejects_unschedulable_cycles_including_partial_mvp_breaks() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    write_plan(&plans.join("a/plan.toml"), "a", "build_deps = ['b']\n");
    write_plan(&plans.join("b/plan.toml"), "b", "build_deps = ['a']\n");
    write_plan(&plans.join("seed/plan.toml"), "seed", "");
    let ordinary = lint_json(&harness, &[], true);
    assert_eq!(ordinary["cycles"], serde_json::json!([["a", "b"]]));
    let strict = lint_json(&harness, &["--strict", "a"], false);
    assert_eq!(codes(&strict), ["L017"]);
    fs::write(plans.join("a/mvp.toml"), "build_deps = ['missing']\n").unwrap();
    assert_eq!(
        codes(&lint_json(&harness, &["--strict", "a"], false)),
        ["L012"]
    );
    fs::write(plans.join("a/mvp.toml"), "build_deps = ['seed']\n").unwrap();
    lint_json(&harness, &["--strict", "a"], true);
    write_plan(&plans.join("b/plan.toml"), "b", "build_deps = ['a', 'c']\n");
    write_plan(&plans.join("c/plan.toml"), "c", "build_deps = ['b']\n");
    let partial = lint_json(&harness, &["--strict", "a"], false);
    assert_eq!(codes(&partial), ["L017"]);

    // The second cycle in the same component needs a separate pass.
    fs::write(plans.join("b/mvp.toml"), "build_deps = ['a']\n").unwrap();
    let resolved = lint_json(&harness, &["--strict", "a"], true);
    assert_eq!(resolved["cycles"], serde_json::json!([["a", "b", "c"]]));
    let report = stdout(&harness.run_ok(&["lint", "--strict", "a"]));
    assert!(report.contains("1 | a | b | yes"), "{report}");
    assert!(report.contains("1 | b | c | yes"), "{report}");

    // A retained edge from a:bootstrap to b now forms a cycle with
    // b -> a:bootstrap. Resolve b against the original plan name.
    write_plan(&plans.join("a/plan.toml"), "a", "build_deps = ['b', 'c']\n");
    write_plan(&plans.join("b/plan.toml"), "b", "build_deps = ['a']\n");
    write_plan(&plans.join("c/plan.toml"), "c", "build_deps = ['a']\n");
    fs::write(plans.join("a/mvp.toml"), "build_deps = ['b']\n").unwrap();
    fs::write(plans.join("b/mvp.toml"), "build_deps = ['seed']\n").unwrap();
    lint_json(&harness, &["--strict", "a"], true);
}

#[test]
fn strict_lint_handles_empty_invalid_and_missing_inputs_as_json() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    lint_json(&harness, &[], true);
    assert_eq!(codes(&lint_json(&harness, &["--strict"], false)), ["L019"]);
    assert_eq!(
        codes(&lint_json(&harness, &["--strict", "missing"], false)),
        ["L000"]
    );
    write_plan(
        &plans.join("broken/plan.toml"),
        "broken",
        "build_deps = 1\n",
    );
    assert!(codes(&lint_json(&harness, &["--strict"], false)).contains(&"L009"));
}

#[test]
fn strict_lint_validates_boot_paths_without_reading_a_target_filesystem() {
    let harness = TestRoot::new();
    let plans = harness.dir.path().join("plans");
    write_plan(&plans.join("app/plan.toml"), "app", "");
    let folio = plans.join("folios/base.toml");
    fs::create_dir_all(folio.parent().unwrap()).unwrap();
    let header = "[folio]\nname = 'base'\nversion = '1'\nplans = ['app']\n[boot]\n";
    for body in [
        "",
        "kernel = 'relative'",
        "required_paths = ['/../outside']",
    ] {
        fs::write(&folio, format!("{header}{body}")).unwrap();
        lint_json(&harness, &["@base"], true);
        assert_eq!(
            codes(&lint_json(&harness, &["--strict", "@base"], false)),
            ["L011"]
        );
    }
    fs::write(&folio, format!("{header}kernel = '/boot/nonexistent'")).unwrap();
    lint_json(&harness, &["--strict", "@base"], true);
}
