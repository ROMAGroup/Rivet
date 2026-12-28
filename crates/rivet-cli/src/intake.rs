//! Who may hold how much of the webhook server before its signature is
//! checked.
//!
//! Anyone can open connections and send bodies; whether a body came from
//! GitHub is known only once all of it is read. So nothing here refuses a
//! delivery for the rate it comes at, because GitHub would not send it
//! again. Instead a client that has proved nothing gets a small share, and
//! when the server is full the one that takes most of it makes way.
//!
//! Behind a proxy nobody knows whose a connection is before its head is read.
//! So connections wait for that apart, in the hall, where the one that has been
//! there longest makes way for the next, but none before what it sent is read:
//! GitHub sends the head at once. Only one that has shown who it is and wants to
//! deliver something gets a seat. So whoever says nothing can take no seat
//! from anyone, and one address, which gets a quarter of the seats at most,
//! cannot fill them.
//!
//! A bad signature says little about an address: anyone can have GitHub
//! send their own webhooks here, from the addresses the real ones use. It
//! never closes the door, it only makes a client that has not yet sent a
//! good one wait its turn.

use rivet_github::webhook::MAX_PAYLOAD_BYTES;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Limits on connections and unproven clients.
#[derive(Debug, Clone)]
pub struct IntakeLimits {
    /// Seats: connections with a delivery, open at once. Past this, one makes
    /// way for the next.
    pub open: usize,
    /// Connections that have no seat: they have not sent their head yet, or
    /// ask for something without a body, such as the health check. Past this,
    /// the oldest makes way.
    pub hall: usize,
    /// Connections one client may have open, or all of an IPv6 /48 together.
    pub open_per_client: usize,
    /// Bodies read at once from one client; the rest wait.
    pub reading_per_client: usize,
    /// Bytes that one client's bodies, or those of an IPv6 /48 together, may
    /// hold beside the largest one; past this they wait for one to be done. By
    /// default they have at most half of the memory in all.
    pub held_per_client: usize,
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
            hall: crate::serve::MAX_IN_HALL,
            open_per_client: 64,
            reading_per_client: 8,
            held_per_client: crate::serve::BODY_BUDGET_BYTES / 2 - MAX_PAYLOAD_BYTES,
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
/// for another of the same client. GitHub sends a delivery in one go, so one
/// that takes this long is most likely not from GitHub.
const GRACE: Duration = Duration::from_secs(2);
/// How long a body waits for others of its client: as long as GitHub
/// waits for the answer.
const SHARE_WAIT: Duration = Duration::from_secs(10);
/// Younger than this, a connection makes way only when all are.
const SETTLED: Duration = Duration::from_millis(250);
/// More connections than GitHub opens from one address at once.
const MANY: usize = 32;

/// The address a client is known by: an IPv6 network is a /64.
fn counted_by(ip: IpAddr) -> IpAddr {
    first_bits(ip, 64)
}

/// An IPv6 address without what comes after `bits`; an IPv4 one whole.
fn first_bits(ip: IpAddr, bits: u32) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << (128 - bits)))),
        v4 => v4,
    }
}

/// Whom connections count for together: see [`State::owner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Owner {
    net: IpAddr,
    /// Whether it is one client that sent a good signature.
    proven: bool,
}

/// What a connection is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// Sending its head.
    Head,
    /// Waiting to have its body read. From here on it has a seat.
    Waiting,
    /// Sending its body.
    Reading,
    /// Has sent everything; Rivet is working on the answer. A delivery with a
    /// seat never makes way then: it may be stored already.
    Answering,
    /// Has its answer.
    Answered,
}

