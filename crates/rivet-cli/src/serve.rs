//! Webhook receiver. Verifies the signature, stores the delivery durably,
//! then acknowledges. Nothing else happens on the request path: analysis is
//! the worker's job, so GitHub always gets a fast answer.

use rivet_core::repo::Provider;
use rivet_github::app::Secret;
use rivet_github::webhook::{MAX_PAYLOAD_BYTES, WebhookHeaders, verify_signature};
use rivet_store::NewEvent;
use rivet_store::Store;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Server settings.
#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Database file.
    pub db: PathBuf,
    /// Request-handling threads, each with its own database connection.
    pub threads: usize,
}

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
                    // Not stored: GitHub must see a failure so it can redeliver.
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
    Store::open(&cfg.db)?; // runs migrations once, before any thread starts
    let server = Arc::new(tiny_http::Server::http(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?);
    let bound = server.server_addr().to_ip().ok_or_else(|| anyhow::anyhow!("not an IP listener"))?;
    tracing::info!(%bound, threads = cfg.threads, "listening");
    on_ready(bound);
    let secret = Arc::new(secret);
    std::thread::scope(|s| -> anyhow::Result<()> {
        let mut handles = Vec::new();
        for _ in 0..cfg.threads.max(1) {
            let store = Store::open(&cfg.db)?;
            let (server, secret, stop) = (server.clone(), secret.clone(), stop.clone());
            handles.push(s.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let req = match server.recv_timeout(std::time::Duration::from_millis(200)) {
                        Ok(Some(r)) => r,
                        Ok(None) => continue,
                        Err(e) => {
                            tracing::warn!(error = %e, "accept failed");
                            continue;
                        }
                    };
                    respond(&store, &secret, req);
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
        Ok(())
    })
}

fn respond(store: &Store, secret: &Secret, mut req: tiny_http::Request) {
    let method = req.method().to_string().to_ascii_uppercase();
    let path = req.url().split('?').next().unwrap_or("").to_string();
    let declared = req.body_length().unwrap_or(0);
    let headers: Vec<(String, String)> =
        req.headers().iter().map(|h| (h.field.as_str().as_str().to_ascii_lowercase(), h.value.to_string())).collect();
    let result = if declared > MAX_PAYLOAD_BYTES {
        answer(413, "payload too large")
    } else {
        let mut body = Vec::new();
        match req.as_reader().take(MAX_PAYLOAD_BYTES as u64 + 1).read_to_end(&mut body) {
            Ok(_) => handle(store, secret, &method, &path, &headers, &body),
            Err(_) => answer(400, "could not read body"),
        }
    };
    let resp = tiny_http::Response::from_string(result.body).with_status_code(result.status);
    let _ = req.respond(resp);
}
