//! Installed-part persistence and lookup.

use super::{
    InstalledDb, InstalledPackage, NewPackage, Origin, PACKAGE_COLUMNS, PackageWithPlan, ReadOnlyDb,
};
use crate::error::{Result, WrightError};
use rusqlite::params;
use std::collections::BTreeMap;

const PART_WITH_PLAN_SQL: &str = "
    SELECT
        p.id, p.name, p.plan_id, p.installed_at, p.package_hash, p.deploy_scripts, p.origin,
        pl.name as plan_name, pl.version, pl.release, pl.epoch, pl.arch
    FROM packages p
    INNER JOIN plans pl ON p.plan_id = pl.id
";

/// A provider cannot replace a real package or change a plan that owns
/// real outputs. Preview and commit use the same checks, including the
/// multi-output case where no output is named after the plan.
fn pending_provides(
    conn: &rusqlite::Connection,
    provides: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut check = conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM packages WHERE name = ?1 AND origin != 'external'),
                EXISTS(SELECT 1 FROM plans pl JOIN packages p ON p.plan_id = pl.id
                       WHERE pl.name = ?1 AND p.origin != 'external'),
                EXISTS(SELECT 1 FROM plans pl JOIN packages p ON p.plan_id = pl.id
                       WHERE pl.name = ?1 AND p.name = ?1 AND p.origin = 'external'
                       AND pl.version = ?2)",
    )?;
    let mut pending = BTreeMap::new();
    for (name, version) in provides {
        let (occupied, deployed, current): (bool, bool, bool) = check
            .query_row(params![name, version], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        if occupied {
            return Err(WrightError::PackageAlreadyInstalled(format!(
                "{name} is already installed; uninstall it before providing"
            )));
        }
        if deployed {
            return Err(WrightError::PackageAlreadyInstalled(format!(
                "plan '{name}' has deployed parts; remove it first (`wright remove {name}`) before providing it externally"
            )));
        }
        if !current {
            pending.insert(name, version);
        }
    }
    Ok(pending)
}

impl ReadOnlyDb {
    /// Validate the external declarations without writing to the registry.
    pub async fn pending_provides(
        &self,
        provides: BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>> {
        if provides.is_empty() {
            return Ok(provides);
        }
        self.read(move |conn| pending_provides(conn, provides))
            .await
    }

    pub async fn get_package(&self, name: &str) -> Result<Option<InstalledPackage>> {
        let sql = format!("SELECT {} FROM packages WHERE name = ?1", PACKAGE_COLUMNS);
        let name = name.to_string();
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params![name])?;
            if let Some(row) = rows.next()? {
                Ok(Some(InstalledPackage::from_row(row)?))
            } else {
                Ok(None)
            }
        })
        .await
    }

    pub async fn get_package_with_plan(&self, name: &str) -> Result<Option<PackageWithPlan>> {
        let sql = format!("{} WHERE p.name = ?1", PART_WITH_PLAN_SQL);
        let name = name.to_string();
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params![name])?;
            if let Some(row) = rows.next()? {
                Ok(Some(PackageWithPlan::from_row(row)?))
            } else {
                Ok(None)
            }
        })
        .await
    }

    pub async fn list_packages(&self) -> Result<Vec<PackageWithPlan>> {
        let sql = format!("{} ORDER BY p.name", PART_WITH_PLAN_SQL);
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], PackageWithPlan::from_row)?;
            let mut parts = Vec::new();
            for r in rows {
                parts.push(r?);
            }
            Ok(parts)
        })
        .await
    }

    pub async fn get_root_packages(&self) -> Result<Vec<PackageWithPlan>> {
        let sql = format!(
            "{} WHERE p.name NOT IN (SELECT DISTINCT depends_on FROM dependencies) ORDER BY p.name",
            PART_WITH_PLAN_SQL
        );
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], PackageWithPlan::from_row)?;
            let mut parts = Vec::new();
            for r in rows {
                parts.push(r?);
            }
            Ok(parts)
        })
        .await
    }

    pub async fn get_orphan_packages(&self) -> Result<Vec<PackageWithPlan>> {
        let sql = format!(
            "{} WHERE p.origin = 'dependency' AND p.name NOT IN (
                SELECT depends_on FROM dependencies
            )",
            PART_WITH_PLAN_SQL
        );
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], PackageWithPlan::from_row)?;
            let mut parts = Vec::new();
            for r in rows {
                parts.push(r?);
            }
            Ok(parts)
        })
        .await
    }

    pub async fn get_provided_packages(&self) -> Result<Vec<PackageWithPlan>> {
        let sql = format!(
            "{} WHERE p.origin = 'external' ORDER BY p.name",
            PART_WITH_PLAN_SQL
        );
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], PackageWithPlan::from_row)?;
            let mut parts = Vec::new();
            for r in rows {
                parts.push(r?);
            }
            Ok(parts)
        })
        .await
    }

    pub async fn get_packages_by_plan(&self, plan_name: &str) -> Result<Vec<PackageWithPlan>> {
        let sql = format!("{} WHERE pl.name = ?1 ORDER BY p.name", PART_WITH_PLAN_SQL);
        let plan_name = plan_name.to_string();
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![plan_name], PackageWithPlan::from_row)?;
            let mut parts = Vec::new();
            for r in rows {
                parts.push(r?);
            }
            Ok(parts)
        })
        .await
    }
}

impl InstalledDb {
    pub async fn insert_package(&self, part: NewPackage<'_>) -> Result<i64> {
        self.insert_package_with_source(part, None).await
    }

