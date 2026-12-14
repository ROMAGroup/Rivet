//! The Change Passport: what a change request touches, what depends on it,
//! what should be validated, and what Rivet could not determine.
//!
//! Every item carries a confidence and the evidence it rests on. Anything
//! Rivet does not model yet is listed under `unknowns` instead of being
//! left out silently.

mod markdown;

pub use markdown::render_markdown;

use rivet_core::finding::{Confidence, Evidence, EvidenceKind};
use rivet_core::passport::*;
use rivet_core::repo::RepoKey;
use rivet_index::diff::{FileDiff, Hunk};
use rivet_index::graph::{ChangeGraph, Reach};
use rivet_index::lang::is_build_file;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Another open change request, as recorded by its latest passport.
#[derive(Debug, Clone)]
pub struct OpenChange {
    /// Its number.
    pub number: u64,
    /// Its title.
    pub title: String,
    /// Paths it changes.
    pub paths: Vec<String>,
    /// Modules it changes.
    pub modules: Vec<String>,
}

/// Everything a passport is computed from.
#[derive(Debug)]
pub struct PassportInput<'a> {
    /// Repository.
    pub repo: &'a RepoKey,
    /// Change request number, when there is one.
    pub number: Option<u64>,
    /// Graph of the base commit.
    pub base: &'a ChangeGraph,
    /// Graph of the head commit.
    pub head: &'a ChangeGraph,
    /// Diff from base to head.
    pub diff: &'a [FileDiff],
    /// Other open change requests in the same repository.
    pub open_changes: &'a [OpenChange],
    /// Indexing statistics to record.
    pub stats: PassportStats,
}

/// Limits.
#[derive(Debug, Clone)]
pub struct PassportOptions {
    /// Reverse-dependency hops followed from changed files.
    pub max_depth: u32,
    /// Most items kept per list; the rest is counted as an unknown.
    pub max_items: usize,
}

impl Default for PassportOptions {
    fn default() -> Self {
        PassportOptions { max_depth: 3, max_items: 200 }
    }
}

/// Confidence for something reached `distance` import hops away.
fn by_distance(distance: u32) -> Confidence {
    match distance {
        0 => Confidence::Certain,
        1 => Confidence::High,
        2 => Confidence::Medium,
        _ => Confidence::Low,
    }
}

