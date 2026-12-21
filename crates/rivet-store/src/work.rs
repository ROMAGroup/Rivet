//! Work results that agents report on change requests.

use crate::{Result, Store, StoreError, int, uint};
use rivet_core::RepoKey;
use rusqlite::params;
use serde::Serialize;

/// One agent's report on a change request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkResult {
    /// Repository.
    pub repo: RepoKey,
    /// Change request number.
    pub number: u64,
    /// Who reported, as the agent named itself.
    pub agent: String,
    /// `success`, `failure` or `partial`.
    pub outcome: String,
    /// What it did or found.
    pub summary: String,
    /// When Rivet stored it, Unix milliseconds.
    pub reported_at_ms: i64,
}

/// Allowed outcomes.
pub const OUTCOMES: &[&str] = &["success", "failure", "partial"];

impl Store {
    /// Appends a work result. The outcome must be one of [`OUTCOMES`].
    pub fn record_work_result(&self, w: &WorkResult) -> Result<()> {
        if !OUTCOMES.contains(&w.outcome.as_str()) {
            return Err(StoreError::Corrupt(format!("outcome {:?} is not one of {OUTCOMES:?}", w.outcome)));
        }
        self.conn.execute(
            "INSERT INTO work_results (repo, number, agent, outcome, summary, reported_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![w.repo.to_string(), int(w.number)?, w.agent, w.outcome, w.summary, w.reported_at_ms],
        )?;
        Ok(())
    }

    /// The work results reported on one change request, oldest first.
    pub fn work_results(&self, repo: &RepoKey, number: u64) -> Result<Vec<WorkResult>> {
        let mut stmt = self.conn.prepare(
            "SELECT number, agent, outcome, summary, reported_at_ms FROM work_results
             WHERE repo = ?1 AND number = ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![repo.to_string(), int(number)?], |r| {
            Ok(WorkResult {
                repo: repo.clone(),
                number: uint(r.get(0)?)?,
                agent: r.get(1)?,
                outcome: r.get(2)?,
                summary: r.get(3)?,
                reported_at_ms: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;

    #[test]
    fn results_are_appended_and_outcomes_checked() {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoKey::new(Provider::Github, "roma", "fixture").unwrap();
        let w = |outcome: &str| WorkResult {
            repo: repo.clone(),
            number: 4,
            agent: "agent".into(),
            outcome: outcome.into(),
            summary: "ran the tests".into(),
            reported_at_ms: 1,
        };
        store.record_work_result(&w("success")).unwrap();
        store.record_work_result(&w("partial")).unwrap();
        assert!(store.record_work_result(&w("great")).is_err());
        let got: Vec<String> = store.work_results(&repo, 4).unwrap().into_iter().map(|w| w.outcome).collect();
        assert_eq!(got, ["success", "partial"]);
        assert!(store.work_results(&repo, 5).unwrap().is_empty());
    }
}
