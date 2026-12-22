//! The Change Passport: what a change request touches, what depends on it,
//! what should be validated, and what Rivet could not determine.
//!
//! Every item carries a confidence and the evidence it rests on. Anything
//! Rivet does not model yet is listed under `unknowns` instead of being
//! left out silently.

mod markdown;

pub use markdown::render_markdown;

use rivet_core::event::{CiConclusion, CiResult, CiSource};
use rivet_core::finding::{Confidence, Evidence, EvidenceKind};
use rivet_core::passport::*;
use rivet_core::repo::RepoKey;
use rivet_index::diff::{FileDiff, Hunk};
use rivet_index::graph::{ChangeGraph, Reach};
use rivet_index::lang::is_build_file;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Another open change request, as recorded by its latest passport.
#[derive(Debug, Clone, Default)]
pub struct OpenChange {
    /// Its number.
    pub number: u64,
    /// Its title.
    pub title: String,
    /// Paths it changes.
    pub paths: Vec<String>,
    /// Modules it changes.
    pub modules: Vec<String>,
    /// Symbols it changes.
    pub symbols: Vec<ChangedSymbol>,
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

/// Unknown codes that describe CI. [`apply_ci`] replaces all of them.
const CI_UNKNOWNS: &[&str] = &["ci-not-ingested", "ci-none", "ci-pending", "ci-list-truncated"];

/// Fills `completed_validation` from the CI results reported for the
/// passport's head commit, and replaces the CI unknowns to match: none
/// reported yet, some still running, or nothing missing. Results that are
/// Rivet's own check run must be left out by the caller.
pub fn apply_ci(p: &mut ChangePassport, results: &[CiResult], opts: &PassportOptions) {
    p.unknowns.retain(|u| !CI_UNKNOWNS.contains(&u.code.as_str()));
    let mut done: Vec<(bool, ValidationItem)> = results
        .iter()
        .filter_map(|r| {
            let c = r.conclusion?;
            let kind = match r.source {
                CiSource::CheckRun => "check run",
                CiSource::CommitStatus => "commit status",
            };
            let by = r.app.as_deref().map(|a| format!(" from {a}")).unwrap_or_default();
            Some((
                !c.passed(),
                ValidationItem {
                    target: r.name.clone(),
                    reason: format!("CI {kind}{by} concluded {}", c.as_str()),
                    confidence: Confidence::Certain,
                    evidence: vec![Evidence::note(
                        EvidenceKind::CiResult,
                        format!("{kind} `{}` on {}: {}", r.name, &r.head_sha[..r.head_sha.len().min(12)], c.as_str()),
                    )],
                },
            ))
        })
        .collect();
    // Failures first: they are what a reader acts on.
    done.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.target.cmp(&b.1.target)));
    if done.len() > opts.max_items {
        p.unknowns.push(Unknown {
            code: "ci-list-truncated".into(),
            summary: format!("{} CI results were reported; only {} are listed.", done.len(), opts.max_items),
            evidence: vec![],
        });
        done.truncate(opts.max_items);
    }
    p.completed_validation = done.into_iter().map(|(_, v)| v).collect();
    let running = results.iter().filter(|r| r.conclusion.is_none()).count();
    if results.is_empty() {
        p.unknowns.push(Unknown {
            code: "ci-none".into(),
            summary: "No CI results had been reported for this commit yet, so no validation is marked as completed."
                .into(),
            evidence: vec![],
        });
    } else if running > 0 {
        p.unknowns.push(Unknown {
            code: "ci-pending".into(),
            summary: format!("{running} CI check(s) had not finished, so their results are not counted."),
            evidence: vec![],
        });
    }
}

/// An earlier change request and how CI ended on its analysed head.
#[derive(Debug, Clone)]
pub struct CiSample {
    /// Its number.
    pub number: u64,
    /// Modules it changed.
    pub modules: BTreeSet<String>,
    /// CI results on its head, without Rivet's own check run.
    pub results: Vec<CiResult>,
}

/// Earlier changes needed before a check's history counts as more than a
/// hint.
const HISTORY_FOR_MEDIUM: u32 = 5;

