//! Measures webhook ingestion: signature check plus durable insert, through
//! the same handler the server uses, against a database file.
//!
//! cargo run --release -p rivet-cli --example ingest_bench -- [deliveries] [payload-bytes]

use hmac::{KeyInit, Mac};
use rivet_cli::serve::handle;
use rivet_github::app::Secret;
use rivet_store::Store;

fn main() {
    let args: Vec<usize> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let n = args.first().copied().unwrap_or(2000);
    let size = args.get(1).copied().unwrap_or(8 * 1024);
    let secret = b"0123456789abcdef-bench".to_vec();
    let dir = std::env::temp_dir().join(format!("rivet-ingest-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("bench.db")).unwrap();
    let body = format!("{{\"pad\":\"{}\"}}", "x".repeat(size.saturating_sub(10)));
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(&secret).unwrap();
    mac.update(body.as_bytes());
    let sig = format!("sha256={}", hex::encode(mac.finalize().into_bytes()));
    let s = Secret::new(secret);
    let mut lat = Vec::with_capacity(n);
    let started = std::time::Instant::now();
    for i in 0..n {
        let headers = vec![
            ("x-github-event".to_string(), "ping".to_string()),
            ("x-github-delivery".to_string(), format!("bench-{i}")),
            ("x-hub-signature-256".to_string(), sig.clone()),
        ];
        let t = std::time::Instant::now();
        let a = handle(&store, &s, "POST", "/webhooks/github", &headers, body.as_bytes());
        lat.push(t.elapsed().as_micros());
        assert_eq!(a.status, 202);
    }
    let total = started.elapsed();
    lat.sort_unstable();
    let pct = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)];
    println!(
        "{n} deliveries of {size} bytes in {:.2}s: {:.0}/s, p50 {} us, p99 {} us",
        total.as_secs_f64(),
        n as f64 / total.as_secs_f64(),
        pct(0.50),
        pct(0.99)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
