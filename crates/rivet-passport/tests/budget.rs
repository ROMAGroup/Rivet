//! A passport over a change larger than Rivet keeps: it stays small, and
//! says what was not read instead of leaving it out.

use rivet_core::cache::MemoryCache;
use rivet_core::passport::{ChangeKind, ChangePassport, ChangedSymbol, SymbolChange};
use rivet_core::repo::RepoKey;
use rivet_index::git::{GitRepo, testrepo::TestRepo};
use rivet_index::{Comparison, IndexOptions, compare};
use rivet_passport::{OpenChange, PassportInput, PassportOptions, compute, render_markdown};

fn passport(t: &TestRepo, base: &str, head: &str, index: &IndexOptions, open: &[OpenChange]) -> ChangePassport {
    let Comparison { base, head, diff, .. } =
        compare(&GitRepo::new(t.path()), base, head, &MemoryCache::default(), index).unwrap();
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let input = PassportInput {
        repo: &repo,
        number: Some(5),
        base: &base,
        head: &head,
        diff: &diff,
        open_changes: open,
        stats: Default::default(),
    };
    compute(&input, &PassportOptions { max_items: 20, ..Default::default() })
}

fn borrowed(files: &[(String, String)]) -> Vec<(&str, &str)> {
    files.iter().map(|(p, s)| (p.as_str(), s.as_str())).collect()
}

fn summary<'p>(p: &'p ChangePassport, code: &str) -> &'p str {
    &p.unknowns.iter().find(|u| u.code == code).unwrap_or_else(|| panic!("no {code}: {:?}", p.unknowns)).summary
}

#[test]
fn a_symbol_is_not_called_new_when_the_base_side_was_not_read() {
    let t = TestRepo::new("pb-side");
    let big = format!("fn a() {{}}\nfn b() {{}}\n// {}\n", "x".repeat(100));
    let small = "fn a() {}\nfn b() { 1; }\n";
    let base = t.commit(&[("a.rs", &big)], "base");
    let head = t.commit(&[("a.rs", small)], "head");
    let opts = IndexOptions { max_file_bytes: 60, ..Default::default() };
    // Both ways round: nothing is new, nothing is gone, it is unknown.
    for (from, to) in [(&base, &head), (&head, &base)] {
        let p = passport(&t, from, to, &opts, &[]);
        assert!(p.changed_symbols.is_empty(), "{:?}", p.changed_symbols);
        assert!(summary(&p, "file-not-analysed").starts_with("a.rs was not analysed"));
    }
    let p = passport(&t, &base, &head, &IndexOptions::default(), &[]);
    assert_eq!(p.changed_symbols.len(), 1);
}

#[test]
fn an_unread_dependent_is_reported_as_unknown_not_as_none() {
    let t = TestRepo::new("pb-dependent");
    let user = format!("import './lib';\n// {}\n", "x".repeat(200));
    let base = t.commit(&[("lib.ts", "export const a = 1;\n"), ("user.ts", &user)], "base");
    let head = t.commit(&[("lib.ts", "export const a = 2;\n")], "head");
    let p = passport(&t, &base, &head, &IndexOptions::default(), &[]);
    assert_eq!(p.downstream_consumers.len(), 1);
    assert!(p.unknowns.iter().all(|u| u.code != "graph-incomplete"));
    let p = passport(&t, &base, &head, &IndexOptions { max_file_bytes: 100, ..Default::default() }, &[]);
    assert!(p.downstream_consumers.is_empty());
    // First, because a check run shows only the first few.
    assert_eq!(p.unknowns[0].code, "graph-incomplete");
    assert!(p.unknowns[0].summary.contains("1 unchanged file(s) were not analysed"), "{}", p.unknowns[0].summary);
    assert_eq!(p.unknowns[0].evidence[0].path.as_deref(), Some("user.ts"));
    assert!(summary(&p, "no-test-found").ends_with("and not every file was read."));
    assert!(render_markdown(&p).contains("these counts are minimums"));
}

#[test]
fn a_file_whose_edits_were_not_read_is_reported() {
    let t = TestRepo::new("pb-edits");
    let many = |x: &str| format!("a\n{x}\n").repeat(rivet_index::diff::MAX_HUNKS + 1);
    let base = t.commit(&[("notes.txt", &many("b"))], "base");
    let head = t.commit(&[("notes.txt", &many("c"))], "head");
    let p = passport(&t, &base, &head, &IndexOptions::default(), &[]);
    assert!(summary(&p, "file-not-analysed").contains("separate edits"));
}

