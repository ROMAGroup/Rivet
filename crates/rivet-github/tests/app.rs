//! RivetGA client against a local mock of the GitHub API. The RSA key is
//! generated for each run with `openssl` and never stored in the repository.

use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, CheckRun, GithubError, env};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Keys {
    dir: PathBuf,
}

impl Keys {
    fn new(tag: &str) -> Keys {
        let dir = std::env::temp_dir().join(format!("rivet-app-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ok = Command::new("openssl")
            .args(["genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out"])
            .arg(dir.join("key.pem"))
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "openssl genpkey failed");
        let ok = Command::new("openssl")
            .args(["pkey", "-pubout", "-in"])
            .arg(dir.join("key.pem"))
            .arg("-out")
            .arg(dir.join("pub.pem"))
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "openssl pkey failed");
        std::fs::write(dir.join("secret"), "0123456789abcdef-secret\n").unwrap();
        Keys { dir }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

type Log = Arc<Mutex<Vec<(String, String, String, String)>>>;

/// Serves canned answers and records (method, url, authorization, body).
fn mock() -> (String, Log) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    let log: Log = Arc::default();
    let seen = log.clone();
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            let mut body = String::new();
            req.as_reader().read_to_string(&mut body).unwrap();
            let auth = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .map(|h| h.value.to_string())
                .unwrap_or_default();
            let url = req.url().to_string();
            seen.lock().unwrap().push((req.method().to_string(), url.clone(), auth, body));
            let expires = "2099-01-01T00:00:00Z";
            let (status, text) = match url.as_str() {
                "/app/installations/42/access_tokens" => {
                    (201, format!("{{\"token\":\"ghs_test\",\"expires_at\":\"{expires}\"}}"))
                }
                "/repos/roma/fixture/check-runs" => (201, "{\"id\": 7}".to_string()),
                u if u.starts_with("/repos/roma/fixture/pulls") => (200, pulls()),
                u if u.starts_with("/repos/roma/big/pulls") => (200, longest_pulls(u)),
                _ => (403, "{\"message\":\"API rate limit exceeded\"}".to_string()),
            };
            let resp = tiny_http::Response::from_string(text)
                .with_status_code(status)
                .with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap())
                .with_header("Retry-After: 30".parse::<tiny_http::Header>().unwrap());
            let _ = req.respond(resp);
        }
    });
    (base, log)
}

fn pulls() -> String {
    let sha = "a".repeat(40);
    format!(
        "[{{\"number\":3,\"title\":\"Add cache\",\"state\":\"open\",\"draft\":false,\"updated_at\":\"2026-12-13T08:30:00Z\",\
         \"base\":{{\"ref\":\"main\",\"sha\":\"{sha}\"}},\"head\":{{\"ref\":\"claude/cache\",\"sha\":\"{sha}\"}}}}]"
    )
}

/// A page of 45 pull requests that say as much as GitHub lets them.
fn longest_pulls(url: &str) -> String {
    let get = |name: &str| -> usize {
        url.split(['?', '&']).find_map(|p| p.strip_prefix(name)?.strip_prefix('=')).unwrap().parse().unwrap()
    };
    let (each, page) = (get("per_page"), get("page"));
    let side = |name: &str| serde_json::json!({ "ref": name, "sha": "a".repeat(40) });
    let numbers = (1..=45).skip(each * (page - 1)).take(each);
    let all = numbers.map(|n| {
        serde_json::json!({ "number": n, "title": "t", "state": "open", "body": "\u{1f980}".repeat(65_536),
            "updated_at": "2026-12-13T08:30:00Z", "base": side("main"), "head": side("f") })
    });
    serde_json::Value::from(all.collect::<Vec<_>>()).to_string()
}

fn config(keys: &Keys, base: &str) -> AppConfig {
    let vars: HashMap<&str, String> = HashMap::from([
        (env::CLIENT_ID, "Iv1.test".to_string()),
        (env::PRIVATE_KEY_FILE, keys.dir.join("key.pem").display().to_string()),
        (env::WEBHOOK_SECRET_FILE, keys.dir.join("secret").display().to_string()),
        (env::API_BASE, base.to_string()),
    ]);
    AppConfig::from_lookup(|k| vars.get(k).cloned()).unwrap()
}

