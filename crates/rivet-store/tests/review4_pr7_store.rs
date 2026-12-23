//! Reviewer tests for PR #7 (rivet-store), third review of 2026-12-17 at
//! 758b065, reviewer session_01DUMY7sdEH2DXWpin14Hg4L. Each covers a key
//! line that a sabotage run showed no existing test catches. Both pass on
//! 758b065; no code change is needed. Place under `crates/rivet-store/tests/`.

use rivet_core::Provider;
use rivet_core::RepoKey;
use rivet_core::event::{ChangeRequestState, ChangeRequestStatus};
use rivet_store::{ApplyOutcome, FailOutcome, NewEvent, RetryPolicy, Store};

fn state(head: char, updated_at_ms: i64) -> ChangeRequestState {
    ChangeRequestState {
        repo: RepoKey::new(Provider::Github, "o", "r").unwrap(),
        number: 1,
        title: format!("head {head}"),
        status: ChangeRequestStatus::Open,
        draft: false,
        base_ref: "main".into(),
        base_sha: "b".repeat(40),
        head_ref: "f".into(),
        head_sha: head.to_string().repeat(40),
        updated_at_ms,
    }
}

// GitHub timestamps have one-second resolution, so two updates often share
// one. When an earlier event (lower seq) is retried after a later one with
// the same timestamp was applied, the arrival-order tie-break must keep
// the later one. Dropping `source_seq` from the comparison in
// `apply_change_request` passes every other test but stores the old head.
#[test]
fn retried_older_event_with_the_same_timestamp_is_stale() {
    let store = Store::open_in_memory().unwrap();
    assert_eq!(store.apply_change_request(&state('7', 200), None, 7).unwrap(), ApplyOutcome::Applied);
    assert_eq!(store.apply_change_request(&state('5', 200), None, 5).unwrap(), ApplyOutcome::Stale);
    let got = store.change_request(&state('7', 200).repo, 1).unwrap().unwrap();
    assert_eq!(got.head_sha, "7".repeat(40), "a retried older event overwrote the newer head");
}

// `requeue-dead` is an operator command. It must only touch dead events:
// dropping `WHERE state = 'dead'` passes every other test but would put
// every processed event back in the queue (most with pruned bodies) and
// take in-flight events away from the worker holding their lease.
#[test]
fn requeue_dead_leaves_done_and_leased_events_alone() {
    let policy = RetryPolicy { max_attempts: 1, base_delay_ms: 100, max_delay_ms: 1_000 };
    let mut store = Store::open_in_memory().unwrap();
    for id in ["done", "dead", "leased"] {
        let ev =
            NewEvent { provider: Provider::Github, delivery_id: id, kind: "push", payload: b"{}", received_at_ms: 1 };
        store.append_event(&ev).unwrap();
    }
    let done = store.claim_next(0, 1_000, policy).unwrap().unwrap();
    store.complete(done.lease, "ok").unwrap();
    let dead = store.claim_next(0, 1_000, policy).unwrap().unwrap();
    assert_eq!(store.fail(dead.lease, "boom", 0, policy).unwrap(), FailOutcome::Dead);
    let leased = store.claim_next(0, 1_000, policy).unwrap().unwrap();
    assert_eq!(leased.delivery_id, "leased");

    assert_eq!(store.requeue_dead().unwrap(), 1, "only the dead event is requeued");
    let counts = store.queue_counts().unwrap();
    assert_eq!((counts.pending, counts.processing, counts.done, counts.dead), (1, 1, 1, 0));
    let next = store.claim_next(1, 1_000, policy).unwrap().unwrap();
    assert_eq!(next.delivery_id, "dead", "the leased event must not be handed out again");
}
