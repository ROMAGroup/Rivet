//! Second independent review of Rivet PR #11 (head 34a2da0): tests for fix
//! lines no existing test checks. All pass on the head; each fails when the
//! line named in its comment is broken (sabotage ids from the review notes).
use rivet_core::cache::MemoryCache;
use rivet_core::passport::{ChangePassport, PassportTotals, SymbolChange};
use rivet_core::repo::RepoKey;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{IndexOptions, index_commit};
use rivet_passport::{PassportInput, PassportOptions, compute, render_markdown};

fn passport_with(t: &TestRepo, base: &str, head: &str, opts: &PassportOptions) -> ChangePassport {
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
    compute(&input, opts)
}

fn passport(t: &TestRepo, base: &str, head: &str) -> ChangePassport {
    passport_with(t, base, head, &PassportOptions::default())
}

/// P5: when both same-named symbols change, the name is reported once.
#[test]
fn both_changed_twins_are_reported_once() {
    let t = TestRepo::new("rv2-11-twins");
    let class = |g: &str, s: &str| {
        format!(
            "class C:\n    @property\n    def x(self):\n        return {g}\n\n    @x.setter\n    def x(self, v):\n        self._x = {s}\n"
        )
    };
    let base = t.commit(&[("pyproject.toml", "[project]\nname = \"pkg\"\n"), ("pkg/c.py", &class("1", "v"))], "base");
    let head = t.commit(&[("pkg/c.py", &class("2", "v + 1"))], "edit both");
    let p = passport(&t, &base, &head);
    let cx: Vec<SymbolChange> = p.changed_symbols.iter().filter(|s| s.name == "C.x").map(|s| s.change).collect();
    assert_eq!(cx, [SymbolChange::Modified], "{:?}", p.changed_symbols);
}

fn fan_out() -> (TestRepo, String, String) {
    let t = TestRepo::new("rv2-11-fan");
    let base = t.commit(
        &[
            ("pyproject.toml", "[project]\nname = \"pkg\"\n"),
            ("pkg/__init__.py", ""),
            ("pkg/core.py", "def run():\n    return 1\n"),
            ("pkg/a.py", "from pkg.core import run\n"),
            ("pkg/b.py", "from pkg.core import run\n"),
            ("pkg/c.py", "from pkg.core import run\n"),
            ("tests/test_one.py", "from pkg.core import run\n\ndef test_run():\n    assert run() == 1\n"),
            ("tests/test_two.py", "from pkg.core import run\n\ndef test_two():\n    assert run()\n"),
        ],
        "base",
    );
    let head = t.commit(&[("pkg/core.py", "def run():\n    return 2\n")], "edit core");
    (t, base, head)
}

/// P13, P14, P27: every headline total comes from its own list, and the
/// unknown count is the list's.
#[test]
fn totals_count_each_list() {
    let (t, base, head) = fan_out();
    let p = passport(&t, &base, &head);
    let want = PassportTotals {
        files_changed: 1,
        lines_added: 1,
        lines_removed: 1,
        symbols_changed: u32::try_from(p.changed_symbols.len()).unwrap(),
        downstream_consumers: 5,
        validation_targets: 2,
    };
    assert_eq!(p.downstream_consumers.len(), 5, "{:?}", p.downstream_consumers);
    assert_eq!(p.required_validation.len(), 2, "{:?}", p.required_validation);
    assert_eq!(p.stats.totals, want);
    let headline = render_markdown(&p).lines().next().unwrap().to_string();
    assert!(
        headline.contains(&format!(
            "**5 downstream consumer(s)**, **2 validation target(s)**, **{} unknown(s)**",
            p.unknowns.len()
        )),
        "{headline}"
    );
}

/// P24 and P13 together: a cut list keeps its whole-change total.
#[test]
fn cut_validation_list_keeps_its_total() {
    let (t, base, head) = fan_out();
    let p = passport_with(&t, &base, &head, &PassportOptions { max_depth: 3, max_items: 1 });
    assert_eq!(p.required_validation.len(), 1);
    assert_eq!(p.stats.totals.validation_targets, 2);
    assert_eq!(p.stats.totals.downstream_consumers, 5);
    let cut = p.unknowns.iter().find(|u| u.code == "list-truncated").expect("cut is reported");
    assert!(cut.summary.contains("1 of 2 validation items"), "{}", cut.summary);
}

/// P8: a passport stored before totals existed still loads, and the
/// headline counts its lists.
#[test]
fn passport_stored_without_totals_still_loads() {
    let (t, base, head) = fan_out();
    let p = passport(&t, &base, &head);
    let mut v = serde_json::to_value(&p).unwrap();
    v["stats"].as_object_mut().unwrap().remove("totals").expect("totals are serialised");
    let old: ChangePassport = serde_json::from_value(v).expect("an old passport must deserialise");
    assert_eq!(old.stats.totals, PassportTotals::default());
    assert!(render_markdown(&old).starts_with("**1 file(s) changed** (+1 / -1), **5 downstream consumer(s)**"));
}

/// P16, P17: exactly the first 200 checkable files are checked; the
/// unknown names every other one.
#[test]
fn coverage_limit_names_each_unchecked_file() {
    let t = TestRepo::new("rv2-11-coverage");
    let base = t.commit(&[("web/package.json", "{\"name\": \"web\"}")], "base");
    let files: Vec<(String, String)> =
        (0..203).map(|i| (format!("web/src/f{i:03}.ts"), format!("export const v{i} = {i};\n"))).collect();
    let head = t.commit(&files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>(), "add");
    let p = passport(&t, &base, &head);
    let u = p.unknowns.iter().find(|u| u.code == "coverage-not-checked").expect("unchecked files reported");
    assert!(u.summary.starts_with("3 changed file(s) were not checked"), "{}", u.summary);
    let paths: Vec<&str> = u.evidence.iter().filter_map(|e| e.path.as_deref()).collect();
    assert_eq!(paths, ["web/src/f200.ts", "web/src/f201.ts", "web/src/f202.ts"]);
}
