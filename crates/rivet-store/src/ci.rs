//! CI results: the latest state of each check on each commit.

use crate::{ApplyOutcome, Result, Store, StoreError};
use rivet_core::{CiConclusion, CiResult, CiSource, RepoKey};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};

impl Store {
    /// Stores a CI result unless a newer one for the same check in the same
    /// check suite is stored. Order is `(updated_at_ms, seq)`, as for change
    /// requests; replaying the same event applies again. Times are whole
    /// seconds and deliveries can swap, so a "running" report never undoes a
    /// finished one of the same second.
    pub fn record_ci(&self, result: &CiResult, seq: i64) -> Result<ApplyOutcome> {
        let changed = self.conn.execute(
            "INSERT INTO ci_checks (repo, head_sha, source, name, app, conclusion, updated_at_ms, source_seq, check_suite)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (repo, head_sha, source, name, check_suite) DO UPDATE SET
                 app = excluded.app, conclusion = excluded.conclusion,
                 updated_at_ms = excluded.updated_at_ms, source_seq = excluded.source_seq
             WHERE (excluded.updated_at_ms, excluded.source_seq)
                 >= (ci_checks.updated_at_ms, ci_checks.source_seq)
               AND NOT (excluded.updated_at_ms = ci_checks.updated_at_ms
                        AND excluded.conclusion IS NULL AND ci_checks.conclusion IS NOT NULL)",
            params![
                result.repo.to_string(),
                result.head_sha,
                result.source.as_str(),
                result.name,
                result.app,
                result.conclusion.map(CiConclusion::as_str),
                result.updated_at_ms,
                seq,
                result.check_suite.and_then(|s| i64::try_from(s).ok()).unwrap_or(0),
            ],
        )?;
        Ok(if changed == 1 { ApplyOutcome::Applied } else { ApplyOutcome::Stale })
    }

    /// Logs a finished CI report. A report still running is not logged;
    /// logging the same event again changes nothing.
    pub fn log_ci_run(&self, result: &CiResult, seq: i64) -> Result<()> {
        let Some(conclusion) = result.conclusion else { return Ok(()) };
        self.conn.execute(
            "INSERT OR IGNORE INTO ci_runs (repo, head_sha, source, name, conclusion, updated_at_ms, source_seq, check_suite)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                result.repo.to_string(),
                result.head_sha,
                result.source.as_str(),
                result.name,
                conclusion.as_str(),
                result.updated_at_ms,
                seq,
                result.check_suite.and_then(|s| i64::try_from(s).ok())
            ],
        )?;
        Ok(())
    }

    /// Passing reports of one check on one commit that sit in a check suite
    /// where the same check also failed: a re-run that both passed and
    /// failed. A pass in one workflow and a failure in another workflow with
    /// a job of the same name are two checks, not a re-run, so they never
    /// count. Commit statuses have no suite and group by name alone. Only
    /// runs that really ran count: success as a pass, failure or timed out
    /// as a failure ([`CiConclusion::ran_and_failed`]); a skipped, neutral,
    /// cancelled or stale report is evidence of neither. With `suite`, only
    /// that check suite is looked at.
    pub fn ci_rerun_passes(
        &self,
        repo: &RepoKey,
        head_sha: &str,
        source: CiSource,
        name: &str,
        suite: Option<u64>,
    ) -> Result<u32> {
        let n: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(passes), 0) FROM (
                 SELECT SUM(conclusion = 'success') AS passes FROM ci_runs
                 WHERE repo = ?1 AND source = ?2 AND name = ?3 AND head_sha = ?4 AND (?5 IS NULL OR check_suite = ?5)
                 GROUP BY COALESCE(check_suite, -1)
                 HAVING SUM(conclusion IN ('failure', 'timed_out')) > 0)",
            params![repo.to_string(), source.as_str(), name, head_sha, suite.and_then(|s| i64::try_from(s).ok())],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// On how many other commits one check both passed and failed within
    /// one check suite, counted as [`Store::ci_rerun_passes`] counts.
    pub fn ci_flaky_commits(&self, repo: &RepoKey, source: CiSource, name: &str, except: &str) -> Result<u32> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(DISTINCT head_sha) FROM (
                 SELECT head_sha FROM ci_runs
                 WHERE repo = ?1 AND source = ?2 AND name = ?3 AND head_sha != ?4
                 GROUP BY head_sha, COALESCE(check_suite, -1)
                 HAVING SUM(conclusion = 'success') > 0 AND SUM(conclusion IN ('failure', 'timed_out')) > 0)",
            params![repo.to_string(), source.as_str(), name, except],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(n).unwrap_or(u32::MAX))
    }

    /// The CI results that stand for one commit, by source, name and check
    /// suite. A workflow can run again on the same commit in a new suite (a
    /// label was added, a schedule fired); see [`standing`].
    pub fn ci_results(&self, repo: &RepoKey, head_sha: &str) -> Result<Vec<CiResult>> {
        let mut stmt = self.conn.prepare(
            "SELECT source, name, app, conclusion, updated_at_ms, check_suite FROM ci_checks
             WHERE repo = ?1 AND head_sha = ?2 ORDER BY source, name, check_suite",
        )?;
        let rows = stmt.query_map(params![repo.to_string(), head_sha], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (source, name, app, conclusion, updated_at_ms, suite) = row?;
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
                check_suite: u64::try_from(suite).ok().filter(|s| *s != 0),
            });
        }
        Ok(standing(out))
    }
}

