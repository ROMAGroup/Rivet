//! The Change Passport: one change request's engineering impact record.
//! Versioned interface (`rivet.change-passport/1`); see `INTERFACES.md`.

use crate::finding::{Confidence, Evidence};
use crate::repo::RepoKey;
use serde::{Deserialize, Serialize};

/// Schema id written into every passport. Bump on any breaking change.
pub const PASSPORT_SCHEMA: &str = "rivet.change-passport/1";

/// How a path changed between base and head.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    /// New file.
    Added,
    /// Content or mode changed.
    Modified,
    /// File removed.
    Deleted,
    /// Moved, maybe with edits; `old_path` says from where.
    Renamed,
    /// Copied from `old_path`.
    Copied,
    /// File type changed (for example file to symlink).
    TypeChanged,
}

/// One changed path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// Path at head (or at base, for a deletion).
    pub path: String,
    /// Previous path for renames and copies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    /// How it changed.
    pub kind: ChangeKind,
    /// Detected language, if Rivet analyses it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Module (crate, package) the path belongs to.
    pub module: String,
    /// True when the path is a test by convention or holds inline tests.
    pub is_test: bool,
    /// Lines added and removed, from the diff.
    pub lines_added: u32,
    /// Lines removed.
    pub lines_removed: u32,
}

/// What happened to a symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolChange {
    /// Exists only at head.
    Added,
    /// Exists at both, and changed lines fall inside it.
    Modified,
    /// Exists only at base.
    Removed,
}

/// A changed symbol with the hunk that touched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedSymbol {
    /// File the symbol is in.
    pub path: String,
    /// Qualified name, for example `Store::open`.
    pub name: String,
    /// Symbol kind as the extractor names it (`fn`, `struct`, `class`...).
    pub kind: String,
    /// What happened to it.
    pub change: SymbolChange,
    /// How sure Rivet is.
    pub confidence: Confidence,
    /// Why.
    pub evidence: Vec<Evidence>,
}

/// A module, file or test linked to the change, with why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactItem {
    /// Module name or repository-relative path.
    pub name: String,
    /// Import hops from a changed file; 0 for a changed file itself.
    pub distance: u32,
    /// How sure Rivet is.
    pub confidence: Confidence,
    /// Why.
    pub evidence: Vec<Evidence>,
}

/// Another open change request that touches overlapping code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedChange {
    /// Its number.
    pub number: u64,
    /// Its title.
    pub title: String,
    /// Paths both change.
    pub shared_paths: Vec<String>,
    /// Modules both change, beyond the shared paths.
    pub shared_modules: Vec<String>,
    /// How sure Rivet is.
    pub confidence: Confidence,
}

/// Another open change request whose edits may clash with this one's in
/// meaning, without touching the same file: one changes code the other
/// depends on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collision {
    /// Its number.
    pub number: u64,
    /// Its title.
    pub title: String,
    /// What may clash, in plain words.
    pub summary: String,
    /// How sure Rivet is.
    pub confidence: Confidence,
    /// Why.
    pub evidence: Vec<Evidence>,
}

/// A validation step the change needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationItem {
    /// What to run: a test file path, or `full-suite` for broad testing.
    pub target: String,
    /// Why it is needed.
    pub reason: String,
    /// How sure Rivet is that it is relevant.
    pub confidence: Confidence,
    /// Why.
    pub evidence: Vec<Evidence>,
}

/// Something Rivet could not establish. Unknowns are never dropped: a
/// passport with unknowns must not be read as complete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unknown {
    /// Short stable code, for example `unsupported-language`.
    pub code: String,
    /// What is unknown, in plain words.
    pub summary: String,
    /// Where it came from.
    pub evidence: Vec<Evidence>,
}

/// How the passport was computed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassportStats {
    /// Files in the head tree that Rivet analysed.
    pub files_indexed: u32,
    /// Analyses served from the content-addressed cache.
    pub cache_hits: u32,
    /// Analyses computed in this run.
    pub cache_misses: u32,
    /// Wall-clock time to compute, milliseconds.
    pub duration_ms: u64,
    /// Whole-change totals, counted before lists are cut to size. Zero in
    /// passports stored before they were recorded.
    #[serde(default)]
    pub totals: PassportTotals,
}

/// How big the change is, whatever the lists kept.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassportTotals {
    /// Changed files.
    pub files_changed: u32,
    /// Lines added across all changed files.
    pub lines_added: u32,
    /// Lines removed across all changed files.
    pub lines_removed: u32,
    /// Changed symbols.
    pub symbols_changed: u32,
    /// Downstream consumers.
    pub downstream_consumers: u32,
    /// Validation targets.
    pub validation_targets: u32,
}

impl ChangePassport {
    /// Totals counted from the lists as they stand: the whole change
    /// before the lists are cut, only what was kept after.
    pub fn list_totals(&self) -> PassportTotals {
        let n = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
        PassportTotals {
            files_changed: n(self.changed_files.len()),
            lines_added: self.changed_files.iter().fold(0, |a, f| a.saturating_add(f.lines_added)),
            lines_removed: self.changed_files.iter().fold(0, |a, f| a.saturating_add(f.lines_removed)),
            symbols_changed: n(self.changed_symbols.len()),
            downstream_consumers: n(self.downstream_consumers.len()),
            validation_targets: n(self.required_validation.len()),
        }
    }
}

/// One change request's engineering impact record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePassport {
    /// Always [`PASSPORT_SCHEMA`].
    pub schema: String,
    /// Repository.
    pub repo: RepoKey,
    /// Change request number, when computed for one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    /// Base commit compared against.
    pub base_sha: String,
    /// Head commit analysed.
    pub head_sha: String,
    /// Changed paths.
    pub changed_files: Vec<ChangedFile>,
    /// Changed symbols in analysed languages.
    pub changed_symbols: Vec<ChangedSymbol>,
    /// Modules containing changes or depending on them.
    pub affected_modules: Vec<ImpactItem>,
    /// Files that import changed files, directly or through others.
    pub downstream_consumers: Vec<ImpactItem>,
    /// Open change requests with overlapping changes.
    pub related_changes: Vec<RelatedChange>,
    /// Architectural constraints that apply. None are configurable yet.
    pub constraints: Vec<String>,
    /// Validation the change needs.
    pub required_validation: Vec<ValidationItem>,
    /// Finished CI checks on the head commit, failures first.
    pub completed_validation: Vec<ValidationItem>,
    /// CI checks that failed on earlier changes to the same modules, most
    /// at risk first. Empty in passports stored before it was recorded.
    #[serde(default)]
    pub ci_risk: Vec<ValidationItem>,
    /// Why each failed CI check on the head commit failed, as far as Rivet
    /// can tell: flaky, already failing on the base, or likely this change.
    #[serde(default)]
    pub ci_failures: Vec<ValidationItem>,
    /// Open change requests that may clash in meaning: one changes a symbol
    /// in a file the other's changed files import. Empty in passports
    /// stored before it was recorded.
    #[serde(default)]
    pub collisions: Vec<Collision>,
    /// What Rivet could not establish.
    pub unknowns: Vec<Unknown>,
    /// How it was computed.
    pub stats: PassportStats,
}
