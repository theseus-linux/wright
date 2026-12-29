use tempfile::tempdir;
use wright::database::InstalledDb;

use std::path::Path;

const INSTALLED_SCHEMA: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/crates/wright-registry/migrations/001_initial_schema.sql"
));

fn seed_preseeded_v1_schema(path: &Path, schema: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }

    let conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(schema).unwrap();
}

fn get_user_version(path: &Path) -> u32 {
    let conn = rusqlite::Connection::open(path).unwrap();
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    version
}

#[tokio::test]
async fn installed_db_open_handles_preseeded_v1_schema() {
    let temp = tempdir().unwrap();
    let db_path = temp.path().join("wright").join("wright.db");

    seed_preseeded_v1_schema(&db_path, INSTALLED_SCHEMA);

    let db = InstalledDb::open(&db_path).await;
    assert!(db.is_ok(), "InstalledDb::open failed: {:?}", db.err());
    drop(db);

    assert_eq!(get_user_version(&db_path), 21);
}

#[tokio::test]
async fn reads_v20_without_writing_and_migrates_on_next_write() {
    use wright::database::{NewPart, NewPlan, ReadOnlyDb};
    let temp = tempdir().unwrap();
    let path = temp.path().join("wright.db");
    let db = InstalledDb::open(&path).await.unwrap();
    let plan_id = db
        .insert_plan(NewPlan {
            name: "demo",
            ..Default::default()
        })
        .await
        .unwrap();
    db.insert_part(NewPart {
        name: "demo",
        plan_id,
        ..Default::default()
    })
    .await
    .unwrap();
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("ALTER TABLE parts DROP COLUMN part_source; PRAGMA user_version=20;")
        .unwrap();
    drop(conn);
    let old = ReadOnlyDb::open_read_only(&path).await.unwrap();
    assert!(old.get_part("demo").await.unwrap().is_some());
    assert!(old.get_part_source("demo").await.unwrap().is_none());
    assert_eq!(get_user_version(&path), 20);
    let migrated = InstalledDb::open(&path).await.unwrap();
    assert!(migrated.get_part_source("demo").await.unwrap().is_none());
    assert_eq!(get_user_version(&path), 21);
}
