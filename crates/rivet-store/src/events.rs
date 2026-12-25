//! The event log and the work queue over it.
//!
//! A delivery is appended once per `(provider, delivery_id)`; redeliveries
//! are recognised and acknowledged without a second row. Workers claim
//! events with a lease, so a crashed worker's event is picked up again
//! when the lease runs out. Failures retry with backoff, then go `dead`
//! for an operator to look at; nothing is dropped silently.

use crate::{Result, Store, StoreError};
use rivet_core::{Provider, RepoKey};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// The kind of the events that Rivet plans itself, to look for what it was
/// never told. Any delivery goes before them, whatever came first.
pub const CATCH_UP: &str = "rivet.catch_up";

/// The id of the one that looks through a repository, planned `at_ms`. It
/// stays when the event is over, and says when that was.
pub fn look_id(repo: &RepoKey, at_ms: i64) -> String {
    format!("catch-up:{repo}@{at_ms}")
}

/// As [`CATCH_UP`], to ask what became of one. A name of its own, as an older
/// Rivet (after a rollback) would list the whole repository for each.
pub const CATCH_UP_ASK: &str = "rivet.catch_up_ask";

/// As [`CATCH_UP`], for what was there long before: all others go before it.
pub const CATCH_UP_LATER: &str = "rivet.catch_up_later";

/// Which of the waiting events are meant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queue {
    /// What GitHub sent.
    Deliveries,
    /// Rivet's own: [`CATCH_UP`] and [`CATCH_UP_ASK`].
    Own,
    /// Rivet's own that can wait: [`CATCH_UP_LATER`].
    Later,
}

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

/// A worker's hold on an event. It is over once the event was handed out
/// again, taken back or finished: what the worker then says of it no longer
/// counts ([`StoreError::LeaseLost`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lease {
    seq: i64,
    attempts: u32,
    until_ms: i64,
}

/// The row a [`Lease`] is on, for as long as it holds.
const HELD: &str = "seq = ?1 AND state = 'processing' AND attempts = ?2 AND lease_until_ms = ?3";

/// An event a worker holds a lease on.
#[derive(Debug, Clone)]
pub struct ClaimedEvent {
    /// Log position.
    pub seq: i64,
    /// What to finish it with.
    pub lease: Lease,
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

/// What waits of one repository in one of Rivet's own queues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnWaiting {
    /// The first event, for [`Store::claim`].
    pub seq: i64,
    /// The repository's full name.
    pub repo: Option<String>,
    /// Its installation.
    pub installation: Option<u64>,
    /// Whether these only ask GitHub something. The others have a change
    /// request to work on.
    pub asks: bool,
    /// Whether the repository was out of reach when last heard of.
    pub paused: bool,
}

/// What [`Store::claim_next_unless`] found.
#[derive(Debug, Clone)]
pub enum Claim {
    /// An event, now leased.
    Event(Box<ClaimedEvent>),
    /// Only events that have to wait, so far: ask again for the rest.
    More,
    /// No event is ready.
    None,
}

fn provider_of(seq: i64, name: &str) -> Result<Provider> {
    let unknown = || StoreError::Corrupt(format!("event {seq} has unknown provider {name:?}"));
    Provider::parse(name).ok_or_else(unknown)
}

/// Events passed over in one transaction, and bytes of their bodies: it
/// holds the lock that storing a delivery needs too.
const PASSED_AT_ONCE: usize = 200;
const PASSED_BYTES: usize = 4 * 1024 * 1024;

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

