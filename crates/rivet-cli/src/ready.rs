//! Whether Rivet does its work, not only whether it answers: `/readyz`, and
//! the numbers behind it in `rivet status`.
//!
//! `/healthz` decides whether Fly sends deliveries here, so it must not fail
//! for anything that a delivery can still be stored in spite of. This one
//! is for people and for the deploy: it says in a few fixed words what is
//! wrong, and no more, since anyone can ask.

use rivet_index::disk::free_bytes;
use rivet_store::{QueueCounts, Store, StoreError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// When something counts as wrong.
#[derive(Debug, Clone)]
pub struct ReadyLimits {
    /// The worker showed no sign of life for this long. One event and what
    /// GitHub takes to answer for it stay well under this.
    pub stalled: Duration,
    /// An event could have been worked on for this long. Longer than the
    /// longest rate limit.
    pub queue_old: Duration,
    /// Free space on the database's volume: the largest delivery takes its
    /// size twice, once in the write-ahead log.
    pub least_free_bytes: u64,
    /// How long an answer is given again without looking.
    pub keep: Duration,
}

impl Default for ReadyLimits {
    fn default() -> Self {
        ReadyLimits {
            stalled: Duration::from_secs(10 * 60),
            queue_old: Duration::from_secs(2 * 60 * 60),
            least_free_bytes: 64 * 1024 * 1024,
            keep: Duration::from_secs(5),
        }
    }
}

/// The file whose time says when the worker last showed a sign of life.
pub fn beat_file(db: &Path) -> PathBuf {
    let mut path = db.as_os_str().to_owned();
    path.push(".worker.beat");
    path.into()
}

/// Gives a sign of life. Needs no disk space once the file is there.
pub(crate) fn beat(file: &Path) {
    let set = std::fs::File::options().create(true).append(true).open(file);
    if let Err(e) = set.and_then(|f| f.set_modified(SystemTime::now())) {
        tracing::warn!(error = %e, "cannot note that the worker is alive");
    }
}

/// How long ago the worker gave its last sign of life. `None` if it never
/// did.
fn beat_age(db: &Path) -> Option<Duration> {
    let at = std::fs::metadata(beat_file(db)).and_then(|m| m.modified()).ok()?;
    Some(at.elapsed().unwrap_or_default()) // in the future after a change of the clock
}

fn free_near(db: &Path) -> std::io::Result<u64> {
    free_bytes(db.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))
}

/// What keeps Rivet from doing its work, in words for anyone. The first that
/// is found: a full disk stops the rest too.
fn wrong(store: &Store, db: &Path, limits: &ReadyLimits) -> Option<&'static str> {
    // A write that fits in space the database already has works on a full
    // volume, so the free space counts as well.
    let full = free_near(db).is_ok_and(|free| free < limits.least_free_bytes);
    let written = store.probe_write();
    match &written {
        Err(e) if e.is_full() => return Some("disk full"),
        _ if full => return Some("disk full"),
        Err(_) => return Some("database failing"),
        Ok(()) => {}
    }
    if beat_age(db).is_none_or(|age| age > limits.stalled) {
        return Some("worker stalled");
    }
    match store.queue_age(rivet_store::now_ms()) {
        Err(_) => Some("database failing"),
        Ok(age) => age.due_ms.is_some_and(|ms| ms > crate::holds::ms(limits.queue_old)).then_some("queue old"),
    }
}

/// Answers whether Rivet is ready, looking at most once in a while.
#[derive(Debug)]
pub struct Readiness {
    db: PathBuf,
    limits: ReadyLimits,
    last: Option<(Instant, Option<&'static str>)>,
}

impl Readiness {
    /// For the database at `db`.
    pub fn new(db: &Path, limits: ReadyLimits) -> Readiness {
        Readiness { db: db.to_path_buf(), limits, last: None }
    }

    /// `None` when ready, or what is wrong.
    pub fn check(&mut self, store: &Store) -> Option<&'static str> {
        if let Some((_, wrong)) = self.last.filter(|(at, _)| at.elapsed() < self.limits.keep) {
            return wrong;
        }
        let now = wrong(store, &self.db, &self.limits);
        if now != self.last.and_then(|(_, before)| before) {
            match now {
                Some(what) => tracing::warn!(what, "not ready"),
                None => tracing::info!("ready again"),
            }
        }
        self.last = Some((Instant::now(), now));
        now
    }
}

/// What `rivet status` prints.
#[derive(Debug, serde::Serialize)]
pub struct Status {
    /// Events by state.
    #[serde(flatten)]
    pub events: QueueCounts,
    /// Seconds since the oldest waiting event arrived.
    pub oldest_pending_s: Option<i64>,
    /// Seconds since the longest that one could have been worked on. The
    /// others wait for a time of their own: a retry, or a repository that
    /// GitHub fails for.
    pub oldest_due_s: Option<i64>,
    /// Seconds since the worker gave its last sign of life.
    pub worker_beat_s: Option<u64>,
    /// Free space on the database's volume.
    pub free_disk_mb: Option<u64>,
}

