//! Normalized events. Adapters turn provider webhooks into these; the
//! worker only ever processes `DomainEvent`s.

use crate::repo::RepoKey;
use serde::{Deserialize, Serialize};

/// Lifecycle state of a change request (a GitHub pull request, a GitLab
/// merge request). Wire value is lowercase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeRequestStatus {
    /// Open, draft or not.
    Open,
    /// Closed without merging.
    Closed,
    /// Merged into its base.
    Merged,
}

impl ChangeRequestStatus {
    /// The stable wire and storage value.
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeRequestStatus::Open => "open",
            ChangeRequestStatus::Closed => "closed",
            ChangeRequestStatus::Merged => "merged",
        }
    }

    /// Parses a wire value.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            "merged" => Some(Self::Merged),
            _ => None,
        }
    }
}

/// The full known state of one change request at one moment.
///
/// Events carry the whole state rather than a delta, so applying them is
/// idempotent and an older event can be recognised and dropped by
/// `updated_at_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRequestState {
    /// Repository the change request targets.
    pub repo: RepoKey,
    /// Provider number, unique within the repository.
    pub number: u64,
    /// Title as last seen.
    pub title: String,
    /// Lifecycle state.
    pub status: ChangeRequestStatus,
    /// True while marked draft.
    pub draft: bool,
    /// Branch name the change merges into.
    pub base_ref: String,
    /// Commit of the base branch the provider compared against.
    pub base_sha: String,
    /// Branch name holding the change.
    pub head_ref: String,
    /// Latest commit of the change.
    pub head_sha: String,
    /// Provider's last-modified time, Unix milliseconds. Orders events.
    pub updated_at_ms: i64,
}

/// A branch moved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchPush {
    /// Repository pushed to.
    pub repo: RepoKey,
    /// Full ref, for example `refs/heads/main`.
    pub git_ref: String,
    /// Commit before the push; all zeros when the branch was created.
    pub before: String,
    /// Commit after the push; all zeros when the branch was deleted.
    pub after: String,
}

/// The set of repositories an installation can see changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallationChange {
    /// Provider's installation id.
    pub installation_id: u64,
    /// Repositories that became visible.
    pub added: Vec<RepoKey>,
    /// Repositories that stopped being visible.
    pub removed: Vec<RepoKey>,
    /// True when the whole installation was removed or suspended.
    pub uninstalled: bool,
}

/// Where a CI result came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiSource {
    /// A check run (GitHub Actions and other Checks API apps).
    CheckRun,
    /// A commit status (older CI integrations).
    CommitStatus,
}

impl CiSource {
    /// The stable wire and storage value.
    pub fn as_str(self) -> &'static str {
        match self {
            CiSource::CheckRun => "check_run",
            CiSource::CommitStatus => "commit_status",
        }
    }

    /// Parses a wire value.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "check_run" => Some(Self::CheckRun),
            "commit_status" => Some(Self::CommitStatus),
            _ => None,
        }
    }
}

/// How a finished CI check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiConclusion {
    /// Passed.
    Success,
    /// Failed (a commit status `error` counts as a failure).
    Failure,
    /// Finished without a verdict.
    Neutral,
    /// Stopped before it finished.
    Cancelled,
    /// Not run.
    Skipped,
    /// Ran out of time.
    TimedOut,
    /// Waits for someone to act.
    ActionRequired,
    /// Marked stale by the provider.
    Stale,
}

