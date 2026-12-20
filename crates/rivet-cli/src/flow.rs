//! Flow Autopsy: where merged change requests spent their time, waiting
//! for review, for CI, or to be merged once both were done.

use anyhow::Result;
use rivet_core::{FlowMark, FlowStep, RepoKey};
use rivet_store::Store;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Schema id of the report. Bump on any breaking change.
pub const FLOW_SCHEMA: &str = "rivet.flow-autopsy/1";

/// One merged change request's timeline, in milliseconds. A stage is
/// `None` when Rivet did not see what it needs to time it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeFlow {
    /// Number.
    pub number: u64,
    /// Title as last seen.
    pub title: String,
    /// From ready for review (or opened) to the first review.
    pub review_wait_ms: Option<i64>,
    /// From the last push before merging to the last CI result on that head.
    pub ci_time_ms: Option<i64>,
    /// From the later of the last review (after ready, before merging) and
    /// the last CI result to merging.
    pub merge_wait_ms: Option<i64>,
    /// From opened to merged.
    pub total_ms: i64,
    /// The longest timed stage: `review_wait`, `ci_time` or `merge_wait`.
    pub slowest: Option<String>,
}

/// Where a repository's merged change requests spent their time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlowReport {
    /// Always [`FLOW_SCHEMA`].
    pub schema: String,
    /// Repository.
    pub repo: RepoKey,
    /// Merged change requests Rivet saw opened, newest merge first.
    pub changes: Vec<ChangeFlow>,
    /// Medians over `changes`, for each stage that could be timed.
    pub median_review_wait_ms: Option<i64>,
    /// Median CI time.
    pub median_ci_time_ms: Option<i64>,
    /// Median wait to merge.
    pub median_merge_wait_ms: Option<i64>,
    /// Median time from opened to merged.
    pub median_total_ms: Option<i64>,
    /// How often each stage was the slowest.
    pub slowest_counts: BTreeMap<String, usize>,
    /// What Rivet could not time, and why.
    pub unknowns: Vec<String>,
}

/// The middle value; with an even count, the upper of the two middle ones.
fn median(mut v: Vec<i64>) -> Option<i64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    Some(v[v.len() / 2])
}

/// Times one change request from its marks (in time order) and the time of
/// the last CI result on its final head. `None` unless it was opened and
/// merged while Rivet watched.
pub fn time_change(number: u64, title: &str, marks: &[&FlowMark], ci_done: Option<i64>) -> Option<ChangeFlow> {
    let first = |s: FlowStep| marks.iter().find(|m| m.step == s).map(|m| m.at_ms);
    let last_before =
        |s: FlowStep, end: i64| marks.iter().filter(|m| m.step == s && m.at_ms <= end).map(|m| m.at_ms).max();
    let opened = first(FlowStep::Opened)?;
    let merged = first(FlowStep::Merged)?;
    let ready = last_before(FlowStep::ReadyForReview, merged).unwrap_or(opened);
    // A review left after the merge held nothing up.
    let first_review =
        marks.iter().find(|m| m.step == FlowStep::Reviewed && m.at_ms >= ready && m.at_ms <= merged).map(|m| m.at_ms);
    let last_review = marks
        .iter()
        .filter(|m| m.step == FlowStep::Reviewed && m.at_ms >= ready && m.at_ms <= merged)
        .map(|m| m.at_ms)
        .max();
    let last_push = last_before(FlowStep::HeadPushed, merged).unwrap_or(opened).max(opened);
    let ci_done = ci_done.filter(|&t| t >= last_push && t <= merged);
    let review_wait_ms = first_review.map(|r| r - ready);
    let ci_time_ms = ci_done.map(|c| c - last_push);
    let ready_to_merge = [ci_done, last_review].into_iter().flatten().max();
    let merge_wait_ms = ready_to_merge.map(|r| merged - r);
    let slowest = [("review_wait", review_wait_ms), ("ci_time", ci_time_ms), ("merge_wait", merge_wait_ms)]
        .into_iter()
        .filter_map(|(n, v)| v.map(|v| (v, n)))
        .max()
        .map(|(_, n)| n.to_string());
    Some(ChangeFlow {
        number,
        title: title.to_string(),
        review_wait_ms,
        ci_time_ms,
        merge_wait_ms,
        total_ms: merged - opened,
        slowest,
    })
}

