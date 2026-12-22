//! End-to-end: real Git repositories, indexed and diffed, then a passport.

use rivet_core::cache::MemoryCache;
use rivet_core::finding::Confidence;
use rivet_core::passport::{ChangeKind, ChangePassport, SymbolChange};
use rivet_core::repo::RepoKey;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{IndexOptions, index_commit};
use rivet_passport::{OpenChange, PassportInput, PassportOptions, compute, render_markdown};

const BASE: &[(&str, &str)] = &[
    ("Cargo.toml", "[workspace]\nmembers = [\"alpha\", \"beta\"]\n"),
    ("alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n"),
    ("alpha/src/lib.rs", "pub mod store;\nmod util;\n"),
    ("alpha/src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n}\n"),
    ("alpha/src/util/mod.rs", "pub fn helper() {\n}\n"),
    ("alpha/tests/it.rs", "use alpha::store;\n\n#[test]\nfn opens() {\n    store::open();\n}\n"),
    ("beta/Cargo.toml", "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n"),
    ("beta/src/main.rs", "use alpha::store::open;\n\nfn main() {\n    open();\n}\n"),
    ("py/pyproject.toml", "[project]\nname = \"pkg\"\n"),
    ("py/pkg/__init__.py", ""),
    ("py/pkg/core.py", "from .helpers import fmt\n\ndef run():\n    return fmt()\n"),
    ("py/pkg/helpers.py", "def fmt():\n    return 1\n"),
    ("py/app.py", "from pkg import core\n"),
    ("py/tests/test_core.py", "from pkg.core import run\n\ndef test_run():\n    assert run() == 1\n"),
    ("web/package.json", "{\"name\": \"web\"}"),
    ("web/src/a.ts", "export const a = 1;\n"),
    ("README.md", "# fixture\n"),
];

fn passport(t: &TestRepo, base: &str, head: &str, open: &[OpenChange]) -> ChangePassport {
    let repo = GitRepo::new(t.path());
    let cache = MemoryCache::default();
    let (bg, _) = index_commit(&repo, base, &cache, &IndexOptions::default()).unwrap();
    let (hg, stats) = index_commit(&repo, head, &cache, &IndexOptions::default()).unwrap();
    let diff = repo.diff(base, head).unwrap();
    let key = RepoKey::parse("github:roma/fixture").unwrap();
    let input = PassportInput {
        repo: &key,
        number: Some(5),
        base: &bg,
        head: &hg,
        diff: &diff,
        open_changes: open,
        stats: rivet_core::passport::PassportStats {
            totals: Default::default(),
            files_indexed: stats.files as u32,
            cache_hits: stats.cache_hits as u32,
            cache_misses: stats.cache_misses as u32,
            duration_ms: stats.duration_ms,
        },
    };
    compute(&input, &PassportOptions::default())
}

fn codes(p: &ChangePassport) -> Vec<&str> {
    p.unknowns.iter().map(|u| u.code.as_str()).collect()
}