impl CiConclusion {
    /// The stable wire and storage value.
    pub fn as_str(self) -> &'static str {
        match self {
            CiConclusion::Success => "success",
            CiConclusion::Failure => "failure",
            CiConclusion::Neutral => "neutral",
            CiConclusion::Cancelled => "cancelled",
            CiConclusion::Skipped => "skipped",
            CiConclusion::TimedOut => "timed_out",
            CiConclusion::ActionRequired => "action_required",
            CiConclusion::Stale => "stale",
        }
    }

    /// Parses a wire value.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "success" => Self::Success,
            "failure" => Self::Failure,
            "neutral" => Self::Neutral,
            "cancelled" => Self::Cancelled,
            "skipped" => Self::Skipped,
            "timed_out" => Self::TimedOut,
            "action_required" => Self::ActionRequired,
            "stale" => Self::Stale,
            _ => return None,
        })
    }

    /// True when the check did not fail: `success`, `neutral` or `skipped`.
    /// Conditional jobs conclude `skipped` on most changes; that is not a
    /// failure.
    pub fn passed(self) -> bool {
        matches!(self, CiConclusion::Success | CiConclusion::Neutral | CiConclusion::Skipped)
    }

    /// True when the check really ran and failed: `failure` or `timed_out`.
    /// Failure Forensics explains only these; a cancelled, stale or
    /// action-required check did not pass but has no cause to find. The
    /// store's `ci_runs` queries count the same two values.
    pub fn ran_and_failed(self) -> bool {
        matches!(self, CiConclusion::Failure | CiConclusion::TimedOut)
    }
}

/// The latest state of one CI check on one commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiResult {
    /// Repository.
    pub repo: RepoKey,
    /// Commit the check ran on.
    pub head_sha: String,
    /// Check run name or commit status context.
    pub name: String,
    /// Kind of report.
    pub source: CiSource,
    /// Slug of the App that reported a check run, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// How it ended; `None` while it is queued or running.
    pub conclusion: Option<CiConclusion>,
    /// Provider's time for this state, Unix milliseconds. Orders reports.
    pub updated_at_ms: i64,
    /// Check suite of a check run. A re-run stays in its suite; another
    /// workflow with a job of the same name is a different suite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_suite: Option<u64>,
}

impl CiResult {
    /// True for ROMA's `ci-budget`, also where a workflow calls it: it fails
    /// when another job of its run was slow or failed. So how it ended on
    /// another commit says something only if the same jobs ran there. GitHub
    /// doesn't tell which jobs sum up others, hence by name.
    pub fn sums_up_others(&self) -> bool {
        self.source == CiSource::CheckRun && self.name.rsplit(" / ").next() == Some("ci-budget")
    }

    /// True for ROMA's `review-gate` status and the workflow job that sets
    /// it. A review gate follows the review, not the build: it stays pending
    /// until the review passes, so it is not a CI result.
    pub fn is_review_gate(&self) -> bool {
        self.name == "review-gate" || (self.source == CiSource::CheckRun && self.name.ends_with(" / review-gate"))
    }
}

/// A moment in a change request's life that Flow Autopsy times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowStep {
    /// Opened (as a draft or not).
    Opened,
    /// Marked ready for review.
    ReadyForReview,
    /// New commits pushed to it.
    HeadPushed,
    /// A review was submitted.
    Reviewed,
    /// Merged.
    Merged,
    /// Closed without merging.
    Closed,
}

impl FlowStep {
    /// The stable wire and storage value.
    pub fn as_str(self) -> &'static str {
        match self {
            FlowStep::Opened => "opened",
            FlowStep::ReadyForReview => "ready_for_review",
            FlowStep::HeadPushed => "head_pushed",
            FlowStep::Reviewed => "reviewed",
            FlowStep::Merged => "merged",
            FlowStep::Closed => "closed",
        }
    }

    /// Parses a wire value.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "opened" => Self::Opened,
            "ready_for_review" => Self::ReadyForReview,
            "head_pushed" => Self::HeadPushed,
            "reviewed" => Self::Reviewed,
            "merged" => Self::Merged,
            "closed" => Self::Closed,
            _ => return None,
        })
    }
}

/// One timed step of a change request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowMark {
    /// Repository.
    pub repo: RepoKey,
    /// Change request number.
    pub number: u64,
    /// What happened.
    pub step: FlowStep,
    /// When, by the provider's clock, Unix milliseconds.
    pub at_ms: i64,
}

