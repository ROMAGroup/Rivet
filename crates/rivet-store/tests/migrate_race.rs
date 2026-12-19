//! Reviewer test for PR #7: two processes (serve and worker) opening a fresh
//! database at the same moment must both succeed. Migration reads the
//! current version outside its transaction, so both can try to create the
//! tables and one fails with "table events already exists".
/// Newest schema version; update with each migration.
const LATEST_SCHEMA: i64 = 2;

use rivet_store::Store;
use std::sync::{Arc, Barrier};

#[test]
fn concurrent_first_open_both_succeed() {
    let base = std::env::temp_dir().join(format!("rivet-review7-race-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let mut failures = vec![];
    for round in 0..40 {
        let path = base.join(format!("r{round}.db"));
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (p, b) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    b.wait();
                    Store::open(&p).map(|_| ()).map_err(|e| e.to_string())
                })
            })
            .collect();
        for h in handles {
            if let Err(e) = h.join().unwrap() {
                failures.push(format!("round {round}: {e}"));
            }
        }
    }
    std::fs::remove_dir_all(&base).ok();
    assert!(failures.is_empty(), "{} concurrent opens failed: {:?}", failures.len(), failures);
}

/// The same race once the file is in WAL mode and already has its
/// migrations table, as when an upgrade brings a new migration. The WAL
/// retry cannot hide it here: both openers must see one migration applied.
#[test]
fn concurrent_migration_of_a_wal_file_both_succeed() {
    let base = std::env::temp_dir().join(format!("rivet-store-race-wal-{}", std::process::id()));
    std::fs::create_dir_all(&base).unwrap();
    let mut failures = vec![];
    for round in 0..40 {
        let path = base.join(format!("r{round}.db"));
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at_ms INTEGER NOT NULL)",
        )
        .unwrap();
        drop(conn);
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (p, b) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    b.wait();
                    Store::open(&p).and_then(|s| s.schema_version()).map_err(|e| e.to_string())
                })
            })
            .collect();
        for h in handles {
            match h.join().unwrap() {
                Ok(LATEST_SCHEMA) => {}
                other => failures.push(format!("round {round}: {other:?}")),
            }
        }
    }
    std::fs::remove_dir_all(&base).ok();
    assert!(failures.is_empty(), "{} concurrent migrations failed: {:?}", failures.len(), failures);
}
