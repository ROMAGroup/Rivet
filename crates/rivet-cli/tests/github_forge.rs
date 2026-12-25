//! `GithubForge`: what `--no-publish` stops, and how fetches are signed in.
//! The RSA key is generated per run with `openssl` and deleted afterwards.

use base64::Engine;
use rivet_cli::worker::{Forge, GithubForge};
use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, CheckRun, GithubError, env};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Log = Arc<Mutex<Vec<(String, String)>>>; // (method, url)

/// A GitHub API stand-in: tokens are named after the installation, and
/// every check run gets id 77. Every pull request is of repository 7.
fn mock() -> (String, Log) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    let log: Log = Arc::default();
    let seen = log.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            let url = req.url().to_string();
            seen.lock().unwrap().push((req.method().to_string(), url.clone()));
            let text = match url.strip_prefix("/app/installations/") {
                Some(rest) => {
                    let id = rest.split('/').next().unwrap_or("");
                    format!("{{\"token\":\"ghs_{id}\",\"expires_at\":\"2999-01-01T00:00:00Z\"}}")
                }
                None if url.contains("/pulls") => {
                    let side =
                        |name: &str| serde_json::json!({ "ref": name, "sha": "a".repeat(40), "repo": { "id": 7 } });
                    let one = serde_json::json!({ "number": 5, "title": "t", "state": "open",
                        "updated_at": "2026-12-13T10:00:00Z", "base": side("main"), "head": side("f") });
                    let list = url.contains("/pulls?");
                    if list { serde_json::json!([one]) } else { one }.to_string()
                }
                None => "{\"id\":77}".to_string(),
            };
            let _ = req.respond(tiny_http::Response::from_string(text).with_status_code(201));
        }
    });
    (base, log)
}

struct Key(std::path::PathBuf);

impl Key {
    fn new(tag: &str) -> Key {
        let dir = std::env::temp_dir().join(format!("rivet-forge-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("key.pem");
        let ok = std::process::Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
            .arg(&path)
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

fn forge(key: &Key, api: &str, publish: bool) -> GithubForge {
    let path = key.0.join("key.pem").display().to_string();
    let config = AppConfig::from_lookup(|k| match k {
        env::CLIENT_ID => Some("Iv1.test".into()),
        env::PRIVATE_KEY_FILE => Some(path.clone()),
        env::WEBHOOK_SECRET => Some("0123456789abcdef".into()),
        env::API_BASE => Some(api.into()),
        _ => None,
    })
    .unwrap();
    GithubForge { client: AppClient::new(config, false).unwrap(), git_base: "https://github.com".into(), publish }
}

fn run() -> CheckRun {
    CheckRun {
        name: "Rivet".into(),
        head_sha: "a".repeat(40),
        conclusion: "neutral".into(),
        title: "t".into(),
        summary: "s".into(),
    }
}

#[test]
fn no_publish_sends_nothing_to_github() {
    let key = Key::new("publish");
    let (api, log) = mock();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    assert_eq!(forge(&key, &api, false).publish(Some(42), &repo, &run()).unwrap(), None);
    assert!(log.lock().unwrap().is_empty(), "--no-publish must not even ask for a token");

    assert_eq!(forge(&key, &api, true).publish(Some(42), &repo, &run()).unwrap(), Some(77));
    let calls = log.lock().unwrap().clone();
    assert_eq!(
        calls,
        [
            ("POST".to_string(), "/app/installations/42/access_tokens".to_string()),
            ("POST".to_string(), "/repos/roma/fixture/check-runs".to_string()),
        ]
    );
    assert!(forge(&key, &api, true).publish(None, &repo, &run()).is_err(), "no installation, no publish");
}

#[test]
fn fetches_sign_in_with_the_installation_token() {
    let key = Key::new("fetch");
    let (api, _) = mock();
    let f = forge(&key, &api, false);
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    assert_eq!(f.clone_url(&repo), "https://github.com/roma/fixture.git");
    let auth = f.fetch_auth(Some(42), &repo).unwrap().expect("private repositories need a token");
    assert_eq!(auth.url_prefix, "https://github.com/");
    let basic = base64::engine::general_purpose::STANDARD.encode("x-access-token:ghs_42");
    assert_eq!(auth.header, format!("AUTHORIZATION: basic {basic}"));
    assert!(f.fetch_auth(None, &repo).is_err(), "no installation, no token");
}

/// The id that Rivet keeps reaches the client, for both questions.
#[test]
fn an_answer_counts_only_for_the_repository_that_is_meant() {
    let key = Key::new("meant");
    let (api, _) = mock();
    let f = forge(&key, &api, false);
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let most = Duration::from_secs(20);
    for id in [None, Some(7)] {
        assert_eq!(f.open_changes(42, &repo, id, most).unwrap().len(), 1);
        assert_eq!(f.change(42, &repo, id, 5, most).unwrap().number, 5);
    }
    let list = f.open_changes(42, &repo, Some(8), most).unwrap_err();
    let one = f.change(42, &repo, Some(8), 5, most).unwrap_err();
    for e in [list, one] {
        assert!(matches!(e.downcast_ref(), Some(GithubError::Taken(_))), "{e:#}");
    }
}
