//! What must not cost an event or stop the worker: GitHub being away, a Git
//! that never ends, a deploy in the middle of something, and a worker that
//! was given up on but comes back.

use anyhow::Result;
use rivet_cli::worker::{Forge, Turn, WorkerConfig, plan_catch_up, step, turn, work};
use rivet_core::event::{ChangeRequestState, ChangeRequestStatus, InstallationChange};
use rivet_core::repo::{Provider, RepoKey};
use rivet_github::app::{Access, CheckRun, GithubError, Outage, Whose};
use rivet_index::git::testrepo::TestRepo;
use rivet_index::mirror::FetchAuth;
use rivet_store::{NewEvent, Store, now_ms};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Publish = Box<dyn Fn(&RepoKey) -> Result<()> + Send>;

thread_local! {
    /// The time in tests that move it by hand.
    static NOW: Cell<i64> = const { Cell::new(0) };
}

/// Moves the time by hand.
fn passes(time: Duration) {
    NOW.set(NOW.get() + i64::try_from(time.as_millis()).unwrap());
}

/// In [`TestForge::open`]: the hourly limit of an installation is used up.
const LIMITED: u16 = 1;

struct TestForge {
    remote: String,
    /// Repositories published to and when, in order, whatever came of it.
    /// GitHub asked about itself is `(itself)`.
    asked: Arc<Mutex<Vec<(String, i64)>>>,
    publish: RefCell<Publish>,
    /// Whether GitHub is away as a whole.
    away: Cell<Option<Outage>>,
    /// The open pull requests, or the status that asking for them gets.
    open: RefCell<Result<Vec<ChangeRequestState>, u16>>,
    /// What GitHub says when asked about one of them. It knows no other.
    became: RefCell<Vec<ChangeRequestState>>,
    /// How long that takes.
    open_takes: Cell<Duration>,
    /// The repository it fails for, whatever `open` says.
    open_fails: Cell<Option<&'static str>>,
    /// GitHub's id of whoever has the name now. Only looked at when Rivet
    /// says whom it means.
    owner: Cell<u64>,
}

impl TestForge {
    fn note(&self, what: &str) {
        let mut asked = self.asked.lock().unwrap();
        asked.push((what.into(), NOW.get()));
        assert!(asked.len() < 5000, "GitHub is asked over and over");
    }

    /// As the client does with GitHub's answer.
    fn only_of(&self, repo: &RepoKey, id: Option<u64>) -> Result<()> {
        match id {
            Some(id) if id != self.owner.get() => Err(GithubError::Taken(repo.to_string()).into()),
            _ => Ok(()),
        }
    }

    /// How often it was asked about these.
    fn times(&self, what: &str) -> usize {
        self.asked.lock().unwrap().iter().filter(|(w, _)| w == what).count()
    }
}

/// The installation of a repository.
fn whose(name: &str) -> u64 {
    if name == "elsewhere" { 2 } else { 1 }
}

impl Forge for TestForge {
    fn clone_url(&self, _: &RepoKey) -> String {
        self.remote.clone()
    }
    fn fetch_auth(&self, _: Option<u64>, _: &RepoKey) -> Result<Option<FetchAuth>> {
        Ok(None)
    }
    fn publish(&self, _: Option<u64>, repo: &RepoKey, _: &CheckRun) -> Result<Option<u64>> {
        self.note(&repo.name);
        if let Some(Outage { seconds, .. }) = self.away.get() {
            return Err(status(503, seconds));
        }
        (self.publish.borrow())(repo).map(|()| Some(1))
    }
    fn open_changes(
        &self,
        installation: u64,
        repo: &RepoKey,
        id: Option<u64>,
        most: Duration,
    ) -> Result<Vec<ChangeRequestState>> {
        self.note("(open)");
        assert!(most <= Duration::from_secs(10), "a push may wait for it");
        passes(self.open_takes.get());
        assert_eq!(installation, whose(&repo.name));
        if self.open_fails.get() == Some(&repo.name) {
            return Err(status(502, None));
        }
        if let Some(Outage { seconds, .. }) = self.away.get() {
            return Err(status(503, seconds));
        }
        if self.open.borrow().as_ref().is_ok_and(|all| !all.is_empty()) {
            self.only_of(repo, id)?;
        }
        self.open
            .borrow()
            .as_ref()
            .map_err(|s| match *s {
                LIMITED => {
                    let message = "API rate limit exceeded for installation ID 1.".into();
                    let what = "list pull requests".into();
                    GithubError::Status { status: 403, what, message, retry_after: Some(900) }.into()
                }
                s => status(s, None),
            })
            .map(|all| all.iter().filter(|c| c.repo == *repo).cloned().collect())
    }
    fn change(
        &self,
        installation: u64,
        repo: &RepoKey,
        id: Option<u64>,
        number: u64,
        most: Duration,
    ) -> Result<ChangeRequestState> {
        self.note("(one)");
        assert_eq!(installation, whose(&repo.name));
        assert!(most <= Duration::from_secs(10), "a push may wait for it");
        if let Some(Outage { seconds, .. }) = self.away.get() {
            return Err(status(503, seconds));
        }
        let is = |c: &&ChangeRequestState| c.repo == *repo && c.number == number;
        // What is on the list can be asked for, too.
        let listed = || self.open.borrow().as_ref().ok().and_then(|all| all.iter().find(is).cloned());
        let became = self.became.borrow().iter().find(is).cloned();
        let state = became.or_else(listed).ok_or_else(|| status(404, None))?;
        self.only_of(repo, id).map(|()| state)
    }
    fn access(&self, _: u64, _: &RepoKey, _: Duration) -> Result<Access> {
        self.note("(access)");
        passes(self.open_takes.get());
        Ok(Access::None)
    }
    fn outage(&self) -> Option<Outage> {
        self.note("(itself)");
        self.away.get()
    }
}

struct Setup {
    remote: TestRepo,
    head: String,
    dir: PathBuf,
    store: Store,
    forge: TestForge,
    cfg: WorkerConfig,
}

fn status(status: u16, retry_after: Option<u64>) -> anyhow::Error {
    GithubError::Status { status, what: "create check run".into(), message: "x".into(), retry_after }.into()
}

impl Setup {
    fn new(tag: &str, publish: impl Fn(&RepoKey) -> Result<()> + Send + 'static) -> Setup {
        let remote = TestRepo::new(tag);
        let head = remote.commit(&[("a.rs", "fn a() {}\n")], "a");
        let dir = temp(tag);
        let forge = TestForge {
            remote: remote.path().display().to_string(),
            asked: Arc::default(),
            publish: RefCell::new(Box::new(publish)),
            away: Cell::new(None),
            open: RefCell::new(Ok(Vec::new())),
            became: RefCell::default(),
            open_takes: Cell::default(),
            open_fails: Cell::default(),
            owner: Cell::new(1),
        };
        let cfg = WorkerConfig::new(dir.join("repos"));
        let store = Store::open(&dir.join("r.db")).unwrap();
        Setup { remote, head, dir, store, forge, cfg }
    }

    fn deliver(&self, id: &str, repo: &str, received_at_ms: i64) {
        deliver(&self.store, id, repo, &self.head, received_at_ms);
    }

    fn step(&mut self) -> bool {
        step(&mut self.store, &self.forge, &self.cfg).unwrap()
    }

    /// From here on, only [`passes`] and [`Setup::until`] move the time.
    fn by_hand(&mut self) {
        NOW.set(now_ms());
        self.cfg.clock = || NOW.get();
    }

    /// A new pull request of its own, now.
    fn arrives(&self, id: &str, repo: &str) {
        let all = self.store.queue_counts().unwrap();
        let number = all.pending + all.done + all.dead + 1;
        deliver_for(&self.store, 1, number, id, repo, &self.head, NOW.get());
    }

