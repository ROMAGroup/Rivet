//! Independent re-review of PR #13 at c315d79 (reviewer
//! session_01DUMY7qdw8sKgnPcqgA3XBn). Copy to
//! crates/rivet-cli/tests/review_pr13_budget.rs.
//!
//! - declared_lengths_do_not_hold_the_body_budget FAILS on c315d79: the
//!   receiver takes a body's whole declared Content-Length from the shared
//!   64 MiB budget before any body byte arrives, so three unauthenticated
//!   connections that send only headers refuse every delivery with 503
//!   until their 30 s deadline, and can repeat. GitHub does not redeliver
//!   failed deliveries by itself.
//! - idle_connections_do_not_refuse_deliveries_for_the_whole_deadline: the
//!   connection-cap form of the same attack (as many silent sockets as the
//!   server takes). Recorded as #[ignore]d until unfinished connections
//!   made way for new ones.

use hmac::{KeyInit, Mac};
use rivet_cli::serve::{BODY_BUDGET_BYTES, MAX_CONNECTIONS, ServeConfig, run};
use rivet_github::app::Secret;
use rivet_github::webhook::MAX_PAYLOAD_BYTES;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SECRET: &[u8] = b"0123456789abcdef-review1213";

fn sign(body: &[u8]) -> String {
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    dir: std::path::PathBuf,
}

impl Server {
    fn start(tag: &str) -> Server {
        let dir = std::env::temp_dir().join(format!("rivet-rv1213-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = ServeConfig { db: dir.join("r.db"), threads: 1 };
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let st = stop.clone();
        // Detached: on the failing head the server would wait out the 30 s
        // deadline of the stalled connections before returning.
        std::thread::spawn(move || run(&cfg, "127.0.0.1:0", Secret::new(SECRET.to_vec()), st, |a| tx.send(a).unwrap()));
        Server { addr: rx.recv().unwrap(), stop, dir }
    }

    fn deliver(&self, delivery: &str) -> String {
        let body = br#"{"zen":"hi"}"#;
        let mut s = TcpStream::connect(self.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = format!(
            "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: {delivery}\r\n\
             X-Hub-Signature-256: {}\r\nContent-Length: {}\r\n\r\n",
            sign(body),
            body.len()
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Headers that declare a body, and then nothing: the attacker sends no
/// body bytes and needs no secret.
fn declare_only(addr: SocketAddr, n: usize) -> TcpStream {
    let mut s = TcpStream::connect(addr).unwrap();
    let head = format!(
        "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: x\r\n\
         X-Hub-Signature-256: sha256={}\r\nContent-Length: {n}\r\n\r\n",
        "0".repeat(64) // of the right form, or it is refused by its head
    );
    s.write_all(head.as_bytes()).unwrap();
    s
}

#[test]
fn declared_lengths_do_not_hold_the_body_budget() {
    let srv = Server::start("budget");
    let mut idle = Vec::new();
    let mut declared = 0;
    while declared < BODY_BUDGET_BYTES {
        let n = MAX_PAYLOAD_BYTES.min(BODY_BUDGET_BYTES - declared);
        idle.push(declare_only(srv.addr, n));
        declared += n;
    }
    assert!(idle.len() <= 3, "{} connections", idle.len());
    std::thread::sleep(Duration::from_millis(300));
    let out = srv.deliver("real-1");
    drop(idle);
    assert!(
        out.starts_with("HTTP/1.1 202"),
        "a signed 12-byte delivery was refused while {} connections sent only headers: {}",
        3,
        out.lines().next().unwrap_or("")
    );
}

#[test]
fn idle_connections_do_not_refuse_deliveries_for_the_whole_deadline() {
    let srv = Server::start("cap");
    let idle: Vec<TcpStream> = (0..MAX_CONNECTIONS).map(|_| TcpStream::connect(srv.addr).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let out = srv.deliver("real-2");
    drop(idle);
    assert!(out.starts_with("HTTP/1.1 202"), "{}", out.lines().next().unwrap_or(""));
}
