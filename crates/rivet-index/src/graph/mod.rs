//! The Change Graph: files, modules, symbols and the import edges between
//! them, for one commit. Built from per-file extractions (which are cached
//! by blob id) in a fast resolution pass, so building the graph for a new
//! commit only re-analyses files whose content changed.

use crate::extract::{Extraction, ImportKind, Symbol};
use crate::lang::Language;
use crate::manifest::{Manifest, ManifestKind};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// A file in the commit's tree.
#[derive(Debug, Clone)]
pub struct FileNode {
    /// Repository-relative path.
    pub path: String,
    /// Blob id.
    pub oid: String,
    /// Language, if Rivet analyses it.
    pub language: Option<Language>,
    /// Index into [`ChangeGraph::modules`].
    pub module: usize,
    /// Test by path convention or by inline tests.
    pub is_test: bool,
    /// Analysis, when the file was analysed.
    pub analysis: Option<Extraction>,
    /// Why an analysable file was not analysed (for example, too large).
    pub skipped: Option<String>,
}

impl FileNode {
    /// Symbols, or none when not analysed.
    pub fn symbols(&self) -> &[Symbol] {
        self.analysis.as_ref().map(|a| a.symbols.as_slice()).unwrap_or(&[])
    }
}

/// A unit of code with its own manifest (crate, package), or a top-level
/// directory when there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// Package name, or directory name.
    pub name: String,
    /// Directory, `""` for the repository root.
    pub root: String,
    /// Manifest kind, if it has one.
    pub manifest: Option<ManifestKind>,
}

/// How one file depends on another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdgeKind {
    /// An import statement.
    Import,
    /// A Rust `mod name;` declaration.
    ModDecl,
    /// A Rust path used in code (`crate::a::f()`).
    PathRef,
    /// A literal dynamic import.
    Dynamic,
}

impl EdgeKind {
    /// Plain description for evidence.
    pub fn describe(self) -> &'static str {
        match self {
            EdgeKind::Import => "imports",
            EdgeKind::ModDecl => "declares module",
            EdgeKind::PathRef => "refers by path to",
            EdgeKind::Dynamic => "dynamically imports",
        }
    }
}

/// `from` depends on `to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    /// Importing file.
    pub from: usize,
    /// Imported file.
    pub to: usize,
    /// How.
    pub kind: EdgeKind,
    /// Line in `from`.
    pub line: u32,
}

/// An import Rivet could not link to a file in the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    /// File holding the import.
    pub file: usize,
    /// As written.
    pub spec: String,
    /// Line.
    pub line: u32,
}

/// A file reached from a starting set by following imports backwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    /// The file.
    pub file: usize,
    /// Hops from the nearest starting file.
    pub distance: u32,
    /// Edge followed to get here (`edge.to` is one hop closer).
    pub via: Option<usize>,
}

/// The graph for one commit.
#[derive(Debug, Clone, Default)]
pub struct ChangeGraph {
    /// Commit id.
    pub commit: String,
    /// Every blob in the tree, sorted by path.
    pub files: Vec<FileNode>,
    /// Modules.
    pub modules: Vec<Module>,
    /// Resolved file-to-file dependencies, one per (from, to) pair.
    pub edges: Vec<Edge>,
    /// Imports of packages outside the repository: (file, package).
    pub external: Vec<(usize, String)>,
    /// Imports that look internal but did not resolve.
    pub unresolved: Vec<Unresolved>,
    /// What of this commit was left out for size, in plain words. Files
    /// that are listed but weren't read say so in [`FileNode::skipped`].
    pub left_out: Vec<String>,
    by_path: HashMap<String, usize>,
    incoming: Vec<Vec<usize>>,
}

impl ChangeGraph {
    /// Index of a path.
    pub fn file(&self, path: &str) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    /// Edges into a file.
    pub fn incoming(&self, file: usize) -> impl Iterator<Item = &Edge> {
        self.incoming[file].iter().map(|&e| &self.edges[e])
    }