    /// Something about a repository that is done without asking GitHub
    /// anything, now.
    fn says(&self, id: &str, repo: &str) {
        let body =
            format!(r#"{{"action":"labeled","installation":{{"id":1}},"repository":{{"full_name":"roma/{repo}"}}}}"#);
        let ev = NewEvent {
            provider: Provider::Github,
            delivery_id: id,
            kind: "issues",
            payload: body.as_bytes(),
            received_at_ms: NOW.get(),
        };
        self.store.append_event(&ev).unwrap();
    }

    /// Lets the worker do what it does until `done`, and returns how long
    /// that took. At most `most`.
    fn until(&mut self, most: Duration, done: impl Fn(&Setup) -> bool) -> Duration {
        let start = NOW.get();
        let took = || Duration::from_millis(u64::try_from(NOW.get() - start).unwrap());
        while !done(self) && took() < most {
            match turn(&mut self.store, &self.forge, &self.cfg).unwrap() {
                Turn::Worked => passes(Duration::from_millis(1)),
                Turn::Idle => passes(self.next_due().clamp(Duration::from_secs(1), most)),
                Turn::Wait(time) => passes(time),
                Turn::Stop => panic!("nobody asked"),
            }
        }
        took()
    }

    /// Has Git go straight to the test's own host, whatever proxy the test
    /// machine uses, and take its certificate.
    fn straight_there(&self, name: &str) {
        let mirror = self.cfg.mirrors().open(&repo(name)).unwrap();
        for (key, value) in [("http.proxy", ""), ("http.sslVerify", "false")] {
            self.remote.git(&["-C", mirror.dir().to_str().unwrap(), "config", key, value]);
        }
    }

    /// Until the next waiting event is due. The worker looks every second,
    /// which would only take longer here.
    fn next_due(&self) -> Duration {
        let sql = "SELECT MIN(available_at_ms) FROM events WHERE state = 'pending'";
        let at: Option<i64> = self.store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
        let due = at.map_or(i64::MAX, |at| at - NOW.get());
        Duration::from_millis(u64::try_from(due).unwrap_or(0))
    }

    fn is_done(&self, id: &str) -> bool {
        self.event(id).state == "done"
    }

    fn event(&self, id: &str) -> Row {
        row(&self.store, id)
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn repo(name: &str) -> RepoKey {
    RepoKey::parse(&format!("github:roma/{name}")).unwrap()
}

fn temp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rivet-survival-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn deliver(store: &Store, id: &str, repo: &str, sha: &str, received_at_ms: i64) {
    deliver_for(store, 1, 1, id, repo, sha, received_at_ms);
}

fn deliver_for(store: &Store, installation: u64, number: u64, id: &str, repo: &str, sha: &str, received_at_ms: i64) {
    let body = serde_json::to_vec(&serde_json::json!({
        "action": "opened", "installation": { "id": installation }, "repository": { "full_name": format!("roma/{repo}") },
        "pull_request": { "number": number, "title": "t", "state": "open", "updated_at": "2026-12-13T10:00:00Z",
            "base": { "ref": "main", "sha": sha }, "head": { "ref": "f", "sha": sha } },
    }))
    .unwrap();
    let ev =
        NewEvent { provider: Provider::Github, delivery_id: id, kind: "pull_request", payload: &body, received_at_ms };
    store.append_event(&ev).unwrap();
}

#[derive(Debug)]
struct Row {
    state: String,
    attempts: u32,
    available_at_ms: i64,
    /// From now, in seconds.
    due_in: i64,
}

fn row(store: &Store, id: &str) -> Row {
    let sql = "SELECT state, attempts, available_at_ms FROM events WHERE delivery_id = ?1";
    let get = |r: &rusqlite::Row<'_>| {
        let at: i64 = r.get(2)?;
        Ok(Row { state: r.get(0)?, attempts: r.get(1)?, available_at_ms: at, due_in: (at - now_ms()) / 1000 })
    };
    store.connection().query_row(sql, [id], get).unwrap()
}

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

/// GitHub fails for one repository only. However many of its events wait,
/// the others go on as if it was not there, and none of its own is lost.
#[test]
fn others_go_on_while_one_repository_fails() {
    for n in [3, 25] {
        let mut s = Setup::new("starve", |r| if r.name == "broken" { Err(status(500, None)) } else { Ok(()) });
        s.by_hand();
        for i in 0..n {
            s.arrives(&format!("b{i}"), "broken");
        }
        s.arrives("fine", "fine");
        let took = s.until(HOUR * 25, |s| s.is_done("fine"));
        assert!(took < Duration::from_secs(1), "after {n} events of the other: {took:?}");
        // Nor later.
        for i in 0..4 {
            let id = format!("fine{i}");
            s.arrives(&id, "fine");
            let took = s.until(HOUR, |s| s.is_done(&id));
            assert!(took < Duration::from_secs(1), "hour {i}, {n} events: {took:?}");
            s.until(HOUR - took - MINUTE, |_| false);
        }
        let asked = s.forge.times("broken");
        assert!((18..=30).contains(&asked), "one try each quarter of an hour, for all {n}: {asked}");
        assert!((0..n).all(|i| s.event(&format!("b{i}")).attempts == 0));
        *s.forge.publish.borrow_mut() = Box::new(|_| Ok(()));
        let took = s.until(HOUR, |s| (0..n).all(|i| s.is_done(&format!("b{i}"))));
        assert!(took <= MINUTE * 16, "{n} events: {took:?}");
    }
}

/// Only an answer from GitHub ends a repository's waits, and it does so at
/// once.
#[test]
fn the_waits_start_over_when_github_answers() {
    let mut s = Setup::new("over", |_| Err(status(500, None)));
    s.by_hand();
    s.arrives("d1", "a");
    s.until(MINUTE * 8, |_| false); // 5, 10, 20, 40, 80, 160, 320 seconds
    assert_eq!(s.forge.times("a"), 7);
    s.says("note", "a");
    // The other one's turn comes right after.
    s.store
        .connection()
        .execute("UPDATE events SET available_at_ms = available_at_ms + 2000 WHERE delivery_id = 'd1'", [])
        .unwrap();
    s.until(MINUTE * 6, |s| s.is_done("note"));
    assert!(s.is_done("note"));
    s.until(MINUTE, |s| s.forge.times("a") == 8);
    let next = s.event("d1").available_at_ms - NOW.get();
    assert!(next > 600_000, "still 640 seconds: {next}");
    *s.forge.publish.borrow_mut() = Box::new(|_| Ok(()));
    s.until(HOUR, |s| s.is_done("d1"));
    *s.forge.publish.borrow_mut() = Box::new(|_| Err(status(500, None)));
    s.arrives("d2", "a");
    assert!(s.step());
    assert_eq!(s.event("d2").available_at_ms - NOW.get(), 5_000);
}

/// After a day, a failure is most likely about the event itself: each comes
/// to an end, and still nobody else waits.
#[test]
fn what_fails_for_longer_than_a_day_ends() {
    let mut s = Setup::new("days", |r| if r.name == "broken" { Err(status(500, None)) } else { Ok(()) });
    s.by_hand();
    (0..3).for_each(|i| s.arrives(&format!("b{i}"), "broken"));
    passes(HOUR * 23);
    s.until(MINUTE * 45, |_| false);
    assert_eq!(s.store.queue_counts().unwrap().pending, 3);
    assert_eq!((0..3).map(|i| s.event(&format!("b{i}")).attempts).sum::<u32>(), 0);
    s.arrives("fine", "fine");
    assert!(s.until(HOUR, |s| s.is_done("fine")) < Duration::from_secs(1));
    s.until(HOUR * 2, |s| s.store.queue_counts().unwrap().dead == 3);
    assert_eq!(s.store.queue_counts().unwrap().dead, 3);
}

/// While GitHub is away as a whole, only one question is asked at a time,
/// no event is tried, and when it is back all go on.
#[test]
fn an_outage_is_waited_out_whatever_its_length() {
    for hours in [1, 30] {
        let mut s = Setup::new("outage", |_| Ok(()));
        s.by_hand();
        s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Unclear }));
        (0..8).for_each(|i| s.arrives(&format!("d{i}"), &format!("r{i}")));
        s.until(HOUR * hours, |_| false);
        let asked = s.forge.asked.lock().unwrap().clone();
        assert_eq!(asked.iter().filter(|(what, _)| what != "(itself)").count(), 1, "events were tried");
        let gaps: Vec<i64> = asked[1..].windows(2).map(|w| (w[1].1 - w[0].1) / 1000).collect();
        assert_eq!(gaps[..3].iter().map(|g| g / 5 * 5).collect::<Vec<_>>(), [5, 10, 20]);
        assert!(gaps[7..].iter().all(|g| (300..=330).contains(g)), "{gaps:?}");
        s.forge.away.set(None);
        let took = s.until(HOUR, |s| s.store.queue_counts().unwrap().done == 8);
        assert!(took <= MINUTE * 6, "{took:?}");
        assert!((0..8).all(|i| s.event(&format!("d{i}")).attempts == 1));
    }
}

/// Rivet itself was down for a day, and GitHub is away when it comes back:
/// that is not about the event, however old it is.
#[test]
fn an_old_event_uses_no_attempt_in_an_outage() {
    let mut s = Setup::new("oldout", |_| Ok(()));
    s.deliver("d1", "a", now_ms() - 25 * 3_600_000);
    s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Unclear }));
    assert!(!s.step());
    let e = s.event("d1");
    assert_eq!((e.state.as_str(), e.attempts), ("pending", 0));
}

/// A 403 that no waiting cures is an ordinary failure.
#[test]
fn a_missing_permission_uses_attempts() {
    let mut s = Setup::new("denied", |_| Err(status(403, None)));
    s.deliver("d1", "denied", now_ms());
    assert!(s.step());
    assert_eq!(s.event("d1").attempts, 1);
}

/// While GitHub asks us to wait, not one request goes out, for any event;
/// and no event is lost for it. Six attempts would be over in 155 seconds.
#[test]
fn the_worker_leaves_github_alone_for_as_long_as_it_asks() {
    let mut s = Setup::new("limit", |_| Err(status(429, Some(3600))));
    s.by_hand();
    (0..5).for_each(|i| s.arrives(&format!("d{i}"), &format!("r{i}")));
    s.until(HOUR * 10, |_| false);
    let asked = s.forge.asked.lock().unwrap().clone();
    assert!((9..=10).contains(&asked.len()), "{asked:?}");
    for w in asked.windows(2) {
        assert!((3_600_000..=3_970_000).contains(&(w[1].1 - w[0].1)), "{asked:?}");
        assert_ne!(w[0].0, w[1].0, "another one goes first");
    }
    *s.forge.publish.borrow_mut() = Box::new(|_| Ok(()));
    s.until(HOUR * 2, |s| s.store.queue_counts().unwrap().done == 5);
    assert!((0..5).all(|i| s.is_done(&format!("d{i}")) && s.event(&format!("d{i}")).attempts == 1));
}

/// The hourly limit is counted for each installation.
#[test]
fn a_limit_of_one_installation_is_not_everyones() {
    let limited = Arc::new(Mutex::new(true));
    let l = limited.clone();
    let mut s = Setup::new("install", move |r| match r.name.as_str() {
        "a" | "b" if *l.lock().unwrap() => Err(GithubError::Status {
            status: 403,
            what: "create check run".into(),
            message: "API rate limit exceeded for installation ID 1.".into(),
            retry_after: Some(1800),
        }
        .into()),
        _ => Ok(()),
    });
    s.by_hand();
    s.arrives("a", "a");
    s.arrives("b", "b");
    deliver_for(&s.store, 2, 1, "c", "c", &s.head, NOW.get());
    let took = s.until(HOUR, |s| s.is_done("c"));
    assert!(took < Duration::from_secs(1), "{took:?}");
    s.until(MINUTE * 29, |_| false);
    assert_eq!((s.forge.times("a"), s.forge.times("b")), (1, 0));
    *limited.lock().unwrap() = false;
    s.until(MINUTE * 8, |s| s.is_done("a") && s.is_done("b"));
    assert!(s.is_done("a") && s.is_done("b"));
}

/// A repository whose event took long does not get the next turn too.
#[test]
fn after_a_long_event_others_get_their_turn() {
    let mut s = Setup::new("long", |_| Ok(()));
    s.cfg.long = Duration::ZERO; // everything is long
    *s.forge.publish.borrow_mut() = Box::new(|r| {
        if r.name == "slow" {
            std::thread::sleep(Duration::from_millis(1200));
        }
        Ok(())
    });
    s.by_hand();
    s.arrives("s1", "slow");
    deliver(&s.store, "s2", "slow", &s.remote.commit(&[("a.rs", "")], "b"), NOW.get());
    s.arrives("fine", "fine");
    assert!(s.step() && s.is_done("s1"));
    assert!(s.step() && s.is_done("fine"), "others first");
    assert!(!s.step(), "for as long as it took");
    let took = s.until(HOUR, |s| s.is_done("s2"));
    assert!((Duration::from_secs(1)..Duration::from_secs(60)).contains(&took), "{took:?}");
}

/// Not only does the worker say that it waits: it does.
#[test]
fn a_pause_is_waited_for() {
    let times = Arc::new(Mutex::new(Vec::new()));
    let t = times.clone();
    let mut s = Setup::new("pause", |_| Ok(()));
    let stop = s.cfg.shift.stop.clone();
    *s.forge.publish.borrow_mut() = Box::new(move |_| {
        let mut times = t.lock().unwrap();
        times.push(Instant::now());
        if times.len() == 2 {
            stop.ask();
        }
        Err(status(429, Some(2)))
    });
    s.deliver("d1", "a", now_ms());
    s.deliver("d2", "b", now_ms());
    work(&mut s.store, &s.forge, &s.cfg, Duration::from_millis(10)).unwrap();
    let times = times.lock().unwrap();
    assert!(times[1] - times[0] >= Duration::from_secs(2), "{times:?}");
}

#[test]
fn a_pausing_worker_stops_when_asked() {
    let mut s = Setup::new("pausestop", |_| Err(status(429, Some(20))));
    s.deliver("d1", "a", now_ms());
    let stop = s.cfg.shift.stop.clone();
    let asker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        stop.ask();
    });
    let started = Instant::now();
    work(&mut s.store, &s.forge, &s.cfg, Duration::from_millis(10)).unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    asker.join().unwrap();
}

/// The worker held an event for longer than its lease, or was given up on
/// at a stop: whatever it says afterwards is too late.
#[test]
fn an_event_given_back_is_not_finished_by_who_gave_it() {
    let mut s = Setup::new("fence", |_| Ok(()));
    s.deliver("d1", "a", now_ms());
    let (shift, db) = (s.cfg.shift.clone(), s.dir.join("r.db"));
    let given = Arc::new(Mutex::new(None));
    let g = given.clone();
    *s.forge.publish.borrow_mut() = Box::new(move |_| {
        *g.lock().unwrap() = Some(shift.give_back(&db).unwrap());
        Ok(())
    });
    assert!(s.step());
    assert_eq!(*given.lock().unwrap(), Some(true));
    let e = s.event("d1");
    assert_eq!((e.state.as_str(), e.attempts), ("pending", 0));
    assert!(!s.cfg.shift.give_back(&s.dir.join("r.db")).unwrap(), "nothing is being worked on");
}

