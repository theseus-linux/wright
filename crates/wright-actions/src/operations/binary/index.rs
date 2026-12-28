//! A release pin authenticates the checksum list, then the index, then each archive.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use wright_config::{BinaryRepository, NetworkConfig};
use wright_model::version::{Version, parse_dependency_ref};
use wright_part::archive::{read_archive_plansrc, read_partinfo};
use wright_plan::manifest::is_valid_name;

use super::{invalid, transport::fetch};
use crate::error::{Result, WrightError};
use crate::util::checksum::sha256_bytes;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    format: u32,
    repo: String,
    arch: String,
    packages: Vec<Package>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Package {
    pub name: String,
    pub version: String,
    pub epoch: u32,
    pub release: u32,
    pub sha256: String,
    size: u64,
    plan_checksum: String,
    runtime_deps: Vec<String>,
    link_deps: Vec<String>,
}

pub(super) struct Catalog {
    pub packages: BTreeMap<String, Package>,
    pub forward: BTreeMap<String, BTreeSet<String>>,
    pub consumers: BTreeMap<String, BTreeSet<String>>,
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

// Parse the canonical two-space inventory, never file names supplied by a mirror.
fn index_digest(sums: &str) -> Result<&str> {
    let mut names = BTreeSet::new();
    let mut index = None;
    for row in sums.lines() {
        let Some((hash, name)) = row.split_once("  ") else {
            return Err(invalid("invalid release checksum list"));
        };
        if !valid_digest(hash)
            || name.is_empty()
            || !names.insert(name)
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(invalid("malformed or duplicate release checksum"));
        }
        if name == "binary-index.json" {
            index = Some(hash);
        }
    }
    index.ok_or_else(|| invalid("release lacks binary-index.json"))
}

impl Catalog {
    pub async fn load(
        source: &BinaryRepository,
        release: &str,
        network: &NetworkConfig,
        arch: &str,
        dir: &Path,
    ) -> Result<Self> {
        let prefix = format!("releases/{release}");
        let sums = dir.join("SHA256SUMS");
        fetch(
            network,
            &source.base,
            &format!("{prefix}/SHA256SUMS"),
            release,
            1 << 20,
            &sums,
        )
        .await?;
        let inventory = std::fs::read_to_string(sums)?;
        let index = dir.join("binary-index.json");
        fetch(
            network,
            &source.base,
            &format!("{prefix}/binary-index.json"),
            index_digest(&inventory)?,
            16 << 20,
            &index,
        )
        .await?;
        let index: Index = serde_json::from_slice(&std::fs::read(index)?)
            .map_err(|e| WrightError::context("parse binary-index.json", e))?;
        if !matches!(index.format, 1 | 2)
            || index.arch != arch
            || index.repo != source.repo
            || index.packages.is_empty()
        {
            return Err(invalid(
                "binary index format, repository or architecture mismatch",
            ));
        }
        let mut packages = BTreeMap::new();
        let mut hashes = BTreeSet::new();
        for pkg in index.packages {
            if !is_valid_name(&pkg.name)
                || pkg.release == 0
                || !(1..=4_u64 << 30).contains(&pkg.size)
                || !valid_digest(&pkg.sha256)
                || !valid_digest(&pkg.plan_checksum)
                || !hashes.insert(pkg.sha256.clone())
                || packages.contains_key(&pkg.name)
                || !pkg.version.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(invalid(format!(
                    "invalid or duplicate binary package {:?}",
                    pkg.name
                )));
            }
            Version::parse(&pkg.version)?;
            packages.insert(pkg.name.clone(), pkg);
        }
        let mut forward = BTreeMap::new();
        let mut consumers = BTreeMap::<String, BTreeSet<String>>::new();
        for (name, pkg) in &packages {
            let mut dependencies = BTreeSet::new();
            // Only runtime edges survive in the installed registry. An
            // unrecorded link provider could be removed as an orphan.
            if pkg
                .link_deps
                .iter()
                .any(|dep| !pkg.runtime_deps.contains(dep))
            {
                return Err(invalid(format!("unrecorded link dependency for {name}")));
            }
            for spec in &pkg.runtime_deps {
                let (reference, constraint) = parse_dependency_ref(spec)?;
                let dep = reference.plan();
                let provider = packages
                    .get(dep)
                    .ok_or_else(|| invalid(format!("missing {spec} required by {name}")))?;
                if dep == name
                    || reference.output().is_some_and(|out| out != dep)
                    || constraint.is_some_and(|c| {
                        !crate::transaction::constraint_satisfied(
                            &c,
                            &provider.version,
                            &format!("{}-{}", provider.version, provider.release),
                        )
                    })
                {
                    return Err(invalid(format!("unsatisfied {spec} required by {name}")));
                }
                dependencies.insert(dep.to_string());
                consumers
                    .entry(dep.to_string())
                    .or_default()
                    .insert(name.clone());
            }
            forward.insert(name.clone(), dependencies);
        }
        Ok(Self {
            packages,
            forward,
            consumers,
        })
    }
}

impl Package {
    pub async fn stage(
        &self,
        source: &BinaryRepository,
        release: &str,
        network: &NetworkConfig,
        arch: &str,
        dir: &Path,
    ) -> Result<(PathBuf, Vec<String>)> {
        let name = format!("{}.wright.tar.zst", self.sha256);
        let path = dir.join(&name);
        let remote = format!("releases/{release}/parts/{name}");
        fetch(
            network,
            &source.base,
            &remote,
            &self.sha256,
            self.size,
            &path,
        )
        .await?;
        let info = read_partinfo(&path)?;
        let plan =
            read_archive_plansrc(&path)?.ok_or_else(|| invalid("binary archive lacks .PLANSRC"))?;
        #[derive(Deserialize)]
        struct Links {
            #[serde(default)]
            link_deps: Vec<String>,
        }
        let links: Links =
            toml::from_str(&plan).map_err(|e| WrightError::context("parse binary .PLANSRC", e))?;
        if path.metadata()?.len() != self.size
            || info.name != self.name
            || info.plan.name != self.name
            || info.plan.version != self.version
            || info.plan.release != self.release
            || info.plan.epoch != self.epoch
            || info.plan.arch != arch
            || info.runtime_deps != self.runtime_deps
            || links.link_deps != self.link_deps
            || !info.replaces.is_empty()
            || !info.conflicts.is_empty()
            || sha256_bytes(plan.as_bytes()) != self.plan_checksum
            || info.provenance.is_none_or(|p| {
                p.isolation != "strict"
                    || p.plan_checksum.as_deref() != Some(self.plan_checksum.as_str())
            })
        {
            return Err(invalid(format!(
                "unsupported or inconsistent binary archive for {}",
                self.name
            )));
        }
        Ok((path, info.backup_files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_requires_one_authenticated_index() {
        let hash = "a".repeat(64);
        let row = format!("{hash}  binary-index.json\n");
        assert_eq!(index_digest(&row).unwrap(), hash);
        for bad in [
            row.repeat(2),
            row.replace("  ", " "),
            row.replace("binary-", "../binary-"),
            row.replace(&hash, "unknown"),
        ] {
            assert!(index_digest(&bad).is_err());
        }
    }
}
