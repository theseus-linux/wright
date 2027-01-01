use super::{InstalledDb, NewPlan, NewPlanProvenance, ReadOnlyDb, RegisterPlan};
use crate::error::{Result, WrightError};
use rusqlite::params;

#[derive(Debug, Clone)]
pub struct PlanRecord {
    pub id: i64,
    pub name: String,
    pub version: String,
    pub release: i64,
    pub epoch: i64,
    pub arch: String,
    pub registered_at: Option<String>,
    /// SHA-256 of the plan source that produced the registered parts, from
    /// `.PKGINFO` `[provenance]`. NULL for packages created before ADR-0023.
    pub plan_checksum: Option<String>,
    /// Per-source content-address audit lines recorded in `.PKGINFO`
    /// `[provenance]` when the registered parts were sealed (ADR-0023,
    /// ADR-0055). `plan_checksum` covers only `plan.toml`; these cover the
    /// sources it references, including files bundled beside it.
    pub source_checksums: Option<Vec<String>>,
}

impl PlanRecord {
    pub fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let raw_source_checksums: Option<String> = row.get(8)?;
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            version: row.get(2)?,
            release: row.get(3)?,
            epoch: row.get(4)?,
            arch: row.get(5)?,
            registered_at: row.get(6)?,
            plan_checksum: row.get(7)?,
            // A column this code did not write is audit data of unknown shape;
            // treat it as absent rather than failing the read (ADR-0043).
            source_checksums: raw_source_checksums
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok()),
        })
    }
}

const PLAN_COLUMNS: &str =
    "id, name, version, release, epoch, arch, registered_at, plan_checksum, source_checksums";

impl ReadOnlyDb {
    /// A root may contain architecture-independent and external packages,
    /// but its deployed machine-specific parts must share one target.
    pub async fn check_target_arch(&self, arch: &str) -> Result<()> {
        let arch = arch.to_owned();
        self.read(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT pl.name, pl.arch FROM plans pl JOIN packages p ON p.plan_id = pl.id
                 WHERE pl.arch NOT IN (?1, 'any') AND p.origin != 'external' LIMIT 1"
            )?;
            let mut rows = stmt.query(params![arch])?;
            if let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                let installed: String = row.get(1)?;
                return Err(WrightError::InstallError(format!(
                    "installed plan {name} has architecture {installed}, target architecture is {arch}"
                )));
            }
            Ok(())
        }).await
    }

    pub async fn get_plan(&self, name: &str) -> Result<Option<PlanRecord>> {
        let name = name.to_string();
        self.read(move |conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {PLAN_COLUMNS} FROM plans WHERE name = ?1"))?;
            let mut rows = stmt.query(params![name])?;
            if let Some(row) = rows.next()? {
                Ok(Some(PlanRecord::from_row(row)?))
            } else {
                Ok(None)
            }
        })
        .await
    }

    pub async fn get_plan_by_id(&self, id: i64) -> Result<Option<PlanRecord>> {
        self.read(move |conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {PLAN_COLUMNS} FROM plans WHERE id = ?1"))?;
            let mut rows = stmt.query(params![id])?;
            if let Some(row) = rows.next()? {
                Ok(Some(PlanRecord::from_row(row)?))
            } else {
                Ok(None)
            }
        })
        .await
    }

    pub async fn list_plans(&self) -> Result<Vec<PlanRecord>> {
        self.read(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {PLAN_COLUMNS} FROM plans ORDER BY name"))?;
            let rows = stmt.query_map([], PlanRecord::from_row)?;
            let mut plans = Vec::new();
            for r in rows {
                plans.push(r?);
            }
            Ok(plans)
        })
        .await
    }

    pub async fn get_packages_by_plan_id(
        &self,
        plan_id: i64,
    ) -> Result<Vec<super::InstalledPackage>> {
        use super::PACKAGE_COLUMNS;
        let sql = format!(
            "SELECT {} FROM packages WHERE plan_id = ?1 ORDER BY name",
            PACKAGE_COLUMNS
        );
        self.read(move |conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params![plan_id], super::InstalledPackage::from_row)?;
            let mut parts = Vec::new();
            for r in rows {
                parts.push(r?);
            }
            Ok(parts)
        })
        .await
    }

    pub async fn get_plan_id_by_name(&self, name: &str) -> Result<Option<i64>> {
        let name = name.to_string();
        self.read(move |conn| {
            let mut stmt = conn.prepare("SELECT id FROM plans WHERE name = ?1")?;
            let mut rows = stmt.query(params![name])?;
            if let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                Ok(Some(id))
            } else {
                Ok(None)
            }
        })
        .await
    }
}