/// An operator's `rivet reconcile` reads the same mirrors.
#[test]
fn the_worker_waits_while_another_process_uses_the_mirrors() {
    let mut s = Setup::new("lock", |_| Ok(()));
    s.deliver("d1", "a", now_ms());
    let held = s.cfg.mirrors().lock().unwrap();
    assert!(!s.step());
    assert_eq!(s.event("d1").attempts, 0);
    drop(held);
    assert!(s.step());
    assert_eq!(s.event("d1").state, "done");
}

/// A Git host that accepts connections and never says a word.
fn silent_host() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || l.incoming().collect::<Vec<_>>());
    port
}

/// The most a change can cost is two tries, whatever it holds and however
/// many events its author causes, and then it is answered.
#[test]
fn a_change_that_takes_too_long_twice_is_answered_once_and_for_all() {
    let mut s = Setup::new("slow", |_| Ok(()));
    s.forge.remote = format!("https://127.0.0.1:{}/a.git", silent_host());
    s.cfg.work = Duration::from_secs(1);
    s.cfg.git = Duration::from_secs(8); // each alone would take too long for this test
    s.cfg.long = Duration::from_millis(500);
    s.straight_there("a");
    s.by_hand();
    let real = Instant::now();
    (0..5).for_each(|i| s.deliver(&format!("d{i}"), "a", NOW.get()));
    s.deliver("push", "a", NOW.get());
    let push = serde_json::json!({ "ref": "refs/heads/main", "before": "a".repeat(40), "after": "b".repeat(40),
        "installation": { "id": 1 }, "repository": { "full_name": "roma/a", "default_branch": "main" } });
    s.store
        .connection()
        .execute(
            "UPDATE events SET kind = 'push', payload = ?1 WHERE delivery_id = 'push'",
            [serde_json::to_vec(&push).unwrap()],
        )
        .unwrap();
    assert!(s.step());
    let e = s.event("d0");
    assert_eq!((e.state.as_str(), e.attempts), ("pending", 1));
    let why: String =
        s.store.connection().query_row("SELECT last_error FROM events LIMIT 1", [], |r| r.get(0)).unwrap();
    assert!(why.contains("took too long"), "{why}");
    let took = s.until(HOUR, |s| s.store.queue_counts().unwrap().done == 6);
    assert!(s.store.queue_counts().unwrap().done == 6, "after {took:?}: {:?}", s.store.queue_counts());
    // Two for the change, one for the push. Five events of six tries each
    // would be 30 seconds.
    assert!(real.elapsed() < Duration::from_secs(15), "{:?}", real.elapsed());
    assert_eq!(s.forge.times("a"), 1, "one answer");
    let p = s.store.passport(&repo("a"), 1, &s.head).unwrap().unwrap();
    assert!(p.unknowns.iter().any(|u| u.code == "took-too-long" && u.summary.contains("more than the 1 seconds")));
    let said: Vec<String> = s
        .store
        .connection()
        .prepare("SELECT outcome FROM events WHERE outcome LIKE '%it takes%'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let limit = "it takes more than the 1 seconds that one change may take";
    assert_eq!(said, [format!("#1 not analysed: {limit}"), format!("base branch main not indexed: {limit}")]);
}

/// A Git host that does not answer because GitHub is away is not the
/// change's fault.
#[test]
fn a_change_is_not_blamed_for_an_outage() {
    let mut s = Setup::new("blame", |_| Ok(()));
    s.forge.remote = format!("https://127.0.0.1:{}/a.git", silent_host());
    s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Unclear }));
    s.cfg.work = Duration::from_secs(1);
    s.straight_there("a");
    s.deliver("d1", "a", now_ms());
    assert!(!s.step());
    assert_eq!((s.event("d1").state.as_str(), s.event("d1").attempts), ("pending", 0));
    assert_eq!(s.forge.times("a"), 0, "no answer yet");
}

/// Nor is a second timeout the last word if GitHub went away in between.
#[test]
fn a_change_that_was_slow_once_is_not_blamed_for_an_outage() {
    let mut s = Setup::new("blame-later", |_| Ok(()));
    s.forge.remote = format!("https://127.0.0.1:{}/a.git", silent_host());
    s.cfg.work = Duration::from_secs(1);
    s.straight_there("a");
    s.by_hand();
    s.deliver("d1", "a", NOW.get());
    assert!(s.step());
    assert_eq!(s.event("d1").attempts, 1);
    s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Unclear }));
    passes(HOUR);
    s.step();
    assert_eq!((s.event("d1").state.as_str(), s.event("d1").attempts), ("pending", 1));
    assert_eq!(s.forge.times("a"), 0, "no answer yet");
}

/// A server that takes the request and then says nothing is given up on
/// long before the time for the whole change is over, and that is an
/// outage: it says nothing about the change.
#[test]
#[cfg(unix)]
fn a_host_that_stops_sending_is_given_up_on_sooner() {
    assert_eq!(WorkerConfig::new(PathBuf::new()).stalled, Duration::from_secs(60));
    let mut s = Setup::new("stalled", |_| Ok(()));
    let (host, port) = mute_tls_host(&s.dir);
    s.forge.remote = format!("https://127.0.0.1:{port}/a.git");
    s.cfg.stalled = Duration::from_secs(1);
    s.cfg.work = Duration::from_secs(20);
    s.straight_there("a");
    s.deliver("d1", "a", now_ms());
    let started = Instant::now();
    assert!(s.step());
    drop(host);
    assert!(started.elapsed() < Duration::from_secs(30), "{:?}", started.elapsed());
    let why: String = s.store.connection().query_row("SELECT last_error FROM events", [], |r| r.get(0)).unwrap();
    assert!(why.to_lowercase().contains("too slow"), "{why}");
    assert_eq!(s.event("d1").attempts, 0);
}

/// Speaks TLS, and nothing else: whatever is asked, no answer comes.
#[cfg(unix)]
fn mute_tls_host(dir: &Path) -> (Running, u16) {
    let (key, cert) = (dir.join("tls.key"), dir.join("tls.pem"));
    let mut make = std::process::Command::new("openssl");
    make.args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=127.0.0.1", "-keyout"]);
    assert!(make.arg(&key).arg("-out").arg(&cert).output().unwrap().status.success());
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut serve = std::process::Command::new("openssl");
    serve
        .args(["s_server", "-quiet", "-accept", &format!("127.0.0.1:{port}"), "-key"])
        .arg(&key)
        .arg("-cert")
        .arg(&cert);
    // Its input stays open: at its end it would close the connection.
    let quiet = std::process::Stdio::null;
    let child = Running(serve.stdin(std::process::Stdio::piped()).stdout(quiet()).stderr(quiet()).spawn().unwrap());
    wait_for("the TLS server", || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    (child, port)
}

/// The real `rivet worker`, whose GitHub hands out tokens, lists one open
/// pull request, says that number 2 was merged and knows no other, and whose
/// Git host never answers.
#[cfg(unix)]
struct Worker {
    dir: PathBuf,
    api: String,
    git: u16,
    /// Head and base of the pull requests.
    head: Arc<Mutex<String>>,
}

#[cfg(unix)]
impl Worker {
    fn new(tag: &str) -> Worker {
        let dir = temp(tag);
        let made = std::process::Command::new("openssl").args(["genrsa", "-out"]).arg(dir.join("key.pem")).output();
        assert!(made.unwrap().status.success());
        let api = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", api.server_addr().to_ip().unwrap());
        let head = Arc::new(Mutex::new("a".repeat(40)));
        let h = head.clone();
        std::thread::spawn(move || {
            for req in api.incoming_requests() {
                // Number 4 is another repository's.
                let id = if req.url().ends_with("/pulls/4") { 8 } else { 7 };
                let side = |name: &str| {
                    let repo = serde_json::json!({ "id": id, "name": "a" });
                    serde_json::json!({ "ref": name, "sha": *h.lock().unwrap(), "repo": repo })
                };
                let (code, answer) = if req.url().contains("/pulls?") {
                    let one = serde_json::json!([{ "number": 1, "title": "t", "state": "open",
                        "updated_at": "2026-12-13T10:00:00Z", "base": side("main"), "head": side("f") }]);
                    (200, one)
                } else if id == 8 || req.url().ends_with("/repos/roma/a/pulls/2") {
                    let two = serde_json::json!({ "number": if id == 8 { 4 } else { 2 }, "title": "t", "state": "closed", "merged": true,
                        "updated_at": "2026-12-13T10:00:00Z", "base": side("main"), "head": side("f") });
                    (200, two)
                } else if req.url().contains("/pulls/") {
                    (404, serde_json::json!({ "message": "Not Found" }))
                } else {
                    (201, serde_json::json!({ "token": "ghs_x", "expires_at": "2999-01-01T00:00:00Z" }))
                };
                let _ = req.respond(tiny_http::Response::from_string(answer.to_string()).with_status_code(code));
            }
        });
        Worker { dir, api: base, git: silent_host(), head }
    }

    fn db(&self) -> PathBuf {
        self.dir.join("r.db")
    }

    fn command(&self, extra: &[&str]) -> std::process::Command {
        self.run("worker", extra)
    }

    fn run(&self, command: &str, extra: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_rivet"));
        cmd.args([command, "--db"]).arg(self.db()).arg("--data").arg(self.dir.join("repos")).args(extra);
        cmd.env("RIVET_GITHUB_CLIENT_ID", "Iv1.test")
            .env("RIVET_GITHUB_PRIVATE_KEY_FILE", self.dir.join("key.pem"))
            .env_remove("RIVET_GITHUB_WEBHOOK_SECRET") // the worker has no use for it
            .env_remove("RIVET_GITHUB_WEBHOOK_SECRET_FILE")
            .env("RIVET_GITHUB_API_BASE", &self.api)
            .env("RIVET_GITHUB_GIT_BASE", format!("https://127.0.0.1:{}", self.git))
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1");
        cmd
    }

    /// Starts it and waits until it is stuck in a fetch.
    fn start(&self) -> Running {
        let store = Store::open(&self.db()).unwrap();
        let quiet = std::process::Stdio::null;
        let child = Running(self.command(&[]).stdout(quiet()).stderr(quiet()).spawn().unwrap());
        wait_for("the fetch", || row(&store, "d1").state == "processing" && !gits(&self.dir).is_empty());
        child
    }
}

/// A worker that does not outlive its test, passed or failed.
#[cfg(unix)]
struct Running(std::process::Child);

#[cfg(unix)]
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(unix)]
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs a command that has to end by itself in this time.
#[cfg(unix)]
fn output_within(mut cmd: std::process::Command, time: Duration) -> std::process::Output {
    let child = cmd.stderr(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
    let id = child.id().to_string();
    let (done, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(child.wait_with_output()));
    output.recv_timeout(time).map(Result::unwrap).unwrap_or_else(|_| {
        let _ = std::process::Command::new("kill").args(["-KILL", &id]).status();
        panic!("it goes on running");
    })
}

fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < Duration::from_secs(15), "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Git processes working under `dir`.
#[cfg(unix)]
fn gits(dir: &Path) -> Vec<String> {
    let out = std::process::Command::new("ps").args(["-eo", "stat=,args="]).output().unwrap();
    let dir = dir.display().to_string();
    let lines = String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect::<Vec<_>>();
    lines.into_iter().filter(|l| !l.starts_with('Z') && l.contains("git -C") && l.contains(&dir)).collect()
}

#[cfg(unix)]
fn signal(child: &std::process::Child, name: &str) {
    let sent = std::process::Command::new("kill").args([name, &child.id().to_string()]).status().unwrap();
    assert!(sent.success());
}

/// What a deploy does. The event is not held back for its lease, and has
/// not used an attempt.
#[test]
#[cfg(unix)]
fn a_worker_told_to_stop_puts_its_event_back() {
    let w = Worker::new("term");
    let store = Store::open(&w.db()).unwrap();
    deliver(&store, "d1", "a", &"a".repeat(40), now_ms());
    let mut child = w.start();
    assert!(age(&rivet_cli::ready::beat_file(&w.db())) < MINUTE);
    signal(&child.0, "-TERM");
    let started = Instant::now();
    wait_for("the worker to stop", || row(&store, "d1").state == "pending");
    let code = child.0.wait().unwrap();
    assert!(code.success(), "{code}");
    assert!(started.elapsed() < Duration::from_secs(12), "{:?}", started.elapsed());
    let e = row(&store, "d1");
    assert!(e.attempts == 0 && e.due_in <= 0, "{e:?}");
    assert!(gits(&w.dir).is_empty(), "{:?}", gits(&w.dir));
}

/// Every start looks for what was missed before it, once the server that
/// started with it takes deliveries.
#[test]
#[cfg(unix)]
fn a_worker_plans_to_catch_up_when_it_starts() {
    let w = Worker::new("plan");
    let store = Store::open(&w.db()).unwrap();
    store.note_repository(&repo("a"), 1, 1).unwrap();
    deliver(&store, "d1", "a", &"a".repeat(40), now_ms());
    let _child = w.start();
    let sql = "SELECT delivery_id FROM events WHERE kind = 'rivet.catch_up'";
    let id: String = store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    let e = row(&store, &id);
    assert!(e.state == "pending" && (40..=60).contains(&e.due_in), "{e:?}");
}

/// A crash leaves the lease behind. Only a worker that is alone may end it.
#[test]
#[cfg(unix)]
fn the_only_worker_takes_back_what_a_dead_one_held() {
    let w = Worker::new("crash");
    let store = Store::open(&w.db()).unwrap();
    deliver(&store, "d1", "a", &"a".repeat(40), now_ms());
    let mut child = w.start();
    let second = output_within(w.command(&["--once"]), Duration::from_secs(15));
    let said = String::from_utf8_lossy(&second.stderr);
    assert!(!second.status.success() && said.contains("another rivet worker is running"), "{said}");
    assert_eq!(row(&store, "d1").state, "processing", "it keeps its event");
    signal(&child.0, "-KILL");
    child.0.wait().unwrap();
    let third = output_within(w.command(&["--once"]), Duration::from_secs(15));
    assert!(third.status.success(), "{}", String::from_utf8_lossy(&third.stderr));
    let e = row(&store, "d1");
    assert!(e.state == "pending" && e.attempts == 1 && e.due_in <= 5, "{e:?}");
    for git in gits(&w.dir) {
        // The dead worker could not stop its Git.
        let _ =
            std::process::Command::new("pkill").args(["-KILL", "-f", git.split_once("git -C ").unwrap().1]).status();
    }
}

/// Something hangs that is not Git, for longer than the time to stop: the
/// event goes back all the same, before the process ends.
#[test]
#[cfg(unix)]
fn a_worker_that_can_not_stop_in_time_gives_its_event_back() {
    let mut w = Worker::new("giveback");
    w.api = format!("http://127.0.0.1:{}", silent_host());
    let store = Store::open(&w.db()).unwrap();
    deliver(&store, "d1", "a", &"a".repeat(40), now_ms());
    let quiet = std::process::Stdio::null;
    let mut cmd = w.command(&[]);
    let mut child = Running(cmd.env("RIVET_STOP_SECONDS", "1").stdout(quiet()).stderr(quiet()).spawn().unwrap());
    wait_for("the event to be claimed", || row(&store, "d1").state == "processing");
    std::thread::sleep(Duration::from_millis(500)); // it is waiting for GitHub now, for up to 30 seconds
    signal(&child.0, "-TERM");
    let started = Instant::now();
    let code = child.0.wait().unwrap();
    assert!(code.success() && started.elapsed() < Duration::from_secs(12), "{code} {:?}", started.elapsed());
    let e = row(&store, "d1");
    assert_eq!((e.state.as_str(), e.attempts), ("pending", 0), "{e:?}");
}

/// `rivet reconcile` beside a worker that is never done with the mirrors
/// for longer than an instant.
#[test]
#[cfg(unix)]
fn reconcile_gets_its_turn_beside_a_busy_worker() {
    let w = Worker::new("reconcile");
    let store = Store::open(&w.db()).unwrap();
    store.note_repository(&repo("a"), 1, 1).unwrap();
    // Its commits are there already, so nothing has to be fetched.
    let remote = TestRepo::new("reconcile-src");
    let head = remote.commit(&[("a.rs", "fn a() {}\n")], "a");
    let mirrors = WorkerConfig::new(w.dir.join("repos")).mirrors();
    mirrors.fetch(&repo("a"), &remote.path().display().to_string(), &[&head], None).unwrap();
    *w.head.lock().unwrap() = head.clone();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (d, m) = (done.clone(), mirrors.clone());
    let held = mirrors.lock().unwrap();
    let busy = std::thread::spawn(move || {
        let mut held = Some(held);
        while !d.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            drop(held.take()); // what the worker does between two events
            held = m.lock_in_turn(|| false);
        }
    });
    let out = output_within(w.run("reconcile", &["--no-publish", "--repo", "github:roma/a"]), Duration::from_secs(20));
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    busy.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(store.passport(&repo("a"), 1, &head).unwrap().is_some());
}