impl RetryPolicy {
    /// How long after its nth claim failed an event is tried again.
    fn delay_ms(&self, attempts: u32) -> i64 {
        let shift = attempts.saturating_sub(1).min(30);
        self.base_delay_ms.saturating_mul(1i64 << shift).min(self.max_delay_ms)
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

/// How long events have waited, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueAge {
    /// Since the oldest waiting event arrived.
    pub pending_ms: Option<i64>,
    /// The longest that a waiting event could have been worked on.
    pub due_ms: Option<i64>,
}

impl Store {
    /// How long events have waited at `now_ms`.
    pub fn queue_age(&self, now_ms: i64) -> Result<QueueAge> {
        let since = |sql: &str, at: &[&dyn rusqlite::ToSql]| -> Result<Option<i64>> {
            let first: Option<i64> = self.conn.query_row(sql, at, |r| r.get(0))?;
            Ok(first.map(|at| (now_ms - at).max(0)))
        };
        Ok(QueueAge {
            pending_ms: since("SELECT MIN(received_at_ms) FROM events WHERE state = 'pending'", &[])?,
            due_ms: since(
                "SELECT MIN(MAX(received_at_ms, available_at_ms)) FROM events
                 WHERE state = 'pending' AND available_at_ms <= ?1 AND kind NOT IN (?2, ?3, ?4)",
                &[&now_ms, &CATCH_UP, &CATCH_UP_ASK, &CATCH_UP_LATER], // which give way to all others, for as long as it takes
            )?,
        })
    }

    /// Appends a delivery durably. Returns once it is committed.
    pub fn append_event(&self, ev: &NewEvent<'_>) -> Result<Appended> {
        self.append_event_for(ev, 0)
    }

