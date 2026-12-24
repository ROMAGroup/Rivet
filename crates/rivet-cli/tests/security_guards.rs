//! Guards on what reaches Rivet from outside, and on what leaves it, that
//! no other test noticed losing. The guard's reason is on each test.

use hmac::{KeyInit, Mac};
use rivet_cli::serve::{Answer, ServeConfig, handle, run};
use rivet_core::repo::RepoKey;
use rivet_github::app::Secret;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::mirror::FetchAuth;
use rivet_store::Store;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const SECRET: &[u8] = b"0123456789abcdef-guards";

fn sign(body: &[u8]) -> String {
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(SECRET).unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// A directory of its own, deleted on drop.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("rivet-guards-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn deliver(store: &Store, event: &str, delivery: &str) -> Answer {
    let body = br#"{"zen":"hi"}"#;
    let headers = [("x-github-event", event), ("x-github-delivery", delivery), ("x-hub-signature-256", &sign(body))]
        .map(|(k, v)| (k.to_string(), v.to_string()));
    handle(store, &Secret::new(SECRET.to_vec()), "POST", "/webhooks/github", &headers, body)
}

/// Both headers are read before the signature, and go to the log.
#[test]
fn overlong_delivery_headers_are_refused() {
    let store = Store::open_in_memory().unwrap();
    assert_eq!(deliver(&store, &"e".repeat(65), "d-1").status, 400);
    assert_eq!(deliver(&store, "ping", &"d".repeat(65)).status, 400);
    assert_eq!(store.queue_counts().unwrap().pending, 0);
    assert_eq!(deliver(&store, &"e".repeat(64), &"d".repeat(64)).status, 202);
}

/// `/healthz` is public, and so is the answer to a delivery. When the
/// database fails they say that it did, and nothing about it.
#[test]
fn a_broken_database_is_reported_without_details() {
    let dir = Dir::new("broken");
    let db = dir.0.join("r.db");
    let store = Store::open(&db).unwrap();
    rusqlite::Connection::open(&db).unwrap().execute_batch("DROP TABLE events; DROP TABLE schema_migrations;").unwrap();
    let health = handle(&store, &Secret::new(SECRET.to_vec()), "GET", "/healthz", &[], b"");
    assert_eq!(health, Answer { status: 503, body: "database unavailable".into() });
    assert_eq!(deliver(&store, "ping", "d-1"), Answer { status: 503, body: "not stored".into() });
}

/// Heads that are not plain text are refused before anything reads them.
#[test]
fn heads_with_control_or_non_text_bytes_are_refused() {
    let dir = Dir::new("heads");
    let cfg = ServeConfig { db: dir.0.join("r.db"), threads: 1 };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let s = stop.clone();
    let server =
        std::thread::spawn(move || run(&cfg, "127.0.0.1:0", Secret::new(SECRET.to_vec()), s, |a| tx.send(a).unwrap()));
    let addr = rx.recv().unwrap();
    let ask = |head: &[u8]| {
        let mut c = std::net::TcpStream::connect(addr).unwrap();
        c.write_all(head).unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        out
    };
    let answers = [
        ask(b"GET /healthz HTTP/1.1\r\nX-A\x01: x\r\n\r\n"),
        ask(b"GET /healthz HTTP/1.1\r\nX-A: \xff\xfe\r\n\r\n"),
        ask(b"GET /healthz HTTP/1.1\r\nX-A: x\r\n\r\n"),
    ];
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap().unwrap();
    assert!(answers[0].starts_with("HTTP/1.1 400 "), "{}", answers[0]);
    assert!(answers[1].starts_with("HTTP/1.1 400 "), "{}", answers[1]);
    assert!(answers[2].starts_with("HTTP/1.1 200 "), "{}", answers[2]);
}

