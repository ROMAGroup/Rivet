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
use rivet_index::git::LIST_CUT;
use rivet_index::graph::{ChangeGraph, FileNode, Reach};
use rivet_index::lang::is_build_file;
use std::cmp::Reverse;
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
    /// How the checks of this name ended on the base commit, `None` for one
    /// that is still running. Two workflows can share a job name and reports
    /// don't say which is which, so the base explains something only when they
    /// all agree.
    pub base: Vec<Option<CiConclusion>>,
    /// The check sums up other jobs, and not the same ones ran on the base
    /// commit: how it ended there says nothing.
    pub base_ran_others: bool,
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
/// flaky. It passed on the base: likely this change. Otherwise unknown, as
/// when the base commit can't be compared with.
pub fn explain_failures(p: &mut ChangePassport, facts: &[FailureFacts]) {
    let base = &p.base_sha[..p.base_sha.len().min(12)];
    p.ci_failures = facts
        .iter()
        .map(|f| {
            let mut evidence = vec![];
            let ended: Vec<&str> = f.base.iter().map(|c| c.map_or("running", CiConclusion::as_str)).collect();
            let on_base = if ended.is_empty() {
                format!("no `{}` result was reported on the base commit {base}", f.name)
            } else {
                format!("`{}` on the base commit {base}: {}", f.name, ended.join(", "))
            };
            let agreed = f.base.first().copied().filter(|first| f.base.iter().all(|c| c == first)).flatten();
            let agreed = agreed.filter(|_| !f.base_ran_others);
            evidence.push(Evidence::note(EvidenceKind::CiResult, on_base));
            if f.base_ran_others {
                evidence.push(Evidence::note(
                    EvidenceKind::CiResult,
                    format!("`{}` sums up other jobs, and not the same ones ran on the base commit", f.name),
                ));
            }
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
            } else if f.base_ran_others {
                (
                    "Cause unknown: it sums up other jobs, and not the same ones ran on the base commit.".to_string(),
                    Confidence::Low,
                )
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
    let mut unread_files = Vec::new();
    let symbols = symbol_edits(input, opts.max_items, &mut unread_files);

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
    // What each path was reached by, keeping the nearest. Evidence is written
    // only for what is listed: it is many times the size of a path.
    let routes: Vec<Routes<'_>> = [(input.head, head_reach), (input.base, base_reach)]
        .into_iter()
        .map(|(graph, reach)| Routes { graph, by_file: reach.into_iter().map(|r| (r.file, r)).collect() })
        .collect();
    let mut reached: BTreeMap<&str, Reached<'_>> = BTreeMap::new();
    for via in &routes {
        for r in via.by_file.values() {
            let f = &via.graph.files[r.file];
            let this = Reached { distance: r.distance, is_test: f.is_test, reach: *r, via };
            let entry = reached.entry(f.path.as_str()).or_insert(this);
            if r.distance < entry.distance {
                *entry = this;
            }
        }
    }
    // Files gone at head (deleted, or renamed away) are reached from the
    // base graph but are not tests anyone can run.
    let gone = |path: &str| input.head.file(path).is_none();

    // A file gone at head is in the diff, so it is a start (distance 0).
    let mut downstream: Vec<(u32, &str)> =
        reached.iter().filter(|(_, r)| r.distance > 0).map(|(p, r)| (r.distance, *p)).collect();
    downstream.sort_unstable();

    let (affected_modules, modules) = affected_modules(input, &changed_files, &downstream, &reached, opts.max_items);
    let (required_validation, validation_targets) =
        required_validation(input, &changed_files, &reached, &gone, opts, &mut unknowns);
    let related_changes = related_changes(input, &changed_files);
    let collisions = collisions(input, &changed_files, &symbols);

    graph_unknowns(input, opts.max_items, &mut unknowns);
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
    // Last, since there can be many and a check run shows only the first few.
    unknowns.append(&mut unread_files);

    let downstream_consumers = downstream
        .iter()
        .take(opts.max_items)
        .map(|&(distance, name)| ImpactItem {
            name: name.to_string(),
            distance,
            confidence: by_distance(distance),
            evidence: reached[name].evidence(),
        })
        .collect();
    let mut p = ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: input.repo.clone(),
        number: input.number,
        base_sha: input.base.commit.clone(),
        head_sha: input.head.commit.clone(),
        changed_files,
        changed_symbols: symbols.iter().take(opts.max_items).map(SymbolEdit::describe).collect(),
        affected_modules,
        downstream_consumers,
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
    // The lists made only as far as they are shown count what they left out.
    let totals = PassportTotals {
        symbols_changed: count(symbols.len()),
        downstream_consumers: count(downstream.len()),
        validation_targets: count(validation_targets),
        ..p.list_totals()
    };
    cap(&mut p, opts.max_items, &totals, modules);
    p.stats.totals = totals;
    p
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// One graph's files reached from the change, by file.
struct Routes<'a> {
    graph: &'a ChangeGraph,
    by_file: HashMap<usize, Reach>,
}

/// A path reached from the change, by its shortest route.
#[derive(Clone, Copy)]
struct Reached<'a> {
    distance: u32,
    is_test: bool,
    reach: Reach,
    via: &'a Routes<'a>,
}

impl Reached<'_> {
    fn evidence(&self) -> Vec<Evidence> {
        evidence_chain(self.via.graph, &self.via.by_file, &self.reach)
    }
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

/// The first head-side hunk that touches lines `start..=end`. Hunks are in
/// line order, so those before are skipped without a look at each.
fn hunk_in(hunks: &[Hunk], start: u32, end: u32) -> Option<&Hunk> {
    let from = hunks.partition_point(|h| h.new_start.saturating_add(h.new_len.max(1) - 1) < start);
    hunks[from..].iter().take_while(|h| h.new_start <= end).find(|h| touches(h, start, end))
}

/// A changed symbol, borrowed from the graphs: a change can hold very many,
/// and only the first are described in full.
struct SymbolEdit<'a> {
    path: &'a str,
    name: &'a str,
    kind: &'a str,
    change: SymbolChange,
    /// Its lines, on the side it exists on; at head when on both.
    lines: (u32, u32),
    /// The hunk that touched it, when modified.
    hunk: Option<Hunk>,
    /// Where it was, for a removed one.
    base_path: &'a str,
}

