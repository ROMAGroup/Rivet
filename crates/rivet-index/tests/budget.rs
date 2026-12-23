//! What is kept of a commit is limited, whatever it holds: each input here
//! would otherwise take many times its own size. Counts and bytes, not time.

use rivet_core::cache::{BlobCache, MemoryCache, Never};
use rivet_index::diff::{MAX_CHANGED_FILES, MAX_HUNKS};
use rivet_index::git::{GitRepo, MAX_TREE_FILES, testrepo::TestRepo};
use rivet_index::process::Limits;
use rivet_index::{ChangeGraph, IndexError, IndexOptions, IndexStats, compare, index_commit};
use std::cell::Cell;
use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A cache that counts the bytes it is given to store.
#[derive(Default)]
struct Counting {
    inner: MemoryCache,
    stored: Cell<usize>,
}

impl BlobCache for Counting {
    type Error = Never;
    fn get_many(&self, a: &str, v: u32, ids: &[&str]) -> Result<HashMap<String, Vec<u8>>, Never> {
        self.inner.get_many(a, v, ids)
    }
    fn put_many(&self, a: &str, v: u32, entries: &[(&str, &[u8])]) -> Result<(), Never> {
        self.stored.set(self.stored.get() + entries.iter().map(|(_, b)| b.len()).sum::<usize>());
        self.inner.put_many(a, v, entries)
    }
}

/// Indexes one commit twice, the second time from the cache; both must
/// agree. Returns the bytes cached too.
fn index(files: &[(&str, &str)], opts: &IndexOptions) -> (ChangeGraph, IndexStats, usize) {
    let t = TestRepo::new("budget");
    let head = t.commit(files, "head");
    let (repo, cache) = (GitRepo::new(t.path()), Counting::default());
    let (g, cold) = index_commit(&repo, &head, &cache, opts).unwrap();
    let (_, warm) = index_commit(&repo, &head, &cache, opts).unwrap();
    assert_eq!((cold.facts_bytes, cold.skipped), (warm.facts_bytes, warm.skipped), "the cache changed the answer");
    (g, cold, cache.stored.get())
}

fn why<'g>(g: &'g ChangeGraph, path: &str) -> Option<&'g str> {
    g.files[g.file(path).unwrap()].skipped.as_deref()
}

/// Commits a flat tree of `names`, all with the same content, without
/// writing them to disk.
fn commit_names(t: &TestRepo, names: impl Iterator<Item = String>, content: &str) -> String {
    let feed = |args: &[&str], input: &str| {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(t.path())
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap().trim().to_string()
    };
    let blob = feed(&["hash-object", "-w", "--stdin"], content);
    let list: String = names.map(|n| format!("100644 blob {blob}\t{n}\n")).collect();
    let tree = feed(&["mktree"], &list);
    t.git(&["commit-tree", &tree, "-m", "names"])
}

#[test]
fn results_that_repeat_the_source_are_not_kept() {
    let long = "A".repeat(900);
    type Make = fn(&str, usize) -> String;
    let cases: [(&str, Make); 5] = [
        ("method.js", |a, n| format!("class {a}{{{}}}", "m(){}".repeat(n))),
        ("method.py", |a, n| format!("class {a}:\n{}", " def m():0\n".repeat(n))),
        ("method.rs", |a, n| format!("mod {a}{{{}}}", "fn m(){}".repeat(n))),
        ("group.rs", |a, n| format!("use {a}::{{{}}};", "b,".repeat(n))),
        ("from.js", |a, n| format!("{}a from './{a}'", "import ".repeat(n))),
    ];
    for (path, make) in cases {
        let (once, twice) = (make(&long, 20_000), make(&long, 40_000));
        let small = make(&long, 2000); // far below the most a file may take
        for src in [&small, &once, &twice] {
            let (g, stats, cached) = index(&[(path, src), ("ok.rs", "fn ok() {}\n")], &IndexOptions::default());
            assert!(why(&g, path).is_some_and(|w| w.contains("one file")), "{path}: {:?}", why(&g, path));
            assert!(stats.facts_bytes < 1000 && cached < 1000, "{path}: {stats:?}, {cached} cached");
            assert_eq!(g.files[g.file("ok.rs").unwrap()].symbols().len(), 1, "the other file is still read");
        }
        // The same shape at the size people write is kept.
        let (g, ..) = index(&[(path, &make("Name", 200))], &IndexOptions::default());
        assert_eq!(why(&g, path), None, "{path}");
    }
}

#[test]
fn names_and_tokens_are_limited_in_one_file() {
    let name = |n: usize| format!("fn {}() {{}}\n", "a".repeat(n));
    let (g, ..) = index(
        &[("long.rs", &name(1001)), ("fits.rs", &name(1000)), ("tokens.js", &"a;".repeat(200_001))],
        &IndexOptions::default(),
    );
    assert!(why(&g, "long.rs").is_some() && why(&g, "tokens.js").is_some());
    assert_eq!(why(&g, "fits.rs"), None);
    // Nothing is repeated here, there is only very much of it.
    let (g, ..) = index(&[("many.js", &"import 'a'\n".repeat(90_000))], &IndexOptions::default());
    assert!(why(&g, "many.js").is_some());
}

