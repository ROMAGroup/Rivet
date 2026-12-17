# Third review of Rivet #7 at 758b065: hand-over tests

Reviewer session: session_01DUMY7sdEH2DXWpin14Hg4L. Not for merging: copy
`review4_pr7_store.rs` unchanged into `crates/rivet-store/tests/` on the
PR branch. Both tests pass on 758b065; no code change is needed.

| Sabotage | Test that now fails |
|----------|---------------------|
| `apply_change_request` compares `updated_at_ms` only (drops `source_seq`) | `retried_older_event_with_the_same_timestamp_is_stale` |
| `requeue_dead` drops `WHERE state = 'dead'` | `requeue_dead_leaves_done_and_leased_events_alone` |
| `requeue_dead` also requeues `processing` | `requeue_dead_leaves_done_and_leased_events_alone` |
