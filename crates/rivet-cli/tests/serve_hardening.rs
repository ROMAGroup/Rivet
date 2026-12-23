//! Hand-over tests from the independent review of PR #13.
//! Copy to crates/rivet-cli/tests/serve_hardening.rs.
//!
//! - huge_declared_length_does_not_kill_server and
//!   stalled_body_does_not_block_intake FAIL on 208d186 (defects).
//! - store_failure_is_not_acknowledged, realistic_payload_round_trip and
//!   default_bind_is_loopback PASS on 208d186; they pin lines no test
//!   covered (sabotage went uncaught). store_failure_is_not_acknowledged
//!   needs `rusqlite = { version = "0.44", features = ["bundled"] }` in
//!   rivet-cli's [dev-dependencies] (same version rivet-store uses).

use hmac::{KeyInit, Mac};
use rivet_cli::serve::{ServeConfig, handle, run};
use rivet_github::app::Secret;
use rivet_store::Store;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const SECRET: &str = "0123456789abcdef-handover";

fn sign(body: &[u8]) -> String {
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn tmp(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("rivet-ho13-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The real `rivet serve` binary in a child process, so a crash cannot take
/// the test runner with it.
struct Served {
    child: Child,
    addr: SocketAddr,
    dir: std::path::PathBuf,
}

impl Served {
    fn start(tag: &str, extra: &[&str]) -> Served {
        let dir = tmp(tag);
        let db = dir.join("r.db");
        let mut args = vec!["serve", "--db", db.to_str().unwrap()];
        args.extend_from_slice(extra);
        let mut child = Command::new(env!("CARGO_BIN_EXE_rivet"))
            .args(&args)
            .env("RIVET_GITHUB_WEBHOOK_SECRET", SECRET)
            .env_remove("RIVET_GITHUB_WEBHOOK_SECRET_FILE")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut err = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        let addr = loop {
            line.clear();
            assert!(err.read_line(&mut line).unwrap() > 0, "server exited before listening");
            if let Some(rest) = line.split("bound=").nth(1) {
                break rest.split_whitespace().next().unwrap().parse().unwrap();
            }
        };
        // Keep draining stderr so the child never blocks on a full pipe.
        std::thread::spawn(move || std::io::copy(&mut err, &mut std::io::sink()));
        Served { child, addr, dir }
    }

    fn healthz(&self) -> std::io::Result<String> {
        self.get("/healthz")
    }

    fn get(&self, path: &str) -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&self.addr, Duration::from_secs(2))?;
        s.set_read_timeout(Some(Duration::from_secs(15)))?;
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn post_head(delivery: &str, content_length: u64) -> String {
    format!(
        "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: {delivery}\r\n\
         X-Hub-Signature-256: sha256={}\r\nContent-Length: {content_length}\r\n\r\n",
        "0".repeat(64) // of the right form, or it is refused by its head
    )
}

/// One unauthenticated request that declares a huge body must not abort
/// the receiver. On 208d186 tiny_http's body reader allocates the whole
/// declared length when the request is dropped after the 413, and the
/// process dies with "memory allocation of ... bytes failed".
#[test]
fn huge_declared_length_does_not_kill_server() {
    let mut srv = Served::start("huge", &["--addr", "127.0.0.1:0", "--threads", "1"]);
    let mut s = TcpStream::connect(srv.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(post_head("huge-1", 1_000_000_000_000).as_bytes()).unwrap();
    s.write_all(b"{}").unwrap();
    let mut buf = [0u8; 64];
    let _ = s.read(&mut buf); // 413 is fine; what matters is what follows
    drop(s);
    std::thread::sleep(Duration::from_millis(500));
    assert!(srv.alive(), "rivet serve died after one unauthenticated request");
    let h = srv.healthz().expect("server still answers");
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
}

/// A client that declares a body and never sends it must not stop other
/// deliveries. On 208d186 there is no read timeout: the handler thread
/// waits forever, so `--threads` such connections (8 by default) stop all
/// intake, and GitHub does not retry deliveries that timed out.
#[test]
fn stalled_body_does_not_block_intake() {
    let srv = Served::start("stall", &["--addr", "127.0.0.1:0", "--threads", "1"]);
    let mut slow = TcpStream::connect(srv.addr).unwrap();
    slow.write_all(post_head("slow-1", 5000).as_bytes()).unwrap(); // > 1024: streamed, not prebuffered
    std::thread::sleep(Duration::from_millis(300));
    let h = srv.healthz();
    drop(slow);
    let h = h.expect("healthz answered while one client stalls its body");
    assert!(h.starts_with("HTTP/1.1 200"), "{h}");
}

/// The repo rule: acknowledge only after the delivery is durably stored.
/// If the store fails, the answer must not be 2xx.
#[test]
fn store_failure_is_not_acknowledged() {
    let dir = tmp("storefail");
    let db = dir.join("r.db");
    let store = Store::open(&db).unwrap();
    // Break the events table from outside, as a full disk or corruption would.
    rusqlite::Connection::open(&db).unwrap().execute_batch("DROP TABLE events;").unwrap();
    let body = br#"{"zen":"hi"}"#;
    let headers = vec![
        ("x-github-event".to_string(), "ping".to_string()),
        ("x-github-delivery".to_string(), "sf-1".to_string()),
        ("x-hub-signature-256".to_string(), sign(body)),
    ];
    let a = handle(&store, &Secret::new(SECRET.as_bytes().to_vec()), "POST", "/webhooks/github", &headers, body);
    assert!(a.status >= 500, "acknowledged a delivery that was not stored: {}", a.status);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Real GitHub payloads are many kilobytes. Bodies over 1 KiB take a
/// different path in tiny_http (streamed, not prebuffered), and the only
/// HTTP test sent 12 bytes.
#[test]
fn realistic_payload_round_trip() {
    let dir = tmp("big");
    let db = dir.join("r.db");
    let cfg = ServeConfig { db: db.clone(), threads: 1 };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let st = stop.clone();
    let server = std::thread::spawn(move || {
        run(&cfg, "127.0.0.1:0", Secret::new(SECRET.as_bytes().to_vec()), st, |a| tx.send(a).unwrap())
    });
    let addr: SocketAddr = rx.recv().unwrap();
    let body = format!("{{\"pad\":\"{}\"}}", "x".repeat(64 * 1024));
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!(
        "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nConnection: close\r\nX-GitHub-Event: ping\r\n\
         X-GitHub-Delivery: big-1\r\nX-Hub-Signature-256: {}\r\nContent-Length: {}\r\n\r\n",
        sign(body.as_bytes()),
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(body.as_bytes()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 202"), "{out}");
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap().unwrap();
    let mut store = Store::open(&db).unwrap();
    let ev = store.claim_next(rivet_store::now_ms(), 1000, Default::default()).unwrap().unwrap();
    assert_eq!(ev.payload, body.as_bytes(), "stored body is the received body");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Without --addr the receiver must listen on loopback only (the TLS proxy
/// sits in front). Needs port 8080 free.
#[test]
fn default_bind_is_loopback() {
    let srv = Served::start("defaddr", &["--threads", "1"]);
    assert!(srv.addr.ip().is_loopback(), "default bind is {}", srv.addr);
}

/// A deploy stops the server in the middle of a delivery. GitHub would not
/// send it again, so it is finished first; nothing new is taken in.
#[test]
#[cfg(unix)]
fn a_server_told_to_stop_finishes_the_delivery_it_is_reading() {
    let mut srv = Served::start("term", &["--addr", "127.0.0.1:0", "--threads", "1"]);
    let _silent = TcpStream::connect(srv.addr).unwrap();
    let body = vec![b' '; 5000];
    let mut s = TcpStream::connect(srv.addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = post_head("term-1", 5000).replace(&format!("sha256={}", "0".repeat(64)), &sign(&body));
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(&body[..4000]).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let told = std::process::Command::new("kill").args(["-TERM", &srv.child.id().to_string()]).status().unwrap();
    assert!(told.success());
    std::thread::sleep(Duration::from_millis(300));
    assert!(TcpStream::connect(srv.addr).is_err(), "still takes in new connections");
    s.write_all(&body[4000..]).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 202"), "{out}");
    let started = std::time::Instant::now();
    while srv.alive() {
        assert!(started.elapsed() < Duration::from_secs(15), "still running");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(srv.child.wait().unwrap().success());
    assert_eq!(Store::open(&srv.dir.join("r.db")).unwrap().queue_counts().unwrap().pending, 1);
}

/// `/readyz` tells anyone whether Rivet works, in fixed words and without a
/// number; `/healthz`, which decides whether deliveries come here at all,
/// does not fail for it.
#[test]
fn readiness_is_told_apart_from_health() {
    let srv = Served::start("ready", &["--addr", "127.0.0.1:0", "--threads", "1"]);
    let not = srv.get("/readyz").unwrap();
    assert!(not.starts_with("HTTP/1.1 503") && not.ends_with("\r\n\r\nnot ready: worker stalled"), "{not}");
    assert!(srv.healthz().unwrap().starts_with("HTTP/1.1 200"));
    let db = srv.dir.join("r.db");
    std::fs::write(rivet_cli::ready::beat_file(&db), "").unwrap();
    let started = std::time::Instant::now();
    let yes = loop {
        let answer = srv.get("/readyz").unwrap();
        if answer.starts_with("HTTP/1.1 200") {
            break answer;
        }
        assert!(started.elapsed() < Duration::from_secs(15), "{answer}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(yes.ends_with("\r\n\r\nready"), "{yes}");

    // The database is busy: the question waits for it, the health check not.
    let c = rusqlite::Connection::open(&db).unwrap();
    std::thread::sleep(Duration::from_millis(5100)); // until the last answer is too old
    c.execute_batch("BEGIN IMMEDIATE").unwrap();
    std::thread::scope(|s| {
        let asked = s.spawn(|| srv.get("/readyz").unwrap());
        std::thread::sleep(Duration::from_millis(300));
        let started = std::time::Instant::now();
        assert!(srv.healthz().unwrap().starts_with("HTTP/1.1 200"));
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert!(!asked.is_finished());
        c.execute_batch("COMMIT").unwrap();
        assert!(asked.join().unwrap().starts_with("HTTP/1.1 200"));
    });
}
