//! Normalization against full-size webhook payloads.

use rivet_core::{ChangeRequestStatus, DomainEvent};
use rivet_github::normalize;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn pull_request_synchronize() {
    let out = normalize("pull_request", &fixture("pull_request_synchronize.json")).unwrap();
    let DomainEvent::ChangeRequestUpdated { installation_id, state } = &out[0] else { panic!("{out:?}") };
    assert_eq!(*installation_id, Some(987654));
    assert_eq!(state.repo.to_string(), "github:octo-org/widgets");
    assert_eq!(state.number, 12);
    assert_eq!(state.status, ChangeRequestStatus::Open);
    assert_eq!(state.head_sha, "2".repeat(40));
    assert_eq!(state.base_sha, "4".repeat(40));
    assert_eq!(state.base_ref, "main");
    assert_eq!(state.updated_at_ms, 1_797_150_600_000);
}

#[test]
fn merged_pull_request() {
    let out = normalize("pull_request", &fixture("pull_request_closed_merged.json")).unwrap();
    let DomainEvent::ChangeRequestUpdated { state, .. } = &out[0] else { panic!() };
    assert_eq!(state.status, ChangeRequestStatus::Merged);
}

#[test]
fn push() {
    let out = normalize("push", &fixture("push.json")).unwrap();
    let DomainEvent::BranchPushed { installation_id, push } = &out[0] else { panic!() };
    assert_eq!(*installation_id, Some(987654));
    assert_eq!(push.git_ref, "refs/heads/main");
    assert_eq!(push.after, "5".repeat(40));
}

#[test]
fn installation_events() {
    let out = normalize("installation_repositories", &fixture("installation_repositories_added.json")).unwrap();
    let DomainEvent::InstallationChanged(change) = &out[0] else { panic!() };
    assert_eq!(change.added.len(), 2);
    assert!(change.removed.is_empty() && !change.uninstalled);

    let out = normalize("installation", &fixture("installation_deleted.json")).unwrap();
    let DomainEvent::InstallationChanged(change) = &out[0] else { panic!() };
    assert!(change.uninstalled);
    assert_eq!(change.removed[0].full_name(), "octo-org/widgets");
}

#[test]
fn invalid_values_are_rejected_not_passed_on() {
    let body = String::from_utf8(fixture("pull_request_synchronize.json")).unwrap();
    let cases = [
        body.replacen(
            "2222222222222222222222222222222222222222\",\n      \"repo",
            "--upload-pack=x\",\n      \"repo",
            1,
        ),
        body.replace(
            "\"full_name\": \"octo-org/widgets\",\n    \"private\"",
            "\"full_name\": \"../etc\",\n    \"private\"",
        ),
        body.replace("2026-12-13T08:30:00Z", "yesterday"),
        body.replacen("\"state\": \"open\"", "\"state\": \"weird\"", 1),
        body.replace("\"ref\": \"main\"", "\"ref\": \"-main\""),
        "not json".to_string(),
    ];
    for (i, case) in cases.iter().enumerate() {
        assert_ne!(case, &body, "case {i} did not change the fixture");
        assert!(normalize("pull_request", case.as_bytes()).is_err(), "case {i} was accepted");
    }
}
