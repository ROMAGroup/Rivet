//! Independent review of #6 (reviewer session_01DUMY7oRHLHyCLFVrmgjLBJ).
//! Each test closes a sabotage run that no existing test caught: the code
//! on the PR head passes all of them; each fails with the named check or
//! mapping removed.

use rivet_core::{ChangeRequestStatus, DomainEvent};
use rivet_github::normalize;
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn run(event: &str, v: &Value) -> Result<Vec<DomainEvent>, rivet_github::normalize::NormalizeError> {
    normalize(event, v.to_string().as_bytes())
}

fn pr_with(path: &[&str], value: Value) -> Value {
    let mut v = fixture("pull_request_synchronize.json");
    let mut at = &mut v["pull_request"];
    for p in &path[..path.len() - 1] {
        at = &mut at[*p];
    }
    at[path[path.len() - 1]] = value;
    v
}

fn state(v: &Value) -> rivet_core::ChangeRequestState {
    match run("pull_request", v).unwrap().remove(0) {
        DomainEvent::ChangeRequestUpdated { state, .. } => state,
        other => panic!("{other:?}"),
    }
}

/// Sabotage: dropping the push's `before`/`after`/`ref` checks.
#[test]
fn rv_push_fields_are_validated() {
    let base = fixture("push.json");
    for (field, bad) in
        [("before", "--upload-pack=x"), ("after", "HEAD"), ("after", "5555"), ("ref", "-x"), ("ref", "refs/heads/a..b")]
    {
        let mut v = base.clone();
        v[field] = json!(bad);
        assert!(run("push", &v).is_err(), "push {field}={bad:?} was accepted");
    }
    assert!(run("push", &base).is_ok());
}

/// Sabotage: dropping the base.sha and head.ref checks.
#[test]
fn rv_pull_request_base_sha_and_head_ref_are_validated() {
    assert!(run("pull_request", &pr_with(&["base", "sha"], json!("main"))).is_err());
    assert!(run("pull_request", &pr_with(&["head", "ref"], json!("-x"))).is_err());
    assert!(run("pull_request", &pr_with(&["head", "ref"], json!("a b"))).is_err());
}

/// Sabotage: a closed, unmerged PR mapped to Merged.
#[test]
fn rv_closed_unmerged_is_closed() {
    let mut v = pr_with(&["state"], json!("closed"));
    v["pull_request"]["merged"] = json!(false);
    assert_eq!(state(&v).status, ChangeRequestStatus::Closed);
}

/// Sabotage: draft not carried over; title not capped.
#[test]
fn rv_draft_and_title_cap() {
    assert!(state(&pr_with(&["draft"], json!(true))).draft);
    assert!(!state(&pr_with(&["draft"], json!(false))).draft);
    let long = "é".repeat(2000);
    assert_eq!(state(&pr_with(&["title"], json!(long))).title.chars().count(), 512);
}

/// Sabotage: `suspend` not treated as uninstalled; `created` not adding its
/// repositories.
#[test]
fn rv_installation_suspend_and_created() {
    let mut v = fixture("installation_deleted.json");
    v["action"] = json!("suspend");
    let DomainEvent::InstallationChanged(c) = run("installation", &v).unwrap().remove(0) else { panic!() };
    assert!(c.uninstalled && c.added.is_empty());
    assert_eq!(c.removed[0].full_name(), "octo-org/widgets");

    v["action"] = json!("created");
    let DomainEvent::InstallationChanged(c) = run("installation", &v).unwrap().remove(0) else { panic!() };
    assert!(!c.uninstalled && c.removed.is_empty());
    assert_eq!(c.added[0].full_name(), "octo-org/widgets");
}
