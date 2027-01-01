//! A consistent registry snapshot for reproducible read-only images.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use super::migrations::CURRENT_DB_VERSION;
use crate::error::{Result, StateError};

/// Copy committed state, including committed WAL frames, to a *new* database.
/// Preserve plan ownership, checksums, history and session grouping. The
/// launcher keeps its original database and operational timestamps.
pub fn export_image_registry(source: &Path, output: &Path, epoch: u32) -> Result<()> {
    // Even a read-only SQLite connection may create or modify -shm and
    // -wal next to a WAL database. Only open SQLite on the private copy.
    let workspace = tempfile::tempdir_in(output.parent().unwrap_or(Path::new(".")))?;
    let private = workspace.path().join("source.db");
    copy_offline_registry(source, &private)?;
    let db = Connection::open_with_flags(&private, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != CURRENT_DB_VERSION {
        return Err(StateError::DatabaseError(format!(
            "image registry schema is v{version}, expected v{CURRENT_DB_VERSION}"
        )));
    }
    let dest = output.to_str().ok_or_else(|| {
        StateError::DatabaseError("image registry output path must be UTF-8".into())
    })?;
    db.execute("VACUUM INTO ?1", [dest])?;
    drop(db);

    let mut snapshot = Connection::open_with_flags(output, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let tx = snapshot.transaction()?;
    let pending: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery_transactions
            WHERE status NOT IN ('completed','rolled_back'))",
        [],
        |row| row.get(0),
    )?;
    if pending {
        return Err(StateError::DatabaseError(
            "cannot export an image with unfinished delivery transactions".into(),
        ));
    }

    for statement in [
        "UPDATE plans SET registered_at=datetime(?1,'unixepoch') WHERE registered_at IS NOT NULL",
        "UPDATE packages SET installed_at=datetime(?1,'unixepoch') WHERE installed_at IS NOT NULL",
        "UPDATE shadowed_files SET timestamp=datetime(?1,'unixepoch') WHERE timestamp IS NOT NULL",
        "UPDATE delivery_transactions SET created_at=datetime(?1,'unixepoch'), updated_at=datetime(?1,'unixepoch')",
        // Materialize before updating so a replacement ID cannot collide
        // with a source session ID partway through the statement.
        "WITH sessions AS MATERIALIZED (
            SELECT session_id, printf('%016x', min(id)) AS stable_id FROM history GROUP BY session_id
         )
         UPDATE history SET timestamp=datetime(?1,'unixepoch'),
            session_id=(SELECT stable_id FROM sessions WHERE session_id=history.session_id)",
    ] {
        tx.execute(statement, [epoch])?;
    }
    canonicalize_ids(&tx)?;
    tx.commit()?;
    // Repack after updating the copy, removing free pages and old text.
    snapshot.execute_batch("VACUUM")?;
    Ok(())
}