    /// Breadth-first walk over reverse dependencies, up to `max_depth`
    /// hops. Returns every reached file (starts at distance 0) and whether
    /// the depth limit cut the walk short.
    pub fn dependents(&self, start: &[usize], max_depth: u32) -> (Vec<Reach>, bool) {
        let mut seen: HashMap<usize, Reach> = HashMap::new();
        let mut queue = VecDeque::new();
        for &s in start {
            if seen.insert(s, Reach { file: s, distance: 0, via: None }).is_none() {
                queue.push_back(s);
            }
        }
        let mut truncated = false;
        while let Some(f) = queue.pop_front() {
            let d = seen[&f].distance;
            for &e in &self.incoming[f] {
                let from = self.edges[e].from;
                if seen.contains_key(&from) {
                    continue;
                }
                if d >= max_depth {
                    truncated = true;
                    continue;
                }
                seen.insert(from, Reach { file: from, distance: d + 1, via: Some(e) });
                queue.push_back(from);
            }
        }
        let mut out: Vec<Reach> = seen.into_values().collect();
        out.sort_by_key(|r| (r.distance, r.file));
        (out, truncated)
    }

    /// Builds the graph. `files` must be sorted by path.
    pub fn build(commit: &str, files: Vec<FileNode>, manifests: &BTreeMap<String, Manifest>) -> ChangeGraph {
        let mut g = ChangeGraph { commit: commit.to_string(), files, ..Default::default() };
        g.by_path = g.files.iter().enumerate().map(|(i, f)| (f.path.clone(), i)).collect();
        g.assign_modules(manifests);
        for f in &mut g.files {
            if f.analysis.as_ref().is_some_and(|a| a.has_inline_tests) {
                f.is_test = true;
            }
        }
        let resolver = Resolver::new(&g, manifests);
        let names_cut = resolver.names_cut;
        let mut edges: Vec<Edge> = Vec::new();
        let mut seen: HashSet<(usize, usize)> = HashSet::new();
        let mut external: Vec<(usize, String)> = Vec::new();
        let mut unresolved = Vec::new();
        let mut seen_external = HashSet::new();
        for (i, f) in g.files.iter().enumerate() {
            let (Some(lang), Some(a)) = (f.language, &f.analysis) else { continue };
            for imp in &a.imports {
                let kind = match imp.kind {
                    ImportKind::Static => EdgeKind::Import,
                    ImportKind::ModDecl => EdgeKind::ModDecl,
                    ImportKind::PathRef => EdgeKind::PathRef,
                    ImportKind::Dynamic => EdgeKind::Dynamic,
                };
                match resolver.resolve(i, lang, imp) {
                    Resolution::Files(targets) => {
                        for to in targets.into_iter().filter(|&to| to != i) {
                            if seen.insert((i, to)) {
                                edges.push(Edge { from: i, to, kind, line: imp.line });
                            }
                        }
                    }
                    Resolution::External(pkg) => {
                        if seen_external.insert((i, pkg.clone())) {
                            external.push((i, pkg));
                        }
                    }
                    Resolution::Unresolved => {
                        // Path references are guesses by construction; only
                        // real imports that miss are worth reporting.
                        if imp.kind != ImportKind::PathRef {
                            unresolved.push(Unresolved { file: i, spec: imp.spec.clone(), line: imp.line });
                        }
                    }
                    Resolution::Ignore => {}
                }
            }
        }
        g.incoming = vec![Vec::new(); g.files.len()];
        for (e, edge) in edges.iter().enumerate() {
            g.incoming[edge.to].push(e);
        }
        g.edges = edges;
        g.external = external;
        g.unresolved = unresolved;
        if names_cut {
            g.left_out.push("some Python files are known by fewer names than they can be imported by".into());
        }
        g
    }

    fn assign_modules(&mut self, manifests: &BTreeMap<String, Manifest>) {
        let mut roots: HashMap<&str, Module> = HashMap::new();
        for (path, m) in manifests {
            if let Some(name) = &m.name {
                let root = parent(path);
                roots.entry(root).or_insert_with(|| Module {
                    name: name.clone(),
                    root: root.to_string(),
                    manifest: Some(m.kind),
                });
            }
        }
        let mut index: HashMap<String, usize> = HashMap::new();
        for f in &mut self.files {
            // Deepest directory first, so the nearest manifest wins.
            let found = parents(&f.path).find_map(|dir| roots.get(dir));
            let module = match found {
                Some(m) => m.clone(),
                None => {
                    let top = f.path.split_once('/').map(|(t, _)| t).unwrap_or("");
                    let name = if top.is_empty() { "(root)".to_string() } else { top.to_string() };
                    Module { name, root: top.to_string(), manifest: None }
                }
            };
            let key = format!("{}\0{}", module.root, module.name);
            let next = self.modules.len();
            let id = *index.entry(key).or_insert(next);
            if id == next {
                self.modules.push(module);
            }
            f.module = id;
        }
    }
}

