//! GitHub sends an event once. So the one that says that an installation is
//! no longer suspended can be lost, and Rivet has to find out by itself. A
//! stand-in for GitHub's API says how things really are.

use rivet_cli::worker::{GithubForge, Turn, WorkerConfig, plan_catch_up, turn};
use rivet_core::event::InstallationChange;
use rivet_core::repo::{Provider, RepoKey};
use rivet_github::app::{AppClient, AppConfig, env};
use rivet_index::git::testrepo::TestRepo;
use rivet_store::{CATCH_UP, NewEvent, Store};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

thread_local! {
    /// The time, which only the tests move.
    static NOW: Cell<i64> = const { Cell::new(1_797_156_000_000) };
}

fn passes(time: Duration) {
    NOW.set(NOW.get() + i64::try_from(time.as_millis()).unwrap());
}

/// How things really are at GitHub, and what it was asked.
#[derive(Default)]
struct Truth {
    /// The installations there are, and whether each is suspended.
    suspended: HashMap<u64, bool>,
    /// Repositories that no installation has selected.
    left_out: Vec<String>,
    /// The status of every answer, when it has only one.
    only: Option<(u16, &'static str)>,
    /// The open pull requests of every repository.
    open: Vec<Value>,
    /// Installation and repository of each question for access.
    asked: Vec<(u64, String)>,
    /// The check runs published, by repository.
    published: Vec<String>,
}

impl Truth {
    fn answer(&mut self, method: &str, url: &str, auth: &str, body: &Value) -> (u16, Value) {
        let no = |status: u16, message: &str| (status, json!({ "message": message }));
        let path: Vec<&str> = url.split('?').next().unwrap().trim_matches('/').split('/').collect();
        if let ["app", "installations", id, "access_tokens"] = path[..] {
            let (id, name) = (id.parse().unwrap(), body["repositories"][0].as_str().unwrap().to_string());
            self.asked.push((id, name.clone()));
            return match (self.only, self.suspended.get(&id)) {
                (Some((status, message)), _) => no(status, message),
                (_, None) => no(404, "Not Found"),
                (_, Some(true)) => no(403, "This installation has been suspended"),
                _ if self.left_out.contains(&name) => {
                    no(422, "There is at least one repository that does not exist or is not accessible")
                }
                _ => (201, json!({ "token": format!("ghs_{id}"), "expires_at": "2999-01-01T00:00:00Z" })),
            };
        }
        if let Some((status, message)) = self.only {
            return no(status, message);
        }
        if path == ["app"] {
            return (200, json!({ "id": 1 }));
        }
        let ["repos", _, name, what, ref rest @ ..] = path[..] else { panic!("{method} {url}") };
        // A token that was given out earlier is of no use then either.
        let id = auth.strip_prefix("Bearer ghs_").unwrap().parse().unwrap();
        if self.suspended.get(&id) != Some(&false) {
            return no(403, "This installation has been suspended");
        }
        match (method, what, rest) {
            ("GET", "pulls", []) => (200, self.open.clone().into()),
            ("GET", "pulls", [number]) => {
                let one = self.open.iter().find(|p| p["number"].as_u64() == number.parse().ok());
                one.map_or_else(|| no(404, "Not Found"), |one| (200, one.clone()))
            }
            ("POST", "check-runs", []) => {
                self.published.push(name.to_string());
                (201, json!({ "id": 77 }))
            }
            _ => panic!("{method} {url}"),
        }
    }
}

fn stand_in(truth: Arc<Mutex<Truth>>) -> String {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            req.as_reader().read_to_string(&mut body).unwrap();
            let auth = req.headers().iter().find(|h| h.field.equiv("Authorization")).unwrap().value.to_string();
            let body = serde_json::from_str(&body).unwrap_or_default();
            let (status, text) = truth.lock().unwrap().answer(req.method().as_str(), req.url(), &auth, &body);
            let _ = req.respond(tiny_http::Response::from_string(text.to_string()).with_status_code(status));
        }
    });
    base
}