/// The jobs of one check suite, and when it last reported.
#[derive(Default)]
struct Suite<'a> {
    jobs: BTreeSet<&'a str>,
    last_ms: i64,
}

/// Leaves out the results a newer check suite replaced. GitHub's reports
/// don't name the workflow a suite belongs to, but its jobs do: a newer suite
/// of the same App with every job of an older one is that workflow run
/// again, unless the older one reported after it (it ran on, or was re-run).
/// Two workflows that only share a job name both stand. A check run stored
/// before suites were kept gives way to any newer one of its name.
fn standing(results: Vec<CiResult>) -> Vec<CiResult> {
    let mut suites: BTreeMap<(Option<&str>, u64), Suite> = BTreeMap::new();
    for r in &results {
        if let Some(suite) = r.check_suite {
            let s = suites.entry((r.app.as_deref(), suite)).or_default();
            s.jobs.insert(&r.name);
            s.last_ms = s.last_ms.max(r.updated_at_ms);
        }
    }
    // A job that calls a reusable workflow is `budget` while skipped and
    // `budget / ci-budget` once it ran.
    let has = |jobs: &BTreeSet<&str>, job: &str| {
        let called = format!("{job} / ");
        jobs.contains(job) || jobs.range(called.as_str()..).next().is_some_and(|j| j.starts_with(&called))
    };
    let replaced = |r: &CiResult| match r.check_suite {
        Some(suite) => {
            let app = r.app.as_deref();
            let mine = &suites[&(app, suite)];
            suites
                .range((app, suite + 1)..=(app, u64::MAX))
                .any(|(_, newer)| newer.last_ms >= mine.last_ms && mine.jobs.iter().all(|j| has(&newer.jobs, j)))
        }
        None => {
            r.source == CiSource::CheckRun
                && results
                    .iter()
                    .any(|o| o.check_suite.is_some() && o.name == r.name && o.updated_at_ms >= r.updated_at_ms)
        }
    };
    let keep: Vec<bool> = results.iter().map(|r| !replaced(r)).collect();
    results.into_iter().zip(keep).filter_map(|(r, keep)| keep.then_some(r)).collect()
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
            check_suite: Some(1),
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

    #[test]
    fn a_start_in_the_same_second_does_not_undo_a_finish() {
        let store = Store::open_in_memory().unwrap();
        let done = result("quick", Some(CiConclusion::Failure), 10);
        store.record_ci(&done, 1).unwrap();
        assert_eq!(store.record_ci(&result("quick", None, 10), 2).unwrap(), ApplyOutcome::Stale);
        assert_eq!(store.ci_results(&done.repo, &done.head_sha).unwrap(), std::slice::from_ref(&done));
        // A re-run starts later. Two starts, or two ends, still follow in order.
        for (seq, conclusion) in
            [(3, None), (4, None), (5, Some(CiConclusion::Success)), (6, Some(CiConclusion::Failure))]
        {
            assert_eq!(store.record_ci(&result("quick", conclusion, 11), seq).unwrap(), ApplyOutcome::Applied, "{seq}");
        }
    }

    #[test]
    fn a_suite_gives_way_only_to_the_same_workflow_run_again() {
        use CiConclusion::{Failure, Success};
        let job = |app: &str, suite, name: &str, c| CiResult {
            app: Some(app.into()),
            check_suite: Some(suite),
            ..result(name, c, 10)
        };
        let gha = |suite, name: &str, c| job("github-actions", suite, name, c);
        let got = |jobs: &[CiResult]| -> Vec<(String, u64, Option<CiConclusion>)> {
            let store = Store::open_in_memory().unwrap();
            for (i, r) in jobs.iter().enumerate() {
                store.record_ci(r, i as i64).unwrap();
            }
            let all = store.ci_results(&jobs[0].repo, &jobs[0].head_sha).unwrap();
            all.into_iter().map(|r| (r.name, r.check_suite.unwrap(), r.conclusion)).collect()
        };
        let row = |name: &str, suite, c| (name.to_string(), suite, c);
        // Two workflows that share `budget` both stand, whichever is newer.
        let two = [
            gha(1, "check", Some(Success)),
            gha(1, "budget", Some(Failure)),
            gha(2, "replays", Some(Success)),
            gha(2, "budget", Some(Success)),
        ];
        assert_eq!(
            got(&two),
            [
                row("budget", 1, Some(Failure)),
                row("budget", 2, Some(Success)),
                row("check", 1, Some(Success)),
                row("replays", 2, Some(Success)),
            ]
        );
        // The first one again, in a new suite: the old one is history. Until
        // the new suite has all its jobs, both show and one is running.
        let mut again = two.to_vec();
        again.push(gha(3, "check", None));
        assert!(got(&again).contains(&row("budget", 1, Some(Failure))));
        assert!(got(&again).contains(&row("check", 3, None)));
        again.push(gha(3, "budget", Some(Success)));
        assert_eq!(
            got(&again),
            [
                row("budget", 2, Some(Success)),
                row("budget", 3, Some(Success)),
                row("check", 3, None),
                row("replays", 2, Some(Success)),
            ]
        );
        // An older suite never replaces a newer one, nor one App another.
        assert_eq!(got(&[gha(5, "t", Some(Failure)), gha(4, "t", Some(Success))]), [row("t", 5, Some(Failure))]);
        assert_eq!(got(&[gha(4, "t", Some(Failure)), job("other", 5, "t", Some(Success))]).len(), 2);
    }

    /// The names and results are Dashboard's: its `ci` workflow runs again
    /// when a label is added, which cancels the run before.
    #[test]
    fn a_cancelled_run_gives_way_to_its_rerun() {
        use CiConclusion::{Cancelled, Failure, Skipped, Success};
        let store = Store::open_in_memory().unwrap();
        let mut seq = 0;
        for (suite, jobs) in [
            (1, [("guide", Failure), ("server", Cancelled), ("budget", Skipped)]),
            (2, [("guide", Skipped), ("server", Success), ("budget / ci-budget", Success)]),
        ] {
            for (name, c) in jobs {
                seq += 1;
                let r = CiResult { check_suite: Some(suite), ..result(name, Some(c), seq) };
                store.record_ci(&r, seq).unwrap();
            }
        }
        let shown = || {
            let all = store.ci_results(&result("x", None, 0).repo, &"a".repeat(40)).unwrap();
            all.into_iter().map(|r| (r.name, r.check_suite.unwrap())).collect::<Vec<_>>()
        };
        let second = [("budget / ci-budget", 2), ("guide", 2), ("server", 2)].map(|(n, s)| (n.to_string(), s));
        assert_eq!(shown(), second);
        // The first run started again by hand has the newest word on its jobs.
        let again = CiResult { check_suite: Some(1), ..result("guide", Some(Failure), 7) };
        store.record_ci(&again, 7).unwrap();
        assert!(shown().contains(&("guide".to_string(), 1)), "{:?}", shown());
        // `budgets / x` is another job.
        let other = CiResult { check_suite: Some(3), head_sha: "b".repeat(40), ..result("budget", Some(Failure), 1) };
        store.record_ci(&other, 8).unwrap();
        let newer = CiResult { check_suite: Some(4), name: "budgets / x".into(), updated_at_ms: 2, ..other.clone() };
        store.record_ci(&newer, 9).unwrap();
        assert_eq!(store.ci_results(&other.repo, &other.head_sha).unwrap().len(), 2);
    }

    #[test]
    fn finished_runs_are_logged_for_flakiness() {
        let store = Store::open_in_memory().unwrap();
        let repo = result("x", None, 0).repo;
        let a = "a".repeat(40);
        store.log_ci_run(&result("test", None, 1), 1).unwrap();
        store.log_ci_run(&result("test", Some(CiConclusion::Failure), 2), 2).unwrap();
        store.log_ci_run(&result("test", Some(CiConclusion::Failure), 2), 2).unwrap();
        store.log_ci_run(&result("test", Some(CiConclusion::Success), 3), 3).unwrap();
        assert_eq!(store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "test", None).unwrap(), 1);
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "test", &"z".repeat(40)).unwrap(), 1);
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "test", &a).unwrap(), 0, "the excluded commit");
        assert_eq!(store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "lint", None).unwrap(), 0);
    }

    #[test]
    fn a_pass_and_a_failure_count_only_within_one_check_suite() {
        // Review R32-1: two workflows can each have a job with one name
        // (AgentEvals' `budget / ci-budget`). A re-run stays in its suite.
        let store = Store::open_in_memory().unwrap();
        let repo = result("x", None, 0).repo;
        let a = "a".repeat(40);
        let z = "z".repeat(40);
        let in_suite = |c, suite, seq| CiResult { check_suite: Some(suite), ..result("ci", Some(c), seq) };
        store.log_ci_run(&in_suite(CiConclusion::Success, 10, 1), 1).unwrap();
        store.log_ci_run(&in_suite(CiConclusion::Failure, 20, 2), 2).unwrap();
        assert_eq!(store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "ci", None).unwrap(), 0, "two workflows");
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "ci", &z).unwrap(), 0, "two workflows");
        // A re-run of suite 20 passes: now one suite both passed and failed.
        store.log_ci_run(&in_suite(CiConclusion::Success, 20, 3), 3).unwrap();
        assert_eq!(
            store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "ci", None).unwrap(),
            1,
            "only suite 20's pass"
        );
        for (suite, passes) in [(20, 1), (10, 0)] {
            let n = store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "ci", Some(suite)).unwrap();
            assert_eq!(n, passes, "suite {suite}");
        }
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "ci", &z).unwrap(), 1);
        // A second flaky suite on the same commit is still one commit.
        store.log_ci_run(&in_suite(CiConclusion::Failure, 10, 4), 4).unwrap();
        assert_eq!(store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "ci", None).unwrap(), 2);
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "ci", &z).unwrap(), 1, "commits, not suites");
        // Commit statuses have no suite: one context is one check.
        let status = |c, seq| CiResult {
            source: CiSource::CommitStatus,
            app: None,
            check_suite: None,
            ..result("deploy", Some(c), seq)
        };
        store.log_ci_run(&status(CiConclusion::Failure, 5), 5).unwrap();
        store.log_ci_run(&status(CiConclusion::Success, 6), 6).unwrap();
        assert_eq!(store.ci_rerun_passes(&repo, &a, CiSource::CommitStatus, "deploy", None).unwrap(), 1);
    }

    #[test]
    fn runs_that_did_not_really_run_are_not_flaky() {
        // A conditional job is skipped on one push and passes on a re-run;
        // a superseded run is cancelled. Neither means the check is flaky.
        let store = Store::open_in_memory().unwrap();
        let repo = result("x", None, 0).repo;
        let a = "a".repeat(40);
        let mut seq = 0;
        for c in [
            CiConclusion::Success,
            CiConclusion::Skipped,
            CiConclusion::Neutral,
            CiConclusion::Cancelled,
            CiConclusion::Stale,
            CiConclusion::ActionRequired,
        ] {
            seq += 1;
            store.log_ci_run(&result("test", Some(c), seq), seq).unwrap();
        }
        assert_eq!(store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "test", None).unwrap(), 0);
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "test", &"z".repeat(40)).unwrap(), 0);
        seq += 1;
        store.log_ci_run(&result("test", Some(CiConclusion::TimedOut), seq), seq).unwrap();
        assert_eq!(
            store.ci_rerun_passes(&repo, &a, CiSource::CheckRun, "test", None).unwrap(),
            1,
            "a timeout is a failure"
        );
        assert_eq!(store.ci_flaky_commits(&repo, CiSource::CheckRun, "test", &"z".repeat(40)).unwrap(), 1);
    }
}
