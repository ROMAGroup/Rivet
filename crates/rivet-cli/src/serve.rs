//! Webhook receiver. Verifies the signature, stores the delivery durably,
//! then acknowledges. Nothing else happens on the request path: analysis is
//! the worker's job, so GitHub always gets a fast answer.

use crate::intake::{Gate, IntakeLimits, Refused, Tally};
use crate::ready::{Readiness, ReadyLimits};
use rivet_core::repo::Provider;
use rivet_github::app::Secret;
use rivet_github::webhook::{MAX_PAYLOAD_BYTES, SignedWith, WebhookHeaders, WebhookSecrets, signature_is_well_formed};
use rivet_store::NewEvent;
use rivet_store::Store;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Server settings.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Database file.
    pub db: PathBuf,
    /// Database threads, each with its own connection. Connections are read
    /// on threads of their own, so a slow client never holds a database
    /// thread.
    pub threads: usize,
}

/// Deliveries coming in at once. Over this, one that has not finished sending
/// makes way for the next.
pub const MAX_CONNECTIONS: usize = 256;
/// Connections beside those: their heads are on the way, or they ask for
/// something without a body.
pub const MAX_IN_HALL: usize = 256;
/// The request line and headers. GitHub's are well under 4 KiB.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Bodies held in memory at once, across all connections, counted as the
/// bytes arrive and kept until the request is answered. Past this, the
/// client that holds most makes way ([`crate::intake`]), and if none can,
/// a request gets 503. GitHub does not retry that by itself: the delivery
/// stays in the App's delivery log to redeliver, and `rivet reconcile`
/// catches up on open pull requests.
pub const BODY_BUDGET_BYTES: usize = 64 * 1024 * 1024;
/// How long open requests have to finish once the server is to stop. With
/// the 10 seconds that a write may wait for the database, it stops within
/// Fly's 30 (`kill_timeout`).
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(12);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Body bytes charged to the budget at a time, just before they are read,
/// so a client that declares a body and sends nothing holds almost none.
const CHARGE_STEP: usize = 64 * 1024;
/// Stack of a connection's thread: it only copies bytes.
const CONNECTION_STACK: usize = 256 * 1024;

/// What one request produced.
#[derive(Debug, PartialEq, Eq)]
pub struct Answer {
    /// HTTP status.
    pub status: u16,
    /// Plain-text body.
    pub body: String,
}

fn answer(status: u16, body: impl Into<String>) -> Answer {
    Answer { status, body: body.into() }
}

