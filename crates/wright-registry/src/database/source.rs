//! Delivery provenance belongs to a specific installed part and its bytes.
//! It is independent of the manual/dependency flag used for orphan cleanup.
use super::ReadOnlyDb;
use crate::error::{Result, WrightError};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Source,
    Binary,
    Archive,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Binary => "binary",
            Self::Archive => "archive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageSource {
    pub kind: SourceKind,
    pub repo: Option<String>,
    /// Each output retains its own snapshot key across a partially committed
    /// split-plan upgrade, even if the shared plan row has already advanced.
    pub plan_checksum: Option<String>,
    pub revision: Option<String>,
    /// Immutable binary inventory digest, distinct from the plan release number.
    pub release: Option<String>,
    pub channel: Option<String>,
    pub arch: String,
    /// Repository-relative recipe path. No host paths or remote credentials.
    pub path: Option<String>,
    /// Source tree digest from authenticated release metadata.
    pub snapshot: Option<String>,
}

impl PackageSource {
    pub fn archive(arch: &str) -> Self {
        Self {
            kind: SourceKind::Archive,
            repo: None,
            plan_checksum: None,
            revision: None,
            release: None,
            channel: None,
            arch: arch.to_owned(),
            path: None,
            snapshot: None,
        }
    }

    pub(super) fn encode(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|e| WrightError::context("serialize package source", e))
    }
}

impl ReadOnlyDb {
    /// Legacy records and external placeholders have no delivery information.
    pub async fn get_package_source(&self, name: &str) -> Result<Option<PackageSource>> {
        if self.schema_version < 21 {
            return Ok(None);
        }
        let name = name.to_owned();
        self.read(move |conn| {
            let text: Option<String> = conn
                .query_row(
                    "SELECT package_source FROM packages WHERE name=?1",
                    [name],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            text.map(|s| {
                serde_json::from_str(&s)
                    .map_err(|e| WrightError::context("invalid installed package source", e))
            })
            .transpose()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{InstalledDb, NewPackage, NewPlan, Origin, RebuiltPackage, RebuiltPlan};
    use std::collections::HashMap;

    #[tokio::test]
    async fn repair_preserves_only_the_identical_artifact() {
        let db = InstalledDb::open_in_memory().await.unwrap();
        let plan_id = db
            .insert_plan(NewPlan {
                name: "demo",
                arch: "x86_64",
                ..Default::default()
            })
            .await
            .unwrap();
        let source = PackageSource {
            kind: SourceKind::Binary,
            repo: Some("repo".into()),
            ..PackageSource::archive("x86_64")
        };
        db.insert_package_with_source(
            NewPackage {
                name: "demo",
                plan_id,
                package_hash: Some("v1"),
                ..Default::default()
            },
            Some(&source),
        )
        .await
        .unwrap();
        let mut plan = RebuiltPlan {
            name: "demo".into(),
            version: "1.0".into(),
            release: 1,
            epoch: 0,
            arch: "x86_64".into(),
            plan_checksum: None,
            source_checksums: vec![],
            wright_version: None,
            isolation: None,
            parts: vec![RebuiltPackage {
                name: "demo".into(),
                package_hash: Some("v1".into()),
                origin: Origin::Manual,
                files: vec![],
                dependencies: vec![],
                conflicts: vec![],
                replaces: vec![],
            }],
        };
        db.rebuild_registry(vec![plan.clone()], HashMap::new())
            .await
            .unwrap();
        assert_eq!(db.get_package_source("demo").await.unwrap(), Some(source));
        plan.parts[0].package_hash = Some("v2".into());
        db.rebuild_registry(vec![plan], HashMap::new())
            .await
            .unwrap();
        assert_eq!(db.get_package_source("demo").await.unwrap(), None);
    }
}