/// Builds the report for one repository from the stored marks, change
/// requests and CI results.
pub fn report(store: &Store, repo: &RepoKey) -> Result<FlowReport> {
    let marks = store.flow_marks(repo)?;
    let mut by_number: BTreeMap<u64, Vec<&FlowMark>> = BTreeMap::new();
    for m in &marks {
        by_number.entry(m.number).or_default().push(m);
    }
    let (mut changes, mut untimed) = (Vec::new(), 0usize);
    let mut merged_at = BTreeMap::new();
    for (number, ms) in &by_number {
        let Some(cr) = store.change_request(repo, *number)? else { continue };
        let Some(merged) = ms.iter().find(|m| m.step == FlowStep::Merged).map(|m| m.at_ms) else { continue };
        let ci_done = store.ci_finished_at(repo, &cr.head_sha, merged)?;
        match time_change(*number, &cr.title, ms, ci_done) {
            Some(c) => {
                merged_at.insert(*number, merged);
                changes.push(c);
            }
            None => untimed += 1,
        }
    }
    changes.sort_by_key(|c| std::cmp::Reverse((merged_at[&c.number], c.number)));
    let mut unknowns = Vec::new();
    if untimed > 0 {
        unknowns.push(format!(
            "{untimed} merged change request(s) were opened before Rivet watched, so they are not timed."
        ));
    }
    let missing = |f: fn(&ChangeFlow) -> Option<i64>| changes.iter().filter(|c| f(c).is_none()).count();
    for (n, what) in [
        (missing(|c| c.review_wait_ms), "had no review Rivet saw"),
        (missing(|c| c.ci_time_ms), "had no CI result on their final head after its last push"),
    ] {
        if n > 0 {
            unknowns.push(format!("{n} timed change request(s) {what}."));
        }
    }
    let mut slowest_counts = BTreeMap::new();
    for c in &changes {
        if let Some(s) = &c.slowest {
            *slowest_counts.entry(s.clone()).or_insert(0) += 1;
        }
    }
    Ok(FlowReport {
        schema: FLOW_SCHEMA.into(),
        repo: repo.clone(),
        median_review_wait_ms: median(changes.iter().filter_map(|c| c.review_wait_ms).collect()),
        median_ci_time_ms: median(changes.iter().filter_map(|c| c.ci_time_ms).collect()),
        median_merge_wait_ms: median(changes.iter().filter_map(|c| c.merge_wait_ms).collect()),
        median_total_ms: median(changes.iter().map(|c| c.total_ms).collect()),
        slowest_counts,
        changes,
        unknowns,
    })
}

fn dur(ms: Option<i64>) -> String {
    let Some(ms) = ms else { return "unknown".into() };
    let mins = ms.max(0) / 60_000;
    match mins {
        0 => format!("{} s", ms.max(0) / 1000),
        m if m < 120 => format!("{m} min"),
        m if m < 48 * 60 => format!("{:.1} h", m as f64 / 60.0),
        m => format!("{:.1} days", m as f64 / 1440.0),
    }
}

