//! Worker end to end: stored deliveries in, passports and check runs out.
//! The "remote" is a local Git repository; publishing is recorded.

use anyhow::Result;
use rivet_cli::worker::{CHECK_NAME, Forge, WorkerConfig, drain, step};
use rivet_core::repo::RepoKey;
use rivet_github::app::CheckRun;
use rivet_index::git::testrepo::TestRepo;
use rivet_index::mirror::FetchAuth;
use rivet_store::{NewEvent, Store};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;

struct LocalForge {
    remote: PathBuf,
    published: RefCell<Vec<CheckRun>>,
    fail_publish: Cell<bool>,
}

impl Forge for LocalForge {
    fn clone_url(&self, _: &RepoKey) -> String {
        self.remote.display().to_string()
    }
    fn fetch_auth(&self, _: Option<u64>, _: &RepoKey) -> Result<Option<FetchAuth>> {
        Ok(None)
    }
    fn publish(&self, installation: Option<u64>, _: &RepoKey, run: &CheckRun) -> Result<Option<u64>> {
        anyhow::ensure!(installation == Some(42), "installation not recorded");
        anyhow::ensure!(!self.fail_publish.get(), "GitHub is down");
        self.published.borrow_mut().push(run.clone());
        Ok(Some(self.published.borrow().len() as u64))
    }
}

fn pr_event(number: u64, state: &str, base: &str, head: &str, updated: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
        "pull_request": {
            "number": number, "title": format!("Change {number}"), "state": state, "draft": false, "merged": false,
            "updated_at": updated,
            "base": { "ref": "main", "sha": base },
            "head": { "ref": format!("claude/change-{number}"), "sha": head },
        },
    }))
    .unwrap()
}

fn deliver(store: &Store, id: &str, kind: &str, body: &[u8]) {
    store
        .append_event(&NewEvent {
            provider: rivet_core::repo::Provider::Github,
            delivery_id: id,
            kind,
            payload: body,
            received_at_ms: rivet_store::now_ms(),
        })
        .unwrap();
}

struct Setup {
    remote: TestRepo,
    base: String,
    head: String,
    data: PathBuf,
}

