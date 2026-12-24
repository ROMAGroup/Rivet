//! `rivet <command> --help` and `-h` print the usage and exit 0, for every
//! command, instead of reading `--help` as an option that needs a value.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs `rivet args...` with no GitHub settings and a 10 s limit, so a
/// command that ignored `--help` fails or is killed instead of hanging.
fn run(args: &[&str]) -> (bool, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rivet"));
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, _) in std::env::vars() {
        if k.starts_with("RIVET_") {
            cmd.env_remove(k);
        }
    }
    let mut child = cmd.spawn().unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            panic!("rivet {args:?} still running after 10 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into(), String::from_utf8_lossy(&out.stderr).into())
}

#[test]
fn every_command_prints_usage_on_help() {
    for cmd in [
        "serve",
        "worker",
        "reconcile",
        "status",
        "requeue-dead",
        "verify-db",
        "index",
        "passport",
        "flow",
        "mcp",
        "version",
    ] {
        for flag in ["--help", "-h"] {
            let (ok, out, err) = run(&[cmd, flag]);
            assert!(ok, "rivet {cmd} {flag} failed: {err}");
            assert!(out.contains("USAGE:") && out.contains("rivet passport"), "rivet {cmd} {flag} printed {out:?}");
        }
    }
}

#[test]
fn help_after_other_options_still_prints_usage() {
    let (ok, out, err) = run(&["passport", "--repo-dir", ".", "--help"]);
    assert!(ok, "{err}");
    assert!(out.contains("USAGE:"));
}

#[test]
fn a_missing_value_is_still_an_error() {
    let (ok, _, err) = run(&["passport", "--base"]);
    assert!(!ok);
    assert!(err.contains("--base needs a value"), "{err}");
}

#[test]
fn an_unknown_command_with_help_is_still_an_error() {
    let (ok, _, err) = run(&["pasport", "--help"]);
    assert!(!ok, "a mistyped command with --help must not succeed");
    assert!(err.contains("unknown command \"pasport\""), "{err}");
}

#[test]
fn mcp_refuses_a_database_that_does_not_exist() {
    // A mistyped --db used to create an empty database that answered
    // "not analysed" for everything.
    let missing = std::env::temp_dir().join(format!("rivet-no-such-db-{}.sqlite3", std::process::id()));
    let (ok, _, err) = run(&["mcp", "--db", missing.to_str().unwrap()]);
    assert!(!ok && err.contains("no Rivet database at"), "{err}");
    assert!(!missing.exists(), "nothing was created");
}