impl InstalledDb {
    pub async fn insert_plan(&self, plan: NewPlan<'_>) -> Result<i64> {
        let name = plan.name.to_string();
        let version = plan.version.to_string();
        let release = plan.release as i64;
        let epoch = plan.epoch as i64;
        let arch = plan.arch.to_string();

        self.write(move |conn| {
            let res = conn.execute(
                "INSERT INTO plans (name, version, release, epoch, arch)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![name, version, release, epoch, arch],
            );
            match res {
                Ok(_) => Ok(conn.last_insert_rowid()),
                Err(e) => {
                    if let rusqlite::Error::SqliteFailure(ref err, _) = e
                        && err.code == rusqlite::ErrorCode::ConstraintViolation
                    {
                        return Err(WrightError::DatabaseError(format!(
                            "plan '{}' already registered",
                            name
                        )));
                    }
                    Err(WrightError::context("failed to insert plan", e))
                }
            }
        })
        .await
    }

    /// Ensure a plan is registered in the database from part metadata.
    /// If the plan already exists, updates its version metadata to match the part.
    pub async fn ensure_plan_registered(&self, registration: RegisterPlan<'_>) -> Result<i64> {
        let register = plan_writer(registration)?;
        self.write(move |conn| {
            let tx = conn.transaction()?;
            let id = register(&tx)?;
            tx.commit()?;
            Ok(id)
        })
        .await
    }

    /// Mirror the `[provenance]` section of `.PKGINFO` onto the plan row
    /// (ADR-0023). Descriptive audit data; parts sealed before ADR-0023 have
    /// no provenance and leave the columns NULL.
    pub async fn set_plan_provenance(
        &self,
        plan_id: i64,
        provenance: NewPlanProvenance<'_>,
    ) -> Result<()> {
        let source_checksums = serde_json::to_string(&provenance.source_checksums)
            .map_err(|e| WrightError::context("serialize source_checksums", e))?;
        let plan_checksum = provenance.plan_checksum.map(|s| s.to_string());
        let wright_version = provenance.wright_version.to_string();
        let isolation = provenance.isolation.to_string();

        self.write(move |conn| {
            conn.execute(
                "UPDATE plans SET plan_checksum = ?1, source_checksums = ?2,
                        wright_version = ?3, isolation = ?4 WHERE id = ?5",
                params![
                    plan_checksum,
                    source_checksums,
                    wright_version,
                    isolation,
                    plan_id
                ],
            )
            .map_err(|e| WrightError::context("failed to set plan provenance", e))?;
            Ok(())
        })
        .await
    }
}

/// Own the inputs before dispatching to the database writer. Deploy and upgrade
/// use the same projection, including when a part is reparented to a new plan.
pub(super) fn plan_writer(
    registration: RegisterPlan<'_>,
) -> Result<impl FnOnce(&rusqlite::Connection) -> Result<i64> + use<>> {
    let plan = registration.plan;
    let (name, version, arch) = (
        plan.name.to_owned(),
        plan.version.to_owned(),
        plan.arch.to_owned(),
    );
    let (release, epoch) = (plan.release, plan.epoch);
    let provenance = registration
        .provenance
        .map(|p| {
            Ok::<_, WrightError>((
                p.plan_checksum.map(str::to_owned),
                serde_json::to_string(p.source_checksums)
                    .map_err(|e| WrightError::context("serialize source_checksums", e))?,
                p.wright_version.to_owned(),
                p.isolation.to_owned(),
            ))
        })
        .transpose()?;
    Ok(move |conn: &rusqlite::Connection| {
        let id: i64 = conn.query_row(
            "INSERT INTO plans (name, version, release, epoch, arch) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET version=excluded.version, release=excluded.release,
             epoch=excluded.epoch, arch=excluded.arch RETURNING id",
            params![name, version, release, epoch, arch],
            |row| row.get(0),
        )?;
        if let Some((checksum, sources, wright, isolation)) = provenance {
            conn.execute(
                "UPDATE plans SET plan_checksum=?1, source_checksums=?2, wright_version=?3,
                 isolation=?4 WHERE id=?5",
                params![checksum, sources, wright, isolation, id],
            )?;
        }
        Ok(id)
    })
}