/// Handles one request. Header names must be lowercase. Separated from the HTTP server so it can be tested
/// without sockets.
pub fn handle(
    store: &Store,
    secret: &Secret,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Answer {
    handle_with(store, &secret.clone().into(), method, path, headers, body, || {})
}

/// As [`handle`], while the secret is being changed. Says when a signature is
/// good, before the delivery is stored: that can take a while, and who sent it
/// is known now.
fn handle_with(
    store: &Store,
    secrets: &WebhookSecrets,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
    is_signed: impl FnOnce(),
) -> Answer {
    match (method, path) {
        ("GET", "/healthz") => match store.schema_version() {
            Ok(_) => answer(200, "ok"),
            Err(_) => answer(503, "database unavailable"),
        },
        ("POST", "/webhooks/github") => {
            if body.len() > MAX_PAYLOAD_BYTES {
                return answer(413, "payload too large");
            }
            let lookup = |name: &str| {
                let name = name.to_ascii_lowercase();
                headers.iter().find(|(k, _)| *k == name).map(|(_, v)| v.as_str())
            };
            let form = lookup("Content-Type")
                .is_some_and(|t| t.trim_start().to_ascii_lowercase().starts_with("application/x-www-form-urlencoded"));
            let headers = match WebhookHeaders::parse(lookup) {
                Ok(h) => h,
                Err(e) => return answer(400, e.to_string()),
            };
            match secrets.verify(body, &headers.signature) {
                Ok(SignedWith::Current) => {}
                // Only GitHub can cause this line.
                Ok(SignedWith::Previous) => {
                    tracing::warn!(delivery = %headers.delivery_id, "signed with the previous webhook secret");
                }
                // Logged by `Server::bad_signature`, which counts them.
                Err(_) => return answer(401, "bad signature"),
            }
            is_signed();
            if form {
                // The App's other content type. Accepted, it would show as
                // delivered on GitHub, and nothing in it would ever be read.
                tracing::warn!("a delivery came as a form: set the webhook's content type to application/json");
                return answer(415, "set the webhook's content type to application/json");
            }
            let ev = NewEvent {
                provider: Provider::Github,
                delivery_id: &headers.delivery_id,
                kind: &headers.event,
                payload: body,
                received_at_ms: rivet_store::now_ms(),
            };
            match store.append_event(&ev) {
                Ok(a) if a.duplicate => {
                    if a.body_differs {
                        tracing::warn!(delivery = %headers.delivery_id, "redelivery with a different body; kept the first");
                    }
                    answer(200, "duplicate")
                }
                Ok(a) => {
                    tracing::info!(seq = a.seq, event = %headers.event, delivery = %headers.delivery_id, "stored");
                    answer(202, "accepted")
                }
                Err(e) => {
                    // Not stored: answer with a failure so the delivery shows as
                    // failed in the App's delivery log, where it can be redelivered.
                    tracing::error!(error = %e, "could not store webhook");
                    answer(503, "not stored")
                }
            }
        }
        (_, "/healthz" | "/readyz" | "/webhooks/github") => answer(405, "method not allowed"),
        _ => answer(404, "not found"),
    }
}

/// Answers `GET /readyz`: whether Rivet does its work, in a few fixed words.
fn readyz(readiness: &mut Readiness, store: &Store) -> Answer {
    match readiness.check(store) {
        None => answer(200, "ready"),
        Some(wrong) => answer(503, format!("not ready: {wrong}")),
    }
}

/// Serves until `stop` is set, then finishes the requests that are open.
/// Binds before returning the bound address through `on_ready`.
pub fn run(
    cfg: &ServeConfig,
    addr: &str,
    secret: Secret,
    stop: Arc<AtomicBool>,
    on_ready: impl FnOnce(std::net::SocketAddr),
) -> anyhow::Result<()> {
    run_with(cfg, IntakeLimits::default(), addr, secret, stop, on_ready)
}

/// As [`run`], with limits of your own.
pub fn run_with(
    cfg: &ServeConfig,
    limits: IntakeLimits,
    addr: &str,
    secrets: impl Into<WebhookSecrets>,
    stop: Arc<AtomicBool>,
    on_ready: impl FnOnce(std::net::SocketAddr),
) -> anyhow::Result<()> {
    // Every connection is opened before anything starts, so a failure here
    // is returned instead of leaving threads running.
    let secrets = secrets.into();
    let stores = (0..cfg.threads.max(1)).map(|_| Store::open(&cfg.db)).collect::<Result<Vec<_>, _>>()?;
    let health_store = Store::open(&cfg.db)?;
    let ready_store = Store::open(&cfg.db)?;
    let listener = TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?;
    tracing::info!(%bound, threads = cfg.threads, behind_fly = limits.behind_fly, "listening");
    on_ready(bound);
    let (deliveries, delivered) = mpsc::channel::<Job>();
    let (others, asked) = mpsc::channel::<Job>();
    let (readiness, asked_ready) = mpsc::channel::<Job>();
    let (delivered, asked) = (Mutex::new(delivered), Mutex::new(asked));
    let server = Server {
        gate: Gate::new(limits),
        budget: Budget::new(BODY_BUDGET_BYTES),
        rejected: Tally::default(),
        turned_away: Tally::default(),
    };
    std::thread::scope(|s| {
        // The last store answers everything that is not a delivery, so the
        // health check never waits behind one.
        for (store, queue) in stores.into_iter().map(|s| (s, &delivered)).chain([(health_store, &asked)]) {
            let (secrets, gate) = (&secrets, &server.gate);
            s.spawn(move || {
                loop {
                    let job = queue.lock().unwrap_or_else(|p| p.into_inner()).recv();
                    let Ok(job) = job else { break };
                    let r = &job.request;
                    let is_signed = || job.conn.into_iter().for_each(|id| gate.good_signature(id, Instant::now()));
                    let a = handle_with(&store, secrets, &r.method, &r.path, &r.headers, &r.body, is_signed);
                    let _ = job.reply.send(a);
                }
            });
        }
        // Apart from the rest: its write can wait 10 seconds for the database,
        // and the health check may not wait for it.
        let mut ready = Readiness::new(&cfg.db, ReadyLimits::default());
        s.spawn(move || {
            for job in asked_ready {
                let _ = job.reply.send(readyz(&mut ready, &ready_store));
            }
        });
        let jobs = Jobs { deliveries, others, readiness };
        while !stop.load(Ordering::Relaxed) {
            server.log_unlogged();
            // They wait with the system meanwhile, and after 128 the senders
            // try again.
            if server.gate.is_behind() {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
            match listener.accept() {
                Ok((sock, peer)) => {
                    let sock = Arc::new(sock);
                    let id = match server.gate.enter(peer.ip(), Some(sock.clone()), Instant::now()) {
                        Ok(id) => id,
                        Err(why) => {
                            server.turn_away(&sock, peer.ip(), why);
                            continue;
                        }
                    };
                    let (jobs, server) = (jobs.clone(), &server);
                    let place = Place(&server.gate, id);
                    let started = std::thread::Builder::new().stack_size(CONNECTION_STACK).spawn_scoped(s, move || {
                        let place = place; // all of it, so that it ends with the thread
                        server.serve_connection(place.1, &sock, peer.ip(), &jobs);
                    });
                    if let Err(e) = started {
                        tracing::error!(error = %e, "could not start a thread for a connection");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        // New connections are refused from here on. The open ones may finish:
        // GitHub would not send their deliveries again.
        drop(listener);
        let end = Instant::now() + server.gate.limits().stop;
        while server.gate.open() > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let unfinished = server.gate.close_unfinished();
        if unfinished > 0 {
            tracing::warn!(unfinished, "closed requests that had not come in by the end");
        }
        server.log_unlogged();
        // Database threads end once the open connections, which hold the
        // other senders, have answered.
        drop(jobs);
    });
    Ok(())
}

/// Where requests go for their answers.
#[derive(Clone)]
struct Jobs {
    deliveries: mpsc::Sender<Job>,
    others: mpsc::Sender<Job>,
    readiness: mpsc::Sender<Job>,
}

/// Ends a connection's place at the gate, whatever happens to its thread.
struct Place<'a>(&'a Gate, u64);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.leave(self.1);
    }
}

/// What all connections share.
struct Server {
    gate: Gate,
    budget: Budget,
    /// Bad signatures.
    rejected: Tally,
    /// Requests refused for want of room.
    turned_away: Tally,
}

impl Server {
    fn serve_connection(&self, id: u64, sock: &TcpStream, peer: IpAddr, jobs: &Jobs) {
        let _ = sock.set_nonblocking(true);
        if sock.peek(&mut [0]).is_err() {
            self.gate.is_slow(id);
        }
        let _ = sock.set_nonblocking(false);
        let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));
        let l = self.gate.limits();
        let now = Instant::now();
        let held = Held { budget: &self.budget, gate: Some((&self.gate, id)), bytes: 0 };
        let deadline = now + l.request;
        let admit = |r: &Request| self.admit(id, r, peer, deadline);
        let result = match read_request(&mut &*sock, held, now + l.head, deadline, admit) {
            Ok(None) | Err(Fail::Gone) => return,
            // Closed for another in the last moment: too late to be answered.
            Ok(Some(_)) if !self.gate.has_sent_all(id) => return,
            Ok(Some((request, held))) if is_delivery(&request) => dispatch(&jobs.deliveries, request, held),
            Ok(Some((request, held))) if request.method == "GET" && request.path == "/readyz" => {
                dispatch(&jobs.readiness, request, held)
            }
            Ok(Some((request, held))) => dispatch(&jobs.others, request, held),
            Err(Fail::Answer(a)) => a,
        };
        let result = if result.status == 401 { self.bad_signature(id, result) } else { result };
        let _ = (&mut &*sock).send(&encode(&result));
        self.gate.is_answered(id);
        finish(sock);
    }

    /// Decides whether a delivery's body is read, from its head alone, and
    /// waits until it may be.
    fn admit(&self, id: u64, r: &Request, peer: IpAddr, deadline: Instant) -> Result<Option<Pace>, Fail> {
        let refused = |why| match why {
            Refused::Closed => Fail::Gone,
            why => {
                self.log_turned_away(self.gate.client_of(id), why);
                Fail::Answer(refusal(why))
            }
        };
        let client = if self.gate.limits().behind_fly { fly_client_ip(&r.headers).unwrap_or(peer) } else { peer };
        self.gate.is_from(id, client, Instant::now()).map_err(refused)?;
        let get = |name: &str| r.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
        let headers = WebhookHeaders::parse(get).map_err(|e| bad(400, &e.to_string()))?;
        if !signature_is_well_formed(&headers.signature) {
            return Err(bad(401, "bad signature"));
        }
        if get("content-length").is_none() && get("transfer-encoding").is_none() {
            return Err(bad(411, "Content-Length is required"));
        }
        self.gate.wait_turn(id, deadline).map_err(refused)?;
        let l = self.gate.limits();
        Ok(Some(Pace { start: Instant::now(), grace: l.body_grace, rate: l.body_rate.max(1), received: 0 }))
    }

    /// Notes a bad signature and gives the answer to send for it.
    fn bad_signature(&self, id: u64, unauthorized: Answer) -> Answer {
        let (now, client) = (Instant::now(), self.gate.client_of(id));
        if self.rejected.add(client, now) {
            let client = client.map(|c| c.to_string()).unwrap_or_default();
            tracing::warn!(%client, "rejected webhook with a bad signature");
        }
        if self.gate.bad_signature(id, now) { answer(429, "too many bad signatures") } else { unauthorized }
    }

    fn log_turned_away(&self, client: Option<IpAddr>, why: Refused) {
        if self.turned_away.add(client, Instant::now()) {
            let client = client.map(|c| c.to_string()).unwrap_or_default();
            tracing::warn!(%client, ?why, "turned a request away for want of room");
        }
    }

    /// Answers a connection that never got in, without reading, and closes.
    fn turn_away(&self, sock: &TcpStream, peer: IpAddr, why: Refused) {
        self.log_turned_away(Some(peer), why);
        let _ = sock.set_nonblocking(true);
        let _ = (&mut &*sock).write_all(&encode(&refusal(why)));
    }

    /// Once a minute, says how much was not logged line by line.
    fn log_unlogged(&self) {
        let now = Instant::now();
        for (tally, what) in [
            (&self.rejected, "bad signatures"),
            (&self.turned_away, "requests turned away"),
            (&self.gate.made_way, "connections closed to make room"),
        ] {
            if let Some((more, last)) = tally.unlogged(now) {
                let last = last.map(|c| c.to_string()).unwrap_or_default();
                tracing::warn!(more, last_client = %last, "more {what} in the last minute");
            }
        }
    }
}

fn refusal(why: Refused) -> Answer {
    match why {
        Refused::TooMany => answer(429, "too many open connections"),
        Refused::Busy | Refused::Closed => answer(503, "busy, try again later"),
    }
}

/// The client's address as Fly's proxy gives it, when it gives exactly one.
fn fly_client_ip(headers: &[(String, String)]) -> Option<IpAddr> {
    let mut given = headers.iter().filter(|(k, _)| k == "fly-client-ip").map(|(_, v)| v);
    match (given.next(), given.next()) {
        (Some(one), None) => one.parse().ok(),
        _ => None,
    }
}

fn is_delivery(r: &Request) -> bool {
    r.method == "POST" && r.path == "/webhooks/github"
}

struct Job {
    request: Request,
    /// The connection it came over, by its number at the gate.
    conn: Option<u64>,
    reply: mpsc::Sender<Answer>,
}

/// A parsed request. Header names are lowercase.
#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Bytes that bodies in memory may still take.
struct Budget(AtomicUsize);

impl Budget {
    fn new(bytes: usize) -> Budget {
        Budget(AtomicUsize::new(bytes))
    }

    fn take(&self, n: usize) -> bool {
        self.0.fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| left.checked_sub(n)).is_ok()
    }

    fn give(&self, n: usize) {
        self.0.fetch_add(n, Ordering::AcqRel);
    }
}

