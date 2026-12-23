//! The event log and the work queue over it.
//!
//! A delivery is appended once per `(provider, delivery_id)`; redeliveries
//! are recognised and acknowledged without a second row. Workers claim
//! events with a lease, so a crashed worker's event is picked up again
//! when the lease runs out. Failures retry with backoff, then go `dead`
//! for an operator to look at; nothing is dropped silently.

use crate::{Result, Store};
use rivet_core::Provider;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

/// A verified delivery to store.
#[derive(Debug, Clone)]
pub struct NewEvent<'a> {
    /// Provider it came from.
    pub provider: Provider,
    /// Provider's delivery id.
    pub delivery_id: &'a str,
    /// Provider's event type, for example `pull_request`.
    pub kind: &'a str,
    /// Raw body, exactly as received.
    pub payload: &'a [u8],
    /// When it arrived, Unix milliseconds.
    pub received_at_ms: i64,
}

/// Result of appending a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appended {
    /// Log position of the stored event (the earlier one for a duplicate).
    pub seq: i64,
    /// True when this delivery id was already stored.
    pub duplicate: bool,
    /// True for a duplicate whose body differs from the stored one. The
    /// stored body is kept; the mismatch is reported to the caller.
    pub body_differs: bool,
}

/// An event a worker holds a lease on.
#[derive(Debug, Clone)]
pub struct ClaimedEvent {
    /// Log position.
    pub seq: i64,
    /// Provider.
    pub provider: Provider,
    /// Event type.
    pub kind: String,
    /// Delivery id.
    pub delivery_id: String,
    /// Raw body.
    pub payload: Vec<u8>,
    /// Claims so far, this one included.
    pub attempts: u32,
    /// When it arrived, Unix milliseconds.
    pub received_at_ms: i64,
}

/// When failed events are retried.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Claims before an event goes dead.
    pub max_attempts: u32,
    /// Delay after the first failure; doubles each time.
    pub base_delay_ms: i64,
    /// Longest delay.
    pub max_delay_ms: i64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy { max_attempts: 6, base_delay_ms: 5_000, max_delay_ms: 15 * 60_000 }
    }
}

/// What happened to a failed event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailOutcome {
    /// Will be retried at this time.
    RetryAt(i64),
    /// Out of attempts; needs an operator.
    Dead,
}

/// Number of events in each state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct QueueCounts {
    /// Waiting to be processed.
    pub pending: u64,
    /// Leased by a worker.
    pub processing: u64,
    /// Processed.
    pub done: u64,
    /// Failed too many times.
    pub dead: u64,
}

