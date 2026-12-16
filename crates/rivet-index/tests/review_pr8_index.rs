//! Independent review of #8 (rivet-index: Git reading, diff, mirrors).
//! Goes in `crates/rivet-index/tests/`. Builds its own throwaway repositories
//! with the `git` CLI, so it needs no `testing` feature.
//!
//! - `rv_diff_handles_a_type_change` and
//!   `rv_merge_base_of_a_missing_commit_is_an_error` FAIL on the PR head
//!   (4903ccd): they are the two defects.
//! - `rv_manifest_name_is_read_only_from_its_table` passes on the head and
//!   closes a sabotage run nobody caught (table scoping in `toml_name`).

use rivet_core::passport::ChangeKind;
use rivet_index::git::GitRepo;
use rivet_index::manifest::{ManifestKind, parse};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Repo(PathBuf);

impl Repo {
    fn new(tag: &str) -> Repo {
        let dir = std::env::temp_dir().join(format!("rivet-rv8-{tag}-{}", std::process::id()));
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

/// Defect: a file replaced by a symlink is one `T` entry in
/// `--name-status` but two sections (delete + add) in the patch, so the
/// position match fails and `diff` errors for the whole change. Any PR that
/// turns a file into a symlink (or back) cannot be diffed, and
/// `ChangeKind::TypeChanged` is never produced.
#[cfg(unix)]
#[test]
fn rv_diff_handles_a_type_change() {
    let r = Repo::new("typechange");
    std::fs::write(r.path().join("f"), "x\n").unwrap();
    std::fs::write(r.path().join("g"), "y\n").unwrap();
    std::fs::write(r.path().join("h.rs"), "a\nb\n").unwrap();
    let base = r.commit_all("base");
    std::fs::remove_file(r.path().join("f")).unwrap();
    std::os::unix::fs::symlink("g", r.path().join("f")).unwrap();
    std::fs::write(r.path().join("h.rs"), "a\nB\n").unwrap();
    let head = r.commit_all("head");
    let diff = GitRepo::new(r.path()).diff(&base, &head).expect("a type change must not break the diff");
    let kinds: Vec<(&str, ChangeKind)> = diff.iter().map(|f| (f.path.as_str(), f.kind)).collect();
    assert_eq!(kinds, [("f", ChangeKind::TypeChanged), ("h.rs", ChangeKind::Modified)]);
    // The file after the type change keeps its own hunks (no misalignment).
    assert_eq!((diff[1].added(), diff[1].removed()), (1, 1));
}

/// Defect: `merge_base` maps every git failure to `Ok(None)`, the answer
/// for unrelated histories. A commit missing from the mirror (exit 128,
/// "Not a valid commit name") is reported as "no common ancestor" instead
/// of an error: a wrong fact, where the repo rule says "unknown".
#[test]
fn rv_merge_base_of_a_missing_commit_is_an_error() {
    let r = Repo::new("mergebase");
    std::fs::write(r.path().join("a"), "1").unwrap();
    let head = r.commit_all("one");
    let git = GitRepo::new(r.path());
    let missing = "1".repeat(40);
    let got = git.merge_base(&missing, &head);
    assert!(got.is_err(), "missing commit must be an error, got {got:?}");
    // Unrelated histories still answer Ok(None).
    r.git(&["checkout", "-q", "--orphan", "other"]);
    r.git(&["rm", "-q", "-rf", "."]);
    std::fs::write(r.path().join("b"), "2").unwrap();
    let other = r.commit_all("other");
    assert_eq!(git.merge_base(&head, &other).unwrap(), None);
}

/// Sabotage not caught: `in_table = line == header` replaced by
/// `in_table = true` (or the `!in_table` skip removed). A `name` key in
/// another table that comes first must not be taken as the package name.
#[test]
fn rv_manifest_name_is_read_only_from_its_table() {
    let cargo = "[dependencies]\nname = \"dep\"\n[package]\nname = \"real\"\n";
    assert_eq!(parse(ManifestKind::Cargo, cargo).name.as_deref(), Some("real"));
    let py = "[tool.black]\nname = \"no\"\n[tool.poetry]\nname = \"poetry-pkg\"\n";
    assert_eq!(parse(ManifestKind::Python, py).name.as_deref(), Some("poetry-pkg"));
}
