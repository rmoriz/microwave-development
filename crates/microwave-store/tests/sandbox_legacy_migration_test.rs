//! A database created before `sandbox_checksums` was removed must migrate
//! its pending sandbox rows instead of losing them.

use microwave_store::SqliteStore;
use rusqlite::{params, Connection};

#[test]
fn opening_an_old_store_copies_legacy_sandbox_rows_and_drops_the_table() {
    let directory = tempfile::tempdir().unwrap();
    let database = directory.path().join("microwave.db");
    let store = SqliteStore::open(&database).unwrap();
    let org = store.create_org("acme", "Acme").unwrap();
    drop(store);

    let checksum = "0123456789abcdef0123456789abcdef";
    let connection = Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sandbox_checksums (
                 org_id TEXT NOT NULL,
                 sandbox_id TEXT NOT NULL,
                 checksum TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (sandbox_id, org_id, checksum)
             );",
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO sandbox_checksums (org_id, sandbox_id, checksum, created_at)
             VALUES (?1, ?2, ?3, '2026-01-01T00:00:00Z')",
            params![org.id, "sandbox-1", checksum],
        )
        .unwrap();
    drop(connection);

    let store = SqliteStore::open(&database).unwrap();
    assert_eq!(
        store.sandbox_checksums(&org.id, "sandbox-1").unwrap(),
        vec![checksum.to_string()]
    );

    let connection = Connection::open(&database).unwrap();
    let legacy_tables: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'sandbox_checksums'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(legacy_tables, 0, "the legacy table is dropped");
}