/// Nor does a list say why something is not on it. The answer about one can
/// be missing without the others going unasked.
#[test]
#[cfg(unix)]
fn reconcile_asks_what_became_of_what_is_not_listed() {
    let w = Worker::new("closed");
    let mut store = Store::open(&w.db()).unwrap();
    let is = |id| rivet_store::SeenRepository { repo: repo("a"), provider_id: id, installation_id: Some(1) };
    store.recognize(&is(7), 1).unwrap();
    store.note_repository(&repo("a"), 1, 1).unwrap();
    let remote = TestRepo::new("closed-src");
    let head = remote.commit(&[("a.rs", "fn a() {}\n")], "a");
    let mirrors = WorkerConfig::new(w.dir.join("repos")).mirrors();
    mirrors.fetch(&repo("a"), &remote.path().display().to_string(), &[&head], None).unwrap();
    *w.head.lock().unwrap() = head.clone();
    // Number 2 was merged within the second of the last that Rivet heard.
    let at = 1_797_156_000_000; // 2026-12-13T10:00:00Z
    for number in [2, 3, 4] {
        store.apply_change_request(&open_change("a", number, &head, at), Some(1), 5).unwrap();
    }
    let mut cmd = w.run("reconcile", &["--no-publish", "--repo", "github:roma/a"]);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let status = |n| store.change_request(&repo("a"), n).unwrap().unwrap().status;
    assert_eq!((status(1), status(2)), (ChangeRequestStatus::Open, ChangeRequestStatus::Merged));
    assert_eq!(status(3), ChangeRequestStatus::Open, "nobody said that it is closed");
    assert_eq!(status(4), ChangeRequestStatus::Open, "the answer is not about it");
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(said.contains("1 open, 2 updated") && said.contains("#3 left as it was"), "{said}");
    assert!(said.contains("#4 left as it was: another repository"), "{said}");

    // Nor is a whole list taken that is not its own.
    store.recognize(&is(8), 6).unwrap();
    store.note_repository(&repo("a"), 1, 6).unwrap();
    let out = w.run("reconcile", &["--no-publish", "--repo", "github:roma/a"]).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(!out.status.success() && said.contains("another repository has the name github:roma/a now"), "{said}");
}

/// How long ago a file was changed.
fn age(file: &Path) -> Duration {
    std::fs::metadata(file).unwrap().modified().unwrap().elapsed().unwrap_or_default()
}

/// `/readyz` goes by this. A worker that waits for GitHub is alive; one that
/// hangs in an event must not look so.
#[test]
fn the_worker_shows_that_it_is_alive_while_it_waits_but_not_while_it_works() {
    let mut s = Setup::new("beat", |_| Ok(()));
    let file = s.dir.join("beat");
    s.cfg.beat = Some(file.clone());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    assert!(file.exists(), "looking through a long queue takes time, too");
    std::fs::remove_file(&file).unwrap();
    s.cfg.look_around = Duration::from_millis(50);
    assert!(!s.step());
    let long_ago = {
        let file = file.clone();
        move || {
            let f = std::fs::File::options().append(true).open(&file).unwrap();
            f.set_modified(std::time::SystemTime::now() - HOUR).unwrap();
        }
    };
    let (seen, stop) = (Arc::new(Mutex::new(Vec::new())), s.cfg.shift.stop.clone());
    let (log, watched, make_old) = (seen.clone(), file.clone(), long_ago.clone());
    *s.forge.publish.borrow_mut() = Box::new(move |_| {
        make_old();
        std::thread::sleep(Duration::from_millis(300));
        log.lock().unwrap().push(age(&watched));
        Err(status(429, Some(600)))
    });
    s.deliver("d1", "a", now_ms());
    let watcher = std::thread::spawn(move || {
        let started = Instant::now();
        // Old while it worked, and new again in the middle of the pause.
        let mut alive = false;
        while !alive && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
            alive = !seen.lock().unwrap().is_empty() && age(&file) < MINUTE;
        }
        stop.ask(); // or the worker would wait out its pause
        assert!(alive, "no sign of life");
        let during = seen.lock().unwrap()[0];
        assert!(during > MINUTE * 50, "{during:?}");
    });
    work(&mut s.store, &s.forge, &s.cfg, Duration::from_millis(10)).unwrap();
    watcher.join().unwrap();
}

/// Whatever the first event is that arrives after the App was installed anew.
#[test]
fn every_kind_of_event_says_which_installation_it_is() {
    let s = Setup::new("anew", |_| Ok(()));
    let (sha, zero) = (&s.head, "0".repeat(40));
    let events = [
        ("push", serde_json::json!({ "ref": "refs/heads/main", "before": zero, "after": sha })),
        (
            "check_run",
            serde_json::json!({ "action": "completed", "check_run": { "id": 5, "name": "test", "head_sha": sha,
            "status": "completed", "conclusion": "success", "started_at": "2026-12-13T10:00:00Z",
            "completed_at": "2026-12-13T10:01:00Z", "app": { "id": 1, "slug": "ci" }, "check_suite": { "id": 2 } } }),
        ),
        (
            "status",
            serde_json::json!({ "id": 9, "sha": sha, "context": "ci", "state": "success",
            "created_at": "2026-12-13T10:00:00Z", "updated_at": "2026-12-13T10:00:00Z" }),
        ),
    ];
    let mut s = s;
    for (i, (kind, mut body)) in events.into_iter().enumerate() {
        let id = 50 + i as u64;
        body["installation"] = serde_json::json!({ "id": id });
        body["repository"] = serde_json::json!({ "full_name": "roma/a", "default_branch": "main" });
        let payload = serde_json::to_vec(&body).unwrap();
        let ev = NewEvent {
            provider: Provider::Github,
            delivery_id: kind,
            kind,
            payload: &payload,
            received_at_ms: now_ms(),
        };
        s.store.append_event(&ev).unwrap();
        assert!(s.step() && s.is_done(kind));
        let said: String = s
            .store
            .connection()
            .query_row("SELECT outcome FROM events WHERE delivery_id = ?1", [kind], |r| r.get(0))
            .unwrap();
        assert_eq!(s.store.installation_for(&repo("a")).unwrap(), Some(id), "{kind}: {said}");
    }
}

