//! CI results: the latest state of each check on each commit.

use crate::{ApplyOutcome, Result, Store, StoreError};
use rivet_core::{CiConclusion, CiResult, CiSource, RepoKey};
use rusqlite::params;

impl Store {
    /// Stores a CI result unless a newer one for the same check is stored.
    /// Order is `(updated_at_ms, seq)`, as for change requests; replaying
    /// the same event applies again.
    pub fn record_ci(&self, result: &CiResult, seq: i64) -> Result<ApplyOutcome> {
        let changed = self.conn.execute(
            "INSERT INTO ci_results (repo, head_sha, source, name, app, conclusion, updated_at_ms, source_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (repo, head_sha, source, name) DO UPDATE SET
                 app = excluded.app, conclusion = excluded.conclusion,
                 updated_at_ms = excluded.updated_at_ms, source_seq = excluded.source_seq
             WHERE (excluded.updated_at_ms, excluded.source_seq)
                 >= (ci_results.updated_at_ms, ci_results.source_seq)",
            params![
                result.repo.to_string(),
                result.head_sha,
                result.source.as_str(),
                result.name,
                result.app,
                result.conclusion.map(CiConclusion::as_str),
                result.updated_at_ms,
                seq,
            ],
        )?;
        Ok(if changed == 1 { ApplyOutcome::Applied } else { ApplyOutcome::Stale })
    }

    /// Every CI result stored for one commit, by source then name.
    pub fn ci_results(&self, repo: &RepoKey, head_sha: &str) -> Result<Vec<CiResult>> {
        let mut stmt = self.conn.prepare(
            "SELECT source, name, app, conclusion, updated_at_ms FROM ci_results
             WHERE repo = ?1 AND head_sha = ?2 ORDER BY source, name",
        )?;
        let rows = stmt.query_map(params![repo.to_string(), head_sha], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (source, name, app, conclusion, updated_at_ms) = row?;
            let corrupt = |what: &str| StoreError::Corrupt(format!("CI result {repo}@{head_sha} {name}: {what}"));
            let source = CiSource::parse(&source).ok_or_else(|| corrupt("bad source"))?;
            let conclusion =
                conclusion.map(|c| CiConclusion::parse(&c).ok_or_else(|| corrupt("bad conclusion"))).transpose()?;
            out.push(CiResult {
                repo: repo.clone(),
                head_sha: head_sha.to_string(),
                name,
                source,
                app,
                conclusion,
                updated_at_ms,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;

    fn result(name: &str, conclusion: Option<CiConclusion>, at: i64) -> CiResult {
        CiResult {
            repo: RepoKey::new(Provider::Github, "roma", "fixture").unwrap(),
            head_sha: "a".repeat(40),
            name: name.into(),
            source: CiSource::CheckRun,
            app: Some("github-actions".into()),
            conclusion,
            updated_at_ms: at,
        }
    }

    #[test]
    fn newest_state_wins_and_replays_apply() {
        let store = Store::open_in_memory().unwrap();
        let repo = result("x", None, 0).repo;
        assert_eq!(store.record_ci(&result("test", None, 10), 1).unwrap(), ApplyOutcome::Applied);
        assert_eq!(
            store.record_ci(&result("test", Some(CiConclusion::Success), 20), 2).unwrap(),
            ApplyOutcome::Applied
        );
        // A late "running" report must not undo the finished one.
        assert_eq!(store.record_ci(&result("test", None, 10), 3).unwrap(), ApplyOutcome::Stale);
        // The same event processed again applies again.
        assert_eq!(
            store.record_ci(&result("test", Some(CiConclusion::Success), 20), 2).unwrap(),
            ApplyOutcome::Applied
        );
        let mut status = result("test", Some(CiConclusion::Failure), 5);
        status.source = CiSource::CommitStatus;
        status.app = None;
        store.record_ci(&status, 4).unwrap();
        let all = store.ci_results(&repo, &"a".repeat(40)).unwrap();
        assert_eq!(all.len(), 2, "a status and a check run with one name are separate: {all:?}");
        assert_eq!(all[0].conclusion, Some(CiConclusion::Success));
        assert_eq!(all[1].source, CiSource::CommitStatus);
        assert!(store.ci_results(&repo, &"b".repeat(40)).unwrap().is_empty());
    }
}
