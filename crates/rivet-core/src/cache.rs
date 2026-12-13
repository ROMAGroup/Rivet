//! Content-addressed cache interface. Keys are Git object ids, so an entry
//! never goes stale: the same blob always yields the same analysis for a
//! given analyzer version.

use std::collections::HashMap;

/// A store of analysis results keyed by `(analyzer, version, object id)`.
///
/// Implemented by the SQLite store and by an in-memory map for tests and
/// one-off CLI runs.
pub trait BlobCache {
    /// Error the backing store can raise.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Returns the cached bytes for every id that has an entry.
    fn get_many(&self, analyzer: &str, version: u32, ids: &[&str]) -> Result<HashMap<String, Vec<u8>>, Self::Error>;

    /// Stores entries. Existing entries for the same key are left as they
    /// are: equal keys always hold equal content.
    fn put_many(&self, analyzer: &str, version: u32, entries: &[(&str, &[u8])]) -> Result<(), Self::Error>;
}

/// An in-memory [`BlobCache`].
#[derive(Debug, Default)]
pub struct MemoryCache {
    map: std::sync::Mutex<HashMap<(String, u32, String), Vec<u8>>>,
}

/// [`MemoryCache`] never fails.
#[derive(Debug, thiserror::Error)]
#[error("memory cache error")]
pub struct Never;

impl BlobCache for MemoryCache {
    type Error = Never;

    fn get_many(&self, analyzer: &str, version: u32, ids: &[&str]) -> Result<HashMap<String, Vec<u8>>, Never> {
        let map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        Ok(ids
            .iter()
            .filter_map(|id| {
                map.get(&(analyzer.to_string(), version, id.to_string())).map(|v| (id.to_string(), v.clone()))
            })
            .collect())
    }

    fn put_many(&self, analyzer: &str, version: u32, entries: &[(&str, &[u8])]) -> Result<(), Never> {
        let mut map = self.map.lock().unwrap_or_else(|p| p.into_inner());
        for (id, data) in entries {
            map.entry((analyzer.to_string(), version, id.to_string())).or_insert_with(|| data.to_vec());
        }
        Ok(())
    }
}
