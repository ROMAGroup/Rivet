//! What a pull request holds is up to its author, and the queue shares the
//! volume with the mirrors. Neither a change too large to fetch nor a full
//! disk may stop the worker or lose an event.

use anyhow::Result;
use rivet_cli::worker::{Forge, WorkerConfig, drain, step};
use rivet_core::repo::{Provider, RepoKey};
use rivet_github::app::CheckRun;
use rivet_index::git::testrepo::TestRepo;
use rivet_index::mirror::FetchAuth;
use rivet_store::{NewEvent, Store};
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::Duration;

struct LocalForge {
    remote: String,
    published: RefCell<Vec<CheckRun>>,
    on_publish: Box<dyn Fn()>,
}

impl Forge for LocalForge {
    fn clone_url(&self, _: &RepoKey) -> String {
        self.remote.clone()
    }
    fn fetch_auth(&self, _: Option<u64>, _: &RepoKey) -> Result<Option<FetchAuth>> {
        Ok(None)
    }
    fn publish(&self, _: Option<u64>, _: &RepoKey, run: &CheckRun) -> Result<Option<u64>> {
        (self.on_publish)();
        self.published.borrow_mut().push(run.clone());
        Ok(Some(1))
    }
}

struct Setup {
    remote: TestRepo,
    dir: PathBuf,
    store: Store,
    forge: LocalForge,
    cfg: WorkerConfig,
}

impl Setup {
    fn new(tag: &str) -> Setup {
        let remote = TestRepo::new(tag);
        let dir = std::env::temp_dir().join(format!("rivet-space-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let forge = LocalForge {
            remote: format!("file://{}", remote.path().display()),
            published: RefCell::default(),
            on_publish: Box::new(|| {}),
        };
        let cfg = WorkerConfig { full_pause: Duration::from_millis(20), ..WorkerConfig::new(dir.join("repos")) };
        let store = Store::open(&dir.join("r.db")).unwrap();
        Setup { remote, dir, store, forge, cfg }
    }

    fn deliver(&self, id: &str, number: u64, base: &str, head: &str) {
        let body = serde_json::json!({
            "action": "opened", "installation": { "id": 1 }, "repository": { "full_name": "roma/fixture" },
            "pull_request": { "number": number, "title": "t", "state": "open", "updated_at": "2026-12-13T10:00:00Z",
                "base": { "ref": "main", "sha": base }, "head": { "ref": "f", "sha": head } },
        });
        self.event(id, "pull_request", &body);
    }

    fn event(&self, id: &str, kind: &str, body: &serde_json::Value) {
        let payload = serde_json::to_vec(body).unwrap();
        let ev = NewEvent { provider: Provider::Github, delivery_id: id, kind, payload: &payload, received_at_ms: 1 };
        self.store.append_event(&ev).unwrap();
    }

    fn step(&mut self) -> Result<bool> {
        step(&mut self.store, &self.forge, &self.cfg)
    }

    /// State, attempts and outcome of an event.
    fn event_row(&self, id: &str) -> (String, u32, Option<String>) {
        let sql = "SELECT state, attempts, outcome FROM events WHERE delivery_id = ?1";
        self.store.connection().query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn repo() -> RepoKey {
    RepoKey::parse("github:roma/fixture").unwrap()
}

/// A file of this many bytes that does not compress.
fn noise(remote: &TestRepo, bytes: usize) -> String {
    let mut x = 88172645463325252u64;
    let next = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    });
    std::fs::write(remote.dir.join("big.bin"), next.take(bytes).collect::<Vec<u8>>()).unwrap();
    remote.commit(&[], "big")
}

#[test]
#[cfg(target_os = "linux")] // where Git's files are limited
fn a_change_too_large_to_fetch_is_answered_once_and_for_all() {
    let mut s = Setup::new("large");
    let base = s.remote.commit(&[("a.rs", "fn a() {}\n")], "base");
    let head = noise(&s.remote, 3_000_000);
    s.cfg.disk.fetch_bytes = 1024 * 1024;
    s.deliver("d1", 1, &base, &head);
    s.event(
        "d2",
        "push",
        &serde_json::json!({ "ref": "refs/heads/main", "before": base, "after": head,
        "installation": { "id": 1 }, "repository": { "full_name": "roma/fixture", "default_branch": "main" } }),
    );
    s.deliver("d3", 1, &base, &head);
    assert_eq!(drain(&mut s.store, &s.forge, &s.cfg).unwrap(), 3);
    let (state, attempts, outcome) = s.event_row("d1");
    assert_eq!((state.as_str(), attempts), ("done", 1), "not tried again: {outcome:?}");
    assert_eq!(outcome.unwrap(), "#1 not analysed: it takes more than the 1 MiB that one fetch may write");
    let pushed = s.event_row("d2").2.unwrap();
    assert!(pushed.starts_with("base branch main not indexed: it takes more than the 1 MiB"), "{pushed}");
    assert!(s.event_row("d3").2.unwrap().contains("already analysed"), "fetched again for a redelivery");

    let runs = s.forge.published.borrow();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].title, "not analysed: too large to fetch");
    assert!(runs[0].summary.contains("more than the 1 MiB that one fetch may write"), "{}", runs[0].summary);
    let saved = s.store.passport(&repo(), 1, &head).unwrap().unwrap();
    assert!(saved.unknowns.iter().any(|u| u.code == "not-fetched"));
}

