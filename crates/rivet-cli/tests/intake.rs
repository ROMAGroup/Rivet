//! Requests nobody signed must not keep signed ones out, whatever they do,
//! and a signed one is never refused for what others at its address did:
//! GitHub sends anyone's webhooks from the same addresses, and does not send
//! a refused delivery again.

use hmac::{KeyInit, Mac};
use rivet_cli::intake::IntakeLimits;
use rivet_cli::serve::{ServeConfig, run_with};
use rivet_github::app::Secret;
use rivet_store::Store;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{TryRecvError, channel};
use std::time::{Duration, Instant};

const SECRET: &[u8] = b"0123456789abcdef-intake";
const GITHUB: &str = "192.0.2.1";

fn sign(body: &[u8]) -> String {
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
    dir: PathBuf,
}

impl Server {
    fn start(tag: &str, threads: usize, limits: IntakeLimits) -> Server {
        let dir = std::env::temp_dir().join(format!("rivet-intake-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ServeConfig { db: dir.join("r.db"), threads };
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let s = stop.clone();
        let thread = std::thread::spawn(move || {
            run_with(&cfg, limits, "127.0.0.1:0", Secret::new(SECRET.to_vec()), s, |a| tx.send(a).unwrap())
        });
        Server { addr: rx.recv().unwrap(), stop, thread: Some(thread), dir }
    }

    fn connect(&self, bytes: &[u8]) -> TcpStream {
        let mut c = TcpStream::connect(self.addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let _ = c.write_all(bytes); // it may be refused before all is sent
        c
    }

    /// Sends a request and returns the status, or 0 without an answer, and
    /// the rest of the answer.
    fn ask(&self, bytes: &[u8]) -> (u16, String) {
        answer(self.connect(bytes))
    }

    fn deliver(&self, id: &str, from: &str) -> u16 {
        let body = br#"{"zen":"hi"}"#;
        self.ask(&[head(id, from, &sign(body), body.len()).as_bytes(), body].concat()).0
    }

    fn healthy(&self) -> bool {
        self.ask(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").0 == 200
    }

    fn stored(&self) -> u64 {
        Store::open(&self.dir.join("r.db")).unwrap().queue_counts().unwrap().pending
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().map(|t| t.join());
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn answer(mut c: TcpStream) -> (u16, String) {
    let mut out = String::new();
    let _ = c.read_to_string(&mut out);
    (out.get(9..12).and_then(|s| s.parse().ok()).unwrap_or(0), out)
}

fn head(id: &str, from: &str, signature: &str, length: usize) -> String {
    format!(
        "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: {id}\r\n\
         X-Hub-Signature-256: {signature}\r\nFly-Client-IP: {from}\r\nContent-Length: {length}\r\n\r\n"
    )
}

/// A signature of the right form that is not right.
fn forged() -> String {
    format!("sha256={}", "0".repeat(64))
}

fn behind_fly() -> IntakeLimits {
    IntakeLimits { behind_fly: true, ..IntakeLimits::default() }
}

/// Runs `what`, and says how much of a processor was left for one more thread
/// meanwhile, from 0 to 1: how long it was at the same small sum, had each taken
/// as long as the fastest. Others take the rest, on this machine or on its host.
fn with_share<T>(what: impl FnOnce() -> T) -> (T, f64) {
    let (on, ended) = channel::<()>();
    std::thread::scope(|t| {
        let share = t.spawn(move || {
            let (started, mut fastest, mut sums) = (Instant::now(), Duration::MAX, 0);
            while ended.try_recv() == Err(TryRecvError::Empty) {
                let from = Instant::now();
                std::hint::black_box((0..5000u64).fold(0, |a, i| std::hint::black_box(a ^ i)));
                fastest = fastest.min(from.elapsed());
                sums += 1;
            }
            fastest.as_secs_f64() * f64::from(sums) / started.elapsed().as_secs_f64()
        });
        let on = on; // goes with this thread, also when `what` panics
        let out = what();
        drop(on);
        (out, share.join().unwrap())
    })
}

/// 300 connections from five addresses, each with a perfect head, an
/// unfinished body and the patience to send it byte by byte. What the same
/// requests take while nobody is held is this machine's own time and does not
/// count: a slow one took over 4 seconds for 20 rounds, with nothing wrong. It
/// is taken before and after, never meanwhile, because what the held ones cost
/// everybody in this process does count. The shorter one counts: other tests of
/// this file hold connections too, in the same process and at the same time. To
/// wait for one of them takes longer than all rounds may.
///
/// Only a machine that others left less than a fifth of a processor, before and
/// after, gets more tries, each with a new server, and of each round its shortest
/// time counts: a wait for the held ones is there in every try, one for a
/// processor is not. What the held ones take of it earns no try.
#[test]
fn unfinished_requests_do_not_keep_signed_ones_out() {
    let limits = behind_fly();
    let most = Duration::from_secs(3);
    assert!(most < limits.body_grace);
    let round = |s: &Server, id: String| {
        let started = Instant::now();
        assert_eq!(s.deliver(&id, GITHUB), 202);
        assert!(s.healthy());
        started.elapsed()
    };
    let quiet = Server::start("quiet", 2, limits.clone());
    let alone = |when: usize| with_share(|| (0..20).map(|i| round(&quiet, format!("{when}-{i}"))).sum::<Duration>());
    let (mut own, mut share) = alone(0);
    let mut shortest = [Duration::MAX; 20];
    for tried in 1.. {
        let s = Server::start("slow", 2, limits.clone());
        let mut held: Vec<TcpStream> = (0..300)
            .map(|i| s.connect(head(&format!("x{i}"), &format!("198.51.100.{}", i % 5), &forged(), 5000).as_bytes()))
            .collect();
        for (i, shortest) in shortest.iter_mut().enumerate() {
            held.iter_mut().for_each(|c| {
                let _ = c.write_all(b"x");
            });
            *shortest = round(&s, format!("d{i}")).min(*shortest);
        }
        assert_eq!(s.stored(), 20);
        drop(held);
        drop(s);
        let (own_after, share_after) = alone(tried);
        own = own.min(own_after);
        let took: Duration = shortest.iter().sum();
        if took < own + most {
            break;
        }
        let spare = share.max(share_after);
        assert!(
            spare < 0.2 && tried < 5,
            "{took:?}, and {own:?} with nobody else there; try {tried}, {spare:.2} to spare"
        );
        share = share_after;
    }
}

/// Three addresses fill the memory for bodies with ones that never end.
#[test]
fn unfinished_bodies_do_not_use_up_the_memory_for_signed_ones() {
    let s = Server::start("memory", 2, behind_fly());
    let size = 24 * 1024 * 1024;
    let body = vec![b'x'; size - 1];
    let _held: Vec<TcpStream> = (0..3)
        .map(|i| {
            s.connect(&[head(&format!("x{i}"), &format!("198.51.100.{i}"), &forged(), size).as_bytes(), &body].concat())
        })
        .collect();
    assert_eq!(s.deliver("d1", GITHUB), 202);
    // Larger than all that is left, so somebody has to go.
    let big = format!("{{\"pad\":\"{}\"}}", "x".repeat(20 * 1024 * 1024));
    let (status, out) =
        s.ask(&[head("d2", GITHUB, &sign(big.as_bytes()), big.len()).as_bytes(), big.as_bytes()].concat());
    assert_eq!(status, 202, "{out}");
}

#[test]
fn a_signed_delivery_is_stored_whatever_its_address_did_before() {
    let limits = behind_fly();
    let most = limits.bad_signatures;
    let s = Server::start("shared", 2, limits);
    let bad = |i: u32| s.ask(&[head(&format!("x{i}"), GITHUB, &forged(), 2).as_bytes(), b"{}"].concat());
    // As if someone pointed a webhook of their own here, with a secret of
    // their own: GitHub sends it from its usual addresses.
    let said: Vec<(u16, String)> = (0..most + 10).map(bad).collect();
    assert_eq!(said[0].0, 401);
    let (status, text) = said.last().unwrap();
    assert!(*status == 429 && text.contains("\r\nRetry-After: 60\r\n"), "{text}");
    assert_eq!(s.deliver("d1", GITHUB), 202, "refused for what others did");
    assert_eq!(bad(999).0, 429, "a good one does not make bad ones right");
    assert_eq!(s.deliver("d2", GITHUB), 202);
    assert_eq!(bad(1000).0, 429);
    let other = s.ask(&[head("y", "198.51.100.7", &forged(), 2).as_bytes(), b"{}"].concat());
    assert_eq!(other.0, 401, "counted for each client");
}

/// Once an address has sent a good signature, nothing else it sends makes
/// the next delivery wait.
#[test]
fn an_address_that_signed_well_never_waits() {
    let s = Server::start("proven", 2, IntakeLimits { reading_per_client: 1, ..behind_fly() });
    assert_eq!(s.deliver("d1", GITHUB), 202);
    let _slow: Vec<TcpStream> =
        (0..5).map(|i| s.connect(head(&format!("x{i}"), GITHUB, &forged(), 5000).as_bytes())).collect();
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    assert_eq!(s.deliver("d2", GITHUB), 202);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

/// Requests from an address that signed well are not closed at once for
/// others, so they can fill the server. The health check still gets in, and
/// so do deliveries once the slow ones have shown to be slow.
#[test]
fn a_server_full_of_proven_clients_still_answers() {
    let s = Server::start("full", 2, IntakeLimits { open: 20, ..behind_fly() });
    assert_eq!(s.deliver("d1", GITHUB), 202);
    let _slow: Vec<TcpStream> =
        (0..20).map(|i| s.connect(head(&format!("x{i}"), GITHUB, &forged(), 5000).as_bytes())).collect();
    std::thread::sleep(Duration::from_millis(200));
    assert!(s.healthy());
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(s.deliver("d2", GITHUB), 202);
}

/// The time a body has starts once, not again with every byte.
#[test]
fn a_body_that_trickles_in_is_cut_off() {
    let grace = Duration::from_millis(500);
    let s = Server::start("trickle", 1, IntakeLimits { body_grace: grace, ..behind_fly() });
    let mut c = s.connect(head("x", "198.51.100.1", &forged(), 5000).as_bytes());
    let started = Instant::now();
    c.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
    let mut out = [0u8; 12];
    while c.read(&mut out).is_err() && started.elapsed() < grace * 10 {
        let _ = c.write_all(b"x");
    }
    assert_eq!(&out, b"HTTP/1.1 408");
    assert!(started.elapsed() < grace * 4, "{:?}", started.elapsed());
}

/// Anyone can write the header. Without the setting it says nothing.
#[test]
fn the_fly_header_is_not_believed_elsewhere() {
    let s = Server::start("spoof", 1, IntakeLimits { bad_signatures: 3, ..IntakeLimits::default() });
    let ask = |i: u32| s.ask(&[head("x", &format!("198.51.100.{i}"), &forged(), 2).as_bytes(), b"{}"].concat()).0;
    assert_eq!((0..5).map(ask).collect::<Vec<_>>(), [401, 401, 401, 429, 429]);
}

/// Nothing of a body is asked for or read when its head already shows that
/// it can't be a delivery. The client never sends one, so waiting for it
/// would end in 408.
#[test]
fn heads_github_would_not_send_are_refused_before_the_body() {
    let s = Server::start("heads", 1, behind_fly());
    let good = head("d1", GITHUB, &forged(), 5000).replace("Host: x", "Host: x\r\nExpect: 100-continue");
    let cases = [
        (good.replace("X-GitHub-Event: ping\r\n", ""), 400),
        (good.replace("X-GitHub-Delivery: d1\r\n", ""), 400),
        (good.replace("X-Hub-Signature-256", "X-Hub-Signature"), 400),
        (good.replace("Event: ping", "Event: Not An Event"), 400),
        (good.replace("sha256=", "sha1="), 401),
        (good.replace(&forged(), "sha256=00"), 401),
        (good.replace("Content-Length: 5000\r\n", ""), 411),
    ];
    for (head, want) in cases {
        let started = Instant::now();
        let (status, out) = s.ask(head.as_bytes());
        assert_eq!(status, want, "{head}{out}");
        assert!(started.elapsed() < Duration::from_secs(3), "{head}");
    }
}

/// The health check has a database thread of its own.
#[test]
fn health_is_answered_while_deliveries_wait_for_the_database() {
    let s = Server::start("health", 1, behind_fly());
    let blocker = rusqlite::Connection::open(s.dir.join("r.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let body = br#"{"zen":"hi"}"#;
    let waiting = s.connect(&[head("d1", GITHUB, &sign(body), body.len()).as_bytes(), body].concat());
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    assert!(s.healthy());
    assert!(started.elapsed() < Duration::from_secs(2));
    blocker.execute_batch("COMMIT").unwrap();
    assert_eq!(answer(waiting).0, 202);
}

/// A request that anyone could send does not lift the limits, even when it
/// was read to its end.
#[test]
fn a_finished_unsigned_request_does_not_lift_the_limits() {
    let s = Server::start("unproven", 2, IntakeLimits { reading_per_client: 1, ..behind_fly() });
    let from = "198.51.100.1";
    let whole = |id: &str| [head(id, from, &forged(), 2).as_bytes(), b"{}"].concat();
    assert_eq!(s.ask(&whole("x1")).0, 401);
    let _slow = s.connect(head("x2", from, &forged(), 5000).as_bytes());
    std::thread::sleep(Duration::from_millis(100));
    let mut next = s.connect(&whole("x3"));
    next.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
    assert!(next.read(&mut [0u8; 12]).is_err(), "read before its turn");
}

/// A head has a time of its own, much shorter than the whole request's.
#[test]
fn a_head_that_never_ends_is_cut_off() {
    let s = Server::start("head", 1, IntakeLimits { head: Duration::from_millis(300), ..behind_fly() });
    let started = Instant::now();
    assert_eq!(s.ask(b"GET /healthz HTTP/1.1\r\nHost: x\r\n").0, 408);
    assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
}

/// The server is full of one unfinished request from each of many
/// addresses. GitHub's burst, and strangers who keep coming, all find room.
#[test]
fn a_burst_gets_in_when_every_place_is_taken_by_another_address() {
    let s = Server::start("burst", 2, behind_fly());
    // Each a customer of its own: one gets 64 places at most.
    let slow = |i: usize| s.connect(head(&format!("s{i}"), &format!("2001:db8:{i:x}::1"), &forged(), 9000).as_bytes());
    let mut held: Vec<TcpStream> = (0..270).map(slow).collect();
    let lost = std::thread::scope(|t| {
        let flood = t.spawn(|| (270..400).map(slow).collect::<Vec<_>>());
        let burst: Vec<_> = (0..20)
            .map(|i| {
                t.spawn({
                    let s = &s;
                    move || s.deliver(&format!("d{i}"), GITHUB)
                })
            })
            .collect();
        let lost = burst.into_iter().map(|b| b.join().unwrap()).filter(|status| *status != 202).count();
        held.extend(flood.join().unwrap());
        lost
    });
    assert_eq!((lost, s.stored()), (0, 20));
    assert!(s.healthy());
}

/// GitHub is known from the moment its first signature is checked, however
/// long the volume takes to store what was signed. Or the rest of its burst,
/// still on its way, would be what makes way meanwhile.
#[test]
fn a_burst_is_not_closed_while_its_first_delivery_is_stored() {
    let settled = Duration::from_millis(600); // more than twice what it takes
    let s = Server::start("storing", 1, IntakeLimits { open: 30, ..behind_fly() });
    let blocker = rusqlite::Connection::open(s.dir.join("r.db")).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let body = vec![b'x'; 2000];
    let part = |i: usize, n: usize| {
        s.connect(&[head(&format!("d{i}"), GITHUB, &sign(&body), body.len()).as_bytes(), &body[..n]].concat())
    };
    let first = part(0, 2000);
    let mut rest: Vec<TcpStream> = (1..8).map(|i| part(i, 1000)).collect();
    std::thread::sleep(settled);
    let slow = |i: usize| s.connect(head(&format!("s{i}"), &format!("198.51.100.{i}"), &forged(), 9000).as_bytes());
    let held: Vec<TcpStream> = (0..40).map(slow).collect();
    std::thread::sleep(settled);
    for c in &mut rest {
        let _ = c.write_all(&body[1000..]); // it may be closed
    }
    blocker.execute_batch("COMMIT").unwrap();
    let lost = rest.into_iter().chain([first]).map(answer).filter(|(status, _)| *status != 202).count();
    assert_eq!((lost, s.stored()), (0, 8));
    drop(held);
}

/// A deploy: whoever is still sending when the time to stop is over is cut
/// off, or the server would wait as long as they like.
#[test]
fn a_stop_does_not_wait_for_those_who_never_finish() {
    let long = Duration::from_secs(60);
    let limits = IntakeLimits {
        head: long,
        body_grace: long,
        request: long,
        stop: Duration::from_millis(300),
        ..Default::default()
    };
    let mut s = Server::start("stop", 1, limits);
    let half_a_head = s.connect(b"POST /webhooks/github HTTP/1.1\r\nHost: x\r\n");
    let half_a_body = s.connect(format!("{}half", head("stop", GITHUB, &forged(), 1000)).as_bytes());
    std::thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    s.stop.store(true, Ordering::Relaxed);
    let ended = s.thread.take().unwrap().join().unwrap();
    assert!(ended.is_ok() && started.elapsed() < Duration::from_secs(20), "{ended:?} {:?}", started.elapsed());
    drop((half_a_head, half_a_body));
}

/// One address holds as many connections as it can without a word, and opens
/// others with a perfect head as fast as it can. So does one customer with an
/// IPv6 /48, from another network each time. GitHub's address is not known yet,
/// and its delivery takes a moment.
#[test]
fn no_flood_from_one_address_costs_a_delivery() {
    // Few enough seats that a flood this fast can fill them in time.
    let s = Server::start("one", 2, IntakeLimits { open: 160, ..behind_fly() });
    let on = AtomicBool::new(true);
    let keeps = |bytes: &dyn Fn(u16) -> String, most: usize, pause: Duration| {
        let mut held = std::collections::VecDeque::new();
        for i in (0..=u16::MAX).cycle().take_while(|_| on.load(Ordering::Relaxed)) {
            held.push_back(s.connect(bytes(i).as_bytes()));
            if held.len() > most {
                held.pop_front();
            }
            std::thread::sleep(pause);
        }
    };
    let perfect = |from: &str| head("s", from, &forged(), 9000);
    let mut statuses = vec![];
    std::thread::scope(|t| {
        t.spawn(|| keeps(&|_| "GET /x".into(), 600, Duration::from_millis(1)));
        t.spawn(|| keeps(&|_| perfect("203.0.113.7"), 60, Duration::from_millis(2)));
        t.spawn(|| keeps(&|i| perfect(&format!("2001:db8:7:{i:x}::1")), 400, Duration::from_millis(1)));
        t.spawn(|| keeps(&|_| "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n".into(), 60, Duration::from_millis(5)));
        let body = vec![b'x'; 2000];
        for i in 0..10 {
            std::thread::sleep(Duration::from_millis(300));
            // Never the same address, or its signature would vouch for it.
            let from = format!("192.0.2.{i}");
            let mut c =
                s.connect(&[head(&format!("d{i}"), &from, &sign(&body), 2000).as_bytes(), &body[..1000]].concat());
            std::thread::sleep(Duration::from_millis(300));
            let _ = c.write_all(&body[1000..]); // it may be closed
            statuses.push(answer(c).0);
        }
        on.store(false, Ordering::Relaxed); // before anything may fail, or it never ends
    });
    assert_eq!((statuses, s.stored()), (vec![202; 10], 10));
}

/// The hall has one place, and thirty deliveries come at once, each with its
/// head. None is closed for the next before somebody looked at it. (The first
/// may be let in before its head is sent. That is not so in each of three
/// rounds.)
#[test]
fn a_head_that_waits_to_be_read_is_not_closed_for_the_next() {
    let s = Server::start("unread", 2, IntakeLimits { hall: 1, ..behind_fly() });
    let body = br#"{"zen":"hi"}"#;
    let lost: Vec<usize> = (0..3)
        .map(|round| {
            let send = |i| {
                let head = head(&format!("d{round}-{i}"), GITHUB, &sign(body), body.len());
                s.connect(&[head.as_bytes(), body].concat())
            };
            let all: Vec<TcpStream> = (0..30).map(send).collect();
            all.into_iter().map(answer).filter(|a| a.0 != 202).count()
        })
        .collect();
    assert!(lost.contains(&0), "{lost:?}");
}

/// Those that send nothing, or half a head, are known for slow as soon as that
/// is read. Nobody waits until their time is over.
#[test]
fn a_hall_full_of_slow_ones_holds_nobody_up() {
    for half in ["", "POST /webhooks/github HTTP/1.1\r\nHost: "] {
        let s = Server::start("patient", 2, IntakeLimits { head: Duration::from_secs(60), ..behind_fly() });
        let _held: Vec<TcpStream> = (0..300).map(|_| s.connect(half.as_bytes())).collect();
        let at = Instant::now();
        assert_eq!(s.deliver("d", GITHUB), 202, "{half:?}");
        assert!(at.elapsed() < Duration::from_secs(8), "{half:?}: {:?}", at.elapsed());
    }
}

/// One address fills all the memory it can get, and keeps it. GitHub, not
/// known yet, sends two of the largest payloads there are at once.
#[test]
fn no_memory_one_address_holds_costs_a_large_delivery() {
    let s = Server::start("large", 2, behind_fly());
    let full = 25 * 1024 * 1024;
    let body = vec![b'x'; full];
    let mut held: Vec<TcpStream> = Vec::new();
    std::thread::scope(|t| {
        for i in 0..8 {
            let mut c = s.connect(head(&format!("s{i}"), "203.0.113.7", &forged(), full).as_bytes());
            held.push(c.try_clone().unwrap());
            t.spawn(move || {
                let _ = c.set_write_timeout(Some(Duration::from_secs(1)));
                let _ = c.write_all(&vec![b'x'; full - 1]); // never its end
            });
        }
        std::thread::sleep(Duration::from_millis(700));
        let sent: Vec<_> = (0..2)
            .map(|i| {
                let (s, body) = (&s, &body);
                t.spawn(move || {
                    let mut c = s.connect(head(&format!("d{i}"), GITHUB, &sign(body), full).as_bytes());
                    let _ = c.write_all(body);
                    answer(c).0
                })
            })
            .collect();
        assert_eq!(sent.into_iter().map(|d| d.join().unwrap()).collect::<Vec<_>>(), [202, 202]);
    });
    assert_eq!(s.stored(), 2);
}

/// A body that waits for a larger one of its client is not slow itself.
#[test]
fn waiting_for_another_body_takes_none_of_its_own_time() {
    let limits = IntakeLimits { held_per_client: 64 * 1024, body_grace: Duration::from_millis(500), ..behind_fly() };
    let s = Server::start("waits", 2, limits);
    let (large, small) = (vec![b'x'; 256 * 1024], vec![b'y'; 130 * 1024]);
    let mut first = s.connect(head("large", GITHUB, &sign(&large), large.len()).as_bytes());
    first.write_all(&large[..200 * 1024]).unwrap();
    std::thread::sleep(Duration::from_millis(200)); // it is the larger one
    let mut second = s.connect(head("small", GITHUB, &sign(&small), small.len()).as_bytes());
    second.write_all(&small).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    first.write_all(&large[200 * 1024..]).unwrap();
    assert_eq!((answer(first).0, answer(second).0), (202, 202));
}
