//! Flow marks: when each change request reached each step.

use crate::{Result, Store, StoreError, int, uint};
use rivet_core::{FlowMark, FlowStep, RepoKey};
use rusqlite::params;

impl Store {
    /// Records a flow mark. Recording the same event again changes nothing.
    pub fn record_flow(&self, mark: &FlowMark, seq: i64) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO flow_marks (repo, number, step, at_ms, source_seq) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![mark.repo.to_string(), int(mark.number)?, mark.step.as_str(), mark.at_ms, seq],
        )?;
        Ok(())
    }

    /// Every flow mark of a repository's change requests, by number then
    /// time.
    pub fn flow_marks(&self, repo: &RepoKey) -> Result<Vec<FlowMark>> {
        let mut stmt = self
            .conn
            .prepare("SELECT number, step, at_ms FROM flow_marks WHERE repo = ?1 ORDER BY number, at_ms, source_seq")?;
        let rows = stmt.query_map(params![repo.to_string()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (number, step, at_ms) = row?;
            let step = FlowStep::parse(&step)
                .ok_or_else(|| StoreError::Corrupt(format!("flow mark {repo}#{number}: bad step {step}")))?;
            out.push(FlowMark { repo: repo.clone(), number: uint(number)?, step, at_ms });
        }
        Ok(out)
    }

    /// When the last finished CI report on a commit at or before `until_ms`
    /// arrived, by the provider's clock. A re-run after the merge says
    /// nothing about how long CI held the merge up, so it is left out.
    /// Review gates are not CI: ROMA's `review-gate` status (and the
    /// workflow job that sets it) passes when the independent reviewer
    /// does, so counting it would fold the review wait into CI time. Keep
    /// this the same rule as `CiResult::is_review_gate`.
    pub fn ci_finished_at(&self, repo: &RepoKey, head_sha: &str, until_ms: i64) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT MAX(updated_at_ms) FROM ci_runs WHERE repo = ?1 AND head_sha = ?2 AND updated_at_ms <= ?3
               AND NOT (name = 'review-gate' OR (source = 'check_run' AND name GLOB '* / review-gate'))",
            params![repo.to_string(), head_sha, until_ms],
            |r| r.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;

    #[test]
    fn flow_and_passport_agree_on_what_a_review_gate_is() {
        // From the review of #37: LIKE ignores case, the Rust rule doesn't.
        use rivet_core::{CiConclusion, CiResult, CiSource::*};
        let repo = RepoKey::new(Provider::Github, "roma", "fixture").unwrap();
        for (source, name, gate) in [
            (CommitStatus, "review-gate", true),
            (CheckRun, "review-gate", true),
            (CheckRun, "gate / review-gate", true),
            (CommitStatus, "gate / review-gate", false),
            (CheckRun, "test-review-gate", false),
            (CheckRun, "gate / Review-Gate", false),
        ] {
            let store = Store::open_in_memory().unwrap();
            let r = CiResult {
                repo: repo.clone(),
                head_sha: "a".repeat(40),
                name: name.into(),
                source,
                app: None,
                conclusion: Some(CiConclusion::Success),
                updated_at_ms: 5,
                check_suite: None,
            };
            store.log_ci_run(&r, 1).unwrap();
            assert_eq!(r.is_review_gate(), gate, "passport: {source:?} {name}");
            let timed = store.ci_finished_at(&repo, &r.head_sha, i64::MAX).unwrap().is_some();
            assert_eq!(timed, !gate, "flow: {source:?} {name}");
        }
    }

    #[test]
    fn marks_are_kept_once_in_time_order() {
        let store = Store::open_in_memory().unwrap();
        let repo = RepoKey::new(Provider::Github, "roma", "fixture").unwrap();
        let mark = |number, step, at_ms| FlowMark { repo: repo.clone(), number, step, at_ms };
        store.record_flow(&mark(2, FlowStep::Merged, 30), 3).unwrap();
        store.record_flow(&mark(2, FlowStep::Opened, 10), 1).unwrap();
        store.record_flow(&mark(2, FlowStep::Opened, 10), 1).unwrap();
        store.record_flow(&mark(1, FlowStep::Opened, 5), 2).unwrap();
        let got: Vec<(u64, FlowStep)> = store.flow_marks(&repo).unwrap().iter().map(|m| (m.number, m.step)).collect();
        assert_eq!(got, [(1, FlowStep::Opened), (2, FlowStep::Opened), (2, FlowStep::Merged)]);
        assert_eq!(store.ci_finished_at(&repo, &"a".repeat(40), i64::MAX).unwrap(), None);
    }
}