/// Fills `ci_risk`: CI checks that failed on earlier change requests that
/// touched the same modules as this one, ranked by how often. A check that
/// never failed there is not listed. This is history, not proof: the
/// confidence is low until a check has run on enough comparable changes.
pub fn apply_ci_history(p: &mut ChangePassport, samples: &[CiSample], opts: &PassportOptions) {
    let mine: BTreeSet<&str> = p.changed_files.iter().map(|f| f.module.as_str()).collect();
    #[derive(Default)]
    struct Tally {
        runs: u32,
        fails: u32,
        examples: Vec<Evidence>,
    }
    let mut by_check: BTreeMap<&str, Tally> = BTreeMap::new();
    for sample in samples.iter().filter(|s| Some(s.number) != p.number) {
        let shared: Vec<&str> = sample.modules.iter().map(String::as_str).filter(|m| mine.contains(m)).collect();
        if shared.is_empty() {
            continue;
        }
        // One verdict per check per change: a check run and a commit status
        // can share a name, and a change counts once. Any finished failure
        // wins; a check still running there is not a run.
        let mut verdicts: BTreeMap<&str, CiConclusion> = BTreeMap::new();
        for r in &sample.results {
            let Some(c) = r.conclusion else { continue };
            verdicts
                .entry(r.name.as_str())
                .and_modify(|v| {
                    if v.passed() && !c.passed() {
                        *v = c;
                    }
                })
                .or_insert(c);
        }
        for (name, c) in verdicts {
            let t = by_check.entry(name).or_default();
            t.runs += 1;
            if !c.passed() {
                t.fails += 1;
                if t.examples.len() < 3 {
                    t.examples.push(Evidence::note(
                        EvidenceKind::ChangeRequest,
                        format!("#{} changed {}; `{name}` concluded {}", sample.number, shared.join(", "), c.as_str()),
                    ));
                }
            }
        }
    }
    let mut risk: Vec<(u32, u32, ValidationItem)> = by_check
        .into_iter()
        .filter(|(_, t)| t.fails > 0)
        .map(|(name, t)| {
            let confidence = if t.runs >= HISTORY_FOR_MEDIUM { Confidence::Medium } else { Confidence::Low };
            let item = ValidationItem {
                target: name.to_string(),
                reason: format!("failed on {} of {} earlier change(s) to the same module(s)", t.fails, t.runs),
                confidence,
                evidence: t.examples,
            };
            (t.fails, t.runs, item)
        })
        .collect();
    // Highest failure rate first (compared without division), then most
    // failures, then name.
    risk.sort_by(|a, b| {
        (u64::from(b.0) * u64::from(a.1))
            .cmp(&(u64::from(a.0) * u64::from(b.1)))
            .then(b.0.cmp(&a.0))
            .then(a.2.target.cmp(&b.2.target))
    });
    risk.truncate(opts.max_items);
    p.ci_risk = risk.into_iter().map(|(_, _, v)| v).collect();
}

/// What Rivet knows about one failed CI check on a change request's head,
/// gathered from stored CI reports by the caller.
#[derive(Debug, Clone)]
pub struct FailureFacts {
    /// Check name.
    pub name: String,
    /// How it ended on the head.
    pub conclusion: CiConclusion,
    /// How the checks of this name ended on the base commit. Two workflows
    /// can share a job name and reports don't say which is which, so the base
    /// explains something only when they all agree.
    pub base: Vec<CiConclusion>,
    /// Passing reports of the same check on the head in a check suite where
    /// it also failed (re-runs, not another workflow with the same job name).
    pub passed_here: u32,
    /// Other commits where the same check both passed and failed.
    pub flaky_elsewhere: u32,
}

/// Commits with mixed results before a check counts as possibly flaky.
const FLAKY_COMMITS: u32 = 2;

