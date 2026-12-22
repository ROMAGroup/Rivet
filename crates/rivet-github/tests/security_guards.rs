//! Guards of the RivetGA client no other test noticed losing: what an
//! installation token may do, and how much of an answer is read or kept.
//! The RSA key is generated per run with `openssl` and deleted afterwards.

use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, GithubError, env};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

struct Key(PathBuf);

impl Key {
    fn new(tag: &str) -> Key {
        let dir = std::env::temp_dir().join(format!("rivet-guards-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
            .arg(dir.join("key.pem"))
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "openssl genpkey failed");
        Key(dir)
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Answers every request with `status` and `text`; records request bodies.
fn mock(status: u16, text: String) -> (String, Arc<Mutex<Vec<String>>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    let bodies: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = bodies.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            req.as_reader().read_to_string(&mut body).unwrap();
            seen.lock().unwrap().push(body);
            let _ = req.respond(tiny_http::Response::from_string(text.clone()).with_status_code(status));
        }
    });
    (base, bodies)
}

fn client(key: &Key, base: &str) -> AppClient {
    let path = key.0.join("key.pem").display().to_string();
    let config = AppConfig::from_lookup(|k| match k {
        env::CLIENT_ID => Some("Iv1.test".into()),
        env::PRIVATE_KEY_FILE => Some(path.clone()),
        env::WEBHOOK_SECRET => Some("0123456789abcdef".into()),
        env::API_BASE => Some(base.into()),
        _ => None,
    })
    .unwrap();
    AppClient::new(config, false).unwrap()
}

fn repo() -> RepoKey {
    RepoKey::parse("github:roma/fixture").unwrap()
}

/// Publishing a check run is the only thing Rivet writes. A token that could
/// do more would make any bug in Rivet a way to change the repository.
#[test]
fn tokens_ask_for_one_repository_and_exactly_these_permissions() {
    let key = Key::new("perms");
    let (base, bodies) = mock(201, r#"{"token":"ghs_test","expires_at":"2999-01-01T00:00:00Z"}"#.into());
    client(&key, &base).installation_token(42, &repo()).unwrap();
    let asked: serde_json::Value = serde_json::from_str(&bodies.lock().unwrap()[0]).unwrap();
    let want = serde_json::json!({
        "repositories": ["fixture"],
        "permissions": { "contents": "read", "pull_requests": "read", "checks": "write", "metadata": "read" },
    });
    assert_eq!(asked, want);
}

#[test]
fn an_oversized_answer_is_refused_and_a_long_message_is_cut() {
    let key = Key::new("size");
    let padded = format!(
        r#"{{"token":"ghs_test","expires_at":"2999-01-01T00:00:00Z","pad":"{}"}}"#,
        "x".repeat(10 * 1024 * 1024)
    );
    let (base, _) = mock(201, padded);
    let big = client(&key, &base).installation_token(42, &repo());
    assert!(matches!(big, Err(GithubError::Transport(_))), "read past the 10 MB limit");

    let (base, _) = mock(500, format!(r#"{{"message":"{}"}}"#, "m".repeat(5000)));
    match client(&key, &base).installation_token(42, &repo()) {
        Err(GithubError::Status { status: 500, message, .. }) => assert_eq!(message.len(), 300),
        other => panic!("unexpected: {other:?}"),
    }
}
