//! Reviewer tests for PR #7 (rivet-store). Each one covers a key line that
//! a sabotage run showed no existing test catches. Place under
//! `crates/rivet-store/tests/`.

use rivet_core::Provider;
use rivet_core::RepoKey;
use rivet_core::event::{ChangeRequestState, ChangeRequestStatus, InstallationChange};
use rivet_core::passport::{ChangePassport, PASSPORT_SCHEMA, PassportStats};
use rivet_store::{FailOutcome, NewEvent, RetryPolicy, Store};
use std::path::PathBuf;

const POLICY: RetryPolicy = RetryPolicy { max_attempts: 3, base_delay_ms: 100, max_delay_ms: 1_000 };

fn ev<'a>(id: &'a str, body: &'a [u8], received_at_ms: i64) -> NewEvent<'a> {
    NewEvent { provider: Provider::Github, delivery_id: id, kind: "push", payload: body, received_at_ms }
}

fn repo(name: &str) -> RepoKey {
    RepoKey::new(Provider::Github, "o", name).unwrap()
}

fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("rivet-review7-{tag}-{}-{}", std::process::id(), rivet_store::now_ms()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rivet.db");
    (dir, path)
}

// S5: max_attempts is "claims before an event goes dead"; a worker that
// crashes every time must be handed the event exactly that many times.
#[test]
fn crash_loop_hands_out_exactly_max_attempts() {
    let mut store = Store::open_in_memory().unwrap();
    store.append_event(&ev("a", b"{}", 1)).unwrap();
    let mut now = 0;
    let mut claims = 0;
    while store.claim_next(now, 10, POLICY).unwrap().is_some() {
        claims += 1;
        now += 11;
        assert!(claims < 50);
    }
    assert_eq!(claims, POLICY.max_attempts);
}

// S9: a lease holds for its whole length, not just the instant it was taken.
#[test]
fn lease_holds_until_it_runs_out() {
    let mut store = Store::open_in_memory().unwrap();
    store.append_event(&ev("a", b"{}", 1)).unwrap();
    assert!(store.claim_next(0, 1_000, POLICY).unwrap().is_some());
    assert!(store.claim_next(500, 1_000, POLICY).unwrap().is_none(), "lease taken away early");
    assert!(store.claim_next(999, 1_000, POLICY).unwrap().is_none(), "lease taken away early");
    assert!(store.claim_next(1_001, 1_000, POLICY).unwrap().is_some());
}

// S13: the backoff never exceeds max_delay_ms.
#[test]
fn backoff_is_capped() {
    let policy = RetryPolicy { max_attempts: 6, base_delay_ms: 100, max_delay_ms: 300 };
    let mut store = Store::open_in_memory().unwrap();
    store.append_event(&ev("a", b"{}", 1)).unwrap();
    let mut now = 0;
    let mut delays = vec![];
    loop {
        let c = store.claim_next(now, 50, policy).unwrap().expect("ready");
        match store.fail(c.lease, "boom", now, policy).unwrap() {
            FailOutcome::RetryAt(at) => {
                delays.push(at - now);
                now = at;
            }
            FailOutcome::Dead => break,
        }
    }
    assert_eq!(delays, vec![100, 200, 300, 300, 300]);
}

// S16: a requeued dead event gets its full attempts back, so one more
// failure retries instead of going straight back to dead.
#[test]
fn requeue_dead_restores_attempts() {
    let mut store = Store::open_in_memory().unwrap();
    store.append_event(&ev("a", b"{}", 1)).unwrap();
    let mut now = 0;
    loop {
        let c = store.claim_next(now, 50, POLICY).unwrap().unwrap();
        match store.fail(c.lease, "boom", now, POLICY).unwrap() {
            FailOutcome::RetryAt(at) => now = at,
            FailOutcome::Dead => break,
        }
    }
    assert_eq!(store.requeue_dead().unwrap(), 1);
    let c = store.claim_next(now, 50, POLICY).unwrap().unwrap();
    assert_eq!(c.attempts, 1, "requeue must reset attempts");
    assert!(matches!(store.fail(c.lease, "boom", now, POLICY).unwrap(), FailOutcome::RetryAt(_)));
}