#[test]
fn symbols_impact_validation_and_related_changes() {
    let t = TestRepo::new("passport");
    let base = t.commit(BASE, "base");
    let head = t.commit(
        &[
            ("alpha/src/util/mod.rs", "pub fn helper() {\n    let _x = 1;\n}\n\npub fn extra() {}\n"),
            ("py/pkg/helpers.py", "def fmt2():\n    return 2\n"),
            ("README.md", "# fixture, edited\n"),
            ("docs/config.yaml", "a: 1\n"),
        ],
        "change",
    );
    let open = [
        OpenChange {
            number: 7,
            title: "Tidy util".into(),
            paths: vec!["alpha/src/util/mod.rs".into()],
            modules: vec!["alpha".into()],
            ..Default::default()
        },
        OpenChange {
            number: 8,
            title: "Beta only".into(),
            paths: vec!["beta/src/main.rs".into()],
            modules: vec!["beta".into()],
            ..Default::default()
        },
        OpenChange {
            number: 9,
            title: "Python".into(),
            paths: vec!["py/app.py".into()],
            modules: vec!["pkg".into()],
            ..Default::default()
        },
        OpenChange {
            number: 5,
            title: "This one".into(),
            paths: vec!["README.md".into()],
            modules: vec![],
            ..Default::default()
        },
    ];
    let p = passport(&t, &base, &head, &open);

    let files: Vec<(&str, ChangeKind, &str)> =
        p.changed_files.iter().map(|f| (f.path.as_str(), f.kind, f.module.as_str())).collect();
    assert_eq!(
        files,
        [
            ("README.md", ChangeKind::Modified, "(root)"),
            ("alpha/src/util/mod.rs", ChangeKind::Modified, "alpha"),
            ("docs/config.yaml", ChangeKind::Added, "docs"),
            ("py/pkg/helpers.py", ChangeKind::Modified, "pkg"),
        ]
    );

    let mut syms: Vec<(&str, SymbolChange)> = p.changed_symbols.iter().map(|s| (s.name.as_str(), s.change)).collect();
    syms.sort_by_key(|s| s.0);
    assert_eq!(
        syms,
        [
            ("extra", SymbolChange::Added),
            ("fmt", SymbolChange::Removed),
            ("fmt2", SymbolChange::Added),
            ("helper", SymbolChange::Modified),
        ]
    );
    assert!(p.changed_symbols.iter().all(|s| !s.evidence.is_empty()));

    let down: Vec<(&str, u32, Confidence)> =
        p.downstream_consumers.iter().map(|d| (d.name.as_str(), d.distance, d.confidence)).collect();
    assert_eq!(
        down,
        [
            ("alpha/src/lib.rs", 1, Confidence::High),
            ("alpha/src/store.rs", 1, Confidence::High),
            ("py/pkg/core.py", 1, Confidence::High),
            ("alpha/tests/it.rs", 2, Confidence::Medium),
            ("beta/src/main.rs", 2, Confidence::Medium),
            ("py/app.py", 2, Confidence::Medium),
            ("py/tests/test_core.py", 2, Confidence::Medium),
        ]
    );
    // Two hops means two import edges of evidence, ending at the change.
    let main = &p.downstream_consumers[4];
    assert_eq!(main.evidence.len(), 2);
    assert!(main.evidence[1].detail.ends_with("alpha/src/util/mod.rs"), "{:?}", main.evidence);

    let beta = p.affected_modules.iter().find(|m| m.name == "beta").unwrap();
    assert_eq!(beta.distance, 2);

    let targets: Vec<&str> = p.required_validation.iter().map(|v| v.target.as_str()).collect();
    assert_eq!(targets, ["alpha/tests/it.rs", "py/tests/test_core.py"]);

    let related: Vec<(u64, Confidence)> = p.related_changes.iter().map(|r| (r.number, r.confidence)).collect();
    assert_eq!(related, [(7, Confidence::High), (9, Confidence::Medium)]);

    assert!(p.completed_validation.is_empty() && p.constraints.is_empty());
    assert_eq!(codes(&p), ["unanalysed-files", "ci-not-ingested", "constraints-not-modelled"]);

    let md = render_markdown(&p);
    assert!(md.contains("### Changed symbols") && md.contains("`helper` fn modified"), "{md}");
    let json = serde_json::to_value(&p).unwrap();
    assert_eq!(json["schema"], "rivet.change-passport/1");
}

#[test]
fn deletions_build_files_and_untested_code() {
    let t = TestRepo::new("passport-del");
    let base = t.commit(BASE, "base");
    t.commit(
        &[
            ("alpha/Cargo.toml", "[package]\nname = \"alpha\"\nversion = \"0.2.0\"\n"),
            ("web/src/a.ts", "export const a = 2;\n"),
        ],
        "bump",
    );
    let head = t.remove("alpha/src/util/mod.rs", "delete util");
    let p = passport(&t, &base, &head, &[]);

    // Dependents of the deleted file come from the base graph.
    let down: Vec<(&str, u32)> = p.downstream_consumers.iter().map(|d| (d.name.as_str(), d.distance)).collect();
    assert_eq!(
        down,
        [("alpha/src/lib.rs", 1), ("alpha/src/store.rs", 1), ("alpha/tests/it.rs", 2), ("beta/src/main.rs", 2)]
    );
    assert_eq!(p.required_validation[0].target, "full test suite");
    assert!(p.required_validation[0].reason.contains("alpha/Cargo.toml"));
    let no_test = p.unknowns.iter().find(|u| u.code == "no-test-found").unwrap();
    let text = render_markdown(&p); // the merge tool looks for this line
    let (_, gaps) = text.split_once("### What Rivet could not determine\n\n").unwrap();
    assert!(gaps.lines().any(|l| l.starts_with("- No test file imports these changed files")), "{gaps}");
    assert!(no_test.summary.contains("web/src/a.ts"), "{}", no_test.summary);
    let removed = p.changed_symbols.iter().find(|s| s.name == "helper").unwrap();
    assert_eq!(removed.change, SymbolChange::Removed);
}

