//! A repository's name can change hands. Whoever has it next must see
//! nothing of what is known about the one before.

use anyhow::Result;
use rivet_cli::worker::{Forge, WorkerConfig, step};
use rivet_core::repo::{Provider, RepoKey};
use rivet_github::app::{CheckRun, Outage};
use rivet_index::git::testrepo::TestRepo;
use rivet_index::mirror::FetchAuth;
use rivet_store::{NewEvent, Store, now_ms};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::PathBuf;

const NAME: &str = "studio/game";

struct TestForge {
    remote: String,
    /// The last check run, and the installation it was published with.
    last: RefCell<(Option<u64>, String)>,
}

impl Forge for TestForge {
    fn clone_url(&self, _: &RepoKey) -> String {
        self.remote.clone()
    }
    fn fetch_auth(&self, _: Option<u64>, _: &RepoKey) -> Result<Option<FetchAuth>> {
        Ok(None)
    }
    fn publish(&self, installation: Option<u64>, _: &RepoKey, run: &CheckRun) -> Result<Option<u64>> {
        *self.last.borrow_mut() = (installation, run.summary.clone());
        Ok(Some(1))
    }
    fn outage(&self) -> Option<Outage> {
        None
    }
}

struct World {
    store: Store,
    forge: TestForge,
    cfg: WorkerConfig,
    base: String,
    head: String,
    dir: PathBuf,
    /// What the repository is called now.
    name: &'static str,
    sent: u64,
    _remote: TestRepo,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Who sends an event: an installation, and GitHub's id of the repository.
#[derive(Clone, Copy)]
struct By(u64, Option<u64>);

impl World {
    fn new(tag: &str) -> World {
        let remote = TestRepo::new(tag);
        let base = remote.commit(&[("a.rs", "fn a() {}\n")], "a");
        let head = remote.commit(&[("a.rs", "fn a() { b() }\n")], "b");
        let dir = std::env::temp_dir().join(format!("rivet-names-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        World {
            store: Store::open(&dir.join("r.db")).unwrap(),
            forge: TestForge { remote: remote.path().display().to_string(), last: RefCell::default() },
            cfg: WorkerConfig::new(dir.join("repos")),
            base,
            head,
            dir,
            name: NAME,
            sent: 0,
            _remote: remote,
        }
    }

    fn send(&mut self, kind: &str, by: By, mut body: Value) {
        self.sent += 1;
        body["installation"] = json!({ "id": by.0 });
        let payload = serde_json::to_vec(&body).unwrap();
        let id = format!("d{}", self.sent);
        let received_at_ms = now_ms();
        let ev = NewEvent { provider: Provider::Github, delivery_id: &id, kind, payload: &payload, received_at_ms };
        self.store.append_event(&ev).unwrap();
        while step(&mut self.store, &self.forge, &self.cfg).unwrap() {}
        let counts = self.store.queue_counts().unwrap();
        assert_eq!((counts.pending, counts.dead), (0, 0), "{body}");
    }

    fn repository(&self, by: By) -> Value {
        by.1.map_or(json!({ "full_name": self.name }), |id| json!({ "id": id, "full_name": self.name }))
    }

    /// Opens a pull request, and returns what its check run says.
    fn opens(&mut self, by: By, number: u64, title: &str) -> String {
        let body = json!({ "action": "opened", "repository": self.repository(by),
            "pull_request": { "number": number, "title": title, "state": "open", "updated_at": "2026-12-13T10:00:00Z",
                "base": { "ref": "main", "sha": self.base }, "head": { "ref": "f", "sha": self.head } } });
        self.send("pull_request", by, body);
        self.forge.last.borrow().1.clone()
    }

    fn installation(&mut self, by: By, action: &str) {
        let body = json!({ "action": action, "repositories": [self.repository(by)] });
        self.send("installation", by, body);
    }

    fn repo(&self) -> RepoKey {
        RepoKey::parse(&format!("github:{}", self.name)).unwrap()
    }

    fn mirror(&self) -> PathBuf {
        self.dir.join("repos/mirrors/github").join(self.name)
    }

    fn installed(&self) -> Option<u64> {
        self.store.installation_for(&self.repo()).unwrap()
    }

    fn titles(&self) -> Vec<String> {
        self.store.open_change_requests(&self.repo()).unwrap().into_iter().map(|c| c.title).collect()
    }

    fn count(&self, table: &str) -> i64 {
        self.store.connection().query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
    }
}

#[test]
fn a_new_owner_of_a_name_sees_nothing_of_the_old_one() {
    let mut w = World::new("taken");
    let (old, new) = (By(4, Some(100)), By(13, Some(200)));
    w.installation(old, "created");
    w.opens(old, 51, "Secret boss");
    let said = w.opens(old, 52, "Secret ending");
    assert!(said.contains("Secret boss"), "changes to the same file are told: {said}");
    let checks = json!({ "id": 9, "sha": w.head, "context": "secret-ci", "state": "failure",
        "created_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:00:00Z", "repository": w.repository(old) });
    w.send("status", old, checks);
    let zero = "0".repeat(40);
    let push = json!({ "ref": "refs/heads/main", "before": zero, "after": w.base, "repository": w.repository(old) });
    w.send("push", old, push);
    let mirror = w.mirror();
    std::fs::write(mirror.join("old"), "").unwrap();
    w.installation(old, "deleted");
    let tables = ["change_requests", "passports", "pushes", "ci_runs", "ci_checks", "flow_marks"];
    let before = tables.map(|t| w.count(t));

    // The event about the new installation may be lost.
    let said = w.opens(new, 1, "Hello");
    for secret in ["Secret", "secret-ci", "#51", "#52"] {
        assert!(!said.contains(secret), "{secret}: {said}");
    }
    assert_eq!(w.titles(), ["Hello"]);
    assert_eq!(w.installed(), Some(13));
    assert!(mirror.exists() && !mirror.join("old").exists(), "nor is there any of its code");
    let sql = "SELECT COUNT(*) FROM pushes WHERE repo = ?1";
    let pushes: i64 = w.store.connection().query_row(sql, [w.repo().to_string()], |r| r.get(0)).unwrap();
    assert_eq!(pushes, 0);

    // Nothing was deleted, and a late event of the old one changes nothing
    // for the new one.
    for (table, n) in tables.into_iter().zip(before) {
        assert!(w.count(table) >= n, "{table}");
    }
    w.installation(old, "deleted");
    assert_eq!((w.installed(), w.titles()), (Some(13), vec!["Hello".to_string()]));

    // Should the old one get its name back, it is as it was.
    let said = w.opens(old, 53, "Secret end");
    assert!(said.contains("Secret boss") && !said.contains("Hello"), "{said}");
    assert_eq!(w.titles(), ["Secret boss", "Secret ending", "Secret end"]);
    w.opens(new, 2, "Again");
    assert_eq!(w.titles(), ["Hello", "Again"]);
}

#[test]
fn a_new_installation_or_a_lost_event_does_not_start_afresh() {
    let mut w = World::new("same");
    w.opens(By(4, Some(100)), 1, "One");
    w.installation(By(4, Some(100)), "deleted");
    assert_eq!(w.installed(), None);
    w.opens(By(9, Some(100)), 2, "Two");
    assert_eq!((w.installed(), w.titles()), (Some(9), vec!["One".to_string(), "Two".to_string()]));
    let added = json!({ "action": "removed", "repositories_added": [],
        "repositories_removed": [w.repository(By(9, Some(100)))] });
    w.send("installation_repositories", By(9, None), added);
    assert_eq!(w.installed(), None, "it still can leave");
}

/// What was stored before the ids were: the one installation that sent it
/// goes on, and another one starts afresh.
#[test]
fn what_is_older_than_the_ids_belongs_to_its_installation() {
    for (next, titles) in [(4, vec!["Old", "New"]), (13, vec!["New"])] {
        let mut w = World::new(&format!("older{next}"));
        w.opens(By(4, None), 1, "Old");
        w.opens(By(next, Some(100)), 2, "New");
        assert_eq!(w.titles(), titles, "{next}");
        assert_eq!(w.count("change_requests"), 2);
        w.opens(By(next, Some(100)), 3, "Newer");
        assert_eq!(w.titles().len(), titles.len() + 1);
    }
}

/// An installation that selects a repository names it in a list.
#[test]
fn a_repository_that_is_selected_under_an_old_name_is_new_too() {
    let mut w = World::new("selected");
    w.opens(By(4, Some(100)), 1, "Secret");
    let new = By(13, Some(200));
    let added = json!({ "action": "added", "repositories_added": [w.repository(new)], "repositories_removed": [] });
    w.send("installation_repositories", new, added);
    assert_eq!((w.installed(), w.titles()), (Some(13), vec![]));
    w.installation(new, "suspend");
    assert_eq!(w.installed(), None);
}

/// Its owner renames a repository, or moves it to another account.
#[test]
fn a_renamed_repository_keeps_its_history_and_leaves_none_behind() {
    let mut w = World::new("renamed");
    let (it, stranger) = (By(4, Some(100)), By(13, Some(200)));
    w.opens(it, 51, "Secret boss");
    w.name = "guild/quest";
    let after = By(9, Some(100));
    let said = w.opens(after, 52, "Secret ending");
    assert!(said.contains("Secret boss"), "{said}");
    assert_eq!((w.installed(), w.titles()), (Some(9), vec!["Secret boss".into(), "Secret ending".into()]));
    // What was analysed under the old name goes on under the new one.
    let checks = json!({ "id": 9, "sha": w.head, "context": "ci", "state": "failure",
        "created_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:00:00Z", "repository": w.repository(after) });
    w.send("status", after, checks);
    let old = w.store.passport(&w.repo(), 51, &w.head).unwrap().unwrap();
    assert_eq!((old.repo.to_string(), old.ci_failures.len()), ("github:guild/quest".into(), 1));
    assert_eq!(w.store.recent_passports(&w.repo(), 9).unwrap().iter().filter(|p| p.repo == w.repo()).count(), 2);

    // Nothing is left for whoever takes the old name, of the code either.
    w.name = NAME;
    assert!(!w.mirror().exists());
    let said = w.opens(stranger, 1, "Hello");
    assert!(!said.contains("Secret"), "{said}");
    assert_eq!((w.installed(), w.titles()), (Some(13), vec!["Hello".into()]));

    // A late event from before the renaming mixes nothing up.
    w.opens(it, 53, "Secret late");
    assert_eq!(w.titles(), ["Secret boss", "Secret ending", "Secret late"]);
    w.opens(stranger, 2, "Again");
    assert_eq!(w.titles(), ["Hello", "Again"]);
    w.name = "guild/quest";
    w.opens(after, 54, "Secret end");
    assert_eq!(w.titles(), ["Secret boss", "Secret ending", "Secret late", "Secret end"]);
    assert_eq!(w.count("change_requests"), 6, "and nothing is lost");
}

/// Two repositories trade names, one event at a time.
#[test]
fn names_can_be_traded() {
    let mut w = World::new("traded");
    let (a, b) = (By(4, Some(100)), By(4, Some(200)));
    w.opens(a, 1, "A");
    w.name = "studio/tools";
    w.opens(b, 1, "B");
    w.opens(a, 2, "A too");
    assert_eq!(w.titles(), ["A", "A too"]);
    w.name = NAME;
    w.opens(b, 2, "B too");
    assert_eq!(w.titles(), ["B", "B too"]);
    w.name = "studio/tools";
    assert_eq!(w.titles(), ["A", "A too"]);
}

/// Another repository's uninstall, from before the ids were kept, comes
/// late. The one that has the name now goes on.
#[test]
fn a_late_uninstall_sets_nothing_aside() {
    let mut w = World::new("late");
    w.opens(By(9, None), 1, "Here");
    w.installation(By(4, Some(100)), "deleted");
    assert_eq!((w.installed(), w.titles()), (Some(9), vec!["Here".to_string()]));
    // One that was only renamed can leave under its new name.
    w.opens(By(9, Some(200)), 2, "Still");
    w.name = "studio/new";
    w.installation(By(9, Some(200)), "deleted");
    assert_eq!((w.installed(), w.titles().len()), (None, 2));
    // But not if another has that name.
    w.opens(By(5, Some(300)), 1, "Newest");
    w.name = NAME;
    w.opens(By(9, Some(200)), 3, "Back");
    w.name = "studio/new";
    w.installation(By(9, Some(200)), "deleted");
    assert_eq!((w.installed(), w.titles()), (Some(5), vec!["Newest".to_string()]));
}

/// That the App has left a repository can also come late in a list.
#[test]
fn a_late_removal_from_a_list_changes_nothing_for_the_next_one() {
    let mut w = World::new("removed-late");
    let (old, new) = (By(4, Some(100)), By(4, Some(200)));
    w.opens(old, 1, "Secret");
    w.opens(new, 1, "Hello");
    let gone = |w: &World, by| json!({ "action": "removed", "repositories_added": [], "repositories_removed": [w.repository(by)] });
    let late = gone(&w, old);
    w.send("installation_repositories", By(4, None), late);
    assert_eq!((w.installed(), w.titles()), (Some(4), vec!["Hello".to_string()]));
    let now = gone(&w, new);
    w.send("installation_repositories", By(4, None), now);
    assert_eq!(w.installed(), None, "it can leave itself");
}

/// Its code must not stay under a name that another one can have next. So
/// while a mirror can't be removed, the renaming waits with it.
#[test]
fn a_renaming_waits_until_the_old_mirror_is_gone() {
    let mut w = World::new("stays");
    let it = By(4, Some(100));
    w.opens(it, 1, "Secret");
    // Neither can it be moved out of the way, nor deleted in place.
    let (trash, head) = (w.dir.join("repos/mirrors/.trash"), w.mirror().join("HEAD"));
    let _ = std::fs::remove_dir_all(&trash);
    std::fs::write(&trash, "").unwrap();
    std::fs::remove_file(&head).unwrap();
    let old = (w.name, w.mirror());
    w.name = "guild/quest";
    let push = json!({ "ref": "refs/heads/x", "before": w.base, "after": w.head, "repository": w.repository(it),
        "installation": { "id": 4 } });
    let payload = serde_json::to_vec(&push).unwrap();
    let received_at_ms = now_ms();
    let ev =
        NewEvent { provider: Provider::Github, delivery_id: "moved", kind: "push", payload: &payload, received_at_ms };
    w.store.append_event(&ev).unwrap();
    step(&mut w.store, &w.forge, &w.cfg).unwrap();
    let sql = "SELECT state || ': ' || COALESCE(last_error, '') FROM events WHERE delivery_id = 'moved'";
    let said: String = w.store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    assert!(said.starts_with("pending: could not remove the old mirror of github:studio/game"), "{said}");
    assert_eq!(w.titles(), Vec::<String>::new());
    w.name = old.0;
    assert_eq!((w.titles(), old.1.exists()), (vec!["Secret".to_string()], true));

    std::fs::remove_file(&trash).unwrap();
    w.store.connection().execute("UPDATE events SET available_at_ms = 0", []).unwrap();
    step(&mut w.store, &w.forge, &w.cfg).unwrap();
    assert_eq!((w.titles(), old.1.exists()), (vec![], false));
    w.name = "guild/quest";
    assert_eq!(w.titles(), ["Secret"]);
}

/// An installation can bring thousands of repositories in one message. Each
/// transaction waits for the disk and writes its pages to the log, so one for
/// each repository shows in how long that gets.
#[test]
fn thousands_of_repositories_do_not_take_a_transaction_each() {
    const MANY: usize = 1200; // more than are written at once
    let mut w = World::new("many");
    w.store.connection().pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    let list = |owner: &str| -> Vec<Value> {
        (0..MANY).map(|i| json!({ "id": 1000 + i, "full_name": format!("{owner}/r{i}") })).collect()
    };
    let log = |w: &World| std::fs::metadata(w.dir.join("r.db-wal")).unwrap().len() / 4096;
    let before = log(&w);
    w.send("installation", By(4, None), json!({ "action": "created", "repositories": list("studio") }));
    let pages = log(&w) - before;
    assert!(pages < MANY as u64, "{pages} pages");
    assert_eq!(w.count("repository_ids"), MANY as i64);
    assert_eq!(w.store.repositories(9999).unwrap().len(), MANY);
    w.send("installation", By(4, None), json!({ "action": "deleted", "repositories": list("studio") }));
    assert!(w.store.repositories(9999).unwrap().is_empty());
}