/// Directory part of a path, `""` at the root.
pub(crate) fn parent(path: &str) -> &str {
    path.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

/// Every directory a path is in, deepest first, ending with `""`.
pub(crate) fn parents(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(parent(path)), |d| (!d.is_empty()).then(|| parent(d)))
}

/// Joins `rel` onto directory `dir`, resolving `.` and `..`. `None` when
/// it climbs above the root.
pub(crate) fn join(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = if dir.is_empty() { vec![] } else { dir.split('/').collect() };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

pub(crate) enum Resolution {
    Files(Vec<usize>),
    External(String),
    Unresolved,
    Ignore,
}

mod resolve;
use resolve::Resolver;

#[cfg(test)]
mod tests {
    use crate::git::{GitRepo, testrepo::TestRepo};
    use crate::{IndexOptions, index_commit};
    use rivet_core::cache::MemoryCache;

    /// A small repository with Rust, Python and TypeScript packages.
    pub(crate) const FIXTURE: &[(&str, &str)] = &[
        ("Cargo.toml", "[workspace]\nmembers = [\"alpha\", \"beta\"]\n"),
        ("alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n"),
        ("alpha/src/lib.rs", "pub mod store;\nmod util;\npub use store::open;\n"),
        ("alpha/src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n}\n"),
        ("alpha/src/util/mod.rs", "pub fn helper() {}\n"),
        ("alpha/tests/it.rs", "use alpha::store;\n\n#[test]\nfn opens() {\n    store::open();\n}\n"),
        ("beta/Cargo.toml", "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n"),
        ("beta/src/main.rs", "use alpha::store::open;\nuse serde::Serialize;\n\nfn main() {\n    open();\n}\n"),
        ("py/pyproject.toml", "[project]\nname = \"pkg\"\n"),
        ("py/pkg/__init__.py", ""),
        ("py/pkg/core.py", "from .helpers import fmt\n\ndef run():\n    return fmt()\n"),
        ("py/pkg/helpers.py", "def fmt():\n    return 1\n"),
        ("py/app.py", "from pkg import core\nimport requests\n"),
        ("py/tests/test_core.py", "from pkg.core import run\n\ndef test_run():\n    assert run() == 1\n"),
        ("web/package.json", "{\"name\": \"@roma/web\"}"),
        ("web/src/index.ts", "export { a } from './a.js';\n"),
        ("web/src/a.ts", "import x from 'lodash';\nimport fs from 'node:fs';\nexport const a = 1;\n"),
        ("web/src/missing.ts", "import './gone';\n"),
        ("ui/package.json", "{\"name\": \"ui\"}"),
        ("ui/src/app.tsx", "import { a } from '@roma/web';\nexport function App() { return a; }\n"),
        ("README.md", "# fixture\n"),
    ];

    fn build() -> (TestRepo, crate::ChangeGraph) {
        let t = TestRepo::new("graph");
        let head = t.commit(FIXTURE, "fixture");
        let (g, _) =
            index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
        (t, g)
    }

    #[test]
    fn python_scripts_find_their_neighbours() {
        let t = TestRepo::new("graph-scripts");
        let head = t.commit(
            &[
                // A folder of scripts, like the handbook's `tools/`.
                ("tools/gate.py", "import json\n\ndef decide():\n    return 1\n"),
                ("tools/merge.py", "import argparse\nimport gate\nfrom lib import paths, NAME\n"),
                ("tools/test_gate.py", "import gate as g\nfrom gate import decide\n"),
                ("tools/lib/__init__.py", "NAME = 1\n"),
                ("tools/lib/paths.py", ""),
                // Another folder's script is not a neighbour.
                ("other/run.py", "import gate\n"),
                // In a package, `import json` is the standard library.
                ("pkg/__init__.py", ""),
                ("pkg/json.py", ""),
                ("pkg/core.py", "import json\n"),
            ],
            "scripts",
        );
        let (g, _) =
            index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
        let mut edges: Vec<(&str, &str)> =
            g.edges.iter().map(|e| (g.files[e.from].path.as_str(), g.files[e.to].path.as_str())).collect();
        edges.sort();
        edges.dedup();
        assert_eq!(
            edges,
            [
                ("tools/merge.py", "tools/gate.py"),
                ("tools/merge.py", "tools/lib/__init__.py"),
                ("tools/merge.py", "tools/lib/paths.py"),
                ("tools/test_gate.py", "tools/gate.py"),
            ]
        );
    }

    #[test]
    fn a_neighbour_does_not_hide_the_root_module() {
        // Started as `python bq.py`, `clients/conn.py` reads the root's
        // `utils`; started on its own, its neighbour. Both are followed.
        let t = TestRepo::new("graph-root-utils");
        let head = t.commit(
            &[
                ("bq.py", "from clients import conn\n"),
                ("clients/conn.py", "from utils import bq_error\n"),
                ("clients/utils.py", "def helper():\n    return 1\n"),
                ("utils/bq_error.py", "class BqError(Exception):\n    pass\n"),
            ],
            "root",
        );
        let (g, _) =
            index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
        let has = |a: &str, b: &str| g.edges.iter().any(|e| g.files[e.from].path == a && g.files[e.to].path == b);
        assert!(has("clients/conn.py", "utils/bq_error.py"), "{:?}", g.edges);
        assert!(has("clients/conn.py", "clients/utils.py"), "{:?}", g.edges);
    }

    #[test]
    fn edges_across_languages() {
        let (_t, g) = build();
        let mut edges: Vec<(String, String)> =
            g.edges.iter().map(|e| (g.files[e.from].path.clone(), g.files[e.to].path.clone())).collect();
        edges.sort();
        let want = [
            ("alpha/src/lib.rs", "alpha/src/store.rs"),
            ("alpha/src/lib.rs", "alpha/src/util/mod.rs"),
            ("alpha/src/store.rs", "alpha/src/util/mod.rs"),
            ("alpha/tests/it.rs", "alpha/src/store.rs"),
            ("beta/src/main.rs", "alpha/src/store.rs"),
            ("py/app.py", "py/pkg/core.py"),
            ("py/pkg/core.py", "py/pkg/helpers.py"),
            ("py/tests/test_core.py", "py/pkg/core.py"),
            ("ui/src/app.tsx", "web/src/index.ts"),
            ("web/src/index.ts", "web/src/a.ts"),
        ];
        let want: Vec<(String, String)> = want.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert_eq!(edges, want);

        let mut ext: Vec<(&str, &str)> =
            g.external.iter().map(|(f, p)| (g.files[*f].path.as_str(), p.as_str())).collect();
        ext.sort();
        assert_eq!(ext, [("beta/src/main.rs", "serde"), ("py/app.py", "requests"), ("web/src/a.ts", "lodash")]);
        let unresolved: Vec<(&str, &str)> =
            g.unresolved.iter().map(|u| (g.files[u.file].path.as_str(), u.spec.as_str())).collect();
        assert_eq!(unresolved, [("web/src/missing.ts", "./gone")]);
    }

    #[test]
    fn modules_and_tests() {
        let (_t, g) = build();
        let module = |p: &str| g.modules[g.files[g.file(p).unwrap()].module].name.as_str();
        assert_eq!(module("alpha/src/util/mod.rs"), "alpha");
        assert_eq!(module("beta/src/main.rs"), "beta");
        assert_eq!(module("py/pkg/core.py"), "pkg");
        assert_eq!(module("web/src/a.ts"), "@roma/web");
        assert_eq!(module("README.md"), "(root)");
        let tests: Vec<&str> = g.files.iter().filter(|f| f.is_test).map(|f| f.path.as_str()).collect();
        assert_eq!(tests, ["alpha/tests/it.rs", "py/tests/test_core.py"]);
    }

    #[test]
    fn dependents_by_distance() {
        let (_t, g) = build();
        let util = g.file("alpha/src/util/mod.rs").unwrap();
        let (reach, truncated) = g.dependents(&[util], 3);
        let got: Vec<(&str, u32)> = reach.iter().map(|r| (g.files[r.file].path.as_str(), r.distance)).collect();
        assert_eq!(
            got,
            [
                ("alpha/src/util/mod.rs", 0),
                ("alpha/src/lib.rs", 1),
                ("alpha/src/store.rs", 1),
                ("alpha/tests/it.rs", 2),
                ("beta/src/main.rs", 2),
            ]
        );
        assert!(!truncated);
        let (reach, truncated) = g.dependents(&[util], 1);
        assert_eq!(reach.len(), 3);
        assert!(truncated);
        // Every reached file names the edge that led to it.
        let main = reach.iter().all(|r| r.distance == 0 || r.via.is_some());
        assert!(main);
    }

    #[test]
    fn the_same_bytes_read_as_the_file_ending_says() {
        let t = TestRepo::new("jsx");
        let src = "const a = <b>x; const q = '</b>';\nconst c = 1;\n";
        let paths = ["a.ts", "b.tsx", "c.mts", "d.js"];
        let head = t.commit(&paths.map(|p| (p, src)), "x");
        let (repo, cache) = (GitRepo::new(t.path()), MemoryCache::default());
        for run in ["cold", "from the cache"] {
            let (g, _) = index_commit(&repo, &head, &cache, &IndexOptions::default()).unwrap();
            let found = paths.map(|p| {
                let f = g.files.iter().find(|f| f.path == p).unwrap();
                f.analysis.as_ref().unwrap().symbols.len()
            });
            // Plain TypeScript: a cast. Otherwise `<b>...</b>` is an element.
            assert_eq!(found, [3, 2, 3, 2], "{run}");
        }
    }

    #[test]
    fn cache_makes_second_index_free() {
        let t = TestRepo::new("graph-cache");
        let head = t.commit(FIXTURE, "fixture");
        let repo = GitRepo::new(t.path());
        let cache = MemoryCache::default();
        let (_, cold) = index_commit(&repo, &head, &cache, &IndexOptions::default()).unwrap();
        assert!(cold.cache_misses > 0);
        assert_eq!(cold.cache_hits, 0);
        let (_, warm) = index_commit(&repo, &head, &cache, &IndexOptions::default()).unwrap();
        assert_eq!(warm.cache_misses, 0);
        assert_eq!(warm.cache_hits, cold.cache_misses);
        assert_eq!(warm.bytes_read, 0);
        let next = t.commit(&[("alpha/src/store.rs", "pub fn open() {}\n")], "edit");
        let (g, inc) = index_commit(&repo, &next, &cache, &IndexOptions::default()).unwrap();
        assert_eq!(inc.cache_misses, 1);
        // The edit removed the import, so the edge is gone.
        let store = g.file("alpha/src/store.rs").unwrap();
        assert!(g.edges.iter().all(|e| e.from != store));
    }

    #[test]
    fn oversized_files_are_skipped_not_dropped() {
        let t = TestRepo::new("graph-size");
        let head = t.commit(&[("big.rs", "fn a() {}\n// padding padding padding\n")], "big");
        let opts = IndexOptions { max_file_bytes: 10, threads: 1, ..Default::default() };
        let (g, stats) = index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &opts).unwrap();
        assert_eq!(stats.skipped, 1);
        let f = &g.files[g.file("big.rs").unwrap()];
        assert!(f.analysis.is_none() && f.skipped.is_some());
    }

    #[test]
    fn inline_modules_and_bundler_imports() {
        let t = TestRepo::new("graph-inline");
        let head = t.commit(
            &[
                ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
                ("src/lib.rs", "pub mod a;\npub fn top() {}\n"),
                (
                    "src/a.rs",
                    "pub fn f() {}\n#[cfg(test)]\nmod tests {\n    use super::*;\n    use super::super::top;\n}\n",
                ),
                ("tests/it.rs", "mod support {\n    pub mod helper;\n}\nuse support::helper::go;\n"),
                ("tests/support/helper.rs", "pub fn go() {}\n"),
                ("web/main.ts", "import './style.css?inline';\nimport w from './w.js?worker';\n"),
                ("web/style.css", "body {}\n"),
                ("web/w.ts", "export {};\n"),
            ],
            "inline",
        );
        let (g, _) =
            index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
        let mut edges: Vec<(&str, &str)> =
            g.edges.iter().map(|e| (g.files[e.from].path.as_str(), g.files[e.to].path.as_str())).collect();
        edges.sort();
        assert_eq!(
            edges,
            [
                // `use super::*` inside `mod tests` is the file itself; two
                // supers reach the crate root.
                ("src/a.rs", "src/lib.rs"),
                ("src/lib.rs", "src/a.rs"),
                ("tests/it.rs", "tests/support/helper.rs"),
                ("web/main.ts", "web/style.css"),
                ("web/main.ts", "web/w.ts"),
            ]
        );
        assert!(g.unresolved.is_empty(), "{:?}", g.unresolved);
    }
    fn edges_of(files: &[(&str, &str)], tag: &str) -> (Vec<(String, String)>, super::ChangeGraph) {
        let t = TestRepo::new(tag);
        let head = t.commit(files, "x");
        let (g, _) =
            index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
        let mut edges: Vec<(String, String)> =
            g.edges.iter().map(|e| (g.files[e.from].path.clone(), g.files[e.to].path.clone())).collect();
        edges.sort();
        (edges, g)
    }

    #[test]
    fn mod_children_follow_each_crate_kind() {
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        let (edges, g) = edges_of(
            &[
                ("Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.1.0\"\n"),
                ("src/main.rs", "mod a;\n"),
                ("src/a.rs", "mod b;\n"),
                ("src/a/b.rs", "pub fn f() {}\n"),
                ("src/bin/tool.rs", "mod util;\n"),
                ("src/bin/util.rs", "pub fn u() {}\n"),
                ("src/bin/multi/main.rs", "mod part;\n"),
                ("src/bin/multi/part.rs", "mod deep;\n"),
                ("src/bin/multi/part/deep.rs", "pub fn d() {}\n"),
                ("tests/it.rs", "mod common;\nuse crate::common::util::c;\n"),
                ("tests/common/mod.rs", "pub mod util;\n"),
                ("tests/common/util.rs", "pub fn c() {}\n"),
                ("examples/demo/main.rs", "mod part;\nmod other;\n"),
                ("examples/demo/part.rs", "use crate::other::o;\n"),
                ("examples/demo/other.rs", "pub fn o() {}\n"),
            ],
            "graph-mod-children",
        );
        assert_eq!(
            edges,
            [
                s("examples/demo/main.rs", "examples/demo/other.rs"),
                s("examples/demo/main.rs", "examples/demo/part.rs"),
                s("examples/demo/part.rs", "examples/demo/other.rs"),
                s("src/a.rs", "src/a/b.rs"),
                s("src/bin/multi/main.rs", "src/bin/multi/part.rs"),
                s("src/bin/multi/part.rs", "src/bin/multi/part/deep.rs"),
                s("src/bin/tool.rs", "src/bin/util.rs"),
                s("src/main.rs", "src/a.rs"),
                s("tests/common/mod.rs", "tests/common/util.rs"),
                s("tests/it.rs", "tests/common/mod.rs"),
                s("tests/it.rs", "tests/common/util.rs"),
            ]
        );
        assert!(g.unresolved.is_empty(), "{:?}", g.unresolved);
    }

    #[test]
    fn js_specifiers_that_are_not_packages() {
        let (edges, g) = edges_of(
            &[
                ("package.json", "{\"name\":\"site\"}"),
                ("a.ts", "import '@scope/pkg';\nimport 'lodash/fp';\nimport '~';\nimport './b#frag';\nimport '..';\n"),
                ("b.ts", "export {};\n"),
            ],
            "graph-js-specs",
        );
        assert_eq!(edges, [("a.ts".to_string(), "b.ts".to_string())]);
        let ext: Vec<&str> = g.external.iter().map(|(_, p)| p.as_str()).collect();
        assert_eq!(ext, ["@scope/pkg", "lodash"]);
        let unres: Vec<&str> = g.unresolved.iter().map(|u| u.spec.as_str()).collect();
        assert_eq!(unres, ["~", ".."]);
    }

    #[test]
    fn external_packages_are_listed_once_per_file() {
        let (_, g) = edges_of(
            &[("a.ts", "import 'x';\nimport 'x/y';\nimport 'z';\n"), ("b.ts", "import 'x';\n")],
            "graph-ext-dedup",
        );
        let ext: Vec<(&str, &str)> = g.external.iter().map(|(f, p)| (g.files[*f].path.as_str(), p.as_str())).collect();
        assert_eq!(ext, [("a.ts", "x"), ("a.ts", "z"), ("b.ts", "x")]);
    }
}