// S18, S19: pruning drops only bodies of processed events older than the
// cutoff; a pending body is the only copy of an unprocessed delivery.
#[test]
fn pruning_never_touches_unprocessed_or_recent_bodies() {
    let mut store = Store::open_in_memory().unwrap();
    store.append_event(&ev("old-done", b"{\"a\":1}", 1)).unwrap();
    store.append_event(&ev("new-done", b"{\"b\":1}", 100)).unwrap();
    for _ in 0..2 {
        let c = store.claim_next(0, 10, POLICY).unwrap().unwrap();
        store.complete(c.lease, "ok").unwrap();
    }
    store.append_event(&ev("old-pending", b"{\"c\":1}", 1)).unwrap();
    assert_eq!(store.prune_payloads(5).unwrap(), 1, "only the old processed body goes");
    let c = store.claim_next(0, 10, POLICY).unwrap().unwrap();
    assert_eq!(c.delivery_id, "old-pending");
    assert_eq!(c.payload, b"{\"c\":1}");
}

// S24: an uninstall older than a later "added" does not deactivate it.
#[test]
fn stale_uninstall_does_not_deactivate_a_newer_add() {
    let store = Store::open_in_memory().unwrap();
    let add = InstallationChange { installation_id: 4, added: vec![repo("r")], removed: vec![], uninstalled: false };
    store.apply_installation(&add, 5).unwrap();
    let gone = InstallationChange { installation_id: 4, added: vec![], removed: vec![], uninstalled: true };
    store.apply_installation(&gone, 3).unwrap();
    assert_eq!(store.installation_for(&repo("r")).unwrap(), Some(4));
}

// S25: a repository removed from an installation becomes inactive.
#[test]
fn removed_repository_is_inactive() {
    let store = Store::open_in_memory().unwrap();
    let add = InstallationChange {
        installation_id: 4,
        added: vec![repo("r"), repo("s")],
        removed: vec![],
        uninstalled: false,
    };
    store.apply_installation(&add, 1).unwrap();
    let rm = InstallationChange { installation_id: 4, added: vec![], removed: vec![repo("r")], uninstalled: false };
    store.apply_installation(&rm, 2).unwrap();
    assert_eq!(store.installation_for(&repo("r")).unwrap(), None);
    assert_eq!(store.installation_for(&repo("s")).unwrap(), Some(4));
}

// S26: note_repository fills in an unknown repository but never revives a
// removed one. (An event of another installation: changes.rs.)
#[test]
fn note_repository_only_fills_gaps() {
    let store = Store::open_in_memory().unwrap();
    store.note_repository(&repo("new"), 7, 1).unwrap();
    assert_eq!(store.installation_for(&repo("new")).unwrap(), Some(7));
    let add = InstallationChange { installation_id: 4, added: vec![repo("r")], removed: vec![], uninstalled: false };
    store.apply_installation(&add, 1).unwrap();
    let rm = InstallationChange { installation_id: 4, added: vec![], removed: vec![repo("r")], uninstalled: false };
    store.apply_installation(&rm, 2).unwrap();
    store.note_repository(&repo("r"), 4, 3).unwrap();
    assert_eq!(store.installation_for(&repo("r")).unwrap(), None, "a late event revived a removed repository");
}

fn passport(head: char, title: &str) -> ChangePassport {
    ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: repo("r"),
        number: Some(1),
        base_sha: "b".repeat(40),
        head_sha: head.to_string().repeat(40),
        changed_files: vec![],
        changed_symbols: vec![],
        affected_modules: vec![],
        downstream_consumers: vec![],
        related_changes: vec![],
        constraints: vec![title.into()],
        required_validation: vec![],
        completed_validation: vec![],
        ci_risk: vec![],
        ci_failures: vec![],
        collisions: vec![],
        unknowns: vec![],
        stats: PassportStats::default(),
    }
}