#[derive(serde::Deserialize)]
struct Claims {
    iss: String,
    iat: u64,
    exp: u64,
}

#[test]
fn tokens_check_runs_and_reconciliation() {
    let keys = Keys::new("flow");
    let (base, log) = mock();
    let cfg = config(&keys, &base);
    assert_eq!(
        cfg.webhook_secret.as_ref().unwrap().expose(),
        b"0123456789abcdef-secret",
        "trailing newline is trimmed"
    );
    let client = AppClient::new(cfg, false).unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();

    let t1 = client.installation_token(42, &repo).unwrap();
    let t2 = client.installation_token(42, &repo).unwrap();
    assert_eq!(t1.expose(), "ghs_test");
    assert_eq!(t2.expose(), "ghs_test");
    assert!(!format!("{t1:?}").contains("ghs_test"), "Debug must not show the token");

    let id = client
        .create_check_run(
            &t1,
            &repo,
            &CheckRun {
                name: "Rivet: Change Passport".into(),
                head_sha: "b".repeat(40),
                conclusion: "neutral".into(),
                title: "2 files changed".into(),
                summary: "summary".into(),
            },
        )
        .unwrap();
    assert_eq!(id, 7);
    let open = client.open_pull_requests(&t1, &repo, None).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].number, 3);
    assert_eq!(open[0].head_ref, "claude/cache");

    let log = log.lock().unwrap();
    let token_calls: Vec<_> = log.iter().filter(|r| r.1.ends_with("/access_tokens")).collect();
    assert_eq!(token_calls.len(), 1, "the second token comes from the cache");
    let (_, _, auth, body) = token_calls[0];
    let jwt = auth.strip_prefix("Bearer ").unwrap();
    let pubkey = std::fs::read(keys.dir.join("pub.pem")).unwrap();
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_required_spec_claims(&["exp", "iss"]);
    let claims =
        jsonwebtoken::decode::<Claims>(jwt, &jsonwebtoken::DecodingKey::from_rsa_pem(&pubkey).unwrap(), &validation)
            .unwrap()
            .claims;
    assert_eq!(claims.iss, "Iv1.test");
    assert!(claims.exp - claims.iat <= 600, "GitHub rejects JWTs valid for more than 10 minutes");
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["repositories"], serde_json::json!(["fixture"]));
    assert_eq!(body["permissions"]["checks"], "write");
    assert_eq!(body["permissions"]["contents"], "read");
    assert_eq!(body["permissions"].as_object().unwrap().len(), 4);

    let check = log.iter().find(|r| r.1.ends_with("/check-runs")).unwrap();
    assert_eq!(check.2, "Bearer ghs_test");
    let body: serde_json::Value = serde_json::from_str(&check.3).unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["conclusion"], "neutral");
}