/// Body bytes one request has taken from the budget; returned on drop.
struct Held<'a> {
    budget: &'a Budget,
    /// Who can make others give way for this one, and its number there.
    gate: Option<(&'a Gate, u64)>,
    bytes: usize,
}

impl Held<'_> {
    fn grow(&mut self, n: usize) -> Result<(), Fail> {
        let took = match self.gate {
            Some((gate, id)) => gate.hold(id, n, || self.budget.take(n)),
            None => self.budget.take(n).then_some(()).ok_or(Refused::Busy),
        };
        match took {
            Ok(()) => {}
            Err(Refused::Closed) => return Err(Fail::Gone),
            Err(why) => return Err(Fail::Answer(refusal(why))),
        }
        self.bytes += n;
        Ok(())
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.budget.give(self.bytes);
    }
}

/// Why a request was not read to the end.
#[derive(Debug)]
enum Fail {
    /// Answer this and close.
    Answer(Answer),
    /// The connection broke: nothing can be answered.
    Gone,
}

fn bad(status: u16, body: &str) -> Fail {
    Fail::Answer(answer(status, body))
}

/// The client side of a connection, with a deadline on every read.
trait Wire {
    /// Reads some bytes, or fails with `TimedOut` once `deadline` passes.
    fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize>;
    /// Writes all of `bytes`.
    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()>;
}

