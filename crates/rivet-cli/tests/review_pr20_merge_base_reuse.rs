//! Review of #20: a pull request event whose base branch tip moved on, but
//! whose merge base did not, reuses the stored passport. Dropping that
//! reuse in `analyse` recomputed the passport and published a new check
//! run on every edit or label once `main` moved, and no test failed.
//! Claude-Session: https://claude.ai/code/session_01DUMY7qQNocTpEg8i5RrHkm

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
fn base_branch_moving_on_reuses_the_passport() {
    let remote = TestRepo::new("base-moves-on");
    let main = remote.commit(&[("src/lib.rs", "pub mod store;\n"), ("src/store.rs", "pub fn open() {}\n")], "base");
    remote.git(&["checkout", "-q", "-b", "topic"]);
    let head = remote.commit(&[("src/store.rs", "pub fn open() {\n    let _ = 1;\n}\n")], "edit");
    remote.git(&["checkout", "-q", "main"]);
    let later = remote.commit(&[("src/other.rs", "pub fn other() {}\n")], "unrelated change on main");
    let data = std::env::temp_dir().join(format!("rivet-review-base-moves-on-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let forge = LocalForge { remote: remote.path().to_path_buf(), published: RefCell::default() };
    let cfg = WorkerConfig::new(data.clone());
    let mut store = Store::open_in_memory().unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();

    deliver(&store, "d1", &pr_event("opened", "main", &main, &head, "2026-12-13T10:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    // The title is edited and a label added after main moved on: same
    // head, new base tip, same merge base.
    deliver(&store, "d2", &pr_event("edited", "main", &later, &head, "2026-12-13T11:00:00Z"));
    deliver(&store, "d3", &pr_event("labeled", "main", &later, &head, "2026-12-13T12:00:00Z"));
    drain(&mut store, &forge, &cfg).unwrap();
    let _ = std::fs::remove_dir_all(&data);
    // The later events must complete as reuses, not fail and wait for a
    // retry: a failure would also leave one check run and the old passport.
    let counts = store.queue_counts().unwrap();
    assert_eq!((counts.done, counts.dead, counts.pending), (3, 0, 0), "every delivery was processed");
    let p = store.passport(&repo, 3, &head).unwrap().expect("passport");
    assert_eq!(p.base_sha, main, "the passport still compares against the merge base");
    assert_eq!(forge.published.borrow().len(), 1, "a check run was published again though nothing changed");
}
