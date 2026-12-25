//! Which repositories the worker leaves alone, and until when.
//!
//! GitHub can fail for one repository and work for all others. Its events
//! then wait together: one is tried when the wait is over, and each failure
//! makes the next wait longer. A repository whose event took long rests too,
//! so that no single one takes more than half of the worker's time. Those that
//! were slow within the last hour share one such rest: else three of them
//! would fill each other's, and nobody else had a turn. What Rivet does
//! unasked, to look for what it missed, rests as a whole.

use std::collections::HashMap;
use std::time::Duration;

/// First wait after a failure; doubles each time.
pub(crate) const FIRST_WAIT: Duration = Duration::from_secs(5);
/// Longest wait.
pub(crate) const MOST_WAIT: Duration = Duration::from_secs(15 * 60);
/// How long a repository counts as slow after an event that took long.
const SLOW_FOR: Duration = Duration::from_secs(3600);
/// Waits remembered. More are only possible with as many repositories.
const REMEMBERED: usize = 4096;

/// What is left alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Who {
    /// A repository, by the name GitHub gives it.
    Repo(String),
    /// Every repository of an installation: they share a rate limit.
    Installation(u64),
    /// The look for what was missed, in whatever repository.
    Missed,
}

#[derive(Debug, Clone, Copy)]
struct Hold {
    until_ms: i64,
    /// Failures since it last went well.
    failures: u32,
}

/// See the module. Lost when the worker ends, which costs one more failure
/// for each repository; an event's own time to wait is in the database.
#[derive(Debug, Default)]
pub(crate) struct Holds {
    waits: HashMap<Who, Hold>,
    /// Slow repositories, and until when they count as that.
    slow: HashMap<Who, i64>,
    /// Until when all slow ones rest together.
    slow_until_ms: i64,
}

impl Holds {
    /// Until when an event of these has to wait, if it does.
    pub(crate) fn until(&self, whose: &[Who], now_ms: i64) -> Option<i64> {
        let own = whose.iter().filter_map(|w| self.waits.get(w)).map(|h| h.until_ms);
        // Not their installation: its quick ones have to wait least of all.
        let shared = whose.iter().any(|w| self.slow.contains_key(w)).then_some(self.slow_until_ms);
        own.chain(shared).filter(|until| *until > now_ms).max()
    }

    /// Notes that an event of these took so long, until now.
    pub(crate) fn took_long(&mut self, whose: &[Who], took: Duration, now_ms: i64) {
        let Some(who @ Who::Repo(_)) = whose.first() else { return };
        let until_ms = now_ms + ms(took);
        self.rest(who.clone(), until_ms, now_ms);
        self.slow.retain(|_, until| *until > now_ms);
        // An hour has no room for more unless they were hardly slow.
        if self.slow.len() < REMEMBERED {
            self.slow.insert(who.clone(), now_ms + ms(SLOW_FOR));
        }
        self.slow_until_ms = self.slow_until_ms.max(until_ms);
    }

    /// Notes a failure at `from_ms`, and returns how long to wait after it:
    /// longer each time, up to `most`.
    pub(crate) fn failed(&mut self, who: Who, from_ms: i64, most: Duration) -> i64 {
        let failures = self.waits.get(&who).map_or(0, |h| h.failures);
        let until_ms = from_ms + ms(doubled(FIRST_WAIT, failures, most));
        self.set(who, Hold { until_ms, failures: failures.saturating_add(1) }, from_ms);
        until_ms
    }

    /// Leaves it alone until then, or for longer if it already is.
    pub(crate) fn rest(&mut self, who: Who, until_ms: i64, now_ms: i64) {
        let old = self.waits.get(&who).copied().unwrap_or(Hold { until_ms, failures: 0 });
        self.set(who, Hold { until_ms: old.until_ms.max(until_ms), ..old }, now_ms);
    }

    /// GitHub answered for these.
    pub(crate) fn went_well(&mut self, whose: &[Who]) {
        self.waits.retain(|who, _| !whose.contains(who));
    }

    fn set(&mut self, who: Who, hold: Hold, now_ms: i64) {
        if self.waits.len() >= REMEMBERED {
            self.waits.retain(|_, h| h.until_ms > now_ms);
        }
        self.waits.insert(who, hold);
    }
}

/// Whose time one of Rivet's own events takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Share {
    /// The installation. All that are paused are one owner together, without
    /// one: asking whether they are back must not hold up what was found.
    pub owner: Option<u64>,
    pub repo: Option<String>,
}

/// How long the look for what was missed took for each since the start, the
/// rests after it included. Who had the least comes next, so that an owner with
/// a lot to find has as much time as one with little, and no more. The same
/// among the repositories of one.
#[derive(Debug, Default)]
pub(crate) struct Shares {
    owners: HashMap<Option<u64>, i64>,
    repos: HashMap<Option<String>, i64>,
}

impl Shares {
    /// For its owner and for itself.
    pub(crate) fn of(&self, share: &Share) -> (i64, i64) {
        let owner = self.owners.get(&share.owner).copied();
        (owner.unwrap_or(0), self.repos.get(&share.repo).copied().unwrap_or(0))
    }