impl Wire for &TcpStream {
    fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        self.set_read_timeout(Some(left))?;
        self.read(buf)
    }

    fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.write_all(bytes)
    }
}

/// The least speed a body must arrive at.
struct Pace {
    start: Instant,
    grace: Duration,
    /// Bytes a second, on average, once the grace is over.
    rate: u32,
    received: u64,
}

impl Pace {
    /// When the next byte has to be here.
    fn deadline(&self) -> Instant {
        self.start + self.grace + Duration::from_millis(self.received.saturating_mul(1000) / u64::from(self.rate))
    }
}

/// Reads one request from `wire` with buffering.
struct Reader<'w, W: Wire> {
    wire: &'w mut W,
    deadline: Instant,
    pace: Option<Pace>,
    buf: Vec<u8>,
    pos: usize,
}

impl<W: Wire> Reader<'_, W> {
    /// Reads more into the buffer. Ok(false) at end of stream.
    fn fill(&mut self) -> Result<bool, Fail> {
        if self.pos > 0 && self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
        let mut chunk = [0u8; 8192];
        let by = self.pace.as_ref().map_or(self.deadline, |p| self.deadline.min(p.deadline()));
        match self.wire.read_by(&mut chunk, by) {
            Ok(0) => Ok(false),
            Ok(n) => {
                if let Some(p) = &mut self.pace {
                    p.received += n as u64;
                }
                self.buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                Err(bad(408, "request not received in time"))
            }
            Err(_) => Err(Fail::Gone),
        }
    }

    /// A CRLF-ended line of at most `limit` bytes, without the CRLF.
    fn line(&mut self, limit: usize) -> Result<Vec<u8>, Fail> {
        loop {
            let pending = &self.buf[self.pos..];
            if let Some(i) = pending.windows(2).position(|w| w == b"\r\n") {
                let line = pending[..i].to_vec();
                self.pos += i + 2;
                return Ok(line);
            }
            // A line of `limit` bytes takes `limit + 2` with its CRLF; fewer
            // may still be waiting for the rest of a split read.
            if pending.len() >= limit + 2 {
                return Err(bad(400, "line too long"));
            }
            if !self.fill()? {
                return Err(bad(400, "request ended early"));
            }
        }
    }

    /// Exactly `n` bytes appended to `out`, charged to `held` in steps of
    /// [`CHARGE_STEP`] just before each step is read.
    fn charged(&mut self, n: usize, held: &mut Held<'_>, out: &mut Vec<u8>) -> Result<(), Fail> {
        let end = out.len() + n;
        while out.len() < end {
            let step = (end - out.len()).min(CHARGE_STEP);
            let asked = Instant::now();
            held.grow(step)?;
            if let Some(p) = &mut self.pace {
                p.start += asked.elapsed(); // waiting for others is not slow
            }
            self.exact(step, out)?;
        }
        Ok(())
    }

    /// Exactly `n` bytes appended to `out`.
    fn exact(&mut self, n: usize, out: &mut Vec<u8>) -> Result<(), Fail> {
        let mut left = n;
        while left > 0 {
            if self.pos == self.buf.len() && !self.fill()? {
                return Err(bad(400, "request ended early"));
            }
            let take = left.min(self.buf.len() - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            left -= take;
        }
        Ok(())
    }
}

