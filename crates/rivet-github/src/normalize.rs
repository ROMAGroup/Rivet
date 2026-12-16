//! Turns GitHub webhook payloads into provider-independent events.
//!
//! Only the fields Rivet uses are read, and each is validated: object ids
//! must be hex, names must be valid repository names. A payload that fails
//! validation is an error, never a partly filled event.

use rivet_core::event::{BranchPush, InstallationChange, is_object_id};
use rivet_core::time::parse_rfc3339_ms;
use rivet_core::{ChangeRequestState, ChangeRequestStatus, DomainEvent, Provider, RepoKey};
use serde::Deserialize;
use thiserror::Error;

/// Why a payload could not be normalized.
#[derive(Debug, Error)]
pub enum NormalizeError {
    /// Not JSON, or missing a field the event type always has.
    #[error("{event} payload is not in the expected shape: {source}")]
    Shape {
        /// Event type.
        event: String,
        /// Parser error.
        source: serde_json::Error,
    },
    /// A field has a value GitHub would never send.
    #[error("{event} payload has an invalid {field}")]
    Invalid {
        /// Event type.
        event: String,
        /// Field name.
        field: &'static str,
    },
}

#[derive(Deserialize)]
struct Installation {
    id: u64,
}

#[derive(Deserialize)]
struct Repo {
    full_name: String,
}

#[derive(Deserialize)]
struct GitRef {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
}

#[derive(Deserialize)]
pub(crate) struct PullRequest {
    number: u64,
    title: String,
    state: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    merged: bool,
    updated_at: String,
    base: GitRef,
    head: GitRef,
}

#[derive(Deserialize)]
struct PullRequestEvent {
    pull_request: PullRequest,
    repository: Repo,
    installation: Option<Installation>,
}

#[derive(Deserialize)]
struct PushEvent {
    #[serde(rename = "ref")]
    name: String,
    before: String,
    after: String,
    repository: Repo,
    installation: Option<Installation>,
}

#[derive(Deserialize)]
struct InstallationEvent {
    action: String,
    installation: Installation,
    #[serde(default)]
    repositories: Vec<Repo>,
    #[serde(default)]
    repositories_added: Vec<Repo>,
    #[serde(default)]
    repositories_removed: Vec<Repo>,
}

fn parse<'a, T: Deserialize<'a>>(event: &str, body: &'a [u8]) -> Result<T, NormalizeError> {
    serde_json::from_slice(body).map_err(|source| NormalizeError::Shape { event: event.into(), source })
}

fn repo_key(event: &str, full_name: &str) -> Result<RepoKey, NormalizeError> {
    let invalid = || NormalizeError::Invalid { event: event.into(), field: "repository.full_name" };
    let (owner, name) = full_name.split_once('/').ok_or_else(invalid)?;
    RepoKey::new(Provider::Github, owner, name).map_err(|_| invalid())
}

fn check_ref(event: &str, field: &'static str, name: &str) -> Result<(), NormalizeError> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.bytes().any(|b| b.is_ascii_control() || b" ~^:?*[\\".contains(&b));
    if ok { Ok(()) } else { Err(NormalizeError::Invalid { event: event.into(), field }) }
}

fn check_oid(event: &str, field: &'static str, oid: &str) -> Result<(), NormalizeError> {
    if is_object_id(oid) { Ok(()) } else { Err(NormalizeError::Invalid { event: event.into(), field }) }
}

/// Validates a pull request object (from a webhook or the REST API) and
/// turns it into provider-independent state.
pub(crate) fn pull_request_state(
    event: &str,
    repo: RepoKey,
    pr: PullRequest,
) -> Result<ChangeRequestState, NormalizeError> {
    check_oid(event, "pull_request.base.sha", &pr.base.sha)?;
    check_oid(event, "pull_request.head.sha", &pr.head.sha)?;
    check_ref(event, "pull_request.base.ref", &pr.base.name)?;
    check_ref(event, "pull_request.head.ref", &pr.head.name)?;
    let updated_at_ms = parse_rfc3339_ms(&pr.updated_at)
        .ok_or(NormalizeError::Invalid { event: event.into(), field: "pull_request.updated_at" })?;
    let status = match (pr.state.as_str(), pr.merged) {
        ("open", _) => ChangeRequestStatus::Open,
        ("closed", true) => ChangeRequestStatus::Merged,
        ("closed", false) => ChangeRequestStatus::Closed,
        _ => return Err(NormalizeError::Invalid { event: event.into(), field: "pull_request.state" }),
    };
    Ok(ChangeRequestState {
        repo,
        number: pr.number,
        title: pr.title.chars().take(512).collect(),
        status,
        draft: pr.draft,
        base_ref: pr.base.name,
        base_sha: pr.base.sha,
        head_ref: pr.head.name,
        head_sha: pr.head.sha,
        updated_at_ms,
    })
}

/// Normalizes one delivery. `event` is the `X-GitHub-Event` header.
/// Event types Rivet does not use yet become [`DomainEvent::Ignored`].
pub fn normalize(event: &str, body: &[u8]) -> Result<Vec<DomainEvent>, NormalizeError> {
    match event {
        "pull_request" => {
            let p: PullRequestEvent = parse(event, body)?;
            let state = pull_request_state(event, repo_key(event, &p.repository.full_name)?, p.pull_request)?;
            Ok(vec![DomainEvent::ChangeRequestUpdated { installation_id: p.installation.map(|i| i.id), state }])
        }
        "push" => {
            let p: PushEvent = parse(event, body)?;
            check_oid(event, "before", &p.before)?;
            check_oid(event, "after", &p.after)?;
            check_ref(event, "ref", &p.name)?;
            let push = BranchPush {
                repo: repo_key(event, &p.repository.full_name)?,
                git_ref: p.name,
                before: p.before,
                after: p.after,
            };
            Ok(vec![DomainEvent::BranchPushed { installation_id: p.installation.map(|i| i.id), push }])
        }
        "installation" | "installation_repositories" => {
            let p: InstallationEvent = parse(event, body)?;
            let keys = |repos: &[Repo]| -> Result<Vec<RepoKey>, NormalizeError> {
                repos.iter().map(|r| repo_key(event, &r.full_name)).collect()
            };
            let uninstalled = event == "installation" && matches!(p.action.as_str(), "deleted" | "suspend");
            let (added, removed) = match (event, p.action.as_str()) {
                ("installation", "created" | "unsuspend" | "new_permissions_accepted") => {
                    (keys(&p.repositories)?, vec![])
                }
                ("installation", "deleted" | "suspend") => (vec![], keys(&p.repositories)?),
                _ => (keys(&p.repositories_added)?, keys(&p.repositories_removed)?),
            };
            Ok(vec![DomainEvent::InstallationChanged(InstallationChange {
                installation_id: p.installation.id,
                added,
                removed,
                uninstalled,
            })])
        }
        other => Ok(vec![DomainEvent::Ignored { reason: format!("{other} events are not used yet") }]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_events_are_ignored_not_errors() {
        let out = normalize("ping", b"{\"zen\":\"x\"}").unwrap();
        assert!(matches!(&out[0], DomainEvent::Ignored { reason } if reason.contains("ping")));
    }

    #[test]
    fn ref_names_are_checked() {
        for bad in ["", "-x", "a..b", "a b", "a~1", "a:b", "x\u{7}"] {
            assert!(check_ref("push", "ref", bad).is_err(), "{bad:?}");
        }
        for good in ["main", "refs/heads/feature/x", "claude/rivet-ingest", "v1.0"] {
            assert!(check_ref("push", "ref", good).is_ok(), "{good:?}");
        }
    }
}