    pub(crate) fn used(&mut self, share: &Share, took_ms: i64) {
        *self.owners.entry(share.owner).or_default() += took_ms;
        *self.repos.entry(share.repo.clone()).or_default() += took_ms;
    }
}

/// `first`, doubled `times` times, but never over `most`.
pub(crate) fn doubled(first: Duration, times: u32, most: Duration) -> Duration {
    (first * 2u32.pow(times.min(16))).min(most)
}

pub(crate) fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(name: &str) -> Who {
        Who::Repo(name.into())
    }

    #[test]
    fn each_failure_makes_the_wait_longer_until_it_goes_well() {
        let mut h = Holds::default();
        let mut fail = |now| (h.failed(repo("a"), now, MOST_WAIT) - now) / 1000;
        let waits: Vec<i64> = (0..10).map(|_| fail(1_000)).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 320, 640, 900, 900]);
        assert_eq!((h.failed(repo("a"), 0, Duration::from_secs(60))), 60_000, "a shorter limit");
        h.went_well(&[repo("b")]);
        assert_eq!(h.failed(repo("a"), 0, MOST_WAIT), 900_000);
        h.went_well(&[repo("a")]);
        assert_eq!(h.failed(repo("a"), 0, MOST_WAIT), 5_000);
        assert_eq!(doubled(FIRST_WAIT, u32::MAX, MOST_WAIT), MOST_WAIT);
    }

    /// By the time it took, not by turns: many quick ones and few slow ones of
    /// two owners have the same.
    #[test]
    fn who_took_the_least_time_comes_next() {
        let mut shares = Shares::default();
        let of = |owner, name: &str| Share { owner, repo: Some(name.into()) };
        let (slow, other, quick) = (of(Some(1), "slow"), of(Some(1), "other"), of(Some(2), "quick"));
        assert_eq!(shares.of(&slow), (0, 0));
        shares.used(&slow, 8_000);
        for _ in 0..7 {
            assert!(shares.of(&quick) < shares.of(&other));
            shares.used(&quick, 1_000);
        }
        shares.used(&quick, 1_001);
        assert!(shares.of(&other) < shares.of(&slow) && shares.of(&slow) < shares.of(&quick));
        // All paused ones are one owner.
        shares.used(&of(None, "p1"), 500);
        assert_eq!((shares.of(&of(None, "p2")), shares.of(&of(None, "p1"))), ((500, 0), (500, 500)));
    }

    #[test]
    fn a_wait_is_for_its_repository_or_installation_only() {
        let mut h = Holds::default();
        h.failed(repo("a"), 0, MOST_WAIT);
        h.rest(Who::Installation(1), 9_000, 0);
        assert_eq!(h.until(&[repo("b")], 1), None);
        assert_eq!(h.until(&[repo("a")], 1), Some(5_000));
        assert_eq!(h.until(&[repo("a"), Who::Installation(1)], 1), Some(9_000), "the longer one");
        assert_eq!(h.until(&[repo("a"), Who::Installation(2)], 5_000), None, "over at its time");
        // A rest never cuts a wait short, nor counts as a failure.
        h.rest(repo("a"), 1_000, 0);
        assert_eq!(h.until(&[repo("a")], 1), Some(5_000));
        assert_eq!(h.failed(repo("a"), 0, MOST_WAIT), 10_000);
    }

    /// However many are slow, the others get every second turn.
    #[test]
    fn slow_ones_rest_together() {
        let took = Duration::from_secs(60);
        let mut h = Holds::default();
        let of = |name: &str, id| [repo(name), Who::Installation(id)];
        // Each is new, and gets one turn.
        for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
            let now = 60_000 * i as i64;
            assert_eq!(h.until(&of(name, i as u64), now), None);
            h.took_long(&of(name, i as u64), took, now + 60_000);
        }
        // `a` has rested as long as it took, but it is not alone.
        assert_eq!(h.until(&of("a", 0), 180_000), Some(240_000));
        assert_eq!(h.until(&of("d", 3), 180_000), None, "nobody else waits");
        assert_eq!(h.until(&of("a", 0), 240_000), None);
        // Nor do the quick ones of an installation that has slow ones.
        h.took_long(&of("a", 0), took, 300_000);
        h.took_long(&of("a2", 0), took, 360_000);
        assert_eq!(h.until(&of("a", 0), 360_000), Some(420_000));
        assert_eq!(h.until(&of("quick", 0), 360_000), None);
        // For an hour.
        h.took_long(&of("z", 9), took, 360_000 + 3_600_000);
        assert_eq!(h.until(&of("a2", 0), 360_000 + 3_600_000), None);
        assert_eq!(h.slow.len(), 1);
        // Going well does not make it fast.
        h.went_well(&of("z", 9));
        assert!(h.until(&of("z", 9), 360_000 + 3_600_000).is_some());
    }

    #[test]
    fn what_is_remembered_has_a_limit() {
        let mut h = Holds::default();
        for i in 0..3 * REMEMBERED as i64 {
            h.failed(repo(&i.to_string()), i * 10_000, MOST_WAIT);
        }
        assert!(h.waits.len() <= REMEMBERED);
        for i in 0..2 * REMEMBERED {
            h.took_long(&[repo(&i.to_string())], Duration::ZERO, 1);
        }
        assert!(h.slow.len() <= REMEMBERED);
    }
}
