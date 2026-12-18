//! Second independent review of Rivet PR #10 (head 0110e47): tests for fix
//! lines no existing test checks. All pass on the head; each fails when the
//! line named in its comment is broken (sabotage ids from the review notes).
use rivet_core::cache::MemoryCache;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{ChangeGraph, IndexOptions, index_commit};

const CARGO: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

fn graph(tag: &str, files: &[(&str, &str)]) -> (TestRepo, ChangeGraph) {
    let t = TestRepo::new(tag);
    let head = t.commit(files, "x");
    let (g, _) =
        index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    (t, g)
}

fn has_edge(g: &ChangeGraph, from: &str, to: &str) -> bool {
    g.edges.iter().any(|e| g.files[e.from].path == from && g.files[e.to].path == to)
}

/// S10: each multi-file test crate (`tests/<dir>/main.rs`) is its own base.
/// With one shared `tests` base, `tests/b`'s `crate::util` is taken for
/// `tests/a/util.rs`.
#[test]
fn two_multi_file_test_crates_keep_their_own_modules() {
    let (_t, g) = graph(
        "rv2-10-two-test-crates",
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub fn x() {}\n"),
            ("tests/a/main.rs", "mod util;\nmod helper;\n"),
            ("tests/a/helper.rs", "use crate::util::f;\n"),
            ("tests/a/util.rs", "pub fn f() {}\n"),
            ("tests/b/main.rs", "mod util;\nmod helper;\n"),
            ("tests/b/helper.rs", "use crate::util::f;\n"),
            ("tests/b/util.rs", "pub fn f() {}\n"),
        ],
    );
    assert!(has_edge(&g, "tests/a/helper.rs", "tests/a/util.rs"));
    assert!(has_edge(&g, "tests/b/helper.rs", "tests/b/util.rs"));
    assert!(!has_edge(&g, "tests/b/helper.rs", "tests/a/util.rs"));
    assert!(!has_edge(&g, "tests/a/helper.rs", "tests/b/util.rs"));
}

/// S9: in a module file of `tests/e2e/main.rs`, `crate::item` names an
/// item of `main.rs` itself, so the crate root must be known.
#[test]
fn crate_root_item_in_a_multi_file_test_crate() {
    let (_t, g) = graph(
        "rv2-10-test-crate-root",
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub fn x() {}\n"),
            ("tests/e2e/main.rs", "mod helper;\npub fn shared() {}\n"),
            ("tests/e2e/helper.rs", "use crate::shared;\n"),
        ],
    );
    assert!(has_edge(&g, "tests/e2e/helper.rs", "tests/e2e/main.rs"));
    assert!(g.unresolved.is_empty(), "{:?}", g.unresolved);
}

/// S15: a bare `@` is no npm package.
#[test]
fn bare_at_specifier_is_unresolved() {
    let (_t, g) = graph("rv2-10-bare-at", &[("package.json", "{\"name\":\"site\"}"), ("a.ts", "import '@';\n")]);
    assert!(g.external.is_empty(), "{:?}", g.external);
    let unres: Vec<&str> = g.unresolved.iter().map(|u| u.spec.as_str()).collect();
    assert_eq!(unres, ["@"]);
}