/// The report as Markdown: medians, then the newest 20 change requests.
pub fn render_markdown(r: &FlowReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "## Flow Autopsy: {}\n", r.repo);
    let _ = writeln!(
        s,
        "{} merged change request(s). Median: review wait **{}**, CI **{}**, wait to merge **{}**, total **{}**.\n",
        r.changes.len(),
        dur(r.median_review_wait_ms),
        dur(r.median_ci_time_ms),
        dur(r.median_merge_wait_ms),
        dur(r.median_total_ms)
    );
    if !r.slowest_counts.is_empty() {
        let parts: Vec<String> = r.slowest_counts.iter().map(|(k, v)| format!("{} {v}", k.replace('_', " "))).collect();
        let _ = writeln!(s, "Slowest stage: {}.\n", parts.join(", "));
    }
    if !r.changes.is_empty() {
        s.push_str("| # | Review wait | CI | Wait to merge | Total |\n|---|---|---|---|---|\n");
        for c in r.changes.iter().take(20) {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} | {} |",
                c.number,
                dur(c.review_wait_ms),
                dur(c.ci_time_ms),
                dur(c.merge_wait_ms),
                dur(Some(c.total_ms))
            );
        }
        s.push('\n');
    }
    for u in &r.unknowns {
        let _ = writeln!(s, "- {u}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;

    const MIN: i64 = 60_000;

    fn mark(step: FlowStep, at_min: i64) -> FlowMark {
        FlowMark { repo: RepoKey::new(Provider::Github, "o", "r").unwrap(), number: 1, step, at_ms: at_min * MIN }
    }

    #[test]
    fn stages_are_timed_from_marks_and_ci() {
        let marks = [
            mark(FlowStep::Opened, 0),
            mark(FlowStep::ReadyForReview, 10),
            mark(FlowStep::HeadPushed, 20),
            mark(FlowStep::Reviewed, 70),
            mark(FlowStep::Reviewed, 90),
            mark(FlowStep::Merged, 200),
        ];
        let refs: Vec<&FlowMark> = marks.iter().collect();
        let c = time_change(1, "t", &refs, Some(50 * MIN)).unwrap();
        assert_eq!(c.review_wait_ms, Some(60 * MIN), "ready at 10, first review at 70");
        assert_eq!(c.ci_time_ms, Some(30 * MIN), "last push at 20, CI done at 50");
        assert_eq!(c.merge_wait_ms, Some(110 * MIN), "last review at 90, merged at 200");
        assert_eq!(c.total_ms, 200 * MIN);
        assert_eq!(c.slowest.as_deref(), Some("merge_wait"));
    }

    #[test]
    fn missing_steps_are_left_untimed() {
        let marks = [mark(FlowStep::Opened, 0), mark(FlowStep::Merged, 30)];
        let refs: Vec<&FlowMark> = marks.iter().collect();
        let c = time_change(1, "t", &refs, None).unwrap();
        assert_eq!((c.review_wait_ms, c.ci_time_ms, c.merge_wait_ms, c.slowest), (None, None, None, None));
        // CI that finished after the merge belongs to nothing here.
        let c = time_change(1, "t", &refs, Some(40 * MIN)).unwrap();
        assert_eq!(c.ci_time_ms, None);
        let unopened = [mark(FlowStep::Merged, 30)];
        assert!(time_change(1, "t", &unopened.iter().collect::<Vec<_>>(), None).is_none());
    }

    #[test]
    fn only_reviews_between_ready_and_merge_and_ci_after_the_last_push_count() {
        // A review on the draft, before it was ready, starts nothing; a
        // review left after the merge held nothing up. CI that finished
        // before the last push was for an older head.
        let marks = [
            mark(FlowStep::Opened, 0),
            mark(FlowStep::Reviewed, 5),
            mark(FlowStep::ReadyForReview, 10),
            mark(FlowStep::HeadPushed, 60),
            mark(FlowStep::Merged, 100),
            mark(FlowStep::Reviewed, 120),
        ];
        let refs: Vec<&FlowMark> = marks.iter().collect();
        let c = time_change(1, "t", &refs, Some(40 * MIN)).unwrap();
        assert_eq!(c.review_wait_ms, None, "no review between ready and merge: {c:?}");
        assert_eq!(c.ci_time_ms, None, "CI at 40 predates the push at 60: {c:?}");
        assert_eq!(c.merge_wait_ms, None, "nothing timed to merge from: {c:?}");
        let c = time_change(1, "t", &refs, Some(75 * MIN)).unwrap();
        assert_eq!(c.ci_time_ms, Some(15 * MIN));
        assert_eq!(c.merge_wait_ms, Some(25 * MIN), "from CI done at 75, not the late review");
    }

    #[test]
    fn medians_and_markdown() {
        assert_eq!(median(vec![]), None);
        assert_eq!(median(vec![3, 1, 2]), Some(2));
        assert_eq!(median(vec![4, 1, 3, 2]), Some(3), "upper middle");
        assert_eq!(dur(Some(90 * MIN)), "90 min");
        assert_eq!(dur(Some(3 * 60 * MIN)), "3.0 h");
        assert_eq!(dur(None), "unknown");
    }
}