/// Computes a passport.
pub fn compute(input: &PassportInput<'_>, opts: &PassportOptions) -> ChangePassport {
    let mut unknowns = Vec::new();
    let changed_files = changed_files(input);
    let changed_symbols = changed_symbols(input, &mut unknowns);

    // Reverse dependencies: from changed files at head, and from deleted
    // or renamed-away files at base (their dependents are now broken).
    let head_start: Vec<usize> =
        input.diff.iter().filter(|d| d.kind != ChangeKind::Deleted).filter_map(|d| input.head.file(&d.path)).collect();
    let base_start: Vec<usize> = input
        .diff
        .iter()
        .filter_map(|d| match d.kind {
            ChangeKind::Deleted => input.base.file(&d.path),
            ChangeKind::Renamed => d.old_path.as_deref().and_then(|p| input.base.file(p)),
            _ => None,
        })
        .collect();
    let (head_reach, head_cut) = input.head.dependents(&head_start, opts.max_depth);
    let (base_reach, base_cut) = input.base.dependents(&base_start, opts.max_depth);
    if head_cut || base_cut {
        unknowns.push(Unknown {
            code: "impact-depth-limit".into(),
            summary: format!(
                "Dependents more than {} imports away from the changed files were not followed.",
                opts.max_depth
            ),
            evidence: vec![],
        });
    }
    // path -> (distance, evidence chain), keeping the nearest.
    let mut reached: BTreeMap<String, (u32, Vec<Evidence>, bool)> = BTreeMap::new();
    for (g, reach) in [(input.head, &head_reach), (input.base, &base_reach)] {
        let by_file: HashMap<usize, Reach> = reach.iter().map(|r| (r.file, *r)).collect();
        for r in reach.iter() {
            let f = &g.files[r.file];
            let chain = evidence_chain(g, &by_file, r);
            let entry = reached.entry(f.path.clone()).or_insert((r.distance, chain.clone(), f.is_test));
            if r.distance < entry.0 {
                *entry = (r.distance, chain, f.is_test);
            }
        }
    }
    // Deleted files are not consumers of anything.
    let deleted: HashSet<&str> =
        input.diff.iter().filter(|d| d.kind == ChangeKind::Deleted).map(|d| d.path.as_str()).collect();

    let mut downstream: Vec<ImpactItem> = reached
        .iter()
        .filter(|(p, (d, _, _))| *d > 0 && !deleted.contains(p.as_str()))
        .map(|(p, (d, ev, _))| ImpactItem {
            name: p.clone(),
            distance: *d,
            confidence: by_distance(*d),
            evidence: ev.clone(),
        })
        .collect();
    downstream.sort_by(|a, b| a.distance.cmp(&b.distance).then(a.name.cmp(&b.name)));

    let affected_modules = affected_modules(input, &changed_files, &downstream);
    let required_validation =
        required_validation(input, &changed_files, &reached, &deleted, opts.max_depth, &mut unknowns);
    let related_changes = related_changes(input, &changed_files);

    graph_unknowns(input, &mut unknowns);
    unknowns.push(Unknown {
        code: "ci-not-ingested".into(),
        summary: "CI results are not read yet, so no validation is marked as completed.".into(),
        evidence: vec![],
    });
    unknowns.push(Unknown {
        code: "constraints-not-modelled".into(),
        summary: "Ownership, protected paths and policy rules are not read yet, so no constraints are listed.".into(),
        evidence: vec![],
    });

    let mut p = ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: input.repo.clone(),
        number: input.number,
        base_sha: input.base.commit.clone(),
        head_sha: input.head.commit.clone(),
        changed_files,
        changed_symbols,
        affected_modules,
        downstream_consumers: downstream,
        related_changes,
        constraints: vec![],
        required_validation,
        completed_validation: vec![],
        unknowns,
        stats: input.stats.clone(),
    };
    cap(&mut p, opts.max_items);
    p
}

/// Evidence for how `r` was reached: one import edge per hop, from `r`
/// back to a changed file.
fn evidence_chain(g: &ChangeGraph, by_file: &HashMap<usize, Reach>, r: &Reach) -> Vec<Evidence> {
    let mut out = Vec::new();
    let mut cur = Some(*r);
    while let Some(Reach { via: Some(edge), .. }) = cur {
        let e = g.edges[edge];
        let from = &g.files[e.from].path;
        let to = &g.files[e.to].path;
        out.push(Evidence::at(
            EvidenceKind::ImportEdge,
            from,
            Some(e.line),
            format!("{from} {} {to}", e.kind.describe()),
        ));
        cur = by_file.get(&e.to).copied();
    }
    out
}

fn changed_files(input: &PassportInput<'_>) -> Vec<ChangedFile> {
    input
        .diff
        .iter()
        .map(|d| {
            let g = if d.kind == ChangeKind::Deleted { input.base } else { input.head };
            let node = g.file(&d.path).map(|i| &g.files[i]);
            ChangedFile {
                path: d.path.clone(),
                old_path: d.old_path.clone(),
                kind: d.kind,
                language: node.and_then(|f| f.language).map(|l| l.as_str().to_string()),
                module: node.map(|f| g.modules[f.module].name.clone()).unwrap_or_else(|| "(unknown)".into()),
                is_test: node.is_some_and(|f| f.is_test),
                lines_added: d.added(),
                lines_removed: d.removed(),
            }
        })
        .collect()
}

/// True when a head-side hunk touches lines `start..=end`. A pure deletion
/// (`new_len == 0`) sits after line `new_start`, so it counts when that
/// point is strictly inside the span.
fn touches(h: &Hunk, start: u32, end: u32) -> bool {
    if h.new_len == 0 {
        return h.new_start >= start && h.new_start < end;
    }
    let last = h.new_start + h.new_len - 1;
    h.new_start <= end && last >= start
}