/// Three slow repositories must not fill each other's rests. With the real
/// time, which passes while they are worked on.
#[test]
fn however_many_are_slow_others_get_every_second_turn() {
    let mut s = Setup::new("several", |r| {
        if r.name.starts_with("slow") {
            std::thread::sleep(Duration::from_millis(400));
        }
        Ok(())
    });
    s.cfg.long = Duration::from_millis(400);
    let slow = ["slow-a", "slow-b", "slow-c"];
    let ids = || (0..3).flat_map(move |n| slow.map(|repo| (repo, format!("{repo}{n}"), n + 1)));
    for (repo, id, number) in ids() {
        deliver_for(&s.store, 1, number, &id, repo, &s.head, now_ms());
    }
    // One of the same installation, as in ROMA's, and one of another.
    deliver_for(&s.store, 1, 1, "fine", "fine", &s.head, now_ms());
    deliver_for(&s.store, 2, 1, "other", "other", &s.head, now_ms());
    let done = |s: &Setup| ids().filter(|(_, id, _)| s.is_done(id)).count();
    let work_until = |s: &mut Setup, id: &str| {
        let started = Instant::now();
        while !s.is_done(id) {
            assert!(started.elapsed() < Duration::from_secs(60), "{id} never had its turn");
            if !s.step() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    };
    work_until(&mut s, "fine");
    work_until(&mut s, "other");
    assert!(done(&s) <= 3, "{} slow ones went first", done(&s));
    for (_, id, _) in ids() {
        work_until(&mut s, &id); // and nobody is forgotten
    }
}

/// An open pull request as GitHub lists it.
fn open_change(name: &str, number: u64, sha: &str, updated_at_ms: i64) -> ChangeRequestState {
    ChangeRequestState {
        repo: repo(name),
        number,
        title: "t".into(),
        status: ChangeRequestStatus::Open,
        draft: false,
        base_ref: "main".into(),
        base_sha: sha.into(),
        head_ref: "f".into(),
        head_sha: sha.into(),
        updated_at_ms,
    }
}

/// GitHub sends nothing twice. What was pushed while Rivet started anew has
/// to be found by itself.
#[test]
fn a_start_finds_what_was_missed_before_it() {
    let mut s = Setup::new("missed", |_| Ok(()));
    s.by_hand();
    s.arrives("d1", "a");
    s.until(HOUR, |s| s.is_done("d1"));
    let known = s.store.change_request(&repo("a"), 1).unwrap().unwrap();
    // A push to it, a new one, one that got another base, and one that
    // nothing happened to.
    let pushed = s.remote.commit(&[("a.rs", "fn a() {}\nfn b() {}\n")], "b");
    s.arrives("d3", "a"); // number 2
    s.arrives("d4", "a"); // number 3
    s.until(HOUR, |s| s.is_done("d3") && s.is_done("d4"));
    let moved = open_change("a", 3, &s.head, known.updated_at_ms + 1000);
    *s.forge.open.borrow_mut() = Ok(vec![
        open_change("a", 1, &pushed, known.updated_at_ms + 1000),
        s.store.change_request(&repo("a"), 2).unwrap().unwrap(),
        ChangeRequestState { base_ref: "dev".into(), ..moved },
        open_change("a", 7, &pushed, NOW.get()),
    ]);
    let published = s.forge.times("a");

    assert_eq!(plan_catch_up(&s.store, &s.cfg).unwrap(), 1);
    assert_eq!(plan_catch_up(&s.store, &s.cfg).unwrap(), 0, "a worker that starts over and over");
    s.until(Duration::from_secs(59), |_| false);
    assert_eq!(s.forge.times("(open)"), 0, "the server may not take deliveries yet");
    s.until(MINUTE, |_| false);
    assert_eq!(s.forge.times("(open)"), 1);
    for number in [1, 7] {
        assert!(s.store.passport(&repo("a"), number, &pushed).unwrap().is_some(), "#{number}");
        assert_eq!(s.store.change_request(&repo("a"), number).unwrap().unwrap().head_sha, pushed);
    }
    assert_eq!(s.store.change_request(&repo("a"), 3).unwrap().unwrap().base_ref, "dev");
    assert_eq!(s.forge.times("a"), published + 2, "nothing is published twice");
    let sql = "SELECT outcome FROM events WHERE kind = 'rivet.catch_up' ORDER BY seq LIMIT 1";
    let said: String = s.store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!(said, "4 open, 3 missed");
    let counts = s.store.queue_counts().unwrap();
    assert_eq!((counts.pending, counts.dead), (0, 0));

    // With nothing missed it is one question.
    s.until(MINUTE, |_| false);
    assert_eq!(plan_catch_up(&s.store, &s.cfg).unwrap(), 1);
    s.until(MINUTE * 2, |_| false);
    assert_eq!((s.forge.times("(open)"), s.forge.times("a")), (2, published + 2));
}

/// A pull request that was closed meanwhile is on no list, but nor is one
/// that a list had no time for. So GitHub is asked about each.
#[test]
fn a_start_finds_what_was_closed_before_it() {
    let mut s = Setup::new("closed", |_| Ok(()));
    s.by_hand();
    for id in ["d1", "d2", "d3", "d4", "d5"] {
        s.arrives(id, "a"); // its number
        s.until(HOUR, |s| s.is_done(id));
    }
    let known = |s: &Setup, n: u64| s.store.change_request(&repo("a"), n).unwrap().unwrap();
    let pushed = s.remote.commit(&[("a.rs", "fn a() {}\nfn b() {}\n")], "b");
    let later =
        |s: &Setup, n: u64| ChangeRequestState { updated_at_ms: known(s, n).updated_at_ms + 1000, ..known(s, n) };
    *s.forge.open.borrow_mut() = Ok(vec![known(&s, 3)]);
    *s.forge.became.borrow_mut() = vec![
        ChangeRequestState { status: ChangeRequestStatus::Merged, ..later(&s, 1) },
        // Within the second of the last that Rivet heard.
        ChangeRequestState { status: ChangeRequestStatus::Closed, ..known(&s, 2) },
        ChangeRequestState { head_sha: pushed.clone(), ..later(&s, 4) },
    ];
    let published = s.forge.times("a");
    plan_catch_up(&s.store, &s.cfg).unwrap();
    // GitHub goes away between the list and the questions.
    s.until(MINUTE * 2, |s| s.forge.times("(open)") > 0);
    s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Everyone }));
    s.until(MINUTE * 10, |_| false);
    assert_eq!(s.store.open_change_requests(&repo("a")).unwrap().len(), 5, "no answer is no yes");
    s.forge.away.set(None);
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    let open: Vec<u64> = s.store.open_change_requests(&repo("a")).unwrap().iter().map(|c| c.number).collect();
    assert_eq!(open, [3, 4, 5], "nobody said that number 5 is closed");
    assert_eq!((known(&s, 1).status, known(&s, 2).status), (ChangeRequestStatus::Merged, ChangeRequestStatus::Closed));
    assert!(s.store.passport(&repo("a"), 4, &pushed).unwrap().is_some());
    assert_eq!(s.forge.times("a"), published + 1, "only for number 4 there is something new");
    assert_eq!((s.forge.times("(open)"), s.store.queue_counts().unwrap().dead), (1, 0));
}

/// What a webhook said since is newer than the list, also when it comes
/// between the list and the work on it.
#[test]
fn catching_up_takes_nothing_back() {
    let mut s = Setup::new("newer", |_| Ok(()));
    s.by_hand();
    s.arrives("d1", "a");
    s.until(HOUR, |s| s.is_done("d1"));
    let known = s.store.change_request(&repo("a"), 1).unwrap().unwrap();
    let old = s.remote.commit(&[("a.rs", "fn old() {}\n")], "old");
    let list = |at| Ok(vec![open_change("a", 1, &old, at)]);
    *s.forge.open.borrow_mut() = list(known.updated_at_ms - 1000);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(MINUTE * 2, |_| false);
    assert_eq!(s.store.change_request(&repo("a"), 1).unwrap().unwrap().head_sha, s.head);
    // Closed after the list was made.
    *s.forge.open.borrow_mut() = list(known.updated_at_ms + 1000);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    passes(MINUTE);
    assert_eq!(turn(&mut s.store, &s.forge, &s.cfg).unwrap(), Turn::Worked);
    let closed = ChangeRequestState {
        status: ChangeRequestStatus::Closed,
        ..open_change("a", 1, &old, known.updated_at_ms + 2000)
    };
    s.store.apply_change_request(&closed, Some(1), 99).unwrap();
    s.until(MINUTE, |_| false);
    assert_eq!(s.store.change_request(&repo("a"), 1).unwrap().unwrap().status, ChangeRequestStatus::Closed);
    assert!(s.store.passport(&repo("a"), 1, &old).unwrap().is_none());
}

/// GitHub being away costs the search nothing, and a repository that cannot
/// be read any more leaves no dead event at every start.
#[test]
fn catching_up_waits_for_github_and_gives_up_on_a_no() {
    let mut s = Setup::new("list", |_| Ok(()));
    s.by_hand();
    s.arrives("d1", "a");
    s.until(HOUR, |s| s.is_done("d1"));
    *s.forge.open.borrow_mut() = Ok(vec![open_change("a", 5, &s.head, NOW.get())]);
    s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Everyone }));
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR * 3, |_| false);
    assert_eq!(s.store.queue_counts().unwrap().pending, 1);
    s.forge.away.set(None);
    s.until(HOUR, |_| false);
    assert!(s.store.passport(&repo("a"), 5, &s.head).unwrap().is_some());

    *s.forge.open.borrow_mut() = Err(404);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |_| false);
    let counts = s.store.queue_counts().unwrap();
    assert_eq!((counts.pending, counts.dead), (0, 0));

    let asked = s.forge.times("(open)");
    plan_catch_up(&s.store, &s.cfg).unwrap();
    let gone = InstallationChange { installation_id: 1, added: vec![], removed: vec![repo("a")], uninstalled: false };
    s.store.apply_installation(&gone, i64::MAX).unwrap();
    s.until(HOUR, |_| false);
    assert_eq!(s.forge.times("(open)"), asked, "the App has left");
    assert_eq!(s.store.queue_counts().unwrap().pending, 0);
}

/// What it found is work like any other: when GitHub fails at one for this
/// repository, the rest of it waits instead of failing one by one.
#[test]
fn what_was_missed_waits_with_its_repository_when_github_fails() {
    let mut s = Setup::new("found", |_| Err(status(502, None)));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    s.arrives("d1", "other"); // so that there is something of another one
    *s.forge.open.borrow_mut() = Ok((5..15).map(|n| open_change("a", n, &s.head, NOW.get())).collect());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("a") > 0);
    s.until(Duration::from_secs(5), |_| false);
    let tried = s.forge.times("a");
    assert!(tried <= 2, "{tried} of ten tried, and the others wait");
    *s.forge.publish.borrow_mut() = Box::new(|_| Ok(()));
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!((s.forge.times("a"), s.store.queue_counts().unwrap().dead), (tried + 10, 0), "and none is lost");
}

