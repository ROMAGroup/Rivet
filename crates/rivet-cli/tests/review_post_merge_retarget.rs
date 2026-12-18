//! Post-merge review of #13 (and #11's passport key): a pull request whose
//! base branch is changed keeps its head commit, but its diff changes.
//! Claude-Session: https://claude.ai/code/session_01DUMY7rZSYz8V9fQtWQH8sB

use anyhow::Result;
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

fn pr_event(action: &str, base_ref: &str, base: &str, head: &str, updated: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": action,
        "installation": { "id": 42 },
        "repository": { "full_name": "roma/fixture" },
        "pull_request": {
            "number": 3, "title": "Change", "state": "open", "draft": false, "merged": false,
            "updated_at": updated,
            "base": { "ref": base_ref, "sha": base },
            "head": { "ref": "topic", "sha": head },
        },
    }))
    .unwrap()
}

fn deliver(store: &Store, id: &str, body: &[u8]) {
    store
        .append_event(&NewEvent {
            provider: rivet_core::repo::Provider::Github,
            delivery_id: id,
            kind: "pull_request",
            payload: body,
            received_at_ms: rivet_store::now_ms(),
        })
        .unwrap();
}

#[test]
fn changing_the_base_branch_recomputes_the_passport() {
    let remote = TestRepo::new("retarget");
    let main = remote.commit(&[("src/lib.rs", "pub mod store;\n"), ("src/store.rs", "pub fn open() {}\n")], "base");
    remote.git(&["checkout", "-q", "-b", "topic"]);
    // The first commit also lands on a release branch; the second is the
    // pull request's own change.
    let release = remote.commit(&[("src/extra.rs", "pub fn extra() {}\n")], "shared");
    let head = remote.commit(&[("src/store.rs", "pub fn open() {\n    let _ = 1;\n}\n")], "edit");
    let data = std::env::temp_dir().join(format!("rivet-review-retarget-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let forge = LocalForge { remote: remote.path().to_path_buf(), published: RefCell::default() };
    let cfg = WorkerConfig::new(data.clone());
    let mut store = Store::open_in_memory().unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();

    deliver(&store, "d1", &pr_event("opened", "main", &main, &head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let first = store.passport(&repo, 3, &head).unwrap().expect("passport against main");
    assert_eq!(first.changed_files.len(), 2, "against main: extra.rs and store.rs");

    // The author retargets the pull request to the release branch.
    deliver(&store, "d2", &pr_event("edited", "release", &release, &head, "2026-12-13T11:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let _ = std::fs::remove_dir_all(&data);
    let now = store.passport(&repo, 3, &head).unwrap().expect("passport");
    assert_eq!(now.base_sha, release, "the stored passport still describes the old base");
    assert_eq!(now.changed_files.len(), 1, "against release only store.rs changed");
    assert_eq!(forge.published.borrow().len(), 2, "the check run on the head was not updated");
}