#[test]
fn one_commit_keeps_no_more_than_its_budget() {
    let opts = IndexOptions { max_facts_bytes: 100_000, ..Default::default() };
    let kept = |n: usize| {
        let body = "fn a() {}\n".repeat(100);
        let files: Vec<(String, String)> = (0..n).map(|i| (format!("f{i:03}.rs"), format!("{body}// {i}\n"))).collect();
        let files: Vec<(&str, &str)> = files.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect();
        let (g, stats, _) = index(&files, &opts);
        assert_eq!(stats.analysed + stats.skipped, n);
        assert!(g.files.iter().all(|f| f.analysis.is_some() != f.skipped.is_some()), "each says which it is");
        (stats.analysed, stats.facts_bytes)
    };
    let once = kept(40);
    assert!(once.0 > 0 && once.1 <= opts.max_facts_bytes, "{once:?}");
    assert_eq!(kept(80), once);
    let opts = IndexOptions { max_source_bytes: 2500, ..Default::default() };
    let src = "x".repeat(1000);
    let files = [("a.py", src.as_str()), ("b.py", &src), ("c.py", &src), ("d.py", &src)];
    let (g, stats, _) = index(&files, &opts);
    assert_eq!((stats.analysed, stats.skipped, stats.source_bytes), (2, 2, 2000));
    assert!(why(&g, "d.py").is_some_and(|w| w.contains("2500 bytes")));
}

#[test]
fn changed_files_are_read_before_the_rest_on_both_sides() {
    let t = TestRepo::new("budget-first");
    let body = "fn a() {}\n".repeat(100);
    let old: Vec<(String, String)> = (0..20).map(|i| (format!("f{i:02}.rs"), format!("{body}// {i}\n"))).collect();
    let mut files: Vec<(&str, &str)> = old.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect();
    let (y, z, edited) = (format!("{body}// y\n"), format!("{body}// z\n"), format!("{body}// edited\n"));
    files.extend([("y.rs", y.as_str()), ("z.rs", &z)]);
    let base = t.commit(&files, "base");
    t.git(&["mv", "y.rs", "zz.rs"]);
    let head = t.commit(&[("z.rs", &edited)], "head");
    // Room for two files of this size, and the changed ones sort last.
    let opts = IndexOptions { max_facts_bytes: 30_000, ..Default::default() };
    let c = compare(&GitRepo::new(t.path()), &base, &head, &MemoryCache::default(), &opts).unwrap();
    for (g, changed) in [(&c.base, ["y.rs", "z.rs"]), (&c.head, ["z.rs", "zz.rs"])] {
        assert!(changed.iter().all(|p| why(g, p).is_none()), "{changed:?}");
        assert!((0..20).all(|i| why(g, &format!("f{i:02}.rs")).is_some()), "the budget was meant to run out");
    }
}

