//! Independent review of PR #12 (RivetGA App client): tests for gaps found in
//! review. Copy to `crates/rivet-github/tests/app_review.rs`.
//!
//! The RSA key is generated per run with `openssl` and deleted afterwards;
//! no key material is stored.

use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, GithubError, env};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

struct Keys {
    dir: PathBuf,
}

impl Keys {
    fn new(tag: &str) -> Keys {
        let dir = std::env::temp_dir().join(format!("rivet-app-review-{tag}-{}", std::process::id()));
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
        Keys { dir }
    }
    fn key(&self) -> String {
        self.dir.join("key.pem").display().to_string()
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn rfc3339(secs: u64) -> String {
    // Civil-from-days (Howard Hinnant), UTC.
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

type Log = Arc<Mutex<Vec<(String, String)>>>; // (url, authorization)
type Reply = (u16, String, Vec<(String, String)>);

fn mock(answer: impl Fn(&str) -> Reply + Send + 'static) -> (String, Log) {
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
            seen.lock().unwrap().push((url.clone(), auth));
            let (status, text, headers) = answer(&url);
            let mut resp = tiny_http::Response::from_string(text)
                .with_status_code(status)
                .with_header("Content-Type: application/json".parse::<tiny_http::Header>().unwrap());
            for (k, v) in headers {
                resp = resp.with_header(tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap());
            }
            let _ = req.respond(resp);
        }
    });
    (base, log)
}

fn client(keys: &Keys, base: &str) -> AppClient {
    let vars: HashMap<&str, String> = HashMap::from([
        (env::CLIENT_ID, "Iv1.test".to_string()),
        (env::PRIVATE_KEY_FILE, keys.key()),
        (env::WEBHOOK_SECRET, "0123456789abcdef".to_string()),
        (env::API_BASE, base.to_string()),
    ]);
    AppClient::new(AppConfig::from_lookup(|k| vars.get(k).cloned()).unwrap(), false).unwrap()
}

/// FINDING: the "https only" check is a string prefix test, so plain-HTTP
/// bases on other hosts pass as long as they start with `http://127.0.0.1`.
/// The JWT and installation tokens would then go out unencrypted to that host.
#[test]
fn api_base_loopback_exception_is_exact() {
    let keys = Keys::new("base");
    let key = keys.key();
    let with_base = |base: &'static str| {
        let key = key.clone();
        AppConfig::from_lookup(move |k| match k {
            env::APP_ID => Some("123".into()),
            env::PRIVATE_KEY_FILE => Some(key.clone()),
            env::WEBHOOK_SECRET => Some("0123456789abcdef".into()),
            env::API_BASE => Some(base.into()),
            _ => None,
        })
    };
    for bad in [
        "http://127.0.0.1.evil.example",
        "http://127.0.0.1@evil.example",
        "http://127.0.0.10:80",
        "http://127.0.0.1:8080@evil.example",
    ] {
        assert!(with_base(bad).is_err(), "plain-http base {bad:?} must be rejected");
    }
    for good in ["https://ghe.example/api/v3", "http://127.0.0.1:8080", "http://127.0.0.1"] {
        assert!(with_base(good).is_ok(), "{good:?} must be accepted");
    }
}

/// FINDING (low): a blank `RIVET_GITHUB_CLIENT_ID` (e.g. `RIVET_GITHUB_CLIENT_ID=`
/// in an env file) hides `RIVET_GITHUB_APP_ID`, contrary to the setup doc.
#[test]
fn blank_client_id_falls_back_to_app_id() {
    let keys = Keys::new("blank");
    let key = keys.key();
    let cfg = AppConfig::from_lookup(|k| match k {
        env::CLIENT_ID => Some("  ".into()),
        env::APP_ID => Some("123".into()),
        env::PRIVATE_KEY_FILE => Some(key.clone()),
        env::WEBHOOK_SECRET => Some("0123456789abcdef".into()),
        _ => None,
    })
    .expect("blank client id should fall back to the app id");
    assert_eq!(cfg.issuer, "123");
}

/// Coverage gap: the JWT's `iat` must be backdated (GitHub advises 60 s).
#[test]
fn jwt_iat_is_backdated() {
    let keys = Keys::new("iat");
    let (base, _) = mock(|_| (404, "{}".into(), vec![]));
    let jwt = client(&keys, &base).app_jwt().unwrap();
    let pubkey = std::fs::read(keys.dir.join("pub.pem")).unwrap();
    #[derive(serde::Deserialize)]
    struct Claims {
        iat: u64,
        exp: u64,
    }
    let mut v = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    v.set_required_spec_claims(&["exp", "iss"]);
    let c = jsonwebtoken::decode::<Claims>(&jwt, &jsonwebtoken::DecodingKey::from_rsa_pem(&pubkey).unwrap(), &v)
        .unwrap()
        .claims;
    let t = now();
    assert!(c.iat + 30 <= t, "iat must be backdated for clock skew");
    assert!(c.exp <= t + 600, "exp at most 10 minutes ahead");
}

fn token_answer(expires_in: u64) -> impl Fn(&str) -> Reply {
    move |url: &str| {
        let inst = url.trim_start_matches("/app/installations/").split('/').next().unwrap_or("").to_string();
        (201, format!("{{\"token\":\"ghs_{inst}\",\"expires_at\":\"{}\"}}", rfc3339(now() + expires_in)), vec![])
    }
}

/// Coverage gap: a token inside the 5-minute margin is refreshed.
#[test]
fn token_near_expiry_is_refreshed() {
    let keys = Keys::new("near");
    let (base, log) = mock(token_answer(200));
    let c = client(&keys, &base);
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    c.installation_token(42, &repo).unwrap();
    c.installation_token(42, &repo).unwrap();
    assert_eq!(log.lock().unwrap().len(), 2, "a token expiring in 200 s must not be reused");
}

/// Coverage gap: `expires_at` is Unix seconds and tokens are cached per installation.
#[test]
fn tokens_are_cached_per_installation_with_seconds_expiry() {
    let keys = Keys::new("inst");
    let (base, log) = mock(token_answer(3600));
    let c = client(&keys, &base);
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let a = c.installation_token(42, &repo).unwrap();
    let b = c.installation_token(43, &repo).unwrap();
    assert_eq!(a.expose(), "ghs_42");
    assert_eq!(b.expose(), "ghs_43", "never reuse another installation's token");
    assert_eq!(log.lock().unwrap().len(), 2);
    let t = now();
    assert!(a.expires_at > t + 3500 && a.expires_at <= t + 3600, "expires_at is Unix seconds");
}

/// Coverage gap: primary rate limit (no Retry-After) uses x-ratelimit-reset.
#[test]
fn primary_rate_limit_uses_reset_header() {
    let keys = Keys::new("rl");
    let reset = now() + 120;
    let (base, _) = mock(move |_| {
        (
            403,
            "{\"message\":\"API rate limit exceeded\"}".into(),
            vec![("x-ratelimit-remaining".into(), "0".into()), ("x-ratelimit-reset".into(), reset.to_string())],
        )
    });
    let c = client(&keys, &base);
    match c.installation_token(1, &RepoKey::parse("github:roma/fixture").unwrap()) {
        Err(GithubError::Status { status: 403, retry_after: Some(s), .. }) => assert!((100..=120).contains(&s), "{s}"),
        other => panic!("unexpected: {other:?}"),
    }
}
