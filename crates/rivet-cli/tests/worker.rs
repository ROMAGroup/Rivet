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