#[test]
fn an_event_that_finds_no_room_waits_without_using_an_attempt() {
    let mut s = Setup::new("room");
    let base = s.remote.commit(&[("a.rs", "fn a() {}\n")], "base");
    let head = s.remote.commit(&[("a.rs", "fn a() { b() }\n")], "head");
    let limits = s.cfg.disk;
    s.cfg.disk.reserve_bytes = u64::MAX;
    s.deliver("d1", 1, &base, &head);
    s.event("d2", "ping", &serde_json::json!({}));
    for _ in 0..10 {
        // Make it due again at once.
        s.store.connection().execute("UPDATE events SET available_at_ms = 0", []).unwrap();
        assert!(s.step().unwrap());
    }
    let (state, attempts, _) = s.event_row("d1");
    assert_eq!((state.as_str(), attempts), ("pending", 0));
    assert!(s.step().unwrap(), "an event that needs no room goes on");
    assert_eq!(s.event_row("d2").0, "done");
    assert!(!s.step().unwrap(), "not before its time");
    s.cfg.disk = limits;
    s.store.connection().execute("UPDATE events SET available_at_ms = 0", []).unwrap();
    drain(&mut s.store, &s.forge, &s.cfg).unwrap();
    assert_eq!(s.event_row("d1").0, "done");
    assert_eq!(s.forge.published.borrow().len(), 1);
}

/// Makes every change to `events` fail as it does on a full volume, while
/// `disk.full` is 1: SQLite's own error, from a page limit.
fn fill_when_told(s: &Setup) -> impl Fn(bool) + Send + Sync + use<> {
    let c = s.store.connection();
    c.execute_batch(
        "CREATE TABLE disk (full INTEGER); INSERT INTO disk VALUES (0); CREATE TABLE ballast (b BLOB);
         CREATE TEMP TRIGGER fill BEFORE UPDATE ON events WHEN (SELECT full FROM disk) = 1
         BEGIN INSERT INTO ballast VALUES (zeroblob(100000000)); END;
         PRAGMA max_page_count = 5000;",
    )
    .unwrap();
    let db = s.dir.join("r.db");
    move |full| {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c.execute("UPDATE disk SET full = ?1", [full]).unwrap();
    }
}

#[test]
fn the_worker_outlives_a_full_database() {
    let mut s = Setup::new("fulldb");
    let set_full = fill_when_told(&s);
    let base = s.remote.commit(&[("a.rs", "fn a() {}\n")], "base");
    s.deliver("d0", 1, &base, &base);
    assert!(s.step().unwrap());
    let mirror = s.cfg.data_dir.join("mirrors/github/roma/fixture/HEAD");
    assert!(mirror.exists());

    // `rivet serve` writes to the same volume: its room is won back even
    // while there is no event to work on.
    let limits = s.cfg.disk;
    s.cfg.disk.reserve_bytes = u64::MAX;
    assert!(!s.step().unwrap());
    assert!(!mirror.exists(), "mirrors give way to the database");
    s.cfg.disk = limits;

    s.event("d1", "ping", &serde_json::json!({}));
    set_full(true);
    s.cfg.disk.reserve_bytes = u64::MAX;
    for _ in 0..8 {
        assert!(!s.step().expect("a full disk must not end the worker"));
    }
    set_full(false);
    assert!(s.step().unwrap());
    let (state, attempts, _) = s.event_row("d1");
    assert_eq!((state.as_str(), attempts), ("done", 1));
}

/// The disk fills after the work is done: the result is still recorded, and
/// the work is not done twice.
#[test]
fn a_finished_event_is_recorded_once_there_is_room() {
    let mut s = Setup::new("late");
    let base = s.remote.commit(&[("a.rs", "fn a() {}\n")], "base");
    let head = s.remote.commit(&[("a.rs", "fn a() { b() }\n")], "head");
    let set_full = std::sync::Arc::new(fill_when_told(&s));
    s.deliver("d1", 1, &base, &head);
    s.forge.on_publish = Box::new(move || {
        set_full(true);
        let later = set_full.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            later(false);
        });
    });
    assert!(s.step().expect("a full disk must not end the worker"));
    let (state, attempts, _) = s.event_row("d1");
    assert_eq!((state.as_str(), attempts), ("done", 1));
    assert_eq!(s.forge.published.borrow().len(), 1);
}

/// What the start script runs first: a volume that filled up while nothing
/// was running can be started from again.
#[test]
fn make_room_gives_the_database_its_reserve_back() {
    let mut s = Setup::new("makeroom");
    let base = s.remote.commit(&[("a.rs", "fn a() {}\n")], "base");
    s.deliver("d0", 1, &base, &base);
    assert!(s.step().unwrap());
    let mirror = s.cfg.data_dir.join("mirrors/github/roma/fixture/HEAD");
    let run = |reserve: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_rivet"))
            .args(["make-room", "--data"])
            .arg(&s.cfg.data_dir)
            .env("RIVET_DISK_RESERVE_MB", reserve)
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    assert_eq!(run("1"), (true, "removed 0 mirror(s)\n".into()));
    assert!(mirror.exists());
    assert!(!run("much").0);
    assert_eq!(run("1099511627776"), (true, "removed 1 mirror(s)\n".into()));
    assert!(!mirror.exists());
}