/// The installation token goes to the Git base, so it must be encrypted.
#[test]
fn a_git_base_without_tls_is_refused() {
    let dir = Dir::new("gitbase");
    let key = dir.0.join("key.pem");
    std::fs::write(&key, "not a key").unwrap();
    for base in ["http://git.studio.example", "http://127.0.0.1:1", "git.studio.example"] {
        let out = Command::new(env!("CARGO_BIN_EXE_rivet"))
            .args(["worker", "--once", "--db"])
            .arg(dir.0.join("r.db"))
            .arg("--data")
            .arg(&dir.0)
            .env("RIVET_GITHUB_CLIENT_ID", "Iv1.test")
            .env("RIVET_GITHUB_PRIVATE_KEY_FILE", &key)
            .env("RIVET_GITHUB_WEBHOOK_SECRET", "0123456789abcdef")
            .env_remove("RIVET_GITHUB_WEBHOOK_SECRET_FILE")
            .env_remove("RIVET_GITHUB_API_BASE")
            .env("RIVET_GITHUB_GIT_BASE", base)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && err.contains("RIVET_GITHUB_GIT_BASE must use https"), "{base}: {err}");
    }
}

type Seen = Arc<Mutex<Vec<(String, bool)>>>; // (method, had an Authorization header)

/// A Git host. With `to`, it sends every request on to that address;
/// without, it answers like a repository so that Git goes on asking.
fn git_host(to: Option<String>) -> (u16, Seen) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let seen: Seen = Arc::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        let line = |t: &str| format!("{:04x}{t}", t.len() + 4);
        let refs = [
            &line("# service=git-upload-pack\n"),
            "0000",
            &line("version 2\n"),
            &line("ls-refs\n"),
            &line("fetch=shallow\n"),
            &line("object-format=sha1\n"),
            "0000",
        ]
        .concat();
        for req in server.incoming_requests() {
            let auth = req.headers().iter().any(|h| h.field.equiv("Authorization"));
            log.lock().unwrap().push((req.method().to_string(), auth));
            let header = |k: &str, v: &str| tiny_http::Header::from_bytes(k, v).unwrap();
            let resp = match &to {
                Some(to) => tiny_http::Response::from_string("")
                    .with_status_code(301)
                    .with_header(header("Location", &format!("{to}{}", req.url()))),
                None => tiny_http::Response::from_string(refs.clone())
                    .with_header(header("Content-Type", "application/x-git-upload-pack-advertisement")),
            };
            let _ = req.respond(resp);
        }
    });
    (port, seen)
}

/// The installation token is for the Git host alone. Git would follow a
/// redirect and send the token to wherever it led.
#[test]
fn a_redirected_fetch_does_not_take_the_token_along() {
    let dir = Dir::new("redirect");
    let (other, at_other) = git_host(None);
    let (origin, at_origin) = git_host(Some(format!("http://localhost:{other}")));
    let mirror = GitRepo::open_or_init_bare(&dir.0.join("mirror")).unwrap();
    // Rivet only fetches https addresses; the mirror's own settings lead
    // this one to the local stand-in.
    let base = format!("http://127.0.0.1:{origin}/");
    for (k, v) in [(format!("url.{base}.insteadOf"), "https://git.studio.example/"), ("http.proxy".into(), "")] {
        let set = Command::new("git").arg("-C").arg(mirror.dir()).args(["config", &k, v]).status().unwrap();
        assert!(set.success());
    }
    let auth = FetchAuth { url_prefix: base, header: "AUTHORIZATION: basic ZmFrZS10b2tlbg==".into() };
    let commit = "a".repeat(40);
    let err = mirror
        .fetch_commits("https://git.studio.example/roma/fixture.git", &[&commit], Some(&auth))
        .unwrap_err()
        .to_string();
    assert_eq!(at_origin.lock().unwrap().first(), Some(&("GET".to_string(), true)), "the stand-in was asked: {err}");
    let leaked: Vec<_> = at_other.lock().unwrap().iter().filter(|(_, auth)| *auth).cloned().collect();
    assert!(leaked.is_empty(), "the token went to another host: {leaked:?}");
    assert!(!err.contains("ZmFrZS10b2tlbg"), "the token is in the error: {err}");
}