    /// As [`Store::append_event`], for one to be worked on from `at_ms` on.
    pub fn append_event_for(&self, ev: &NewEvent<'_>, at_ms: i64) -> Result<Appended> {
        let sha = hex::encode(Sha256::digest(ev.payload));
        let inserted = self.conn.execute(
            "INSERT INTO events (provider, delivery_id, kind, received_at_ms, payload, payload_sha256, available_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT (provider, delivery_id) DO NOTHING",
            params![ev.provider.as_str(), ev.delivery_id, ev.kind, ev.received_at_ms, ev.payload, sha, at_ms],
        )?;
        let (seq, stored_sha): (i64, String) = self.conn.query_row(
            "SELECT seq, payload_sha256 FROM events WHERE provider = ?1 AND delivery_id = ?2",
            params![ev.provider.as_str(), ev.delivery_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Appended { seq, duplicate: inserted == 0, body_differs: inserted == 0 && stored_sha != sha })
    }

    /// The bodies of all events of a kind that still wait. Looks through the
    /// queue once, which can be long.
    pub fn waiting(&self, kind: &str) -> Result<HashSet<Vec<u8>>> {
        let mut q = self.conn.prepare("SELECT payload FROM events WHERE state = 'pending' AND kind = ?1")?;
        let all = q.query_map([kind], |r| r.get(0))?;
        Ok(all.collect::<rusqlite::Result<_>>()?)
    }

    /// Leases the oldest ready event for `lease_ms`. An event whose lease
    /// ran out is ready again; one that has used all its attempts that way
    /// goes dead instead of being handed out forever.
    pub fn claim_next(&mut self, now_ms: i64, lease_ms: i64, policy: RetryPolicy) -> Result<Option<ClaimedEvent>> {
        for queue in [Queue::Deliveries, Queue::Own, Queue::Later] {
            if let Claim::Event(e) = self.claim_next_unless(queue, now_ms, lease_ms, policy, |_| None)? {
                return Ok(Some(*e));
            }
        }
        Ok(None)
    }

    /// As [`Store::claim_next`], but only from one queue, and passes over
    /// events that have to wait.
    /// `wait_until` sees a ready event's body and says until when, if it
    /// does. The event is then ready again at that time, as if it had not
    /// been looked at: it uses no attempt.
    pub fn claim_next_unless(
        &mut self,
        queue: Queue,
        now_ms: i64,
        lease_ms: i64,
        policy: RetryPolicy,
        mut wait_until: impl FnMut(&[u8]) -> Option<i64>,
    ) -> Result<Claim> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE events SET state = 'dead', lease_until_ms = NULL,
                 last_error = COALESCE(last_error, 'worker lease expired on every attempt')
             WHERE state = 'processing' AND lease_until_ms < ?1 AND attempts >= ?2",
            params![now_ms, policy.max_attempts],
        )?;
        let (mut passed, mut bytes) = (0, 0);
        let claimed = loop {
            // Deliveries are stored between two of these transactions.
            if passed >= PASSED_AT_ONCE || bytes >= PASSED_BYTES {
                tx.commit()?;
                return Ok(Claim::More);
            }
            let next = tx
                .query_row(
                    "SELECT seq, provider, kind, delivery_id, payload, attempts, received_at_ms FROM events
                     WHERE seq = (SELECT seq FROM events
                                  WHERE ((state = 'pending' AND available_at_ms <= ?1)
                                      OR (state = 'processing' AND lease_until_ms < ?1))
                                    AND CASE kind WHEN ?2 THEN 1 WHEN ?3 THEN 1 WHEN ?4 THEN 2 ELSE 0 END = ?5
                                  ORDER BY seq LIMIT 1)",
                    params![now_ms, CATCH_UP, CATCH_UP_ASK, CATCH_UP_LATER, queue as i64],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<Vec<u8>>>(4)?.unwrap_or_default(),
                            r.get::<_, u32>(5)?,
                            r.get::<_, i64>(6)?,
                        ))
                    },
                )
                .optional()?;
            let Some(next) = next else { break None };
            let (seq, payload) = (next.0, &next.4);
            let Some(at) = wait_until(payload) else {
                tx.execute(
                    "UPDATE events SET state = 'processing', attempts = attempts + 1, lease_until_ms = ?2 WHERE seq = ?1",
                    params![seq, now_ms + lease_ms],
                )?;
                break Some(next);
            };
            (passed, bytes) = (passed + 1, bytes + payload.len());
            tx.execute(
                "UPDATE events SET state = 'pending', lease_until_ms = NULL, available_at_ms = ?2 WHERE seq = ?1",
                params![seq, at.max(now_ms + 1)], // or it would be the next one again
            )?;
        };
        tx.commit()?;
        let Some((seq, provider, kind, delivery_id, payload, before, received_at_ms)) = claimed else {
            return Ok(Claim::None);
        };
        let provider = provider_of(seq, &provider)?;
        let attempts = before + 1;
        let lease = Lease { seq, attempts, until_ms: now_ms + lease_ms };
        let event = ClaimedEvent { seq, lease, provider, kind, delivery_id, payload, attempts, received_at_ms };
        Ok(Claim::Event(Box::new(event)))
    }

    /// What is ready in one of Rivet's own queues, by repository, the oldest
    /// first. Looks through the queue once, and changes nothing.
    pub fn own_waiting(&self, queue: Queue, now_ms: i64) -> Result<Vec<OwnWaiting>> {
        // A body that says nothing is a group of its own, and gets its turn.
        let sql = "WITH ready AS (
                       SELECT seq, CASE WHEN json_valid(CAST(payload AS TEXT)) THEN CAST(payload AS TEXT) END AS body
                       FROM events
                       WHERE ((state = 'pending' AND available_at_ms <= ?1)
                           OR (state = 'processing' AND lease_until_ms < ?1))
                         AND CASE kind WHEN ?2 THEN 1 WHEN ?3 THEN 1 WHEN ?4 THEN 2 ELSE 0 END = ?5),
                   groups AS (
                       SELECT MIN(seq) AS first, CAST(body ->> '$.repository.full_name' AS TEXT) AS name,
                           CAST(body ->> '$.installation.id' AS INTEGER) AS id, (body -> '$.change') IS NULL AS asks
                       FROM ready GROUP BY 2, 3, 4)
                   SELECT first, name, id, asks,
                       EXISTS (SELECT 1 FROM repositories WHERE repo = 'github:' || name AND active = 0)
                   FROM groups ORDER BY first";
        let mut q = self.conn.prepare_cached(sql)?;
        let rows = q.query_map(params![now_ms, CATCH_UP, CATCH_UP_ASK, CATCH_UP_LATER, queue as i64], |r| {
            let installation = r.get::<_, Option<i64>>(2)?.and_then(|id| u64::try_from(id).ok());
            Ok(OwnWaiting { seq: r.get(0)?, repo: r.get(1)?, installation, asks: r.get(3)?, paused: r.get(4)? })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Leases this event for `lease_ms`, if it is ready.
    pub fn claim(&self, seq: i64, now_ms: i64, lease_ms: i64) -> Result<Option<ClaimedEvent>> {
        let sql = "UPDATE events SET state = 'processing', attempts = attempts + 1, lease_until_ms = ?3
                   WHERE seq = ?1 AND ((state = 'pending' AND available_at_ms <= ?2)
                                    OR (state = 'processing' AND lease_until_ms < ?2))
                   RETURNING provider, kind, delivery_id, payload, attempts, received_at_ms";
        let until_ms = now_ms + lease_ms;
        let event = self.conn.query_row(sql, params![seq, now_ms, until_ms], |r| {
            let (provider, attempts) = (r.get::<_, String>(0)?, r.get(4)?);
            let event = ClaimedEvent {
                seq,
                lease: Lease { seq, attempts, until_ms },
                provider: Provider::Github,
                kind: r.get(1)?,
                delivery_id: r.get(2)?,
                payload: r.get::<_, Option<Vec<u8>>>(3)?.unwrap_or_default(),
                attempts,
                received_at_ms: r.get(5)?,
            };
            Ok((provider, event))
        });
        let Some((provider, event)) = event.optional()? else { return Ok(None) };
        let provider = provider_of(seq, &provider)?;
        Ok(Some(ClaimedEvent { provider, ..event }))
    }

    /// Changes a claimed event, unless its lease is over. `more` are the
    /// values of `set` from `?4` on.
    fn end_lease(&self, lease: Lease, set: &str, more: [&dyn rusqlite::ToSql; 2]) -> Result<()> {
        let sql = format!("UPDATE events SET lease_until_ms = NULL, {set} WHERE {HELD}");
        let changed = self.conn.execute(&sql, params![lease.seq, lease.attempts, lease.until_ms, more[0], more[1]])?;
        if changed == 0 { Err(StoreError::LeaseLost(lease.seq)) } else { Ok(()) }
    }

    /// Marks a claimed event processed, recording a short outcome.
    pub fn complete(&self, lease: Lease, outcome: &str) -> Result<()> {
        self.end_lease(lease, "state = 'done', outcome = ?4, last_error = ?5", [&outcome, &None::<String>])
    }

    /// Records a failure: retry later with backoff, or dead when out of
    /// attempts.
    pub fn fail(&self, lease: Lease, error: &str, now_ms: i64, policy: RetryPolicy) -> Result<FailOutcome> {
        let error: String = error.chars().take(2000).collect();
        if lease.attempts >= policy.max_attempts {
            self.end_lease(lease, "state = 'dead', last_error = ?4, outcome = ?5", [&error, &None::<String>])?;
            return Ok(FailOutcome::Dead);
        }
        let at = now_ms + policy.delay_ms(lease.attempts);
        self.end_lease(lease, "state = 'pending', last_error = ?4, available_at_ms = ?5", [&error, &at])?;
        Ok(FailOutcome::RetryAt(at))
    }

    /// Puts a claimed event back, to be claimed again from `at_ms` on, as if
    /// it had not been: this claim does not count as an attempt. For when
    /// something other than the event stood in the way.
    pub fn put_back(&self, lease: Lease, why: &str, at_ms: i64) -> Result<()> {
        let why: String = why.chars().take(2000).collect();
        let set = "state = 'pending', attempts = MAX(attempts - 1, 0), last_error = ?4, available_at_ms = ?5";
        self.end_lease(lease, set, [&why, &at_ms])
    }

    /// Ends every lease at once, for the only worker when it starts: whoever
    /// held them is gone. Their claims count as attempts and are retried
    /// with the usual delay, since the event may be what stopped the worker.
    pub fn take_back_leases(&mut self, now_ms: i64, policy: RetryPolicy) -> Result<usize> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let held: Vec<(i64, u32)> = tx
            .prepare("SELECT seq, attempts FROM events WHERE state = 'processing'")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (seq, attempts) in &held {
            let dead = *attempts >= policy.max_attempts;
            tx.execute(
                "UPDATE events SET state = ?2, lease_until_ms = NULL, available_at_ms = ?3,
                     last_error = COALESCE(last_error, 'the worker stopped while processing it')
                 WHERE seq = ?1",
                params![seq, if dead { "dead" } else { "pending" }, now_ms + policy.delay_ms(*attempts)],
            )?;
        }
        tx.commit()?;
        Ok(held.len())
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
    fn an_event_is_as_old_as_the_time_it_could_have_been_worked_on() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(store.queue_age(100).unwrap(), QueueAge::default());
        for (id, at, due) in [("a", 10, 50), ("b", 20, 0), ("c", 30, 200)] {
            store.append_event(&NewEvent { received_at_ms: at, ..ev(id, b"{}") }).unwrap();
            store.conn.execute("UPDATE events SET available_at_ms = ?2 WHERE delivery_id = ?1", (id, due)).unwrap();
        }
        assert_eq!(store.queue_age(100).unwrap(), QueueAge { pending_ms: Some(90), due_ms: Some(80) });
    }

    /// Not even by one that was planned long before it.
    #[test]
    fn a_delivery_never_waits_for_what_rivet_planned_itself() {
        let mut store = Store::open_in_memory().unwrap();
        let own = |id| NewEvent { kind: CATCH_UP, ..ev(id, b"{}") };
        for new in [own("own1"), own("own2"), ev("a", b"{}"), ev("b", b"{}")] {
            store.append_event(&new).unwrap();
        }
        let next = |store: &mut Store, queue| match store.claim_next_unless(queue, 10, 50, POLICY, |_| None).unwrap() {
            Claim::Event(e) => e.delivery_id,
            _ => "none".into(),
        };
        assert_eq!(next(&mut store, Queue::Deliveries), "a");
        assert_eq!(next(&mut store, Queue::Own), "own1");
        assert_eq!(store.claim_next(10, 50, POLICY).unwrap().unwrap().delivery_id, "b");
        assert_eq!(next(&mut store, Queue::Deliveries), "none");
        // Nor does one of Rivet's own wait for what can wait.
        for new in [
            NewEvent { kind: CATCH_UP_LATER, ..ev("later", b"{}") },
            NewEvent { kind: CATCH_UP_ASK, ..ev("own3", b"{}") },
        ] {
            store.append_event(&new).unwrap();
        }
        assert_eq!((next(&mut store, Queue::Own), next(&mut store, Queue::Own)), ("own2".into(), "own3".into()));
        assert_eq!(next(&mut store, Queue::Later), "later");
        // One whose worker vanished stays in its queue.
        let again = store.claim_next_unless(Queue::Own, 70, 50, POLICY, |_| None).unwrap();
        assert!(matches!(again, Claim::Event(e) if (e.delivery_id.as_str(), e.attempts) == ("own1", 2)));
        // Nor does it look as if deliveries had to wait, however long it does.
        let store = Store::open_in_memory().unwrap();
        store.append_event(&own("own")).unwrap();
        store.append_event(&NewEvent { kind: CATCH_UP_ASK, ..ev("ask", b"{}") }).unwrap();
        store.append_event(&NewEvent { kind: CATCH_UP_LATER, ..ev("later", b"{}") }).unwrap();
        let age = store.queue_age(1_000_000).unwrap();
        assert!(age.pending_ms.is_some() && age.due_ms.is_none(), "{age:?}");
    }

    /// By repository, and whether there is a change request to work on. Each is
    /// claimed once, like any other.
    #[test]
    fn rivets_own_queue_is_told_by_repository() {
        let store = Store::open_in_memory().unwrap();
        let about = |name: &str, id: u64, more: &str| {
            format!(r#"{{"repository":{{"full_name":"o/{name}"}},"installation":{{"id":{id}}}{more}}}"#).into_bytes()
        };
        let found = r#","change":{"number":1}"#;
        let all = [
            (CATCH_UP, about("a", 4, found)),
            (CATCH_UP, about("a", 4, found)),
            (CATCH_UP_ASK, about("a", 4, r#","unlisted":7"#)),
            (CATCH_UP, about("gone", 5, "")),
            (CATCH_UP, b"\xff not JSON".to_vec()),
            (CATCH_UP_LATER, about("b", 4, found)),
            ("push", about("c", 4, "")),
        ];
        for (i, (kind, payload)) in all.iter().enumerate() {
            store.append_event_for(&NewEvent { kind, ..ev(&format!("e{i}"), payload) }, 10).unwrap();
        }
        store.conn.execute("INSERT INTO repositories VALUES ('github:o/gone', 5, 0, 1)", []).unwrap();
        let is = |seq, name: &str, id, asks, paused| {
            let (repo, installation) = (Some(format!("o/{name}")), Some(id));
            OwnWaiting { seq, repo, installation, asks, paused }
        };
        let broken = OwnWaiting { seq: 5, repo: None, installation: None, asks: true, paused: false };
        assert!(store.own_waiting(Queue::Own, 9).unwrap().is_empty() && store.claim(1, 9, 50).unwrap().is_none());
        let (first, ask) = (is(1, "a", 4, false, false), is(3, "a", 4, true, false));
        assert_eq!(
            store.own_waiting(Queue::Own, 10).unwrap(),
            [first.clone(), ask.clone(), is(4, "gone", 5, true, true), broken]
        );
        assert_eq!(store.own_waiting(Queue::Later, 10).unwrap(), [is(6, "b", 4, false, false)]);
        let ev = store.claim(1, 10, 50).unwrap().unwrap();
        assert_eq!((ev.delivery_id.as_str(), ev.attempts, &ev.payload), ("e0", 1, &all[0].1));
        assert!(store.claim(1, 10, 50).unwrap().is_none(), "it is leased");
        assert_eq!(store.own_waiting(Queue::Own, 10).unwrap()[..2], [is(2, "a", 4, false, false), ask]);
        // Its worker vanished: then it is there again.
        assert_eq!(store.own_waiting(Queue::Own, 61).unwrap()[0], first);
        let again = store.claim(1, 61, 50).unwrap().unwrap();
        assert_eq!(again.attempts, 2);
        assert!(store.complete(ev.lease, "late").is_err());
        store.complete(again.lease, "ok").unwrap();
        assert!(store.claim(1, 500, 50).unwrap().is_none());
    }

    #[test]
    fn what_waits_is_told_by_its_kind() {
        let mut store = Store::open_in_memory().unwrap();
        for (id, kind) in [("a", "push"), ("b", CATCH_UP), ("c", CATCH_UP), ("d", CATCH_UP_LATER)] {
            store.append_event(&NewEvent { kind, ..ev(id, id.as_bytes()) }).unwrap();
        }
        assert!(matches!(store.claim_next_unless(Queue::Own, 1, 50, POLICY, |_| None).unwrap(), Claim::Event(_)));
        assert_eq!(store.waiting(CATCH_UP).unwrap(), HashSet::from([b"c".to_vec()]));
        assert_eq!(store.waiting(CATCH_UP_LATER).unwrap(), HashSet::from([b"d".to_vec()]));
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
        store.complete(first.lease, "ok").unwrap();
        // b's worker vanished: after the lease it is handed out again.
        let again = store.claim_next(2_000, 1_000, POLICY).unwrap().unwrap();
        assert_eq!((again.delivery_id.as_str(), again.attempts), ("b", 2));
    }

    /// What has to wait is passed over, however much of it there is, and
    /// comes back at its time, in its order, with no attempt used.
    #[test]
    fn events_that_have_to_wait_are_passed_over() {
        let mut store = Store::open_in_memory().unwrap();
        for i in 0..450 {
            store.append_event(&ev(&format!("w{i}"), b"wait")).unwrap();
        }
        store.append_event(&ev("go", b"go")).unwrap();
        let wait = |until: i64| move |body: &[u8]| (body == b"wait").then_some(until);
        let mut asked = 0;
        let got = loop {
            asked += 1;
            match store.claim_next_unless(Queue::Deliveries, 10, 50, POLICY, wait(100)).unwrap() {
                Claim::Event(e) => break e.delivery_id,
                Claim::More => {}
                Claim::None => panic!("the last one is ready"),
            }
        };
        assert_eq!((got.as_str(), asked), ("go", 3), "a transaction ends after {PASSED_AT_ONCE}");
        assert!(
            matches!(store.claim_next_unless(Queue::Deliveries, 99, 50, POLICY, |_| None).unwrap(), Claim::Event(e) if e.delivery_id == "go")
        );
        for i in 0..3 {
            let e = store.claim_next(100, 50, POLICY).unwrap().unwrap();
            assert_eq!((e.delivery_id, e.attempts), (format!("w{i}"), 1));
        }
        // A time that has passed can't make it the next one again and again.
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("w", b"wait")).unwrap();
        assert!(matches!(store.claim_next_unless(Queue::Deliveries, 100, 50, POLICY, wait(0)).unwrap(), Claim::None));
    }

    #[test]
    fn a_transaction_ends_after_a_few_large_bodies() {
        let mut store = Store::open_in_memory().unwrap();
        for i in 0..3 {
            store.append_event(&ev(&format!("w{i}"), &vec![b' '; PASSED_BYTES])).unwrap();
        }
        let mut seen = 0;
        let claimed = store.claim_next_unless(Queue::Deliveries, 1, 50, POLICY, |_| {
            seen += 1;
            Some(9)
        });
        assert!(matches!(claimed.unwrap(), Claim::More) && seen == 1, "{seen}");
    }

    #[test]
    fn failures_back_off_then_go_dead() {
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        let mut now = 0;
        let mut delays = vec![];
        loop {
            let c = store.claim_next(now, 50, POLICY).unwrap().expect("ready");
            match store.fail(c.lease, "boom", now, POLICY).unwrap() {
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

    /// A's lease ran out and B took over. Nothing A still says may touch what
    /// B does or did: a finished event would run again.
    #[test]
    fn a_worker_whose_lease_is_over_changes_nothing() {
        let late = |store: &Store, a: Lease| {
            let all = [
                store.complete(a, "late").err(),
                store.fail(a, "late", 0, POLICY).err(),
                store.put_back(a, "late", 0).err(),
            ];
            all.into_iter().for_each(|e| assert!(matches!(e, Some(StoreError::LeaseLost(1))), "{e:?}"));
        };
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        let a = store.claim_next(0, 10, POLICY).unwrap().unwrap().lease;
        let b = store.claim_next(20, 10, POLICY).unwrap().unwrap().lease;
        late(&store, a);
        store.complete(b, "ok").unwrap();
        late(&store, a);
        late(&store, b);
        assert_eq!(store.queue_counts().unwrap().done, 1);
        // Put back, it is claimed as the same attempt again: still another
        // lease.
        store.append_event(&ev("b", b"{}")).unwrap();
        let first = store.claim_next(30, 10, POLICY).unwrap().unwrap().lease;
        store.put_back(first, "no room", 31).unwrap();
        let second = store.claim_next(31, 10, POLICY).unwrap().unwrap().lease;
        assert_eq!(second.attempts, first.attempts);
        assert!(store.complete(first, "late").is_err());
        store.complete(second, "ok").unwrap();
    }

    #[test]
    fn a_new_worker_takes_back_what_the_last_one_held() {
        let mut store = Store::open_in_memory().unwrap();
        for id in ["a", "b", "waiting"] {
            store.append_event(&ev(id, b"{}")).unwrap();
        }
        let hour = 3_600_000;
        let a = store.claim_next(0, hour, POLICY).unwrap().unwrap().lease;
        let b = store.claim_next(0, hour, POLICY).unwrap().unwrap().lease;
        store.complete(b, "ok").unwrap();
        assert_eq!(store.take_back_leases(5, POLICY).unwrap(), 1);
        assert!(store.complete(a, "late").is_err(), "its lease is over");
        assert_eq!(store.claim_next(5, hour, POLICY).unwrap().unwrap().delivery_id, "waiting", "others go first");
        // One that stops every worker is not handed out forever.
        let mut now = 5;
        for attempt in 2..=POLICY.max_attempts {
            now += 1_000;
            assert_eq!(store.claim_next(now, hour, POLICY).unwrap().unwrap().attempts, attempt);
            store.take_back_leases(now, POLICY).unwrap();
        }
        assert_eq!(store.queue_counts().unwrap().dead, 1);
    }

    #[test]
    fn an_event_put_back_has_not_used_an_attempt() {
        let mut store = Store::open_in_memory().unwrap();
        store.append_event(&ev("a", b"{}")).unwrap();
        for now in 0..10 {
            let c = store.claim_next(now, 50, POLICY).unwrap().expect("ready again");
            assert_eq!((c.attempts, c.received_at_ms), (1, 1));
            store.put_back(c.lease, "no room", now + 1).unwrap();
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
        store.complete(c.lease, "ok").unwrap();
        assert_eq!(store.prune_payloads(5).unwrap(), 1);
        assert!(store.append_event(&ev("a", b"{}")).unwrap().duplicate);
    }
}