struct World {
    store: Store,
    forge: GithubForge,
    cfg: WorkerConfig,
    truth: Arc<Mutex<Truth>>,
    remote: TestRepo,
    head: String,
    dir: PathBuf,
    sent: u64,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl World {
    /// Installation 4 has these repositories.
    fn new(tag: &str, names: &[&str]) -> World {
        let remote = TestRepo::new(tag);
        let head = remote.commit(&[("a.rs", "fn a() {}\n")], "a");
        let dir = std::env::temp_dir().join(format!("rivet-paused-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("key.pem");
        let made = std::process::Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
            .arg(&key)
            .output();
        assert!(made.unwrap().status.success(), "openssl genpkey failed");
        let truth = Arc::new(Mutex::new(Truth { suspended: [(4, false)].into(), ..Truth::default() }));
        let api = stand_in(truth.clone());
        let config = AppConfig::from_lookup(|k| match k {
            env::CLIENT_ID => Some("Iv1.test".into()),
            env::PRIVATE_KEY_FILE => Some(key.display().to_string()),
            env::API_BASE => Some(api.clone()),
            _ => None,
        });
        let client = AppClient::new(config.unwrap(), false).unwrap();
        // Nothing is fetched from there: what is needed is in the mirrors.
        let forge = GithubForge { client, git_base: "https://git.invalid".into(), publish: true };
        let mut cfg = WorkerConfig::new(dir.join("repos"));
        cfg.clock = || NOW.get();
        let store = Store::open(&dir.join("r.db")).unwrap();
        let mut w = World { store, forge, cfg, truth, remote, head, dir, sent: 0 };
        for name in names {
            let from = w.remote.path().display().to_string();
            w.cfg.mirrors().fetch(&repo(name), &from, &[&w.head], None).unwrap();
        }
        w.installation(4, "created", names);
        w
    }

    fn truth(&self) -> std::sync::MutexGuard<'_, Truth> {
        self.truth.lock().unwrap()
    }

    /// Stores a delivery that arrives now.
    fn arrives(&mut self, kind: &str, installation: u64, mut body: Value) -> String {
        self.sent += 1;
        let id = format!("d{}", self.sent);
        body["installation"] = json!({ "id": installation });
        let payload = serde_json::to_vec(&body).unwrap();
        let provider = Provider::Github;
        let ev = NewEvent { provider, delivery_id: &id, kind, payload: &payload, received_at_ms: NOW.get() };
        self.store.append_event(&ev).unwrap();
        id
    }

    fn installation(&mut self, id: u64, action: &str, names: &[&str]) {
        let all: Vec<Value> = names.iter().map(|n| json!({ "full_name": format!("roma/{n}") })).collect();
        self.arrives("installation", id, json!({ "action": action, "repositories": all }));
        self.goes_on(Duration::from_secs(1));
    }

    /// Suspends installation 4, and says so.
    fn suspend(&mut self, names: &[&str]) {
        self.truth().suspended.insert(4, true);
        self.installation(4, "suspend", names);
        names.iter().for_each(|name| assert_eq!(self.reads(name), None));
        passes(HOUR);
    }

    /// A pull request is opened: number and repository.
    fn opens(&mut self, number: u64, name: &str) -> String {
        let body = json!({ "action": "opened", "repository": { "full_name": format!("roma/{name}") },
            "pull_request": self.pull(number) });
        self.arrives("pull_request", 4, body)
    }

    fn pull(&self, number: u64) -> Value {
        json!({ "number": number, "title": "t", "state": "open", "updated_at": "2026-12-13T10:00:00Z",
            "base": { "ref": "main", "sha": self.head }, "head": { "ref": "f", "sha": self.head } })
    }

    /// Lets the worker do what it does for so long.
    fn goes_on(&mut self, time: Duration) {
        let end = NOW.get() + i64::try_from(time.as_millis()).unwrap();
        while NOW.get() < end {
            match turn(&mut self.store, &self.forge, &self.cfg).unwrap() {
                Turn::Worked => passes(Duration::from_millis(1)),
                Turn::Idle => passes(Duration::from_secs(1)),
                Turn::Wait(time) => passes(time),
                Turn::Stop => panic!("nobody asked"),
            }
        }
    }

    /// Rivet starts anew, with nothing in its memory, and looks around.
    fn starts(&mut self) -> usize {
        self.cfg.shift = Arc::default();
        let planned = plan_catch_up(&self.store, &self.cfg).unwrap();
        self.goes_on(MINUTE * 3);
        planned
    }

    /// The installation that Rivet reads it with.
    fn reads(&self, name: &str) -> Option<u64> {
        self.store.installation_for(&repo(name)).unwrap()
    }

    fn state(&self, id: &str) -> String {
        let sql = "SELECT state FROM events WHERE delivery_id = ?1";
        self.store.connection().query_row(sql, [id], |r| r.get(0)).unwrap()
    }

    fn attempts(&self, id: &str) -> u32 {
        let sql = "SELECT attempts FROM events WHERE delivery_id = ?1";
        self.store.connection().query_row(sql, [id], |r| r.get(0)).unwrap()
    }

    /// Another installation, paused by an event with this number.
    fn paused(&self, id: u64, names: &[String], seq: i64) {
        let removed = names.iter().map(|n| repo(n)).collect();
        let change = InstallationChange { installation_id: id, added: vec![], removed, uninstalled: true };
        self.store.apply_installation(&change, seq).unwrap();
    }

    /// How often GitHub was asked for access since the last time.
    fn asked(&self) -> usize {
        std::mem::take(&mut self.truth().asked).len()
    }

    fn published(&self) -> Vec<String> {
        std::mem::take(&mut self.truth().published)
    }
}

fn repo(name: &str) -> RepoKey {
    RepoKey::parse(&format!("github:roma/{name}")).unwrap()
}

/// The first event after the suspension says that it is over.
#[test]
fn an_event_after_a_lost_unsuspend_brings_the_repository_back() {
    let mut w = World::new("event", &["a", "b"]);
    w.suspend(&["a", "b"]);
    w.truth().suspended.insert(4, false); // and nobody tells Rivet
    let id = w.opens(1, "a");
    w.goes_on(MINUTE);
    assert_eq!((w.state(&id).as_str(), w.reads("a"), w.published()), ("done", Some(4), vec!["a".to_string()]));
}

/// Nothing may happen in a repository for long. A start looks.
#[test]
fn a_start_finds_that_a_suspension_is_over() {
    let mut w = World::new("start", &["a", "b"]);
    w.suspend(&["a", "b"]);
    w.truth().suspended.insert(4, false);
    let missed = w.pull(1);
    w.truth().open = vec![missed];
    assert_eq!(w.starts(), 2);
    assert_eq!((w.reads("a"), w.reads("b")), (Some(4), Some(4)));
    let mut published = w.published();
    published.sort();
    assert_eq!(published, ["a", "b"], "what was opened meanwhile is found too");
}

/// A delivery from before the suspension can come late, or wait for long. It
/// is signed and new to Rivet, but does not say how things are now. Nor does a
/// token from then. One question is enough for all that had arrived.
#[test]
fn a_late_event_from_before_the_suspension_brings_nothing_back() {
    let mut w = World::new("late", &["a", "b"]);
    w.opens(1, "a");
    w.goes_on(MINUTE);
    assert_eq!((w.asked(), w.published().len()), (1, 1), "Rivet has a token now, good for years");
    w.suspend(&["a", "b"]);
    let late: Vec<String> = (2..12).map(|n| w.opens(n, if n % 2 == 0 { "a" } else { "b" })).collect();
    w.goes_on(MINUTE * 10);
    assert_eq!((w.reads("a"), w.reads("b"), w.asked()), (None, None, 1));
    assert!(w.published().is_empty() && late.iter().all(|id| w.state(id) != "done"));
    // That answer is old when something new arrives.
    w.truth().suspended.insert(4, false);
    w.opens(20, "a");
    w.goes_on(MINUTE);
    assert_eq!((w.reads("a"), w.reads("b"), w.asked()), (Some(4), None, 1));
    assert_eq!(w.published(), ["a"]);
}

/// Neither a late event nor a start brings back what was uninstalled, and it
/// costs one question, however many repositories it had.
#[test]
fn what_was_uninstalled_stays_gone() {
    let mut w = World::new("gone", &["a"]);
    let names: Vec<String> = (0..30).map(|i| format!("r{i}")).chain(["a".to_string()]).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    w.installation(4, "created", &names);
    w.truth().suspended.remove(&4);
    w.installation(4, "deleted", &names);
    passes(HOUR);
    w.asked();
    w.opens(1, "a");
    w.goes_on(MINUTE * 10);
    assert_eq!((w.reads("a"), w.asked()), (None, 1));
    assert_eq!((w.starts(), w.asked()), (31, 1));
    assert!(names.iter().all(|n| w.reads(n).is_none()) && w.published().is_empty());
}

/// The same for one repository: that it was selected again can be lost too.
/// What GitHub says of it says nothing about the others.
#[test]
fn a_repository_that_was_taken_away_is_asked_about_by_itself() {
    let mut w = World::new("selected", &["a", "b"]);
    w.truth().left_out = vec!["a".into()];
    let all = ["a", "b"].map(|n| json!({ "full_name": format!("roma/{n}") }));
    w.arrives("installation_repositories", 4, json!({ "action": "removed", "repositories_removed": all }));
    w.goes_on(Duration::from_secs(1));
    assert_eq!((w.reads("a"), w.reads("b")), (None, None));
    w.starts();
    assert_eq!((w.reads("a"), w.reads("b"), w.asked()), (None, Some(4), 2));
    w.opens(1, "a");
    w.opens(2, "a");
    w.goes_on(MINUTE * 10);
    assert_eq!((w.reads("a"), w.asked()), (None, 1), "asked once for both");
    w.truth().left_out.clear();
    w.opens(3, "a");
    w.goes_on(MINUTE);
    assert_eq!(w.reads("a"), Some(4));
}

/// No answer is no yes, and no no either: the event waits for GitHub as any
/// other does. When the trouble is Rivet's own, such as its key, it fails.
#[test]
fn without_an_answer_all_stays_as_it_was_and_is_asked_again() {
    let cases = [(503, "", 0), (403, "API rate limit exceeded", 0), (401, "Bad credentials", 3)];
    for (status, message, attempts) in cases {
        let mut w = World::new(&format!("away{status}"), &["a"]);
        w.suspend(&["a"]);
        w.truth().suspended.insert(4, false);
        w.truth().only = Some((status, message));
        let id = w.opens(1, "a");
        w.goes_on(Duration::from_secs(30));
        assert_eq!((w.reads("a"), w.state(&id).as_str(), w.attempts(&id)), (None, "pending", attempts), "{status}");
        w.starts();
        assert_eq!(w.reads("a"), None, "{status}");
        let (waits, dead) = (w.store.waiting(CATCH_UP).unwrap().len(), w.store.queue_counts().unwrap().dead);
        assert_eq!((waits, dead), if attempts == 0 { (1, 0) } else { (0, 1) }, "{status}: a start leaves none dead");
        w.truth().only = None;
        w.goes_on(MINUTE * 15);
        assert_eq!(w.published(), if attempts == 0 { vec!["a"] } else { vec![] }, "{status}");
        w.starts();
        assert_eq!(w.reads("a"), Some(4), "{status}");
    }
}

/// Its owner can rename a repository while the App is suspended.
#[test]
fn a_repository_can_come_back_under_another_name() {
    let mut w = World::new("renamed", &["a"]);
    let push = |name: &str| {
        json!({ "ref": "refs/heads/x", "before": "0".repeat(40), "after": "a".repeat(40),
            "repository": { "id": 100, "full_name": format!("roma/{name}") } })
    };
    w.arrives("push", 4, push("a"));
    w.goes_on(MINUTE);
    w.suspend(&["a"]);
    w.truth().suspended.insert(4, false);
    w.arrives("push", 4, push("new"));
    w.goes_on(MINUTE);
    assert_eq!((w.reads("new"), w.reads("a")), (Some(4), None));
}

/// It can be suspended again right after GitHub said that it is not.
#[test]
fn a_later_suspension_still_counts() {
    let mut w = World::new("again", &["a"]);
    w.suspend(&["a"]);
    w.truth().suspended.insert(4, false);
    w.opens(1, "a");
    // It is stored while Rivet works on what came before.
    let all = json!({ "action": "suspend", "repositories": [{ "full_name": "roma/a" }] });
    w.arrives("installation", 4, all);
    assert_eq!(turn(&mut w.store, &w.forge, &w.cfg).unwrap(), Turn::Worked);
    assert_eq!(w.reads("a"), Some(4));
    w.truth().suspended.insert(4, true);
    w.goes_on(MINUTE);
    assert_eq!(w.reads("a"), None);
    w.starts();
    assert_eq!((w.reads("a"), w.published().len()), (None, 1));
}

/// Most of what is paused never comes back. A start asks about so many and no
/// more, and one that had hundreds of repositories hides nobody else.
#[test]
fn many_that_are_gone_cost_little_and_hide_nobody() {
    let mut w = World::new("many", &["a"]);
    w.suspend(&["a"]);
    w.truth().suspended.insert(4, false);
    let large: Vec<String> = (0..300).map(|i| format!("large{i}")).collect();
    w.paused(5, &large, 1000);
    assert_eq!((w.starts(), w.reads("a")), (100, Some(4)));
    let asked = std::mem::take(&mut w.truth().asked);
    assert_eq!(asked.iter().filter(|(id, _)| *id == 5).count(), 1, "{asked:?}");
    for id in 100..350 {
        w.paused(id, &[format!("small{id}")], 2000);
    }
    assert_eq!((w.starts(), w.asked()), (101, 100), "and for `a`, which it can read, it has a token");
}
