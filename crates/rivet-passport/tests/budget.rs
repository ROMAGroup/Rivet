//! A passport over a change larger than Rivet keeps: it stays small, and
//! says what was not read instead of leaving it out.

use rivet_core::cache::MemoryCache;
use rivet_core::passport::{ChangeKind, ChangePassport, ChangedSymbol, SymbolChange};
use rivet_core::repo::RepoKey;
use rivet_index::git::{GitRepo, LIST_CUT, testrepo::TestRepo};
use rivet_index::{Comparison, IndexOptions, compare, index_commit};
use rivet_passport::{OpenChange, PassportInput, PassportOptions, compute, counts_are_minimum, render_markdown};

fn passport(t: &TestRepo, base: &str, head: &str, index: &IndexOptions, open: &[OpenChange]) -> ChangePassport {
    let c = compare(&GitRepo::new(t.path()), base, head, &MemoryCache::default(), index).unwrap();
    passport_of(&c, open)
}

fn passport_of(Comparison { base, head, diff, .. }: &Comparison, open: &[OpenChange]) -> ChangePassport {
    let repo = RepoKey::parse("github:roma/fixture").unwrap();
    let input =
        PassportInput { repo: &repo, number: Some(5), base, head, diff, open_changes: open, stats: Default::default() };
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

/// Something left out of either commit is enough to say so, also when every
/// file that is listed was read, and when no change is listed at all.
#[test]
fn a_part_left_out_of_either_side_is_reported() {
    let t = TestRepo::new("pb-gap");
    let user = format!("import './lib';\n// {}\n", "x".repeat(200));
    let base = t.commit(&[("lib.ts", "export const a = 1;\n"), ("user.ts", &user)], "base");
    let head = t.commit(&[("lib.ts", "export const a = 2;\n")], "head");
    let (repo, cache) = (GitRepo::new(t.path()), MemoryCache::default());
    let whole = || compare(&repo, &base, &head, &cache, &IndexOptions::default()).unwrap();
    assert!(!counts_are_minimum(&passport_of(&whole(), &[])));
    let mut cases = [whole(), whole(), whole(), whole()];
    cases[0].head.left_out.push("the end is missing".into());
    cases[1].base.left_out.push("the end is missing".into());
    cases[2].head.left_out.push("the end is missing".into());
    cases[2].diff.clear();
    let small = IndexOptions { max_file_bytes: 100, ..Default::default() };
    cases[3].base = index_commit(&repo, &base, &cache, &small).unwrap().0;
    for (i, c) in cases.iter().enumerate() {
        let p = passport_of(c, &[]);
        assert!(counts_are_minimum(&p), "case {i}");
        let want = if i == 3 { "1 unchanged file(s) were not analysed" } else { "the end is missing" };
        assert!(summary(&p, "graph-incomplete").contains(want), "case {i}: {:?}", p.unknowns);
    }
}

/// A changed file that one side's list of files ends before is unknown
/// there. Its symbols are not gone, and not new.
#[test]
fn a_changed_file_missing_from_a_cut_list_is_unread() {
    let t = TestRepo::new("pb-cut");
    let without = t.commit(&[("a.rs", "fn a() {}\n")], "without");
    let base = t.commit(&[("z.rs", "fn z() {}\n")], "base");
    let head = t.commit(&[("z.rs", "fn z() { 1; }\n")], "head");
    let (repo, cache) = (GitRepo::new(t.path()), MemoryCache::default());
    let opts = IndexOptions::default();
    for on_head in [true, false] {
        let mut c = compare(&repo, &base, &head, &cache, &opts).unwrap();
        let mut cut = index_commit(&repo, &without, &cache, &opts).unwrap().0;
        cut.left_out.push(LIST_CUT.into());
        *(if on_head { &mut c.head } else { &mut c.base }) = cut;
        let p = passport_of(&c, &[]);
        assert!(p.changed_symbols.is_empty(), "{:?}", p.changed_symbols);
        assert!(summary(&p, "file-not-analysed").starts_with("z.rs was not analysed (the list of files was too long"));
    }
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

/// Only a file the cut list doesn't hold is unknown: the ones it holds, and
/// a side the file was never on, are read as usual.
#[test]
fn a_cut_list_leaves_the_changed_files_it_holds_readable() {
    let t = TestRepo::new("pb-held");
    let base = t.commit(&[("a.rs", "fn a() {}\n"), ("old.rs", "fn old() {}\n")], "base");
    t.git(&["rm", "-q", "old.rs"]);
    let head = t.commit(&[("a.rs", "fn a() { 1; }\n"), ("new.rs", "fn new() {}\n")], "head");
    let mut c =
        compare(&GitRepo::new(t.path()), &base, &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    c.base.left_out.push(LIST_CUT.into());
    c.head.left_out.push(LIST_CUT.into());
    let p = passport_of(&c, &[]);
    assert_eq!(p.changed_symbols.len(), 3, "{:?}", p.unknowns);
}

/// A large change can push unchanged files out of what is read at head only.
#[test]
fn a_file_unread_at_head_only_makes_the_counts_minimums() {
    let t = TestRepo::new("pb-head-only");
    let base = t.commit(&[("lib.ts", "export const a = 1;\n"), ("z.ts", "import './lib';\n")], "base");
    let head = t.commit(&[("lib.ts", &"export const a = 2;\n".repeat(10))], "head");
    let p = passport(&t, &base, &head, &IndexOptions { max_source_bytes: 205, ..Default::default() }, &[]);
    assert!(counts_are_minimum(&p), "{:?}", p.unknowns);
}

/// A symlink is never in the graph, so its absence says nothing.
#[cfg(unix)]
#[test]
fn a_file_replaced_by_a_symlink_is_gone_when_only_names_were_cut() {
    let t = TestRepo::new("pb-link");
    let base = t.commit(&[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")], "base");
    std::fs::remove_file(t.path().join("a.rs")).unwrap();
    std::os::unix::fs::symlink("b.rs", t.path().join("a.rs")).unwrap();
    let head = t.commit(&[], "head");
    let mut c =
        compare(&GitRepo::new(t.path()), &base, &head, &MemoryCache::default(), &IndexOptions::default()).unwrap();
    c.head.left_out.push("some Python files are known by fewer names than they can be imported by".into());
    let p = passport_of(&c, &[]);
    assert_eq!(p.changed_symbols.len(), 1, "{:?}", p.unknowns);
}