/// Fills `ci_failures`: for each failed check, the most likely reason, in
/// this order. It also passed on this commit: flaky. It fails on the base
/// commit too: not this change. It flipped on other commits: possibly
/// flaky. It passed on the base: likely this change. Otherwise unknown.
pub fn explain_failures(p: &mut ChangePassport, facts: &[FailureFacts]) {
    let base = &p.base_sha[..p.base_sha.len().min(12)];
    p.ci_failures = facts
        .iter()
        .map(|f| {
            let mut evidence = vec![];
            let ended: Vec<&str> = f.base.iter().map(|c| c.as_str()).collect();
            let on_base = if ended.is_empty() {
                format!("no `{}` result was reported on the base commit {base}", f.name)
            } else {
                format!("`{}` on the base commit {base}: {}", f.name, ended.join(", "))
            };
            let agreed = f.base.first().copied().filter(|first| f.base.iter().all(|c| c == first));
            evidence.push(Evidence::note(EvidenceKind::CiResult, on_base));
            if f.passed_here > 0 {
                evidence.push(Evidence::note(
                    EvidenceKind::CiResult,
                    format!(
                        "`{}` also passed {} time(s) on this commit in a run that failed (a re-run)",
                        f.name, f.passed_here
                    ),
                ));
            }
            if f.flaky_elsewhere > 0 {
                evidence.push(Evidence::note(
                    EvidenceKind::CiResult,
                    format!("`{}` both passed and failed on {} other commit(s)", f.name, f.flaky_elsewhere),
                ));
            }
            // Only a base run that really ran and passed or failed can be
            // compared with: skipped, cancelled or neutral says neither.
            let base_failed = agreed.is_some_and(CiConclusion::ran_and_failed);
            let base_passed = agreed == Some(CiConclusion::Success);
            let (reason, confidence) = if f.passed_here > 0 {
                ("Flaky: it both passed and failed on this commit.".to_string(), Confidence::High)
            } else if base_failed {
                ("Already failing on the base commit, so not caused by this change.".to_string(), Confidence::High)
            } else if f.flaky_elsewhere >= FLAKY_COMMITS {
                (
                    format!("Possibly flaky: it both passed and failed on {} other commit(s).", f.flaky_elsewhere),
                    Confidence::Medium,
                )
            } else if base_passed {
                ("Passed on the base commit, so this change likely broke it.".to_string(), Confidence::Medium)
            } else {
                ("Cause unknown: no pass or failure on the base commit to compare with.".to_string(), Confidence::Low)
            };
            ValidationItem {
                target: f.name.clone(),
                reason: format!("{} ({})", reason, f.conclusion.as_str()),
                confidence,
                evidence,
            }
        })
        .collect();
}