#[derive(Debug)]
struct Conn {
    /// Behind a proxy it is the proxy until the head is read.
    client: IpAddr,
    /// Whether it has a seat, or stands in the hall.
    seated: bool,
    /// Whether its thread has read what came, and that was not all of a head.
    /// Before that, the head may be there and wait to be read.
    is_slow: bool,
    stage: Stage,
    since: Instant,
    /// Body bytes held in memory.
    held: usize,
    sock: Option<Arc<TcpStream>>,
    /// Wakes its thread while that waits for its turn.
    turn: Arc<Condvar>,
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
    /// Closed ones whose threads have not given back the memory they held.
    closing: HashMap<u64, usize>,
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
    /// For those that wait to hold more memory: anything may free some. Who
    /// waits for a turn is woken alone, by its own [`Conn::turn`]: hundreds may
    /// wait, and all of them awake at each step of each request would take the
    /// processor from the request.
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
        if s.in_hall().count() >= self.limits.hall {
            let first = s.leaves_hall(now).ok_or(Refused::Busy)?;
            self.close(&mut s, first, now);
        }
        s.next += 1;
        let id = s.next;
        s.conns.insert(
            id,
            Conn {
                client,
                seated: false,
                is_slow: false,
                stage: Stage::Head,
                since: now,
                held: 0,
                sock,
                turn: Arc::default(),
            },
        );
        self.changed.notify_all();
        Ok(id)
    }

    /// The hall is full, and what the next to leave it sent was not read yet. On
    /// a processor that is short of time connections come faster than their
    /// threads get to run, and that one may be a delivery whose head is there. So
    /// nobody is let in until it is read.
    pub(crate) fn is_behind(&self) -> bool {
        let s = self.lock();
        let next = || s.leaves_hall(Instant::now()).and_then(|id| s.conns.get(&id));
        s.in_hall().count() >= self.limits.hall && next().is_some_and(|c| c.stage == Stage::Head && !c.is_slow)
    }

    /// What the connection sent so far is read, and is not all of its head.
    pub(crate) fn is_slow(&self, id: u64) {
        if let Some(c) = self.lock().conns.get_mut(&id) {
            c.is_slow = true;
        }
    }

    /// Notes who a connection really is, once its head says so.
    pub(crate) fn is_from(&self, id: u64, client: IpAddr, now: Instant) -> Result<(), Refused> {
        let client = counted_by(client);
        let mut s = self.lock();
        if s.conns.get(&id).ok_or(Refused::Closed)?.client != client {
            self.room_for_client(&mut s, client, Some(id), now)?;
            s.conns.get_mut(&id).ok_or(Refused::Closed)?.client = client;
        }
        Ok(())
    }

    /// Closes a connection for another, from under its thread, which finds
    /// out at its next read. It gets no answer, so the log says so: it may
    /// have been a delivery.
    fn close(&self, s: &mut State, id: u64, now: Instant) {
        let Some(c) = s.cut_off(id) else { return };
        self.changed.notify_all(); // it may be waiting here, and hold memory
        if self.made_way.add(Some(c.client), now) {
            let (client, stage, open_ms) = (c.client, c.stage, now.saturating_duration_since(c.since).as_millis());
            tracing::warn!(%client, ?stage, open_ms, "closed a connection to make room");
        }
    }

    /// Checks that a client may have one more connection. One of its own
    /// that has not even sent its head goes first.
    fn room_for_client(&self, s: &mut State, client: IpAddr, except: Option<u64>, now: Instant) -> Result<(), Refused> {
        let owner = s.owner(client, now);
        let theirs = || s.conns.iter().filter(|(id, c)| Some(**id) != except && s.is_of(c, owner, now));
        if owner.proven || theirs().count() < self.limits.open_per_client {
            return Ok(());
        }
        let silent = theirs().filter(|(_, c)| c.stage == Stage::Head).map(|(id, _)| *id);
        let oldest = silent.min().ok_or(Refused::TooMany)?;
        self.close(s, oldest, now);
        Ok(())
    }

    /// Gives a connection a seat, if need be that of another.
    fn sit(&self, s: &mut State, id: u64, now: Instant) -> Result<(), Refused> {
        if s.conns.get(&id).ok_or(Refused::Closed)?.seated {
            return Ok(());
        }
        if s.conns.values().filter(|c| c.seated).count() >= self.limits.open {
            let victim = s.makes_way(now).ok_or(Refused::Busy)?;
            self.close(s, victim, now);
        }
        let c = s.conns.get_mut(&id).ok_or(Refused::Closed)?;
        (c.stage, c.seated) = (Stage::Waiting, true);
        Ok(())
    }

    /// Waits until this connection's body may be read.
    pub(crate) fn wait_turn(&self, id: u64, deadline: Instant) -> Result<(), Refused> {
        let mut s = self.lock();
        self.sit(&mut s, id, Instant::now())?;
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
                return Ok(());
            }
            let mut left = deadline.saturating_duration_since(now);
            if left.is_zero() {
                return Err(Refused::Busy);
            }
            if first && s.has_no_more_tries(client, now, &self.limits) {
                // A bad signature is forgotten with time, which wakes nobody.
                let over = s.bad_signatures(client, now, &self.limits) + 1.0 - f64::from(self.limits.bad_signatures);
                left = left.min(self.limits.forget_after.mul_f64(over) + Duration::from_millis(1));
            }
            let turn = s.conns.get(&id).ok_or(Refused::Closed)?.turn.clone();
            s = turn.wait_timeout(s, left).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// Holds `n` more body bytes for a connection. `take` takes them from
    /// the memory all bodies share; when it has too few left, the client
    /// that holds most makes way.
    pub(crate) fn hold(&self, id: u64, n: usize, take: impl Fn() -> bool) -> Result<(), Refused> {
        let mut s = self.lock();
        let share_by = Instant::now() + SHARE_WAIT;
        let mut give_up = Instant::now() + Duration::from_secs(1);
        let mut waiting_for = None;
        loop {
            let now = Instant::now();
            s.conns.get(&id).ok_or(Refused::Closed)?;
            if s.has_its_share(id, n, now, &self.limits) {
                let left = share_by.saturating_duration_since(now);
                if left.is_zero() {
                    return Err(Refused::Busy);
                }
                s = self.changed.wait_timeout(s, left).unwrap_or_else(|p| p.into_inner()).0;
                give_up = Instant::now() + Duration::from_secs(1);
                continue;
            }
            if take() {
                s.conns.get_mut(&id).ok_or(Refused::Closed)?.held += n;
                return Ok(());
            }
            // Others of the one that was closed may have taken what it gave
            // back. Then the next makes way.
            waiting_for = waiting_for.filter(|closed| s.closing.contains_key(closed));
            // What others are about to give back may be enough.
            if waiting_for.is_none() && s.closing.values().sum::<usize>() < n {
                match s.gives_memory(id, n, now) {
                    Some(victim) => {
                        self.close(&mut s, victim, now);
                        waiting_for = Some(victim);
                        give_up = share_by.min(now + Duration::from_secs(1));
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

    /// The answer is sent, and the memory given back.
    pub(crate) fn is_answered(&self, id: u64) {
        let mut s = self.lock();
        s.set(id, Stage::Answered);
        if let Some(c) = s.conns.get_mut(&id) {
            c.held = 0;
        }
        self.changed.notify_all();
    }

    /// The connection is over.
    pub(crate) fn leave(&self, id: u64) {
        let mut s = self.lock();
        s.remove(id);
        s.closing.remove(&id);
        self.changed.notify_all();
    }

    /// Remembers that a connection's client sent a good signature.
    pub(crate) fn good_signature(&self, id: u64, now: Instant) {
        let mut s = self.lock();
        let Some(client) = s.conns.get(&id).map(|c| c.client) else { return };
        s.client(client, now, &self.limits).proven = Some(now);
        s.wake_next(client);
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
        let c = self.remove(id)?;
        if c.held > 0 {
            self.closing.insert(id, c.held);
        }
        if let Some(sock) = &c.sock {
            let _ = sock.shutdown(Shutdown::Both);
        }
        c.turn.notify_all();
        Some(c)
    }

    /// Takes a connection out, which can be a turn for the next of its client.
    fn remove(&mut self, id: u64) -> Option<Conn> {
        let c = self.conns.remove(&id)?;
        self.wake_next(c.client);
        Some(c)
    }

    /// Wakes the first of a client that waits for its turn: no other of them
    /// can have one, and when it does, it wakes the next. A turn hangs on what
    /// the client's connections do, which only [`State::set`] and
    /// [`State::remove`] change, and on what is known of its signatures.
    fn wake_next(&self, client: IpAddr) {
        let waiting = self.conns.iter().filter(|(_, c)| c.client == client && c.stage == Stage::Waiting);
        if let Some((_, first)) = waiting.min_by_key(|(id, _)| **id) {
            first.turn.notify_all();
        }
    }

    /// Changes what a connection does, which can be a turn for the next of its
    /// client. False when it is closed.
    fn set(&mut self, id: u64, stage: Stage) -> bool {
        let Some(c) = self.conns.get_mut(&id) else { return false };
        c.stage = stage;
        let client = c.client;
        self.wake_next(client);
        true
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

    /// Whom a client counts for when one has too much or must make way. One
    /// customer can have an IPv6 /48, which is 65,536 clients, so all of it is
    /// one until a signature was good: then that client stands for itself.
    fn owner(&self, client: IpAddr, now: Instant) -> Owner {
        let proven = self.is_proven(client, now);
        Owner { net: if proven { client } else { first_bits(client, 48) }, proven }
    }

    /// Whether a connection counts for `owner`.
    fn is_of(&self, c: &Conn, owner: Owner, now: Instant) -> bool {
        first_bits(c.client, 48) == first_bits(owner.net, 48) && self.owner(c.client, now) == owner
    }

    fn held_by(&self, owner: Owner, now: Instant) -> usize {
        self.conns.values().filter(|c| self.is_of(c, owner, now)).map(|c| c.held).sum()
    }

    /// Whether the bodies of this one's owner hold so much that it has to
    /// wait to hold `n` bytes more. The largest never waits, so there is always
    /// one that goes on.
    fn has_its_share(&self, id: u64, n: usize, now: Instant, l: &IntakeLimits) -> bool {
        let Some(this) = self.conns.get(&id) else { return false };
        let owner = self.owner(this.client, now);
        let others = self.conns.iter().filter(|(o, c)| **o != id && self.is_of(c, owner, now));
        let others = others.map(|(_, c)| c.held);
        let (sum, largest) = others.fold((0, 0), |(sum, largest), held| (sum + held, held.max(largest)));
        let is_largest = this.held + n > largest;
        !is_largest && sum - largest + this.held + n > l.held_per_client && !owner.proven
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

    fn in_hall(&self) -> impl Iterator<Item = (&u64, &Conn)> {
        self.conns.iter().filter(|(_, c)| !c.seated)
    }

    /// Who leaves the hall for the next: the oldest of those that have their
    /// answer, else the oldest one of a stranger, else of all.
    fn leaves_hall(&self, now: Instant) -> Option<u64> {
        let answered = self.in_hall().filter(|(_, c)| c.stage == Stage::Answered).map(|(id, _)| *id).min();
        let next = || self.in_hall().map(|(id, c)| (self.is_proven(c.client, now), *id)).min().map(|(_, id)| id);
        answered.or_else(next)
    }

    /// The seat to clear for a newcomer. Those of trusted clients come last,
    /// after every stranger's: nor do they count when strangers are compared.
    fn makes_way(&self, now: Instant) -> Option<u64> {
        // Nobody waits for one that has its answer.
        let done = self.conns.iter().filter(|(_, c)| c.seated && c.stage == Stage::Answered).map(|(id, _)| *id).min();
        // The newest go last: a burst from an address GitHub has not used
        // since the start is that of a client with most, until the signature
        // of its first delivery is checked. But when two clients have far more
        // than the one that was there before them, at least one of them is no
        // such burst, and that one may be a delivery that takes a moment.
        let mut has: HashMap<Owner, usize> = HashMap::new();
        let owners = self.conns.values().filter(|c| c.seated).map(|c| self.owner(c.client, now));
        owners.filter(|o| !o.proven).for_each(|o| *has.entry(o).or_default() += 1);
        let mut most: Vec<usize> = has.values().copied().collect();
        most.sort_unstable();
        let second = most.iter().rev().nth(1).copied().unwrap_or(0);
        let old = |c: &Conn| now.saturating_duration_since(c.since) >= SETTLED;
        let settled = |c: &Conn| old(c) && 2 * has[&self.owner(c.client, now)] >= second;
        let long_here = || self.takes_most(now, false, settled, |_| 1);
        let any = |proven| self.takes_most(now, proven, |_| true, |_| 1);
        done.or_else(long_here).or_else(|| self.of_the_crowd(now)).or_else(|| any(false)).or_else(|| any(true))
    }

    /// When all are new and the seats are taken by a crowd of addresses with
    /// one or two each, that burst would still go first. So the oldest goes:
    /// then each has at least the time in which as many others come as there
    /// are seats. `None` if there is no such crowd, and one address cannot
    /// make one, or if someone in it has far more than the others.
    fn of_the_crowd(&self, now: Instant) -> Option<u64> {
        let mut has: HashMap<Owner, usize> = HashMap::new();
        let mut oldest = None;
        for (id, c) in &self.conns {
            if c.seated && c.stage != Stage::Answering && !self.is_proven(c.client, now) {
                *has.entry(self.owner(c.client, now)).or_default() += 1;
                oldest = Some(oldest.map_or(*id, |o: u64| o.min(*id)));
            }
        }
        let (all, most) = (has.values().sum::<usize>(), has.values().copied().max().unwrap_or(0));
        // Without the one with most, which may be GitHub.
        let one_or_two_each = all - most <= 2 * has.len();
        let is_crowd = one_or_two_each && most <= MANY.min(all / 2);
        oldest.filter(|_| is_crowd)
    }

    /// The connection to close for another: the oldest of the owner whose
    /// connections (those that `among` picks) add up to most by `weight`,
    /// among strangers or, if `proven`, among trusted clients. One that Rivet is
    /// answering never makes way, and one of a trusted client not at once.
    fn takes_most(
        &self,
        now: Instant,
        proven: bool,
        among: impl Fn(&Conn) -> bool,
        weight: impl Fn(&Conn) -> usize,
    ) -> Option<u64> {
        let mut sums: HashMap<Owner, (usize, u64)> = HashMap::new();
        for (id, c) in &self.conns {
            let waited = now.saturating_duration_since(c.since) >= GRACE;
            if !c.seated || c.stage == Stage::Answering || proven && !waited {
                continue;
            }
            let owner = self.owner(c.client, now);
            if owner.proven != proven || !among(c) {
                continue;
            }
            let sum = sums.entry(owner).or_insert((0, *id));
            *sum = (sum.0 + weight(c), sum.1.min(*id));
        }
        sums.into_values().max_by_key(|(sum, id)| (*sum, std::cmp::Reverse(*id))).map(|(_, id)| id)
    }

    /// Whom to take memory from for `n` bytes more of connection `id`. First
    /// the stranger that holds most, for a stranger only if that is more than
    /// its own client would hold. Then a trusted client, for a stranger only
    /// when no other stranger holds any, one of its own included. Else an older
    /// one of its own that is slow.
    fn gives_memory(&self, id: u64, n: usize, now: Instant) -> Option<u64> {
        let client = self.conns.get(&id)?.client;
        let owner = self.owner(client, now);
        let mine = self.held_by(owner, now) + n;
        let most = |proven| {
            let victim = self.takes_most(now, proven, |c| c.client != client && c.held > 0, |c| c.held);
            let holds = |c: &Conn| self.held_by(self.owner(c.client, now), now);
            victim.filter(|v| owner.proven || self.conns.get(v).is_some_and(|c| holds(c) > mine))
        };
        // Never for an even slower one of its own.
        let own = || {
            let slow = |c: &Conn| c.stage != Stage::Answering && now.saturating_duration_since(c.since) >= GRACE;
            let own = self.conns.iter().filter(|(o, c)| c.client == client && **o < id && c.held > 0 && slow(c));
            own.map(|(id, _)| *id).min()
        };
        let trusted = || {
            let strangers = self.conns.iter().any(|(o, c)| *o != id && c.held > 0 && !self.is_proven(c.client, now));
            most(true).filter(|_| owner.proven || !strangers)
        };
        most(false).or_else(trusted).or_else(own)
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
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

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

    /// A connection from `who` that has sent its head and gets a seat.
    fn comes(g: &Gate, who: &str, now: Instant) -> u64 {
        let id = g.enter(ip(who), None, now).unwrap();
        g.sit(&mut g.lock(), id, now).unwrap();
        id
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
        let many: Vec<u64> = [1, 2, 3, 3, 2, 1, 1, 2, 3, 1].map(|n| comes(&g, &format!("192.0.2.{n}"), now)).to_vec(); // .1 has four
        comes(&g, "198.51.100.1", now);
        assert!(!open(&g).contains(&many[0]), "the oldest of .1");
        assert_eq!(open(&g).len(), 10);
        // One being answered is never closed: its delivery may be stored.
        let g = Gate::new(IntakeLimits { open: 2, ..small() });
        let (a, b) = (comes(&g, "192.0.2.1", now), comes(&g, "192.0.2.1", now));
        g.has_sent_all(a);
        let c = comes(&g, "192.0.2.3", now);
        assert_eq!(open(&g), [a, c]);
        assert!(g.client_of(b).is_none());
        g.has_sent_all(c);
        // Nothing may go: others come as far as the hall, where the health
        // check is answered, and a delivery is not read.
        let next = g.enter(ip("198.51.100.1"), None, now).unwrap();
        assert_eq!(turn(&g, next), Err(Refused::Busy));
        assert!(g.has_sent_all(next), "one with no body goes on");
        g.leave(a);
        assert_eq!(turn(&g, g.enter(ip("198.51.100.2"), None, now).unwrap()), Ok(()), "there is room again");
    }

    #[test]
    fn a_client_that_signed_well_is_not_limited_and_goes_last() {
        let g = Gate::new(small());
        let now = Instant::now();
        let github = ip("192.0.2.1");
        let first = comes(&g, "192.0.2.1", now);
        turn(&g, first).unwrap();
        g.good_signature(first, now);
        // Someone else's webhook, sent by GitHub from the same address.
        (0..100).for_each(|_| {
            g.bad_signature(first, now);
        });
        let ids: Vec<u64> = (0..8).map(|_| comes(&g, "192.0.2.1", now)).collect();
        ids.iter().for_each(|id| turn(&g, *id).unwrap());
        // The server is full: a stranger's only connection goes, not one of
        // GitHub's nine.
        let stranger = comes(&g, "192.0.2.2", now);
        comes(&g, "192.0.2.3", now);
        assert!(!open(&g).contains(&stranger));
        // Nor when GitHub's have been open for long.
        let later = now + GRACE;
        comes(&g, "192.0.2.4", later);
        assert_eq!(open(&g)[..9], [&[first], &ids[..]].concat());
        // Unless there is no stranger, and one has been open longer than
        // GitHub would wait.
        let g = Gate::new(IntakeLimits { open: 1, ..small() });
        let slow = comes(&g, "192.0.2.1", now);
        g.good_signature(slow, now);
        let next = g.enter(github, None, now).unwrap();
        assert_eq!(g.sit(&mut g.lock(), next, now), Err(Refused::Busy));
        assert_eq!(g.sit(&mut g.lock(), next, now + GRACE), Ok(()));
        assert!(!open(&g).contains(&slow));
        assert!(!g.lock().is_proven(github, now + PROVEN_FOR));
    }

    /// GitHub is known for a day after a good signature, and each good one
    /// begins that day anew: docs/self-hosting.md says so.
    #[test]
    fn trust_lasts_a_day_from_the_last_good_signature() {
        let g = Gate::new(small());
        let hours = |h: u64| Duration::from_secs(h * 3600);
        let (now, github) = (Instant::now(), ip("192.0.2.1"));
        let id = g.enter(github, None, now).unwrap();
        g.good_signature(id, now);
        assert!(g.lock().is_proven(github, now + hours(23)));
        assert!(!g.lock().is_proven(github, now + hours(24)));
        g.good_signature(id, now + hours(20));
        assert!(g.lock().is_proven(github, now + hours(43)));
        assert!(!g.lock().is_proven(github, now + hours(44)));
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

    /// What each of `ids` was told that waits for its turn while `then` happens
    /// to the gate. Who is not told within ten seconds is missing.
    fn told(g: &Gate, ids: &[u64], then: impl FnOnce()) -> Vec<(u64, Result<(), Refused>)> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            for id in ids {
                let tx = tx.clone();
                s.spawn(move || tx.send((*id, g.wait_turn(*id, Instant::now() + Duration::from_secs(20)))));
                // Once it says so, it waits: it lets go of the lock only then.
                while g.lock().conns.get(id).is_none_or(|c| c.stage != Stage::Waiting) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let end = Instant::now() + Duration::from_secs(10);
            then();
            assert!(Instant::now() < end, "nobody was woken meanwhile");
            let next = || rx.recv_timeout(end.saturating_duration_since(Instant::now())).ok();
            let mut all: Vec<_> = std::iter::from_fn(next).take(ids.len()).collect();
            all.sort_unstable_by_key(|(id, _)| *id);
            g.close_unfinished(); // or a thread that nobody woke is waited for
            all
        })
    }

    /// Each waits alone, so whatever makes room for the next of a client has to
    /// wake it.
    #[test]
    fn whoever_has_a_turn_is_woken_at_once() {
        let gate = || {
            let g = Gate::new(small());
            let ids: Vec<u64> = (0..4).map(|_| g.enter(ip("192.0.2.1"), None, Instant::now()).unwrap()).collect();
            turn(&g, ids[0]).unwrap();
            turn(&g, ids[1]).unwrap();
            (g, ids)
        };
        let now = Instant::now();
        let close = |g: &Gate, id| g.close(&mut g.lock(), id, now);
        type Step = (&'static str, fn(&Gate, u64));
        let one_is_done: [Step; 4] = [
            ("has sent all", |g, id| assert!(g.has_sent_all(id))),
            ("is answered before its end", |g, id| g.is_answered(id)),
            ("is gone", |g, id| g.leave(id)),
            ("is closed for another", |g, id| g.close(&mut g.lock(), id, Instant::now())),
        ];
        for (what, step) in one_is_done {
            let (g, ids) = gate();
            let both = told(&g, &ids[2..], || {
                step(&g, ids[0]);
                while g.lock().conns[&ids[2]].stage == Stage::Waiting {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert_eq!(g.lock().conns[&ids[3]].stage, Stage::Waiting, "only one has a turn");
                step(&g, ids[1]);
            });
            assert_eq!(both, [(ids[2], Ok(())), (ids[3], Ok(()))], "one that {what}");
        }
        // The one in front is closed while it waits: it hears of it, and the
        // next is in front.
        let (g, ids) = gate();
        let both = told(&g, &ids[2..], || {
            close(&g, ids[2]);
            g.leave(ids[0]);
        });
        assert_eq!(both, [(ids[2], Err(Refused::Closed)), (ids[3], Ok(()))]);
        // The one in front gives up, and there is room before it has its answer.
        let (g, ids) = gate();
        assert_eq!(turn(&g, ids[2]), Err(Refused::Busy));
        g.leave(ids[0]);
        assert_eq!(told(&g, &ids[3..], || g.is_answered(ids[2])), [(ids[3], Ok(()))]);
        // A good signature lifts the limit for all that wait.
        let (g, ids) = gate();
        let both = told(&g, &ids[2..], || g.good_signature(ids[0], now));
        assert_eq!(both, [(ids[2], Ok(())), (ids[3], Ok(()))]);
        // The end of the server.
        let (g, ids) = gate();
        let both = told(&g, &ids[2..], || {
            g.close_unfinished();
        });
        assert_eq!(both, [2, 3].map(|i| (ids[i], Err(Refused::Closed))));
    }

    /// Time alone brings on a turn when a bad signature is forgotten, and it
    /// comes right then: most of that time is over when the wait begins.
    #[test]
    fn a_turn_comes_when_a_bad_signature_is_forgotten() {
        let limits = IntakeLimits { bad_signatures: 1, forget_after: Duration::from_secs(600), ..small() };
        let g = Gate::new(limits);
        let now = Instant::now();
        let ids: Vec<u64> = (0..2).map(|_| g.enter(ip("192.0.2.1"), None, now).unwrap()).collect();
        turn(&g, ids[0]).unwrap();
        g.bad_signature(ids[0], now);
        g.lock().clients.get_mut(&ip("192.0.2.1")).unwrap().bad = 1.0 / 600.0; // a second is left
        assert_eq!(told(&g, &ids[1..], || {}), [(ids[1], Ok(()))]);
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

    /// A server behind the proxy, and a way for a connection to come in with
    /// its head.
    fn full_size(now: Instant) -> (Gate, impl Fn(&Gate, String) -> u64) {
        let g = Gate::new(IntakeLimits { behind_fly: true, ..IntakeLimits::default() });
        (g, move |g: &Gate, from: String| {
            let id = g.enter(ip("172.16.0.1"), None, now).unwrap();
            if g.is_from(id, ip(&from), now).and_then(|()| g.sit(&mut g.lock(), id, now)).is_err() {
                g.leave(id); // it has too many
            }
            id
        })
    }

    /// A burst that is a third of all there is, in the midst of strangers, all
    /// of them new.
    #[test]
    fn a_burst_among_newcomers_loses_none() {
        let g = Gate::new(IntakeLimits { open: 30, ..IntakeLimits::default() });
        let now = Instant::now();
        let strangers = |from: usize, to: usize| (from..to).for_each(|i| _ = comes(&g, &format!("10.0.0.{i}"), now));
        strangers(0, 20);
        let burst: Vec<u64> = (0..10).map(|_| comes(&g, "192.0.2.1", now)).collect();
        strangers(20, 40);
        let left = open(&g);
        assert!(burst.iter().all(|id| left.contains(id)), "{burst:?} not in {left:?}");
        // But one with more than half of the seats takes no more from others.
        let g = Gate::new(IntakeLimits { open: 10, ..IntakeLimits::default() });
        let github = comes(&g, "192.0.2.1", now);
        (0..20).for_each(|_| _ = comes(&g, "203.0.113.7", now));
        assert!(open(&g).contains(&github));
    }

    /// Every place is taken by somebody new, as when a flood from many
    /// addresses is faster than `settled`. A burst that has only just begun is
    /// not what goes, with one or two for each of them.
    #[test]
    fn in_a_crowd_of_newcomers_the_oldest_makes_way() {
        for each in [1, 2] {
            let (g, enter) = full_size(Instant::now());
            // The oldest of all is being stored: that one stays.
            let stored = enter(&g, "192.0.2.9".into());
            assert!(g.has_sent_all(stored));
            let crowd = |from: usize, to: usize| {
                (from..to).map(|i| enter(&g, format!("10.0.{}.{}", i / each / 200, i / each % 200))).collect::<Vec<_>>()
            };
            let before = crowd(0, 239);
            let burst: Vec<u64> = (0..20).map(|_| enter(&g, "192.0.2.1".into())).collect();
            crowd(240, 470);
            let left = open(&g);
            assert!(left.contains(&stored));
            assert!(burst.iter().all(|id| left.contains(id)), "{each}: {burst:?} not in {left:?}");
            assert_eq!(before.iter().filter(|id| left.contains(id)).count(), 256 - 1 - 20 - 230);
        }
    }

    /// However it splits them between silent ones and those that say who they
    /// are.
    #[test]
    fn one_address_never_pushes_out_who_has_less() {
        let now = Instant::now();
        for silent in (0..=600).step_by(20) {
            let (g, enter) = full_size(now);
            (0..silent).for_each(|_| _ = g.enter(ip("172.16.0.1"), None, now).unwrap());
            let github = enter(&g, "192.0.2.1".into());
            (0..400).for_each(|_| _ = enter(&g, "203.0.113.7".into()));
            assert!(open(&g).contains(&github), "{silent} silent ones");
        }
    }

    /// The same when one address is behind the flood: then the oldest would
    /// soon be GitHub's. That is so however many GitHub has, as long as
    /// someone has more.
    #[test]
    fn when_all_are_new_an_address_with_many_makes_way_before_the_oldest() {
        for github_has in [1, 20, 40] {
            let (g, enter) = full_size(Instant::now());
            let enter = |from: String| enter(&g, from);
            let burst: Vec<u64> = (0..github_has).map(|_| enter("192.0.2.1".into())).collect();
            for i in 0..120 {
                enter(format!("198.51.100.{i}"));
            }
            for _ in 0..500 {
                enter("203.0.113.7".into());
            }
            let left = open(&g);
            assert_eq!(left.len(), 120 + github_has + 64);
            assert!(burst.iter().all(|id| left.contains(id)), "{github_has}: {left:?}");
            // Strangers with one each take its places first.
            for i in 0..50 {
                enter(format!("198.51.101.{i}"));
            }
            let left = open(&g);
            assert!(burst.iter().all(|id| left.contains(id)), "{github_has} and strangers: {left:?}");
        }
    }

    /// A delivery that takes a moment is soon older than all of a quick flood
    /// from several addresses. It has one connection, and they have more.
    #[test]
    fn a_slow_delivery_stays_among_clients_that_have_more() {
        let now = Instant::now();
        let g = Gate::new(IntakeLimits { open: 21, open_per_client: 10, ..small() });
        let before = now.checked_sub(SETTLED).unwrap();
        let github = comes(&g, "192.0.2.1", before);
        for i in 0..40 {
            comes(&g, &format!("203.0.113.{}", i % 3), now);
        }
        assert!(open(&g).contains(&github));
    }

    /// Pseudo-random, the same on every run.
    struct Dice(u64);

    impl Dice {
        fn upto(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % n.max(1)
        }

        fn of<T: Copy>(&mut self, all: &[T]) -> T {
            all[self.upto(all.len())]
        }
    }

    fn ipv4(i: usize) -> String {
        format!("10.1.{}.{}", i / 200, i % 200)
    }

    /// In network `i` of an IPv6 /48.
    fn network(i: usize) -> String {
        format!("2001:db8:7:{i:x}::1")
    }

    /// A second and a half of a flood from `addresses` addresses, each the
    /// `address` of its number, with bursts from GitHub's in between, which are
    /// not known yet. Returns how many of its deliveries there were and how many
    /// were cut off.
    fn mix(seed: u64, addresses: usize, address: fn(usize) -> String, bursts: &[usize]) -> (usize, usize) {
        let mut d = Dice(seed);
        // What the flood is made of, for each ms: connections that say nothing
        // (up to so many at once), and those that do, a few or many at a time.
        let silent: usize = d.of(&[0, 100, 200, 230, 245, 300, 600]);
        let stays = d.of(&[100, 900, 1500, 1900, 4000]);
        let (every, at_once) = (d.of(&[1, 2, 5, 9]), d.of(&[1, 1, 3, 10]));
        let slow = d.of(&[5, 100, 1000, 3000]);
        let mut github = Vec::new(); // when, from where, how long
        for burst in 0..d.upto(6) + 1 {
            let (at, from) = (300 + 200 * burst + d.upto(50), d.upto(3));
            let takes = d.of(&[20, 100, 200, 400]);
            github.extend((0..d.of(bursts)).map(|i| (at + i / 8, from, takes)));
        }
        let g = Gate::new(IntakeLimits { behind_fly: true, ..IntakeLimits::default() });
        let start = Instant::now();
        // By when it happens: the head is there, or it is over.
        let mut heads: Vec<(usize, u64, String, usize)> = Vec::new();
        let mut ends: Vec<(usize, u64, bool)> = Vec::new();
        let (mut quiet, mut lost): (Vec<u64>, usize) = (Vec::new(), 0);
        for ms in 0..1900 {
            let now = start + Duration::from_millis(ms as u64);
            let open_one = |g: &Gate| g.enter(ip("172.16.0.1"), None, now).unwrap();
            if ms < 1500 {
                quiet.retain(|id| g.client_of(*id).is_some());
                for _ in 0..silent.saturating_sub(quiet.len()).min(if ms == 0 { 256 } else { 5 }) {
                    let id = open_one(&g);
                    quiet.push(id);
                    ends.push((ms + stays, id, false));
                }
                if ms % every == 0 {
                    for _ in 0..at_once {
                        let from = address(d.upto(addresses));
                        heads.push((ms + d.upto(3), open_one(&g), from, slow));
                    }
                }
            }
            for (_, from, takes) in github.iter().filter(|(at, ..)| *at == ms) {
                heads.push((ms + 1 + d.upto(3), open_one(&g), format!("192.0.2.{from}"), *takes));
            }
            heads.retain(|(at, id, from, takes)| {
                if *at > ms {
                    return true;
                }
                let github = from.starts_with("192.");
                let place = g.is_from(*id, ip(from), now).and_then(|()| g.sit(&mut g.lock(), *id, now)).is_ok();
                match place {
                    true => ends.push((ms + takes, *id, github)),
                    false => {
                        g.leave(*id);
                        lost += usize::from(github);
                    }
                }
                false
            });
            ends.retain(|(at, id, github)| {
                if *at <= ms {
                    lost += usize::from(*github && !g.has_sent_all(*id));
                    if *github {
                        g.good_signature(*id, now);
                    }
                    g.leave(*id);
                }
                *at > ms
            });
        }
        (github.len(), lost)
    }

    /// Whatever one address sends, or one customer from all of an IPv6 /48, it
    /// costs GitHub nothing. What forty send costs none that comes alone.
    #[test]
    fn no_flood_from_one_address_costs_a_delivery() {
        let mixes = std::env::var("RIVET_MIXES").ok().and_then(|n| n.parse().ok()).unwrap_or(14);
        for seed in 0..mixes {
            let every = &[1, 1, 3, 10, 20][..];
            std::thread::scope(|t| {
                for (addresses, address, bursts) in
                    [(1, ipv4 as fn(usize) -> String, every), (1 << 16, network, every), (40, ipv4, &[1])]
                {
                    t.spawn(move || {
                        let (deliveries, lost) = mix(seed, addresses, address, bursts);
                        assert_eq!(lost, 0, "seed {seed}, {addresses} addresses: of {deliveries}");
                    });
                }
            });
        }
    }

    /// Two that nobody knows have half each, however they spread it, so
    /// neither has to make way for the other.
    #[test]
    fn one_client_holds_half_of_the_memory_at_most() {
        let g = Gate::new(IntakeLimits { open_per_client: 64, ..IntakeLimits::default() });
        let now = Instant::now();
        let half = crate::serve::BODY_BUDGET_BYTES / 2;
        let step = 1024 * 1024;
        let grow = |id: u64| {
            let mut s = g.lock();
            let may = !s.has_its_share(id, step, now, &g.limits) && s.conns[&id].held < MAX_PAYLOAD_BYTES;
            s.conns.get_mut(&id).unwrap().held += if may { step } else { 0 };
            may
        };
        let mut d = Dice(7);
        for _ in 0..20 {
            // Some begin only when others hold much already.
            let ids: Vec<u64> = (0..8).map(|_| comes(&g, "203.0.113.7", now)).collect();
            (0..400).for_each(|_| _ = grow(ids[d.upto(8)]));
            let held = g.lock().held_by(Owner { net: ip("203.0.113.7"), proven: false }, now);
            assert!(held > half - 2 * step && held <= half, "{held}");
            // Whatever the rest waits for can always go on.
            let largest = *ids.iter().max_by_key(|id| g.lock().conns[id].held).unwrap();
            while g.lock().conns[&largest].held < MAX_PAYLOAD_BYTES {
                assert!(grow(largest));
            }
            // GitHub's wait only until its first signature is checked.
            let waits = *ids.iter().find(|id| **id != largest && !grow(**id)).unwrap();
            g.good_signature(waits, now);
            assert!(grow(waits));
            g.lock().clients.clear();
            ids.iter().for_each(|id| g.leave(*id));
        }
    }

    /// Each of its networks has one connection, fewer than a burst from GitHub
    /// before its first signature is checked. That holds for new ones and for
    /// those that have been there for a while.
    #[test]
    fn one_ipv6_customer_with_many_networks_makes_way_first() {
        let now = Instant::now();
        for since in [now, now.checked_sub(GRACE).unwrap()] {
            let g = Gate::new(IntakeLimits { open: 28, open_per_client: 20, ..IntakeLimits::default() });
            let burst: Vec<u64> = (0..10).map(|_| comes(&g, "192.0.2.1", since)).collect();
            let many: Vec<u64> = (0..18).map(|i| comes(&g, &network(i), since)).collect();
            (0..3).for_each(|i| _ = comes(&g, &format!("198.51.100.{i}"), since));
            let left = open(&g);
            assert!(burst.iter().all(|id| left.contains(id)), "{burst:?} not in {left:?}");
            assert_eq!(many.iter().filter(|id| left.contains(id)).count(), 15);
        }
        // With good signatures they are clients that stand for themselves.
        let old = now.checked_sub(GRACE).unwrap();
        let g = Gate::new(IntakeLimits { open: 7, ..small() });
        let ids = [1, 1, 2, 2].map(network).into_iter().chain(["192.0.2.1"; 3].map(String::from)).map(|from| {
            let id = comes(&g, &from, old);
            g.good_signature(id, now);
            id
        });
        let ids: Vec<u64> = ids.collect();
        let next = comes(&g, "198.51.100.1", now);
        assert_eq!(open(&g), [&ids[..4], &ids[5..], &[next]].concat());
    }

    /// The limits for one client, in connections and in memory, hold for all of
    /// a /48. A network whose signature was good has none of them, nor does it
    /// count for the others, even the first one, whose address is that of all.
    #[test]
    fn an_ipv6_customer_has_no_more_than_one_client() {
        let g = Gate::new(IntakeLimits { held_per_client: 10, ..small() });
        let now = Instant::now();
        let known = comes(&g, &network(0), now);
        g.good_signature(known, now);
        let ids: Vec<u64> = (1..=4).map(|i| comes(&g, &network(i), now)).collect();
        assert_eq!(g.enter(ip(&network(5)), None, now), Err(Refused::TooMany));
        assert!(g.enter(ip("2001:db8:8::1"), None, now).is_ok(), "another customer");
        (0..5).for_each(|_| _ = g.enter(ip(&network(0)), None, now).unwrap());
        g.hold(known, 90, || true).unwrap();
        g.hold(ids[0], 20, || true).unwrap();
        g.hold(ids[1], 10, || true).unwrap();
        let waits = |id: u64| g.lock().has_its_share(id, 1, now, &g.limits);
        assert!(waits(ids[1]) && waits(ids[2]) && !waits(ids[0]) && !waits(known));
        g.leave(known);
        // Together they hold more than GitHub, though none of them does.
        let github = comes(&g, "192.0.2.1", now);
        g.hold(github, 15, || true).unwrap();
        g.lock().conns.get_mut(&ids[0]).unwrap().held = 10;
        let full = AtomicBool::new(true);
        std::thread::scope(|t| {
            t.spawn(|| {
                let until = Instant::now() + Duration::from_secs(5);
                while g.client_of(ids[0]).is_some() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(1));
                }
                full.store(false, SeqCst);
            });
            g.hold(github, 2, || !full.load(SeqCst)).unwrap();
        });
        assert!(!open(&g).contains(&ids[0]));
    }

    /// Someone makes way for GitHub, and another body of the same client is
    /// quicker to take what that gives back. Then that one makes way too.
    #[test]
    fn memory_that_another_was_quicker_to_take_is_cleared_again() {
        let g = Gate::new(small());
        let now = Instant::now();
        let (a, b) = (comes(&g, "203.0.113.7", now), comes(&g, "203.0.113.7", now));
        for id in [a, b] {
            g.lock().conns.get_mut(&id).unwrap().held = 40;
        }
        let github = comes(&g, "192.0.2.1", now);
        let free = AtomicBool::new(false);
        let gone = |id| {
            let until = Instant::now() + Duration::from_secs(5);
            while g.client_of(id).is_some() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        std::thread::scope(|t| {
            t.spawn(|| {
                gone(a);
                g.lock().conns.get_mut(&b).unwrap().held = 80;
                g.leave(a);
                gone(b);
                free.store(true, SeqCst);
                g.leave(b);
            });
            assert_eq!(g.hold(github, 20, || free.load(SeqCst)), Ok(()));
        });
    }

    /// It waits for its share longer than anyone waits for memory, and then
    /// has the whole time for that too.
    #[test]
    fn waiting_for_its_share_does_not_count_as_waiting_for_memory() {
        let g = Gate::new(IntakeLimits { held_per_client: 10, ..small() });
        let now = Instant::now();
        let ids = [1, 2, 3].map(|_| comes(&g, "192.0.2.1", now));
        for (id, held) in ids.iter().zip([40, 10, 0]) {
            g.lock().conns.get_mut(id).unwrap().held = held;
        }
        let free = AtomicBool::new(false);
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(Duration::from_millis(1200));
                g.leave(ids[1]);
                std::thread::sleep(Duration::from_millis(300));
                free.store(true, SeqCst);
            });
            assert_eq!(g.hold(ids[2], 5, || free.load(SeqCst)), Ok(()));
        });
    }

    /// Of a full hall, one that has its answer goes, then the oldest. The server
    /// waits while that one was not read yet: its head may be there. One that
    /// came later never goes in its place, however slow it is, or a delivery
    /// whose head comes a moment after it would.
    #[test]
    fn nobody_leaves_the_hall_before_what_it_sent_is_read() {
        let g = Gate::new(IntakeLimits { behind_fly: true, hall: 4, ..small() });
        let now = Instant::now();
        let enters = || g.enter(ip("172.16.0.1"), None, now).unwrap();
        let first = [0; 3].map(|_| enters());
        assert!(!g.is_behind(), "there is room");
        let ids = [first[0], first[1], first[2], enters()];
        g.is_slow(ids[3]);
        assert!(g.is_behind());
        g.is_answered(ids[2]);
        assert!(!g.is_behind());
        let next = enters();
        assert_eq!(open(&g), [ids[0], ids[1], ids[3], next]);
        assert!(g.is_behind());
        g.is_slow(ids[0]);
        assert!(!g.is_behind());
        let last = enters();
        assert_eq!(open(&g), [ids[1], ids[3], next, last]);
        g.has_sent_all(ids[1]); // the health check, say
        assert!(!g.is_behind());
    }

    /// Nobody waits for it any more. So it makes way before one that is still
    /// sending, however good its client's signature was.
    #[test]
    fn one_that_has_its_answer_makes_way_first() {
        let g = Gate::new(IntakeLimits { open: 3, ..small() });
        let now = Instant::now();
        let old = now.checked_sub(GRACE).unwrap();
        let (sends, done) = (comes(&g, "192.0.2.1", old), comes(&g, "192.0.2.2", now));
        g.good_signature(done, now);
        g.hold(done, 90, || true).unwrap();
        g.has_sent_all(done);
        g.is_answered(done);
        assert_eq!(g.lock().conns[&done].held, 0);
        let more = ["192.0.2.3", "192.0.2.4"].map(|who| comes(&g, who, now));
        assert_eq!(open(&g), [sends, more[0], more[1]]);
    }

    /// A client with most makes way with what has been there for a quarter of
    /// a second, and a burst that just came from another waits for its first
    /// signature, though it has more.
    #[test]
    fn a_new_burst_goes_after_what_has_been_there_for_longer() {
        let g = Gate::new(IntakeLimits { open: 12, open_per_client: 12, ..small() });
        let now = Instant::now();
        let before = |ago| now.checked_sub(ago).unwrap();
        let settled: Vec<u64> = (0..3).map(|_| comes(&g, "203.0.113.7", before(SETTLED))).collect();
        let burst: Vec<u64> = (0..9).map(|_| comes(&g, "192.0.2.1", before(SETTLED / 2))).collect();
        (0..3).for_each(|i| _ = comes(&g, &format!("198.51.100.{i}"), now));
        let left = open(&g);
        assert!(burst.iter().all(|id| left.contains(id)) && !settled.iter().any(|id| left.contains(id)), "{left:?}");
    }

    #[test]
    fn whoever_holds_most_memory_makes_way() {
        let g = Gate::new(small());
        let now = Instant::now();
        let left = std::sync::atomic::AtomicUsize::new(100);
        use SeqCst;
        let take = |n: usize| {
            let left = &left;
            move || left.fetch_update(SeqCst, SeqCst, |l| l.checked_sub(n)).is_ok()
        };
        let (big, small) = (comes(&g, "192.0.2.1", now), comes(&g, "192.0.2.2", now));
        g.hold(big, 90, take(90)).unwrap();
        assert_eq!(g.hold(big, 20, take(20)), Err(Refused::Busy), "nobody else to take from");
        // The thread of the closed connection gives back what it held.
        let give_back = |id: u64, n: usize| {
            let until = Instant::now() + Duration::from_secs(5);
            while g.client_of(id).is_some() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            left.fetch_add(n, SeqCst);
            g.leave(id);
        };
        std::thread::scope(|s| {
            s.spawn(|| give_back(big, 90));
            g.hold(small, 20, take(20)).unwrap();
        });
        assert_eq!(open(&g), [small]);
        // What a closed one is about to give back is worth waiting for, with
        // nobody left to take from.
        let last = comes(&g, "192.0.2.6", now);
        g.hold(last, 80, take(80)).unwrap();
        g.close(&mut g.lock(), last, now);
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(SOON);
                give_back(last, 80);
            });
            g.hold(small, 10, take(10)).unwrap();
        });
        g.lock().conns.get_mut(&small).unwrap().held -= 10;
        left.fetch_add(10, SeqCst);
        // Nor does a stranger who wants more push out one who holds less.
        let greedy = comes(&g, "192.0.2.3", now);
        g.hold(greedy, 80, take(80)).unwrap();
        assert_eq!(g.hold(greedy, 10, take(10)), Err(Refused::Busy));
        // One that holds nothing yet waits a moment for one about to be done.
        let new = comes(&g, "192.0.2.5", now);
        std::thread::scope(|t| {
            t.spawn(|| {
                std::thread::sleep(SOON);
                left.fetch_add(90, SeqCst);
            });
            g.hold(new, 90, take(90)).unwrap();
        });
        g.leave(new);
        // GitHub gets what it needs.
        let github = comes(&g, "192.0.2.4", now);
        g.good_signature(github, now);
        std::thread::scope(|s| {
            s.spawn(|| give_back(greedy, 80));
            g.hold(github, 60, take(60)).unwrap();
        });
        assert_eq!(open(&g), [small, github]);
        // Not even its own unfinished deliveries stand in its way for long.
        let long_ago = now.checked_sub(GRACE).unwrap();
        let (stuck, next) = (comes(&g, "192.0.2.4", long_ago), comes(&g, "192.0.2.4", now));
        g.hold(stuck, 20, take(20)).unwrap();
        g.leave(small);
        std::thread::scope(|s| {
            s.spawn(|| give_back(stuck, 20));
            g.hold(next, 10, take(10)).unwrap();
        });
        assert_eq!(open(&g), [github, next]);
    }

    /// However slow they are and however many they have, trusted clients lose no
    /// seat while a stranger has one.
    #[test]
    fn a_seat_of_a_trusted_client_goes_after_every_strangers() {
        let start = Instant::now();
        let github = ["192.0.2.1", "192.0.2.2", "2001:db8:1::1"];
        // Strangers with one seat each, with a few, and one with many; long
        // here, and just come.
        for (each, after) in
            [(1, GRACE), (3, GRACE), (12, GRACE), (1, SETTLED), (1, Duration::ZERO), (12, Duration::ZERO)]
        {
            let g = Gate::new(IntakeLimits { open: 30, open_per_client: 100, ..IntakeLimits::default() });
            let slow: Vec<u64> = (0..18).map(|i| comes(&g, github[i % 3], start)).collect();
            slow[..3].iter().for_each(|id| g.good_signature(*id, start));
            let come = |from: usize, now| -> Vec<u64> {
                (from..from + 12).map(|i| comes(&g, &format!("10.0.{}.{}", from / 12, i / each), now)).collect()
            };
            let now = start + GRACE;
            let first = come(0, now);
            for round in 1..4 {
                come(round * 12, now + after * u32::try_from(round).unwrap());
                let left = open(&g);
                assert!(slow.iter().all(|id| left.contains(id)), "{each} each, {after:?}, round {round}");
            }
            assert!(!first.iter().any(|id| open(&g).contains(id)), "the first strangers made way");
        }
    }

    /// Nor do they leave the hall before a stranger does.
    #[test]
    fn a_trusted_client_leaves_the_hall_last() {
        let g = Gate::new(IntakeLimits { hall: 6, open_per_client: 100, ..small() });
        let now = Instant::now();
        let enter = |who: &str| g.enter(ip(who), None, now).unwrap();
        let github: Vec<u64> = (0..3).map(|_| enter("192.0.2.1")).collect();
        g.good_signature(github[0], now);
        let last: Vec<u64> = (0..20).map(|i| enter(&format!("198.51.100.{i}"))).collect();
        assert_eq!(open(&g), [&github[..], &last[17..]].concat());
        // Only one that has its answer goes before a stranger, and when all
        // are trusted the oldest does.
        g.is_answered(github[1]);
        enter("198.51.100.99");
        assert!(!open(&g).contains(&github[1]));
        let more: Vec<u64> = (0..5).map(|_| enter("192.0.2.1")).collect();
        assert_eq!(open(&g), [&[github[2]], &more[..]].concat());
    }

    /// A stranger takes memory from a trusted client only when no other
    /// stranger holds any, and not when a slow one of its own can give it.
    #[test]
    fn memory_of_a_trusted_client_goes_after_every_strangers() {
        let g = Gate::new(small());
        let start = Instant::now();
        let now = start + GRACE;
        let hold = |who: &str, held: usize, since: Instant| {
            let id = comes(&g, who, since);
            g.lock().conns.get_mut(&id).unwrap().held = held;
            id
        };
        let gives = |id: u64, n: usize| g.lock().gives_memory(id, n, now);
        let slow = hold("192.0.2.1", 50, start);
        g.good_signature(slow, start);
        let asks = hold("198.51.100.1", 0, now);
        assert_eq!(gives(asks, 60), None, "it would hold more");
        assert_eq!(gives(asks, 10), Some(slow), "nobody else holds any");
        let other = hold("198.51.100.2", 5, now);
        assert_eq!(gives(asks, 10), None, "it would hold more than the other stranger");
        assert_eq!(gives(asks, 4), Some(other));
        g.leave(other);
        let answering = hold("198.51.100.2", 5, now);
        g.has_sent_all(answering);
        assert_eq!(gives(asks, 4), None, "that one is about to give its own back");
        g.leave(answering);
        let own = hold("198.51.100.1", 5, start);
        let asks = hold("198.51.100.1", 0, now);
        assert_eq!(gives(asks, 4), Some(own), "its own slow one first");
        // One trusted client may take from another, after all strangers.
        let github = hold("192.0.2.3", 0, now);
        g.good_signature(github, now);
        assert_eq!(gives(github, 60), Some(own));
        g.leave(own);
        assert_eq!(gives(github, 60), Some(slow));
    }

    /// One that waits for others of its client finds out at once that it is
    /// closed, and gives back what it holds.
    #[test]
    fn one_that_waits_for_memory_can_be_closed() {
        let g = Gate::new(IntakeLimits { held_per_client: 10, ..small() });
        let now = Instant::now();
        let (waits, large) = (comes(&g, "192.0.2.1", now), comes(&g, "192.0.2.1", now));
        g.hold(waits, 10, || true).unwrap();
        g.hold(large, 90, || true).unwrap();
        std::thread::scope(|t| {
            let waiting = t.spawn(|| (g.hold(waits, 1, || true), Instant::now()));
            std::thread::sleep(SOON);
            let closed = Instant::now();
            g.close(&mut g.lock(), waits, closed);
            let (got, at) = waiting.join().unwrap();
            assert_eq!(got, Err(Refused::Closed));
            assert!(at - closed < SHARE_WAIT / 2, "{:?}", at - closed);
        });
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

    /// Until its head is read, a connection behind the proxy may be anyone's.
    /// However many say nothing, the one that does gets a seat, and nobody
    /// loses theirs to them.
    #[test]
    fn those_that_say_nothing_take_no_seat() {
        let g = Gate::new(IntakeLimits { behind_fly: true, hall: 10, ..small() });
        let now = Instant::now();
        let proxy = ip("172.16.0.1");
        let seated: Vec<u64> = (0..9)
            .map(|i| {
                let id = g.enter(proxy, None, now).unwrap();
                g.is_from(id, ip(&format!("198.51.100.{i}")), now).unwrap();
                turn(&g, id).unwrap();
                id
            })
            .collect();
        (0..100).for_each(|_| _ = g.enter(proxy, None, now).unwrap());
        let github = g.enter(proxy, None, now).unwrap();
        // Its head has the time in which nine others come.
        (0..9).for_each(|_| _ = g.enter(proxy, None, now).unwrap());
        assert_eq!(g.is_from(github, ip("192.0.2.1"), now), Ok(()), "closed before its head was read");
        assert_eq!(turn(&g, github), Ok(()));
        (0..100).for_each(|_| _ = g.enter(proxy, None, now).unwrap());
        assert_eq!(open(&g)[..10], [&seated[..], &[github]].concat());
        assert_eq!(open(&g).len(), 20);
        assert_eq!(g.made_way.0.lock().unwrap().seen, 199, "and the log can say how many went");
        // One that is asked something without a body is no better there.
        let asks = g.enter(proxy, None, now).unwrap();
        assert!(g.has_sent_all(asks));
        (0..10).for_each(|_| _ = g.enter(proxy, None, now).unwrap());
        assert!(!open(&g).contains(&asks));
    }

    /// Until its first delivery is read, a burst from GitHub looks like the
    /// client with most. Those that have had their time go first.
    #[test]
    fn the_first_burst_of_an_address_goes_before_older_connections() {
        let g = Gate::new(small());
        let now = Instant::now();
        let before = now.checked_sub(SETTLED).unwrap();
        for i in 0..10 {
            comes(&g, &format!("198.51.100.{i}"), before);
        }
        let burst: Vec<u64> = (0..4).map(|_| comes(&g, "192.0.2.1", now)).collect();
        comes(&g, "198.51.100.99", now);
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
