//! Evidence and confidence: every Rivet finding says why it is believed
//! and how strongly.

use serde::{Deserialize, Serialize};

/// How strongly a finding is supported. Ordered from weakest to strongest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    /// A heuristic hint; treat as a lead to check, not a fact.
    Low,
    /// Follows from evidence through an indirect chain (for example two
    /// import hops) or a convention that usually holds.
    Medium,
    /// Follows directly from parsed repository content.
    High,
    /// Read straight from Git or the provider (a changed path, a status).
    Certain,
}

/// What kind of observation supports a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// A path in the diff between base and head.
    DiffPath,
    /// A hunk of changed lines.
    DiffHunk,
    /// A symbol's line span in a file.
    SymbolSpan,
    /// An import statement linking two files.
    ImportEdge,
    /// A naming or directory convention (for example `tests/`).
    PathConvention,
    /// A manifest file such as `Cargo.toml` or `package.json`.
    Manifest,
    /// Another open change request's recorded changes.
    ChangeRequest,
    /// A limit of the analysis itself (size cap, depth cap, unsupported
    /// language).
    AnalysisLimit,
    /// A CI check result reported by the provider.
    CiResult,
}

/// One observation, with where it was seen.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Evidence {
    /// What kind of observation this is.
    pub kind: EvidenceKind,
    /// Repository-relative path it was seen in, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 1-based line, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// Plain description.
    pub detail: String,
}

impl Evidence {
    /// Evidence tied to a path.
    pub fn at(kind: EvidenceKind, path: &str, line: Option<u32>, detail: impl Into<String>) -> Self {
        Evidence { kind, path: Some(path.to_string()), line, detail: detail.into() }
    }

    /// Evidence with no location.
    pub fn note(kind: EvidenceKind, detail: impl Into<String>) -> Self {
        Evidence { kind, path: None, line: None, detail: detail.into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confidence_orders_and_serializes() {
        assert!(Confidence::Low < Confidence::Medium && Confidence::High < Confidence::Certain);
        assert_eq!(serde_json::to_string(&Confidence::High).unwrap(), "\"high\"");
        let e = Evidence::note(EvidenceKind::AnalysisLimit, "x");
        assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"kind":"analysis_limit","detail":"x"}"#);
    }
}