    pub async fn insert_package_with_source(
        &self,
        part: NewPackage<'_>,
        source: Option<&super::PackageSource>,
    ) -> Result<i64> {
        let source = source.map(super::PackageSource::encode).transpose()?;
        let name = part.name.to_string();
        let plan_id = part.plan_id;
        let package_hash = part.package_hash.map(|s| s.to_string());
        let deploy_scripts = part.deploy_scripts.map(|s| s.to_string());
        let origin = part.origin;

        self.write(move |conn| {
            // Remove any external placeholder with this name before inserting the real record.
            conn.execute(
                "DELETE FROM packages WHERE name = ?1 AND origin = 'external'",
                params![name],
            )
            .map_err(|e| WrightError::context("failed to clear external placeholder", e))?;

            let res = conn.execute(
                "INSERT INTO packages (name, plan_id, package_hash, deploy_scripts, origin, package_source)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![name, plan_id, package_hash, deploy_scripts, origin, source],
            );

            match res {
                Ok(_) => Ok(conn.last_insert_rowid()),
                Err(e) => {
                    if let rusqlite::Error::SqliteFailure(ref err, _) = e
                        && err.code == rusqlite::ErrorCode::ConstraintViolation
                    {
                        return Err(WrightError::PackageAlreadyInstalled(name));
                    }
                    Err(WrightError::context("failed to insert package", e))
                }
            }
        })
        .await
    }

    pub async fn provide_package(&self, name: &str, version: &str) -> Result<()> {
        self.provide_packages(BTreeMap::from([(name.to_owned(), version.to_owned())]))
            .await
    }

    /// Recheck all declarations in one writer transaction so a conflict or
    /// write failure never leaves a partially registered set of providers.
    pub async fn provide_packages(&self, provides: BTreeMap<String, String>) -> Result<()> {
        if provides.is_empty() {
            return Ok(());
        }
        self.write(move |conn| {
            let tx = conn.transaction()?;
            for (name, version) in pending_provides(&tx, provides)? {
                let plan_id: i64 = tx.query_row(
                    "INSERT INTO plans (name, version, release, epoch, arch)
                     VALUES (?1, ?2, 0, 0, 'any')
                     ON CONFLICT(name) DO UPDATE SET version = excluded.version
                     RETURNING id",
                    params![name, version],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "INSERT INTO packages (name, plan_id, package_hash, deploy_scripts, origin)
                     VALUES (?1, ?2, NULL, NULL, 'external')
                     ON CONFLICT(name) DO UPDATE SET plan_id = excluded.plan_id",
                    params![name, plan_id],
                )
                .map_err(|e| WrightError::context("failed to register external package", e))?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    pub async fn update_package(&self, part: NewPackage<'_>) -> Result<()> {
        let name = part.name.to_string();
        let plan_id = part.plan_id;
        let package_hash = part.package_hash.map(|s| s.to_string());
        let deploy_scripts = part.deploy_scripts.map(|s| s.to_string());
        let origin = part.origin;

        self.write(move |conn| {
            let rows_affected = conn.execute(
                "UPDATE packages SET plan_id = ?1, package_hash = ?2, deploy_scripts = ?3, origin = ?4,
                    package_source = CASE WHEN plan_id=?1 AND package_hash IS ?2 THEN package_source END
                 WHERE name = ?5",
                params![plan_id, package_hash, deploy_scripts, origin, name],
            )
            .map_err(|e| WrightError::context("failed to update package", e))?;

            if rows_affected == 0 {
                return Err(WrightError::PackageNotFound(name));
            }
            Ok(())
        })
        .await
    }

    pub async fn remove_package(&self, name: &str) -> Result<()> {
        let name = name.to_string();
        self.write(move |conn| {
            // Find package_id and plan_id first
            let plan_info: Option<i64> = {
                let mut stmt = conn.prepare("SELECT plan_id FROM packages WHERE name = ?1")?;
                let mut rows = stmt.query(params![name])?;
                if let Some(r) = rows.next()? {
                    Some(r.get(0)?)
                } else {
                    None
                }
            };

            let rows_affected = conn
                .execute("DELETE FROM packages WHERE name = ?1", params![name])
                .map_err(|e| WrightError::context("failed to remove package", e))?;

            if rows_affected == 0 {
                return Err(WrightError::PackageNotFound(name));
            }

            if let Some(plan_id) = plan_info {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM packages WHERE plan_id = ?1",
                    params![plan_id],
                    |r| r.get(0),
                )?;
                if count == 0 {
                    let _ = conn.execute("DELETE FROM plans WHERE id = ?1", params![plan_id]);
                }
            }

            Ok(())
        })
        .await
    }

    pub async fn set_origin(&self, name: &str, new_origin: Origin) -> Result<()> {
        let name = name.to_string();
        self.write(move |conn| {
            // Check existing
            let mut check = conn.prepare("SELECT origin FROM packages WHERE name = ?1")?;
            let mut rows = check.query(params![name])?;
            if let Some(row) = rows.next()? {
                let existing: Origin = row.get(0)?;
                if existing == Origin::External || new_origin <= existing {
                    return Ok(());
                }
            }
            drop(rows);
            drop(check);

            conn.execute(
                "UPDATE packages SET origin = ?1 WHERE name = ?2",
                params![new_origin, name],
            )
            .map_err(|e| WrightError::context("failed to set origin", e))?;
            Ok(())
        })
        .await
    }
}