// S28, S29: passports round-trip, a recompute for the same head replaces the
// stored one, and latest_passport returns the most recently computed.
#[test]
fn passports_round_trip_replace_and_latest() {
    let store = Store::open_in_memory().unwrap();
    assert!(store.latest_passport(&repo("r"), 1).unwrap().is_none());
    store.save_passport(&passport('1', "first"), 10).unwrap();
    store.save_passport(&passport('2', "second"), 20).unwrap();
    assert_eq!(store.passport(&repo("r"), 1, &"1".repeat(40)).unwrap().unwrap(), passport('1', "first"));
    assert_eq!(store.latest_passport(&repo("r"), 1).unwrap().unwrap().head_sha, "2".repeat(40));
    store.save_passport(&passport('1', "recomputed"), 30).unwrap();
    assert_eq!(store.passport(&repo("r"), 1, &"1".repeat(40)).unwrap().unwrap().constraints, vec!["recomputed"]);
    assert_eq!(store.latest_passport(&repo("r"), 1).unwrap().unwrap().head_sha, "1".repeat(40));
    assert!(store.passport(&repo("r"), 1, &"9".repeat(40)).unwrap().is_none());
}

// S37: a passport not computed for a change request is refused, not filed
// under some made-up number.
#[test]
fn passport_without_number_is_refused() {
    let store = Store::open_in_memory().unwrap();
    let mut p = passport('1', "x");
    p.number = None;
    assert!(store.save_passport(&p, 1).is_err());
    assert!(store.latest_passport(&repo("r"), 0).unwrap().is_none());
}

// S22: an update that carries no installation id keeps the stored one.
// Not readable through the API, so read the file directly.
#[test]
fn change_request_keeps_known_installation() {
    let (dir, path) = temp_db("inst");
    let store = Store::open(&path).unwrap();
    let mut s = ChangeRequestState {
        repo: repo("r"),
        number: 1,
        title: "t".into(),
        status: ChangeRequestStatus::Open,
        draft: false,
        base_ref: "main".into(),
        base_sha: "b".repeat(40),
        head_ref: "f".into(),
        head_sha: "1".repeat(40),
        updated_at_ms: 100,
    };
    store.apply_change_request(&s, Some(9), 1).unwrap();
    s.updated_at_ms = 200;
    store.apply_change_request(&s, None, 2).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let got: Option<i64> =
        conn.query_row("SELECT installation_id FROM change_requests WHERE number = 1", [], |r| r.get(0)).unwrap();
    assert_eq!(got, Some(9));
    drop((store, conn));
    std::fs::remove_dir_all(&dir).ok();
}

// S14: a failure message is stored bounded.
#[test]
fn failure_message_is_bounded() {
    let (dir, path) = temp_db("err");
    let mut store = Store::open(&path).unwrap();
    store.append_event(&ev("a", b"{}", 1)).unwrap();
    let c = store.claim_next(0, 10, POLICY).unwrap().unwrap();
    store.fail(c.lease, &"x".repeat(100_000), 0, POLICY).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let len: i64 = conn.query_row("SELECT length(last_error) FROM events", [], |r| r.get(0)).unwrap();
    assert!(len <= 2000, "stored {len} chars");
    drop((store, conn));
    std::fs::remove_dir_all(&dir).ok();
}

// Durability: the file is in WAL mode (persisted in the file, so readable
// from a second connection). `synchronous = FULL` is per connection; see
// review_pr7_unit_durability.rs for a unit test of that.
#[test]
fn file_database_is_in_wal_mode() {
    let (dir, path) = temp_db("wal");
    let store = Store::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "wal");
    drop((store, conn));
    std::fs::remove_dir_all(&dir).ok();
}
