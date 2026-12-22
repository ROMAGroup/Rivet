//! Durable storage for Rivet, on SQLite.
//!
//! One file holds the event log (every verified webhook delivery, kept
//! before it is acknowledged), the work queue over it, the latest known
//! state of each change request, the content-addressed analysis cache and
//! computed passports. Schema changes are numbered migrations applied in
//! order; a shipped migration is never edited.

mod cache;
mod changes;
mod ci;
mod events;
mod flow;
mod pushes;
mod work;

pub use changes::ApplyOutcome;
pub use events::{Appended, ClaimedEvent, FailOutcome, NewEvent, QueueCounts, RetryPolicy};
pub use pushes::StoredPush;
pub use work::{OUTCOMES, WorkResult};

use rusqlite::{Connection, TransactionBehavior};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;

/// A storage failure.
#[derive(Debug, Error)]
pub enum StoreError {
    /// SQLite reported an error.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Stored JSON could not be read back, so the database was written by
    /// an incompatible version or changed by hand.
    #[error("stored data is unreadable: {0}")]
    Corrupt(String),
    /// The database is newer than this build understands.
    #[error("database schema version {found} is newer than this build supports ({supported}); upgrade rivet")]
    TooNew {
        /// Version in the file.
        found: i64,
        /// Newest version this build knows.
        supported: i64,
    },
}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, StoreError>;

/// Numbered schema migrations. Append only.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("migrations/0001_initial.sql")),
    (2, include_str!("migrations/0002_ci_results.sql")),
    (3, include_str!("migrations/0003_pushes.sql")),
    (4, include_str!("migrations/0004_ci_runs.sql")),
    (5, include_str!("migrations/0005_flow_marks.sql")),
    (6, include_str!("migrations/0006_work_results.sql")),
];

/// A connection to the Rivet database. Not shared between threads: open
/// one per thread; SQLite's WAL mode lets them work side by side.
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Opens (creating if needed) the database at `path` and migrates it.
    pub fn open(path: &Path) -> Result<Store> {
        Store::setup(Connection::open(path)?)
    }

    /// Opens a private in-memory database, for tests and one-off runs.
    pub fn open_in_memory() -> Result<Store> {
        Store::setup(Connection::open_in_memory()?)
    }

    fn setup(conn: Connection) -> Result<Store> {
        conn.busy_timeout(Duration::from_secs(10))?;
        // WAL lets readers work while a writer commits. FULL sync makes a
        // committed event survive power loss, which the webhook
        // acknowledgement promises.
        set_wal(&conn)?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Applies every migration newer than the file's version. `serve` and
    /// `worker` are separate processes on one file, so the version is read
    /// and the migrations applied under one write lock (an IMMEDIATE
    /// transaction): a second opener waits, then sees them already done.
    fn migrate(&mut self) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at_ms INTEGER NOT NULL)",
        )?;
        let current: i64 = tx.query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], |r| r.get(0))?;
        let supported = MIGRATIONS.last().map(|m| m.0).unwrap_or(0);
        if current > supported {
            return Err(StoreError::TooNew { found: current, supported });
        }
        for (version, sql) in MIGRATIONS.iter().filter(|m| m.0 > current) {
            tx.execute_batch(sql)?;
            tx.execute("INSERT INTO schema_migrations (version, applied_at_ms) VALUES (?1, ?2)", (version, now_ms()))?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Current schema version.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r.get(0))?)
    }
}

/// How long an opener keeps retrying the switch to WAL, matching the busy
/// timeout.
const WAL_RETRY: Duration = Duration::from_secs(10);

/// Switches the file to WAL. The switch needs an exclusive lock and SQLite
/// can report "database is locked" for it without calling the busy
/// handler, so a second process opening the file at the same moment
/// retries for up to `WAL_RETRY` instead of failing.
fn set_wal(conn: &Connection) -> Result<()> {
    let started = std::time::Instant::now();
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && started.elapsed() < WAL_RETRY =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return Ok(r?),
        }
    }
}

/// SQLite integers are signed; ids above `i64::MAX` cannot come from a
/// real provider, so they are refused rather than wrapped.
pub(crate) fn int(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| StoreError::Corrupt(format!("number {v} is too large to store")))
}

/// Reads back a non-negative integer.
pub(crate) fn uint(v: i64) -> rusqlite::Result<u64> {
    u64::try_from(v).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, v))
}

/// Wall-clock Unix milliseconds.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_once_and_reopens() {
        let dir = std::env::temp_dir().join(format!("rivet-store-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rivet.db");
        let latest = MIGRATIONS.last().unwrap().0;
        assert_eq!(Store::open(&path).unwrap().schema_version().unwrap(), latest);
        assert_eq!(Store::open(&path).unwrap().schema_version().unwrap(), latest);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A database written by the milestone 1 build (schema 1) upgrades in
    /// place and keeps its data.
    #[test]
    fn upgrades_a_version_1_database_without_losing_data() {
        let dir = std::env::temp_dir().join(format!("rivet-store-up-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rivet.db");
        {
            let store = Store::open(&path).unwrap();
            store
                .conn
                .execute_batch(
                    "DROP TABLE ci_results; DROP TABLE pushes; DROP TABLE ci_runs; DROP TABLE flow_marks; DROP TABLE work_results; DELETE FROM schema_migrations WHERE version > 1;",
                )
                .unwrap();
            store.conn.execute("INSERT INTO repositories VALUES ('github:roma/fixture', 42, 1, 1)", []).unwrap();
            assert_eq!(store.schema_version().unwrap(), 1);
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.schema_version().unwrap(), MIGRATIONS.last().unwrap().0);
        let key = rivet_core::RepoKey::parse("github:roma/fixture").unwrap();
        assert_eq!(store.installation_for(&key).unwrap(), Some(42));
        assert!(store.ci_results(&key, &"a".repeat(40)).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // A number used twice, or out of order, would never run on a database
    // that already has it, and deploys apply migrations unattended.
    #[test]
    fn migration_numbers_count_up_from_one() {
        let numbers: Vec<i64> = MIGRATIONS.iter().map(|m| m.0).collect();
        assert_eq!(numbers, (1..=MIGRATIONS.len() as i64).collect::<Vec<_>>());
    }

    #[test]
    fn refuses_a_newer_schema() {
        let store = Store::open_in_memory().unwrap();
        store.conn.execute("INSERT INTO schema_migrations VALUES (99, 0)", []).unwrap();
        let Store { conn } = store;
        assert!(matches!(Store::setup(conn), Err(StoreError::TooNew { found: 99, .. })));
    }

    // synchronous = FULL is what makes a committed event survive power
    // loss, which the webhook acknowledgement promises (review of #7, S35).
    #[test]
    fn file_store_is_wal_with_full_sync() {
        let dir = std::env::temp_dir().join(format!("rivet-store-sync-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("rivet.db")).unwrap();
        let sync: i64 = store.conn.query_row("PRAGMA synchronous", [], |r| r.get(0)).unwrap();
        assert_eq!(sync, 2, "synchronous must be FULL");
        let mode: String = store.conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
