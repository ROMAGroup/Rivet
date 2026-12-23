//! Every text a pull request's author can choose (paths, symbol and module
//! names, titles, CI check names) goes into a check run other people read.
//! None of it may become markup there, whichever section shows it.

use rivet_core::finding::{Confidence, Evidence, EvidenceKind};
use rivet_core::passport::{
    ChangePassport, ChangedSymbol, Collision, ImpactItem, PASSPORT_SCHEMA, PassportStats, RelatedChange, SymbolChange,
    Unknown, ValidationItem,
};
use rivet_core::repo::RepoKey;
use rivet_passport::render_markdown;

/// Ends a code span, opens a tag and a link, and starts a heading.
const HOSTILE: &str = "a`b <img src=x> [x](https://studio.example)\n# heading\r# heading";

fn empty() -> ChangePassport {
    ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: RepoKey::parse("github:roma/fixture").unwrap(),
        number: Some(1),
        base_sha: "a".repeat(40),
        head_sha: "b".repeat(40),
        changed_files: vec![],
        changed_symbols: vec![],
        affected_modules: vec![],
        downstream_consumers: vec![],
        related_changes: vec![],
        constraints: vec![],
        required_validation: vec![],
        completed_validation: vec![],
        ci_risk: vec![],
        ci_failures: vec![],
        collisions: vec![],
        unknowns: vec![],
        stats: PassportStats::default(),
    }
}

fn symbol(name: &str, path: &str) -> ChangedSymbol {
    ChangedSymbol {
        path: path.into(),
        name: name.into(),
        kind: "fn".into(),
        change: SymbolChange::Added,
        confidence: Confidence::High,
        evidence: vec![],
    }
}

fn impact(name: &str, detail: &str) -> ImpactItem {
    let evidence = vec![Evidence::note(EvidenceKind::ImportEdge, detail)];
    ImpactItem { name: name.into(), distance: 1, confidence: Confidence::High, evidence }
}

fn check(target: &str, reason: &str) -> ValidationItem {
    ValidationItem { target: target.into(), reason: reason.into(), confidence: Confidence::High, evidence: vec![] }
}

fn related(title: &str, paths: &[&str], modules: &[&str]) -> RelatedChange {
    let own = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    RelatedChange {
        number: 7,
        title: title.into(),
        shared_paths: own(paths),
        shared_modules: own(modules),
        confidence: Confidence::High,
    }
}

fn collision(title: &str, summary: &str) -> Collision {
    Collision {
        number: 7,
        title: title.into(),
        summary: summary.into(),
        confidence: Confidence::High,
        evidence: vec![],
    }
}

/// `line` without its code spans, where text is shown as it is.
fn outside_code(line: &str) -> String {
    line.replace("\\`", "").split('`').step_by(2).collect()
}

#[test]
fn text_from_a_pull_request_is_never_markup_in_any_section() {
    type Fill = fn(&mut ChangePassport, &str);
    let fields: [(&str, Fill); 18] = [
        ("module name", |p, t| p.affected_modules.push(impact(t, ""))),
        ("symbol name", |p, t| p.changed_symbols.push(symbol(t, "a.rs"))),
        ("symbol path", |p, t| p.changed_symbols.push(symbol("f", t))),
        ("consumer name", |p, t| p.downstream_consumers.push(impact(t, "imports it"))),
        ("consumer evidence", |p, t| p.downstream_consumers.push(impact("a.rs", t))),
        ("test target", |p, t| p.required_validation.push(check(t, "reaches it"))),
        ("test reason", |p, t| p.required_validation.push(check("a.rs", t))),
        ("CI result name", |p, t| p.completed_validation.push(check(t, "failed"))),
        ("CI result reason", |p, t| p.completed_validation.push(check("test", t))),
        ("CI failure name", |p, t| p.ci_failures.push(check(t, "flaky"))),
        ("CI failure reason", |p, t| p.ci_failures.push(check("test", t))),
        ("CI risk name", |p, t| p.ci_risk.push(check(t, "failed before"))),
        ("CI risk reason", |p, t| p.ci_risk.push(check("test", t))),
        ("collision title", |p, t| p.collisions.push(collision(t, "both change f"))),
        ("collision summary", |p, t| p.collisions.push(collision("title", t))),
        ("related title", |p, t| p.related_changes.push(related(t, &["a.rs"], &[]))),
        ("related path", |p, t| p.related_changes.push(related("title", &[t], &[]))),
        ("related module", |p, t| p.related_changes.push(related("title", &[], &[t]))),
    ];
    let unknown: Fill = |p, t| p.unknowns.push(Unknown { code: "x".into(), summary: t.into(), evidence: vec![] });
    for (what, fill) in fields.into_iter().chain([("unknown", unknown)]) {
        let render = |text: &str| {
            let mut p = empty();
            fill(&mut p, text);
            render_markdown(&p)
        };
        let out = render(HOSTILE);
        assert!(out.contains("studio.example"), "{what} is not shown, so this checks nothing: {out}");
        assert_eq!(out.lines().count(), render("plain").lines().count(), "{what} broke out of its line: {out}");
        assert!(!out.contains('\r'), "{what}: a lone carriage return also ends a Markdown line");
        for line in out.lines() {
            let shown = outside_code(line);
            assert!(!shown.contains("<img") && !shown.contains("[x]("), "{what} became markup: {line}");
        }
    }
}