impl SymbolEdit<'_> {
    fn describe(&self) -> ChangedSymbol {
        let (start, end) = self.lines;
        let span = format!("`{}` (lines {start}-{end})", self.name);
        let evidence = match (self.change, self.hunk) {
            (SymbolChange::Modified, Some(h)) => Evidence::at(
                EvidenceKind::DiffHunk,
                self.path,
                Some(h.new_start),
                format!("changed lines {}-{} fall inside {span}", h.new_start, h.new_start + h.new_len.max(1) - 1),
            ),
            (SymbolChange::Removed, _) => Evidence::at(
                EvidenceKind::SymbolSpan,
                self.base_path,
                Some(start),
                format!("`{}` existed at base (lines {start}-{end}) and is gone at head", self.name),
            ),
            _ => Evidence::at(EvidenceKind::SymbolSpan, self.path, Some(start), format!("{span} is new at head")),
        };
        ChangedSymbol {
            path: self.path.to_string(),
            name: self.name.to_string(),
            kind: self.kind.to_string(),
            change: self.change,
            confidence: Confidence::High,
            evidence: vec![evidence],
        }
    }
}

fn symbol_edits<'a>(input: &PassportInput<'a>, max_items: usize, unknowns: &mut Vec<Unknown>) -> Vec<SymbolEdit<'a>> {
    let mut out = Vec::new();
    let mut unread = 0;
    for d in input.diff {
        let head =
            (d.kind != ChangeKind::Deleted).then(|| input.head.file(&d.path)).flatten().map(|i| &input.head.files[i]);
        let base_path = d.old_path.as_deref().unwrap_or(&d.path);
        let base =
            (d.kind != ChangeKind::Added).then(|| input.base.file(base_path)).flatten().map(|i| &input.base.files[i]);
        // With one side unread, a symbol of the other side can't be called
        // new, changed or gone. A changed file can also be missing because
        // the list of files wasn't read to its end.
        let cut = |there: bool, node: Option<&FileNode>, side: &'a ChangeGraph| {
            (there && node.is_none())
                .then(|| side.left_out.iter().find(|why| *why == LIST_CUT))
                .flatten()
                .map(|why| (&d.path, why.as_str()))
        };
        let skipped = [head, base]
            .into_iter()
            .flatten()
            .find_map(|f: &FileNode| Some((&f.path, f.skipped.as_deref()?)))
            .or(cut(d.kind != ChangeKind::Deleted, head, input.head))
            .or(cut(d.kind != ChangeKind::Added, base, input.base));
        if let Some((path, why)) = skipped.or(d.unread.map(|why| (&d.path, why))) {
            unread += 1;
            if unread <= max_items {
                unknowns.push(Unknown {
                    code: "file-not-analysed".into(),
                    summary: format!("{path} was not analysed ({why}), so its symbols and imports are unknown."),
                    evidence: vec![Evidence::at(EvidenceKind::AnalysisLimit, path, None, why)],
                });
            }
            continue;
        }
        if d.binary {
            continue;
        }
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
            let (change, hunk) = if !base_names.contains(s.name.as_str()) {
                (SymbolChange::Added, None)
            } else if let Some(h) = hunk_in(&d.hunks, s.start, s.end) {
                (SymbolChange::Modified, Some(*h))
            } else {
                continue;
            };
            reported.insert((s.name.as_str(), s.kind.as_str()));
            out.push(SymbolEdit {
                path: &d.path,
                name: &s.name,
                kind: &s.kind,
                change,
                lines: (s.start, s.end),
                hunk,
                base_path,
            });
        }
        for s in base_syms {
            if !head_names.contains(s.name.as_str()) && reported.insert((s.name.as_str(), s.kind.as_str())) {
                out.push(SymbolEdit {
                    path: &d.path,
                    name: &s.name,
                    kind: &s.kind,
                    change: SymbolChange::Removed,
                    lines: (s.start, s.end),
                    hunk: None,
                    base_path,
                });
            }
        }
    }
    if unread > max_items {
        unknowns.push(Unknown {
            code: "file-not-analysed".into(),
            summary: format!("{} more changed file(s) were not analysed either.", unread - max_items),
            evidence: vec![],
        });
    }
    out
}

