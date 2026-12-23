//! Webhook receiver. Verifies the signature, stores the delivery durably,
//! then acknowledges. Nothing else happens on the request path: analysis is
//! the worker's job, so GitHub always gets a fast answer.

use rivet_core::repo::Provider;
use rivet_github::app::Secret;
use rivet_github::webhook::{MAX_PAYLOAD_BYTES, WebhookHeaders, verify_signature};
use rivet_store::NewEvent;
use rivet_store::Store;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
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
    /// on threads of their own (at most [`MAX_CONNECTIONS`] at once), so a
    /// slow client never holds a database thread.
    pub threads: usize,
}

/// Connections served at once. Over this, a connection gets 503 at once.
/// Silent connections hold a slot until [`REQUEST_DEADLINE`], so whatever
/// sits in front of the server should limit connections per client.
pub const MAX_CONNECTIONS: usize = 64;
/// The request line and headers. GitHub's are well under 4 KiB.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;
/// How long a client has to send its whole request.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
/// Bodies held in memory at once, across all connections, counted as the
/// bytes arrive and kept until the request is answered. Past this, a
/// request gets 503. GitHub does not retry that by itself: the delivery
/// stays in the App's delivery log to redeliver, and `rivet reconcile`
/// catches up on open pull requests.
pub const BODY_BUDGET_BYTES: usize = 64 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Body bytes charged to the budget at a time, just before they are read,
/// so a client that declares a body and sends nothing holds almost none.
const CHARGE_STEP: usize = 64 * 1024;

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
            let headers = match WebhookHeaders::parse(lookup) {
                Ok(h) => h,
                Err(e) => return answer(400, e.to_string()),
            };
            if verify_signature(secret.expose(), body, &headers.signature).is_err() {
                tracing::warn!(delivery = %headers.delivery_id, "rejected webhook with a bad signature");
                return answer(401, "bad signature");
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
        (_, "/healthz" | "/webhooks/github") => answer(405, "method not allowed"),
        _ => answer(404, "not found"),
    }
}

/// Serves until `stop` is set. Binds before returning the bound address
/// through `on_ready`.
pub fn run(
    cfg: &ServeConfig,
    addr: &str,
    secret: Secret,
    stop: Arc<AtomicBool>,
    on_ready: impl FnOnce(std::net::SocketAddr),
) -> anyhow::Result<()> {
    // Every connection is opened before anything starts, so a failure here
    // is returned instead of leaving threads running.
    let stores = (0..cfg.threads.max(1)).map(|_| Store::open(&cfg.db)).collect::<Result<Vec<_>, _>>()?;
    let listener = TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?;
    tracing::info!(%bound, threads = cfg.threads, "listening");
    on_ready(bound);
    let (jobs, queue) = mpsc::channel::<Job>();
    let queue = Mutex::new(queue);
    let live = AtomicUsize::new(0);
    let budget = Budget::new(BODY_BUDGET_BYTES);
    std::thread::scope(|s| {
        for store in stores {
            let (queue, secret) = (&queue, &secret);
            s.spawn(move || {
                loop {
                    let job = queue.lock().unwrap_or_else(|p| p.into_inner()).recv();
                    let Ok(job) = job else { break };
                    let r = &job.request;
                    let a = handle(&store, secret, &r.method, &r.path, &r.headers, &r.body);
                    let _ = job.reply.send(a);
                }
            });
        }
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((sock, _)) => {
                    if live.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                        live.fetch_sub(1, Ordering::AcqRel);
                        refuse_busy(sock);
                        continue;
                    }
                    let (jobs, live, budget) = (jobs.clone(), &live, &budget);
                    s.spawn(move || {
                        let _slot = Slot(live);
                        serve_connection(sock, &jobs, budget);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        // Database threads end once the open connections, which hold the
        // other senders, have answered.
        drop(jobs);
    });
    Ok(())
}

struct Slot<'a>(&'a AtomicUsize);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Job {
    request: Request,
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
    bytes: usize,
}

impl Held<'_> {
    fn grow(&mut self, n: usize) -> Result<(), Fail> {
        if !self.budget.take(n) {
            return Err(Fail::Answer(answer(503, "busy, try again later")));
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

impl Wire for TcpStream {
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

/// Reads one request from `wire` with buffering.
struct Reader<'w, W: Wire> {
    wire: &'w mut W,
    deadline: Instant,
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
        match self.wire.read_by(&mut chunk, self.deadline) {
            Ok(0) => Ok(false),
            Ok(n) => {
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
            held.grow(step)?;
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
/// charged to `budget` until it is dropped.
fn read_request<'b, W: Wire>(
    wire: &mut W,
    budget: &'b Budget,
    deadline: Instant,
) -> Result<Option<(Request, Held<'b>)>, Fail> {
    let mut r = Reader { wire, deadline, buf: Vec::new(), pos: 0 };
    let head_end = loop {
        if let Some(i) = r.buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if r.buf.len() > MAX_HEAD_BYTES {
            return Err(bad(431, "headers too large"));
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
    let mut held = Held { budget, bytes: 0 };
    if !(request.method == "POST" && request.path == "/webhooks/github") {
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
    match &expect[..] {
        [] => {}
        [one] if one.eq_ignore_ascii_case("100-continue") => {
            if declared != Some(0) && r.wire.send(b"HTTP/1.1 100 Continue\r\n\r\n").is_err() {
                return Err(Fail::Gone);
            }
        }
        _ => return Err(bad(417, "unsupported Expect")),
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
    let a = match jobs.send(Job { request, reply }) {
        Ok(()) => answered.recv().unwrap_or_else(|_| answer(503, "not stored")),
        Err(_) => answer(503, "not stored"),
    };
    drop(held);
    a
}

fn serve_connection(mut sock: TcpStream, jobs: &mpsc::Sender<Job>, budget: &Budget) {
    let _ = sock.set_nonblocking(false);
    let _ = sock.set_write_timeout(Some(WRITE_TIMEOUT));
    let result = match read_request(&mut sock, budget, Instant::now() + REQUEST_DEADLINE) {
        Ok(None) | Err(Fail::Gone) => return,
        Ok(Some((request, held))) => dispatch(jobs, request, held),
        Err(Fail::Answer(a)) => a,
    };
    let _ = sock.send(&encode(&result));
    finish(sock);
}

/// Over [`MAX_CONNECTIONS`]: answer without reading and close.
fn refuse_busy(mut sock: TcpStream) {
    let _ = sock.set_nonblocking(true);
    let _ = sock.write_all(&encode(&answer(503, "busy, try again later")));
}

/// Closes our side, then reads a little of what the client still sends,
/// so an answer sent before the body was read is not lost to a reset.
fn finish(mut sock: TcpStream) {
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
        413 => "Content Too Large",
        417 => "Expectation Failed",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Unknown",
    };
    format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
            let mut h = Held { budget: &budget, bytes: 0 };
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
        let mut sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap(); // connected, never sends
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8];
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
