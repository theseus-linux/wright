//! One upgrade is one registry commit, including its recovery decision.
use super::{
    Dependency, FileEntry, HistoryAction, HistoryStatus, InstalledDb, RegisterPlan, dependencies,
    files, plans,
};
use crate::error::{Result, WrightError};
use rusqlite::{TransactionBehavior, params};

pub struct PackageUpgrade<'a> {
    pub plan: RegisterPlan<'a>,
    pub package_id: i64,
    pub name: String,
    pub hash: String,
    pub source: super::PackageSource,
    pub deploy_scripts: Option<String>,
    pub files: Vec<FileEntry>,
    pub dependencies: Vec<Dependency>,
    pub conflicts: Vec<String>,
    pub replaces: Vec<String>,
    /// Original path, original owner and optional diversion path.
    pub shadows: Vec<(String, String, Option<String>)>,
}

impl InstalledDb {
    /// The caller moves its filesystem guard into the writer job. Dropping an
    /// awaiting future cannot roll back files while SQLite is still committing.
    /// On error, dropping the callback rolls the guard back.
    pub async fn commit_upgrade(
        &self,
        history_id: i64,
        upgrade: PackageUpgrade<'_>,
        on_commit: impl FnOnce() + Send + 'static,
    ) -> Result<()> {
        let register = plans::plan_writer(upgrade.plan)?;
        let id = upgrade.package_id;
        let source = upgrade.source.encode()?;
        self.write(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let plan_id = register(&tx)?;
            // Preserve the part identity, installed_at and installation origin.
            if tx.execute(
                "UPDATE packages SET plan_id=?1, package_hash=?2, deploy_scripts=?3, package_source=?6
                 WHERE id=?4 AND name=?5",
                params![plan_id, upgrade.hash, upgrade.deploy_scripts, id, upgrade.name, source],
            )? != 1 {
                return Err(WrightError::DatabaseError("upgrade target disappeared".into()));
            }
            for (path, owner, diverted) in upgrade.shadows {
                tx.execute(
                    "INSERT INTO shadowed_files (path, original_owner_id, shadowed_by_id, diverted_to)
                     VALUES (?1, (SELECT id FROM packages WHERE name=?2), ?3, ?4)",
                    params![path, owner, id, diverted],
                )?;
            }
            tx.execute("DELETE FROM files WHERE package_id=?1", [id])?;
            files::insert_file_rows(&tx, id, &upgrade.files)?;
            tx.execute("DELETE FROM dependencies WHERE package_id=?1", [id])?;
            dependencies::insert_dependencies(&tx, id, &upgrade.dependencies)?;
            tx.execute("DELETE FROM conflicts WHERE package_id=?1", [id])?;
            dependencies::insert_conflicts(&tx, id, &upgrade.conflicts)?;
            tx.execute("DELETE FROM replaces WHERE package_id=?1", [id])?;
            dependencies::insert_replaces(&tx, id, &upgrade.replaces)?;

            if tx.execute(
                "UPDATE history SET status=?1 WHERE id=?2 AND action=?3 AND package_name=?4
                 AND new_hash=?5 AND status=?6",
                params![HistoryStatus::Completed, history_id, HistoryAction::Upgrade,
                        upgrade.name, upgrade.hash, HistoryStatus::Pending],
            )? != 1 {
                return Err(WrightError::DatabaseError("missing pending upgrade history".into()));
            }
            tx.commit()?;
            on_commit();
            Ok(())
        }).await
    }

    /// An archive hash can be identical before and after a forced reinstall.
    /// Only the history row committed with the entire registry projection
    /// identifies whether this particular operation reached its commit point.
    pub async fn upgrade_committed(
        &self,
        history_id: i64,
        name: &str,
        hash: Option<&str>,
    ) -> Result<bool> {
        let name = name.to_owned();
        let hash = hash.map(str::to_owned);
        self.read(move |conn| {
            let status: HistoryStatus = conn.query_row(
                "SELECT status FROM history WHERE id=?1 AND action=?2 AND package_name=?3 AND new_hash IS ?4",
                params![history_id, HistoryAction::Upgrade, name, hash],
                |row| row.get(0),
            )?;
            Ok(status == HistoryStatus::Completed)
        }).await
    }
}