/// Reads one request. `Ok(None)` when the client closed before sending
/// anything. Only `POST /webhooks/github` has its body read; other requests
/// are answered without it. The returned [`Held`] keeps the body's bytes
/// charged to its budget until it is dropped.
///
/// `head_by` is when the head has to be here, `deadline` the whole request.
/// `admit` sees the head before anything of a body is asked for or read,
/// and may refuse it there.
fn read_request<'b, W: Wire>(
    wire: &mut W,
    mut held: Held<'b>,
    head_by: Instant,
    deadline: Instant,
    admit: impl FnOnce(&Request) -> Result<Option<Pace>, Fail>,
) -> Result<Option<(Request, Held<'b>)>, Fail> {
    let mut r = Reader { wire, deadline: head_by.min(deadline), pace: None, buf: Vec::new(), pos: 0 };
    let head_end = loop {
        if let Some(i) = r.buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if r.buf.len() > MAX_HEAD_BYTES {
            return Err(bad(431, "headers too large"));
        }
        if let (Some((gate, id)), false) = (held.gate, r.buf.is_empty()) {
            gate.is_slow(id);
        }
        match r.fill() {
            Ok(true) => {}
            Ok(false) if r.buf.is_empty() => return Ok(None),
            Ok(false) => return Err(bad(400, "request ended early")),
            Err(Fail::Answer(_)) if r.buf.is_empty() => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    if head_end > MAX_HEAD_BYTES {
        return Err(bad(431, "headers too large"));
    }
    let head = std::str::from_utf8(&r.buf[..head_end]).map_err(|_| bad(400, "headers are not text"))?;
    let mut lines = head.split("\r\n");
    let parts: Vec<&str> = lines.next().unwrap_or("").split(' ').collect();
    let [method, target, version] = parts[..] else { return Err(bad(400, "bad request line")) };
    if !version.starts_with("HTTP/1.") {
        return Err(bad(505, "HTTP/1.x only"));
    }
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(|| bad(400, "bad header line"))?;
        if name.is_empty() || name.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
            return Err(bad(400, "bad header name"));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let method = method.to_ascii_uppercase();
    let path = target.split('?').next().unwrap_or("").to_string();
    r.pos = head_end + 4;
    let mut request = Request { method, path, headers, body: Vec::new() };
    r.deadline = deadline;
    if !is_delivery(&request) {
        return Ok(Some((request, held)));
    }
    let values = |name: &str| request.headers.iter().filter(|(k, _)| k == name).map(|(_, v)| v.clone()).collect();
    let lengths: Vec<String> = values("content-length");
    let codings: Vec<String> = values("transfer-encoding");
    let expect: Vec<String> = values("expect");
    let chunked = match (&lengths[..], &codings[..]) {
        (_, []) => false,
        ([], [one]) if one.eq_ignore_ascii_case("chunked") => true,
        ([], _) => return Err(bad(501, "only chunked transfer encoding is supported")),
        _ => return Err(bad(400, "both Content-Length and Transfer-Encoding")),
    };
    let declared = if chunked {
        None
    } else {
        let mut declared = 0usize;
        for (i, v) in lengths.iter().enumerate() {
            let n = (!v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()))
                .then(|| v.parse::<u128>().ok())
                .flatten()
                .ok_or_else(|| bad(400, "bad Content-Length"))?;
            let n = usize::try_from(n.min(usize::MAX as u128)).unwrap_or(usize::MAX);
            if i > 0 && n != declared {
                return Err(bad(400, "conflicting Content-Length"));
            }
            declared = n;
        }
        if declared > MAX_PAYLOAD_BYTES {
            return Err(bad(413, "payload too large"));
        }
        Some(declared)
    };
    let to_continue = match &expect[..] {
        [] => false,
        [one] if one.eq_ignore_ascii_case("100-continue") => declared != Some(0),
        _ => return Err(bad(417, "unsupported Expect")),
    };
    r.pace = admit(&request)?;
    if to_continue && r.wire.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
        return Err(Fail::Gone);
    }
    let mut body = Vec::new();
    match declared {
        Some(n) => r.charged(n, &mut held, &mut body)?,
        None => loop {
            let line = r.line(1024)?;
            let line = std::str::from_utf8(&line).map_err(|_| bad(400, "bad chunk size"))?;
            let hex = line.split(';').next().unwrap_or("").trim();
            if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad(400, "bad chunk size"));
            }
            let size = usize::from_str_radix(hex, 16).map_err(|_| bad(400, "bad chunk size"))?;
            if size == 0 {
                let mut trailers = 0;
                loop {
                    let t = r.line(MAX_HEAD_BYTES)?;
                    if t.is_empty() {
                        break;
                    }
                    trailers += t.len();
                    if trailers > MAX_HEAD_BYTES {
                        return Err(bad(431, "trailers too large"));
                    }
                }
                break;
            }
            if body.len() + size > MAX_PAYLOAD_BYTES {
                return Err(bad(413, "payload too large"));
            }
            r.charged(size, &mut held, &mut body)?;
            if !r.line(0)?.is_empty() {
                return Err(bad(400, "chunk longer than its size"));
            }
        },
    }
    request.body = body;
    Ok(Some((request, held)))
}

/// Hands a request to a database thread and waits for its answer. 503 when
/// no database thread takes it or answers. The body stays charged (`held`)
/// until then, so bodies waiting for a database thread count too.
fn dispatch(jobs: &mpsc::Sender<Job>, request: Request, held: Held<'_>) -> Answer {
    let (reply, answered) = mpsc::channel();
    let a = match jobs.send(Job { request, conn: held.gate.map(|(_, id)| id), reply }) {
        Ok(()) => answered.recv().unwrap_or_else(|_| answer(503, "not stored")),
        Err(_) => answer(503, "not stored"),
    };
    drop(held);
    a
}

/// Closes our side, then reads a little of what the client still sends,
/// so an answer sent before the body was read is not lost to a reset.
fn finish(mut sock: &TcpStream) {
    let _ = sock.shutdown(std::net::Shutdown::Write);
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut sink = [0u8; 8192];
    let mut left: usize = 64 * 1024;
    while left > 0 {
        match sock.read_by(&mut sink, deadline) {
            Ok(0) | Err(_) => break,
            Ok(n) => left = left.saturating_sub(n),
        }
    }
}