#[test]
fn a_tree_keeps_a_limited_number_of_files_and_the_changed_ones() {
    let t = TestRepo::new("budget-tree");
    let names = |n: usize| (0..n).map(|i| format!("f{i:06}.txt"));
    let last = "zz.py".to_string();
    let base = commit_names(&t, names(MAX_TREE_FILES + 500), "x = 1\n");
    let head = commit_names(&t, names(MAX_TREE_FILES + 500).chain([last.clone()]), "x = 1\n");
    let c = compare(&GitRepo::new(t.path()), &base, &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    assert_eq!((c.base.files.len(), c.head.files.len()), (MAX_TREE_FILES, MAX_TREE_FILES + 1));
    assert!(c.head.file(&last).is_some());
    assert!(c.head.left_out[0].starts_with("500 file(s)"), "{:?}", c.head.left_out);
    // Long paths count by their bytes, and one too long to keep is left out.
    let long = "p".repeat(240);
    let head = commit_names(&t, (0..30_000).map(|i| format!("{long}{i:06}")).chain(["é".repeat(600)]), "");
    let (g, _) = index_commit(&GitRepo::new(t.path()), &head, &MemoryCache::default(), &Default::default()).unwrap();
    let bytes: usize = g.files.iter().map(|f| f.path.len()).sum();
    assert!(bytes <= rivet_index::git::MAX_TREE_PATH_BYTES && !g.left_out.is_empty(), "{bytes}");
    assert!(g.files.iter().all(|f| f.path.len() <= rivet_index::git::MAX_PATH_BYTES));
}

#[test]
fn a_change_keeps_a_limited_number_of_files() {
    let t = TestRepo::new("budget-diff");
    let base = commit_names(&t, std::iter::empty(), "");
    let head = commit_names(&t, (0..MAX_CHANGED_FILES + 300).map(|i| format!("f{i:06}.txt")), "one\n");
    let c = compare(&GitRepo::new(t.path()), &base, &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    assert_eq!(c.diff.len(), MAX_CHANGED_FILES);
    assert!(c.diff.iter().all(|d| d.added() == 1), "each still has its own lines");
    assert!(c.head.left_out[0].starts_with("300 changed file(s)"), "{:?}", c.head.left_out);
    // Fewer files with long paths: those count by their bytes.
    let long = "p".repeat(240);
    let head = commit_names(&t, (0..MAX_CHANGED_FILES).map(|i| format!("{long}{i:06}")), "one\n");
    let c = compare(&GitRepo::new(t.path()), &base, &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    let bytes: usize = c.diff.iter().map(|d| d.path.len()).sum();
    assert!(bytes <= rivet_index::git::MAX_TREE_PATH_BYTES && !c.head.left_out.is_empty(), "{bytes}");
    let long = "é".repeat(600);
    let head = commit_names(&t, ["a.txt".to_string(), long].into_iter(), "one\n");
    let diff = GitRepo::new(t.path()).diff(&base, &head).unwrap();
    assert_eq!((diff[0].unread, diff[0].added()), (None, 1));
    assert!(diff[1].unread.is_some_and(|w| w.contains("path")) && diff[1].path.len() < 1010);
}

#[test]
fn a_file_with_too_many_edits_loses_only_its_own() {
    let t = TestRepo::new("budget-hunks");
    let many = |b: &str, n: usize| format!("a\n{b}\n").repeat(n);
    let base = t.commit(&[("a.txt", "1\n"), ("m.txt", &many("b", MAX_HUNKS + 1)), ("z.txt", "1\n")], "base");
    let head = t.commit(&[("a.txt", "2\n"), ("m.txt", &many("c", MAX_HUNKS + 1)), ("z.txt", "2\n")], "head");
    let diff = GitRepo::new(t.path()).diff(&base, &head).unwrap();
    let got: Vec<(usize, bool)> = diff.iter().map(|d| (d.hunks.len(), d.unread.is_some())).collect();
    assert_eq!(got, [(1, false), (0, true), (1, false)]);
    // A file over 1 MiB isn't compared by line at all.
    let base = t.commit(&[("m.txt", &many("b", 300_000))], "base");
    let head = t.commit(&[("m.txt", &many("c", 300_000))], "head");
    let diff = GitRepo::new(t.path()).diff(&base, &head).unwrap();
    assert!(diff[0].binary && diff[0].hunks.is_empty() && diff[0].unread.is_none());
}

#[test]
fn nested_projects_do_not_multiply_module_names() {
    // A file is importable by a name for each project above it.
    let deep: String = "abcdefg/".repeat(100);
    let mut files: Vec<(String, &str)> =
        (1..=100).map(|n| (format!("{}pyproject.toml", &deep[..8 * n]), "[project]\nname = \"p\"\n")).collect();
    files.extend((0..400).map(|i| (format!("{deep}f{i}.py"), "")));
    let files: Vec<(&str, &str)> = files.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    let (g, ..) = index(&files, &IndexOptions::default());
    assert!(g.left_out.iter().any(|l| l.contains("fewer names")), "{:?}", g.left_out);
    let (g, ..) = index(&files[..200], &IndexOptions::default());
    assert!(g.left_out.is_empty(), "{:?}", g.left_out);
}

/// Everything comes from the cache, slowly, so no Git process is running
/// that its deadline could stop.
struct SlowCache(MemoryCache, Duration);

impl BlobCache for SlowCache {
    type Error = Never;
    fn get_many(&self, a: &str, v: u32, ids: &[&str]) -> Result<HashMap<String, Vec<u8>>, Self::Error> {
        std::thread::sleep(self.1);
        self.0.get_many(a, v, ids)
    }
    fn put_many(&self, a: &str, v: u32, entries: &[(&str, &[u8])]) -> Result<(), Self::Error> {
        self.0.put_many(a, v, entries)
    }
}

/// The deadline is for the whole of the work, not only for Git's share.
#[test]
fn the_time_for_all_of_it_covers_the_analysis_too() {
    let t = TestRepo::new("budget-time");
    let files: Vec<(String, String)> = (0..640).map(|i| (format!("f{i}.rs"), format!("fn f{i}() {{}}\n"))).collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
    let head = t.commit(&files, "many");
    let mut cache = SlowCache(MemoryCache::default(), Duration::ZERO);
    let opts = IndexOptions::default();
    index_commit(&GitRepo::new(t.path()), &head, &cache, &opts).unwrap();
    cache.1 = Duration::from_millis(300); // ten batches
    let limits = Limits { until: Some(Instant::now() + Duration::from_millis(1500)), ..Default::default() };
    let e = index_commit(&GitRepo::new(t.path()).with_limits(limits), &head, &cache, &opts).unwrap_err();
    assert!(matches!(&e, IndexError::Git(e) if e.is_timed_out()), "{e:?}");
    let far = Limits { until: Some(Instant::now() + Duration::from_secs(600)), ..Default::default() };
    index_commit(&GitRepo::new(t.path()).with_limits(far), &head, &cache, &opts).unwrap();
}