/// The look for what was missed holds up nothing that arrives: not when
/// GitHub fails at it for this repository alone, nor when it takes long.
#[test]
fn a_push_never_waits_for_the_look_at_what_was_missed() {
    let mut s = Setup::new("live", |_| Ok(()));
    s.by_hand();
    s.arrives("d1", "a");
    s.until(HOUR, |s| s.is_done("d1"));
    for (answer, takes) in [(Err(502), 0), (Ok(vec![]), 300)] {
        let fails = answer.is_err();
        *s.forge.open.borrow_mut() = answer;
        s.forge.open_takes.set(Duration::from_millis(takes));
        s.cfg.long = Duration::from_millis(300);
        let asked = s.forge.times("(open)");
        plan_catch_up(&s.store, &s.cfg).unwrap();
        for i in 0..20 {
            s.until(MINUTE * 5, |_| false);
            // (With what takes long, what is about it comes right after.)
            let id = format!("live{i}-{takes}");
            s.arrives(&id, "a");
            let took = s.until(HOUR, |s| s.is_done(&id));
            assert!(took < Duration::from_millis(200), "{id}: {took:?}");
        }
        // And GitHub is not asked about it all day.
        let asked = s.forge.times("(open)") - asked;
        assert!(if fails { (3..=25).contains(&asked) } else { asked == 1 }, "{asked}");
        let counts = s.store.queue_counts().unwrap();
        assert_eq!((counts.pending, counts.dead), (0, 0));
    }
}

/// However many repositories there are to look at, and however badly GitHub
/// does at it, a push that arrives is the next thing to be worked on: it waits
/// for one list at most, and most of the time for none.
#[test]
fn a_push_goes_before_every_list_there_is() {
    const LIST: Duration = Duration::from_secs(10);
    const SECOND: Duration = Duration::from_secs(1);
    // What the lists come to, how long each takes, and how many may be asked
    // for in the first ten minutes.
    type Case = (&'static str, Result<usize, u16>, Duration, usize);
    let cases: [Case; 4] = [
        ("never answered", Err(502), LIST, 7),
        ("slow", Ok(0), LIST, 12),
        ("quick", Ok(0), SECOND / 10, 12),
        ("much was missed", Ok(2), SECOND, 12),
    ];
    for (what, list, takes, most) in cases {
        let mut s = Setup::new("lists", |_| Ok(()));
        s.by_hand();
        let all: Vec<String> = (0..12).map(|i| format!("r{i}")).collect();
        for name in &all {
            s.store.note_repository(&repo(name), 1, 1).unwrap();
        }
        let missed = |n: usize| -> Vec<ChangeRequestState> {
            let each = |name| (1..=n as u64).map(move |i| (name, 1000 + i));
            all.iter().flat_map(each).map(|(name, i)| open_change(name, i, &s.head, NOW.get())).collect()
        };
        let open = list.map(missed);
        *s.forge.open.borrow_mut() = open;
        s.forge.open_takes.set(takes);
        assert_eq!(plan_catch_up(&s.store, &s.cfg).unwrap(), 12);
        s.until(MINUTE, |_| false);
        let start = NOW.get();
        let (mut busy, mut new) = (Duration::ZERO, 0);
        while NOW.get() < start + 10 * 60_000 {
            // Anything the worker does by itself, and something new right after it began.
            let before = NOW.get();
            let did = turn(&mut s.store, &s.forge, &s.cfg).unwrap();
            busy += Duration::from_millis(u64::try_from(NOW.get() - before).unwrap());
            let id = format!("new{new}");
            new += 1;
            s.says(&id, &all[new % 12]);
            assert_eq!(turn(&mut s.store, &s.forge, &s.cfg).unwrap(), Turn::Worked);
            assert!(s.is_done(&id), "{what}: number {new} was not next after {did:?}");
            passes(SECOND);
        }
        let lists: Vec<i64> =
            s.forge.asked.lock().unwrap().iter().filter(|(what, _)| what == "(open)").map(|(_, at)| *at).collect();
        let half = |w: &[i64]| w[1] - w[0] >= 2 * i64::try_from(takes.as_millis()).unwrap();
        assert!(lists.windows(2).all(half), "{what}: {lists:?}");
        let asked = lists.len();
        assert!((1..=most).contains(&asked), "{what}: {asked} lists");
        assert!(busy <= MINUTE * 5, "{what}: {busy:?} of 10 minutes for lists");
        // In the end all of it is done, or given up.
        s.forge.open_takes.set(Duration::ZERO);
        s.until(HOUR * 24, |s| s.store.queue_counts().unwrap().pending == 0);
        let counts = s.store.queue_counts().unwrap();
        assert_eq!((counts.pending, counts.dead), (0, 0), "{what}");
        if let Ok(n) = list {
            let found = all
                .iter()
                .filter(|r| (0..n as u64).all(|i| s.store.passport(&repo(r), 1001 + i, &s.head).unwrap().is_some()));
            assert_eq!(found.count(), 12, "{what}");
        }
    }
}

/// One repository's list that always fails keeps nobody else's from being
/// asked for.
#[test]
fn a_list_that_fails_lets_the_others_go_first() {
    let mut s = Setup::new("onelist", |_| Ok(()));
    s.by_hand();
    for i in 0..8 {
        s.store.note_repository(&repo(&format!("r{i:02}")), 1, 1).unwrap();
    }
    s.forge.open_fails.set(Some("r00"));
    *s.forge.open.borrow_mut() = Ok((1..8).map(|i| open_change(&format!("r{i:02}"), 1, &s.head, NOW.get())).collect());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    let found = |s: &Setup| (1..8).all(|i| s.store.passport(&repo(&format!("r{i:02}")), 1, &s.head).unwrap().is_some());
    let took = s.until(HOUR, found);
    assert!(took < MINUTE * 3, "{took:?}");
    s.until(HOUR * 3, |s| s.store.queue_counts().unwrap().pending == 0);
    let counts = s.store.queue_counts().unwrap();
    assert_eq!((counts.pending, counts.dead), (0, 0));
}

/// Nor does one with a lot to find, neither for its owner's other
/// repositories nor for another owner's.
#[test]
fn one_with_a_lot_to_find_lets_the_others_go_first() {
    let mut s = Setup::new("much", |_| Ok(()));
    s.by_hand();
    // In the order in which they are looked at.
    for (name, seq) in [("a", 1), ("b", 2), ("elsewhere", 3)] {
        s.store.note_repository(&repo(name), whose(name), seq).unwrap();
    }
    let many = (1..=50).map(|n| ("a", n)).chain([("b", 1), ("elsewhere", 1), ("elsewhere", 2)]);
    *s.forge.open.borrow_mut() = Ok(many.map(|(name, n)| open_change(name, n, &s.head, NOW.get())).collect());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    let found = |s: &Setup, name, n| s.store.passport(&repo(name), n, &s.head).unwrap().is_some();
    s.until(MINUTE + Duration::from_secs(1), |s| s.forge.times("(open)") == 3);
    assert_eq!(s.forge.times("(open)"), 3, "each has its list first");
    // 8 seconds for each: turns, and not all of `a` before it.
    let took = s.until(HOUR, |s| found(s, "elsewhere", 1) && found(s, "elsewhere", 2) && found(s, "b", 1));
    assert!(took < Duration::from_secs(50), "{took:?}");
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert!((1..=50).all(|n| found(&s, "a", n)));
    // Nor does what is left of an earlier start go before what is new.
    let more = (51..=100).map(|n| ("a", n)).chain([("elsewhere", 3)]);
    let more: Vec<_> = more.map(|(name, n)| open_change(name, n, &s.head, NOW.get())).collect();
    let (last, first) = more.split_last().unwrap();
    *s.forge.open.borrow_mut() = Ok(first.to_vec());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| found(s, "a", 53));
    *s.forge.open.borrow_mut() = Ok(more.clone());
    s.cfg.shift = Arc::default();
    plan_catch_up(&s.store, &s.cfg).unwrap();
    let took = s.until(HOUR, |s| found(s, "elsewhere", last.number));
    assert!(took < MINUTE + Duration::from_secs(40), "{took:?}");
}

/// An owner can have more repositories than a start looks at. That takes no
/// place from another owner, whose last change may be from long ago.
#[test]
fn an_owner_with_many_repositories_leaves_places_for_the_others() {
    let mut s = Setup::new("places", |_| Ok(()));
    s.by_hand();
    for i in 0..250 {
        let change = open_change(&format!("r{i}"), 1, &s.head, NOW.get());
        s.store.apply_change_request(&change, Some(1), 1).unwrap();
        s.store.note_repository(&change.repo, 1, 1).unwrap();
    }
    s.store.note_repository(&repo("elsewhere"), 2, 1).unwrap();
    *s.forge.open.borrow_mut() = Ok(vec![open_change("elsewhere", 1, &s.head, NOW.get())]);
    for _ in 0..3 {
        assert_eq!(plan_catch_up(&s.store, &s.cfg).unwrap(), 200);
        let found = |s: &Setup| s.store.passport(&repo("elsewhere"), 1, &s.head).unwrap().is_some();
        let took = s.until(MINUTE * 2, found);
        assert!(took < MINUTE + Duration::from_secs(20), "{took:?}");
        // The next start has a queue of its own.
        s.store.connection().execute("DELETE FROM passports", []).unwrap();
        s.store.connection().execute("UPDATE events SET state = 'done' WHERE state = 'pending'", []).unwrap();
        passes(Duration::from_secs(7));
    }
}

/// Nor does one with thousands to ask about use up what another may ask.
#[test]
fn how_many_are_asked_about_is_counted_for_each_installation() {
    let mut s = Setup::new("asks", |_| Ok(()));
    s.by_hand();
    let names: Vec<String> = (0..5).map(|i| format!("r{i}")).chain(["elsewhere".to_string()]).collect();
    for name in &names {
        for n in 1..=if name == "elsewhere" { 10 } else { 310 } {
            s.store.apply_change_request(&open_change(name, n, &s.head, NOW.get()), Some(whose(name)), 1).unwrap();
        }
        s.store.note_repository(&repo(name), whose(name), 1).unwrap();
    }
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == names.len());
    let sql = "SELECT COUNT(*) FROM events WHERE kind = 'rivet.catch_up_ask' AND payload ->> '$.installation.id' = ?1";
    let asks = |id: u64| s.store.connection().query_row(sql, [id as i64], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!((asks(1), asks(2)), (1000, 10));
}

/// Asking many paused ones whether they are back takes a while. It takes
/// turns with what was found, as if they were one owner.
#[test]
fn paused_ones_do_not_hold_up_what_was_found() {
    let mut s = Setup::new("paused", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    for id in 10..110 {
        let removed = vec![repo(&format!("p{id}"))];
        let gone = InstallationChange { installation_id: id, added: vec![], removed, uninstalled: true };
        s.store.apply_installation(&gone, 2).unwrap();
    }
    s.forge.open_takes.set(Duration::from_secs(1));
    *s.forge.open.borrow_mut() = Ok((1..=3).map(|n| open_change("a", n, &s.head, NOW.get())).collect());
    assert_eq!(plan_catch_up(&s.store, &s.cfg).unwrap(), 101);
    let all = |s: &Setup| (1..=3).all(|n| s.store.passport(&repo("a"), n, &s.head).unwrap().is_some());
    let took = s.until(HOUR, all);
    assert!(took < MINUTE + Duration::from_secs(60), "{took:?}");
    let asked = s.forge.times("(access)");
    assert!((3..20).contains(&asked), "{asked}: they have their turns, too");
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.forge.times("(access)"), 100);
}

/// GitHub limits an installation as a whole: one list is enough to know.
/// Nor does it get more results in an hour than it takes.
#[test]
fn catching_up_keeps_to_the_limits_of_github() {
    let mut s = Setup::new("limits", |_| Ok(()));
    s.by_hand();
    for i in 0..60 {
        s.store.note_repository(&repo(&format!("r{i}")), 1, 1).unwrap();
    }
    s.store.note_repository(&repo("elsewhere"), 2, 1).unwrap();
    *s.forge.open.borrow_mut() = Err(LIMITED);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(MINUTE * 14, |_| false);
    let asked = s.forge.asked.lock().unwrap().iter().filter(|(what, _)| what == "(open)").count();
    assert_eq!(asked, 2, "one for each installation");

    let many = (1..=70).map(|n| open_change(&format!("r{}", n % 2), n, &s.head, NOW.get())).collect();
    *s.forge.open.borrow_mut() = Ok(many);
    s.until(HOUR, |s| s.forge.times("r1") > 0);
    let start = NOW.get();
    s.until(MINUTE * 2, |_| false);
    let results =
        s.forge.asked.lock().unwrap().iter().filter(|(what, at)| what.starts_with('r') && *at >= start).count();
    assert!((8..=16).contains(&results), "{results} in two minutes");
}