fn changed_symbols(input: &PassportInput<'_>, unknowns: &mut Vec<Unknown>) -> Vec<ChangedSymbol> {
    let mut out = Vec::new();
    for d in input.diff {
        if d.binary {
            continue;
        }
        let head =
            (d.kind != ChangeKind::Deleted).then(|| input.head.file(&d.path)).flatten().map(|i| &input.head.files[i]);
        let base_path = d.old_path.as_deref().unwrap_or(&d.path);
        let base =
            (d.kind != ChangeKind::Added).then(|| input.base.file(base_path)).flatten().map(|i| &input.base.files[i]);
        let head_syms = head.map(|f| f.symbols()).unwrap_or(&[]);
        let base_syms = base.map(|f| f.symbols()).unwrap_or(&[]);
        let base_names: HashSet<&str> = base_syms.iter().map(|s| s.name.as_str()).collect();
        let head_names: HashSet<&str> = head_syms.iter().map(|s| s.name.as_str()).collect();
        let mut reported: HashSet<(&str, &str)> = HashSet::new();
        for s in head_syms {
            if !reported.insert((s.name.as_str(), s.kind.as_str())) {
                continue;
            }
            let span = format!("`{}` (lines {}-{})", s.name, s.start, s.end);
            if !base_names.contains(s.name.as_str()) {
                out.push(ChangedSymbol {
                    path: d.path.clone(),
                    name: s.name.clone(),
                    kind: s.kind.clone(),
                    change: SymbolChange::Added,
                    confidence: Confidence::High,
                    evidence: vec![Evidence::at(
                        EvidenceKind::SymbolSpan,
                        &d.path,
                        Some(s.start),
                        format!("{span} is new at head"),
                    )],
                });
            } else if let Some(h) = d.hunks.iter().find(|h| touches(h, s.start, s.end)) {
                out.push(ChangedSymbol {
                    path: d.path.clone(),
                    name: s.name.clone(),
                    kind: s.kind.clone(),
                    change: SymbolChange::Modified,
                    confidence: Confidence::High,
                    evidence: vec![Evidence::at(
                        EvidenceKind::DiffHunk,
                        &d.path,
                        Some(h.new_start),
                        format!(
                            "changed lines {}-{} fall inside {span}",
                            h.new_start,
                            h.new_start + h.new_len.max(1) - 1
                        ),
                    )],
                });
            }
        }
        for s in base_syms {
            if !head_names.contains(s.name.as_str()) && reported.insert((s.name.as_str(), s.kind.as_str())) {
                out.push(ChangedSymbol {
                    path: d.path.clone(),
                    name: s.name.clone(),
                    kind: s.kind.clone(),
                    change: SymbolChange::Removed,
                    confidence: Confidence::High,
                    evidence: vec![Evidence::at(
                        EvidenceKind::SymbolSpan,
                        base_path,
                        Some(s.start),
                        format!("`{}` existed at base (lines {}-{}) and is gone at head", s.name, s.start, s.end),
                    )],
                });
            }
        }
        for node in [head, base].into_iter().flatten() {
            if let Some(why) = &node.skipped {
                unknowns.push(Unknown {
                    code: "file-not-analysed".into(),
                    summary: format!("{} was not analysed ({why}), so its symbols and imports are unknown.", node.path),
                    evidence: vec![Evidence::at(EvidenceKind::AnalysisLimit, &node.path, None, why.clone())],
                });
                break;
            }
        }
    }
    out
}