/// Copy the main file and any committed WAL frames together. SQLite
/// reconstructs its shared-memory index in the private workspace. Never
/// create locks or follow a sidecar symlink in the source image.
fn copy_offline_registry(source: &Path, private: &Path) -> Result<()> {
    use wright_lock::{LockIdentity, lock_dir_from_db};

    let name = source
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("database");
    let lock_path = lock_dir_from_db(source).join(LockIdentity::Database(name).file_name());
    let lock = open_existing(&lock_path)?;
    if let Some(lock) = &lock {
        lock.try_lock_shared().map_err(|e| {
            StateError::context(
                "image registry is in use, finish deployment before exporting",
                e,
            )
        })?;
    }

    // A standalone registry can arrive without Wright's advisory lock.
    // Check for changes during the copy, including WAL creation/removal.
    let files = ["", "-wal", "-journal"].map(|suffix| {
        let mut path = source.as_os_str().to_owned();
        path.push(suffix);
        let mut dest = private.as_os_str().to_owned();
        dest.push(suffix);
        (path, dest)
    });
    let identity = || {
        files
            .iter()
            .map(|(path, _)| match std::fs::symlink_metadata(path) {
                Ok(m) => Ok(Some((m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            })
            .collect::<io::Result<Vec<_>>>()
    };
    let before = identity()?;
    for (path, dest) in &files {
        if let Some(mut file) = open_existing(Path::new(path))? {
            io::copy(&mut file, &mut File::create_new(dest)?)?;
        }
    }
    if before != identity()? {
        return Err(StateError::DatabaseError(
            "image registry changed during export".into(),
        ));
    }
    Ok(())
}

fn open_existing(path: &Path) -> io::Result<Option<File>> {
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) if file.metadata()?.is_file() => Ok(Some(file)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected regular registry file {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Parallel deployment can assign different row IDs to the same logical
/// records. Reorder the private snapshot and its foreign keys together.
/// All SQL identifiers are constants from the current registry schema.
fn canonicalize_ids(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.pragma_update(None, "defer_foreign_keys", true)?;
    tx.execute_batch("CREATE TEMP TABLE ids(old INTEGER PRIMARY KEY, new INTEGER UNIQUE)")?;
    let reorder = |table: &str, order: &str, references: &[(&str, &str)]| -> Result<()> {
        // SQLite checks primary keys during each row update. Use a disjoint
        // range while permuting IDs so swaps never violate uniqueness.
        tx.execute_batch(&format!(
            "DELETE FROM ids;
             INSERT INTO ids SELECT id, row_number() OVER (ORDER BY {order}) FROM {table};
             UPDATE {table} SET id=-(SELECT new FROM ids WHERE old={table}.id);
             UPDATE {table} SET id=-id;"
        ))?;
        for (child, column) in references {
            tx.execute_batch(&format!(
                "UPDATE {child} SET {column}=(SELECT new FROM ids WHERE old={child}.{column})"
            ))?;
        }
        Ok(())
    };
    reorder("plans", "name", &[("packages", "plan_id")])?;
    reorder(
        "packages",
        "name",
        &[
            ("files", "package_id"),
            ("dependencies", "package_id"),
            ("conflicts", "package_id"),
            ("replaces", "package_id"),
            ("shadowed_files", "original_owner_id"),
            ("shadowed_files", "shadowed_by_id"),
        ],
    )?;
    reorder("files", "package_id, path", &[])?;
    reorder(
        "dependencies",
        "package_id, depends_on, version_constraint",
        &[],
    )?;
    reorder("conflicts", "package_id, name", &[])?;
    reorder("replaces", "package_id, name", &[])?;
    reorder(
        "shadowed_files",
        "path, original_owner_id, shadowed_by_id",
        &[],
    )?;
    reorder("history", "session_id, package_name, id", &[])?;
    if tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(StateError::DatabaseError(
            "invalid image registry references".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::migrations::{configure_connection, run_migrations};

    #[test]
    fn release_epoch_export_never_writes_launch_sidecars() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launch");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("wright.db");
        let mut db = Connection::open(&source).unwrap();
        configure_connection(&mut db).unwrap();
        run_migrations(&mut db, None).unwrap();
        db.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE);
            INSERT INTO plans(name, version, release, arch) VALUES ('active', '1', 1, 'x86_64')",
        )
        .unwrap();
        let wal = root.join("wright.db-wal");
        let shm = root.join("wright.db-shm");
        assert!(wal.metadata().unwrap().len() > 0);
        let check = |filename: &str| {
            let tree = || {
                std::fs::read_dir(&root)
                    .unwrap()
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        let mtime = path.metadata().unwrap().modified().unwrap();
                        (path.clone(), (mtime, std::fs::read(path).unwrap()))
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            let before = tree();
            let output = temp.path().join(filename);
            export_image_registry(&source, &output, 123).unwrap();
            assert_eq!(tree(), before);
            let image = Connection::open(output).unwrap();
            let plan: String = image
                .query_row("SELECT name FROM plans", [], |r| r.get(0))
                .unwrap();
            assert_eq!(plan, "active");
        };
        check("wal.db");
        drop(db);
        assert!(!wal.exists() && !shm.exists());
        check("closed.db");
        assert!(!wal.exists() && !shm.exists());
        assert_eq!(
            std::fs::read(temp.path().join("wal.db")).unwrap(),
            std::fs::read(temp.path().join("closed.db")).unwrap()
        );
    }

    #[test]
    fn release_epoch_export_refuses_busy_or_symlinked_registry_state() {
        use wright_lock::{LockIdentity, LockMode};
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("wright.db");
        let mut db = Connection::open(&source).unwrap();
        configure_connection(&mut db).unwrap();
        run_migrations(&mut db, None).unwrap();
        drop(db);
        let dest = temp.path().join("image.db");
        let lock = wright_lock::acquire_lock(
            &temp.path().join("locks"),
            LockIdentity::Database("wright.db"),
            LockMode::Exclusive,
        )
        .unwrap();
        let error = export_image_registry(&source, &dest, 0).unwrap_err();
        assert!(error.to_string().contains("in use"));
        drop(lock);
        std::os::unix::fs::symlink(&source, temp.path().join("wright.db-wal")).unwrap();
        assert!(export_image_registry(&source, &dest, 0).is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn release_epoch_preserves_owners_across_deployment_permutations() {
        let make = |order: &[&str]| {
            let tmp = tempfile::tempdir().unwrap();
            let source = tmp.path().join("source.db");
            let dest = tmp.path().join("export.db");
            let mut db = Connection::open(&source).unwrap();
            configure_connection(&mut db).unwrap();
            run_migrations(&mut db, None).unwrap();
            for name in order {
                db.execute(
                    "INSERT INTO plans(name,version,release,arch) VALUES (?1,'1',1,'x86_64')",
                    [name],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO packages(name,plan_id) VALUES (?1, last_insert_rowid())",
                    [name],
                )
                .unwrap();
                db.execute(
                    "INSERT INTO files(package_id,path,file_type) VALUES (last_insert_rowid(), ?1, 'file')",
                    [name],
                ).unwrap();
                db.execute(
                    "INSERT INTO history(session_id, command, package_name, action, status)
                        VALUES ('a','install',?1,'install','completed')",
                    [name],
                )
                .unwrap();
            }
            export_image_registry(&source, &dest, 123).unwrap();
            let image = Connection::open(&dest).unwrap();
            let matched: u32 = image
                .query_row(
                    "SELECT count(*) FROM files f JOIN packages p ON f.package_id=p.id
                 JOIN plans l ON p.plan_id=l.id WHERE f.path=p.name AND p.name=l.name",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(matched, 2);
            std::fs::read(dest).unwrap()
        };
        assert_eq!(make(&["beta", "alpha"]), make(&["alpha", "beta"]));
    }

    #[test]
    fn release_epoch_preserves_sessions_without_modifying_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source.db");
        let first = tmp.path().join("first.db");
        let second = tmp.path().join("second.db");
        let mut db = Connection::open(&source).unwrap();
        configure_connection(&mut db).unwrap();
        run_migrations(&mut db, None).unwrap();
        db.execute_batch(
            "INSERT INTO history (session_id, command, package_name, action, status)
               VALUES ('a','install','alpha','install','completed'),
                      ('a','install','beta','install','completed'),
                      ('b','install','gamma','install','completed')",
        )
        .unwrap();
        export_image_registry(&source, &first, 0).unwrap();
        let sessions = |conn: &Connection| {
            conn.query_row(
                "SELECT group_concat(session_id) FROM (SELECT session_id FROM history ORDER BY id)",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
        };
        assert_eq!(sessions(&db), "a,a,b");
        db.execute_batch("UPDATE history SET timestamp='2020-01-01', session_id=session_id||'x'")
            .unwrap();
        export_image_registry(&source, &second, 0).unwrap();
        assert_eq!(
            std::fs::read(&first).unwrap(),
            std::fs::read(&second).unwrap()
        );
        assert_eq!(
            sessions(&Connection::open(&first).unwrap()),
            "0000000000000001,0000000000000001,0000000000000003"
        );

        db.execute_batch("INSERT INTO delivery_transactions (command) VALUES ('install')")
            .unwrap();
        assert!(export_image_registry(&source, &tmp.path().join("pending.db"), 0).is_err());
    }
}
