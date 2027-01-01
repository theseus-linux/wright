use std::path::Path;

use crate::error::Result;
use crate::transaction::fs_tx::{FsIntent, FsTransaction};
use wright_registry::database::{
    HistoryAction, HistoryStatus, InstalledDb, PackageUpgrade, SessionContext,
};

/// A filesystem transaction bound to a pending history row.
///
/// This is the single entry point every mutating operation (install, upgrade,
/// remove) uses. It pairs an [`FsTransaction`] — the one filesystem engine —
/// with the audit row that the operation will settle:
///
/// - `commit()` marks history `completed` and discards the backup store.
/// - `rollback()` restores the filesystem and marks the history `rolled_back`.
/// - Dropping without finalising restores the filesystem and leaves the
///   history row `pending`, for startup recovery to settle.
pub struct TransactionContext<'a> {
    db: &'a InstalledDb,
    fs: Option<FsTransaction>,
    tx_id: i64,
    package_name: String,
    finalized: bool,
}

impl<'a> TransactionContext<'a> {
    /// Begin a transaction for `package_name`, labelled with its history row id
    /// so the journal directory is unique per operation.
    pub async fn begin(
        db: &'a InstalledDb,
        root_dir: &Path,
        action: HistoryAction,
        package_name: &str,
        old_version: Option<&str>,
        new_version: Option<&str>,
        session: SessionContext,
        old_hash: Option<&str>,
        new_hash: Option<&str>,
    ) -> Result<Self> {
        let tx_id = db
            .record_history(
                &session.id,
                &session.command,
                package_name,
                action,
                old_version,
                new_version,
                old_hash,
                new_hash,
                HistoryStatus::Pending,
                None,
            )
            .await?;

        let intent = match action {
            HistoryAction::Install => FsIntent::install(package_name, new_hash),
            HistoryAction::Upgrade => FsIntent::upgrade(package_name, new_hash),
            // A rollback reverts toward the old hash, like a removal of the
            // new state; recovery compares against `old_hash`.
            HistoryAction::Remove | HistoryAction::Rollback => {
                FsIntent::remove(package_name, old_hash)
            }
        };
        let fs = if matches!(action, HistoryAction::Upgrade) {
            FsTransaction::begin_upgrade(root_dir, tx_id, intent)?
        } else {
            FsTransaction::begin(root_dir, &tx_id.to_string(), &[intent])?
        };

        Ok(Self {
            db,
            fs: Some(fs),
            tx_id,
            package_name: package_name.to_string(),
            finalized: false,
        })
    }

    pub fn fs(&mut self) -> &mut FsTransaction {
        self.fs.as_mut().expect("active transaction")
    }

    pub(super) async fn commit_upgrade(mut self, upgrade: PackageUpgrade<'_>) -> Result<()> {
        self.fs().sync_upgrade()?;
        let mut fs = self.fs.take().expect("active transaction");
        self.finalized = true;
        // The writer owns rollback from this point, even if this task is cancelled.
        if let Err(error) = self
            .db
            .commit_upgrade(self.tx_id, upgrade, move || fs.commit())
            .await
        {
            self.db
                .update_history_status(self.tx_id, HistoryStatus::RolledBack)
                .await?;
            return Err(error.into());
        }
        Ok(())
    }

    pub async fn commit(mut self) -> Result<()> {
        self.db
            .update_history_status(self.tx_id, HistoryStatus::Completed)
            .await?;
        self.fs().commit();
        self.finalized = true;
        Ok(())
    }

    pub async fn rollback(mut self) -> Result<()> {
        self.fs().rollback_blocking();
        self.db
            .update_history_status(self.tx_id, HistoryStatus::RolledBack)
            .await?;
        self.finalized = true;
        Ok(())
    }

    pub fn package_name(&self) -> &str {
        &self.package_name
    }

    pub fn db(&self) -> &InstalledDb {
        self.db
    }
}

impl<'a> Drop for TransactionContext<'a> {
    fn drop(&mut self) {
        // The FsTransaction's own Drop restores the filesystem; here we only
        // note that finalisation did not happen, leaving the history row
        // pending for startup recovery to settle.
        if !self.finalized {
            tracing::warn!(
                event = "transaction.dropped_unfinalized",
                package_name = %self.package_name,
                "Transaction dropped without commit/rollback; filesystem restored, history left pending"
            );
        }
    }
}