/// A provider event after normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    /// A change request was opened, updated, closed or merged.
    ChangeRequestUpdated {
        /// Installation that delivered it, used to fetch code.
        installation_id: Option<u64>,
        /// State after the change.
        state: ChangeRequestState,
    },
    /// A branch was pushed.
    BranchPushed {
        /// Installation that delivered it.
        installation_id: Option<u64>,
        /// What moved.
        push: BranchPush,
    },
    /// A CI check started, changed or finished on a commit.
    CiReported {
        /// Installation that delivered it.
        installation_id: Option<u64>,
        /// The check's state.
        result: CiResult,
    },
    /// A change request reached a step Flow Autopsy times.
    FlowMarked(FlowMark),
    /// Repositories were added to or removed from an installation.
    InstallationChanged(InstallationChange),
    /// Received and stored, but nothing to do in this milestone.
    Ignored {
        /// Why, in words an operator understands.
        reason: String,
    },
}

/// True when `s` is a full hexadecimal Git object id (SHA-1 or SHA-256).
pub fn is_object_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::Provider;

    #[test]
    fn only_failure_and_timeout_count_as_ran_and_failed() {
        use CiConclusion::*;
        for c in [Success, Failure, Neutral, Cancelled, Skipped, TimedOut, ActionRequired, Stale] {
            assert_eq!(c.ran_and_failed(), matches!(c, Failure | TimedOut), "{}", c.as_str());
            assert!(!(c.ran_and_failed() && c.passed()), "{} is both", c.as_str());
        }
    }

    #[test]
    fn object_ids() {
        assert!(is_object_id(&"a".repeat(40)));
        assert!(is_object_id(&"0".repeat(64)));
        assert!(!is_object_id(&"A".repeat(40)));
        assert!(!is_object_id(&"a".repeat(39)));
        assert!(!is_object_id("--upload-pack=x"));
    }

    #[test]
    fn ci_values_round_trip() {
        for c in [
            CiConclusion::Success,
            CiConclusion::Failure,
            CiConclusion::Neutral,
            CiConclusion::Cancelled,
            CiConclusion::Skipped,
            CiConclusion::TimedOut,
            CiConclusion::ActionRequired,
            CiConclusion::Stale,
        ] {
            assert_eq!(CiConclusion::parse(c.as_str()), Some(c));
            assert_eq!(serde_json::to_value(c).unwrap(), c.as_str());
        }
        for s in [CiSource::CheckRun, CiSource::CommitStatus] {
            assert_eq!(CiSource::parse(s.as_str()), Some(s));
        }
        for c in [CiConclusion::Success, CiConclusion::Neutral, CiConclusion::Skipped] {
            assert!(c.passed(), "{c:?}");
        }
        for c in [
            CiConclusion::Failure,
            CiConclusion::Cancelled,
            CiConclusion::TimedOut,
            CiConclusion::ActionRequired,
            CiConclusion::Stale,
        ] {
            assert!(!c.passed(), "{c:?}");
        }
        assert_eq!(CiConclusion::parse("error"), None);
    }

    #[test]
    fn wire_format_is_stable() {
        let ev = DomainEvent::Ignored { reason: "ping".into() };
        assert_eq!(serde_json::to_string(&ev).unwrap(), r#"{"type":"ignored","reason":"ping"}"#);
        let state = ChangeRequestState {
            repo: RepoKey::new(Provider::Github, "o", "r").unwrap(),
            number: 7,
            title: "t".into(),
            status: ChangeRequestStatus::Merged,
            draft: false,
            base_ref: "main".into(),
            base_sha: "b".into(),
            head_ref: "f".into(),
            head_sha: "h".into(),
            updated_at_ms: 1,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["status"], "merged");
        assert_eq!(json["repo"]["provider"], "github");
        for s in [ChangeRequestStatus::Open, ChangeRequestStatus::Closed, ChangeRequestStatus::Merged] {
            assert_eq!(ChangeRequestStatus::parse(s.as_str()), Some(s));
        }
    }
}
