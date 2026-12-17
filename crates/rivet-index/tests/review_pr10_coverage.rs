//! Independent review of Rivet PR #10 (head 80b8c55): tests for key lines
//! no existing test checks. All pass on the head; each fails when the line
//! named in its comment is broken (sabotage ids from the review notes).
//! Run with `cargo test -p rivet-index --features testing --test review_pr10_coverage`.
use rivet_core::cache::MemoryCache;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{ChangeGraph, IndexOptions, index_commit};

fn graph_with(tag: &str, files: &[(&str, &str)], opts: &IndexOptions) -> (TestRepo, ChangeGraph) {
    let t = TestRepo::new(tag);
    let head = t.commit(files, "x");
    let (g, _) = index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), opts).unwrap();
    (t, g)
}

fn graph(tag: &str, files: &[(&str, &str)]) -> (TestRepo, ChangeGraph) {
    graph_with(tag, files, &IndexOptions::default())
}

fn has_edge(g: &ChangeGraph, from: &str, to: &str) -> bool {
    g.edges.iter().any(|e| g.files[e.from].path == from && g.files[e.to].path == to)
}

const CARGO: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

/// S3: `via` must name the edge that was followed.
#[test]
fn dependents_via_is_the_followed_edge() {
    let (_t, g) = graph(
        "rvc-via",
        &[
            ("a.ts", "import './b';\n"),
            ("b.ts", "import './c';\n"),
            ("c.ts", "export {};\n"),
            ("z.ts", "import './c';\n"),
        ],
    );
    let c = g.file("c.ts").unwrap();
    let (reach, _) = g.dependents(&[c], 5);
    let dist = |f: usize| reach.iter().find(|r| r.file == f).unwrap().distance;
    for r in reach.iter().filter(|r| r.distance > 0) {
        let e = &g.edges[r.via.unwrap()];
        assert_eq!(e.from, r.file);
        assert_eq!(dist(e.to) + 1, r.distance);
    }
}

/// S4: an import that resolves to its own file adds no edge.
#[test]
fn no_self_edges() {
    let (_t, g) = graph(
        "rvc-self",
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub fn top() {}\npub use crate::top as t;\n"),
            ("pkg/__init__.py", ""),
            ("pkg/a.py", "from pkg import a\n"),
        ],
    );
    assert!(g.edges.iter().all(|e| e.from != e.to), "{:?}", g.edges);
}

/// S6: one entry per (file, package). S12: the standard library is not a
/// package. S17: an inline module is not a package.
#[test]
fn external_is_deduplicated_and_skips_std_and_inline_modules() {
    let (_t, g) = graph(
        "rvc-ext",
        &[
            ("Cargo.toml", CARGO),
            (
                "src/lib.rs",
                "use serde::Serialize;\nuse serde::Deserialize;\nuse std::fmt;\nmod inner { pub fn f() {} }\nuse inner::f;\n",
            ),
        ],
    );
    let ext: Vec<&str> = g.external.iter().map(|(_, p)| p.as_str()).collect();
    assert_eq!(ext, ["serde"]);
}

/// S7: path references that miss are guesses, not unresolved imports.
#[test]
fn path_refs_that_miss_are_not_reported() {
    let (_t, g) = graph(
        "rvc-pathref",
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "\n"),
            ("tests/it.rs", "mod support { pub mod helper; }\n"),
            ("tests/support/helper.rs", "pub fn go() { crate::zz::f(); }\n"),
        ],
    );
    assert!(g.unresolved.is_empty(), "{:?}", g.unresolved);
}

/// S8: the deepest manifest names the module.
#[test]
fn nested_manifest_wins() {
    let (_t, g) = graph(
        "rvc-nested",
        &[
            ("Cargo.toml", "[package]\nname = \"outer\"\nversion = \"0.1.0\"\n"),
            ("src/lib.rs", "\n"),
            ("inner/Cargo.toml", "[package]\nname = \"inner\"\nversion = \"0.1.0\"\n"),
            ("inner/src/lib.rs", "\n"),
        ],
    );
    let module = |p: &str| g.modules[g.files[g.file(p).unwrap()].module].name.clone();
    assert_eq!(module("inner/src/lib.rs"), "inner");
    assert_eq!(module("src/lib.rs"), "outer");
}