impl Setup {
    fn new(tag: &str) -> Setup {
        let remote = TestRepo::new(tag);
        let base = remote.commit(
            &[
                ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
                ("src/lib.rs", "pub mod store;\n"),
                ("src/store.rs", "pub fn open() {}\n"),
                ("tests/store.rs", "#[test]\nfn opens() { app::store::open(); }\n"),
            ],
            "base",
        );
        remote.git(&["checkout", "-q", "-b", "topic"]);
        let head = remote.commit(&[("src/store.rs", "pub fn open() {\n    let _ = 1;\n}\n")], "edit");
        let data = std::env::temp_dir().join(format!("rivet-worker-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        Setup { remote, base, head, data }
    }
    fn forge(&self) -> LocalForge {
        LocalForge {
            remote: self.remote.path().to_path_buf(),
            published: RefCell::default(),
            fail_publish: Cell::new(false),
        }
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

#[test]
fn delivery_to_published_passport_idempotently() {
    let s = Setup::new("flow");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(5, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    assert_eq!(drain(&mut store, &forge, &cfg).unwrap(), 1);

    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let p = store.passport(&repo, 5, &s.head).unwrap().expect("passport saved");
    assert_eq!(p.changed_files.len(), 1);
    assert_eq!(p.changed_symbols[0].name, "open");
    assert_eq!(p.required_validation[0].target, "tests/store.rs");
    let runs = forge.published.borrow();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].name, CHECK_NAME);
    assert_eq!(runs[0].conclusion, "neutral");
    assert!(runs[0].summary.contains("tests/store.rs"), "{}", runs[0].summary);
    drop(runs);

    // A redelivery under a new id, an older update and a malformed payload
    // are all completed without new work.
    deliver(&store, "d2", "pull_request", &pr_event(5, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "d3", "pull_request", &pr_event(5, "open", &s.base, &s.base, "2026-12-13T09:00:00Z"));
    deliver(&store, "d4", "pull_request", b"{not json");
    deliver(&store, "d5", "ping", b"{}");
    assert_eq!(drain(&mut store, &forge, &cfg).unwrap(), 4);
    assert_eq!(forge.published.borrow().len(), 1, "nothing published twice");
    let counts = store.queue_counts().unwrap();
    assert_eq!((counts.done, counts.dead, counts.pending), (5, 0, 0));
    assert_eq!(store.change_request(&repo, 5).unwrap().unwrap().head_sha, s.head, "stale update did not win");
}

#[test]
fn failures_are_retried_not_lost() {
    let s = Setup::new("retry");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    forge.fail_publish.set(true);
    let mut cfg = WorkerConfig::new(s.data.clone());
    cfg.retry.base_delay_ms = 0; // retry at once, so the test needs no sleep
    deliver(&store, "d1", "pull_request", &pr_event(6, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    assert!(step(&mut store, &forge, &cfg).unwrap());
    let counts = store.queue_counts().unwrap();
    assert_eq!((counts.pending, counts.done), (1, 0), "scheduled for retry");
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    assert!(store.passport(&repo, 6, &s.head).unwrap().is_none(), "not marked done before publishing");

    forge.fail_publish.set(false);
    assert!(step(&mut store, &forge, &cfg).unwrap());
    assert_eq!(forge.published.borrow().len(), 1, "published on retry");
    assert_eq!(store.queue_counts().unwrap().done, 1);
    assert!(store.passport(&repo, 6, &s.head).unwrap().is_some());
}

/// A change too large to keep is answered at the first try, not failed and
/// tried again, and the answer says that it is not complete.
#[test]
fn a_change_larger_than_the_budget_is_still_answered() {
    let s = Setup::new("budget");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let mut cfg = WorkerConfig::new(s.data.clone());
    cfg.index.max_facts_bytes = 1000;
    // Not part of the change, and too long to read: what uses it is unknown.
    s.remote.git(&["checkout", "-q", &s.base]);
    let base = s.remote.commit(&[("src/big.rs", &format!("// {}\n", "x".repeat(3000)))], "big");
    cfg.index.max_file_bytes = 2000;
    let many = "pub fn f() {}\n".repeat(100);
    let head = s.remote.commit(&[("src/store.rs", &many)], "large");
    deliver(&store, "d1", "pull_request", &pr_event(5, "open", &base, &head, "2026-12-13T10:00:00Z"));
    assert_eq!(drain(&mut store, &forge, &cfg).unwrap(), 1);
    let counts = store.queue_counts().unwrap();
    assert_eq!((counts.done, counts.pending, counts.dead), (1, 0, 0));
    let runs = forge.published.borrow();
    assert!(runs[0].title.starts_with("at least 1 file(s) changed"), "{}", runs[0].title);
    assert!(runs[0].summary.contains("src/store.rs was not analysed"), "{}", runs[0].summary);
}

#[test]
fn closed_change_requests_are_not_analysed() {
    let s = Setup::new("closed");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(7, "closed", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    assert!(forge.published.borrow().is_empty());
}

fn check_run_event(name: &str, head: &str, status: &str, conclusion: Option<&str>, at: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": if status == "completed" { "completed" } else { "created" },
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
        "check_run": {
            "name": name, "head_sha": head, "status": status, "conclusion": conclusion,
            "started_at": "2026-12-13T10:01:00Z", "completed_at": if status == "completed" { Some(at) } else { None },
            "app": { "slug": "github-actions" },
        },
    }))
    .unwrap()
}

#[test]
fn a_pending_review_gate_does_not_hold_back_ci_results() {
    // ROMA's gate stays pending until the review passes, and the reviewer
    // needs the CI results before that.
    let s = Setup::new("gate-pending");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "d1", "pull_request", &pr_event(8, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "g1", "status", &status_event("review-gate", &s.head, "pending", "2026-12-13T10:01:00Z"));
    deliver(&store, "g2", "check_run", &check_run_event("gate / review-gate", &s.head, "in_progress", None, ""));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 8, &s.head).unwrap().unwrap();
    assert!(p.unknowns.iter().any(|u| u.code == "ci-none"), "a gate alone is no CI: {:?}", p.unknowns);

    // CI finishes while the gate still waits: the passport is updated.
    let done = check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:04:00Z");
    deliver(&store, "c1", "check_run", &done);
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(forge.published.borrow().len(), 2, "CI results reach the check run before the review ends");
    let p = store.passport(&repo, 8, &s.head).unwrap().unwrap();
    let targets: Vec<&str> = p.completed_validation.iter().map(|v| v.target.as_str()).collect();
    assert_eq!(targets, ["test"]);
    assert!(!p.unknowns.iter().any(|u| u.code.starts_with("ci-")), "{:?}", p.unknowns);

    // The gate ending, either way, is not news about CI.
    deliver(&store, "g3", "status", &status_event("review-gate", &s.head, "failure", "2026-12-13T10:30:00Z"));
    let job = check_run_event("gate / review-gate", &s.head, "completed", Some("success"), "2026-12-13T10:31:00Z");
    deliver(&store, "g4", "check_run", &job);
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(forge.published.borrow().len(), 2, "nothing published for a gate");

    // Another check that only sounds like a gate still counts as CI.
    let near = check_run_event("review-gate-tests", &s.head, "in_progress", None, "2026-12-13T10:32:00Z");
    deliver(&store, "c2", "check_run", &near);
    drain(&mut store, &forge, &cfg).unwrap();
    let ask = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_validation_plan","arguments":{"repo":"github:roma/fixture","number":8}}}"#;
    let answer: serde_json::Value = serde_json::from_str(&rivet_cli::mcp::handle(&store, ask).unwrap()).unwrap();
    let plan: serde_json::Value =
        serde_json::from_str(answer["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    let mut on_head: Vec<&str> =
        plan["ci_on_head"].as_array().unwrap().iter().map(|c| c["check"].as_str().unwrap()).collect();
    on_head.sort();
    assert_eq!(on_head, ["review-gate-tests", "test"]);
}

#[test]
fn a_failed_review_gate_is_not_ci_history() {
    // From the review of #37.
    let s = Setup::new("gate-history");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "d1", "pull_request", &pr_event(20, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "g1", "status", &status_event("review-gate", &s.head, "failure", "2026-12-13T10:01:00Z"));
    let test = check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:02:00Z");
    deliver(&store, "c1", "check_run", &test);
    deliver(&store, "d2", "pull_request", &pr_event(21, "open", &s.base, &s.head, "2026-12-13T10:03:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 21, &s.head).unwrap().unwrap();
    let risk: Vec<&str> = p.ci_risk.iter().map(|v| v.target.as_str()).collect();
    assert_eq!(risk, ["test"]);
}

#[test]
fn ci_results_update_the_passport_once_ci_finishes() {
    let s = Setup::new("ci");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "d1", "pull_request", &pr_event(8, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let first = store.passport(&repo, 8, &s.head).unwrap().unwrap();
    assert!(first.unknowns.iter().any(|u| u.code == "ci-none"), "{:?}", first.unknowns);

    // Two checks start; one finishes. Nothing is published while CI runs.
    deliver(&store, "c1", "check_run", &check_run_event("test", &s.head, "in_progress", None, ""));
    deliver(&store, "c2", "check_run", &check_run_event("lint", &s.head, "in_progress", None, ""));
    deliver(
        &store,
        "c3",
        "check_run",
        &check_run_event("lint", &s.head, "completed", Some("success"), "2026-12-13T10:02:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(forge.published.borrow().len(), 1, "no update while a check is still running");

    // Rivet's own check run never counts as CI and never triggers work.
    deliver(
        &store,
        "c4",
        "check_run",
        &check_run_event(CHECK_NAME, &s.head, "completed", Some("neutral"), "2026-12-13T10:03:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(forge.published.borrow().len(), 1);

    // The last check finishes: one update, failures first.
    deliver(
        &store,
        "c5",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:04:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();
    let runs = forge.published.borrow();
    assert_eq!(runs.len(), 2);
    assert!(runs[1].title.contains("1 CI check(s) not passed"), "{}", runs[1].title);
    assert!(runs[1].summary.contains("### CI results"), "{}", runs[1].summary);
    drop(runs);
    let p = store.passport(&repo, 8, &s.head).unwrap().unwrap();
    let targets: Vec<&str> = p.completed_validation.iter().map(|v| v.target.as_str()).collect();
    assert_eq!(targets, ["test", "lint"]);
    assert!(!p.unknowns.iter().any(|u| u.code.starts_with("ci-")), "{:?}", p.unknowns);

    // A redelivered result and a late "running" report change nothing.
    deliver(
        &store,
        "c6",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:04:00Z"),
    );
    deliver(&store, "c7", "check_run", &check_run_event("test", &s.head, "in_progress", None, ""));
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(forge.published.borrow().len(), 2, "nothing published twice");
    let counts = store.queue_counts().unwrap();
    assert_eq!((counts.done, counts.dead), (8, 0));
}

#[test]
fn ci_that_finished_before_analysis_is_in_the_first_passport() {
    let s = Setup::new("ci-early");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    deliver(
        &store,
        "c1",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("success"), "2026-12-13T09:59:00Z"),
    );
    deliver(&store, "d1", "pull_request", &pr_event(9, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let runs = forge.published.borrow();
    assert_eq!(runs.len(), 1);
    assert!(
        runs[0].summary.contains("`test`: CI check run from github-actions concluded success"),
        "{}",
        runs[0].summary
    );
}

fn push_event(git_ref: &str, before: &str, after: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "ref": git_ref, "before": before, "after": after,
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
    }))
    .unwrap()
}

#[test]
fn pushes_are_recorded_and_a_base_branch_push_warms_the_index() {
    let s = Setup::new("push");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "d1", "pull_request", &pr_event(10, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();

    // main moves on: a new file nobody has analysed yet.
    s.remote.git(&["checkout", "-q", "main"]);
    let main2 = s.remote.commit(&[("src/extra.rs", "pub fn extra() {}\n")], "main moves");
    deliver(&store, "p1", "push", &push_event("refs/heads/main", &s.base, &main2));
    // A push to a branch nothing targets is only recorded.
    deliver(&store, "p2", "push", &push_event("refs/heads/topic", &s.base, &s.head));
    // A deleted branch is recorded too.
    deliver(&store, "p3", "push", &push_event("refs/heads/old", &s.head, &"0".repeat(40)));
    assert_eq!(drain(&mut store, &forge, &cfg).unwrap(), 3);
    assert_eq!(forge.published.borrow().len(), 1, "a push publishes nothing");

    let pushes = store.pushes(&repo, "refs/heads/main", 10).unwrap();
    assert_eq!(pushes.len(), 1);
    assert_eq!(pushes[0].push.after, main2);
    assert_eq!(store.pushes(&repo, "refs/heads/old", 10).unwrap().len(), 1);

    // The mirror has the pushed commit and every file of it is cached.
    let mirror = rivet_index::git::GitRepo::open_or_init_bare(&s.data.join("mirrors/github/roma/fixture")).unwrap();
    assert!(mirror.has_commit(&main2));
    let (_, stats) = rivet_index::index_commit(&mirror, &main2, &store, &cfg.index).unwrap();
    assert_eq!(stats.cache_misses, 0, "the push already analysed every file");
    assert_eq!(store.queue_counts().unwrap().dead, 0);
}

#[test]
fn review_r29_deleting_a_base_branch_is_only_recorded() {
    let s = Setup::new("push-del-base");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "d1", "pull_request", &pr_event(10, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    // The branch an open pull request targets is deleted.
    deliver(&store, "p1", "push", &push_event("refs/heads/main", &s.base, &"0".repeat(40)));
    drain(&mut store, &forge, &cfg).unwrap();
    let q = store.queue_counts().unwrap();
    assert_eq!((q.pending, q.processing, q.dead), (0, 0, 0), "deleting a base branch must not fail: {q:?}");
    assert_eq!(store.pushes(&repo, "refs/heads/main", 10).unwrap().len(), 1);
}

#[test]
fn review_r29_a_push_nothing_targets_fetches_nothing() {
    let s = Setup::new("push-untargeted");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(10, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    s.remote.git(&["checkout", "-q", "-b", "side"]);
    let side = s.remote.commit(&[("src/side.rs", "pub fn side() {}\n")], "side work");
    deliver(&store, "p1", "push", &push_event("refs/heads/side", &s.head, &side));
    drain(&mut store, &forge, &cfg).unwrap();
    let mirror = rivet_index::git::GitRepo::open_or_init_bare(&s.data.join("mirrors/github/roma/fixture")).unwrap();
    assert!(!mirror.has_commit(&side), "a push to a branch no open pull request targets is only recorded");
}

#[test]
fn a_new_change_learns_which_checks_failed_on_earlier_ones() {
    let s = Setup::new("history");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    // An earlier change to the same module failed `test`.
    deliver(&store, "d1", "pull_request", &pr_event(11, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(
        &store,
        "c1",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:05:00Z"),
    );
    deliver(
        &store,
        "c2",
        "check_run",
        &check_run_event("lint", &s.head, "completed", Some("success"), "2026-12-13T10:05:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();

    // A second change to the same file, on its own branch.
    s.remote.git(&["checkout", "-q", "-b", "second", &s.base]);
    let second = s.remote.commit(&[("src/store.rs", "pub fn open() {\n    let _ = 2;\n}\n")], "second");
    deliver(&store, "d2", "pull_request", &pr_event(12, "open", &s.base, &second, "2026-12-13T11:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();

    let p = store.passport(&repo, 12, &second).unwrap().unwrap();
    let risk: Vec<&str> = p.ci_risk.iter().map(|v| v.target.as_str()).collect();
    assert_eq!(risk, ["test"], "only the check that failed is listed");
    assert!(p.ci_risk[0].reason.contains("1 of 1"), "{}", p.ci_risk[0].reason);
    let last = forge.published.borrow().last().unwrap().summary.clone();
    assert!(last.contains("### CI checks at risk"), "{last}");
    // The earlier change's own passport does not list itself.
    assert!(store.passport(&repo, 11, &s.head).unwrap().unwrap().ci_risk.is_empty());
}

#[test]
fn failed_checks_are_explained_against_the_base_and_reruns() {
    let s = Setup::new("forensics");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    // main's CI: `test` passed, `lint` was already failing.
    deliver(
        &store,
        "b1",
        "check_run",
        &check_run_event("test", &s.base, "completed", Some("success"), "2026-12-13T09:00:00Z"),
    );
    deliver(
        &store,
        "b2",
        "check_run",
        &check_run_event("lint", &s.base, "completed", Some("failure"), "2026-12-13T09:00:00Z"),
    );
    deliver(&store, "d1", "pull_request", &pr_event(13, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    // On the change: `test` fails, `lint` fails, `docs` fails, passes on a re-run, then fails again.
    deliver(
        &store,
        "c1",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:05:00Z"),
    );
    deliver(
        &store,
        "c2",
        "check_run",
        &check_run_event("lint", &s.head, "completed", Some("failure"), "2026-12-13T10:05:00Z"),
    );
    deliver(
        &store,
        "c3",
        "check_run",
        &check_run_event("docs", &s.head, "completed", Some("failure"), "2026-12-13T10:05:00Z"),
    );
    deliver(
        &store,
        "c4",
        "check_run",
        &check_run_event("docs", &s.head, "completed", Some("success"), "2026-12-13T10:06:00Z"),
    );
    deliver(
        &store,
        "c5",
        "check_run",
        &check_run_event("docs", &s.head, "completed", Some("failure"), "2026-12-13T10:07:00Z"),
    );
    // `build` was cancelled on the change: no cause to find. `fmt` was
    // cancelled on main and fails on the change: main says nothing either way.
    deliver(
        &store,
        "c6",
        "check_run",
        &check_run_event("build", &s.head, "completed", Some("cancelled"), "2026-12-13T10:05:00Z"),
    );
    deliver(
        &store,
        "b3",
        "check_run",
        &check_run_event("fmt", &s.base, "completed", Some("cancelled"), "2026-12-13T09:00:00Z"),
    );
    deliver(
        &store,
        "c7",
        "check_run",
        &check_run_event("fmt", &s.head, "completed", Some("failure"), "2026-12-13T10:05:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();

    let p = store.passport(&repo, 13, &s.head).unwrap().unwrap();
    let why: std::collections::BTreeMap<&str, &str> =
        p.ci_failures.iter().map(|v| (v.target.as_str(), v.reason.as_str())).collect();
    assert!(why["test"].starts_with("Passed on the base commit"), "{why:?}");
    assert!(why["lint"].starts_with("Already failing on the base commit"), "{why:?}");
    assert!(why["docs"].starts_with("Flaky: it both passed and failed on this commit"), "{why:?}");
    assert!(!why.contains_key("build"), "a cancelled check is not explained: {why:?}");
    assert!(why["fmt"].starts_with("Cause unknown"), "{why:?}");
    let last = forge.published.borrow().last().unwrap().summary.clone();
    assert!(last.contains("### Why CI failed"), "{last}");
}

/// A check run in a given check suite.
fn suite_check_run(name: &str, head: &str, conclusion: &str, suite: u64, at: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": "completed",
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
        "check_run": {
            "name": name, "head_sha": head, "status": "completed", "conclusion": conclusion,
            "started_at": "2026-12-13T10:01:00Z", "completed_at": at,
            "app": { "slug": "github-actions" },
            "check_suite": { "id": suite },
        },
    }))
    .unwrap()
}

/// Why `name` stands where it does in the passport: its CI rows, and the
/// reasons given for its failures.
fn ci_story(store: &Store, number: u64, head: &str, name: &str) -> (Vec<String>, Vec<String>) {
    let p = store.passport(&RepoKey::parse("github:roma/fixture").unwrap(), number, head).unwrap().unwrap();
    let rows = p.completed_validation.iter().filter(|v| v.target == name).map(|v| v.reason.clone()).collect();
    let why = p.ci_failures.iter().filter(|v| v.target == name).map(|v| v.reason.clone()).collect();
    (rows, why)
}

#[test]
fn a_failed_job_is_not_hidden_by_another_workflows_pass() {
    // AgentEvals' check and replays workflows each end in `budget / ci-budget`.
    let s = Setup::new("two-budgets");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let budget = "budget / ci-budget";
    for (i, (name, sha, conclusion, suite)) in [
        ("check", &s.base, "success", 1),
        (budget, &s.base, "success", 1),
        ("replays", &s.base, "success", 2),
        (budget, &s.base, "failure", 2),
        ("check", &s.head, "success", 10),
        (budget, &s.head, "failure", 10),
        ("replays", &s.head, "success", 20),
        (budget, &s.head, "failure", 20),
        (budget, &s.head, "success", 20),
    ]
    .into_iter()
    .enumerate()
    {
        let at = format!("2026-12-13T10:0{i}:00Z");
        deliver(&store, &format!("c{i}"), "check_run", &suite_check_run(name, sha, conclusion, suite, &at));
    }
    deliver(&store, "d1", "pull_request", &pr_event(41, "open", &s.base, &s.head, "2026-12-13T10:30:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let (rows, why) = ci_story(&store, 41, &s.head, budget);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows[0].contains("failure") && rows[1].contains("success"), "{rows:?}");
    // Not flaky: the re-run was the other workflow's. The base has a pass
    // and a failure of that name, so it says nothing.
    assert!(why.len() == 1 && why[0].starts_with("Cause unknown"), "{why:?}");
    let p = store.passport(&RepoKey::parse("github:roma/fixture").unwrap(), 41, &s.head).unwrap().unwrap();
    let said = format!("{:?}", p.ci_failures[0].evidence);
    assert!(said.contains("on the base commit") && said.contains(": success, failure"), "{said}");
    let title = forge.published.borrow().last().unwrap().title.clone();
    assert!(title.contains("1 CI check(s) not passed"), "{title}");
}

/// `ci-budget` fails when another job was slow. On a commit where that job
/// did not run, it can only have ended otherwise.
#[test]
fn a_job_that_sums_up_others_is_compared_only_where_the_same_ones_ran() {
    let budget = "budget / ci-budget";
    // The other jobs on the base, how the budget ended there, those on the
    // change, and what is said of its failure there.
    let cases: [(&[&str], &str, &[&str], &str); 6] = [
        (&["check", "web"], "success", &["check", "web"], "Passed on the base commit"),
        (&["check"], "success", &["check", "web"], "Cause unknown: it sums up other jobs"),
        (&["check", "web"], "success", &["check"], "Passed on the base commit"),
        (&["check", "web"], "failure", &["check"], "Cause unknown: it sums up other jobs"),
        (&["check"], "failure", &["check", "web"], "Already failing on the base commit"),
        (&["-check", "web"], "success", &["check", "web"], "Cause unknown: it sums up other jobs"),
    ];
    for (i, (there, ended, here, want)) in cases.into_iter().enumerate() {
        let s = Setup::new(&format!("sums-up{i}"));
        let mut store = Store::open_in_memory().unwrap();
        let mut n = 0;
        let mut report = |name: &str, sha: &str, conclusion: &str, suite| {
            n += 1;
            // One with a dash was skipped.
            let conclusion = if name.starts_with('-') { "skipped" } else { conclusion };
            let run = suite_check_run(name.trim_start_matches('-'), sha, conclusion, suite, "2026-12-13T10:05:00Z");
            deliver(&store, &format!("c{n}"), "check_run", &run);
        };
        there.iter().for_each(|job| report(job, &s.base, "success", 1));
        report(budget, &s.base, ended, 1);
        // Another workflow of the base is no part of it.
        report("nightly", &s.base, "success", 2);
        here.iter().for_each(|job| report(job, &s.head, "success", 10));
        report(budget, &s.head, "failure", 10);
        // An ordinary job is what it is, whatever ran beside it.
        report("test", &s.base, "success", 3);
        report("test", &s.head, "failure", 30);
        report("lint", &s.head, "success", 30);
        deliver(&store, "d1", "pull_request", &pr_event(41, "open", &s.base, &s.head, "2026-12-13T10:30:00Z"));
        drain(&mut store, &s.forge(), &WorkerConfig::new(s.data.clone())).unwrap();
        let (_, why) = ci_story(&store, 41, &s.head, budget);
        assert!(why.len() == 1 && why[0].starts_with(want), "{i}: {why:?}");
        let (_, why) = ci_story(&store, 41, &s.head, "test");
        assert!(why.len() == 1 && why[0].starts_with("Passed on the base commit"), "{i}: {why:?}");
    }
}

/// Two workflows have a job of that name. On the base one has passed, and the
/// other may still fail.
#[test]
fn a_check_that_still_runs_on_the_base_is_no_pass() {
    let s = Setup::new("base-runs");
    let mut store = Store::open_in_memory().unwrap();
    deliver(&store, "b1", "check_run", &suite_check_run("test", &s.base, "success", 1, "2026-12-13T09:00:00Z"));
    deliver(&store, "b2", "check_run", &check_run_event("test", &s.base, "in_progress", None, "2026-12-13T09:00:00Z"));
    deliver(&store, "c1", "check_run", &suite_check_run("test", &s.head, "failure", 10, "2026-12-13T10:05:00Z"));
    deliver(&store, "d1", "pull_request", &pr_event(41, "open", &s.base, &s.head, "2026-12-13T10:30:00Z"));
    drain(&mut store, &s.forge(), &WorkerConfig::new(s.data.clone())).unwrap();
    let (_, why) = ci_story(&store, 41, &s.head, "test");
    assert!(why.len() == 1 && why[0].starts_with("Cause unknown"), "{why:?}");
    let p = store.passport(&RepoKey::parse("github:roma/fixture").unwrap(), 41, &s.head).unwrap().unwrap();
    let said = format!("{:?}", p.ci_failures[0].evidence);
    assert!(said.contains("running") && said.contains("success"), "{said}");
}

#[test]
fn after_a_force_push_back_the_answers_are_about_the_current_head() {
    let s = Setup::new("force-back");
    let newer = s.remote.commit(&[("src/extra.rs", "pub fn close() {}\n")], "more");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let ask = |store: &Store| {
        let call = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "get_validation_plan", "arguments": { "repo": "github:roma/fixture", "number": 5 } } });
        rivet_cli::mcp::handle(store, &call.to_string()).unwrap()
    };
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    for (i, head) in [&s.head, &newer, &s.head].into_iter().enumerate() {
        let at = format!("2026-12-13T10:0{i}:00Z");
        deliver(&store, &format!("d{i}"), "pull_request", &pr_event(5, "open", &s.base, head, &at));
        drain(&mut store, &forge, &cfg).unwrap();
        assert!(ask(&store).contains(head.as_str()), "push {i}: {}", ask(&store));
    }
    assert_eq!(store.latest_passport(&repo, 5).unwrap().unwrap().head_sha, newer, "the case this is about");

    // Another change is compared with #5 as it is now, without src/extra.rs.
    s.remote.git(&["checkout", "-q", "-b", "other", &s.base]);
    let other = s.remote.commit(&[("src/extra.rs", "pub fn other() {}\n")], "other");
    deliver(&store, "o1", "pull_request", &pr_event(6, "open", &s.base, &other, "2026-12-13T10:05:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 6, &other).unwrap().unwrap();
    assert!(!format!("{:?}", p.related_changes).contains("extra.rs"), "{:?}", p.related_changes);

    // A head Rivet has not analysed is said to be so.
    let mut cr = store.change_request(&repo, 5).unwrap().unwrap();
    cr.head_sha = "f".repeat(40);
    cr.updated_at_ms += 3_600_000;
    store.apply_change_request(&cr, None, 99).unwrap();
    let answer = ask(&store);
    assert!(answer.contains("not analysed yet") && answer.contains("\"isError\":true"), "{answer}");
    // Until it is, others are compared with the newest one there is.
    deliver(&store, "o2", "pull_request", &pr_event(7, "open", &s.base, &other, "2026-12-13T12:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 7, &other).unwrap().unwrap();
    assert!(p.related_changes.iter().any(|r| r.number == 5), "{:?}", p.related_changes);
}

/// A finished commit status.
fn status_event(context: &str, sha: &str, state: &str, at: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
        "sha": sha, "context": context, "state": state, "updated_at": at,
    }))
    .unwrap()
}

#[test]
fn review_r32_a_job_name_shared_by_two_workflows_is_not_flaky() {
    // GitHub names a check run after its job, so two workflows can report
    // one name on one commit (AgentEvals' `budget / ci-budget`). A pass in
    // one and a failure in the other is not a re-run.
    let s = Setup::new("r32-suites");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let name = "budget / ci-budget";
    deliver(&store, "b1", "check_run", &suite_check_run(name, &s.base, "success", 1, "2026-12-13T09:00:00Z"));
    deliver(&store, "d1", "pull_request", &pr_event(32, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "c1", "check_run", &suite_check_run(name, &s.head, "success", 10, "2026-12-13T10:05:00Z"));
    deliver(&store, "c2", "check_run", &suite_check_run(name, &s.head, "failure", 20, "2026-12-13T10:06:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 32, &s.head).unwrap().unwrap();
    let got = p.ci_failures.iter().find(|v| v.target == name).expect("the failure is explained");
    assert!(got.reason.starts_with("Passed on the base commit"), "two workflows, not a re-run: {}", got.reason);
}

#[test]
fn review_r32_a_rerun_in_one_check_suite_is_flaky() {
    let s = Setup::new("r32-rerun");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "d1", "pull_request", &pr_event(33, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "c1", "check_run", &suite_check_run("check", &s.head, "success", 10, "2026-12-13T10:05:00Z"));
    deliver(&store, "c2", "check_run", &suite_check_run("check", &s.head, "failure", 10, "2026-12-13T10:06:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 33, &s.head).unwrap().unwrap();
    assert!(p.ci_failures[0].reason.starts_with("Flaky"), "{}", p.ci_failures[0].reason);
}

#[test]
fn review_r32_a_failure_known_before_analysis_is_explained() {
    // CI can finish before the change is analysed; the first passport must
    // already explain the failure.
    let s = Setup::new("r32-early");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(
        &store,
        "b1",
        "check_run",
        &check_run_event("test", &s.base, "completed", Some("success"), "2026-12-13T09:00:00Z"),
    );
    deliver(
        &store,
        "c1",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T09:30:00Z"),
    );
    deliver(&store, "d1", "pull_request", &pr_event(34, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 34, &s.head).unwrap().unwrap();
    assert_eq!(p.ci_failures.len(), 1, "{:?}", p.ci_failures);
    assert!(p.ci_failures[0].reason.starts_with("Passed on the base commit"), "{}", p.ci_failures[0].reason);
}

#[test]
fn review_r32_the_base_result_is_matched_by_source_and_name() {
    // A check run and a commit status can share a name. A failing status is
    // compared with the base's status, not the base's check run.
    let s = Setup::new("r32-source");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "b1", "check_run", &suite_check_run("test", &s.base, "success", 1, "2026-12-13T09:00:00Z"));
    deliver(&store, "b2", "status", &status_event("test", &s.base, "failure", "2026-12-13T09:00:00Z"));
    deliver(&store, "d1", "pull_request", &pr_event(35, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "c1", "status", &status_event("test", &s.head, "failure", "2026-12-13T10:05:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let p = store.passport(&repo, 35, &s.head).unwrap().unwrap();
    assert_eq!(p.ci_failures.len(), 1, "{:?}", p.ci_failures);
    assert!(p.ci_failures[0].reason.starts_with("Already failing on the base"), "{}", p.ci_failures[0].reason);
}

#[test]
fn review_r33_the_worker_compares_with_an_open_changes_stored_symbols() {
    // R33-2: #6 removes `helper` from src/util.rs; #5 edits src/store.rs,
    // which imports it. Only #6's stored changed symbols can show this.
    let remote = TestRepo::new("r33-worker");
    let base = remote.commit(
        &[
            ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
            ("src/lib.rs", "pub mod store;\npub mod util;\n"),
            ("src/util.rs", "pub fn helper() {}\n\npub fn other() {}\n"),
            ("src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n}\n"),
        ],
        "base",
    );
    remote.git(&["checkout", "-q", "-b", "b6"]);
    let h6 = remote.commit(&[("src/util.rs", "pub fn other() {}\n")], "drop helper");
    remote.git(&["checkout", "-q", "main"]);
    remote.git(&["checkout", "-q", "-b", "b5"]);
    let h5 = remote.commit(
        &[("src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n    helper();\n}\n")],
        "edit open",
    );
    remote.git(&["checkout", "-q", "main"]);
    let data = std::env::temp_dir().join(format!("rivet-worker-r33-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let mut store = Store::open_in_memory().unwrap();
    let forge = LocalForge {
        remote: remote.path().to_path_buf(),
        published: RefCell::default(),
        fail_publish: Cell::new(false),
    };
    let cfg = WorkerConfig::new(data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(6, "open", &base, &h6, "2026-12-13T10:00:00Z"));
    deliver(&store, "d2", "pull_request", &pr_event(5, "open", &base, &h5, "2026-12-13T11:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let p = store.passport(&repo, 5, &h5).unwrap().expect("passport");
    let got: Vec<_> = p.collisions.iter().map(|c| (c.number, c.confidence)).collect();
    assert_eq!(got, [(6, rivet_core::finding::Confidence::High)], "{:#?}", p.collisions);
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn flow_autopsy_times_a_merged_change() {
    let s = Setup::new("flow-autopsy");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let pr = |action: &str, state: &str, merged_at: Option<&str>, updated: &str| {
        let mut v: serde_json::Value = serde_json::from_slice(&pr_event(14, state, &s.base, &s.head, updated)).unwrap();
        v["action"] = action.into();
        v["pull_request"]["created_at"] = "2026-12-13T10:00:00Z".into();
        v["pull_request"]["merged"] = merged_at.is_some().into();
        v["pull_request"]["merged_at"] = merged_at.into();
        serde_json::to_vec(&v).unwrap()
    };
    deliver(&store, "f1", "pull_request", &pr("opened", "open", None, "2026-12-13T10:00:00Z"));
    deliver(
        &store,
        "f2",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("success"), "2026-12-13T10:20:00Z"),
    );
    let review = serde_json::to_vec(&serde_json::json!({
        "action": "submitted", "review": { "submitted_at": "2026-12-13T11:00:00Z" },
        "pull_request": { "number": 14 }, "repository": { "full_name": "roma/fixture" },
    }))
    .unwrap();
    deliver(&store, "f3", "pull_request_review", &review);
    deliver(
        &store,
        "f4",
        "pull_request",
        &pr("closed", "closed", Some("2026-12-13T13:00:00Z"), "2026-12-13T13:00:00Z"),
    );
    // A re-run on the merged head after the merge says nothing about how
    // long CI held the merge up.
    deliver(
        &store,
        "f5",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("success"), "2026-12-13T15:00:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(store.queue_counts().unwrap().dead, 0);

    let r = rivet_cli::flow::report(&store, &repo).unwrap();
    assert_eq!(r.changes.len(), 1, "{r:?}");
    let c = &r.changes[0];
    let min = 60_000;
    assert_eq!((c.review_wait_ms, c.ci_time_ms, c.merge_wait_ms), (Some(60 * min), Some(20 * min), Some(120 * min)));
    assert_eq!(c.slowest.as_deref(), Some("merge_wait"));
    assert!(rivet_cli::flow::render_markdown(&r).contains("wait to merge **2.0 h**"));
}

/// #14 opened at 10:00, the given CI, a review at 11:00, merged at 13:00.
fn r34_timed(s: &Setup, tag: &str, ci: &[(&str, &str, Vec<u8>)]) -> rivet_cli::flow::FlowReport {
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let pr = |action: &str, state: &str, merged_at: Option<&str>, updated: &str| {
        let mut v: serde_json::Value = serde_json::from_slice(&pr_event(14, state, &s.base, &s.head, updated)).unwrap();
        v["action"] = action.into();
        v["pull_request"]["created_at"] = "2026-12-13T10:00:00Z".into();
        v["pull_request"]["merged"] = merged_at.is_some().into();
        v["pull_request"]["merged_at"] = merged_at.into();
        serde_json::to_vec(&v).unwrap()
    };
    deliver(&store, &format!("{tag}-o"), "pull_request", &pr("opened", "open", None, "2026-12-13T10:00:00Z"));
    for (id, kind, body) in ci {
        deliver(&store, &format!("{tag}-{id}"), kind, body);
    }
    let review = serde_json::to_vec(&serde_json::json!({
        "action": "submitted", "review": { "submitted_at": "2026-12-13T11:00:00Z" },
        "pull_request": { "number": 14 }, "repository": { "full_name": "roma/fixture" },
    }))
    .unwrap();
    deliver(&store, &format!("{tag}-r"), "pull_request_review", &review);
    deliver(
        &store,
        &format!("{tag}-m"),
        "pull_request",
        &pr("closed", "closed", Some("2026-12-13T13:00:00Z"), "2026-12-13T13:00:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();
    rivet_cli::flow::report(&store, &RepoKey::parse("github:roma/fixture").unwrap()).unwrap()
}

#[test]
fn review_r34_review_gates_do_not_end_ci_time() {
    // R34-1: ROMA's review-gate status (and its workflow job) passes when
    // the independent reviewer does: a review, not CI.
    let s = Setup::new("r34-gate");
    let ci = [
        ("c", "check_run", check_run_event("test", &s.head, "completed", Some("success"), "2026-12-13T10:20:00Z")),
        ("g", "status", status_event("review-gate", &s.head, "success", "2026-12-13T12:30:00Z")),
        (
            "j",
            "check_run",
            check_run_event("gate / review-gate", &s.head, "completed", Some("success"), "2026-12-13T12:31:00Z"),
        ),
    ];
    let c = r34_timed(&s, "gate", &ci).changes[0].clone();
    let min = 60_000;
    assert_eq!(c.ci_time_ms, Some(20 * min), "CI was done at 10:20: {c:?}");
    assert_eq!(c.merge_wait_ms, Some(120 * min), "from the review at 11:00: {c:?}");
}

#[test]
fn review_r34_ci_time_ends_at_the_last_ci_result() {
    // R34-3: CI held the merge until the later of two checks.
    let s = Setup::new("r34-last-ci");
    let ci = [
        ("a", "check_run", check_run_event("lint", &s.head, "completed", Some("success"), "2026-12-13T10:05:00Z")),
        ("b", "check_run", check_run_event("test", &s.head, "completed", Some("success"), "2026-12-13T10:40:00Z")),
    ];
    let r = r34_timed(&s, "last", &ci);
    assert_eq!(r.changes[0].ci_time_ms, Some(40 * 60_000), "{:?}", r.changes[0]);
}

#[test]
fn review_r34_windows_start_at_the_last_push_and_the_last_ready() {
    // R34-2/4: a second push restarts CI; a second ready restarts the wait.
    use rivet_core::{FlowMark, FlowStep, Provider};
    let min = 60_000;
    let repo = RepoKey::new(Provider::Github, "o", "r").unwrap();
    let mark = |step, at: i64| FlowMark { repo: repo.clone(), number: 1, step, at_ms: at * min };
    let marks = [
        mark(FlowStep::Opened, 0),
        mark(FlowStep::ReadyForReview, 5),
        mark(FlowStep::HeadPushed, 20),
        mark(FlowStep::ReadyForReview, 30),
        mark(FlowStep::HeadPushed, 60),
        mark(FlowStep::Reviewed, 70),
        mark(FlowStep::Merged, 100),
    ];
    let refs: Vec<&FlowMark> = marks.iter().collect();
    let c = rivet_cli::flow::time_change(1, "t", &refs, Some(90 * min)).unwrap();
    assert_eq!(c.ci_time_ms, Some(30 * min), "from the push at 60");
    assert_eq!(c.review_wait_ms, Some(40 * min), "from the ready at 30");
}

#[test]
fn review_r34_the_report_is_newest_merge_first_and_counts_untimed_changes() {
    // R34-5, and the Markdown table's 20-row limit.
    let s = Setup::new("r34-report");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    let pr = |n: u64, action: &str, merged_at: Option<&str>| {
        let state = if merged_at.is_some() { "closed" } else { "open" };
        let updated = merged_at.unwrap_or("2026-12-13T09:00:00Z");
        let mut v: serde_json::Value = serde_json::from_slice(&pr_event(n, state, &s.base, &s.head, updated)).unwrap();
        v["action"] = action.into();
        v["pull_request"]["created_at"] = "2026-12-13T09:00:00Z".into();
        v["pull_request"]["merged"] = merged_at.is_some().into();
        v["pull_request"]["merged_at"] = merged_at.into();
        serde_json::to_vec(&v).unwrap()
    };
    // 22 changes, #100 merged first and #121 last.
    for i in 0..22u64 {
        let n = 100 + i;
        deliver(&store, &format!("o{n}"), "pull_request", &pr(n, "opened", None));
        let at = format!("2026-12-13T10:{:02}:00Z", i);
        deliver(&store, &format!("m{n}"), "pull_request", &pr(n, "closed", Some(&at)));
    }
    // Opened before Rivet watched: merged, but not timed.
    deliver(&store, "m200", "pull_request", &pr(200, "closed", Some("2026-12-13T11:00:00Z")));
    drain(&mut store, &forge, &cfg).unwrap();
    let r = rivet_cli::flow::report(&store, &RepoKey::parse("github:roma/fixture").unwrap()).unwrap();
    let order: Vec<u64> = r.changes.iter().map(|c| c.number).collect();
    assert_eq!(order.len(), 22);
    assert_eq!((order[0], order[21]), (121, 100), "newest merge first: {order:?}");
    assert!(
        r.unknowns.iter().any(|u| u.starts_with("1 merged change request(s) were opened before")),
        "{:?}",
        r.unknowns
    );
    let md = rivet_cli::flow::render_markdown(&r);
    assert_eq!(md.lines().filter(|l| l.starts_with("| 1")).count(), 20, "newest 20 rows:\n{md}");
    assert!(!md.contains("| 100 |") && !md.contains("| 101 |"), "{md}");
}

#[test]
fn agents_read_context_and_report_results_over_mcp() {
    use rivet_cli::mcp::handle;
    let s = Setup::new("mcp");
    let mut store = Store::open_in_memory().unwrap();
    let forge = s.forge();
    let cfg = WorkerConfig::new(s.data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(15, "open", &s.base, &s.head, "2026-12-13T10:00:00Z"));
    deliver(
        &store,
        "c1",
        "check_run",
        &check_run_event("test", &s.head, "completed", Some("failure"), "2026-12-13T10:05:00Z"),
    );
    drain(&mut store, &forge, &cfg).unwrap();

    let rpc = |id: u32, method: &str, params: serde_json::Value| -> serde_json::Value {
        let line = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
        serde_json::from_str(&handle(&store, &line).expect("a request gets an answer")).unwrap()
    };
    let call = |id: u32, name: &str, args: serde_json::Value| -> (bool, String) {
        let r = rpc(id, "tools/call", serde_json::json!({ "name": name, "arguments": args }));
        let result = &r["result"];
        (result["isError"].as_bool().unwrap(), result["content"][0]["text"].as_str().unwrap().to_string())
    };

    let init = rpc(1, "initialize", serde_json::json!({ "protocolVersion": "2025-06-18", "capabilities": {} }));
    assert_eq!(init["result"]["serverInfo"]["name"], "rivet");
    assert!(handle(&store, r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
    let names: Vec<String> = rpc(2, "tools/list", serde_json::json!({}))["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["get_change_context", "get_validation_plan", "explain_finding", "report_work_result"]);

    let change = serde_json::json!({ "repo": "github:roma/fixture", "number": 15 });
    let (err, text) = call(3, "get_change_context", change.clone());
    assert!(!err, "{text}");
    let p: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(p["schema"], "rivet.change-passport/1");
    let (err, text) = call(4, "get_validation_plan", change.clone());
    assert!(!err, "{text}");
    let plan: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(plan["run"][0]["target"], "tests/store.rs");
    assert_eq!(plan["ci_on_head"][0]["conclusion"], "failure");
    assert!(plan["ci_failures"][0]["reason"].as_str().unwrap().contains("Cause unknown"));

    let (err, text) = call(5, "explain_finding", serde_json::json!({ "code": "ci-pending" }));
    assert!(!err && text.contains("had not finished"), "{text}");
    let (err, text) = call(6, "explain_finding", serde_json::json!({ "code": "nope" }));
    assert!(err && text.contains("known:"), "{text}");

    let mut report = change.clone();
    report["agent"] = "test agent".into();
    report["outcome"] = "partial".into();
    report["summary"] = "ran tests/store.rs; test still fails".into();
    let (err, text) = call(7, "report_work_result", report.clone());
    assert!(!err, "{text}");
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    assert_eq!(store.work_results(&repo, 15).unwrap()[0].outcome, "partial");
    // A later agent sees the reported result with the change's context.
    let (err, text) = call(13, "get_change_context", change.clone());
    assert!(!err, "{text}");
    let ctx: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(ctx["schema"], "rivet.change-passport/1");
    assert_eq!(ctx["work_results"][0]["summary"], "ran tests/store.rs; test still fails");

    // Bad input is an error the agent can read, never a crash.
    report["outcome"] = "great".into();
    let (err, text) = call(8, "report_work_result", report);
    assert!(err && text.contains("must be one of success, failure, partial"), "{text}");
    assert_eq!(store.work_results(&repo, 15).unwrap().len(), 1, "nothing stored for a bad outcome");
    // A pull request Rivet never saw is a readable error, not a stray row.
    let mut unseen = serde_json::json!({ "repo": "github:roma/fixture", "number": 99 });
    unseen["agent"] = "test agent".into();
    unseen["outcome"] = "success".into();
    unseen["summary"] = "done".into();
    let (err, text) = call(14, "report_work_result", unseen);
    assert!(err && text.contains("has not seen github:roma/fixture#99"), "{text}");
    assert!(store.work_results(&repo, 99).unwrap().is_empty());
    assert!(call(9, "get_change_context", serde_json::json!({ "repo": "nope", "number": 15 })).0);
    assert!(call(10, "get_change_context", serde_json::json!({ "repo": "github:roma/fixture", "number": 99 })).0);
    assert_eq!(rpc(11, "tools/call", serde_json::json!({ "name": "no_such_tool" }))["error"]["code"], -32602);
    assert_eq!(rpc(12, "resources/list", serde_json::json!({}))["error"]["code"], -32601);
    let bad: serde_json::Value = serde_json::from_str(&handle(&store, "{not json").unwrap()).unwrap();
    assert_eq!(bad["error"]["code"], -32700);

    // Review R35: what an agent sends that the first version got wrong.
    // GitHub names ignore case; agents often see them lower-cased.
    for spelled in ["github:ROMA/Fixture", "github:roma/FIXTURE"] {
        let (err, text) = call(20, "get_change_context", serde_json::json!({ "repo": spelled, "number": 15 }));
        assert!(!err, "{spelled}: {text}");
    }
    // A number past what the store holds is a plain input error.
    let (err, text) =
        call(21, "get_change_context", serde_json::json!({ "repo": "github:roma/fixture", "number": u64::MAX }));
    assert!(err && text.contains("positive integer"), "{text}");
    // A batch gets an answer instead of silence.
    let batch: serde_json::Value =
        serde_json::from_str(&handle(&store, "[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]").unwrap()).unwrap();
    assert_eq!(batch["error"]["code"], -32600);
    // Empty `agent` or `summary` is refused, and a long summary is cut.
    let mut r = change.clone();
    r["outcome"] = "success".into();
    for (agent, summary) in [("  ", "did it"), ("me", " \n ")] {
        r["agent"] = agent.into();
        r["summary"] = summary.into();
        let (err, text) = call(22, "report_work_result", r.clone());
        assert!(err && text.contains("is empty"), "{text}");
    }
    r["agent"] = "me".into();
    r["summary"] = "x".repeat(5000).into();
    assert!(!call(23, "report_work_result", r).0);
    let stored = store.work_results(&repo, 15).unwrap();
    assert_eq!(stored.len(), 2, "only the good reports");
    assert_eq!(stored[1].summary.chars().count(), 4000, "summaries are capped");
    // Rivet's own check run is not CI to watch.
    let head = store.latest_passport(&repo, 15).unwrap().unwrap().head_sha;
    let own = rivet_core::CiResult {
        repo: repo.clone(),
        head_sha: head,
        name: CHECK_NAME.into(),
        source: rivet_core::CiSource::CheckRun,
        app: Some("rivetga".into()),
        conclusion: Some(rivet_core::CiConclusion::Success),
        updated_at_ms: 1,
        check_suite: None,
    };
    store.record_ci(&own, 999_999).unwrap();
    let (_, text) = call(24, "get_validation_plan", change.clone());
    assert!(!text.contains(CHECK_NAME), "{text}");
}