#[test]
fn same_named_symbols_are_reported_once() {
    let t = TestRepo::new("passport-same-name");
    let class = |v: &str| {
        format!(
            "class C:\n    @property\n    def x(self):\n        return self._x\n\n    @x.setter\n    def x(self, v):\n        self._x = {v}\n"
        )
    };
    let base = t.commit(&[("pyproject.toml", "[project]\nname = \"pkg\"\n"), ("pkg/c.py", &class("v"))], "base");
    let head = t.commit(&[("pkg/c.py", &class("v * 2")), ("pkg/d.py", &class("v"))], "edit and add");
    let p = passport(&t, &base, &head, &[]);
    let mut syms: Vec<(&str, &str, SymbolChange)> =
        p.changed_symbols.iter().map(|s| (s.path.as_str(), s.name.as_str(), s.change)).collect();
    syms.sort_by_key(|s| (s.0, s.1));
    assert_eq!(
        syms,
        [
            ("pkg/c.py", "C", SymbolChange::Modified),
            ("pkg/c.py", "C.x", SymbolChange::Modified),
            ("pkg/d.py", "C", SymbolChange::Added),
            ("pkg/d.py", "C.x", SymbolChange::Added),
        ]
    );
    // The setter's lines are the evidence, not the getter's.
    let modified = p.changed_symbols.iter().find(|s| s.name == "C.x" && s.change == SymbolChange::Modified).unwrap();
    assert!(modified.evidence[0].detail.contains("lines 6-8"), "{:?}", modified.evidence);
    assert_eq!(p.stats.totals.files_changed, 2);
    assert_eq!(p.stats.totals.symbols_changed, 4);
}

#[test]
fn collisions_between_open_changes_that_share_no_file() {
    use rivet_core::finding::Evidence;
    use rivet_core::passport::ChangedSymbol;
    let t = TestRepo::new("collide");
    let base = t.commit(BASE, "base");
    // This change edits `open`, which beta/src/main.rs uses.
    let head = t.commit(
        &[("alpha/src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n    helper();\n}\n")],
        "edit open",
    );
    let removes_helper = ChangedSymbol {
        path: "alpha/src/util/mod.rs".into(),
        name: "helper".into(),
        kind: "fn".into(),
        change: SymbolChange::Removed,
        confidence: Confidence::Certain,
        evidence: vec![],
    };
    let open = [
        // Edits beta/src/main.rs, which imports the `open` this change edits.
        OpenChange {
            number: 20,
            title: "Beta main".into(),
            paths: vec!["beta/src/main.rs".into()],
            modules: vec!["beta".into()],
            ..Default::default()
        },
        // Removes `helper`, which this change's file imports.
        OpenChange {
            number: 21,
            title: "Drop helper".into(),
            paths: vec!["alpha/src/util/mod.rs".into()],
            modules: vec!["alpha".into()],
            symbols: vec![removes_helper],
        },
        // Unrelated.
        OpenChange { number: 22, title: "Python".into(), paths: vec!["py/app.py".into()], ..Default::default() },
    ];
    let p = passport(&t, &base, &head, &open);
    let got: Vec<(u64, Confidence)> = p.collisions.iter().map(|c| (c.number, c.confidence)).collect();
    assert_eq!(got, [(21, Confidence::High), (20, Confidence::Medium)], "{:#?}", p.collisions);
    assert!(
        p.collisions[0].summary.contains("#21 removes `helper` in `alpha/src/util/mod.rs`"),
        "{}",
        p.collisions[0].summary
    );
    assert!(p.collisions[1].summary.contains("`beta/src/main.rs` (changed in #20)"), "{}", p.collisions[1].summary);
    let e: &Evidence = &p.collisions[0].evidence[0];
    assert_eq!(e.path.as_deref(), Some("alpha/src/store.rs"));
    // Read by the handbook's merge tool: INTERFACES.md promises this form.
    let text = render_markdown(&p);
    let (_, rows) = text.split_once("### Possible collisions with open changes\n\n").unwrap();
    let rows: Vec<&str> = rows.lines().take_while(|l| !l.is_empty()).collect();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].starts_with("- #21 Drop helper: ") && rows[1].starts_with("- #20 Beta main: "), "{rows:?}");
}

