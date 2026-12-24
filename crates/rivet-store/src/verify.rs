//! Checks a database file, for whoever restores one from a snapshot.

use crate::{MIGRATIONS, Result, StoreError};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

/// Problems listed; there may be more.
const MOST_PROBLEMS: usize = 20;

/// What is in a database file, and what is wrong with it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Verified {
    /// Schema version. An older one is brought up to date when Rivet starts.
    pub schema_version: i64,
    /// Events stored.
    pub events: u64,
    /// Bodies of events compared with the checksum from when they arrived.
    pub bodies: u64,
    /// Sequence number of the last event.
    pub last_seq: i64,
    /// What is wrong, at most 20 of it. Empty when all is well.
    pub problems: Vec<String>,
}

/// Reads all of the database at `path` and checks it. Never creates one, and
/// changes nothing: what is still in its write-ahead log stays there.
pub fn verify(path: &Path) -> Result<Verified> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.pragma_update(None, "query_only", true)?;
    // One view of it all, also while Rivet runs.
    let tx = conn.unchecked_transaction()?;
    let list = |sql: &str| -> Result<Vec<String>> {
        Ok(tx.prepare(sql)?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    };
    let mut problems = list(&format!("PRAGMA integrity_check({MOST_PROBLEMS})"))?;
    problems.retain(|line| line != "ok");
    let supported = MIGRATIONS.last().map_or(0, |m| m.0);
    let schema_version = tx.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r.get(0))?;
    if schema_version > supported {
        return Err(StoreError::TooNew { found: schema_version, supported });
    }
    let (mut events, mut bodies, mut last_seq) = (0, 0, 0);
    let mut rows = tx.prepare("SELECT seq, payload, payload_sha256 FROM events ORDER BY seq")?;
    let mut rows = rows.query([])?;
    while let Some(row) = rows.next()? {
        (events, last_seq) = (events + 1, row.get(0)?);
        let Some(body) = row.get_ref(1)?.as_blob_or_null().map_err(rusqlite::Error::from)? else { continue };
        bodies += 1;
        if hex::encode(Sha256::digest(body)) != row.get::<_, String>(2)? {
            problems.push(format!("event {last_seq} is not what arrived"));
        }
    }
    drop(rows);
    problems.extend(list(
        "SELECT 'the passport of ' || repo || '#' || number || ' can not be read' FROM passports WHERE NOT json_valid(data)",
    )?);
    problems.truncate(MOST_PROBLEMS);
    Ok(Verified { schema_version, events, bodies, last_seq, problems })
}