/// Modules the change is in or reaches, nearest first, and how many there
/// are: only the first `max_items` are described.
fn affected_modules(
    input: &PassportInput<'_>,
    files: &[ChangedFile],
    downstream: &[(u32, &str)],
    reached: &BTreeMap<&str, Reached<'_>>,
    max_items: usize,
) -> (Vec<ImpactItem>, usize) {
    // Module to its distance and the file that says so. `downstream` is
    // nearest first, so a module's first file is its nearest.
    let mut best: BTreeMap<&str, (u32, &str)> = BTreeMap::new();
    for f in files {
        best.entry(&f.module).or_insert((0, &f.path));
    }
    for &(distance, path) in downstream {
        let Some(i) = input.head.file(path) else { continue };
        best.entry(&input.head.modules[input.head.files[i].module].name).or_insert((distance, path));
    }
    let mut nearest: Vec<(u32, &str, &str)> = best.into_iter().map(|(name, (d, path))| (d, name, path)).collect();
    nearest.sort_unstable();
    let describe = |&(distance, name, path): &(u32, &str, &str)| ImpactItem {
        name: name.to_string(),
        distance,
        confidence: by_distance(distance),
        evidence: if distance == 0 {
            vec![Evidence::at(EvidenceKind::DiffPath, path, None, format!("{path} changes in this module"))]
        } else {
            reached[path].evidence()
        },
    };
    (nearest.iter().take(max_items).map(describe).collect(), nearest.len())
}