#[test]
fn collisions_skip_added_symbols_this_change_itself_and_shared_files() {
    use rivet_core::passport::ChangedSymbol;
    let t = TestRepo::new("collide-guards");
    let base = t.commit(BASE, "base");
    // This change edits only alpha/src/store.rs; nothing imports it but
    // beta/src/main.rs and alpha/tests/it.rs, which no open change touches.
    let head = t.commit(
        &[("alpha/src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n    helper();\n}\n")],
        "edit open",
    );
    let sym = |path: &str, change| ChangedSymbol {
        path: path.into(),
        name: "helper".into(),
        kind: "fn".into(),
        change,
        confidence: Confidence::Certain,
        evidence: vec![],
    };
    let open = [
        // Adds a symbol in a file this change imports: nothing it uses changed.
        OpenChange {
            number: 30,
            title: "Add a helper".into(),
            paths: vec!["alpha/src/util/mod.rs".into()],
            symbols: vec![sym("alpha/src/util/mod.rs", SymbolChange::Added)],
            ..Default::default()
        },
        // This change itself, as stored from an earlier head: never a collision.
        OpenChange {
            number: 5,
            title: "Itself".into(),
            paths: vec!["alpha/src/util/mod.rs".into()],
            symbols: vec![sym("alpha/src/util/mod.rs", SymbolChange::Removed)],
            ..Default::default()
        },
        // Changes a symbol in the same file this change edits: that is a
        // shared file (related changes), not a collision.
        OpenChange {
            number: 31,
            title: "Same file".into(),
            paths: vec!["alpha/src/store.rs".into()],
            symbols: vec![sym("alpha/src/store.rs", SymbolChange::Removed)],
            ..Default::default()
        },
    ];
    let p = passport(&t, &base, &head, &open);
    assert!(p.collisions.is_empty(), "{:#?}", p.collisions);
}

// Review of #33 (R33): guards for both directions, deletions and folding.

fn edited_open() -> &'static [(&'static str, &'static str)] {
    &[("alpha/src/store.rs", "use crate::util::helper;\n\npub fn open() {\n    helper();\n    helper();\n}\n")]
}

fn changed(path: &str, name: &str, change: SymbolChange) -> rivet_core::passport::ChangedSymbol {
    rivet_core::passport::ChangedSymbol {
        path: path.into(),
        name: name.into(),
        kind: "fn".into(),
        change,
        confidence: Confidence::Certain,
        evidence: vec![],
    }
}

#[test]
fn review_r33_deleting_a_file_another_open_change_imports_is_a_collision() {
    // R33-1: this change deletes alpha/src/util/mod.rs; #40 edits store.rs,
    // which imports it. The file is gone from the head graph.
    let t = TestRepo::new("r33-delete");
    let base = t.commit(BASE, "base");
    let head = t.remove("alpha/src/util/mod.rs", "drop util");
    let open = [OpenChange {
        number: 40,
        title: "Store".into(),
        paths: vec!["alpha/src/store.rs".into()],
        ..Default::default()
    }];
    let p = passport(&t, &base, &head, &open);
    assert!(p.changed_symbols.iter().any(|s| s.name == "helper" && s.change == SymbolChange::Removed));
    let got: Vec<(u64, Confidence)> = p.collisions.iter().map(|c| (c.number, c.confidence)).collect();
    assert_eq!(got, [(40, Confidence::High)], "{:#?}", p.collisions);
}

#[test]
fn review_r33_a_symbol_in_a_file_both_changes_edit_is_left_to_related_changes() {
    // R33-3/4: store.rs (changed here) imports util/mod.rs, and both
    // changes edit util/mod.rs. Neither direction lists it.
    let t = TestRepo::new("r33-shared");
    let base = t.commit(BASE, "base");
    let mut files = edited_open().to_vec();
    files.push(("alpha/src/util/mod.rs", "pub fn helper() {\n    let _ = 1;\n}\n"));
    let head = t.commit(&files, "edit both");
    // Their symbol, in a file this change also edits.
    let theirs = [OpenChange {
        number: 50,
        title: "Util".into(),
        paths: vec!["alpha/src/util/mod.rs".into()],
        symbols: vec![changed("alpha/src/util/mod.rs", "helper", SymbolChange::Removed)],
        ..Default::default()
    }];
    let p = passport(&t, &base, &head, &theirs);
    assert!(p.collisions.is_empty(), "their symbol: {:#?}", p.collisions);
    // This change's symbol, in a file they also edit.
    let head2 = {
        let t2 = TestRepo::new("r33-shared-2");
        let b = t2.commit(BASE, "base");
        let h = t2.commit(&[("alpha/src/util/mod.rs", "pub fn helper() {\n    let _ = 1;\n}\n")], "edit helper");
        let mine = [OpenChange {
            number: 51,
            title: "Store and util".into(),
            paths: vec!["alpha/src/store.rs".into(), "alpha/src/util/mod.rs".into()],
            ..Default::default()
        }];
        passport(&t2, &b, &h, &mine)
    };
    assert!(head2.collisions.is_empty(), "my symbol: {:#?}", head2.collisions);
}