fn encode(a: &Answer) -> Vec<u8> {
    let reason = match a.status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    };
    let wait = if a.status == 429 { "Retry-After: 60\r\n" } else { "" };
    format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n{wait}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        a.status,
        a.body.len(),
        a.body
    )
    .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client that sends `input` a few bytes at a time, then either
    /// closes or stalls until the deadline.
    struct Script<'a> {
        input: Vec<u8>,
        pos: usize,
        piece: usize,
        stall_at_end: bool,
        sent: Vec<u8>,
        /// Runs when the client stalls, before the read times out.
        on_stall: Option<Box<dyn FnMut() + 'a>>,
    }

    fn client(input: &[u8]) -> Script<'static> {
        Script { input: input.to_vec(), pos: 0, piece: 3, stall_at_end: false, sent: Vec::new(), on_stall: None }
    }

    impl Wire for Script<'_> {
        fn read_by(&mut self, buf: &mut [u8], _: Instant) -> std::io::Result<usize> {
            if self.pos == self.input.len() {
                if !self.stall_at_end {
                    return Ok(0);
                }
                if let Some(f) = self.on_stall.as_mut() {
                    f();
                }
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let n = self.piece.min(buf.len()).min(self.input.len() - self.pos);
            buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }

        fn send(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            self.sent.extend_from_slice(bytes);
            Ok(())
        }
    }

    const REQUEST_DEADLINE: Duration = Duration::from_secs(30);

    /// Reads one request with nobody at the gate.
    fn read_request<'b, W: Wire>(
        wire: &mut W,
        budget: &'b Budget,
        deadline: Instant,
    ) -> Result<Option<(Request, Held<'b>)>, Fail> {
        super::read_request(wire, Held { budget, gate: None, bytes: 0 }, deadline, deadline, |_| Ok(None))
    }

    fn read(c: &mut Script<'_>, budget: &Budget) -> Result<Option<Request>, Fail> {
        read_request(c, budget, Instant::now() + Duration::from_secs(5)).map(|r| r.map(|(req, _)| req))
    }

    fn status(r: Result<Option<Request>, Fail>) -> u16 {
        match r {
            Err(Fail::Answer(a)) => a.status,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn post(extra: &str, body: &str) -> Vec<u8> {
        format!("POST /webhooks/github?x=1 HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\n{extra}\r\n{body}")
            .into_bytes()
    }

    fn big() -> Budget {
        Budget::new(BODY_BUDGET_BYTES)
    }

    #[test]
    fn reads_a_body_sent_in_small_pieces() {
        let mut c = client(&post("Content-Length: 11\r\n", "hello world"));
        let r = read(&mut c, &big()).unwrap().unwrap();
        assert_eq!(
            (r.method.as_str(), r.path.as_str(), r.body.as_slice()),
            ("POST", "/webhooks/github", &b"hello world"[..])
        );
        assert!(r.headers.contains(&("x-github-event".into(), "ping".into())), "names lowercase, values trimmed");
        assert!(c.sent.is_empty());
    }

    #[test]
    fn decodes_chunked_bodies_with_extensions_and_trailers() {
        let body = "5;ext=1\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: t\r\n\r\n";
        let mut c = client(&post("Transfer-Encoding: Chunked\r\n", body));
        assert_eq!(read(&mut c, &big()).unwrap().unwrap().body, b"hello world");
        for bad in ["zz\r\nhello\r\n0\r\n\r\n", "5\r\nhello!\r\n0\r\n\r\n", "\r\n", "123456789\r\n"] {
            assert_eq!(status(read(&mut client(&post("Transfer-Encoding: chunked\r\n", bad)), &big())), 400, "{bad:?}");
        }
    }

    #[test]
    fn answers_expect_continue_before_reading_the_body() {
        let mut c = client(&post("Content-Length: 2\r\nExpect: 100-continue\r\n", "{}"));
        assert_eq!(read(&mut c, &big()).unwrap().unwrap().body, b"{}");
        assert_eq!(c.sent, b"HTTP/1.1 100 Continue\r\n\r\n");
        let mut empty = client(&post("Content-Length: 0\r\nExpect: 100-continue\r\n", ""));
        read(&mut empty, &big()).unwrap().unwrap();
        assert!(empty.sent.is_empty(), "nothing to continue to");
        assert_eq!(status(read(&mut client(&post("Content-Length: 2\r\nExpect: other\r\n", "{}")), &big())), 417);
    }

    #[test]
    fn refuses_ambiguous_or_oversized_framing_without_reading_the_body() {
        let cases = [
            ("Content-Length: 2\r\nTransfer-Encoding: chunked\r\n", 400),
            ("Content-Length: 2\r\nContent-Length: 3\r\n", 400),
            ("Content-Length: +2\r\n", 400),
            ("Content-Length: \r\n", 400),
            ("Transfer-Encoding: gzip\r\n", 501),
            ("Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n", 501),
            ("Content-Length: 1000000000000\r\n", 413),
            ("Content-Length: 99999999999999999999\r\n", 413),
        ];
        for (extra, want) in cases {
            // No body follows and the client stalls: reading it would give 408.
            let mut c = client(&post(extra, ""));
            c.stall_at_end = true;
            assert_eq!(status(read(&mut c, &big())), want, "{extra:?}");
        }
        let mut same = client(&post("Content-Length: 2\r\nContent-Length: 2\r\n", "{}"));
        assert_eq!(read(&mut same, &big()).unwrap().unwrap().body, b"{}", "repeated equal lengths are fine");
    }

    #[test]
    fn refuses_bad_heads() {
        let long = format!("GET /healthz HTTP/1.1\r\nX-Pad: {}\r\n\r\n", "x".repeat(MAX_HEAD_BYTES));
        let cases: [(&[u8], u16); 5] = [
            (long.as_bytes(), 431),
            (b"GET /healthz\r\n\r\n", 400),
            (b"GET /healthz HTTP/2.0\r\n\r\n", 505),
            (b"GET /healthz HTTP/1.1\r\nno colon\r\n\r\n", 400),
            (b"GET /healthz HTTP/1.1\r\nBad Name: x\r\n\r\n", 400),
        ];
        for (input, want) in cases {
            assert_eq!(status(read(&mut client(input), &big())), want, "{:?}", String::from_utf8_lossy(input));
        }
    }

    #[test]
    fn slow_or_short_clients_are_cut_off() {
        let mut stalled = client(&post("Content-Length: 10\r\n", "abc"));
        stalled.stall_at_end = true;
        assert_eq!(status(read(&mut stalled, &big())), 408);
        let mut short = client(&post("Content-Length: 10\r\n", "abc"));
        assert_eq!(status(read(&mut short, &big())), 400);
        let mut half_head = client(b"GET /healthz HTTP/1.1\r\n");
        assert_eq!(status(read(&mut half_head, &big())), 400);
        assert!(read(&mut client(b""), &big()).unwrap().is_none(), "closed before sending anything");
        let mut idle = client(b"");
        idle.stall_at_end = true;
        assert!(read(&mut idle, &big()).unwrap().is_none(), "never sent anything");
    }

    #[test]
    fn only_the_webhook_has_its_body_read() {
        let mut c = client(b"GET /healthz HTTP/1.1\r\nContent-Length: 10\r\n\r\n");
        c.stall_at_end = true;
        let r = read(&mut c, &big()).unwrap().unwrap();
        assert_eq!((r.method.as_str(), r.path.as_str(), r.body.len()), ("GET", "/healthz", 0));
        let mut lower = client(b"post /other HTTP/1.1\r\nContent-Length: 10\r\n\r\n");
        lower.stall_at_end = true;
        assert_eq!(read(&mut lower, &big()).unwrap().unwrap().method, "POST");
    }

    #[test]
    fn bodies_share_one_memory_budget() {
        let budget = Budget::new(10);
        assert_eq!(status(read(&mut client(&post("Content-Length: 11\r\n", "hello world")), &budget)), 503);
        let chunked = "6\r\nhello \r\n5\r\nworld\r\n0\r\n\r\n";
        assert_eq!(status(read(&mut client(&post("Transfer-Encoding: chunked\r\n", chunked)), &budget)), 503);
        assert!(budget.take(10), "a refused request gives back what it took");
        budget.give(10);
        let mut c = client(&post("Content-Length: 10\r\n", "0123456789"));
        let (req, held) = read_request(&mut c, &budget, Instant::now() + Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(req.body.len(), 10);
        assert!(!budget.take(1), "the body stays charged while its request is handled");
        drop(held);
        assert!(budget.take(10), "and is given back once it is answered");
    }

    #[test]
    fn bodies_are_charged_as_they_arrive() {
        let budget = Budget::new(BODY_BUDGET_BYTES);
        for extra in [format!("Content-Length: {MAX_PAYLOAD_BYTES}\r\n"), "Transfer-Encoding: chunked\r\n".to_string()]
        {
            let body = if extra.contains("chunked") { format!("{:x}\r\nabc", MAX_PAYLOAD_BYTES) } else { "abc".into() };
            // A client that stalls after 3 body bytes holds at most one step.
            let left = std::cell::Cell::new(0);
            let mut c = client(&post(&extra, &body));
            c.stall_at_end = true;
            let (l, b) = (&left, &budget);
            c.on_stall = Some(Box::new(move || l.set(b.0.load(Ordering::Acquire))));
            assert_eq!(status(read(&mut c, &budget)), 408, "{extra:?}");
            drop(c);
            assert!(
                BODY_BUDGET_BYTES - left.get() <= CHARGE_STEP,
                "{extra:?}: {} bytes held",
                BODY_BUDGET_BYTES - left.get()
            );
        }
        assert!(budget.take(BODY_BUDGET_BYTES), "all given back");
    }

    #[test]
    fn chunked_bodies_are_limited_in_total() {
        let chunk = "x".repeat(MAX_PAYLOAD_BYTES);
        let body = format!("{:x}\r\n{chunk}\r\n1\r\nx\r\n0\r\n\r\n", MAX_PAYLOAD_BYTES);
        let mut c = client(&post("Transfer-Encoding: chunked\r\n", &body));
        c.piece = 1 << 20;
        assert_eq!(status(read(&mut c, &big())), 413);
        let exact = format!("{:x}\r\n{chunk}\r\n0\r\n\r\n", MAX_PAYLOAD_BYTES);
        let mut c = client(&post("Transfer-Encoding: chunked\r\n", &exact));
        c.piece = 1 << 20;
        assert_eq!(read(&mut c, &big()).unwrap().unwrap().body.len(), MAX_PAYLOAD_BYTES);
    }

    #[test]
    fn a_request_no_database_thread_answers_gets_503() {
        let budget = Budget::new(10);
        let req = || Request { method: "GET".into(), path: "/healthz".into(), headers: vec![], body: vec![] };
        let held = |n| {
            let mut h = Held { budget: &budget, gate: None, bytes: 0 };
            h.grow(n).unwrap();
            h
        };
        let (jobs, queue) = mpsc::channel::<Job>();
        drop(queue);
        assert_eq!(dispatch(&jobs, req(), held(4)).status, 503, "no database thread left");
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::scope(|s| {
            s.spawn(move || drop(queue.recv().unwrap()));
            assert_eq!(dispatch(&jobs, req(), held(4)).status, 503, "taken, then dropped without an answer");
        });
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::scope(|s| {
            let budget = &budget;
            s.spawn(move || {
                let job = queue.recv().unwrap();
                let charged = !budget.take(7);
                job.reply.send(answer(200, if charged { "charged" } else { "free" })).unwrap();
            });
            assert_eq!(dispatch(&jobs, req(), held(4)), answer(200, "charged"), "charged while the database works");
        });
        assert!(budget.take(10), "everything given back after the answers");
    }

    #[test]
    fn heads_and_trailers_that_never_end_are_cut_off() {
        let mut endless = client(format!("GET /healthz HTTP/1.1\r\nX-Pad: {}", "x".repeat(MAX_HEAD_BYTES)).as_bytes());
        endless.stall_at_end = true;
        assert_eq!(status(read(&mut endless, &big())), 431, "refused once over the limit, not at the deadline");
        let mut open = client(&post("Transfer-Encoding: chunked\r\n", "2\r\n{}\r\n0\r\nX-T: 1\r\n"));
        open.stall_at_end = true;
        assert_eq!(status(read(&mut open, &big())), 408, "trailers end with an empty line");
        let many = format!("2\r\n{{}}\r\n0\r\n{}\r\n", "X-T: 1234567890\r\n".repeat(MAX_HEAD_BYTES / 15 + 2));
        assert_eq!(status(read(&mut client(&post("Transfer-Encoding: chunked\r\n", &many)), &big())), 431);
    }

    #[test]
    fn socket_reads_stop_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap(); // connected, never sends
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, mut buf) = (&sock, [0u8; 8]);
            let near = sock.read_by(&mut buf, Instant::now() + Duration::from_millis(200)).map_err(|e| e.kind());
            let passed = sock.read_by(&mut buf, Instant::now()).map_err(|e| e.kind());
            let _ = done.send((near, passed));
        });
        let (near, passed) = finished.recv_timeout(Duration::from_secs(5)).expect("a read waited past its deadline");
        assert!(matches!(near, Err(std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)), "{near:?}");
        assert_eq!(passed, Err(std::io::ErrorKind::TimedOut), "a passed deadline does not read at all");
    }

    /// A client that sends one byte at a time, and notes each read's deadline.
    struct Drip {
        input: std::collections::VecDeque<u8>,
        deadlines: Vec<Instant>,
    }

    impl Wire for Drip {
        fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
            self.deadlines.push(deadline);
            let Some(b) = self.input.pop_front() else { return Ok(0) };
            buf[0] = b;
            Ok(1)
        }

        fn send(&mut self, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Were the time limit counted again for each read, a client sending a
    /// byte now and then could hold a connection for days.
    #[test]
    fn a_slow_client_gets_one_deadline_for_its_whole_request() {
        let deadline = Instant::now() + REQUEST_DEADLINE;
        for (extra, body) in [
            ("Content-Length: 5\r\n", "hello"),
            ("Transfer-Encoding: chunked\r\n", "5\r\nhello\r\n0\r\nX-T: 1\r\n\r\n"),
        ] {
            let input = post(extra, body);
            let reads = input.len();
            let mut c = Drip { input: input.into(), deadlines: Vec::new() };
            let budget = big();
            let (request, _held) = read_request(&mut c, &budget, deadline).unwrap().unwrap();
            assert_eq!(request.body, b"hello");
            assert_eq!(c.deadlines, vec![deadline; reads], "{extra:?}");
        }
    }

    /// A client that sends its head at once and then a little each second,
    /// on a clock of its own.
    struct Trickle {
        input: std::collections::VecDeque<u8>,
        head: usize,
        piece: usize,
        now: Instant,
    }

    impl Wire for Trickle {
        fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
            let piece = std::mem::replace(&mut self.head, self.piece);
            self.now += Duration::from_secs(1);
            if self.now > deadline {
                self.now = deadline;
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let n = piece.min(buf.len()).min(self.input.len());
            self.input.drain(..n).zip(buf).for_each(|(b, to)| *to = b);
            Ok(n)
        }

        fn send(&mut self, _: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// How many seconds a request that trickles in is read for, and what
    /// came of it.
    fn trickle(extra: &str, body: &str, piece: usize) -> (u64, Result<usize, u16>) {
        let start = Instant::now();
        let head = post(extra, "").len();
        let mut c = Trickle { input: post(extra, body).into(), head, piece, now: start };
        let (budget, l) = (big(), IntakeLimits::default());
        let held = Held { budget: &budget, gate: None, bytes: 0 };
        let pace = Pace { start, grace: l.body_grace, rate: 100, received: 0 };
        let got = super::read_request(&mut c, held, start + l.head, start + l.request, |_| Ok(Some(pace)));
        let got = match got {
            Ok(r) => Ok(r.unwrap().0.body.len()),
            Err(Fail::Answer(a)) => Err(a.status),
            Err(Fail::Gone) => panic!("gone"),
        };
        ((c.now - start).as_secs(), got)
    }

    #[test]
    fn a_body_must_keep_up_a_least_speed() {
        let body = "x".repeat(2000);
        // 100 bytes a second are asked for, after five seconds of grace.
        assert_eq!(trickle("Content-Length: 2000\r\n", &body, 200), (11, Ok(2000)));
        assert_eq!(trickle("Content-Length: 2000\r\n", &body, 1), (5, Err(408)));
        assert_eq!(trickle("Content-Length: 2000\r\n", &body, 50), (8, Err(408)));
        let chunked = "1\r\nx\r\n".repeat(400);
        assert_eq!(trickle("Transfer-Encoding: chunked\r\n", &chunked, 1), (5, Err(408)));
    }

    #[test]
    fn a_head_has_a_short_deadline_of_its_own() {
        let start = Instant::now();
        let mut c = Drip { input: b"GET /healthz HTTP/1.1\r\n\r\n".to_vec().into(), deadlines: Vec::new() };
        let held = Held { budget: &big(), gate: None, bytes: 0 };
        let head_by = start + Duration::from_secs(5);
        super::read_request(&mut c, held, head_by, start + REQUEST_DEADLINE, |_| Ok(None)).unwrap();
        assert!(c.deadlines.iter().all(|d| *d == head_by));
    }

    /// GitHub shows the answer beside the delivery. 429 says that it is this
    /// client's doing and when to try again, 503 that it is the server's.
    #[test]
    fn a_refused_connection_is_told_why() {
        let said = |why| String::from_utf8(encode(&refusal(why))).unwrap();
        let many = said(Refused::TooMany);
        assert!(many.starts_with("HTTP/1.1 429 ") && many.contains("Retry-After: 60\r\n"), "{many}");
        for why in [Refused::Busy, Refused::Closed] {
            assert!(said(why).starts_with("HTTP/1.1 503 "));
        }
    }

    /// GitHub shows the number, and a person who tries by hand the words.
    #[test]
    fn each_status_has_its_name() {
        let line = |status| {
            let said = String::from_utf8(encode(&answer(status, "x"))).unwrap();
            said.split("\r\n").next().unwrap().to_string()
        };
        assert_eq!(line(415), "HTTP/1.1 415 Unsupported Media Type");
        for status in [200, 202, 400, 401, 404, 405, 408, 411, 413, 415, 417, 429, 431, 501, 503, 505] {
            assert!(!line(status).ends_with("Unknown"), "{status}");
        }
    }

    #[test]
    fn the_client_address_is_read_from_fly_only_when_it_is_one() {
        let h = |v: &[&str]| -> Vec<(String, String)> {
            v.iter().map(|v| ("fly-client-ip".to_string(), v.to_string())).collect()
        };
        assert_eq!(fly_client_ip(&h(&["192.0.2.1"])), Some("192.0.2.1".parse().unwrap()));
        assert_eq!(fly_client_ip(&h(&["2001:db8::1"])), Some("2001:db8::1".parse().unwrap()));
        for bad in [&[][..], &["192.0.2.1", "192.0.2.2"], &["192.0.2.1, 192.0.2.2"], &["x"], &[""]] {
            assert_eq!(fly_client_ip(&h(bad)), None, "{bad:?}");
        }
    }

    #[test]
    fn answers_carry_their_length_and_close() {
        let text = String::from_utf8(encode(&answer(413, "payload too large"))).unwrap();
        assert_eq!(
            text,
            "HTTP/1.1 413 Content Too Large\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 17\r\n\
             Connection: close\r\n\r\npayload too large"
        );
    }
}
