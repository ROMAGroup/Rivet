//! Independent re-review of PR #12 at f1742af (reviewer
//! session_01DUMY7qdw8sKgnPcqgA3XBn): coverage for lines no test pinned.
//! Copy to `crates/rivet-github/tests/review_pr12_coverage.rs`. Both PASS on
//! f1742af; each FAILS with the sabotage named on it. Not blocking.

use rivet_core::repo::RepoKey;
use rivet_github::app::{AppClient, AppConfig, env};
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
        let dir = std::env::temp_dir().join(format!("rivet-app-rv12-{tag}-{}", std::process::id()));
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

fn token_answer(expires_in: u64) -> impl Fn(&str) -> Reply {
    move |url: &str| {
        let inst = url.trim_start_matches("/app/installations/").split('/').next().unwrap_or("").to_string();
        (201, format!("{{\"token\":\"ghs_{inst}\",\"expires_at\":\"{}\"}}", rfc3339(now() + expires_in)), vec![])
    }
}

/// Sabotage: cache key `(installation_id, String::new())` reuses a token
/// scoped to one repository for another repository of the same installation.
#[test]
fn tokens_are_cached_per_repository() {
    let keys = Keys::new("perrepo");
    let (base, log) = mock(token_answer(3600));
    let c = client(&keys, &base);
    c.installation_token(42, &RepoKey::parse("github:roma/one").unwrap()).unwrap();
    c.installation_token(42, &RepoKey::parse("github:roma/two").unwrap()).unwrap();
    c.installation_token(42, &RepoKey::parse("github:roma/one").unwrap()).unwrap();
    assert_eq!(log.lock().unwrap().len(), 2, "one token per repository, reused for the same repository");
}

/// Sabotage: `Secret`'s Debug printing its bytes passes the existing check,
/// which only looks for the secret as text; `Vec<u8>` Debug prints numbers.
#[test]
fn config_debug_shows_no_secret_bytes() {
    let keys = Keys::new("dbg");
    let vars: HashMap<&str, String> = HashMap::from([
        (env::CLIENT_ID, "Iv1.test".to_string()),
        (env::PRIVATE_KEY_FILE, keys.key()),
        (env::WEBHOOK_SECRET, "0123456789abcdef".to_string()),
    ]);
    let cfg = AppConfig::from_lookup(|k| vars.get(k).cloned()).unwrap();
    let shown = format!("{cfg:?}");
    let as_numbers = format!("{:?}", b"0123456789abcdef".to_vec());
    let numbers = &as_numbers[1..as_numbers.len() - 1];
    assert!(!shown.contains(numbers), "webhook secret bytes in Debug: {shown}");
    assert!(!shown.contains("45, 45, 45, 45, 45, 66, 69, 71, 73, 78"), "PEM header bytes in Debug");
    assert_eq!(shown.matches("Secret(redacted)").count(), 2, "{shown}");
}