/// Agents run `rivet passport` on a checkout of the branch they review. That
/// branch's `.gitattributes` must not decide which changes they are shown.
#[test]
fn a_repository_cannot_hide_changes_through_its_attributes() {
    let t = TestRepo::new("guards-attributes");
    let base = t.commit(&[("a.rs", "fn a() {\n    one();\n}\n")], "one");
    let head = t.commit(&[("a.rs", "fn a() {\n    two();\n}\n"), (".gitattributes", "*.rs -diff\n")], "two");
    let p = rivet_cli::local::passport(t.path(), &base, &head, None).unwrap();
    let file = p.changed_files.iter().find(|f| f.path == "a.rs").unwrap();
    assert_eq!((file.lines_added, file.lines_removed), (1, 1));
    assert_eq!(p.changed_symbols.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["a"]);
}

/// What an agent calls itself is shown to every later agent.
#[test]
fn an_agents_name_is_cut_before_it_is_stored() {
    let store = Store::open_in_memory().unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let state = rivet_core::ChangeRequestState {
        repo: repo.clone(),
        number: 3,
        title: "t".into(),
        status: rivet_core::ChangeRequestStatus::Open,
        draft: false,
        base_ref: "main".into(),
        base_sha: "a".repeat(40),
        head_ref: "f".into(),
        head_sha: "b".repeat(40),
        updated_at_ms: 1,
    };
    store.apply_change_request(&state, None, 1).unwrap();
    let ask = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
        "name": "report_work_result",
        "arguments": { "repo": "github:roma/fixture", "number": 3, "agent": "n".repeat(5000),
                       "outcome": "success", "summary": "done" },
    }});
    rivet_cli::mcp::handle(&store, &ask.to_string()).unwrap();
    assert_eq!(store.work_results(&repo, 3).unwrap()[0].agent, "n".repeat(100));
}

/// Git hooks set `GIT_DIR` for what they run. `--repo-dir` still decides
/// which repository is read.
#[test]
fn the_named_repository_is_read_whatever_git_dir_says() {
    let (named, other) = (TestRepo::new("guards-named"), TestRepo::new("guards-other"));
    let want = named.commit(&[("a.rs", "fn a() {}\n")], "named");
    other.commit(&[("b.rs", "fn b() {}\n")], "other");
    let out = Command::new(env!("CARGO_BIN_EXE_rivet"))
        .args(["index", "--repo-dir"])
        .arg(named.path())
        .env("GIT_DIR", other.path().join(".git"))
        .env("GIT_WORK_TREE", other.path())
        .output()
        .unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["commit"], want.as_str());
}

/// Anyone's pull request can add a huge file. It is listed, not analysed.
#[test]
fn files_over_a_mebibyte_are_not_analysed_by_default() {
    let t = TestRepo::new("guards-huge");
    let limit = 1024 * 1024;
    let (fits, over) = (" ".repeat(limit), " ".repeat(limit + 1));
    t.commit(&[("fits.rs", &fits), ("over.rs", &over)], "huge");
    let stats = rivet_cli::local::index(t.path(), "HEAD", None).unwrap().stats;
    assert_eq!((stats.files, stats.analysed, stats.skipped), (2, 1, 1));
}

