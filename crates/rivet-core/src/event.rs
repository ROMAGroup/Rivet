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
    fn object_ids() {
        assert!(is_object_id(&"a".repeat(40)));
        assert!(is_object_id(&"0".repeat(64)));
        assert!(!is_object_id(&"A".repeat(40)));
        assert!(!is_object_id(&"a".repeat(39)));
        assert!(!is_object_id("--upload-pack=x"));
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
