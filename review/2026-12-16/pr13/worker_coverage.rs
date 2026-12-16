//! Hand-over tests from the independent review of PR #13.
//! Copy to crates/rivet-cli/tests/worker_coverage.rs. All PASS on 208d186;
//! each pins a line whose sabotage no existing test caught.

use anyhow::Result;
use rivet_cli::local;
use rivet_cli::worker::{Forge, WorkerConfig, drain};
use rivet_core::repo::RepoKey;
use rivet_github::app::CheckRun;
use rivet_index::git::testrepo::TestRepo;
use rivet_index::mirror::FetchAuth;
use rivet_store::{NewEvent, Store};
use std::cell::RefCell;
use std::path::PathBuf;

struct LocalForge {
    remote: PathBuf,
    published: RefCell<Vec<CheckRun>>,
}

impl Forge for LocalForge {
    fn clone_url(&self, _: &RepoKey) -> String {
        self.remote.display().to_string()
    }
    fn fetch_auth(&self, _: Option<u64>, _: &RepoKey) -> Result<Option<FetchAuth>> {
        Ok(None)
    }
    fn publish(&self, _: Option<u64>, _: &RepoKey, run: &CheckRun) -> Result<Option<u64>> {
        self.published.borrow_mut().push(run.clone());
        Ok(Some(self.published.borrow().len() as u64))
    }
}

fn pr_event(number: u64, base: &str, head: &str, updated: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": "synchronize",
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
        "pull_request": {
            "number": number, "title": format!("Change {number}"), "state": "open", "draft": false, "merged": false,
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

/// main: base -> later (touches src/lib.rs); topic: base -> head (touches src/store.rs).
struct Moved {
    remote: TestRepo,
    later: String,
    head: String,
    data: PathBuf,
}

fn moved(tag: &str) -> Moved {
    let remote = TestRepo::new(tag);
    let base = remote.commit(
        &[
            ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
            ("src/lib.rs", "pub mod store;\n"),
            ("src/store.rs", "pub fn open() {}\n"),
        ],
        "base",
    );
    remote.git(&["checkout", "-q", "-b", "topic"]);
    let head = remote.commit(&[("src/store.rs", "pub fn open() {\n    let _ = 1;\n}\n")], "edit");
    remote.git(&["checkout", "-q", "main"]);
    let later = remote.commit(&[("src/lib.rs", "pub mod store;\npub fn later() {}\n")], "main moves on");
    assert_ne!(later, base);
    let data = std::env::temp_dir().join(format!("rivet-ho13-w-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    Moved { remote, later, head, data }
}

/// GitHub's pull_request.base.sha is the base branch tip, which moves on
/// after the branch point. Commits that landed on main must not show up
/// as the change request's own changes (worker.rs merge_base line).
#[test]
fn worker_compares_at_the_merge_base() {
    let m = moved("mb");
    let mut store = Store::open_in_memory().unwrap();
    let forge = LocalForge { remote: m.remote.path().to_path_buf(), published: RefCell::default() };
    let cfg = WorkerConfig::new(m.data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(5, &m.later, &m.head, "2026-12-13T10:00:00Z"));
    assert_eq!(drain(&mut store, &forge, &cfg).unwrap(), 1);
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let p = store.passport(&repo, 5, &m.head).unwrap().expect("passport");
    let paths: Vec<_> = p.changed_files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/store.rs"]);
    let _ = std::fs::remove_dir_all(&m.data);
}

/// Same rule for `rivet passport --base main` (local.rs merge_base line).
#[test]
fn local_passport_compares_at_the_merge_base() {
    let m = moved("lmb");
    let p = local::passport(m.remote.path(), &m.later, &m.head, None).unwrap();
    let paths: Vec<_> = p.changed_files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/store.rs"]);
}

/// `rivet index` counts test files, not the others.
#[test]
fn local_index_counts_test_files() {
    let r = TestRepo::new("lidx");
    r.commit(
        &[
            ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
            ("src/lib.rs", "pub fn f() {}\n"),
            ("tests/f.rs", "#[test]\nfn t() { app::f(); }\n"),
        ],
        "one",
    );
    let s = local::index(r.path(), "HEAD", None).unwrap();
    assert_eq!(s.test_files, 1);
}

/// A new push to the same change request must not list the change request
/// as related to itself (worker.rs `other.number == state.number`).
#[test]
fn own_earlier_passport_is_not_a_related_change() {
    let m = moved("self");
    m.remote.git(&["checkout", "-q", "topic"]);
    let head2 = m.remote.commit(&[("src/store.rs", "pub fn open() {\n    let _ = 2;\n}\n")], "edit again");
    let mut store = Store::open_in_memory().unwrap();
    let forge = LocalForge { remote: m.remote.path().to_path_buf(), published: RefCell::default() };
    let cfg = WorkerConfig::new(m.data.clone());
    deliver(&store, "d1", "pull_request", &pr_event(5, &m.later, &m.head, "2026-12-13T10:00:00Z"));
    deliver(&store, "d2", "pull_request", &pr_event(5, &m.later, &head2, "2026-12-13T11:00:00Z"));
    assert_eq!(drain(&mut store, &forge, &cfg).unwrap(), 2);
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let p = store.passport(&repo, 5, &head2).unwrap().expect("second passport");
    assert!(p.related_changes.iter().all(|r| r.number != 5), "{:?}", p.related_changes);
    let _ = std::fs::remove_dir_all(&m.data);
}

/// installation_repositories events reach the store through the worker.
#[test]
fn installation_events_are_applied() {
    let mut store = Store::open_in_memory().unwrap();
    let forge = LocalForge { remote: PathBuf::from("/nonexistent"), published: RefCell::default() };
    let cfg = WorkerConfig::new(std::env::temp_dir().join("rivet-ho13-unused"));
    let ev = |action: &str, added: &[&str], removed: &[&str]| {
        let r = |v: &[&str]| v.iter().map(|n| serde_json::json!({ "full_name": n })).collect::<Vec<_>>();
        serde_json::to_vec(&serde_json::json!({
            "action": action, "installation": { "id": 77 },
            "repositories_added": r(added), "repositories_removed": r(removed),
        }))
        .unwrap()
    };
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    deliver(&store, "i1", "installation_repositories", &ev("added", &["roma/fixture"], &[]));
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(store.installation_for(&repo).unwrap(), Some(77));
    deliver(&store, "i2", "installation_repositories", &ev("removed", &[], &["roma/fixture"]));
    drain(&mut store, &forge, &cfg).unwrap();
    assert_eq!(store.installation_for(&repo).unwrap(), None);
}
