//! Which repositories the worker leaves alone, and until when.
//!
//! GitHub can fail for one repository and work for all others. Its events
//! then wait together: one is tried when the wait is over, and each failure
//! makes the next wait longer. A repository whose event took long rests too,
//! so that no single one takes more than half of the worker's time.

use std::collections::HashMap;
use std::time::Duration;

/// First wait after a failure; doubles each time.
pub(crate) const FIRST_WAIT: Duration = Duration::from_secs(5);
/// Longest wait.
pub(crate) const MOST_WAIT: Duration = Duration::from_secs(15 * 60);
/// Waits remembered. More are only possible with as many repositories.
const REMEMBERED: usize = 4096;

/// What is left alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Who {
    /// A repository, by the name GitHub gives it.
    Repo(String),
    /// Every repository of an installation: they share a rate limit.
    Installation(u64),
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
pub(crate) struct Holds(HashMap<Who, Hold>);

impl Holds {
    /// Until when an event of these has to wait, if it does.
    pub(crate) fn until(&self, whose: &[Who], now_ms: i64) -> Option<i64> {
        whose.iter().filter_map(|w| self.0.get(w)).map(|h| h.until_ms).filter(|until| *until > now_ms).max()
    }

    /// Notes a failure at `from_ms`, and returns how long to wait after it:
    /// longer each time, up to `most`.
    pub(crate) fn failed(&mut self, who: Who, from_ms: i64, most: Duration) -> i64 {
        let failures = self.0.get(&who).map_or(0, |h| h.failures);
        let until_ms = from_ms + ms(doubled(FIRST_WAIT, failures, most));
        self.set(who, Hold { until_ms, failures: failures.saturating_add(1) }, from_ms);
        until_ms
    }

    /// Leaves it alone until then, or for longer if it already is.
    pub(crate) fn rest(&mut self, who: Who, until_ms: i64, now_ms: i64) {
        let old = self.0.get(&who).copied().unwrap_or(Hold { until_ms, failures: 0 });
        self.set(who, Hold { until_ms: old.until_ms.max(until_ms), ..old }, now_ms);
    }

    /// GitHub answered for these.
    pub(crate) fn went_well(&mut self, whose: &[Who]) {
        self.0.retain(|who, _| !whose.contains(who));
    }

    fn set(&mut self, who: Who, hold: Hold, now_ms: i64) {
        if self.0.len() >= REMEMBERED {
            self.0.retain(|_, h| h.until_ms > now_ms);
        }
        self.0.insert(who, hold);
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

    #[test]
    fn what_is_remembered_has_a_limit() {
        let mut h = Holds::default();
        for i in 0..3 * REMEMBERED as i64 {
            h.failed(repo(&i.to_string()), i * 10_000, MOST_WAIT);
        }
        assert!(h.0.len() <= REMEMBERED);
    }
}
