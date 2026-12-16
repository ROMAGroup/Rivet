// Reviewer's throwaway prototype, used only to check that the hand-over
// tests pass once the receiver has a read timeout, refuses over-limit
// bodies without draining them, and gives each connection its own thread.
// Replaces `run` and `respond` in crates/rivet-cli/src/serve.rs (std only).
// A real fix would more likely move to a maintained server with body
// limits and timeouts; this only shows the tests are satisfiable.

/// Serves until `stop` is set. Binds before returning the bound address
/// through `on_ready`.
pub fn run(
    cfg: &ServeConfig,
    addr: &str,
    secret: Secret,
    stop: Arc<AtomicBool>,
    on_ready: impl FnOnce(std::net::SocketAddr),
) -> anyhow::Result<()> {
    Store::open(&cfg.db)?;
    let listener = std::net::TcpListener::bind(addr).map_err(|e| anyhow::anyhow!("cannot listen on {addr}: {e}"))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?;
    tracing::info!(%bound, threads = cfg.threads, "listening");
    on_ready(bound);
    let secret = Arc::new(secret);
    let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let max_conns = 256;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((sock, _)) => {
                if live.load(Ordering::Relaxed) >= max_conns {
                    continue; // dropped: closes the socket
                }
                live.fetch_add(1, Ordering::Relaxed);
                let (db, secret, live) = (cfg.db.clone(), secret.clone(), live.clone());
                std::thread::spawn(move || {
                    if let Ok(store) = Store::open(&db) {
                        let _ = respond(&store, &secret, sock);
                    }
                    live.fetch_sub(1, Ordering::Relaxed);
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            Err(e) => tracing::warn!(error = %e, "accept failed"),
        }
    }
    Ok(())
}

fn respond(store: &Store, secret: &Secret, mut sock: std::net::TcpStream) -> std::io::Result<()> {
    use std::io::Write;
    sock.set_nonblocking(false)?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    sock.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 64 * 1024 {
            return write_answer(&mut sock, answer(431, "headers too large"));
        }
        let n = sock.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut rl = lines.next().unwrap_or("").split(' ');
    let method = rl.next().unwrap_or("").to_ascii_uppercase();
    let path = rl.next().unwrap_or("").split('?').next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let declared: usize = match headers.iter().find(|(k, _)| k == "content-length") {
        Some((_, v)) => match v.parse() {
            Ok(n) => n,
            Err(_) => return write_answer(&mut sock, answer(400, "bad content-length")),
        },
        None => 0,
    };
    if declared > MAX_PAYLOAD_BYTES {
        return write_answer(&mut sock, answer(413, "payload too large"));
    }
    let mut body = buf[head_end + 4..].to_vec();
    body.truncate(declared);
    if body.len() < declared {
        let start = body.len();
        body.resize(declared, 0);
        if sock.read_exact(&mut body[start..]).is_err() {
            return write_answer(&mut sock, answer(408, "body not received"));
        }
    }
    let result = handle(store, secret, &method, &path, &headers, &body);
    write_answer(&mut sock, result)?;
    let _ = sock.flush();
    Ok(())
}

fn write_answer(sock: &mut std::net::TcpStream, a: Answer) -> std::io::Result<()> {
    use std::io::Write;
    write!(
        sock,
        "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        a.status,
        a.body.len(),
        a.body
    )
}