/// Changing the webhook secret: GitHub and Rivet can't switch at the same
/// moment, so for a while both are good. Not by default, and not for ever.
#[test]
fn both_webhook_secrets_are_good_while_they_are_being_changed() {
    let old = b"0123456789abcdef-old";
    let signed = |secret: &[u8], id: &str| {
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret).unwrap();
        mac.update(b"{}");
        let signature = hex::encode(mac.finalize().into_bytes());
        format!(
            "POST /webhooks/github HTTP/1.1\r\nHost: x\r\nX-GitHub-Event: ping\r\nX-GitHub-Delivery: {id}\r\n\
             X-Hub-Signature-256: sha256={signature}\r\nContent-Length: 2\r\n\r\n{{}}"
        )
    };
    let serve = |tag: &str, previous: Option<&str>| {
        let dir = Dir::new(tag);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rivet"));
        cmd.args(["serve", "--addr", "127.0.0.1:0", "--threads", "1", "--db"]).arg(dir.0.join("r.db"));
        cmd.env("RIVET_GITHUB_WEBHOOK_SECRET", std::str::from_utf8(SECRET).unwrap());
        cmd.env_remove("RIVET_GITHUB_WEBHOOK_SECRET_FILE").env_remove("RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS");
        previous.map(|p| cmd.env("RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS", p));
        (dir, cmd.stderr(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap())
    };
    for previous in [Some("0123456789abcdef-old"), None, Some("")] {
        let (_dir, mut child) = serve(&format!("rotate{}", previous.map_or(9, str::len)), previous);
        let mut log = std::io::BufReader::new(child.stderr.take().unwrap());
        let mut said = String::new();
        let addr = loop {
            let mut line = String::new();
            assert!(std::io::BufRead::read_line(&mut log, &mut line).unwrap() > 0, "it ended: {said}");
            said += &line;
            if let Some(rest) = line.split("bound=").nth(1) {
                break rest.split_whitespace().next().unwrap().to_string();
            }
        };
        let ask = |request: String| {
            let mut c = std::net::TcpStream::connect(&addr).unwrap();
            c.write_all(request.as_bytes()).unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out.split(' ').nth(1).unwrap_or_default().to_string()
        };
        let got = [ask(signed(SECRET, "new")), ask(signed(old, "old")), ask(signed(b"0123456789abcdef-odd", "odd"))];
        child.kill().unwrap();
        child.wait().unwrap();
        log.read_to_string(&mut said).unwrap();
        let rotating = previous.is_some_and(|p| !p.is_empty());
        assert_eq!(got, ["202", if rotating { "202" } else { "401" }, "401"], "{previous:?}");
        assert_eq!(said.contains("signed with the previous webhook secret"), rotating, "{said}");
        assert!(!said.contains("0123456789abcdef"), "a secret in the log: {said}");
    }
    let (_dir, mut child) = serve("rotate-short", Some("short"));
    let ended = (0..200).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(50));
        child.try_wait().unwrap().is_some()
    });
    let _ = child.kill();
    assert!(ended, "it runs with a secret that is too short");
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS must be at least"), "{said}");
}

/// Git and what it starts run with what they need, and see neither Rivet's
/// secrets nor settings that would change what they do.
#[test]
#[cfg(unix)]
fn git_sees_none_of_rivets_secrets() {
    use std::os::unix::fs::PermissionsExt;
    let dir = Dir::new("gitenv");
    let repo = rivet_index::git::testrepo::TestRepo::new("gitenv-repo");
    repo.commit(&[("a.rs", "fn a() {}\n")], "a");
    // In front of the real one, a Git that writes down what it is given.
    let real = Command::new("sh").args(["-c", "command -v git"]).output().unwrap().stdout;
    let (real, seen) = (String::from_utf8(real).unwrap(), dir.0.join("seen"));
    let stub = dir.0.join("git");
    std::fs::write(&stub, format!("#!/bin/sh\nenv >> '{}'\nexec '{}' \"$@\"\n", seen.display(), real.trim())).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", dir.0.display(), std::env::var("PATH").unwrap());
    let out = Command::new(env!("CARGO_BIN_EXE_rivet"))
        .args(["index", "--repo-dir"])
        .arg(repo.path())
        .env("PATH", &path)
        .env("HTTPS_PROXY", "http://proxy.studio.example:1")
        .env("RIVET_GITHUB_WEBHOOK_SECRET", "canary-webhook")
        .env("RIVET_GITHUB_PRIVATE_KEY_B64", "canary-key")
        .env("SOME_OTHER_TOKEN", "canary-other")
        .env("GIT_SSH_COMMAND", "canary-command")
        .env("GIT_EXTERNAL_DIFF", "canary-diff")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let seen = std::fs::read_to_string(&seen).unwrap();
    assert!(!seen.contains("canary") && !seen.contains("RIVET_"), "{seen}");
    for kept in
        ["HTTPS_PROXY=http://proxy.studio.example:1", "LC_ALL=C", "GIT_TERMINAL_PROMPT=0", &format!("PATH={path}")]
    {
        assert!(seen.contains(kept), "{kept}: {seen}");
    }
}
