//! Webhook receiver: request handling and a real HTTP round trip.

use hmac::{KeyInit, Mac};
use rivet_cli::serve::{ServeConfig, handle, run};
use rivet_github::app::Secret;
use rivet_store::Store;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const SECRET: &[u8] = b"0123456789abcdef-test";

fn sign(body: &[u8]) -> String {
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn headers(event: &str, delivery: &str, sig: &str) -> Vec<(String, String)> {
    vec![
        ("x-github-event".into(), event.into()),
        ("x-github-delivery".into(), delivery.into()),
        ("x-hub-signature-256".into(), sig.into()),
    ]
}

#[test]
fn verify_persist_then_acknowledge() {
    let store = Store::open_in_memory().unwrap();
    let secret = Secret::new(SECRET.to_vec());
    let body = br#"{"zen":"hi"}"#;
    let ok = headers("ping", "d-1", &sign(body));

    assert_eq!(handle(&store, &secret, "GET", "/healthz", &[], b"").status, 200);
    assert_eq!(handle(&store, &secret, "POST", "/webhooks/github", &ok, body).status, 202);
    assert_eq!(handle(&store, &secret, "POST", "/webhooks/github", &ok, body).status, 200, "redelivery");
    assert_eq!(store.queue_counts().unwrap().pending, 1, "stored once");

    let forged = headers("ping", "d-2", &sign(b"other body"));
    assert_eq!(handle(&store, &secret, "POST", "/webhooks/github", &forged, body).status, 401);
    let missing = vec![("x-github-event".to_string(), "ping".to_string())];
    assert_eq!(handle(&store, &secret, "POST", "/webhooks/github", &missing, body).status, 400);
    assert_eq!(handle(&store, &secret, "GET", "/webhooks/github", &ok, body).status, 405);
    assert_eq!(handle(&store, &secret, "POST", "/other", &ok, body).status, 404);
    let big = vec![b'x'; rivet_github::webhook::MAX_PAYLOAD_BYTES + 1];
    assert_eq!(handle(&store, &secret, "POST", "/webhooks/github", &ok, &big).status, 413);
    assert_eq!(store.queue_counts().unwrap().pending, 1, "rejected requests store nothing");
}

/// With the App's other content type each delivery would show a green tick on
/// GitHub, and Rivet could read none of them.
#[test]
fn a_delivery_sent_as_a_form_is_refused_with_the_setting_to_change() {
    let store = Store::open_in_memory().unwrap();
    let secret = Secret::new(SECRET.to_vec());
    let body = b"payload=%7B%22zen%22%3A%22hi%22%7D";
    let with = |kind: &str, sig: &str| {
        let mut h = headers("ping", "d-1", sig);
        h.push(("content-type".into(), kind.into()));
        handle(&store, &secret, "POST", "/webhooks/github", &h, body)
    };
    for kind in ["application/x-www-form-urlencoded", "Application/X-WWW-Form-Urlencoded; charset=utf-8"] {
        let said = with(kind, &sign(body));
        assert!(said.status == 415 && said.body.contains("application/json"), "{said:?}");
        assert_eq!(with(kind, &sign(b"other")).status, 401, "a stranger learns nothing");
    }
    assert_eq!(store.queue_counts().unwrap().pending, 0);
    assert_eq!(with("application/json", &sign(body)).status, 202);
}

#[test]
fn http_round_trip() {
    let dir = std::env::temp_dir().join(format!("rivet-serve-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("rivet.db");
    let cfg = ServeConfig { db: db.clone(), threads: 2 };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let s = stop.clone();
    let server =
        std::thread::spawn(move || run(&cfg, "127.0.0.1:0", Secret::new(SECRET.to_vec()), s, |a| tx.send(a).unwrap()));
    let addr = rx.recv().unwrap();
    let agent: ureq::Agent = ureq::Agent::config_builder().proxy(None).http_status_as_error(false).build().into();
    let url = format!("http://{addr}/webhooks/github");
    let body = br#"{"zen":"hi"}"#;
    let post = |delivery: &str, sig: &str| {
        agent
            .post(&url)
            .header("X-GitHub-Event", "ping")
            .header("X-GitHub-Delivery", delivery)
            .header("X-Hub-Signature-256", sig)
            .send(&body[..])
            .unwrap()
            .status()
            .as_u16()
    };
    assert_eq!(post("d-1", &sign(body)), 202);
    assert_eq!(post("d-1", &sign(body)), 200);
    assert_eq!(post("d-2", "sha256=00"), 401);
    let health = agent.get(&format!("http://{addr}/healthz")).call().unwrap();
    assert_eq!(health.status().as_u16(), 200);
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap().unwrap();
    assert_eq!(Store::open(&db).unwrap().queue_counts().unwrap().pending, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Starts `run` on a fresh database and returns its address, the stop flag,
/// the server thread and the database path.
fn start(
    tag: &str,
) -> (std::net::SocketAddr, Arc<AtomicBool>, std::thread::JoinHandle<anyhow::Result<()>>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("rivet-serve-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("rivet.db");
    let cfg = ServeConfig { db: db.clone(), threads: 1 };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let s = stop.clone();
    let server =
        std::thread::spawn(move || run(&cfg, "127.0.0.1:0", Secret::new(SECRET.to_vec()), s, |a| tx.send(a).unwrap()));
    (rx.recv().unwrap(), stop, server, db)
}

fn exchange(addr: std::net::SocketAddr, parts: &[&[u8]]) -> String {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    for p in parts {
        s.write_all(p).unwrap();
    }
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

#[test]
fn chunked_and_expect_continue_deliveries_are_stored() {
    let (addr, stop, server, db) = start("chunked");
    let body = br#"{"zen":"chunked"}"#;
    let head = format!(
        "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: c-1\r\n\
         X-Hub-Signature-256: {}\r\nTransfer-Encoding: chunked\r\n\r\n",
        sign(body)
    );
    let (a, b) = body.split_at(5);
    let chunks =
        format!("5\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n", String::from_utf8_lossy(a), b.len(), String::from_utf8_lossy(b));
    let out = exchange(addr, &[head.as_bytes(), chunks.as_bytes()]);
    assert!(out.starts_with("HTTP/1.1 202 Accepted\r\n"), "{out}");

    let head = format!(
        "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: c-2\r\n\
         X-Hub-Signature-256: {}\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
        sign(body),
        body.len()
    );
    let out = exchange(addr, &[head.as_bytes(), body]);
    assert!(out.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 202 Accepted\r\n"), "{out}");

    stop.store(true, Ordering::Relaxed);
    server.join().unwrap().unwrap();
    let mut store = Store::open(&db).unwrap();
    for _ in 0..2 {
        let ev = store.claim_next(rivet_store::now_ms(), 1000, Default::default()).unwrap().unwrap();
        assert_eq!(ev.payload, body, "stored body is the decoded body");
    }
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn an_early_refusal_reaches_the_client() {
    let (addr, stop, server, db) = start("refuse");
    // The body is never read, but the client still gets the answer rather
    // than a reset.
    let head = "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nContent-Length: 999999999\r\n\r\n";
    let out = exchange(addr, &[head.as_bytes(), &[b'x'; 32 * 1024]]);
    assert!(out.starts_with("HTTP/1.1 413 Content Too Large\r\n"), "{out}");
    assert!(out.ends_with("payload too large"), "{out}");
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}

#[test]
fn a_database_that_cannot_open_is_an_error_not_a_hang() {
    let dir = std::env::temp_dir().join(format!("rivet-serve-noopen-{}", std::process::id()));
    let cfg = ServeConfig { db: dir.join("missing-dir").join("rivet.db"), threads: 4 };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = run(&cfg, "127.0.0.1:0", Secret::new(SECRET.to_vec()), stop, |_| {});
        tx.send(r.is_err()).unwrap();
    });
    let failed = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("run returned");
    assert!(failed);
}

#[test]
fn connections_past_the_limit_keep_nobody_out() {
    use std::io::Write;
    let (addr, stop, server, db) = start("limit");
    let health = b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n";
    let most = rivet_cli::serve::MAX_CONNECTIONS;
    let mut idle: Vec<std::net::TcpStream> =
        (0..most + 10).map(|_| std::net::TcpStream::connect(addr).unwrap()).collect();
    idle[most].write_all(b"GET /hea").unwrap(); // a client part-way through its head
    std::thread::sleep(std::time::Duration::from_millis(300));
    let out = exchange(addr, &[health]);
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
    idle.clear();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let out = exchange(addr, &[health]);
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap().unwrap();
    let _ = std::fs::remove_dir_all(db.parent().unwrap());
}