/// The three ways in which one known at its head has still been missed, and
/// one in which it only looks so.
#[test]
fn a_start_finds_what_only_looks_known() {
    let mut s = Setup::new("known", |_| Ok(()));
    s.by_hand();
    for (id, _) in [("d1", 1), ("d2", 2), ("d3", 3), ("d4", 4)] {
        s.arrives(id, "a");
        s.until(HOUR, |s| s.is_done(id));
    }
    let known = |s: &Setup, n: u64| s.store.change_request(&repo("a"), n).unwrap().unwrap();
    // Closed, and opened again while Rivet started.
    let reopened = ChangeRequestState { updated_at_ms: known(&s, 1).updated_at_ms + 2000, ..known(&s, 1) };
    let closed = ChangeRequestState { status: ChangeRequestStatus::Closed, ..reopened.clone() };
    let closed = ChangeRequestState { updated_at_ms: closed.updated_at_ms - 1000, ..closed };
    s.store.apply_change_request(&closed, Some(1), 50).unwrap();
    // Without a passport.
    s.store.connection().execute("DELETE FROM passports WHERE number = 2", []).unwrap();
    // At another head by the same time as the webhook's, which is right.
    let other = s.remote.commit(&[("a.rs", "fn other() {}\n")], "other");
    let tie = ChangeRequestState { head_sha: other.clone(), ..known(&s, 3) };
    // Closed since, and the list does not know it yet.
    let behind = known(&s, 4);
    let updated_at_ms = behind.updated_at_ms + 1000;
    let closed = ChangeRequestState { status: ChangeRequestStatus::Closed, updated_at_ms, ..behind.clone() };
    s.store.apply_change_request(&closed, Some(1), 50).unwrap();
    *s.forge.open.borrow_mut() = Ok(vec![reopened, known(&s, 2), tie, behind]);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(MINUTE * 3, |_| false);
    let sql = "SELECT outcome FROM events WHERE kind = 'rivet.catch_up' ORDER BY seq LIMIT 1";
    let said: String = s.store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!((said.as_str(), known(&s, 4).status), ("4 open, 3 missed", ChangeRequestStatus::Closed));
    assert_eq!(known(&s, 1).status, ChangeRequestStatus::Open);
    assert!(s.store.passport(&repo("a"), 2, &s.head).unwrap().is_some());
    assert_eq!(known(&s, 3).head_sha, s.head);
    assert!(s.store.passport(&repo("a"), 3, &other).unwrap().is_none());
}

/// A repository's first run can take hours. What was missed in another one
/// does not wait for it, nor does each start plan it anew.
#[test]
fn a_missed_push_goes_before_the_rest_of_a_first_run() {
    let mut s = Setup::new("first", |_| Ok(()));
    s.by_hand();
    s.arrives("d1", "small");
    s.until(HOUR, |s| s.is_done("d1"));
    s.store.note_repository(&repo("big"), 1, 1).unwrap();
    let day_ago = NOW.get() - 24 * 3_600_000;
    let first: Vec<_> = (1..=60).map(|n| open_change("big", n, &s.head, day_ago)).collect();
    let small = s.store.change_request(&repo("small"), 1).unwrap().unwrap();
    *s.forge.open.borrow_mut() = Ok(first.iter().cloned().chain([small]).collect());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("big") >= 5);

    // Rivet starts again, and misses a push and a new pull request.
    let pushed = s.remote.commit(&[("a.rs", "fn a() {}\nfn b() {}\n")], "b");
    let missed = [1, 2].map(|n| open_change("small", n, &pushed, NOW.get()));
    *s.forge.open.borrow_mut() = Ok(first.into_iter().chain(missed).collect());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    let is_there = |s: &Setup, n| s.store.passport(&repo("small"), n, &pushed).unwrap().is_some();
    let took = s.until(HOUR, |s| is_there(s, 1) && is_there(s, 2));
    assert!(took < MINUTE * 2, "{took:?}");
    let done = s.forge.times("big");
    assert!(done < 30, "{done} of 60 went first");
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!((s.forge.times("big"), s.store.queue_counts().unwrap().dead), (60, 0), "and none is left out");
    let sql = "SELECT COUNT(*) FROM events WHERE kind = 'rivet.catch_up_later'";
    let planned: i64 = s.store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!(planned, 60, "once each");
}

/// Also one that comes when a list has been due for a while.
#[test]
fn a_delivery_goes_before_a_list_that_is_due() {
    let mut s = Setup::new("due", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    plan_catch_up(&s.store, &s.cfg).unwrap();
    passes(MINUTE * 2);
    s.says("new", "a");
    assert_eq!(turn(&mut s.store, &s.forge, &s.cfg).unwrap(), Turn::Worked);
    assert_eq!((s.is_done("new"), s.forge.times("(open)")), (true, 0));
    turn(&mut s.store, &s.forge, &s.cfg).unwrap();
    assert_eq!(s.forge.times("(open)"), 1);
}

/// The clock can jump, as when the machine was asleep. That is no reason to
/// leave the other lists for as long again.
#[test]
fn the_rest_after_a_list_has_an_end() {
    let mut s = Setup::new("asleep", |_| Ok(()));
    s.by_hand();
    for name in ["a", "b"] {
        s.store.note_repository(&repo(name), 1, 1).unwrap();
    }
    s.forge.open_takes.set(HOUR * 9);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    s.forge.open_takes.set(Duration::ZERO);
    let took = s.until(HOUR * 9, |s| s.forge.times("(open)") == 2);
    assert!((MINUTE * 14..MINUTE * 16).contains(&took), "{took:?}");
}

/// Waits grow while GitHub fails at lists, and start over when it answers.
#[test]
fn a_list_that_is_answered_ends_the_long_waits() {
    let mut s = Setup::new("again", |_| Ok(()));
    s.by_hand();
    for i in 0..12 {
        s.store.note_repository(&repo(&format!("r{i}")), 1, 1).unwrap();
    }
    *s.forge.open.borrow_mut() = Err(502);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 6);
    let wait = s.until(HOUR, |s| s.forge.times("(open)") == 7);
    assert!(wait > MINUTE * 2, "{wait:?}");
    *s.forge.open.borrow_mut() = Ok(vec![]);
    s.until(HOUR, |s| s.forge.times("(open)") == 8);
    *s.forge.open.borrow_mut() = Err(502);
    s.until(HOUR, |s| s.forge.times("(open)") == 9);
    let wait = s.until(HOUR, |s| s.forge.times("(open)") == 10);
    assert!(wait < Duration::from_secs(15), "{wait:?}");
}

/// What was found belongs to its installation, and is as old as the look for
/// it.
#[test]
fn what_was_missed_shares_the_limit_of_its_installation() {
    let limit = || GithubError::Status {
        status: 403,
        what: "create check run".into(),
        message: "API rate limit exceeded for installation ID 1.".into(),
        retry_after: Some(900),
    };
    let mut s = Setup::new("shared", move |r| if r.name == "elsewhere" { Ok(()) } else { Err(limit().into()) });
    s.by_hand();
    for (name, installation) in [("a", 1), ("b", 1), ("elsewhere", 2)] {
        s.store.note_repository(&repo(name), installation, 1).unwrap();
    }
    let all = ["a", "b", "elsewhere"].map(|name| open_change(name, 1, &s.head, NOW.get()));
    *s.forge.open.borrow_mut() = Ok(all.to_vec());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("a") + s.forge.times("b") > 0);
    s.arrives("d1", "c");
    s.until(MINUTE * 10, |_| false);
    assert_eq!(s.forge.times("a") + s.forge.times("b"), 1, "one was enough to know");
    assert_eq!((s.forge.times("c"), s.forge.times("elsewhere")), (0, 1));
    let sql = "SELECT COUNT(DISTINCT received_at_ms) FROM events WHERE kind = 'rivet.catch_up'";
    let ages: i64 = s.store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    assert_eq!(ages, 1);
}

/// Closed, and that missed too, while it waited to be worked on for the first time.
#[test]
fn what_was_closed_while_it_waited_is_not_stored_as_open() {
    let mut s = Setup::new("waited", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("big"), 1, 1).unwrap();
    let day_ago = NOW.get() - 24 * 3_600_000;
    let first: Vec<_> = (1..=20).map(|n| open_change("big", n, &s.head, day_ago)).collect();
    *s.forge.open.borrow_mut() = Ok(first.clone());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("big") >= 3);
    // Rivet starts again, and misses that the last one was merged.
    let merged =
        ChangeRequestState { status: ChangeRequestStatus::Merged, updated_at_ms: NOW.get(), ..first[19].clone() };
    *s.forge.open.borrow_mut() = Ok(first[..19].to_vec());
    *s.forge.became.borrow_mut() = vec![merged];
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    let status = s.store.change_request(&repo("big"), 20).unwrap().unwrap().status;
    assert_eq!(status, ChangeRequestStatus::Merged);
}

/// A question is about one: it does not lead to more of them.
#[test]
fn what_is_still_open_is_asked_about_once() {
    let mut s = Setup::new("once", |_| Ok(()));
    s.by_hand();
    for id in ["d1", "d2", "d3"] {
        s.arrives(id, "a");
        s.until(HOUR, |s| s.is_done(id));
    }
    *s.forge.became.borrow_mut() = s.store.open_change_requests(&repo("a")).unwrap();
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.forge.times("(one)"), 3);
}

/// One that Rivet knows was missed, however long ago.
#[test]
fn a_push_missed_in_a_long_outage_goes_before_a_first_run() {
    let mut s = Setup::new("known-old", |_| Ok(()));
    s.by_hand();
    s.arrives("d1", "small");
    s.until(HOUR, |s| s.is_done("d1"));
    s.arrives("d2", "big"); // so its list comes first
    s.until(HOUR, |s| s.is_done("d2"));
    let pushed = s.remote.commit(&[("a.rs", "fn a() {}\nfn b() {}\n")], "b");
    let known = s.store.change_request(&repo("small"), 1).unwrap().unwrap();
    let missed = ChangeRequestState { head_sha: pushed.clone(), updated_at_ms: known.updated_at_ms + 1000, ..known };
    passes(HOUR * 24 * 30);
    let day_ago = NOW.get() - 24 * 3_600_000;
    let first = (11..=70).map(|n| open_change("big", n, &s.head, day_ago));
    *s.forge.open.borrow_mut() = Ok(first.chain([missed]).collect());
    plan_catch_up(&s.store, &s.cfg).unwrap();
    let took = s.until(HOUR, |s| s.store.passport(&repo("small"), 1, &pushed).unwrap().is_some());
    assert!(took < MINUTE * 2, "{took:?}");
}

/// Each question is a request, and an installation has only so many.
#[test]
fn a_start_asks_about_so_many_and_no_more() {
    let mut s = Setup::new("many-gone", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    for n in 1..=310 {
        s.store.apply_change_request(&open_change("a", n, &s.head, 1), None, 0).unwrap();
    }
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR * 24, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.forge.times("(one)"), 300);
    // An older Rivet would take a question under the old name for a whole list.
    let sql = "SELECT COUNT(*) FROM events WHERE kind = 'rivet.catch_up_ask'";
    assert_eq!(s.store.connection().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap(), 300);
}