#[test]
fn review_r33_a_symbol_this_change_only_adds_clashes_with_nothing() {
    // R33-4: direction two skips added symbols.
    let t = TestRepo::new("r33-added");
    let base = t.commit(BASE, "base");
    let head = t.commit(&[("alpha/src/util/mod.rs", "pub fn helper() {\n}\n\npub fn extra() {\n}\n")], "add extra");
    let open = [OpenChange {
        number: 52,
        title: "Store".into(),
        paths: vec!["alpha/src/store.rs".into()],
        ..Default::default()
    }];
    let p = passport(&t, &base, &head, &open);
    assert!(p.changed_symbols.iter().any(|s| s.name == "extra" && s.change == SymbolChange::Added));
    assert!(p.collisions.is_empty(), "{:#?}", p.collisions);
}

#[test]
fn review_r33_many_clashes_fold_into_one_entry_and_the_list_is_capped() {
    // R33-5: seven symbols (each listed twice) in one change make one
    // entry with "and 6 more" and five pieces of evidence.
    let t = TestRepo::new("r33-many");
    let base = t.commit(BASE, "base");
    let head = t.commit(edited_open(), "edit open");
    let syms: Vec<_> =
        (0..14).map(|i| changed("alpha/src/util/mod.rs", &format!("f{}", i % 7), SymbolChange::Modified)).collect();
    let open = [OpenChange {
        number: 53,
        title: "Many".into(),
        paths: vec!["alpha/src/util/mod.rs".into()],
        symbols: syms,
        ..Default::default()
    }];
    let p = passport(&t, &base, &head, &open);
    assert_eq!(p.collisions.len(), 1, "{:#?}", p.collisions);
    assert!(p.collisions[0].summary.ends_with(", and 6 more"), "{}", p.collisions[0].summary);
    assert_eq!(p.collisions[0].evidence.len(), 5);

    // Three clashing changes, two allowed: the rest is counted as unknown.
    let one = |n: u64| OpenChange {
        number: n,
        title: "x".into(),
        paths: vec!["alpha/src/util/mod.rs".into()],
        symbols: vec![changed("alpha/src/util/mod.rs", "helper", SymbolChange::Modified)],
        ..Default::default()
    };
    let many: Vec<_> = (100..103).map(one).collect();
    let repo = GitRepo::new(t.path());
    let cache = MemoryCache::default();
    let (bg, _) = index_commit(&repo, &base, &cache, &IndexOptions::default()).unwrap();
    let (hg, _) = index_commit(&repo, &head, &cache, &IndexOptions::default()).unwrap();
    let diff = repo.diff(&base, &head).unwrap();
    let key = RepoKey::parse("github:roma/fixture").unwrap();
    let input = PassportInput {
        repo: &key,
        number: Some(5),
        base: &bg,
        head: &hg,
        diff: &diff,
        open_changes: &many,
        stats: Default::default(),
    };
    let p = compute(&input, &PassportOptions { max_depth: 3, max_items: 2 });
    assert_eq!(p.collisions.iter().map(|c| c.number).collect::<Vec<_>>(), [100, 101]);
    let cut = p.unknowns.iter().find(|u| u.code == "list-truncated").expect("the cut is said");
    assert!(cut.summary.contains("1 of 3 possible collisions"), "{}", cut.summary);
}

#[test]
fn review_r33_a_collision_title_is_escaped_in_markdown() {
    // R33-5: titles come from pull requests anyone can open.
    let t = TestRepo::new("r33-md");
    let base = t.commit(BASE, "base");
    let head = t.commit(edited_open(), "edit open");
    let open = [OpenChange {
        number: 54,
        title: "<img src=x> [click](http://e.example)".into(),
        paths: vec!["alpha/src/util/mod.rs".into()],
        symbols: vec![changed("alpha/src/util/mod.rs", "helper", SymbolChange::Removed)],
        ..Default::default()
    }];
    let m = render_markdown(&passport(&t, &base, &head, &open));
    assert!(m.contains("&lt;img src=x&gt;"), "{m}");
    assert!(!m.contains("[click](http"), "{m}");
}
