//! Branch pushes, kept in arrival order.

use crate::{Result, Store, StoreError};
use rivet_core::RepoKey;
use rivet_core::event::BranchPush;
use rusqlite::params;

/// A push as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPush {
    /// What moved.
    pub push: BranchPush,
    /// When Rivet processed it, Unix milliseconds.
    pub recorded_at_ms: i64,
    /// Sequence of the event that carried it.
    pub seq: i64,
}

impl Store {
    /// Records a push. Recording the same event again changes nothing.
    pub fn record_push(&self, push: &BranchPush, recorded_at_ms: i64, seq: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO pushes (repo, git_ref, before_sha, after_sha, recorded_at_ms, source_seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![push.repo.to_string(), push.git_ref, push.before, push.after, recorded_at_ms, seq],
        )?;
        Ok(())
    }

    /// The newest pushes to one ref, newest first, at most `limit`.
    pub fn pushes(&self, repo: &RepoKey, git_ref: &str, limit: usize) -> Result<Vec<StoredPush>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare(
            "SELECT before_sha, after_sha, recorded_at_ms, source_seq FROM pushes
             WHERE repo = ?1 AND git_ref = ?2 ORDER BY source_seq DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![repo.to_string(), git_ref, limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (before, after, recorded_at_ms, seq) = row?;
            if before.is_empty() || after.is_empty() {
                return Err(StoreError::Corrupt(format!("push {repo} {git_ref} #{seq}: empty commit id")));
            }
            out.push(StoredPush {
                push: BranchPush { repo: repo.clone(), git_ref: git_ref.to_string(), before, after },
                recorded_at_ms,
                seq,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;

    #[test]
    fn pushes_are_kept_newest_first_and_once() {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoKey::new(Provider::Github, "roma", "fixture").unwrap();
        let push = |b: char, a: char| BranchPush {
            repo: repo.clone(),
            git_ref: "refs/heads/main".into(),
            before: b.to_string().repeat(40),
            after: a.to_string().repeat(40),
        };
        store.record_push(&push('0', 'a'), 10, 1).unwrap();
        store.record_push(&push('a', 'b'), 20, 2).unwrap();
        store.record_push(&push('a', 'b'), 20, 2).unwrap();
        let mut other = push('0', 'c');
        other.git_ref = "refs/heads/topic".into();
        store.record_push(&other, 30, 3).unwrap();
        let main = store.pushes(&repo, "refs/heads/main", 10).unwrap();
        assert_eq!(main.iter().map(|p| p.seq).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(main[0].push.after, "b".repeat(40));
        assert_eq!(store.pushes(&repo, "refs/heads/main", 1).unwrap().len(), 1);
    }
}
