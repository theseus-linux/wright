//! Identify the selected plan root before building. A configured local root
//! still has an identity when there is no clean Git commit to attribute to it.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::config::GlobalConfig;
use crate::error::Result;
use wright_plan::repo::RepoDescriptor;
use wright_registry::database::{PackageSource, SourceKind};

struct Location {
    root: PathBuf,
    repo: Option<String>,
    path: Option<String>,
}

fn location(config: &GlobalConfig, path: &Path) -> Result<Option<Location>> {
    let path = path.canonicalize()?;
    // Canonicalize both sides so a symlink escaping its configured root
    // cannot inherit that root's repository binding.
    let configured = config
        .plan_dirs()
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count());
    let root = configured.or_else(|| {
        path.ancestors()
            .skip(1)
            .find(|dir| dir.join("repo.toml").is_file() || dir.join(".git").is_dir())
            .map(Path::to_owned)
    });
    let Some(root) = root else { return Ok(None) };
    let repo = config
        .repos
        .iter()
        .find(|r| r.path.canonicalize().ok().as_deref() == Some(root.as_path()))
        .map(|r| r.name.clone());
    let repo = match repo {
        Some(name) => Some(name),
        None => RepoDescriptor::load(&root)?.map(|d| d.name),
    };
    let path = path
        .strip_prefix(&root)
        .ok()
        .and_then(Path::to_str)
        .map(str::to_owned);
    Ok(Some(Location { root, repo, path }))
}

/// Stable, advisory identity for portable archives. Prefer the repository's
/// own descriptor to a machine-specific alias, and omit anonymous roots.
pub(crate) fn recipe_location(
    config: Option<&GlobalConfig>,
    plan_dir: Option<&Path>,
) -> Result<Option<(String, String)>> {
    let Some(dir) = plan_dir else { return Ok(None) };
    let path = dir.join("plan.toml");
    if !path.is_file() {
        return Ok(None);
    }
    let file = path.canonicalize()?;
    for root in file.ancestors().skip(1) {
        if let Some(desc) = RepoDescriptor::load(root)? {
            let relative = file.strip_prefix(root).ok().and_then(Path::to_str);
            return Ok(relative.map(|path| (desc.name, path.to_owned())));
        }
        if root.join(".git").exists() {
            break;
        }
    }
    let Some(config) = config else {
        return Ok(None);
    };
    Ok(location(config, &file)?.and_then(|loc| loc.repo.zip(loc.path)))
}

pub fn plan_repo(config: &GlobalConfig, path: &Path) -> Result<Option<String>> {
    Ok(location(config, path)?.and_then(|loc| loc.repo))
}

/// Reuse the clean checkout inspection once per root in a deployment.
#[derive(Default)]
pub(crate) struct PlanSources {
    revisions: HashMap<PathBuf, Option<String>>,
}

impl PlanSources {
    pub(crate) fn archive(
        &self,
        config: &GlobalConfig,
        path: &Path,
        arch: &str,
    ) -> Result<PackageSource> {
        let mut source = PackageSource::archive(arch);
        if let Some(loc) = location(config, path)? {
            source.repo = loc.repo;
            source.path = loc.path;
        }
        Ok(source)
    }

    pub(crate) fn resolve(
        &mut self,
        config: &GlobalConfig,
        path: &Path,
        arch: &str,
    ) -> Result<PackageSource> {
        let mut source = PackageSource {
            kind: SourceKind::Source,
            ..PackageSource::archive(arch)
        };
        if let Some(loc) = location(config, path)? {
            source.repo = loc.repo;
            source.path = loc.path;
            source.revision = self
                .revisions
                .entry(loc.root)
                .or_insert_with_key(|root| super::sync::clean_revision(root))
                .clone();
        }
        Ok(source)
    }
}

pub fn plan_source(config: &GlobalConfig, path: &Path, arch: &str) -> Result<PackageSource> {
    PlanSources::default().resolve(config, path, arch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use wright_config::RepoConfig;

    #[test]
    fn configured_root_and_clean_only_revision() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let plan = root.join("demo/plan.toml");
        fs::create_dir(root.join("demo")).unwrap();
        fs::write(&plan, "release=1").unwrap();
        let mut config = GlobalConfig::default();
        config.repos.push(RepoConfig {
            name: "demo-repo".into(),
            path: root.into(),
            sync: None,
        });
        let current = || plan_source(&config, &plan, "x86_64").unwrap();
        let local = current();
        assert_eq!(local.kind, SourceKind::Source);
        assert_eq!(local.repo.as_deref(), Some("demo-repo"));
        assert_eq!(local.path.as_deref(), Some("demo/plan.toml"));
        assert_eq!(local.revision, None);

        let git = |args: &[&str]| {
            let cmd = Command::new("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(cmd.status.success(), "{cmd:?}");
            String::from_utf8(cmd.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "demo"]);
        assert_eq!(current().revision, Some(git(&["rev-parse", "HEAD"])));
        fs::write(&plan, "release=2").unwrap();
        assert_eq!(current().revision, None);
        git(&["add", "."]);
        assert_eq!(current().revision, None);
    }
}