/// What to validate, most certain first, and how many targets there are:
/// only the first `opts.max_items` are described.
fn required_validation(
    input: &PassportInput<'_>,
    files: &[ChangedFile],
    reached: &BTreeMap<&str, Reached<'_>>,
    gone: &dyn Fn(&str) -> bool,
    opts: &PassportOptions,
    unknowns: &mut Vec<Unknown>,
) -> (Vec<ValidationItem>, usize) {
    let mut out = Vec::new();
    let build: Vec<&ChangedFile> = files.iter().filter(|f| is_build_file(&f.path)).collect();
    if !build.is_empty() {
        let mut names = build.iter().take(opts.max_items).map(|f| f.path.as_str()).collect::<Vec<_>>().join(", ");
        if build.len() > opts.max_items {
            names.push_str(&format!(" and {} more", build.len() - opts.max_items));
        }
        // The full-suite item stays on top.
        out.push(ValidationItem {
            target: "full test suite".into(),
            reason: format!("build configuration changed ({names}); its effect on the build is not modelled"),
            confidence: Confidence::High,
            evidence: build
                .iter()
                .take(opts.max_items)
                .map(|f| Evidence::at(EvidenceKind::Manifest, &f.path, None, "build file changed"))
                .collect(),
        });
    }
    let mut tests: Vec<(Reverse<Confidence>, &str)> = reached
        .iter()
        .filter(|(path, r)| r.is_test && !gone(path))
        .map(|(path, r)| (Reverse(by_distance(r.distance)), *path))
        .collect();
    tests.sort_unstable();
    let targets = out.len() + tests.len();
    for (Reverse(confidence), path) in tests.into_iter().take(opts.max_items) {
        let d = reached[path].distance;
        let reason = if d == 0 {
            if rivet_index::lang::is_test_path(path) {
                "test file changed".to_string()
            } else {
                "changed, and holds tests of its own".to_string()
            }
        } else {
            format!("exercises changed code {d} import{} away", if d == 1 { "" } else { "s" })
        };
        let evidence = if d == 0 {
            vec![Evidence::at(EvidenceKind::DiffPath, path, None, "changed in this change request")]
        } else {
            reached[path].evidence()
        };
        out.push(ValidationItem { target: path.to_string(), reason, confidence, evidence });
    }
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
            let (reach, _) = g.dependents(&[i], opts.max_depth);
            !reach.iter().any(|r| g.files[r.file].is_test)
        })
        .collect();
    if !untested.is_empty() {
        unknowns.push(Unknown {
            code: "no-test-found".into(),
            summary: format!(
                "No test file imports these changed files within the followed depth: {}. Tests may still cover them indirectly{}.",
                untested.iter().map(|f| f.path.as_str()).collect::<Vec<_>>().join(", "),
                if incomplete(input) { ", and not every file was read" } else { "" }
            ),
            evidence: untested.iter().map(|f| Evidence::at(EvidenceKind::DiffPath, &f.path, None, "changed")).collect(),
        });
    }
    (out, targets)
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
fn collisions(input: &PassportInput<'_>, files: &[ChangedFile], symbols: &[SymbolEdit<'_>]) -> Vec<Collision> {
    let mine: BTreeSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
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
        // Every symbol one side changed counts once for each file of the
        // other side that imports it. Those products are counted, and only
        // the few that are shown are written out.
        let uses = [
            // They change something this change's files use.
            used_by(input, oc.symbols.iter().map(|s| (s.change, s.name.as_str(), s.path.as_str())), &mine),
            // This change changes something their files use.
            used_by(input, symbols.iter().map(|s| (s.change, s.name, s.path)), &theirs),
        ];
        let n: usize = uses.iter().flatten().map(|u| u.importers.len()).sum();
        let mut shown: Vec<(Confidence, String, Evidence)> = Vec::new();
        for (side, used) in uses.iter().enumerate() {
            for change in [SymbolChange::Removed, SymbolChange::Modified] {
                let pairs =
                    used.iter().filter(|u| u.change == change).flat_map(|u| u.importers.iter().map(move |i| (u, i)));
                for (u, &(file, line)) in pairs.take(MAX_COLLISION_EVIDENCE) {
                    let (name, path, verb) = (u.name, u.path, verb(change));
                    let text = if side == 0 {
                        format!("#{} {verb} `{name}` in `{path}`, which `{file}` (changed here) imports", oc.number)
                    } else {
                        format!(
                            "This change {verb} `{name}` in `{path}`, which `{file}` (changed in #{}) imports",
                            oc.number
                        )
                    };
                    let evidence =
                        Evidence::at(EvidenceKind::ImportEdge, file, Some(line), format!("{file} imports {path}"));
                    shown.push((confidence(change), text, evidence));
                }
            }
        }
        shown.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let Some((confidence, summary, _)) = shown.first() else { continue };
        let mut summary = summary.clone();
        if n > 1 {
            summary.push_str(&format!(", and {} more", n - 1));
        }
        out.push(Collision {
            number: oc.number,
            title: oc.title.clone(),
            summary,
            confidence: *confidence,
            evidence: shown.into_iter().take(MAX_COLLISION_EVIDENCE).map(|f| f.2).collect(),
        });
    }
    // `cap` cuts the list to `max_items` and counts the rest as unknown.
    out.sort_by(|a, b| b.confidence.cmp(&a.confidence).then(a.number.cmp(&b.number)));
    out
}

