//! Turns GitHub webhook payloads into provider-independent events.
//!
//! Only the fields Rivet uses are read, and each is validated: object ids
//! must be hex, names must be valid repository names. A payload that fails
//! validation is an error, never a partly filled event.

use rivet_core::event::{
    BranchPush, CiConclusion, CiResult, CiSource, FlowMark, FlowStep, InstallationChange, is_object_id,
};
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
    /// `null` when a fork is gone.
    #[serde(default)]
    repo: Option<RefRepo>,
}

#[derive(Deserialize)]
struct RefRepo {
    id: u64,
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
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    closed_at: Option<String>,
}

#[derive(Deserialize)]
struct PullRequestEvent {
    #[serde(default)]
    action: String,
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
struct Review {
    submitted_at: Option<String>,
}

#[derive(Deserialize)]
struct ReviewedPullRequest {
    number: u64,
}

#[derive(Deserialize)]
struct ReviewEvent {
    action: String,
    review: Review,
    pull_request: ReviewedPullRequest,
    repository: Repo,
}

#[derive(Deserialize)]
struct App {
    slug: String,
}

#[derive(Deserialize)]
struct CheckRunBody {
    name: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    app: Option<App>,
    check_suite: Option<SuiteRef>,
}

#[derive(Deserialize)]
struct SuiteRef {
    id: u64,
}

#[derive(Deserialize)]
struct CheckRunEvent {
    check_run: CheckRunBody,
    repository: Repo,
    installation: Option<Installation>,
}

#[derive(Deserialize)]
struct StatusEvent {
    sha: String,
    context: String,
    state: String,
    updated_at: String,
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

impl PullRequest {
    /// GitHub's id of the repository that this is a pull request of.
    pub(crate) fn repository_id(&self) -> Option<u64> {
        self.base.repo.as_ref().map(|r| r.id)
    }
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

fn pr_updated(event: &str, t: &str) -> Result<i64, NormalizeError> {
    parse_rfc3339_ms(t).ok_or(NormalizeError::Invalid { event: event.into(), field: "pull_request.updated_at" })
}

/// Longest check name kept, in characters.
const MAX_CHECK_NAME: usize = 200;

fn check_name(event: &str, name: &str) -> Result<String, NormalizeError> {
    let name: String = name.chars().take(MAX_CHECK_NAME).collect();
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(NormalizeError::Invalid { event: event.into(), field: "name" });
    }
    Ok(name)
}

fn check_run_result(event: &str, p: CheckRunEvent) -> Result<CiResult, NormalizeError> {
    let run = p.check_run;
    check_oid(event, "check_run.head_sha", &run.head_sha)?;
    let conclusion = match run.status.as_str() {
        "completed" => {
            let c = run.conclusion.as_deref().unwrap_or_default();
            Some(
                CiConclusion::parse(c)
                    .ok_or(NormalizeError::Invalid { event: event.into(), field: "check_run.conclusion" })?,
            )
        }
        "queued" | "in_progress" | "requested" | "waiting" | "pending" => None,
        _ => return Err(NormalizeError::Invalid { event: event.into(), field: "check_run.status" }),
    };
    // The latest time the run reports orders its states; a run that has not
    // started yet sorts before any that has.
    let time = if conclusion.is_some() { run.completed_at.or(run.started_at) } else { run.started_at };
    let updated_at_ms = match time {
        Some(t) => parse_rfc3339_ms(&t)
            .ok_or(NormalizeError::Invalid { event: event.into(), field: "check_run.completed_at" })?,
        None => 0,
    };
    Ok(CiResult {
        repo: repo_key(event, &p.repository.full_name)?,
        head_sha: run.head_sha,
        name: check_name(event, &run.name)?,
        source: CiSource::CheckRun,
        app: run.app.map(|a| a.slug.chars().take(100).collect()),
        conclusion,
        updated_at_ms,
        check_suite: run.check_suite.map(|s| s.id),
    })
}

fn status_result(event: &str, p: StatusEvent) -> Result<CiResult, NormalizeError> {
    check_oid(event, "sha", &p.sha)?;
    let conclusion = match p.state.as_str() {
        "pending" => None,
        "success" => Some(CiConclusion::Success),
        "failure" | "error" => Some(CiConclusion::Failure),
        _ => return Err(NormalizeError::Invalid { event: event.into(), field: "state" }),
    };
    let updated_at_ms =
        parse_rfc3339_ms(&p.updated_at).ok_or(NormalizeError::Invalid { event: event.into(), field: "updated_at" })?;
    Ok(CiResult {
        repo: repo_key(event, &p.repository.full_name)?,
        head_sha: p.sha,
        name: check_name(event, &p.context)?,
        source: CiSource::CommitStatus,
        app: None,
        conclusion,
        updated_at_ms,
        check_suite: None,
    })
}

/// Normalizes one delivery. `event` is the `X-GitHub-Event` header.
/// Event types Rivet does not use yet become [`DomainEvent::Ignored`].
pub fn normalize(event: &str, body: &[u8]) -> Result<Vec<DomainEvent>, NormalizeError> {
    match event {
        "pull_request" => {
            let p: PullRequestEvent = parse(event, body)?;
            let repo = repo_key(event, &p.repository.full_name)?;
            let time = |field: &'static str, t: &Option<String>| -> Result<Option<i64>, NormalizeError> {
                t.as_deref()
                    .map(|t| parse_rfc3339_ms(t).ok_or(NormalizeError::Invalid { event: event.into(), field }))
                    .transpose()
            };
            let pr = &p.pull_request;
            let step = match p.action.as_str() {
                "opened" => time("pull_request.created_at", &pr.created_at)?.map(|at| (FlowStep::Opened, at)),
                "ready_for_review" => Some((FlowStep::ReadyForReview, pr_updated(event, &pr.updated_at)?)),
                "synchronize" => Some((FlowStep::HeadPushed, pr_updated(event, &pr.updated_at)?)),
                "closed" => match (
                    time("pull_request.merged_at", &pr.merged_at)?,
                    time("pull_request.closed_at", &pr.closed_at)?,
                ) {
                    (Some(at), _) => Some((FlowStep::Merged, at)),
                    (None, Some(at)) => Some((FlowStep::Closed, at)),
                    (None, None) => None,
                },
                _ => None,
            };
            let number = pr.number;
            let state = pull_request_state(event, repo.clone(), p.pull_request)?;
            let mut out =
                vec![DomainEvent::ChangeRequestUpdated { installation_id: p.installation.map(|i| i.id), state }];
            if let Some((step, at_ms)) = step {
                out.push(DomainEvent::FlowMarked(FlowMark { repo, number, step, at_ms }));
            }
            Ok(out)
        }
        "pull_request_review" => {
            let p: ReviewEvent = parse(event, body)?;
            let at = match (p.action.as_str(), p.review.submitted_at.as_deref()) {
                ("submitted", Some(t)) => Some(
                    parse_rfc3339_ms(t)
                        .ok_or(NormalizeError::Invalid { event: event.into(), field: "review.submitted_at" })?,
                ),
                _ => None,
            };
            Ok(match at {
                Some(at_ms) => vec![DomainEvent::FlowMarked(FlowMark {
                    repo: repo_key(event, &p.repository.full_name)?,
                    number: p.pull_request.number,
                    step: FlowStep::Reviewed,
                    at_ms,
                })],
                None => vec![DomainEvent::Ignored { reason: format!("review {} is not timed", p.action) }],
            })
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
        "check_run" => {
            let p: CheckRunEvent = parse(event, body)?;
            let installation_id = p.installation.as_ref().map(|i| i.id);
            Ok(vec![DomainEvent::CiReported { installation_id, result: check_run_result(event, p)? }])
        }
        "status" => {
            let p: StatusEvent = parse(event, body)?;
            let installation_id = p.installation.as_ref().map(|i| i.id);
            Ok(vec![DomainEvent::CiReported { installation_id, result: status_result(event, p)? }])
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

/// A repository an event names, with GitHub's own id for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRepository {
    /// Its name when the event was sent.
    pub repo: RepoKey,
    /// GitHub's id: the same for as long as the repository exists.
    pub id: u64,
    /// The event says that the App has left it.
    pub left: bool,
}

/// Every repository an event names, and the installation that sent it.
/// Those without an id, which GitHub always gives, are left out, and so is
/// everything in an event that [`normalize`] rejects.
pub fn named_repositories(body: &[u8]) -> (Option<u64>, Vec<NamedRepository>) {
    #[derive(Deserialize)]
    struct Named {
        id: Option<u64>,
        full_name: String,
    }
    #[derive(Deserialize)]
    struct Event {
        #[serde(default)]
        action: String,
        installation: Option<Installation>,
        repository: Option<Named>,
        #[serde(default)]
        repositories: Vec<Named>,
        #[serde(default)]
        repositories_added: Vec<Named>,
        #[serde(default)]
        repositories_removed: Vec<Named>,
    }
    let Ok(e) = serde_json::from_slice::<Event>(body) else { return (None, vec![]) };
    let ends = e.repository.is_none() && matches!(e.action.as_str(), "deleted" | "suspend");
    let lists = [(e.repositories, ends), (e.repositories_added, false), (e.repositories_removed, true)];
    let one = e.repository.into_iter().map(|r| (r, false));
    let all = one.chain(lists.into_iter().flat_map(|(list, left)| list.into_iter().map(move |r| (r, left))));
    let named = all
        .filter_map(|(r, left)| Some(NamedRepository { repo: repo_key("event", &r.full_name).ok()?, id: r.id?, left }));
    (e.installation.map(|i| i.id), named.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_events_are_ignored_not_errors() {
        let out = normalize("ping", b"{\"zen\":\"x\"}").unwrap();
        assert!(matches!(&out[0], DomainEvent::Ignored { reason } if reason.contains("ping")));
    }

    fn check_run(status: &str, conclusion: Option<&str>, completed: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "completed",
            "installation": { "id": 7 },
            "repository": { "full_name": "roma/fixture" },
            "check_run": {
                "name": "test (ubuntu)", "head_sha": "a".repeat(40), "status": status,
                "conclusion": conclusion, "started_at": "2026-12-19T10:00:00Z", "completed_at": completed,
                "app": { "slug": "github-actions" },
                "check_suite": { "id": 136496383223u64 },
            },
        }))
        .unwrap()
    }

    fn only_ci(out: Vec<DomainEvent>) -> CiResult {
        match out.into_iter().next() {
            Some(DomainEvent::CiReported { installation_id: Some(7), result }) => result,
            other => panic!("expected a CI result, got {other:?}"),
        }
    }

    #[test]
    fn check_runs_become_ci_results() {
        let done = only_ci(
            normalize("check_run", &check_run("completed", Some("failure"), Some("2026-12-19T10:05:00Z"))).unwrap(),
        );
        assert_eq!(done.name, "test (ubuntu)");
        assert_eq!(done.source, CiSource::CheckRun);
        assert_eq!(done.app.as_deref(), Some("github-actions"));
        assert_eq!(done.conclusion, Some(CiConclusion::Failure));
        assert_eq!(done.check_suite, Some(136496383223), "a re-run is told apart by its suite");
        let running = only_ci(normalize("check_run", &check_run("in_progress", None, None)).unwrap());
        assert_eq!(running.conclusion, None);
        assert!(running.updated_at_ms < done.updated_at_ms, "a finished run orders after its running state");
    }

    #[test]
    fn bad_check_runs_are_rejected() {
        for body in [
            check_run("completed", None, Some("2026-12-19T10:05:00Z")),
            check_run("completed", Some("exploded"), Some("2026-12-19T10:05:00Z")),
            check_run("teleported", None, None),
            check_run("completed", Some("success"), Some("yesterday")),
        ] {
            assert!(normalize("check_run", &body).is_err());
        }
        let mut v: serde_json::Value = serde_json::from_slice(&check_run("queued", None, None)).unwrap();
        v["check_run"]["head_sha"] = "--upload-pack=x".into();
        assert!(normalize("check_run", &serde_json::to_vec(&v).unwrap()).is_err());
        v["check_run"]["head_sha"] = "a".repeat(40).into();
        v["check_run"]["name"] = "line\nbreak".into();
        assert!(normalize("check_run", &serde_json::to_vec(&v).unwrap()).is_err());
        v["check_run"]["name"] = "x".repeat(500).into();
        assert_eq!(
            only_ci(normalize("check_run", &serde_json::to_vec(&v).unwrap()).unwrap()).name.len(),
            MAX_CHECK_NAME
        );
    }

    #[test]
    fn commit_statuses_become_ci_results() {
        let status = |state: &str| {
            serde_json::to_vec(&serde_json::json!({
                "installation": { "id": 7 },
                "repository": { "full_name": "roma/fixture" },
                "sha": "b".repeat(40), "context": "ci/legacy", "state": state,
                "updated_at": "2026-12-19T10:00:00Z",
            }))
            .unwrap()
        };
        let r = only_ci(normalize("status", &status("error")).unwrap());
        assert_eq!(
            (r.source, r.conclusion, r.name.as_str()),
            (CiSource::CommitStatus, Some(CiConclusion::Failure), "ci/legacy")
        );
        assert_eq!(only_ci(normalize("status", &status("pending")).unwrap()).conclusion, None);
        assert_eq!(only_ci(normalize("status", &status("success")).unwrap()).conclusion, Some(CiConclusion::Success));
        assert!(normalize("status", &status("weird")).is_err());
    }

    fn pr(action: &str, merged_at: Option<&str>) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": action,
            "repository": { "full_name": "roma/fixture" },
            "pull_request": {
                "number": 3, "title": "t", "state": if action == "closed" { "closed" } else { "open" },
                "merged": merged_at.is_some(), "updated_at": "2026-12-19T11:00:00Z",
                "created_at": "2026-12-19T10:00:00Z", "merged_at": merged_at, "closed_at": "2026-12-19T12:00:00Z",
                "base": { "ref": "main", "sha": "a".repeat(40) }, "head": { "ref": "x", "sha": "b".repeat(40) },
            },
        }))
        .unwrap()
    }

    fn step_of(out: &[DomainEvent]) -> Option<(FlowStep, i64)> {
        out.iter().find_map(|e| match e {
            DomainEvent::FlowMarked(m) => Some((m.step, m.at_ms)),
            _ => None,
        })
    }

    #[test]
    fn pull_request_actions_mark_flow_steps() {
        let at = |t: &str| parse_rfc3339_ms(t).unwrap();
        let cases = [
            ("opened", None, Some((FlowStep::Opened, at("2026-12-19T10:00:00Z")))),
            ("ready_for_review", None, Some((FlowStep::ReadyForReview, at("2026-12-19T11:00:00Z")))),
            ("synchronize", None, Some((FlowStep::HeadPushed, at("2026-12-19T11:00:00Z")))),
            ("closed", Some("2026-12-19T12:30:00Z"), Some((FlowStep::Merged, at("2026-12-19T12:30:00Z")))),
            ("closed", None, Some((FlowStep::Closed, at("2026-12-19T12:00:00Z")))),
            ("labeled", None, None),
            ("reopened", None, None),
        ];
        for (action, merged, want) in cases {
            let out = normalize("pull_request", &pr(action, merged)).unwrap();
            assert!(matches!(out[0], DomainEvent::ChangeRequestUpdated { .. }), "{action}");
            assert_eq!(step_of(&out), want, "{action}");
        }
    }

    #[test]
    fn submitted_reviews_are_timed() {
        let review = |action: &str, at: Option<&str>| {
            serde_json::to_vec(&serde_json::json!({
                "action": action, "review": { "submitted_at": at, "state": "approved" },
                "pull_request": { "number": 3 }, "repository": { "full_name": "roma/fixture" },
            }))
            .unwrap()
        };
        let out = normalize("pull_request_review", &review("submitted", Some("2026-12-19T10:30:00Z"))).unwrap();
        assert_eq!(step_of(&out).map(|s| s.0), Some(FlowStep::Reviewed));
        let out = normalize("pull_request_review", &review("dismissed", Some("2026-12-19T10:30:00Z"))).unwrap();
        assert!(matches!(out[0], DomainEvent::Ignored { .. }));
        assert!(normalize("pull_request_review", &review("submitted", Some("soon"))).is_err());
    }

    #[test]
    fn commit_statuses_with_bad_commit_ids_are_rejected() {
        for sha in ["--upload-pack=x".to_string(), "a".repeat(11), "\u{e9}".repeat(20)] {
            let body = serde_json::to_vec(&serde_json::json!({
                "installation": { "id": 7 },
                "repository": { "full_name": "roma/fixture" },
                "sha": sha, "context": "ci/legacy", "state": "success",
                "updated_at": "2026-12-19T10:00:00Z",
            }))
            .unwrap();
            assert!(normalize("status", &body).is_err(), "{sha}");
        }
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