/// Reads the numbers for the database at `db`.
pub fn status(store: &Store, db: &Path) -> Result<Status, StoreError> {
    let age = store.queue_age(rivet_store::now_ms())?;
    Ok(Status {
        events: store.queue_counts()?,
        oldest_pending_s: age.pending_ms.map(|ms| ms / 1000),
        oldest_due_s: age.due_ms.map(|ms| ms / 1000),
        worker_beat_s: beat_age(db).map(|age| age.as_secs()),
        free_disk_mb: free_near(db).ok().map(|bytes| bytes / (1024 * 1024)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rivet_core::Provider;
    use rivet_store::{NewEvent, now_ms};

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let dir = std::env::temp_dir().join(format!("rivet-ready-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
        fn db(&self) -> PathBuf {
            self.0.join("r.db")
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn event(store: &Store, id: &str, received_at_ms: i64) {
        let ev = NewEvent { provider: Provider::Github, delivery_id: id, kind: "ping", payload: b"{}", received_at_ms };
        store.append_event(&ev).unwrap();
    }

    /// Looks again each time.
    fn now(store: &Store, d: &Dir, change: impl Fn(&mut ReadyLimits)) -> Option<&'static str> {
        let mut limits = ReadyLimits { keep: Duration::ZERO, ..Default::default() };
        change(&mut limits);
        Readiness::new(&d.db(), limits).check(store)
    }

    #[test]
    fn each_thing_that_is_wrong_has_its_words() {
        let d = Dir::new("words");
        let store = Store::open(&d.db()).unwrap();
        assert_eq!(now(&store, &d, |_| {}), Some("worker stalled"), "it never was alive");
        beat(&beat_file(&d.db()));
        assert_eq!(now(&store, &d, |_| {}), None);
        let set = |ago: u64| {
            let f = std::fs::File::options().append(true).open(beat_file(&d.db())).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(ago)).unwrap();
        };
        set(9 * 60);
        assert_eq!(now(&store, &d, |_| {}), None);
        set(11 * 60);
        assert_eq!(now(&store, &d, |_| {}), Some("worker stalled"));
        beat(&beat_file(&d.db()));

        event(&store, "new", now_ms() - 119 * 60_000);
        assert_eq!(now(&store, &d, |_| {}), None);
        event(&store, "old", now_ms() - 121 * 60_000);
        assert_eq!(now(&store, &d, |_| {}), Some("queue old"));

        assert_eq!(now(&store, &d, |l| l.least_free_bytes = u64::MAX), Some("disk full"), "the first cause");
        store.connection().execute_batch("PRAGMA query_only = 1").unwrap();
        assert_eq!(now(&store, &d, |_| {}), Some("database failing"));
    }

    /// An event that waits for its own time says nothing about the worker.
    #[test]
    fn only_events_that_are_due_make_the_queue_old() {
        let d = Dir::new("due");
        let mut store = Store::open(&d.db()).unwrap();
        beat(&beat_file(&d.db()));
        event(&store, "held", now_ms() - 20 * 3_600_000);
        let lease = store.claim_next(now_ms(), 1000, Default::default()).unwrap().unwrap().lease;
        store.put_back(lease, "GitHub fails for it", now_ms() + 60_000).unwrap();
        assert_eq!(now(&store, &d, |_| {}), None);
        let s = status(&store, &d.db()).unwrap();
        assert_eq!((s.events.pending, s.oldest_due_s), (1, None));
        assert!(s.oldest_pending_s.is_some_and(|s| s >= 20 * 3600));
        assert!(s.worker_beat_s.is_some_and(|s| s < 60) && s.free_disk_mb.is_some_and(|mb| mb > 0));
        // Its time came a moment ago: it did not wait 20 hours for the worker.
        store.connection().execute("UPDATE events SET available_at_ms = ?1", [now_ms() - 5_000]).unwrap();
        assert_eq!(now(&store, &d, |_| {}), None);
        assert!(status(&store, &d.db()).unwrap().oldest_due_s.is_some_and(|s| (5..60).contains(&s)));
    }

    #[test]
    fn a_flood_of_questions_costs_one_look() {
        let d = Dir::new("flood");
        let store = Store::open(&d.db()).unwrap();
        beat(&beat_file(&d.db()));
        let looks = || -> i64 { store.connection().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap() };
        let mut r = Readiness::new(&d.db(), ReadyLimits { keep: Duration::from_secs(3600), ..Default::default() });
        for _ in 0..1000 {
            assert_eq!(r.check(&store), None);
        }
        assert_eq!(looks(), 1);
        let mut r = Readiness::new(&d.db(), ReadyLimits { keep: Duration::ZERO, ..Default::default() });
        assert!((0..3).all(|_| r.check(&store).is_none()));
        assert_eq!(looks(), 4, "each look is a write");
    }
}