#[test]
fn errors_carry_status_and_retry_after() {
    let keys = Keys::new("err");
    let (base, _) = mock();
    let client = AppClient::new(config(&keys, &base), false).unwrap();
    let repo = RepoKey::parse("github:roma/other").unwrap();
    match client.installation_token(9, &repo) {
        Err(GithubError::Status { status: 403, retry_after: Some(30), message, .. }) => {
            assert!(message.contains("rate limit"));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn config_is_validated_and_redacted() {
    let keys = Keys::new("cfg");
    let key = keys.dir.join("key.pem").display().to_string();
    let missing = AppConfig::from_lookup(|_| None).unwrap_err();
    assert!(missing.to_string().contains(env::CLIENT_ID));
    let short = AppConfig::from_lookup(|k| match k {
        env::APP_ID => Some("123".into()),
        env::PRIVATE_KEY_FILE => Some(key.clone()),
        env::WEBHOOK_SECRET => Some("short".into()),
        _ => None,
    })
    .unwrap_err();
    assert!(short.to_string().contains("at least 16"));
    // Only the webhook server needs it, so nobody else has to be given it.
    let without = |k: &str| match k {
        env::APP_ID => Some("123".to_string()),
        env::PRIVATE_KEY_FILE => Some(key.clone()),
        _ => None,
    };
    assert!(AppConfig::from_lookup(without).unwrap().webhook_secret.is_none());
    assert!(rivet_github::app::webhook_secret_from_lookup(without).is_err());
    let plain_http = AppConfig::from_lookup(|k| match k {
        env::APP_ID => Some("123".into()),
        env::PRIVATE_KEY_FILE => Some(key.clone()),
        env::WEBHOOK_SECRET => Some("0123456789abcdef".into()),
        env::API_BASE => Some("http://example.com".into()),
        _ => None,
    })
    .unwrap_err();
    assert!(plain_http.to_string().contains("https"));
    let ok = AppConfig::from_lookup(|k| match k {
        env::APP_ID => Some("123".into()),
        env::PRIVATE_KEY_FILE => Some(key.clone()),
        env::WEBHOOK_SECRET => Some("0123456789abcdef".into()),
        _ => None,
    })
    .unwrap();
    let shown = format!("{ok:?}");
    assert!(!shown.contains("PRIVATE KEY") && !shown.contains("0123456789abcdef"), "{shown}");
    let bad_key = AppConfig { private_key: rivet_github::app::Secret::new(b"not a key".to_vec()), ..ok };
    assert!(matches!(AppClient::new(bad_key, false), Err(GithubError::Key(_))));
}

/// Anyone can open pull requests with long descriptions. However many there
/// are, they can all be listed.
#[test]
fn open_pull_requests_are_listed_however_much_they_say() {
    let keys = Keys::new("long");
    let (base, _) = mock();
    let client = AppClient::new(config(&keys, &base), false).unwrap();
    let token = client.installation_token(42, &RepoKey::parse("github:roma/fixture").unwrap()).unwrap();
    let open = client.open_pull_requests(&token, &RepoKey::parse("github:roma/big").unwrap(), None).unwrap();
    assert_eq!(open.iter().map(|c| c.number).collect::<Vec<_>>(), (1..=45).collect::<Vec<_>>());
}

/// The worker does nothing else meanwhile, so the latest pull requests are
/// read for so long and no longer, whatever GitHub does.
#[test]
fn a_list_ends_in_time() {
    let keys = Keys::new("time");
    // Answers at once, up to this page of a repository without end.
    let slow_from = |page: usize| {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for req in server.incoming_requests() {
                let url = req.url().to_string();
                let json = "Content-Type: application/json".parse::<tiny_http::Header>().unwrap();
                let say = |text: String| tiny_http::Response::from_string(text).with_header(json);
                if url.ends_with("/pulls/7") {
                    held.push(req);
                    continue;
                }
                let Some((_, n)) = url.split_once("&page=") else {
                    let token = r#"{"token":"ghs_test","expires_at":"2099-01-01T00:00:00Z"}"#;
                    match page {
                        0 => held.push(req),
                        _ => req.respond(say(token.into()).with_status_code(201)).unwrap(),
                    }
                    continue;
                };
                assert!(url.contains("sort=updated&direction=desc"), "the latest first: {url}");
                let n: usize = n.parse().unwrap();
                if n >= page {
                    held.push(req);
                    continue;
                }
                let side = |name: &str| serde_json::json!({ "ref": name, "sha": "a".repeat(40) });
                let all: Vec<_> = (0..30)
                    .map(|i| {
                        serde_json::json!({ "number": n * 100 + i, "title": "t", "state": "open",
                            "updated_at": "2026-12-13T08:30:00Z", "base": side("main"), "head": side("f") })
                    })
                    .collect();
                req.respond(say(serde_json::Value::from(all).to_string())).unwrap();
            }
        });
        base
    };
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    for (page, found) in [(0, None), (1, None), (3, Some(60)), (usize::MAX, Some(0))] {
        let client = AppClient::new(config(&keys, &slow_from(page)), false).unwrap();
        let start = Instant::now();
        let list = client.latest_pull_requests(42, &repo, None, Duration::from_millis(700));
        let took = start.elapsed();
        assert!(took < Duration::from_secs(3), "page {page}: {took:?}");
        match (list, found) {
            (Ok(list), Some(0)) => assert!(list.len() >= 30 && list.len() % 30 == 0, "{}", list.len()),
            (Ok(list), Some(n)) => assert_eq!(list.len(), n),
            (Err(e), None) => assert!(e.outage().is_some(), "{e}"),
            (list, _) => panic!("page {page}: {list:?}"),
        }
        // Nor does the question about one take longer.
        let start = Instant::now();
        let one = client.pull_request(42, &repo, None, 7, Duration::from_millis(700)).unwrap_err();
        assert!(one.outage().is_some() && start.elapsed() < Duration::from_secs(3), "{one} {:?}", start.elapsed());
    }
}

/// Only a list that ran out of time is taken as it is. One that broke off is
/// asked for again: else what is missing looks as if it was not there.
#[test]
fn a_list_that_breaks_off_is_no_list() {
    let keys = Keys::new("breaks");
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let (code, text) = match req.url() {
                u if u.ends_with("&page=1") => (200, longest_pulls(u)),
                u if u.ends_with("&page=2") => (502, "{}".into()),
                _ => (201, r#"{"token":"ghs_test","expires_at":"2099-01-01T00:00:00Z"}"#.into()),
            };
            req.respond(tiny_http::Response::from_string(text).with_status_code(code)).unwrap();
        }
    });
    let client = AppClient::new(config(&keys, &base), false).unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let e = client.latest_pull_requests(42, &repo, None, Duration::from_secs(20)).unwrap_err();
    assert!(e.outage().is_some(), "{e}");
}