/// Every list a change can fill, filled past its limit: a change twice the
/// size gives a passport of the same size, with the totals still counted.
#[test]
fn a_passport_does_not_grow_with_the_change() {
    let sizes = [30, 60].map(|n: usize| {
        let t = TestRepo::new("pb-size");
        let base = t.commit(&[("lib/x.ts", "export const a = 1;\n")], "base");
        let mut files: Vec<(String, String)> = vec![("lib/x.ts".into(), "export const a = 2;\n".into())];
        for i in 100..100 + n {
            files.push((format!("m{i}/a.ts"), "import '../lib/x';\nimport './gone';\nrequire(x);\n".into()));
            files.push((format!("m{i}/a.test.ts"), "import './a';\nconst b = 1;\n".into()));
            files.push((format!("m{i}/package.json"), format!("{{\"name\":\"m{i}\"}}")));
            files.push((format!("m{i}/b.py"), "x".repeat(2000)));
            files.push((format!("m{i}/c.yaml"), "a: 1\n".into()));
        }
        let mid = t.commit(&borrowed(&files), "many");
        // Added over `base`; then, over `mid`, only the file all of them use.
        let after = t.commit(&[("lib/x.ts", "export const a = 3;\n")], "one");
        let opts = IndexOptions { max_file_bytes: 1000, ..Default::default() };
        let (all, one) = (passport(&t, &base, &mid, &opts, &[]), passport(&t, &mid, &after, &opts, &[]));
        assert_eq!(all.stats.totals.files_changed as usize, 1 + 5 * n);
        assert_eq!(all.stats.totals.symbols_changed as usize, 1 + n);
        assert_eq!(one.stats.totals.downstream_consumers as usize, 2 * n);
        assert_eq!(one.stats.totals.validation_targets as usize, n);
        for p in [&all, &one] {
            assert!(p.affected_modules.len() <= 20 && p.required_validation.len() <= 20);
            assert!(p.unknowns.iter().all(|u| u.evidence.len() <= 20 || u.code == "no-test-found"), "{:?}", p.unknowns);
        }
        assert_eq!(all.unknowns.iter().filter(|u| u.code == "file-not-analysed").count(), 21);
        // The merge tool reads this one from the check run, which shows 15.
        assert!(render_markdown(&all).contains("\n- No test file imports"));
        assert!(summary(&all, "list-truncated").contains(&format!("{} of {} affected modules", n + 1 - 20, n + 1)));
        [all, one].map(|mut p| {
            // Grows with the change, up to a limit of its own.
            p.unknowns.retain(|u| u.code != "no-test-found");
            serde_json::to_string(&p).unwrap().len()
        })
    });
    for k in 0..2 {
        assert!(sizes[1][k].abs_diff(sizes[0][k]) < 100, "{sizes:?}");
    }
}

/// Symbols times importers: counted, not written out.
#[test]
fn a_collision_counts_every_use_and_describes_a_few() {
    let t = TestRepo::new("pb-collide");
    let lib: String = (0..50).map(|i| format!("export const s{i} = 1;\n")).collect();
    let mut files = vec![("lib.ts".to_string(), lib)];
    files.extend((0..30).map(|i| (format!("u{i}.ts"), "import './lib';\n".to_string())));
    let base = t.commit(&borrowed(&files), "base");
    files.iter_mut().skip(1).for_each(|(_, s)| s.push_str("const x = 1;\n"));
    let head = t.commit(&borrowed(&files), "head");
    let symbols = (0..50).map(|i| ChangedSymbol {
        path: "lib.ts".into(),
        name: format!("s{i}"),
        kind: "const".into(),
        change: if i == 7 { SymbolChange::Removed } else { SymbolChange::Modified },
        confidence: rivet_core::finding::Confidence::High,
        evidence: vec![],
    });
    let open = [OpenChange {
        number: 7,
        title: "lib".into(),
        paths: vec!["lib.ts".into()],
        modules: vec![],
        symbols: symbols.collect(),
    }];
    let p = passport(&t, &base, &head, &IndexOptions::default(), &open);
    assert!(p.changed_files.iter().all(|f| f.kind == ChangeKind::Modified));
    let c = &p.collisions[0];
    assert!(c.summary.starts_with("#7 removes `s7` in `lib.ts`, which `u0.ts`"), "{}", c.summary);
    assert!(c.summary.ends_with(", and 1499 more"), "{}", c.summary);
    assert_eq!(c.evidence.len(), 5);
}