/// S9: a file with inline tests is a test.
#[test]
fn inline_tests_mark_a_file_as_test() {
    let (_t, g) = graph(
        "rvc-inline",
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub mod a;\n"),
            ("src/a.rs", "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n"),
        ],
    );
    assert!(g.files[g.file("src/a.rs").unwrap()].is_test);
    assert!(!g.files[g.file("src/lib.rs").unwrap()].is_test);
}

/// S10: `..` above the repository root never lands on a file.
#[test]
fn relative_import_above_root_is_unresolved() {
    let (_t, g) = graph("rvc-above", &[("a.ts", "import '../x';\n"), ("x.ts", "export {};\n")]);
    assert!(g.edges.is_empty(), "{:?}", g.edges);
    assert_eq!(g.unresolved.len(), 1);
}

/// S13: a crate named with `-` is imported with `_`.
#[test]
fn hyphenated_workspace_crate() {
    let (_t, g) = graph(
        "rvc-hyphen",
        &[
            ("Cargo.toml", "[workspace]\nmembers = [\"my-lib\", \"app\"]\n"),
            ("my-lib/Cargo.toml", "[package]\nname = \"my-lib\"\nversion = \"0.1.0\"\n"),
            ("my-lib/src/lib.rs", "pub mod a;\n"),
            ("my-lib/src/a.rs", "pub fn f() {}\n"),
            ("app/Cargo.toml", CARGO),
            ("app/src/main.rs", "use my_lib::a::f;\nfn main() { f(); }\n"),
        ],
    );
    assert!(has_edge(&g, "app/src/main.rs", "my-lib/src/a.rs"));
}

/// S18: a path through an inline module still reaches the file below it.
#[test]
fn path_through_inline_module_reaches_file() {
    let (_t, g) = graph(
        "rvc-gap",
        &[
            ("Cargo.toml", CARGO),
            ("src/lib.rs", "pub mod outer {\n    pub mod inner;\n}\npub mod b;\n"),
            ("src/outer/inner.rs", "pub fn f() {}\n"),
            ("src/b.rs", "use crate::outer::inner::f;\n"),
        ],
    );
    assert!(has_edge(&g, "src/b.rs", "src/outer/inner.rs"));
}

/// S24: `from . import a`. S40: names defined in `__init__.py`. S26: a
/// `src/` layout below a `pyproject.toml`.
#[test]
fn python_packages() {
    let (_t, g) = graph(
        "rvc-py",
        &[
            ("pkg/__init__.py", "from . import a\nThing = 1\n"),
            ("pkg/a.py", "\n"),
            ("app.py", "from pkg import Thing\nfrom mypkg import x\n"),
            ("lib/pyproject.toml", "[project]\nname = \"mypkg\"\n"),
            ("lib/src/mypkg/__init__.py", ""),
            ("lib/src/mypkg/x.py", "\n"),
        ],
    );
    assert!(has_edge(&g, "pkg/__init__.py", "pkg/a.py"));
    assert!(has_edge(&g, "app.py", "pkg/__init__.py"));
    assert!(has_edge(&g, "app.py", "lib/src/mypkg/x.py"));
}

/// S31: a directory import finds its index file.
#[test]
fn js_directory_index() {
    let (_t, g) =
        graph("rvc-index", &[("src/app.ts", "import './components';\n"), ("src/components/index.ts", "export {};\n")]);
    assert!(has_edge(&g, "src/app.ts", "src/components/index.ts"));
}

/// S46: with 64 or more files to analyse the work runs on threads; every
/// file must keep its own analysis.
#[test]
fn parallel_analysis_keeps_files_apart() {
    let owned: Vec<(String, String)> =
        (0..80).map(|i| (format!("m{i:02}.ts"), format!("import './m{:02}';\n", (i + 1) % 80))).collect();
    let files: Vec<(&str, &str)> = owned.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let (_t, g) = graph_with("rvc-par", &files, &IndexOptions { threads: 4, ..Default::default() });
    for i in 0..80 {
        assert!(has_edge(&g, &format!("m{i:02}.ts"), &format!("m{:02}.ts", (i + 1) % 80)), "m{i:02}");
    }
    assert_eq!(g.edges.len(), 80);
}
