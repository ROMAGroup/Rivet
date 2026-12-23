//! Who may hold how much of the webhook server before its signature is
//! checked.
//!
//! Anyone can open connections and send bodies; whether a body came from
//! GitHub is known only once all of it is read. So nothing here refuses a
//! delivery for the rate it comes at, because GitHub would not send it
//! again. Instead a client that has proved nothing gets a small share, and
//! when the server is full the one that takes most of it makes way.
//!
//! A bad signature says little about an address: anyone can have GitHub
//! send their own webhooks here, from the addresses the real ones use. It
//! never closes the door, it only makes a client that has not yet sent a
//! good one wait its turn.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Limits on connections and unproven clients.
#[derive(Debug, Clone)]
pub struct IntakeLimits {
    /// Connections open at once. Past this, one makes way for the next.
    pub open: usize,
    /// Connections one client may have open.
    pub open_per_client: usize,
    /// Bodies read at once from one client; the rest wait.
    pub reading_per_client: usize,
    /// Bad signatures from one client before its bodies are read one at a
    /// time and answered 429.
    pub bad_signatures: u32,
    /// How long until one bad signature is forgotten.
    pub forget_after: Duration,
    /// Clients remembered.
    pub clients: usize,
    /// How long a client has to send its request line and headers.
    pub head: Duration,
    /// How long a body may take, whatever its size.
    pub body_grace: Duration,
    /// Bytes a second a body must arrive at, on average, after that.
    pub body_rate: u32,
    /// How long a client has for its whole request, waiting included.
    pub request: Duration,
    /// How long open requests have to finish once the server is to stop.
    pub stop: Duration,
    /// Whether the client's address is in `Fly-Client-IP`. Only true behind
    /// Fly's proxy, which sets it: anywhere else the client writes it.
    pub behind_fly: bool,
}

impl Default for IntakeLimits {
    fn default() -> Self {
        IntakeLimits {
            open: crate::serve::MAX_CONNECTIONS,
            open_per_client: 64,
            reading_per_client: 8,
            bad_signatures: 20,
            forget_after: Duration::from_secs(3),
            clients: 4096,
            head: Duration::from_secs(5),
            body_grace: Duration::from_secs(5),
            body_rate: 64 * 1024,
            request: Duration::from_secs(30),
            stop: crate::serve::STOP_GRACE,
            behind_fly: false,
        }
    }
}

/// How long a client that sent a good signature is trusted to be GitHub.
const PROVEN_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// A trusted client's connection makes way only after this long, as does one
/// whose client is not known yet, or one for another of the same client.
/// GitHub sends a delivery in one go, so one that takes this long is most
/// likely not from GitHub.
const GRACE: Duration = Duration::from_secs(2);
/// The same for one that has sent no head, when one that has needs a place.
const SILENT_GRACE: Duration = Duration::from_millis(250);
/// Connections taken in when none can make way: nothing but their heads is
/// read, so that the health check is answered however full the server is.
const SPARE: usize = 16;

/// The address limits are counted by: an IPv6 customer has a whole /64.
fn counted_by(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << 64))),
        },
    }
}

/// What a connection is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Sending its head.
    Head,
    /// Waiting to have its body read.
    Waiting,
    /// Sending its body.
    Reading,
    /// Has sent everything; Rivet is working on the answer.
    Answering,
    /// Has its answer.
    Answered,
}

#[derive(Debug)]
struct Conn {
    client: IpAddr,
    /// Whether `client` is who is asking. Behind a proxy it is the proxy
    /// until the head is read, so two callers would count as one.
    known: bool,
    stage: Stage,
    since: Instant,
    /// One of the [`SPARE`].
    spare: bool,
    /// Body bytes held in memory.
    held: usize,
    sock: Option<Arc<TcpStream>>,
}

/// What is remembered of a client.
#[derive(Debug)]
struct Client {
    /// Bad signatures not forgotten yet, as of `at`.
    bad: f64,
    at: Instant,
    proven: Option<Instant>,
}

#[derive(Debug, Default)]
struct State {
    /// By number: a lower one came first.
    conns: HashMap<u64, Conn>,
    next: u64,
    clients: HashMap<IpAddr, Client>,
}

/// Why a connection got no further.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Its client has too many open.
    TooMany,
    /// Nothing could make way for it, or its turn did not come in time.
    Busy,
    /// It was closed to make way for another.
    Closed,
}

/// Every open connection, and what is known of their clients.
#[derive(Debug)]
pub(crate) struct Gate {
    limits: IntakeLimits,
    state: Mutex<State>,
    changed: Condvar,
    /// Connections closed to make room.
    pub(crate) made_way: Tally,
}

