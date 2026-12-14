//! Durable storage for Rivet, on SQLite.
//!
//! One file holds the event log (every verified webhook delivery, kept
//! before it is acknowledged), the work queue over it, the latest known
//! state of each change request, the content-addressed analysis cache and
//! computed passports. Schema changes are numbered migrations applied in
//! order; a shipped migration is never edited.

mod cache;
mod changes;
mod events;

pub use changes::ApplyOutcome;
pub use events::{Appended, ClaimedEvent, FailOutcome, NewEvent, QueueCounts, RetryPolicy};

use rusqlite::Connection;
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
const MIGRATIONS: &[(i64, &str)] = &[(1, include_str!("migrations/0001_initial.sql"))];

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
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let mut store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    fn migrate(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at_ms INTEGER NOT NULL)",
        )?;
        let current: i64 =
            self.conn.query_row("SELECT COALESCE(MAX(version), 0) FROM schema_migrations", [], |r| r.get(0))?;
        let supported = MIGRATIONS.last().map(|m| m.0).unwrap_or(0);
        if current > supported {
            return Err(StoreError::TooNew { found: current, supported });
        }
        for (version, sql) in MIGRATIONS.iter().filter(|m| m.0 > current) {
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute("INSERT INTO schema_migrations (version, applied_at_ms) VALUES (?1, ?2)", (version, now_ms()))?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Current schema version.
    pub fn schema_version(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r.get(0))?)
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
        assert_eq!(Store::open(&path).unwrap().schema_version().unwrap(), 1);
        assert_eq!(Store::open(&path).unwrap().schema_version().unwrap(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_a_newer_schema() {
        let store = Store::open_in_memory().unwrap();
        store.conn.execute("INSERT INTO schema_migrations VALUES (99, 0)", []).unwrap();
        let Store { conn } = store;
        assert!(matches!(Store::setup(conn), Err(StoreError::TooNew { found: 99, .. })));
    }
}