impl Store {
    /// Appends a delivery durably. Returns once it is committed.
    pub fn append_event(&self, ev: &NewEvent<'_>) -> Result<Appended> {
        let sha = hex::encode(Sha256::digest(ev.payload));
        let inserted = self.conn.execute(
            "INSERT INTO events (provider, delivery_id, kind, received_at_ms, payload, payload_sha256)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT (provider, delivery_id) DO NOTHING",
            params![ev.provider.as_str(), ev.delivery_id, ev.kind, ev.received_at_ms, ev.payload, sha],
        )?;
        let (seq, stored_sha): (i64, String) = self.conn.query_row(
            "SELECT seq, payload_sha256 FROM events WHERE provider = ?1 AND delivery_id = ?2",
            params![ev.provider.as_str(), ev.delivery_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Appended { seq, duplicate: inserted == 0, body_differs: inserted == 0 && stored_sha != sha })
    }

    /// Leases the oldest ready event for `lease_ms`. An event whose lease
    /// ran out is ready again; one that has used all its attempts that way
    /// goes dead instead of being handed out forever.
    pub fn claim_next(&mut self, now_ms: i64, lease_ms: i64, policy: RetryPolicy) -> Result<Option<ClaimedEvent>> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE events SET state = 'dead', lease_until_ms = NULL,
                 last_error = COALESCE(last_error, 'worker lease expired on every attempt')
             WHERE state = 'processing' AND lease_until_ms < ?1 AND attempts >= ?2",
            params![now_ms, policy.max_attempts],
        )?;
        let claimed = tx
            .query_row(
                "UPDATE events SET state = 'processing', attempts = attempts + 1, lease_until_ms = ?2
                 WHERE seq = (SELECT seq FROM events
                              WHERE (state = 'pending' AND available_at_ms <= ?1)
                                 OR (state = 'processing' AND lease_until_ms < ?1)
                              ORDER BY seq LIMIT 1)
                 RETURNING seq, provider, kind, delivery_id, payload, attempts, received_at_ms",
                params![now_ms, now_ms + lease_ms],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<Vec<u8>>>(4)?,
                        r.get::<_, u32>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                },
            )
            .optional()?;
        tx.commit()?;
        let Some((seq, provider, kind, delivery_id, payload, attempts, received_at_ms)) = claimed else {
            return Ok(None);
        };
        let provider = Provider::parse(&provider)
            .ok_or_else(|| crate::StoreError::Corrupt(format!("event {seq} has unknown provider {provider:?}")))?;
        let payload = payload.unwrap_or_default();
        Ok(Some(ClaimedEvent { seq, provider, kind, delivery_id, payload, attempts, received_at_ms }))
    }

    /// Marks a claimed event processed, recording a short outcome.
    pub fn complete(&self, seq: i64, outcome: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE events SET state = 'done', lease_until_ms = NULL, outcome = ?2, last_error = NULL WHERE seq = ?1",
            params![seq, outcome],
        )?;
        Ok(())
    }

    /// Records a failure: retry later with backoff, or dead when out of
    /// attempts.
    pub fn fail(&self, seq: i64, error: &str, now_ms: i64, policy: RetryPolicy) -> Result<FailOutcome> {
        let attempts: u32 = self.conn.query_row("SELECT attempts FROM events WHERE seq = ?1", [seq], |r| r.get(0))?;
        let error: String = error.chars().take(2000).collect();
        if attempts >= policy.max_attempts {
            self.conn.execute(
                "UPDATE events SET state = 'dead', lease_until_ms = NULL, last_error = ?2 WHERE seq = ?1",
                params![seq, error],
            )?;
            return Ok(FailOutcome::Dead);
        }
        let shift = attempts.saturating_sub(1).min(30);
        let delay = policy.base_delay_ms.saturating_mul(1i64 << shift).min(policy.max_delay_ms);
        let at = now_ms + delay;
        self.conn.execute(
            "UPDATE events SET state = 'pending', lease_until_ms = NULL, last_error = ?2, available_at_ms = ?3
             WHERE seq = ?1",
            params![seq, error, at],
        )?;
        Ok(FailOutcome::RetryAt(at))
    }

    /// Puts a claimed event back, to be claimed again from `at_ms` on, as if
    /// it had not been: this claim does not count as an attempt. For when
    /// something other than the event stood in the way.
    pub fn put_back(&self, seq: i64, why: &str, at_ms: i64) -> Result<()> {
        let why: String = why.chars().take(2000).collect();
        self.conn.execute(
            "UPDATE events SET state = 'pending', attempts = MAX(attempts - 1, 0), lease_until_ms = NULL,
                 last_error = ?2, available_at_ms = ?3
             WHERE seq = ?1",
            params![seq, why, at_ms],
        )?;
        Ok(())
    }

    /// Puts dead events back in the queue, for an operator after a fix.
    pub fn requeue_dead(&self) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE events SET state = 'pending', attempts = 0, available_at_ms = 0 WHERE state = 'dead'",
            [],
        )?)
    }

    /// Drops the bodies of processed events received before `before_ms`.
    /// The rows stay, so redeliveries are still recognised.
    pub fn prune_payloads(&self, before_ms: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE events SET payload = NULL WHERE state = 'done' AND received_at_ms < ?1 AND payload IS NOT NULL",
            [before_ms],
        )?)
    }

    /// Counts events by state.
    pub fn queue_counts(&self) -> Result<QueueCounts> {
        let mut counts = QueueCounts::default();
        let mut stmt = self.conn.prepare("SELECT state, COUNT(*) FROM events GROUP BY state")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, crate::uint(r.get::<_, i64>(1)?)?)))?;
        for row in rows {
            let (state, n) = row?;
            match state.as_str() {
                "pending" => counts.pending = n,
                "processing" => counts.processing = n,
                "done" => counts.done = n,
                "dead" => counts.dead = n,
                _ => {}
            }
        }
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev<'a>(id: &'a str, body: &'a [u8]) -> NewEvent<'a> {
        NewEvent { provider: Provider::Github, delivery_id: id, kind: "push", payload: body, received_at_ms: 1 }
    }

    const POLICY: RetryPolicy = RetryPolicy { max_attempts: 3, base_delay_ms: 100, max_delay_ms: 1_000 };

    #[test]
    fn duplicates_are_recognised() {
        let store = Store::open_in_memory().unwrap();
        let a = store.append_event(&ev("d1", b"{}")).unwrap();
        assert!(!a.duplicate);
        let b = store.append_event(&ev("d1", b"{}")).unwrap();
        assert_eq!(b, Appended { seq: a.seq, duplicate: true, body_differs: false });
        let c = store.append_event(&ev("d1", b"{\"x\":1}")).unwrap();
        assert!(c.duplicate && c.body_differs);
        assert_eq!(store.queue_counts().unwrap().pending, 1);
    }

    #[test]
    fn claims_in_order_and_leases_exclusively() {
        let mut store = Store::open_in_memory().unwrap();
        for id in ["a", "b"] {
            store.append_event(&ev(id, b"{}")).unwrap();
        }
        let first = store.claim_next(10, 1_000, POLICY).unwrap().unwrap();
        assert_eq!(first.delivery_id, "a");
        let second = store.claim_next(10, 1_000, POLICY).unwrap().unwrap();
        assert_eq!(second.delivery_id, "b");
        assert!(store.claim_next(10, 1_000, POLICY).unwrap().is_none(), "both are leased");
        store.complete(first.seq, "ok").unwrap();
        // b's worker vanished: after the lease it is handed out again.
        let again = store.claim_next(2_000, 1_000, POLICY).unwrap().unwrap();
        assert_eq!((again.delivery_id.as_str(), again.attempts), ("b", 2));
    }

    #[test]
    fn failures_back_off_then_go_dead() {
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        let mut now = 0;
        let mut delays = vec![];
        loop {
            let c = store.claim_next(now, 50, POLICY).unwrap().expect("ready");
            match store.fail(c.seq, "boom", now, POLICY).unwrap() {
                FailOutcome::RetryAt(at) => {
                    assert!(store.claim_next(at - 1, 50, POLICY).unwrap().is_none(), "not before backoff");
                    delays.push(at - now);
                    now = at;
                }
                FailOutcome::Dead => break,
            }
        }
        assert_eq!(delays, vec![100, 200]);
        assert_eq!(store.queue_counts().unwrap().dead, 1);
        assert_eq!(store.requeue_dead().unwrap(), 1);
        assert!(store.claim_next(now, 50, POLICY).unwrap().is_some());
    }

    #[test]
    fn an_event_put_back_has_not_used_an_attempt() {
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        for now in 0..10 {
            let c = store.claim_next(now, 50, POLICY).unwrap().expect("ready again");
            assert_eq!((c.attempts, c.received_at_ms), (1, 1));
            store.put_back(c.seq, "no room", now + 1).unwrap();
            assert!(store.claim_next(now, 50, POLICY).unwrap().is_none(), "not before its time");
        }
        assert_eq!(store.queue_counts().unwrap().pending, 1);
    }

    /// The real thing: SQLite refuses to grow past a page limit just as it
    /// does on a full volume.
    #[test]
    fn a_full_database_is_told_from_other_errors() {
        let store = Store::open_in_memory().unwrap();
        let pages: i64 = store.conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
        store.conn.query_row(&format!("PRAGMA max_page_count = {pages}"), [], |_| Ok(())).unwrap();
        let e = store.append_event(&ev("a", &[b'x'; 100_000])).unwrap_err();
        assert!(e.is_full(), "{e:?}");
        store.conn.execute_batch("DROP TABLE events").unwrap();
        assert!(!store.append_event(&ev("a", b"{}")).unwrap_err().is_full());
    }

    #[test]
    fn an_io_error_for_want_of_room_counts_as_full_and_no_other_does() {
        use rusqlite::ffi;
        let is_full =
            |code| crate::StoreError::from(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None)).is_full();
        let room =
            [ffi::SQLITE_IOERR_WRITE, ffi::SQLITE_IOERR_FSYNC, ffi::SQLITE_IOERR_TRUNCATE, ffi::SQLITE_IOERR_SHMSIZE];
        assert!(room.into_iter().chain([ffi::SQLITE_FULL]).all(is_full));
        assert!(![ffi::SQLITE_IOERR_READ, ffi::SQLITE_CORRUPT, ffi::SQLITE_BUSY].into_iter().any(is_full));
    }

    #[test]
    fn a_worker_that_always_crashes_cannot_loop_forever() {
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        let mut now = 0;
        while store.claim_next(now, 10, POLICY).unwrap().is_some() {
            now += 11; // lease expires every time, no fail() call
            assert!(now < 1_000, "event was handed out forever");
        }
        assert_eq!(store.queue_counts().unwrap().dead, 1);
    }

    #[test]
    fn pruning_keeps_redelivery_detection() {
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        let c = store.claim_next(0, 10, POLICY).unwrap().unwrap();
        store.complete(c.seq, "ok").unwrap();
        assert_eq!(store.prune_payloads(5).unwrap(), 1);
        assert!(store.append_event(&ev("a", b"{}")).unwrap().duplicate);
    }
}