/// The numbers that Rivet planned to ask about, answered or not.
fn planned(s: &Setup) -> Vec<String> {
    let sql = "SELECT payload FROM events WHERE kind = 'rivet.catch_up_ask'";
    let db = s.store.connection();
    let mut all = db.prepare(sql).unwrap();
    let all = all.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap();
    all.map(|p| String::from_utf8(p.unwrap()).unwrap()).collect()
}

/// With more open ones than a start asks about, each has its turn.
#[test]
fn a_start_begins_somewhere_else_than_the_last() {
    let mut s = Setup::new("many-open", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    for n in 1..=310 {
        s.store.apply_change_request(&open_change("a", n, &s.head, 1), None, 0).unwrap();
    }
    let mut seen = std::collections::HashSet::new();
    for start in 1..=2 {
        plan_catch_up(&s.store, &s.cfg).unwrap();
        s.until(HOUR, |s| s.forge.times("(open)") == start);
        let now = planned(&s);
        assert_eq!(now.len(), 300);
        seen.extend(now);
        s.store.connection().execute("DELETE FROM events", []).unwrap();
    }
    assert_eq!(seen.len(), 310);
}

/// All repositories of an installation share its requests.
#[test]
fn all_repositories_share_what_a_start_asks_about() {
    let mut s = Setup::new("many-open-everywhere", |_| Ok(()));
    s.by_hand();
    for name in ["r1", "r2", "r3", "r4", "r5"] {
        s.store.note_repository(&repo(name), 1, 1).unwrap();
        for n in 1..=310 {
            s.store.apply_change_request(&open_change(name, n, &s.head, 1), None, 0).unwrap();
        }
    }
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 5);
    assert_eq!(planned(&s).len(), 1000);
}

/// With more repositories than that is enough for, each has its turn too.
#[test]
fn a_start_begins_with_another_repository_than_the_last() {
    let mut s = Setup::new("many-repositories", |_| Ok(()));
    s.by_hand();
    let names = ["r1", "r2", "r3", "r4", "r5"];
    for name in names {
        s.store.note_repository(&repo(name), 1, 1).unwrap();
        for n in 1..=310 {
            s.store.apply_change_request(&open_change(name, n, &s.head, 1), None, 0).unwrap();
        }
    }
    let mut seen = std::collections::HashSet::new();
    for start in 1..=5 {
        s.cfg.shift = Default::default(); // as of a new process
        plan_catch_up(&s.store, &s.cfg).unwrap();
        s.until(HOUR, |s| s.forge.times("(open)") == start * 5);
        seen.extend(planned(&s));
        s.store.connection().execute("DELETE FROM events", []).unwrap();
        passes(Duration::from_secs(1));
    }
    assert_eq!(seen.len(), 5 * 310);
}

/// GitHub no longer knows it, or no longer tells the App.
#[test]
fn what_github_does_not_know_is_not_stored() {
    let mut s = Setup::new("unknown", |_| Err(status(404, None)));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    *s.forge.open.borrow_mut() = Ok(vec![open_change("a", 5, &s.head, NOW.get())]);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    *s.forge.open.borrow_mut() = Ok(vec![]);
    s.until(HOUR * 5, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.store.change_request(&repo("a"), 5).unwrap(), None);
    assert_eq!(s.store.queue_counts().unwrap().dead, 0);
}

/// A name can go to another repository while a change request waits.
#[test]
fn what_waited_does_not_go_to_the_next_owner_of_the_name() {
    let mut s = Setup::new("x-taken", |_| Ok(()));
    s.by_hand();
    let seen = |id| rivet_store::SeenRepository { repo: repo("a"), provider_id: id, installation_id: Some(1) };
    s.store.recognize(&seen(1), 1).unwrap();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    let secret = ChangeRequestState { title: "of the old one".into(), ..open_change("a", 5, &s.head, NOW.get()) };
    *s.forge.open.borrow_mut() = Ok(vec![secret]);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    s.store.recognize(&seen(2), 60).unwrap();
    *s.forge.open.borrow_mut() = Ok(vec![]); // the new one's
    s.store.note_repository(&repo("a"), 1, 60).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.store.change_request(&repo("a"), 5).unwrap(), None);
}

/// What GitHub says counts by the id in it.
#[test]
fn only_answers_about_the_repository_itself_are_stored() {
    let mut s = Setup::new("x-unnoticed", |_| Ok(()));
    s.by_hand();
    let seen = rivet_store::SeenRepository { repo: repo("a"), provider_id: 1, installation_id: Some(1) };
    s.store.recognize(&seen, 1).unwrap();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    for n in [1, 2] {
        s.store.apply_change_request(&open_change("a", n, &s.head, 1), None, 0).unwrap();
    }
    let before = s.store.open_change_requests(&repo("a")).unwrap();
    let now = NOW.get();
    let new = |n| ChangeRequestState { title: "of the new one".into(), ..open_change("a", n, &s.head, now) };
    let closed = ChangeRequestState { status: ChangeRequestStatus::Closed, ..new(1) };
    let (listed, became) = (vec![new(2), new(3)], vec![closed, new(2)]);

    // The list is another's, and then one that says nothing of its own.
    for (list, asked) in [(listed.clone(), 0), (vec![], 2)] {
        s.forge.owner.set(2);
        *s.forge.open.borrow_mut() = Ok(list);
        *s.forge.became.borrow_mut() = became.clone();
        s.forge.asked.lock().unwrap().clear();
        plan_catch_up(&s.store, &s.cfg).unwrap();
        s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
        assert_eq!((s.forge.times("(open)"), s.forge.times("(one)"), s.forge.times("a")), (1, asked, 0));
        assert_eq!(s.store.open_change_requests(&repo("a")).unwrap(), before);
    }

    // The same for what was found and waits.
    s.forge.owner.set(1);
    *s.forge.open.borrow_mut() = Ok(listed);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.forge.asked.lock().unwrap().clear();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    s.forge.owner.set(2);
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.store.open_change_requests(&repo("a")).unwrap(), before);
    assert_eq!((s.forge.times("a"), s.store.queue_counts().unwrap().dead), (0, 0));

    // The same answers, of the one that is meant.
    s.forge.owner.set(1);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    let open = s.store.open_change_requests(&repo("a")).unwrap();
    assert_eq!(open.iter().map(|c| c.number).collect::<Vec<_>>(), [2, 3]);
}

/// A webhook that comes before the answer, and is newer, stays. The log says so.
#[test]
fn an_answer_older_than_what_is_stored_changes_nothing() {
    let mut s = Setup::new("x-older", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    for (n, stored, closed) in [(1, 9000, 5000), (2, 5000, 9000)] {
        s.store.apply_change_request(&open_change("a", n, &s.head, stored), None, 0).unwrap();
        let closed = open_change("a", n, &s.head, closed);
        s.forge.became.borrow_mut().push(ChangeRequestState { status: ChangeRequestStatus::Closed, ..closed });
    }
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    let sql = "SELECT outcome FROM events WHERE kind = 'rivet.catch_up_ask' ORDER BY outcome";
    let mut said = s.store.connection().prepare(sql).unwrap();
    let said: Vec<String> = said.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert_eq!(said, ["#1 is closed, but something newer is stored", "#2 is closed"]);
    let open = s.store.open_change_requests(&repo("a")).unwrap();
    assert_eq!(open.iter().map(|c| c.number).collect::<Vec<_>>(), [1]);
}

/// GitHub answered, so the repository has no long wait left.
#[test]
fn an_answer_about_what_was_found_ends_the_waits() {
    let mut s = Setup::new("x-waits", |_| Err(status(502, None)));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    let c = open_change("a", 500, &s.head, NOW.get());
    *s.forge.open.borrow_mut() = Ok(vec![c.clone()]);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("a") >= 6);
    *s.forge.became.borrow_mut() =
        vec![ChangeRequestState { status: ChangeRequestStatus::Merged, updated_at_ms: NOW.get(), ..c }];
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    let n = s.forge.times("a");
    s.arrives("d1", "a");
    s.until(HOUR, |s| s.forge.times("a") > n);
    let took = s.until(HOUR, |s| s.forge.times("a") > n + 1);
    assert!(took < Duration::from_secs(15), "{took:?}");
}

/// Rivet can be started again while its questions wait.
#[test]
fn a_second_start_plans_no_question_twice() {
    let mut s = Setup::new("x-twice", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    for n in 1..=20 {
        s.store.apply_change_request(&open_change("a", n, &s.head, 1), None, 0).unwrap();
    }
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    s.forge.open_takes.set(Duration::ZERO);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    // The second list is due before the questions are through.
    s.store
        .connection()
        .execute("UPDATE events SET available_at_ms = 0 WHERE seq = (SELECT MAX(seq) FROM events)", [])
        .unwrap();
    s.store
        .connection()
        .execute("UPDATE events SET available_at_ms = ?1 WHERE kind = 'rivet.catch_up_ask'", [NOW.get() + 60_000])
        .unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!((s.forge.times("(open)"), s.forge.times("(one)")), (2, 20));
}

/// GitHub may be away just when it is asked again: no answer is no yes.
#[test]
fn what_was_found_waits_for_an_answer() {
    let mut s = Setup::new("g-away", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    let found = open_change("a", 5, &s.head, NOW.get());
    *s.forge.open.borrow_mut() = Ok(vec![found.clone()]);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    s.forge.away.set(Some(Outage { seconds: None, whose: Whose::Everyone }));
    let merged = ChangeRequestState { status: ChangeRequestStatus::Merged, ..found };
    *s.forge.became.borrow_mut() = vec![merged];
    s.until(HOUR, |_| false);
    assert_eq!(s.store.change_request(&repo("a"), 5).unwrap(), None);
    s.forge.away.set(None);
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.store.change_request(&repo("a"), 5).unwrap().unwrap().status, ChangeRequestStatus::Merged);
}

/// The App can leave between the list and the work on what was on it.
#[test]
fn what_was_found_is_left_when_the_app_leaves() {
    let mut s = Setup::new("g-left", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    *s.forge.open.borrow_mut() = Ok(vec![open_change("a", 5, &s.head, NOW.get())]);
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.forge.times("(open)") == 1);
    let gone = InstallationChange { installation_id: 1, added: vec![], removed: vec![repo("a")], uninstalled: false };
    s.store.apply_installation(&gone, i64::MAX).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.store.change_request(&repo("a"), 5).unwrap(), None);
    assert_eq!((s.forge.times("(one)"), s.forge.times("a")), (0, 0));
}

/// Closed within the second of the last that Rivet heard.
#[test]
fn what_was_found_is_closed_within_the_second() {
    let mut s = Setup::new("g-second", |_| Ok(()));
    s.by_hand();
    s.store.note_repository(&repo("a"), 1, 1).unwrap();
    let t = NOW.get();
    let known = open_change("a", 5, &s.head, t);
    s.store.apply_change_request(&known, Some(1), 7).unwrap();
    *s.forge.open.borrow_mut() = Ok(vec![known.clone()]); // has no passport
    *s.forge.became.borrow_mut() = vec![ChangeRequestState { status: ChangeRequestStatus::Closed, ..known }];
    plan_catch_up(&s.store, &s.cfg).unwrap();
    s.until(HOUR, |s| s.store.queue_counts().unwrap().pending == 0);
    assert_eq!(s.store.change_request(&repo("a"), 5).unwrap().unwrap().status, ChangeRequestStatus::Closed);
}