impl Gate {
    pub(crate) fn new(limits: IntakeLimits) -> Gate {
        Gate { limits, state: Mutex::default(), changed: Condvar::new(), made_way: Tally::default() }
    }

    pub(crate) fn limits(&self) -> &IntakeLimits {
        &self.limits
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Takes in a new connection from `peer` and returns its number.
    pub(crate) fn enter(&self, peer: IpAddr, sock: Option<Arc<TcpStream>>, now: Instant) -> Result<u64, Refused> {
        let client = counted_by(peer);
        let mut s = self.lock();
        // Behind a proxy the peer is the proxy, whoever is asking.
        if !self.limits.behind_fly {
            self.room_for_client(&mut s, client, None, now)?;
        }
        let mut is_spare = false;
        if s.is_full(&self.limits) {
            // The newest go last: a burst from an address GitHub has not used
            // since the start is that of a client with most, until the
            // signature of its first delivery is checked. When all are new,
            // whoever has many goes, else the oldest: then each has at least
            // the time in which as many others come as there are places.
            let settled = |c: &Conn| now.saturating_duration_since(c.since) >= SILENT_GRACE;
            let victim = s.takes_most(now, |c| !c.spare && settled(c), |_| 1);
            let victim = victim.or_else(|| {
                let mut has: HashMap<IpAddr, usize> = HashMap::new();
                s.conns.values().for_each(|c| *has.entry(c.client).or_default() += 1);
                let many = self.limits.open_per_client / 2;
                s.takes_most(now, |c| !c.spare && has.get(&c.client).is_some_and(|n| *n > many), |_| 1)
            });
            match victim.or_else(|| s.takes_most(now, |c| !c.spare, |_| 0)) {
                Some(victim) => self.close(&mut s, victim, now),
                None => is_spare = true,
            }
        }
        let spare = s.conns.iter().filter(|(_, c)| c.spare).map(|(id, _)| *id);
        if is_spare && spare.clone().count() >= SPARE {
            let oldest = spare.min().ok_or(Refused::Busy)?;
            self.close(&mut s, oldest, now);
        }
        s.next += 1;
        let id = s.next;
        let known = !self.limits.behind_fly;
        s.conns.insert(id, Conn { client, known, stage: Stage::Head, since: now, spare: is_spare, held: 0, sock });
        self.changed.notify_all();
        Ok(id)
    }

    /// Notes who a connection really is, once its head says so.
    pub(crate) fn is_from(&self, id: u64, client: IpAddr, now: Instant) -> Result<(), Refused> {
        let client = counted_by(client);
        let mut s = self.lock();
        if s.conns.get(&id).ok_or(Refused::Closed)?.client != client {
            self.room_for_client(&mut s, client, Some(id), now)?;
            s.conns.get_mut(&id).ok_or(Refused::Closed)?.client = client;
        }
        s.conns.get_mut(&id).ok_or(Refused::Closed)?.known = true;
        Ok(())
    }

    /// Closes a connection for another, from under its thread, which finds
    /// out at its next read. It gets no answer, so the log says so: it may
    /// have been a delivery.
    fn close(&self, s: &mut State, id: u64, now: Instant) {
        let Some(c) = s.cut_off(id) else { return };
        if self.made_way.add(Some(c.client), now) {
            let (client, stage, open_ms) = (c.client, c.stage, now.saturating_duration_since(c.since).as_millis());
            tracing::warn!(%client, ?stage, open_ms, "closed a connection to make room");
        }
    }

    /// Checks that a client may have one more connection. One of its own
    /// that has not even sent its head goes first.
    fn room_for_client(&self, s: &mut State, client: IpAddr, except: Option<u64>, now: Instant) -> Result<(), Refused> {
        let open = s.conns.iter().filter(|(id, c)| c.client == client && Some(**id) != except).count();
        if open < self.limits.open_per_client || s.is_proven(client, now) {
            return Ok(());
        }
        let silent = s.conns.iter().filter(|(_, c)| c.client == client && c.stage == Stage::Head).map(|(id, _)| *id);
        let oldest = silent.filter(|id| Some(*id) != except).min().ok_or(Refused::TooMany)?;
        self.close(s, oldest, now);
        Ok(())
    }

    /// Waits until this connection's body may be read.
    pub(crate) fn wait_turn(&self, id: u64, deadline: Instant) -> Result<(), Refused> {
        let mut s = self.lock();
        if s.is_full(&self.limits) && s.conns.get(&id).ok_or(Refused::Closed)?.spare {
            // Its head is in order: it goes before those that sent none.
            let now = Instant::now();
            let silent = |c: &Conn| !c.known && !c.spare && now.saturating_duration_since(c.since) >= SILENT_GRACE;
            let oldest = s.conns.iter().filter(|(_, c)| silent(c)).map(|(id, _)| *id).min();
            self.close(&mut s, oldest.ok_or(Refused::Busy)?, now);
        }
        let c = s.conns.get_mut(&id).ok_or(Refused::Closed)?;
        (c.stage, c.spare) = (Stage::Waiting, false);
        loop {
            let now = Instant::now();
            let client = s.conns.get(&id).ok_or(Refused::Closed)?.client;
            let at_once = if s.is_proven(client, now) {
                usize::MAX
            } else if s.has_no_more_tries(client, now, &self.limits) {
                1
            } else {
                self.limits.reading_per_client
            };
            let mine = || s.conns.iter().filter(|(_, c)| c.client == client);
            let first = !mine().any(|(other, c)| c.stage == Stage::Waiting && *other < id);
            if first && mine().filter(|(_, c)| c.stage == Stage::Reading).count() < at_once {
                s.set(id, Stage::Reading);
                self.changed.notify_all(); // the next in line may have a turn too
                return Ok(());
            }
            let left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                return Err(Refused::Busy);
            }
            s = self.changed.wait_timeout(s, left).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// Holds `n` more body bytes for a connection. `take` takes them from
    /// the memory all bodies share; when it has too few left, the client
    /// that holds most makes way.
    pub(crate) fn hold(&self, id: u64, n: usize, take: impl Fn() -> bool) -> Result<(), Refused> {
        let mut s = self.lock();
        let give_up = Instant::now() + Duration::from_secs(1);
        let mut waiting_for = None;
        loop {
            let now = Instant::now();
            let client = s.conns.get(&id).ok_or(Refused::Closed)?.client;
            if take() {
                s.conns.get_mut(&id).ok_or(Refused::Closed)?.held += n;
                return Ok(());
            }
            if waiting_for.is_none() {
                let mine = s.held_by(client) + n;
                let proven = s.is_proven(client, now);
                let slow = |c: &Conn| now.saturating_duration_since(c.since) >= GRACE;
                let victim = s
                    .takes_most(now, |c| c.client != client && c.held > 0, |c| c.held)
                    .filter(|v| proven || s.conns.get(v).is_some_and(|c| s.held_by(c.client) > mine));
                // Or a slow one of its own, but never for an even slower one.
                let own = s.conns.iter().filter(|(o, c)| c.client == client && **o < id && c.held > 0 && slow(c));
                let own = own.filter(|(_, c)| c.stage != Stage::Answering).map(|(id, _)| *id).min();
                match victim.or(own) {
                    Some(victim) => {
                        self.close(&mut s, victim, now);
                        waiting_for = Some(victim);
                    }
                    // One that holds nothing yet waits for a body that is
                    // about to be done. If those that do waited too, each
                    // would wait for what the others hold.
                    None if s.conns.get(&id).is_some_and(|c| c.held > 0) => return Err(Refused::Busy),
                    None => {}
                }
            }
            let left = give_up.saturating_duration_since(now);
            if left.is_zero() {
                return Err(Refused::Busy);
            }
            // Its thread gives the bytes back when it finds itself closed.
            s = self.changed.wait_timeout(s, left.min(Duration::from_millis(20))).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// Everything is read: from here on the connection is not closed for
    /// others. False when it already was.
    pub(crate) fn has_sent_all(&self, id: u64) -> bool {
        let going = self.lock().set(id, Stage::Answering);
        self.changed.notify_all();
        going
    }

    /// The answer is sent.
    pub(crate) fn is_answered(&self, id: u64) {
        self.lock().set(id, Stage::Answered);
        self.changed.notify_all();
    }

    /// The connection is over.
    pub(crate) fn leave(&self, id: u64) {
        self.lock().conns.remove(&id);
        self.changed.notify_all();
    }

    /// Remembers that a connection's client sent a good signature.
    pub(crate) fn good_signature(&self, id: u64, now: Instant) {
        let mut s = self.lock();
        let Some(client) = s.conns.get(&id).map(|c| c.client) else { return };
        s.client(client, now, &self.limits).proven = Some(now);
        self.changed.notify_all();
    }

    /// Counts a bad signature. True when its client has sent too many.
    pub(crate) fn bad_signature(&self, id: u64, now: Instant) -> bool {
        let mut s = self.lock();
        let Some(client) = s.conns.get(&id).map(|c| c.client) else { return false };
        let too_many = s.has_no_more_tries(client, now, &self.limits);
        let bad = s.bad_signatures(client, now, &self.limits) + 1.0;
        let c = s.client(client, now, &self.limits);
        (c.bad, c.at) = (bad.min(f64::from(self.limits.bad_signatures)), now);
        too_many
    }

    /// How many connections are open.
    pub(crate) fn open(&self) -> usize {
        self.lock().conns.len()
    }

    /// Closes every connection that has not sent all of its request, and
    /// returns how many.
    pub(crate) fn close_unfinished(&self) -> usize {
        let mut s = self.lock();
        let ids: Vec<u64> = s.conns.iter().filter(|(_, c)| c.stage != Stage::Answering).map(|(id, _)| *id).collect();
        let closed = ids.into_iter().filter_map(|id| s.cut_off(id)).count();
        self.changed.notify_all();
        closed
    }

    /// Who a connection is from, for the log.
    pub(crate) fn client_of(&self, id: u64) -> Option<IpAddr> {
        self.lock().conns.get(&id).map(|c| c.client)
    }
}

impl State {
    /// Ends a connection from under its thread.
    fn cut_off(&mut self, id: u64) -> Option<Conn> {
        let c = self.conns.remove(&id)?;
        if let Some(sock) = &c.sock {
            let _ = sock.shutdown(Shutdown::Both);
        }
        Some(c)
    }

    fn set(&mut self, id: u64, stage: Stage) -> bool {
        self.conns.get_mut(&id).map(|c| c.stage = stage).is_some()
    }

    /// True when as many connections are open as the limits allow, not
    /// counting the spare ones.
    fn is_full(&self, l: &IntakeLimits) -> bool {
        self.conns.values().filter(|c| !c.spare).count() >= l.open
    }

    fn is_proven(&self, client: IpAddr, now: Instant) -> bool {
        let proven = self.clients.get(&client).and_then(|c| c.proven);
        proven.is_some_and(|at| now.saturating_duration_since(at) < PROVEN_FOR)
    }

    fn bad_signatures(&self, client: IpAddr, now: Instant, l: &IntakeLimits) -> f64 {
        let Some(c) = self.clients.get(&client) else { return 0.0 };
        let forgotten = now.saturating_duration_since(c.at).as_secs_f64() / l.forget_after.as_secs_f64();
        (c.bad - forgotten).max(0.0)
    }

    /// True when one more bad signature is one too many.
    fn has_no_more_tries(&self, client: IpAddr, now: Instant, l: &IntakeLimits) -> bool {
        self.bad_signatures(client, now, l) + 1.0 > f64::from(l.bad_signatures)
    }

    fn held_by(&self, client: IpAddr) -> usize {
        self.conns.values().filter(|c| c.client == client).map(|c| c.held).sum()
    }

    /// What is remembered of a client. When too many are, the unproven one
    /// not seen for longest is forgotten first.
    fn client(&mut self, client: IpAddr, now: Instant, l: &IntakeLimits) -> &mut Client {
        if !self.clients.contains_key(&client) && self.clients.len() >= l.clients {
            let oldest = self.clients.iter().min_by_key(|(_, c)| (c.proven.is_some(), c.at)).map(|(ip, _)| *ip);
            oldest.and_then(|ip| self.clients.remove(&ip));
        }
        self.clients.entry(client).or_insert(Client { bad: 0.0, at: now, proven: None })
    }

    /// The connection to close for another: the oldest of the client whose
    /// connections (those that `among` picks) add up to most by `weight`.
    /// Clients that proved nothing come first. One that Rivet is answering
    /// never makes way, and one nobody knows yet not at once: it may be
    /// GitHub's.
    fn takes_most(&self, now: Instant, among: impl Fn(&Conn) -> bool, weight: impl Fn(&Conn) -> usize) -> Option<u64> {
        let may_go = |proven: bool| {
            let mut sums: HashMap<IpAddr, (usize, u64)> = HashMap::new();
            for (id, c) in &self.conns {
                let waited = now.saturating_duration_since(c.since) >= GRACE;
                if c.stage == Stage::Answering || !among(c) || self.is_proven(c.client, now) != proven {
                    continue;
                }
                if (proven || !c.known) && !waited {
                    continue;
                }
                let sum = sums.entry(c.client).or_insert((0, *id));
                *sum = (sum.0 + weight(c), sum.1.min(*id));
            }
            sums.into_values().max_by_key(|(sum, id)| (*sum, std::cmp::Reverse(*id))).map(|(_, id)| id)
        };
        may_go(false).or_else(|| may_go(true))
    }
}

/// Lines logged one by one for each [`Tally::WINDOW`].
const LOGGED: u64 = 10;

/// Counts rejected requests, so that a stranger can't fill the log: a few
/// are logged one by one, the rest as one line a minute.
#[derive(Debug, Default)]
pub(crate) struct Tally(Mutex<Counts>);

#[derive(Debug, Default)]
struct Counts {
    since: Option<Instant>,
    seen: u64,
    last: Option<IpAddr>,
}

impl Tally {
    const WINDOW: Duration = Duration::from_secs(60);

    /// Counts one. True when it is to be logged by itself.
    pub(crate) fn add(&self, from: Option<IpAddr>, now: Instant) -> bool {
        let mut c = self.0.lock().unwrap_or_else(|p| p.into_inner());
        c.since.get_or_insert(now);
        c.seen += 1;
        c.last = from;
        c.seen <= LOGGED
    }

    /// Once a window: how many were not logged by themselves, and where the
    /// last came from.
    pub(crate) fn unlogged(&self, now: Instant) -> Option<(u64, Option<IpAddr>)> {
        let mut c = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if now.saturating_duration_since(c.since?) < Self::WINDOW {
            return None;
        }
        let Counts { seen, last, .. } = std::mem::take(&mut *c);
        (seen > LOGGED).then(|| (seen - LOGGED, last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn small() -> IntakeLimits {
        IntakeLimits { open: 10, open_per_client: 4, reading_per_client: 2, ..IntakeLimits::default() }
    }

    fn open(g: &Gate) -> Vec<u64> {
        let mut ids: Vec<u64> = g.lock().conns.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    const SOON: Duration = Duration::from_millis(30);

    fn turn(g: &Gate, id: u64) -> Result<(), Refused> {
        g.wait_turn(id, Instant::now() + SOON)
    }

    #[test]
    fn a_client_is_its_address_or_its_ipv6_network() {
        assert_eq!(counted_by(ip("2001:db8:1:2:aaaa::1")), counted_by(ip("2001:db8:1:2:ffff::9")));
        assert_ne!(counted_by(ip("2001:db8:1:2::1")), counted_by(ip("2001:db8:1:3::1")));
        assert_eq!(counted_by(ip("::ffff:192.0.2.7")), ip("192.0.2.7"));
        assert_ne!(counted_by(ip("::ffff:192.0.2.7")), counted_by(ip("::ffff:192.0.2.8")));
    }

    #[test]
    fn one_client_cannot_fill_the_server() {
        let g = Gate::new(small());
        let now = Instant::now();
        // Silent connections: the client's own oldest goes.
        let ids: Vec<u64> = (0..20).map(|_| g.enter(ip("192.0.2.1"), None, now).unwrap()).collect();
        assert_eq!(open(&g), ids[16..], "four open at most, the newest");
        // Ones that got further stay, and a new one is refused.
        ids[16..].iter().for_each(|id| assert!(g.has_sent_all(*id)));
        assert_eq!(g.enter(ip("192.0.2.1"), None, now), Err(Refused::TooMany));
        assert!(g.enter(ip("192.0.2.2"), None, now).is_ok());
    }

    #[test]
    fn a_full_server_closes_the_oldest_of_whoever_has_most() {
        let g = Gate::new(small());
        let now = Instant::now();
        let many: Vec<u64> =
            [1, 2, 3, 3, 2, 1, 1, 2, 3, 1].map(|n| g.enter(ip(&format!("192.0.2.{n}")), None, now).unwrap()).to_vec(); // .1 has four
        g.enter(ip("198.51.100.1"), None, now).unwrap();
        assert!(!open(&g).contains(&many[0]), "the oldest of .1");
        assert_eq!(open(&g).len(), 10);
        // One being answered is never closed: its delivery may be stored.
        let g = Gate::new(IntakeLimits { open: 2, ..small() });
        let (a, b) = (g.enter(ip("192.0.2.1"), None, now).unwrap(), g.enter(ip("192.0.2.1"), None, now).unwrap());
        g.has_sent_all(a);
        let c = g.enter(ip("192.0.2.3"), None, now).unwrap();
        assert_eq!(open(&g), [a, c]);
        assert!(g.client_of(b).is_none());
        g.has_sent_all(c);
        // Nothing may go: a few more come in, but only to be asked what they
        // want. The health check is answered, a delivery is not read.
        let spare: Vec<u64> =
            (0..SPARE + 5).map(|i| g.enter(ip(&format!("198.51.100.{i}")), None, now).unwrap()).collect();
        assert_eq!(open(&g), [&[a, c], &spare[5..]].concat());
        assert_eq!(turn(&g, spare[5]), Err(Refused::Busy));
        assert!(g.has_sent_all(spare[6]), "one with no body goes on");
        g.leave(a);
        assert_eq!(turn(&g, spare[7]), Ok(()), "there is room again");
    }

    #[test]
    fn a_client_that_signed_well_is_not_limited_and_goes_last() {
        let g = Gate::new(small());
        let now = Instant::now();
        let github = ip("192.0.2.1");
        let first = g.enter(github, None, now).unwrap();
        g.good_signature(first, now);
        // Someone else's webhook, sent by GitHub from the same address.
        (0..100).for_each(|_| {
            g.bad_signature(first, now);
        });
        let ids: Vec<u64> = (0..8).map(|_| g.enter(github, None, now).unwrap()).collect();
        ids.iter().for_each(|id| turn(&g, *id).unwrap());
        // The server is full: a stranger's only connection goes, not one of
        // GitHub's nine.
        let stranger = g.enter(ip("192.0.2.2"), None, now).unwrap();
        g.enter(ip("192.0.2.3"), None, now).unwrap();
        assert!(!open(&g).contains(&stranger));
        // Nor when GitHub's have been open for long.
        let later = now + GRACE;
        g.enter(ip("192.0.2.4"), None, later).unwrap();
        assert_eq!(open(&g)[..9], [&[first], &ids[..]].concat());
        // Unless there is no stranger, and one has been open longer than
        // GitHub would wait.
        let g = Gate::new(IntakeLimits { open: 1, ..small() });
        let slow = g.enter(github, None, now).unwrap();
        g.good_signature(slow, now);
        assert_eq!(turn(&g, g.enter(github, None, now).unwrap()), Err(Refused::Busy));
        assert_eq!(turn(&g, g.enter(github, None, now + GRACE).unwrap()), Ok(()));
        assert!(!open(&g).contains(&slow));
        assert!(!g.lock().is_proven(github, now + PROVEN_FOR));
    }

    #[test]
    fn bodies_of_one_client_wait_their_turn() {
        let g = Gate::new(small());
        let now = Instant::now();
        let ids: Vec<u64> = (0..4).map(|_| g.enter(ip("192.0.2.1"), None, now).unwrap()).collect();
        turn(&g, ids[0]).unwrap();
        turn(&g, ids[1]).unwrap();
        assert_eq!(turn(&g, ids[2]), Err(Refused::Busy), "two are being read");
        turn(&g, g.enter(ip("192.0.2.2"), None, now).unwrap()).expect("others are not held up");
        std::thread::scope(|s| {
            let waiting = s.spawn(|| g.wait_turn(ids[2], Instant::now() + Duration::from_secs(20)));
            std::thread::sleep(SOON);
            g.has_sent_all(ids[0]);
            waiting.join().unwrap().expect("its turn came");
        });
    }

    /// However many bad signatures came from an address, the next request
    /// is still read: it may be a real delivery.
    #[test]
    fn bad_signatures_slow_a_client_down_but_never_shut_it_out() {
        let g = Gate::new(IntakeLimits { bad_signatures: 3, ..small() });
        let now = Instant::now();
        let id = g.enter(ip("192.0.2.1"), None, now).unwrap();
        let said: Vec<bool> = (0..5).map(|_| g.bad_signature(id, now)).collect();
        assert_eq!(said, [false, false, false, true, true]);
        let (a, b) = (g.enter(ip("192.0.2.1"), None, now).unwrap(), g.enter(ip("192.0.2.1"), None, now).unwrap());
        turn(&g, a).unwrap();
        assert_eq!(turn(&g, b), Err(Refused::Busy), "one at a time");
        g.has_sent_all(a);
        turn(&g, b).unwrap();
        assert!(!g.bad_signature(id, now + g.limits.forget_after * 2), "forgotten with time");
        g.good_signature(b, now);
        assert!(turn(&g, a).is_ok() && turn(&g, id).is_ok(), "a good one ends it");
    }

    /// Every place is taken by somebody new, as when a flood is faster than
    /// `settle`. A burst that has only just begun is not what goes.
    #[test]
    fn when_all_are_new_the_oldest_makes_way() {
        let g = Gate::new(small());
        let now = Instant::now();
        let strangers: Vec<u64> = (0..8).map(|i| g.enter(ip(&format!("198.51.100.{i}")), None, now).unwrap()).collect();
        let burst: Vec<u64> = (0..2).map(|_| g.enter(ip("192.0.2.1"), None, now).unwrap()).collect();
        for i in 8..15 {
            g.enter(ip(&format!("198.51.100.{i}")), None, now).unwrap();
        }
        let left = open(&g);
        assert!(burst.iter().all(|id| left.contains(id)), "{burst:?} not in {left:?}");
        assert_eq!(left.iter().filter(|id| strangers.contains(id)).count(), 1);
    }

    /// The same when one address is behind the flood: then the oldest would
    /// soon be GitHub's. That is so however many GitHub has, as long as
    /// someone has more.
    #[test]
    fn when_all_are_new_an_address_with_many_makes_way_before_the_oldest() {
        for github_has in [1, 20, 40] {
            let g = Gate::new(IntakeLimits { behind_fly: true, ..IntakeLimits::default() });
            let now = Instant::now();
            let enter = |from: String| {
                let id = g.enter(ip("172.16.0.1"), None, now).unwrap();
                let _ = g.is_from(id, ip(&from), now); // one too many closes one of its own
                id
            };
            let burst: Vec<u64> = (0..github_has).map(|_| enter("192.0.2.1".into())).collect();
            for i in 0..120 {
                enter(format!("198.51.100.{i}"));
            }
            for _ in 0..500 {
                enter("203.0.113.7".into());
            }
            let left = open(&g);
            assert_eq!(left.len(), 120 + github_has + 64.min(136 - github_has));
            assert!(burst.iter().all(|id| left.contains(id)), "{github_has}: {left:?}");
            // Strangers with one each take its places first.
            for i in 0..50 {
                enter(format!("198.51.101.{i}"));
            }
            let left = open(&g);
            assert!(burst.iter().all(|id| left.contains(id)), "{github_has} and strangers: {left:?}");
        }
    }

    #[test]
    fn whoever_holds_most_memory_makes_way() {
        let g = Gate::new(small());
        let now = Instant::now();
        let left = std::sync::atomic::AtomicUsize::new(100);
        use std::sync::atomic::Ordering::SeqCst;
        let take = |n: usize| {
            let left = &left;
            move || left.fetch_update(SeqCst, SeqCst, |l| l.checked_sub(n)).is_ok()
        };
        let (big, small) = (g.enter(ip("192.0.2.1"), None, now).unwrap(), g.enter(ip("192.0.2.2"), None, now).unwrap());
        g.hold(big, 90, take(90)).unwrap();
        assert_eq!(g.hold(big, 20, take(20)), Err(Refused::Busy), "nobody else to take from");
        // The thread of the closed connection gives back what it held.
        let give_back = |id: u64, n: usize| {
            let until = Instant::now() + Duration::from_secs(5);
            while g.client_of(id).is_some() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            left.fetch_add(n, SeqCst);
        };
        std::thread::scope(|s| {
            s.spawn(|| give_back(big, 90));
            g.hold(small, 20, take(20)).unwrap();
        });
        assert_eq!(open(&g), [small]);
        // Nor does a stranger who wants more push out one who holds less.
        let greedy = g.enter(ip("192.0.2.3"), None, now).unwrap();
        g.hold(greedy, 80, take(80)).unwrap();
        assert_eq!(g.hold(greedy, 10, take(10)), Err(Refused::Busy));
        // One that holds nothing yet waits a moment for one about to be done.
        let new = g.enter(ip("192.0.2.5"), None, now).unwrap();
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(SOON);
                left.fetch_add(90, SeqCst);
            });
            g.hold(new, 90, take(90)).unwrap();
        });
        g.leave(new);
        // GitHub gets what it needs.
        let github = g.enter(ip("192.0.2.4"), None, now).unwrap();
        g.good_signature(github, now);
        std::thread::scope(|s| {
            s.spawn(|| give_back(greedy, 80));
            g.hold(github, 60, take(60)).unwrap();
        });
        assert_eq!(open(&g), [small, github]);
        // Not even its own unfinished deliveries stand in its way for long.
        let long_ago = now.checked_sub(GRACE).unwrap();
        let (stuck, next) =
            (g.enter(ip("192.0.2.4"), None, long_ago).unwrap(), g.enter(ip("192.0.2.4"), None, now).unwrap());
        g.hold(stuck, 20, take(20)).unwrap();
        g.leave(small);
        std::thread::scope(|s| {
            s.spawn(|| give_back(stuck, 20));
            g.hold(next, 10, take(10)).unwrap();
        });
        assert_eq!(open(&g), [github, next]);
    }

    #[test]
    fn behind_fly_a_connection_counts_for_the_client_it_names() {
        let g = Gate::new(IntakeLimits { behind_fly: true, open: 100, ..small() });
        let now = Instant::now();
        let proxy = ip("172.16.0.1");
        let ids: Vec<u64> = (0..20).map(|_| g.enter(proxy, None, now).unwrap()).collect();
        assert_eq!(open(&g).len(), 20, "the proxy itself is not limited");
        for id in &ids[..4] {
            g.is_from(*id, ip("192.0.2.1"), now).unwrap();
            turn(&g, *id).err();
        }
        assert_eq!(g.is_from(ids[4], ip("192.0.2.1"), now), Err(Refused::TooMany));
        assert_eq!(g.is_from(ids[5], ip("192.0.2.2"), now), Ok(()));
    }

    /// Until its head is read, a connection behind the proxy may be anyone's:
    /// two callers must not add up to one client that has most.
    #[test]
    fn behind_fly_newcomers_do_not_push_each_other_out() {
        let g = Gate::new(IntakeLimits { behind_fly: true, ..small() });
        let now = Instant::now();
        let proxy = ip("172.16.0.1");
        for i in 0..10 {
            let id = g.enter(proxy, None, now).unwrap();
            g.is_from(id, ip(&format!("198.51.100.{i}")), now).unwrap();
        }
        let github = g.enter(proxy, None, now).unwrap();
        for _ in 0..5 {
            g.enter(proxy, None, now).unwrap();
        }
        assert_eq!(g.is_from(github, ip("192.0.2.1"), now), Ok(()), "closed before its head was read");
        assert_eq!(turn(&g, github), Ok(()));
        // Known ones made way for it, and the log can say how many.
        assert_eq!(open(&g).len(), 10);
        assert_eq!(g.made_way.0.lock().unwrap().seen, 6);
        // One that says nothing for longer than GitHub would goes first
        // among those that are left.
        let g = Gate::new(IntakeLimits { behind_fly: true, open: 1, ..small() });
        let silent = g.enter(proxy, None, now).unwrap();
        g.enter(proxy, None, now).unwrap();
        assert!(open(&g).contains(&silent), "too early to tell");
        g.enter(proxy, None, now + GRACE).unwrap();
        assert!(!open(&g).contains(&silent));
    }

    /// Nor may silent connections, which are too new to close, keep out one
    /// that has sent its head.
    #[test]
    fn a_request_with_its_head_goes_before_silent_connections() {
        let proxy = ip("172.16.0.1");
        let now = Instant::now();
        let long_ago = now.checked_sub(SILENT_GRACE).unwrap();
        // The only place is taken since `since`, `silent` or not, by what is
        // too new to close for a newcomer.
        let next = |since: Instant, silent: bool| {
            let g = Gate::new(IntakeLimits { behind_fly: true, open: 1, ..small() });
            let first = g.enter(proxy, None, since).unwrap();
            if !silent {
                g.is_from(first, ip("192.0.2.1"), since).unwrap();
                g.good_signature(first, since);
            }
            let id = g.enter(proxy, None, now).unwrap();
            g.is_from(id, ip("192.0.2.2"), now).unwrap();
            (turn(&g, id), open(&g) == [id])
        };
        assert_eq!(next(long_ago, true), (Ok(()), true));
        assert_eq!(next(Instant::now(), true).0, Err(Refused::Busy), "its head may be on the way");
        assert_eq!(next(long_ago, false).0, Err(Refused::Busy), "that one has sent its head too");
    }

    /// Until its first delivery is read, a burst from GitHub looks like the
    /// client with most. Those that have had their time go first.
    #[test]
    fn the_first_burst_of_an_address_goes_before_older_connections() {
        let g = Gate::new(small());
        let now = Instant::now();
        let before = now.checked_sub(SILENT_GRACE).unwrap();
        for i in 0..10 {
            g.enter(ip(&format!("198.51.100.{i}")), None, before).unwrap();
        }
        let burst: Vec<u64> = (0..4).map(|_| g.enter(ip("192.0.2.1"), None, now).unwrap()).collect();
        g.enter(ip("198.51.100.99"), None, now).unwrap();
        assert!(burst.iter().all(|id| open(&g).contains(id)), "{burst:?} {:?}", open(&g));
        assert_eq!(open(&g).len(), 10);
    }

    #[test]
    fn only_so_many_clients_are_remembered() {
        let g = Gate::new(IntakeLimits { clients: 50, ..small() });
        let now = Instant::now();
        let id = g.enter(ip("192.0.2.1"), None, now).unwrap();
        g.good_signature(id, now);
        g.leave(id);
        for i in 0..1000u32 {
            let from = IpAddr::from((0x0a00_0000 + i).to_be_bytes());
            let id = g.enter(from, None, now).unwrap();
            g.bad_signature(id, now + Duration::from_millis(i.into()));
            g.leave(id);
        }
        let s = g.lock();
        assert_eq!(s.clients.len(), 50);
        assert!(s.is_proven(ip("192.0.2.1"), now), "strangers push out strangers, not GitHub");
    }

    #[test]
    fn a_flood_of_rejections_is_a_few_lines() {
        let t = Tally::default();
        let now = Instant::now();
        let from = Some(ip("192.0.2.1"));
        assert_eq!((0..5000).filter(|_| t.add(from, now)).count(), LOGGED as usize);
        assert_eq!(t.unlogged(now + Duration::from_secs(59)), None);
        assert_eq!(t.unlogged(now + Duration::from_secs(60)), Some((5000 - LOGGED, from)));
        assert_eq!(t.unlogged(now + Duration::from_secs(120)), None, "nothing since");
        assert!(t.add(from, now + Duration::from_secs(121)), "the next one is logged again");
    }
}
