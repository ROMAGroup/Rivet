//! Second independent review of #8 (rivet-index: Git reading, diff,
//! mirrors), at head fc64669. Goes in `crates/rivet-index/tests/`.
//!
//! - `rv2_fetch_sends_the_auth_header` passes on the head and FAILS when
//!   `fetch_commits` stops passing `auth_env(a)` to git: the unit test
//!   pins what `auth_env` returns, but nothing checked that a fetch uses
//!   it, so private repositories could silently stop fetching.
//! - `rv2_type_change_keeps_the_binary_flag` and
//!   `rv2_renames_are_found_whatever_the_config` pass on the head and catch
//!   two more breaks no test caught (`binary |=` made `=`, `-M` dropped).

use rivet_core::passport::ChangeKind;
use rivet_index::git::GitRepo;
use rivet_index::mirror::FetchAuth;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Repo(PathBuf);

impl Repo {
    fn new(tag: &str) -> Repo {
        let dir = std::env::temp_dir().join(format!("rivet-rv2-8-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let r = Repo(dir);
        r.git(&["init", "-q", "-b", "main"]);
        r
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.0)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
    fn write(&self, path: &str, content: &[u8]) {
        std::fs::write(self.0.join(path), content).unwrap();
    }
    fn commit_all(&self, msg: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", msg]);
        self.git(&["rev-parse", "HEAD"])
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const PREFIX: &str = "https://github.com/";
const HEADER: &str = "AUTHORIZATION: basic abc";

/// Runs in a child copy of this test binary whose PATH starts with a
/// `git` wrapper that logs the config keys passed through the
/// environment, so the parent can see what `fetch_commits` handed git.
fn fetch_in_child() {
    let src = Repo::new("auth-src");
    src.write("a.txt", b"1");
    let head = src.commit_all("one");
    let dir = std::env::temp_dir().join(format!("rivet-rv2-8-auth-mirror-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mirror = GitRepo::open_or_init_bare(&dir).unwrap();
    let auth = FetchAuth { url_prefix: PREFIX.into(), header: HEADER.into() };
    let url = src.path().display().to_string();
    assert_eq!(mirror.fetch_commits(&url, &[&head], Some(&auth)).unwrap(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn rv2_fetch_sends_the_auth_header() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("RV2_FETCH_LOG").is_some() {
        return fetch_in_child();
    }
    let real = Command::new("sh").args(["-c", "command -v git"]).output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap().trim().to_string();
    assert!(real.starts_with('/'), "git not found: {real:?}");
    let dir = std::env::temp_dir().join(format!("rivet-rv2-8-fakegit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("log");
    let script = format!(
        "#!/bin/sh\nprintf '%s|%s=%s\\n' \"$*\" \"$GIT_CONFIG_KEY_0\" \"$GIT_CONFIG_VALUE_0\" >> '{}'\nexec '{real}' \"$@\"\n",
        log.display() // Rivet hands Git none of its own variables
    );
    let fake = dir.join("git");
    std::fs::write(&fake, script).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "rv2_fetch_sends_the_auth_header", "--test-threads=1", "--nocapture"])
        .env("RV2_FETCH_LOG", &log)
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(out.status.success(), "child failed: {}", String::from_utf8_lossy(&out.stdout));
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    let want = format!("|http.{PREFIX}.extraheader={HEADER}");
    assert!(
        logged.lines().any(|l| l.contains(" fetch ") && l.ends_with(&want)),
        "the fetch did not get the auth header through GIT_CONFIG_*:\n{logged}"
    );
}

/// `binary |= binary` made `binary = binary`: a binary file replaced by
/// a symlink is two sections, binary then text, and must stay binary.
#[cfg(unix)]
#[test]
fn rv2_type_change_keeps_the_binary_flag() {
    let r = Repo::new("typebin");
    r.write("f", b"\0\x01\x02");
    r.write("g", b"y\n");
    let base = r.commit_all("base");
    std::fs::remove_file(r.path().join("f")).unwrap();
    std::os::unix::fs::symlink("g", r.path().join("f")).unwrap();
    let head = r.commit_all("head");
    let diff = GitRepo::new(r.path()).diff(&base, &head).unwrap();
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0].kind, ChangeKind::TypeChanged);
    assert!(diff[0].binary, "the old side was binary: {:?}", diff[0]);
}

/// `-M` dropped: renames are still found by default, but not when the
/// operator's or repository's config has `diff.renames=false`. Rivet's
/// output must not depend on that config.
#[test]
fn rv2_renames_are_found_whatever_the_config() {
    let r = Repo::new("renames");
    let body: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    r.write("old.rs", body.as_bytes());
    let base = r.commit_all("base");
    r.git(&["mv", "old.rs", "new.rs"]);
    let head = r.commit_all("head");
    r.git(&["config", "diff.renames", "false"]);
    let diff = GitRepo::new(r.path()).diff(&base, &head).unwrap();
    let got: Vec<(&str, ChangeKind, Option<&str>)> =
        diff.iter().map(|f| (f.path.as_str(), f.kind, f.old_path.as_deref())).collect();
    assert_eq!(got, [("new.rs", ChangeKind::Renamed, Some("old.rs"))]);
}
