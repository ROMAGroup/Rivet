//! Independent review of Rivet PR #10 (head 80b8c55): tests that fail on
//! the head. Run with
//! `cargo test -p rivet-index --features testing --test review_pr10_defects`.
use rivet_core::cache::MemoryCache;
use rivet_index::extract::{Extraction, Import, ImportKind};
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::lang::Language;
use rivet_index::{ChangeGraph, FileNode, IndexOptions, index_commit};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

fn graph(tag: &str, files: &[(&str, &str)]) -> (TestRepo, ChangeGraph) {
    let t = TestRepo::new(tag);
    let head = t.commit(files, "x");
    let (g, _) =
        index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    (t, g)
}

fn edges(g: &ChangeGraph) -> Vec<(String, String)> {
    let mut v: Vec<_> = g.edges.iter().map(|e| (g.files[e.from].path.clone(), g.files[e.to].path.clone())).collect();
    v.sort();
    v
}

/// `mod fixtures;` in the non-root module file `src/tests/helpers.rs` is
/// `src/tests/helpers/fixtures.rs`. The head treats every directory named
/// `tests` as a crate root and links the sibling `src/tests/fixtures.rs`.
#[test]
fn mod_decl_in_a_module_dir_named_tests() {
    let (_t, g) = graph(
        "rv10-tests-dir",
        &[
            ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
            ("src/lib.rs", "#[cfg(test)]\nmod tests;\n"),
            ("src/tests/mod.rs", "mod helpers;\nmod fixtures;\n"),
            ("src/tests/helpers.rs", "mod fixtures;\n"),
            ("src/tests/helpers/fixtures.rs", "pub fn f() {}\n"),
            ("src/tests/fixtures.rs", "pub fn g() {}\n"),
        ],
    );
    let from_helpers: Vec<_> = edges(&g).into_iter().filter(|(f, _)| f == "src/tests/helpers.rs").collect();
    assert_eq!(
        from_helpers,
        [("src/tests/helpers.rs".to_string(), "src/tests/helpers/fixtures.rs".to_string())],
        "wrong file for `mod fixtures;`"
    );
}

/// A multi-file integration test `tests/e2e/main.rs` declares `mod util;`
/// and `mod helper;`. In `tests/e2e/helper.rs`, `crate::util` is
/// `tests/e2e/util.rs`. The head gives `main.rs` the base `tests/e2e` but
/// its module files the base `tests`, so the import is reported unresolved
/// and the dependency is lost.
#[test]
fn crate_paths_inside_a_multi_file_test_crate() {
    let (_t, g) = graph(
        "rv10-tests-main",
        &[
            ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
            ("src/lib.rs", "pub fn x() {}\n"),
            ("tests/e2e/main.rs", "mod util;\nmod helper;\n"),
            ("tests/e2e/helper.rs", "use crate::util::f;\npub fn h() {}\n"),
            ("tests/e2e/util.rs", "pub fn f() {}\n"),
        ],
    );
    assert!(g.unresolved.is_empty(), "{:?}", g.unresolved);
    assert!(edges(&g).contains(&("tests/e2e/helper.rs".to_string(), "tests/e2e/util.rs".to_string())));
}

/// Path aliases (`@/x`, `~/x`) and package `imports` (`#x`) are never npm
/// packages. design.md: third-party imports are external, anything else is
/// unresolved. The head records `@/lib` and `~` as external packages and
/// drops `#internal/d` silently (it splits on `#` before anything else).
#[test]
fn js_aliases_are_not_external_and_not_dropped() {
    let (_t, g) = graph(
        "rv10-js-alias",
        &[
            ("web/package.json", "{\"name\":\"web\"}"),
            ("web/src/a.ts", "import b from '@/lib/b';\nimport c from '~/c';\nimport d from '#internal/d';\n"),
            ("web/src/lib/b.ts", "export default 1;\n"),
        ],
    );
    let ext: Vec<&str> = g.external.iter().map(|(_, p)| p.as_str()).collect();
    assert!(ext.is_empty(), "aliases reported as packages: {ext:?}");
    let mut unres: Vec<&str> = g.unresolved.iter().map(|u| u.spec.as_str()).collect();
    unres.sort();
    assert_eq!(unres, ["#internal/d", "@/lib/b", "~/c"]);
}

/// `import '.'` from a file at the repository root is `./index.ts`. The
/// head looks for `/index.ts` (leading slash) and reports it unresolved.
#[test]
fn js_dot_import_at_repo_root() {
    let (_t, g) = graph("rv10-js-root", &[("a.ts", "import '.';\n"), ("index.ts", "export {};\n")]);
    assert_eq!(edges(&g), [("a.ts".to_string(), "index.ts".to_string())]);
    assert!(g.unresolved.is_empty(), "{:?}", g.unresolved);
}

/// External dedup scans every earlier external import of every file, so
/// building the graph is quadratic in the repository's external imports:
/// measured on the head (release build) 0.43 s for 5,000 files, 3.4 s for
/// 10,000 and 21 s for 20,000 files with ten package imports each. With a
/// per-file check it is milliseconds.
#[test]
fn external_imports_are_not_quadratic() {
    let n = 10_000;
    let files: Vec<FileNode> = (0..n)
        .map(|i| FileNode {
            path: format!("src/f{i:06}.ts"),
            oid: format!("{i:040}"),
            language: Some(Language::TypeScript),
            module: 0,
            is_test: false,
            analysis: Some(Extraction {
                imports: (0..10)
                    .map(|j| Import { spec: format!("pkg{j}"), names: vec![], line: j + 1, kind: ImportKind::Static })
                    .collect(),
                ..Default::default()
            }),
            skipped: None,
        })
        .collect();
    let started = Instant::now();
    let g = ChangeGraph::build("c", files, &BTreeMap::new());
    let took = started.elapsed();
    assert_eq!(g.external.len(), n * 10);
    assert!(took < Duration::from_secs(3), "graph build took {took:?} for {n} files");
}