fn affected_modules(input: &PassportInput<'_>, files: &[ChangedFile], downstream: &[ImpactItem]) -> Vec<ImpactItem> {
    let mut best: BTreeMap<String, (u32, Vec<Evidence>)> = BTreeMap::new();
    for f in files {
        best.entry(f.module.clone()).or_insert_with(|| {
            (0, vec![Evidence::at(EvidenceKind::DiffPath, &f.path, None, format!("{} changes in this module", f.path))])
        });
    }
    for item in downstream {
        let Some(i) = input.head.file(&item.name) else { continue };
        let module = input.head.modules[input.head.files[i].module].name.clone();
        let entry = best.entry(module).or_insert((u32::MAX, vec![]));
        if item.distance < entry.0 {
            *entry = (item.distance, item.evidence.clone());
        }
    }
    let mut out: Vec<ImpactItem> = best
        .into_iter()
        .map(|(name, (d, ev))| ImpactItem { name, distance: d, confidence: by_distance(d), evidence: ev })
        .collect();
    out.sort_by(|a, b| a.distance.cmp(&b.distance).then(a.name.cmp(&b.name)));
    out
}

fn required_validation(
    input: &PassportInput<'_>,
    files: &[ChangedFile],
    reached: &BTreeMap<String, (u32, Vec<Evidence>, bool)>,
    deleted: &HashSet<&str>,
    max_depth: u32,
    unknowns: &mut Vec<Unknown>,
) -> Vec<ValidationItem> {
    let mut out = Vec::new();
    let build: Vec<&ChangedFile> = files.iter().filter(|f| is_build_file(&f.path)).collect();
    if !build.is_empty() {
        out.push(ValidationItem {
            target: "full test suite".into(),
            reason: format!(
                "build configuration changed ({}); its effect on the build is not modelled",
                build.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
            ),
            confidence: Confidence::High,
            evidence: build
                .iter()
                .map(|f| Evidence::at(EvidenceKind::Manifest, &f.path, None, "build file changed"))
                .collect(),
        });
    }
    for (path, (d, ev, is_test)) in reached {
        if !is_test || deleted.contains(path.as_str()) {
            continue;
        }
        let reason = if *d == 0 {
            if rivet_index::lang::is_test_path(path) {
                "test file changed".to_string()
            } else {
                "changed, and holds tests of its own".to_string()
            }
        } else {
            format!("exercises changed code {d} import{} away", if *d == 1 { "" } else { "s" })
        };
        let evidence = if *d == 0 {
            vec![Evidence::at(EvidenceKind::DiffPath, path, None, "changed in this change request")]
        } else {
            ev.clone()
        };
        out.push(ValidationItem { target: path.clone(), reason, confidence: by_distance(*d), evidence });
    }
    // Most certain first; the full-suite item (if any) stays on top.
    let first_test = usize::from(!build.is_empty());
    out[first_test..].sort_by(|a, b| b.confidence.cmp(&a.confidence).then(a.target.cmp(&b.target)));
    // A changed file is covered when some test reaches it. Checked per file,
    // because the shared walk above keeps only one route to each test.
    let g = input.head;
    let untested: Vec<&ChangedFile> = files
        .iter()
        .filter(|f| f.language.is_some() && !f.is_test && f.kind != ChangeKind::Deleted)
        .take(MAX_COVERAGE_CHECKS)
        .filter(|f| {
            let Some(i) = g.file(&f.path) else { return false };
            let (reach, _) = g.dependents(&[i], max_depth);
            !reach.iter().any(|r| g.files[r.file].is_test)
        })
        .collect();
    if !untested.is_empty() {
        unknowns.push(Unknown {
            code: "no-test-found".into(),
            summary: format!(
                "No test file imports these changed files within the followed depth: {}. Tests may still cover them indirectly.",
                untested.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ")
            ),
            evidence: untested.iter().map(|f| Evidence::at(EvidenceKind::DiffPath, &f.path, None, "changed")).collect(),
        });
    }
    out
}

/// Changed files checked individually for test coverage.
const MAX_COVERAGE_CHECKS: usize = 200;

