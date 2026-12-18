//! Post-merge review of #8: a mirror fetch must only transfer what the
//! mirror lacks.
//! Claude-Session: https://claude.ai/code/session_01DUMY7rZSYz8V9fQtWQH8sB

use rivet_index::git::GitRepo;
use rivet_index::git::testrepo::TestRepo;
use std::process::Command;

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Objects held in packs, counting an object once per pack that has it.
fn packed_objects(dir: &std::path::Path) -> u64 {
    let stats = git(dir, &["count-objects", "-v"]);
    stats.lines().find_map(|l| l.strip_prefix("in-pack: ")).unwrap().trim().parse().unwrap()
}

#[test]
fn a_second_fetch_transfers_only_the_new_commit() {
    let src = TestRepo::new("mirror-negotiate");
    let files: Vec<(String, String)> =
        (0..40).map(|i| (format!("src/f{i}.rs"), format!("pub fn f{i}() {{ let _ = {i}; }}\n"))).collect();
    let refs: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let first = src.commit(&refs, "first");
    let second = src.commit(&[("src/f0.rs", "pub fn f0() {}\n")], "second");

    let dir = std::env::temp_dir().join(format!("rivet-review-mirror-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mirror = GitRepo::open_or_init_bare(&dir).unwrap();
    // Keep every fetch as a pack, so what was transferred can be counted.
    git(&dir, &["config", "fetch.unpackLimit", "1"]);
    let url = format!("file://{}", src.path().display());
    mirror.fetch_commits(&url, &[&first], None).unwrap();
    let after_first = packed_objects(&dir);
    mirror.fetch_commits(&url, &[&second], None).unwrap();
    let transferred = packed_objects(&dir) - after_first;
    let _ = std::fs::remove_dir_all(&dir);
    // The second commit adds one commit, one tree for src/, one root tree
    // and one blob; completing a thin pack may add a delta base or two.
    // Without negotiation the whole history (40+ objects) comes again.
    assert!(transferred <= 8, "the second fetch transferred {transferred} objects; the mirror already had the rest");
}