/// How many CI results in `completed_validation` did not pass. Reads the
/// wording [`apply_ci`] writes, so the two stay together here.
pub fn ci_not_passed(p: &ChangePassport) -> usize {
    p.completed_validation
        .iter()
        .filter(|v| v.evidence.iter().any(|e| e.kind == EvidenceKind::CiResult))
        .filter(|v| {
            let conclusion = v.reason.rsplit(" concluded ").next().and_then(CiConclusion::parse);
            !conclusion.is_some_and(CiConclusion::passed)
        })
        .count()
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
    // Files gone at head (deleted, or renamed away) are reached from the
    // base graph but are not tests anyone can run.
    let gone = |path: &str| input.head.file(path).is_none();

    let mut downstream: Vec<ImpactItem> = reached
        .iter()
        // A file gone at head is in the diff, so it is a start (distance 0).
        .filter(|(_, (d, _, _))| *d > 0)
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
        required_validation(input, &changed_files, &reached, &gone, opts.max_depth, &mut unknowns);
    let related_changes = related_changes(input, &changed_files);
    let collisions = collisions(input, &changed_files, &changed_symbols);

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
        ci_risk: vec![],
        ci_failures: vec![],
        collisions,
        unknowns,
        stats: input.stats.clone(),
    };
    p.stats.totals = p.list_totals();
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
            // One entry per name and kind. Same-named symbols (a property's
            // getter and setter, `#[cfg]` twins, overloads) are each checked
            // until one of them is found changed.
            if reported.contains(&(s.name.as_str(), s.kind.as_str())) {
                continue;
            }
            let span = format!("`{}` (lines {}-{})", s.name, s.start, s.end);
            if !base_names.contains(s.name.as_str()) {
                reported.insert((s.name.as_str(), s.kind.as_str()));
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
                reported.insert((s.name.as_str(), s.kind.as_str()));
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
    gone: &dyn Fn(&str) -> bool,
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
        if !is_test || gone(path) {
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
    let checkable: Vec<&ChangedFile> =
        files.iter().filter(|f| f.language.is_some() && !f.is_test && f.kind != ChangeKind::Deleted).collect();
    let (checked, unchecked) = checkable.split_at(checkable.len().min(MAX_COVERAGE_CHECKS));
    if !unchecked.is_empty() {
        unknowns.push(Unknown {
            code: "coverage-not-checked".into(),
            summary: format!(
                "{} changed file(s) were not checked for a covering test: only the first {MAX_COVERAGE_CHECKS} are checked.",
                unchecked.len()
            ),
            evidence: unchecked
                .iter()
                .take(MAX_COVERAGE_CHECKS)
                .map(|f| Evidence::at(EvidenceKind::AnalysisLimit, &f.path, None, "not checked for a covering test"))
                .collect(),
        });
    }
    let untested: Vec<&ChangedFile> = checked
        .iter()
        .copied()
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

/// Open change requests that may clash in meaning with this one without
/// sharing a file: either one changes a symbol in a file that the other's
/// changed files import. Read from this change's head graph, so imports
/// the other change adds are not seen.
fn collisions(input: &PassportInput<'_>, files: &[ChangedFile], symbols: &[ChangedSymbol]) -> Vec<Collision> {
    let g = input.head;
    let mine: BTreeSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    // Files in `paths` that import `target`, with the line.
    let importers = |target: &str, paths: &BTreeSet<&str>| -> Vec<(String, u32)> {
        // A file this change deletes is gone from the head graph, and its
        // symbols are all removed: who imported it is in the base graph.
        let (g, t) = match (g.file(target), input.base.file(target)) {
            (Some(t), _) => (g, t),
            (None, Some(t)) => (input.base, t),
            (None, None) => return vec![],
        };
        let mut v: Vec<(String, u32)> = g
            .incoming(t)
            .filter(|e| paths.contains(g.files[e.from].path.as_str()))
            .map(|e| (g.files[e.from].path.clone(), e.line))
            .collect();
        v.sort();
        v.dedup_by(|a, b| a.0 == b.0);
        v
    };
    let verb = |c: SymbolChange| match c {
        SymbolChange::Removed => "removes",
        SymbolChange::Modified => "changes",
        SymbolChange::Added => "adds",
    };
    let confidence = |c: SymbolChange| if c == SymbolChange::Removed { Confidence::High } else { Confidence::Medium };
    let mut out = Vec::new();
    for oc in input.open_changes {
        if Some(oc.number) == input.number {
            continue;
        }
        let theirs: BTreeSet<&str> = oc.paths.iter().map(String::as_str).collect();
        let mut found: Vec<(Confidence, String, Evidence)> = Vec::new();
        // They change something this change's files use.
        for s in oc.symbols.iter().filter(|s| s.change != SymbolChange::Added && !mine.contains(s.path.as_str())) {
            for (file, line) in importers(&s.path, &mine) {
                found.push((
                    confidence(s.change),
                    format!(
                        "#{} {} `{}` in `{}`, which `{file}` (changed here) imports",
                        oc.number,
                        verb(s.change),
                        s.name,
                        s.path
                    ),
                    Evidence::at(EvidenceKind::ImportEdge, &file, Some(line), format!("{file} imports {}", s.path)),
                ));
            }
        }
        // This change changes something their files use.
        for s in symbols.iter().filter(|s| s.change != SymbolChange::Added && !theirs.contains(s.path.as_str())) {
            for (file, line) in importers(&s.path, &theirs) {
                found.push((
                    confidence(s.change),
                    format!(
                        "This change {} `{}` in `{}`, which `{file}` (changed in #{}) imports",
                        verb(s.change),
                        s.name,
                        s.path,
                        oc.number
                    ),
                    Evidence::at(EvidenceKind::ImportEdge, &file, Some(line), format!("{file} imports {}", s.path)),
                ));
            }
        }
        if found.is_empty() {
            continue;
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        found.dedup_by(|a, b| a.1 == b.1);
        let n = found.len();
        let confidence = found[0].0;
        let mut summary = found[0].1.clone();
        if n > 1 {
            summary.push_str(&format!(", and {} more", n - 1));
        }
        out.push(Collision {
            number: oc.number,
            title: oc.title.clone(),
            summary,
            confidence,
            evidence: found.into_iter().take(5).map(|f| f.2).collect(),
        });
    }
    // `cap` cuts the list to `max_items` and counts the rest as unknown.
    out.sort_by(|a, b| b.confidence.cmp(&a.confidence).then(a.number.cmp(&b.number)));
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
    trim!(collisions, "possible collisions");
    if !cut.is_empty() {
        p.unknowns.push(Unknown {
            code: "list-truncated".into(),
            summary: format!("Lists were cut to {max} items: {} not shown.", cut.join(", ")),
            evidence: vec![],
        });
    }
}

#[cfg(test)]
mod ci_tests {
    use super::*;
    use rivet_core::event::CiConclusion;
    use rivet_core::repo::Provider;

    fn passport() -> ChangePassport {
        ChangePassport {
            schema: PASSPORT_SCHEMA.into(),
            repo: RepoKey::new(Provider::Github, "roma", "fixture").unwrap(),
            number: Some(1),
            base_sha: "b".repeat(40),
            head_sha: "a".repeat(40),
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
            unknowns: vec![Unknown { code: "ci-not-ingested".into(), summary: "x".into(), evidence: vec![] }],
            stats: PassportStats::default(),
        }
    }

    fn ci(name: &str, conclusion: Option<CiConclusion>) -> CiResult {
        CiResult {
            repo: RepoKey::new(Provider::Github, "roma", "fixture").unwrap(),
            head_sha: "a".repeat(40),
            name: name.into(),
            source: CiSource::CheckRun,
            app: Some("github-actions".into()),
            conclusion,
            updated_at_ms: 1,
            check_suite: None,
        }
    }

    fn codes(p: &ChangePassport) -> Vec<&str> {
        p.unknowns.iter().map(|u| u.code.as_str()).collect()
    }

    fn sample(number: u64, modules: &[&str], results: Vec<CiResult>) -> CiSample {
        CiSample { number, modules: modules.iter().map(|m| m.to_string()).collect(), results }
    }

    #[test]
    fn history_ranks_checks_that_failed_on_changes_to_the_same_modules() {
        let mut p = passport();
        p.changed_files = vec![ChangedFile {
            path: "crates/store/src/lib.rs".into(),
            old_path: None,
            kind: ChangeKind::Modified,
            language: Some("rust".into()),
            module: "store".into(),
            is_test: false,
            lines_added: 1,
            lines_removed: 0,
        }];
        let ok = |n| ci(n, Some(CiConclusion::Success));
        let bad = |n| ci(n, Some(CiConclusion::Failure));
        let samples = vec![
            sample(2, &["store"], vec![bad("test"), ok("lint"), ok("docs")]),
            sample(3, &["store", "cli"], vec![bad("test"), bad("lint")]),
            sample(4, &["store"], vec![ok("test"), ok("lint"), ci("slow", None)]),
            // Another module: does not count.
            sample(5, &["web"], vec![bad("web-test")]),
            // This change itself: does not count.
            sample(1, &["store"], vec![bad("self")]),
        ];
        apply_ci_history(&mut p, &samples, &PassportOptions::default());
        let got: Vec<(&str, &str)> = p.ci_risk.iter().map(|v| (v.target.as_str(), v.reason.as_str())).collect();
        assert_eq!(
            got,
            [
                ("test", "failed on 2 of 3 earlier change(s) to the same module(s)"),
                ("lint", "failed on 1 of 3 earlier change(s) to the same module(s)"),
            ]
        );
        assert_eq!(p.ci_risk[0].confidence, Confidence::Low, "three samples is only a hint");
        // `docs` ran on a comparable change and never failed: not listed.
        assert!(!p.ci_risk.iter().any(|v| v.target == "docs"));
        apply_ci_history(&mut p, &samples, &PassportOptions { max_items: 1, ..PassportOptions::default() });
        assert_eq!(p.ci_risk.len(), 1, "cut to the list limit, highest risk kept");
        assert_eq!(p.ci_risk[0].target, "test");
        assert!(p.ci_risk[0].evidence[0].detail.starts_with("#2 changed store"));
    }

    #[test]
    fn enough_history_raises_confidence() {
        let mut p = passport();
        p.changed_files = vec![ChangedFile {
            path: "a.rs".into(),
            old_path: None,
            kind: ChangeKind::Modified,
            language: None,
            module: "m".into(),
            is_test: false,
            lines_added: 1,
            lines_removed: 0,
        }];
        let samples: Vec<CiSample> =
            (10..15).map(|n| sample(n, &["m"], vec![ci("t", Some(CiConclusion::Failure))])).collect();
        apply_ci_history(&mut p, &samples, &PassportOptions::default());
        assert_eq!(p.ci_risk[0].confidence, Confidence::Medium);
        assert_eq!(p.ci_risk[0].evidence.len(), 3, "a few examples, not all");
    }

    fn facts(base: Option<CiConclusion>, passed_here: u32, flaky_elsewhere: u32) -> FailureFacts {
        FailureFacts {
            name: "test".into(),
            conclusion: CiConclusion::Failure,
            base: base.into_iter().collect(),
            passed_here,
            flaky_elsewhere,
        }
    }

    #[test]
    fn failures_are_explained_in_order() {
        let cases = [
            (facts(Some(CiConclusion::Success), 1, 0), "Flaky: it both passed", Confidence::High),
            // Review R32-3: a re-run that passed outranks a failing base.
            (facts(Some(CiConclusion::Failure), 1, 0), "Flaky: it both passed", Confidence::High),
            (facts(Some(CiConclusion::Failure), 0, 5), "Already failing on the base", Confidence::High),
            (facts(Some(CiConclusion::Success), 0, 2), "Possibly flaky", Confidence::Medium),
            (facts(Some(CiConclusion::Success), 0, 1), "Passed on the base commit", Confidence::Medium),
            (facts(None, 0, 0), "Cause unknown", Confidence::Low),
            (facts(Some(CiConclusion::TimedOut), 0, 0), "Already failing on the base", Confidence::High),
            // A base run that didn't really run is no comparison either way.
            (facts(Some(CiConclusion::Cancelled), 0, 0), "Cause unknown", Confidence::Low),
            (facts(Some(CiConclusion::Skipped), 0, 0), "Cause unknown", Confidence::Low),
            (facts(Some(CiConclusion::Neutral), 0, 0), "Cause unknown", Confidence::Low),
            (facts(Some(CiConclusion::Stale), 0, 0), "Cause unknown", Confidence::Low),
        ];
        for (f, want, confidence) in cases {
            let mut p = passport();
            explain_failures(&mut p, &[f]);
            let got = &p.ci_failures[0];
            assert!(got.reason.starts_with(want), "{}", got.reason);
            assert!(got.reason.ends_with("(failure)"), "{}", got.reason);
            assert_eq!(got.confidence, confidence, "{}", got.reason);
            assert!(got.evidence[0].detail.contains("base commit"), "{:?}", got.evidence);
        }
    }

    #[test]
    fn skipped_and_neutral_checks_are_not_counted_as_failures() {
        // Conditional CI jobs (Dashboard's server/web/guide jobs) conclude
        // `skipped` on most PRs. They did not fail, so the title must not
        // say they "did not pass" and they must not sort with failures.
        let mut p = passport();
        let results = [
            ci("a-skipped", Some(CiConclusion::Skipped)),
            ci("b-neutral", Some(CiConclusion::Neutral)),
            ci("c-success", Some(CiConclusion::Success)),
            ci("z-failure", Some(CiConclusion::Failure)),
        ];
        apply_ci(&mut p, &results, &PassportOptions::default());
        assert_eq!(ci_not_passed(&p), 1, "only the failure did not pass");
        assert_eq!(p.completed_validation[0].target, "z-failure", "the one failure is listed first");
    }

    #[test]
    fn review_r31_a_check_counts_once_per_earlier_change() {
        // A check run and a commit status can share a name (ci_results keys
        // on source and name). The reason counts changes, so one change is
        // one run however many results it reported under that name.
        let mut p = one_file_passport();
        let status = CiResult { source: CiSource::CommitStatus, ..ci("test", Some(CiConclusion::Failure)) };
        let samples = vec![sample(7, &["m"], vec![ci("test", Some(CiConclusion::Failure)), status])];
        apply_ci_history(&mut p, &samples, &PassportOptions::default());
        assert_eq!(p.ci_risk[0].reason, "failed on 1 of 1 earlier change(s) to the same module(s)");
        assert_eq!(p.ci_risk[0].evidence.len(), 1);
    }

    #[test]
    fn review_r31_a_failure_wins_over_a_pass_with_the_same_name() {
        // ci_results lists a check run before a commit status of the same
        // name; the verdict must not depend on that order.
        let ok = ci("test", Some(CiConclusion::Success));
        let bad = CiResult { source: CiSource::CommitStatus, ..ci("test", Some(CiConclusion::Failure)) };
        for results in [vec![ok.clone(), bad.clone()], vec![bad, ok]] {
            let mut p = one_file_passport();
            apply_ci_history(&mut p, &[sample(7, &["m"], results)], &PassportOptions::default());
            assert_eq!(p.ci_risk.len(), 1, "the failure is not hidden by the pass");
            assert_eq!(p.ci_risk[0].reason, "failed on 1 of 1 earlier change(s) to the same module(s)");
        }
    }

    #[test]
    fn review_r31_running_checks_are_not_counted_as_runs() {
        let mut p = one_file_passport();
        let samples = vec![
            sample(7, &["m"], vec![ci("test", Some(CiConclusion::Failure))]),
            sample(8, &["m"], vec![ci("test", None)]),
        ];
        apply_ci_history(&mut p, &samples, &PassportOptions::default());
        assert_eq!(p.ci_risk[0].reason, "failed on 1 of 1 earlier change(s) to the same module(s)");
    }

    #[test]
    fn equal_rates_rank_more_failures_first_and_any_non_pass_counts() {
        let mut p = one_file_passport();
        let bad = |n| ci(n, Some(CiConclusion::Failure));
        let samples = vec![
            // `few`: 1 of 1; `many`: 2 of 2, so the same rate with more failures.
            sample(7, &["m"], vec![bad("few"), bad("many")]),
            sample(8, &["m"], vec![bad("many")]),
            // A cancelled or timed-out run did not pass either.
            sample(9, &["m"], vec![ci("deploy", Some(CiConclusion::Cancelled))]),
        ];
        apply_ci_history(&mut p, &samples, &PassportOptions::default());
        let got: Vec<&str> = p.ci_risk.iter().map(|v| v.target.as_str()).collect();
        assert_eq!(got, ["many", "deploy", "few"]);
    }

    fn one_file_passport() -> ChangePassport {
        let mut p = passport();
        p.changed_files = vec![ChangedFile {
            path: "a.rs".into(),
            old_path: None,
            kind: ChangeKind::Modified,
            language: None,
            module: "m".into(),
            is_test: false,
            lines_added: 1,
            lines_removed: 0,
        }];
        p
    }

    #[test]
    fn no_results_says_so() {
        let mut p = passport();
        apply_ci(&mut p, &[], &PassportOptions::default());
        assert_eq!(codes(&p), ["ci-none"]);
        assert!(p.completed_validation.is_empty());
    }

    #[test]
    fn finished_results_are_listed_failures_first_and_running_ones_are_unknown() {
        let mut p = passport();
        let results =
            [ci("lint", Some(CiConclusion::Success)), ci("test", Some(CiConclusion::Failure)), ci("build", None)];
        apply_ci(&mut p, &results, &PassportOptions::default());
        let targets: Vec<&str> = p.completed_validation.iter().map(|v| v.target.as_str()).collect();
        assert_eq!(targets, ["test", "lint"]);
        assert_eq!(ci_not_passed(&p), 1);
        assert!(p.completed_validation[0].reason.contains("failure"));
        assert_eq!(p.completed_validation[0].evidence[0].kind, EvidenceKind::CiResult);
        assert_eq!(codes(&p), ["ci-pending"]);
        assert!(p.unknowns[0].summary.starts_with("1 CI check"));
    }

    #[test]
    fn applying_again_replaces_rather_than_piles_up() {
        let mut p = passport();
        let opts = PassportOptions { max_items: 1, ..PassportOptions::default() };
        let results = [ci("a", Some(CiConclusion::Success)), ci("b", Some(CiConclusion::Success))];
        apply_ci(&mut p, &results, &opts);
        apply_ci(&mut p, &results, &opts);
        assert_eq!(codes(&p), ["ci-list-truncated"]);
        assert_eq!(p.completed_validation.len(), 1);
        apply_ci(&mut p, &results, &PassportOptions::default());
        assert!(p.unknowns.is_empty(), "all finished and listed: nothing unknown about CI");
        assert_eq!(p.completed_validation.len(), 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hunk(new_start: u32, new_len: u32) -> Hunk {
        Hunk { old_start: new_start, old_len: 1, new_start, new_len }
    }

    #[test]
    fn hunks_touch_spans_at_their_edges() {
        // Lines 10-12 against a symbol on lines 12-20, and so on.
        assert!(touches(&hunk(10, 3), 12, 20));
        assert!(!touches(&hunk(10, 2), 12, 20));
        assert!(touches(&hunk(20, 1), 12, 20));
        assert!(!touches(&hunk(21, 1), 12, 20));
        // A pure deletion sits after `new_start`: inside only before the end.
        assert!(touches(&hunk(12, 0), 12, 20));
        assert!(touches(&hunk(19, 0), 12, 20));
        assert!(!touches(&hunk(20, 0), 12, 20));
        assert!(!touches(&hunk(11, 0), 12, 20));
    }

    #[test]
    fn cap_cuts_lists_and_says_what_it_cut() {
        let file = |i: usize| ChangedFile {
            path: format!("f{i}.rs"),
            old_path: None,
            kind: ChangeKind::Modified,
            language: None,
            module: "m".into(),
            is_test: false,
            lines_added: 1,
            lines_removed: 0,
        };
        let item = |i: usize| ImpactItem {
            name: format!("d{i}"),
            distance: 1,
            confidence: Confidence::High,
            evidence: vec![],
        };
        let mut p = ChangePassport {
            schema: PASSPORT_SCHEMA.into(),
            repo: RepoKey::parse("github:roma/fixture").unwrap(),
            number: None,
            base_sha: String::new(),
            head_sha: String::new(),
            changed_files: (0..5).map(file).collect(),
            changed_symbols: vec![],
            affected_modules: vec![],
            downstream_consumers: (0..3).map(item).collect(),
            related_changes: vec![],
            constraints: vec![],
            required_validation: vec![],
            completed_validation: vec![],
            ci_risk: vec![],
            ci_failures: vec![],
            collisions: vec![],
            unknowns: vec![],
            stats: PassportStats::default(),
        };
        cap(&mut p, 3);
        assert_eq!(p.changed_files.len(), 3);
        assert_eq!(p.downstream_consumers.len(), 3);
        assert_eq!(p.unknowns.len(), 1);
        assert_eq!(p.unknowns[0].code, "list-truncated");
        assert_eq!(p.unknowns[0].summary, "Lists were cut to 3 items: 2 of 5 changed files not shown.");
        cap(&mut p, 3);
        assert_eq!(p.unknowns.len(), 1, "nothing more to cut, nothing more said");
    }
}
