//! A snapshot of the volume is only worth something if Rivet can go on from
//! it. Fly takes one while Rivet writes: what is on the disk at that moment,
//! the database and its write-ahead log as they are.

use rivet_core::repo::Provider;
use rivet_store::{NewEvent, RetryPolicy, Store, now_ms};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("rivet-restore-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn append(store: &Store, i: u64) {
    let body = format!("{{\"n\":{i},\"fill\":\"{}\"}}", "x".repeat(usize::try_from(i * 37 % 9000).unwrap()));
    let id = format!("d{i}");
    let ev = NewEvent {
        provider: Provider::Github,
        delivery_id: &id,
        kind: "ping",
        payload: body.as_bytes(),
        received_at_ms: now_ms(),
    };
    store.append_event(&ev).unwrap();
}

/// `rivet verify-db`: whether it is well, what it prints, and its errors.
fn verify_db(db: &Path) -> (bool, serde_json::Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rivet")).args(["verify-db", "--db"]).arg(db).output().unwrap();
    let said = serde_json::from_slice(&out.stdout).unwrap_or_default();
    (out.status.success(), said, String::from_utf8(out.stderr).unwrap())
}

fn wal(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", db.display()))
}

/// What a snapshot of the volume holds: both files at one moment. While this
/// has the write lock, nobody changes the log.
fn snapshot(from: &Path, to: &Path) {
    let c = rusqlite::Connection::open(from).unwrap();
    c.busy_timeout(Duration::from_secs(20)).unwrap();
    c.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::fs::copy(from, to).unwrap();
    std::fs::copy(wal(from), wal(to)).unwrap();
    c.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn rivet_goes_on_from_a_snapshot_taken_while_it_writes() {
    let dir = Dir::new("live");
    let db = dir.0.join("rivet.db");
    drop(Store::open(&db).unwrap());
    let (stored, stop) = (AtomicU64::new(0), AtomicBool::new(false));
    std::thread::scope(|s| {
        s.spawn(|| {
            let store = Store::open(&db).unwrap();
            for i in 1.. {
                append(&store, i);
                stored.store(i, Ordering::SeqCst);
                if stop.load(Ordering::SeqCst) {
                    break;
                }
            }
        });
        s.spawn(|| {
            let mut worker = Store::open(&db).unwrap();
            while !stop.load(Ordering::SeqCst) {
                if let Some(ev) = worker.claim_next(now_ms(), 60_000, RetryPolicy::default()).unwrap() {
                    worker.complete(ev.lease, "ok").unwrap();
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });
        let _end = StopAtTheEnd(&stop); // of a failed test too
        for n in 0..4 {
            let had = loop {
                let had = stored.load(Ordering::SeqCst);
                if had >= n * 25 {
                    break had;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            let copy = dir.0.join(format!("copy{n}.db"));
            snapshot(&db, &copy);
            // A write that was under way: part of a page at the end.
            let mut torn = std::fs::File::options().append(true).open(wal(&copy)).unwrap();
            torn.write_all(&[7; 1500]).unwrap();

            let before = std::fs::read(&copy).unwrap();
            let (well, said, err) = verify_db(&copy);
            assert!(well, "copy {n}: {said} {err}");
            assert_eq!(std::fs::read(&copy).unwrap(), before, "looking at it changes nothing");
            let events = said["events"].as_u64().unwrap();
            assert!(events >= had, "copy {n} has {events} events of {had} that were answered as stored");
            assert_eq!(said["last_seq"].as_u64(), Some(events), "none is missing in between");

            // And Rivet works on it.
            let mut restored = Store::open(&copy).unwrap();
            append(&restored, 1_000_000);
            restored.take_back_leases(0, RetryPolicy::default()).unwrap();
            let mut left = 0;
            while let Some(ev) = restored.claim_next(now_ms(), 60_000, RetryPolicy::default()).unwrap() {
                restored.complete(ev.lease, "ok").unwrap();
                left += 1;
            }
            let counts = restored.queue_counts().unwrap();
            assert!(left > 0 && counts.done == events + 1 && counts.pending == 0, "{counts:?}");
        }
    });
}

struct StopAtTheEnd<'a>(&'a AtomicBool);

impl Drop for StopAtTheEnd<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn a_damaged_database_is_told() {
    let dir = Dir::new("damaged");
    let db = dir.0.join("rivet.db");
    let store = Store::open(&db).unwrap();
    (1..200).for_each(|i| append(&store, i));
    store.connection().execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
    let good = std::fs::read(&db).unwrap();
    assert!(verify_db(&db).0);
    let wrong = |name: &str, bytes: &[u8]| {
        let path = dir.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        let (well, said, err) = verify_db(&path);
        assert!(!well, "{name} passes: {said}");
        format!("{said} {err}")
    };
    wrong("short.db", &good[..good.len() / 2]);
    let mut torn = good.clone();
    let mid = torn.len() / 2 / 4096 * 4096;
    torn[mid..mid + 4096].fill(0);
    wrong("hole.db", &torn);
    wrong("other.db", b"this is no database at all, only some text of a certain length");
    wrong("empty.db", b"");
    // One letter in an index, which reading the events does not show.
    let sql = "SELECT rootpage FROM sqlite_master WHERE name = 'events_ready'";
    let page: u32 = store.connection().query_row(sql, [], |r| r.get(0)).unwrap();
    let page = usize::try_from(page).unwrap();
    let mut index = good.clone();
    let page = &mut index[(page - 1) * 4096..page * 4096];
    let at = page.windows(7).position(|w| w == b"pending").unwrap();
    page[at] = b'P';
    assert!(wrong("index.db", &index).contains("events_ready"));
    // One letter of one body, which SQLite itself has no way to notice.
    let changed = dir.0.join("letter.db");
    std::fs::write(&changed, &good).unwrap();
    let c = rusqlite::Connection::open(&changed).unwrap();
    let body: Vec<u8> = c.query_row("SELECT payload FROM events WHERE seq = 77", [], |r| r.get(0)).unwrap();
    let body = String::from_utf8(body).unwrap().replacen('x', "y", 1).into_bytes();
    c.execute("UPDATE events SET payload = ?1 WHERE seq = 77", [body]).unwrap();
    drop(c);
    let (well, said, _) = verify_db(&changed);
    assert!(!well && said["problems"] == serde_json::json!(["event 77 is not what arrived"]), "{said}");

    let (well, _, err) = verify_db(&dir.0.join("missing.db"));
    assert!(!well && !dir.0.join("missing.db").exists(), "{err}");
    store.connection().execute("INSERT INTO schema_migrations VALUES (999, 0)", []).unwrap();
    let (well, _, err) = verify_db(&db);
    assert!(!well && err.contains("newer than this build"), "{err}");
}
