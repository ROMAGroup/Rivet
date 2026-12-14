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