const MAX_COLLISION_EVIDENCE: usize = 5;

/// A changed symbol whose file is imported by files of another change.
struct Used<'a> {
    change: SymbolChange,
    name: &'a str,
    path: &'a str,
    /// Those files, with the line of the import.
    importers: std::rc::Rc<Vec<(&'a str, u32)>>,
}

/// The symbols, in files outside `paths`, whose file is imported from
/// `paths`. Added ones can't be used yet. Sorted, without repeats.
fn used_by<'a>(
    input: &PassportInput<'a>,
    symbols: impl Iterator<Item = (SymbolChange, &'a str, &'a str)>,
    paths: &BTreeSet<&str>,
) -> Vec<Used<'a>> {
    let mut importers: HashMap<&str, std::rc::Rc<Vec<(&'a str, u32)>>> = HashMap::new();
    let mut out: Vec<Used<'a>> = Vec::new();
    for (change, name, path) in symbols {
        if change == SymbolChange::Added || paths.contains(path) {
            continue;
        }
        let found = importers.entry(path).or_insert_with(|| {
            // A file this change deletes is gone from the head graph, and its
            // symbols are all removed: who imported it is in the base graph.
            let (g, t) = match (input.head.file(path), input.base.file(path)) {
                (Some(t), _) => (input.head, t),
                (None, Some(t)) => (input.base, t),
                (None, None) => return Default::default(),
            };
            let mut v: Vec<(&str, u32)> = g
                .incoming(t)
                .map(|e| (g.files[e.from].path.as_str(), e.line))
                .filter(|(from, _)| paths.contains(from))
                .collect();
            v.sort_unstable();
            v.dedup_by(|a, b| a.0 == b.0);
            v.into()
        });
        if !found.is_empty() {
            out.push(Used { change, name, path, importers: found.clone() });
        }
    }
    let key = |u: &Used<'a>| (u.name, u.path, u.change == SymbolChange::Removed);
    out.sort_unstable_by_key(key);
    out.dedup_by_key(|u| key(u));
    out
}

const NOT_CODE: &[&str] = &["md", "txt", "rst", "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "pdf"];

/// Files that were not read, on either side.
fn unread<'a>(input: &PassportInput<'a>) -> impl Iterator<Item = (&'a FileNode, &'a str)> {
    let (base, head) = (input.base, input.head);
    base.files.iter().chain(&head.files).filter_map(|f| Some((f, f.skipped.as_deref()?)))
}

/// Code of the unknown that says part of the repository was not read.
const INCOMPLETE: &str = "graph-incomplete";

/// True when Rivet did not read all of either commit: then every count in
/// the passport is a minimum.
pub fn counts_are_minimum(p: &ChangePassport) -> bool {
    p.unknowns.iter().any(|u| u.code == INCOMPLETE)
}

/// Why nothing in a change was analysed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GaveUp {
    /// Fetching it goes over a limit.
    TooLarge,
    /// Fetching and reading it takes longer than Rivet spends on one change.
    TooSlow,
}