fn related_changes(input: &PassportInput<'_>, files: &[ChangedFile]) -> Vec<RelatedChange> {
    let paths: BTreeSet<&str> =
        files.iter().flat_map(|f| [Some(f.path.as_str()), f.old_path.as_deref()]).flatten().collect();
    let modules: BTreeSet<&str> = files.iter().map(|f| f.module.as_str()).collect();
    let mut out = Vec::new();
    for oc in input.open_changes {
        if Some(oc.number) == input.number {
            continue;
        }
        let shared_paths: Vec<String> = oc.paths.iter().filter(|p| paths.contains(p.as_str())).cloned().collect();
        let shared_modules: Vec<String> = oc.modules.iter().filter(|m| modules.contains(m.as_str())).cloned().collect();
        if shared_paths.is_empty() && shared_modules.is_empty() {
            continue;
        }
        let confidence = if shared_paths.is_empty() { Confidence::Medium } else { Confidence::High };
        out.push(RelatedChange {
            number: oc.number,
            title: oc.title.clone(),
            shared_paths,
            shared_modules,
            confidence,
        });
    }
    out.sort_by(|a, b| b.shared_paths.len().cmp(&a.shared_paths.len()).then(a.number.cmp(&b.number)));
    out
}

const NOT_CODE: &[&str] = &["md", "txt", "rst", "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "pdf"];

fn graph_unknowns(input: &PassportInput<'_>, unknowns: &mut Vec<Unknown>) {
    let changed: HashSet<&str> = input.diff.iter().map(|d| d.path.as_str()).collect();
    let g = input.head;
    let unresolved: Vec<Evidence> = g
        .unresolved
        .iter()
        .filter(|u| changed.contains(g.files[u.file].path.as_str()))
        .map(|u| {
            Evidence::at(
                EvidenceKind::ImportEdge,
                &g.files[u.file].path,
                Some(u.line),
                format!("`{}` did not resolve", u.spec),
            )
        })
        .collect();
    if !unresolved.is_empty() {
        unknowns.push(Unknown {
            code: "unresolved-import".into(),
            summary: format!(
                "{} import(s) in changed files could not be tied to a file, so what they reach is unknown.",
                unresolved.len()
            ),
            evidence: unresolved,
        });
    }
    let mut notes = Vec::new();
    for d in input.diff {
        let Some(i) = g.file(&d.path) else { continue };
        for n in g.files[i].analysis.iter().flat_map(|a| a.notes.iter()) {
            notes.push(Evidence::at(EvidenceKind::AnalysisLimit, &d.path, None, n.clone()));
        }
    }
    if !notes.is_empty() {
        unknowns.push(Unknown {
            code: "analysis-limit".into(),
            summary: "Some constructs in changed files cannot be followed by static analysis.".into(),
            evidence: notes,
        });
    }
    let other: Vec<Evidence> = input
        .diff
        .iter()
        .filter(|d| {
            let ext = d.path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
            rivet_index::lang::Language::from_path(&d.path).is_none()
                && !is_build_file(&d.path)
                && !NOT_CODE.contains(&ext.as_str())
        })
        .map(|d| {
            Evidence::at(
                EvidenceKind::DiffPath,
                &d.path,
                None,
                if d.binary { "binary file" } else { "format not analysed" },
            )
        })
        .collect();
    if !other.is_empty() {
        unknowns.push(Unknown {
            code: "unanalysed-files".into(),
            summary: format!(
                "{} changed file(s) are in formats Rivet does not analyse; their impact is not traced.",
                other.len()
            ),
            evidence: other,
        });
    }
}

fn cap(p: &mut ChangePassport, max: usize) {
    let mut cut = Vec::new();
    macro_rules! trim {
        ($field:ident, $label:expr) => {
            if p.$field.len() > max {
                cut.push(format!("{} of {} {}", p.$field.len() - max, p.$field.len(), $label));
                p.$field.truncate(max);
            }
        };
    }
    trim!(changed_files, "changed files");
    trim!(changed_symbols, "changed symbols");
    trim!(downstream_consumers, "downstream consumers");
    trim!(required_validation, "validation items");
    if !cut.is_empty() {
        p.unknowns.push(Unknown {
            code: "list-truncated".into(),
            summary: format!("Lists were cut to {max} items: {} not shown.", cut.join(", ")),
            evidence: vec![],
        });
    }
}
