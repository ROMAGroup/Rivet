//! The content-addressed analysis cache, on SQLite.

use crate::{Store, StoreError};
use rivet_core::cache::BlobCache;
use std::collections::HashMap;

impl BlobCache for Store {
    type Error = StoreError;

    fn get_many(&self, analyzer: &str, version: u32, ids: &[&str]) -> Result<HashMap<String, Vec<u8>>, StoreError> {
        let mut out = HashMap::with_capacity(ids.len());
        let mut stmt = self.conn.prepare_cached(
            "SELECT data FROM analysis_cache WHERE analyzer = ?1 AND version = ?2 AND object_id = ?3",
        )?;
        for id in ids {
            let mut rows = stmt.query((analyzer, version, id))?;
            if let Some(row) = rows.next()? {
                out.insert(id.to_string(), row.get(0)?);
            }
        }
        Ok(out)
    }

    fn put_many(&self, analyzer: &str, version: u32, entries: &[(&str, &[u8])]) -> Result<(), StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO analysis_cache (analyzer, version, object_id, data) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (id, data) in entries {
                stmt.execute((analyzer, version, id, data))?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_versioning() {
        let store = Store::open_in_memory().unwrap();
        store.put_many("rust", 1, &[("aa", b"one"), ("bb", b"two")]).unwrap();
        store.put_many("rust", 1, &[("aa", b"changed")]).unwrap();
        let got = store.get_many("rust", 1, &["aa", "bb", "cc"]).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got["aa"], b"one");
        assert!(store.get_many("rust", 2, &["aa"]).unwrap().is_empty(), "a new analyzer version misses");
    }
}