impl GaveUp {
    /// Code of the unknown that says so.
    fn code(self) -> &'static str {
        match self {
            GaveUp::TooLarge => "not-fetched",
            GaveUp::TooSlow => "took-too-long",
        }
    }

    /// For after "this change".
    pub fn says(self) -> &'static str {
        match self {
            GaveUp::TooLarge => "is too large to fetch",
            GaveUp::TooSlow => "takes too long",
        }
    }
}

/// Why a passport says only that the change was not analysed, if it does.
pub fn gave_up(p: &ChangePassport) -> Option<GaveUp> {
    let says = |why: &GaveUp| p.unknowns.iter().any(|u| u.code == why.code());
    [GaveUp::TooLarge, GaveUp::TooSlow].into_iter().find(says)
}

/// The passport of a change that Rivet gave up on: nothing is known about
/// what it touches, and `limit` says so in place of empty lists that would
/// read as "no impact".
pub fn not_analysed(
    repo: &RepoKey,
    number: u64,
    base_sha: &str,
    head_sha: &str,
    why: GaveUp,
    limit: &str,
) -> ChangePassport {
    let what = match why {
        GaveUp::TooLarge => "fetching it takes",
        GaveUp::TooSlow => "fetching and reading it takes",
    };
    let unknown = |code: &str, summary: String| Unknown { code: code.into(), summary, evidence: vec![] };
    ChangePassport {
        schema: PASSPORT_SCHEMA.into(),
        repo: repo.clone(),
        number: Some(number),
        base_sha: base_sha.into(),
        head_sha: head_sha.into(),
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
        unknowns: vec![unknown(
            why.code(),
            format!(
                "Rivet did not analyse this change: {what} {limit}. What it touches and what depends on it is unknown. A new push is tried again."
            ),
        )],
        stats: PassportStats::default(),
    }
}

/// True when part of either commit was not read.
fn incomplete(input: &PassportInput<'_>) -> bool {
    unread(input).next().is_some() || !(input.head.left_out.is_empty() && input.base.left_out.is_empty())
}

fn graph_unknowns(input: &PassportInput<'_>, max_items: usize, unknowns: &mut Vec<Unknown>) {
    let changed: HashSet<&str> =
        input.diff.iter().flat_map(|d| [Some(d.path.as_str()), d.old_path.as_deref()]).flatten().collect();
    // Changed files that were not read are listed one by one already.
    let others: BTreeMap<&str, &str> =
        unread(input).map(|(f, why)| (f.path.as_str(), why)).filter(|(path, _)| !changed.contains(path)).collect();
    let mut gaps: Vec<&str> = [input.base, input.head].iter().flat_map(|g| &g.left_out).map(String::as_str).collect();
    gaps.sort_unstable();
    gaps.dedup();
    if !others.is_empty() || !gaps.is_empty() {
        let files = format!("{} unchanged file(s) were not analysed", others.len());
        let what: Vec<&str> = (!others.is_empty()).then_some(files.as_str()).into_iter().chain(gaps).collect();
        // First, since only the first few are shown in a check run.
        let gap = Unknown {
            code: INCOMPLETE.into(),
            summary: format!(
                "Rivet did not read all of this repository: {}. What depends on the change through the unread part is missing from this passport.",
                what.join("; ")
            ),
            evidence: others
                .iter()
                .take(max_items)
                .map(|(path, why)| Evidence::at(EvidenceKind::AnalysisLimit, path, None, *why))
                .collect(),
        };
        unknowns.insert(0, gap);
    }
    let changed: HashSet<&str> = input.diff.iter().map(|d| d.path.as_str()).collect();
    let g = input.head;
    let unresolved: Vec<_> = g.unresolved.iter().filter(|u| changed.contains(g.files[u.file].path.as_str())).collect();
    let evidence = unresolved
        .iter()
        .take(max_items)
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
            evidence,
        });
    }
    let notes: Vec<Evidence> = input
        .diff
        .iter()
        .filter_map(|d| g.files[g.file(&d.path)?].analysis.as_ref().map(|a| (d, a)))
        .flat_map(|(d, a)| a.notes.iter().map(|n| Evidence::at(EvidenceKind::AnalysisLimit, &d.path, None, n.clone())))
        .take(max_items)
        .collect();
    if !notes.is_empty() {
        unknowns.push(Unknown {
            code: "analysis-limit".into(),
            summary: "Some constructs in changed files cannot be followed by static analysis.".into(),
            evidence: notes,
        });
    }
    let other: Vec<&FileDiff> = input
        .diff
        .iter()
        .filter(|d| {
            let ext = d.path.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
            rivet_index::lang::Language::from_path(&d.path).is_none()
                && !is_build_file(&d.path)
                && !NOT_CODE.contains(&ext.as_str())
        })
        .collect();
    if !other.is_empty() {
        unknowns.push(Unknown {
            code: "unanalysed-files".into(),
            summary: format!(
                "{} changed file(s) are in formats Rivet does not analyse; their impact is not traced.",
                other.len()
            ),
            evidence: other
                .iter()
                .take(max_items)
                .map(|d| {
                    let what = if d.binary { "binary, or over 1 MiB" } else { "format not analysed" };
                    Evidence::at(EvidenceKind::DiffPath, &d.path, None, what)
                })
                .collect(),
        });
    }
}