/// A name can have another repository by the time that GitHub is asked.
#[test]
fn an_answer_about_another_repository_is_no_answer() {
    let keys = Keys::new("taken");
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            // From a fork that is gone, to `owner`. Without one GitHub says nothing of it.
            let pull = |owner: Option<u64>| {
                let side = |name: &str| serde_json::json!({ "ref": name, "sha": "a".repeat(40), "repo": null });
                let mut to = side("main");
                if let Some(id) = owner {
                    to["repo"] = serde_json::json!({ "id": id, "name": "fixture" });
                }
                serde_json::json!({ "number": 7, "title": "t", "state": "open",
                    "updated_at": "2026-12-13T08:30:00Z", "base": to, "head": side("f") })
            };
            let (code, text) = match req.url() {
                u if u.contains("/pulls?") => (200, serde_json::json!([pull(Some(42))]).to_string()),
                u if u.ends_with("/pulls/7") => (200, pull(Some(42)).to_string()),
                u if u.ends_with("/pulls/8") => (200, pull(None).to_string()),
                _ => (201, r#"{"token":"ghs_test","expires_at":"2099-01-01T00:00:00Z"}"#.into()),
            };
            req.respond(tiny_http::Response::from_string(text).with_status_code(code)).unwrap();
        }
    });
    let client = AppClient::new(config(&keys, &base), false).unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let most = Duration::from_secs(20);
    let token = client.installation_token(1, &repo).unwrap();
    for (id, right) in [(None, true), (Some(42), true), (Some(41), false)] {
        let answers = [
            client.open_pull_requests(&token, &repo, id).map(|all| all.len()),
            client.latest_pull_requests(1, &repo, id, most).map(|all| all.len()),
            client.pull_request(1, &repo, id, 7, most).map(|_| 1),
        ];
        for answer in answers {
            match answer {
                Ok(1) if right => {}
                Err(e @ GithubError::Taken(_)) if !right => assert!(e.outage().is_none(), "it does not go away"),
                other => panic!("{id:?}: {other:?}"),
            }
        }
        // Not known is not another.
        client.pull_request(1, &repo, id, 8, most).unwrap();
    }
}
