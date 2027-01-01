use super::support::TestRoot;
use std::fs;
use wright::package::archive::{read_archive_plansrc, read_pkginfo};

const SHARED: &str = r#"
name = "arch-test"
version = "1"
release = 1
description = "shared recipe"
license = "MIT"
arch = ["x86_64", "aarch64"]

[pipeline.staging]
executor = "shell"
isolation = "none"
script = '''
set -eu
test "$TARGET_TRIPLE" = "${ARCH}-unknown-linux-musl"
test "${TARGET_TRIPLE}" = "$ARCH-unknown-linux-musl"
mkdir -p "${STAGING_DIR}/usr/share"
printf '%s' "${ARCH}" > "${STAGING_DIR}/usr/share/arch-test"
'''
"#;

#[test]
fn one_recipe_and_shared_part_store_select_only_the_target_architecture() {
    let fixture = TestRoot::new();
    let base = fixture.dir.path();
    let recipe = base.join("plans/arch-test/plan.toml");
    fs::create_dir_all(recipe.parent().unwrap()).unwrap();
    fs::write(&recipe, SHARED).unwrap();
    let mut config = fs::read_to_string(&fixture.config).unwrap();
    config.push_str(
        r#"
[build.env]
TARGET_TRIPLE = "${ARCH}-unknown-linux-musl"
"#,
    );
    let parts = base.join("parts/arch-test");
    for arch in ["x86_64", "aarch64"] {
        fs::write(&fixture.config, config.replace("x86_64", arch)).unwrap();
        fixture.run_ok(&["build", "--package", "arch-test"]);
        let path = parts.join(format!("arch-test-1-1-{arch}.wright.tar.zst"));
        let metadata = read_pkginfo(&path).unwrap();
        assert_eq!(metadata.plan.arch, arch);
        assert_eq!(read_archive_plansrc(&path).unwrap().unwrap(), SHARED);
    }

    let root = fixture.root.to_str().unwrap();
    let x86 = parts.join("arch-test-1-1-x86_64.wright.tar.zst");
    fixture.run_ok(&["clean", "--stale"]);
    assert!(x86.exists());
    assert!(parts.join("arch-test-1-1-aarch64.wright.tar.zst").exists());
    let wrong = fixture.run(&[
        "--root",
        root,
        "install",
        "--force",
        "--nodeps",
        x86.to_str().unwrap(),
    ]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("architecture"));
    let installed = fixture.root.join("usr/share/arch-test");
    assert!(!installed.exists());
    fixture.run_ok(&["--root", root, "install", "--no-build", "arch-test"]);
    assert_eq!(fs::read_to_string(&installed).unwrap(), "aarch64");

    // A different target cannot reuse an already populated root.
    fs::write(&fixture.config, &config).unwrap();
    let wrong = fixture.run(&["--root", root, "install", "--force", x86.to_str().unwrap()]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("architecture"));
    assert_eq!(fs::read_to_string(&installed).unwrap(), "aarch64");
}

#[test]
fn unsupported_architecture_fails_before_build_and_install() {
    let fixture = TestRoot::new();
    let recipe = fixture.dir.path().join("plans/arch-test/plan.toml");
    fs::create_dir_all(recipe.parent().unwrap()).unwrap();
    fs::write(
        &recipe,
        SHARED.replace(r#"["x86_64", "aarch64"]"#, r#""aarch64""#),
    )
    .unwrap();
    for args in [
        vec!["build", "arch-test", "--package"],
        vec!["build", "arch-test", "--dry-run"],
        vec!["install", "--dry-run", "arch-test"],
    ] {
        let result = fixture.run(&args);
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && error.contains("architecture"),
            "{error}"
        );
    }
    assert!(!fixture.dir.path().join("build/arch-test-1").exists());
}