/// Cuts the lists to `max`. Some were never written out in full, so how long
/// each would be comes from `totals` and `modules`.
fn cap(p: &mut ChangePassport, max: usize, totals: &PassportTotals, modules: usize) {
    let mut cut = Vec::new();
    macro_rules! trim {
        ($field:ident, $total:expr, $label:expr) => {
            let total = $total as usize;
            if total > max {
                cut.push(format!("{} of {total} {}", total - max, $label));
                p.$field.truncate(max);
            }
        };
    }
    trim!(changed_files, totals.files_changed, "changed files");
    trim!(changed_symbols, totals.symbols_changed, "changed symbols");
    trim!(affected_modules, modules, "affected modules");
    trim!(downstream_consumers, totals.downstream_consumers, "downstream consumers");
    trim!(required_validation, totals.validation_targets, "validation items");
    trim!(collisions, p.collisions.len(), "possible collisions");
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
            base: base.into_iter().map(Some).collect(),
            base_ran_others: false,
            passed_here,
            flaky_elsewhere,
        }
    }

    #[test]
    fn failures_are_explained_in_order() {
        let running = |other| vec![Some(other), None];
        let others = |f| FailureFacts { base_ran_others: true, ..f };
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
            // Two of that name, and one is not done yet.
            (
                FailureFacts { base: running(CiConclusion::Success), ..facts(None, 0, 0) },
                "Cause unknown",
                Confidence::Low,
            ),
            (
                FailureFacts { base: running(CiConclusion::Failure), ..facts(None, 0, 0) },
                "Cause unknown",
                Confidence::Low,
            ),
            (others(facts(Some(CiConclusion::Success), 0, 0)), "Cause unknown: it sums up", Confidence::Low),
            (others(facts(Some(CiConclusion::Failure), 0, 0)), "Cause unknown: it sums up", Confidence::Low),
            (others(facts(Some(CiConclusion::Success), 1, 0)), "Flaky: it both passed", Confidence::High),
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
    fn the_hunk_in_a_span_is_the_first_that_touches_it() {
        // Insertions, deletions and edits, close enough to meet every edge.
        let hunks = [hunk(0, 0), hunk(3, 2), hunk(6, 0), hunk(7, 1), hunk(9, 0), hunk(12, 5), hunk(20, 0)];
        for start in 0..25 {
            for end in start..25 {
                let first = hunks.iter().find(|h| touches(h, start, end));
                assert_eq!(hunk_in(&hunks, start, end), first, "{start}-{end}");
            }
        }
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
        let totals = p.list_totals();
        cap(&mut p, 3, &totals, 0);
        assert_eq!(p.changed_files.len(), 3);
        assert_eq!(p.downstream_consumers.len(), 3);
        assert_eq!(p.unknowns.len(), 1);
        assert_eq!(p.unknowns[0].code, "list-truncated");
        assert_eq!(p.unknowns[0].summary, "Lists were cut to 3 items: 2 of 5 changed files not shown.");
        let totals = p.list_totals();
        cap(&mut p, 3, &totals, 0);
        assert_eq!(p.unknowns.len(), 1, "nothing more to cut, nothing more said");
    }
}
