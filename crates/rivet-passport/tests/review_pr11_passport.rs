//! Independent review of PR #11 (Change Passport). Each test fails on head
//! 0f4c52a and passes with a minimal fix.

use rivet_core::cache::MemoryCache;
use rivet_core::passport::{ChangePassport, SymbolChange};
use rivet_core::repo::RepoKey;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{IndexOptions, index_commit};
use rivet_passport::{PassportInput, PassportOptions, compute, render_markdown};

fn passport(t: &TestRepo, base: &str, head: &str) -> ChangePassport {
    let repo = GitRepo::new(t.path());
    let cache = MemoryCache::default();
    let (bg, _) = index_commit(&repo, base, &cache, &IndexOptions::default()).unwrap();
    let (hg, _) = index_commit(&repo, head, &cache, &IndexOptions::default()).unwrap();
    let diff = repo.diff(base, head).unwrap();
    let key = RepoKey::parse("github:roma/fixture").unwrap();
    let input = PassportInput {
        repo: &key,
        number: Some(5),
        base: &bg,
        head: &hg,
        diff: &diff,
        open_changes: &[],
        stats: Default::default(),
    };
    compute(&input, &PassportOptions::default())
}

/// A renamed test file's old path no longer exists at head, so it must not
/// be listed as a test to run (nor as a downstream consumer).
#[test]
fn renamed_away_path_is_not_required_validation() {
    let t = TestRepo::new("rv11-rename");
    let base = t.commit(
        &[
            ("pyproject.toml", "[project]\nname = \"pkg\"\n"),
            ("pkg/__init__.py", ""),
            ("pkg/core.py", "def run():\n    return 1\n"),
            ("tests/test_core.py", "from pkg.core import run\n\ndef test_run():\n    assert run() == 1\n"),
        ],
        "base",
    );
    t.git(&["mv", "tests/test_core.py", "tests/test_core_renamed.py"]);
    let head = t.commit(&[], "rename test");
    let p = passport(&t, &base, &head);
    assert_eq!(p.changed_files.len(), 1, "{:?}", p.changed_files);
    assert_eq!(p.changed_files[0].old_path.as_deref(), Some("tests/test_core.py"));
    let targets: Vec<&str> = p.required_validation.iter().map(|v| v.target.as_str()).collect();
    assert!(!targets.contains(&"tests/test_core.py"), "old path listed as a test to run: {targets:?}");
    assert!(targets.contains(&"tests/test_core_renamed.py"), "{targets:?}");
    assert!(p.downstream_consumers.iter().all(|d| d.name != "tests/test_core.py"));
}

/// Two symbols with the same qualified name (a Python property getter and
/// setter, Rust `#[cfg]` twins, TS overloads): editing the second one must
/// still report it.
#[test]
fn second_same_name_symbol_change_is_reported() {
    let t = TestRepo::new("rv11-dup");
    let src = |v: &str| {
        format!(
            "class C:\n    @property\n    def x(self):\n        return self._x\n\n    @x.setter\n    def x(self, v):\n        self._x = {v}\n"
        )
    };
    let base = t.commit(&[("pyproject.toml", "[project]\nname = \"pkg\"\n"), ("pkg/c.py", &src("v"))], "base");
    let head = t.commit(&[("pkg/c.py", &src("v + 1"))], "edit setter");
    let p = passport(&t, &base, &head);
    let syms: Vec<(&str, SymbolChange)> = p.changed_symbols.iter().map(|s| (s.name.as_str(), s.change)).collect();
    assert!(syms.contains(&("C.x", SymbolChange::Modified)), "setter edit not reported: {syms:?}");
}

fn many_files(n: usize) -> ChangePassport {
    let t = TestRepo::new("rv11-many");
    let mut files: Vec<(String, String)> = vec![("web/package.json".into(), "{\"name\": \"web\"}".into())];
    let base = t.commit(&files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>(), "base");
    files.clear();
    for i in 0..n {
        files.push((format!("web/src/f{i:03}.ts"), format!("export const v{i} = {i};\n")));
    }
    let head = t.commit(&files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>(), "add");
    passport(&t, &base, &head)
}

/// Lists are capped at 200, but the rendered headline must not claim that
/// only 200 files changed when 250 did.
#[test]
fn headline_counts_are_not_the_capped_counts() {
    let p = many_files(250);
    let md = render_markdown(&p);
    let head = md.lines().next().unwrap();
    assert!(head.contains("250 file(s) changed"), "headline: {head}");
    assert!(head.contains("+250 "), "line totals cover only the kept files: {head}");
}

/// Only the first 200 changed files are checked for a covering test; the
/// rest must be reported as unknown, not dropped silently.
#[test]
fn files_past_the_coverage_check_limit_are_not_dropped_silently() {
    let p = many_files(250);
    let all: String = p
        .unknowns
        .iter()
        .flat_map(|u| {
            std::iter::once(u.summary.clone()).chain(u.evidence.iter().map(|e| format!("{:?} {}", e.path, e.detail)))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let unchecked = (0..250).filter(|i| !all.contains(&format!("f{i:03}.ts"))).count();
    let flagged = p.unknowns.iter().any(|u| u.summary.contains("not checked"));
    assert!(unchecked == 0 || flagged, "{unchecked} changed files neither checked nor flagged");
}
