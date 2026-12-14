//! Per-file analysis: symbols and imports, by language.
//!
//! Extraction is lexical (a tokenizer plus structural matching), so it is
//! fast, deterministic and never runs project code. It does not type-check
//! or expand macros; what it cannot see it reports as a note, and the
//! passport carries those notes as unknowns.

mod js;
pub mod lex;
mod python;
mod rust;

use crate::lang::Language;
use serde::{Deserialize, Serialize};

/// Bump when extraction output changes, so cached results are recomputed.
pub const EXTRACTOR_VERSION: u32 = 1;

/// A named definition and its lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Symbol {
    /// Qualified name, for example `Store::open` or `Uploader.retry`.
    pub name: String,
    /// `fn`, `struct`, `class`, `def`, `const`...
    pub kind: String,
    /// First line, 1-based.
    pub start: u32,
    /// Last line, inclusive.
    pub end: u32,
}

/// How an import was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportKind {
    /// `use`, `import`, `from ... import`, `require(...)`.
    Static,
    /// A path used in code without an import (Rust `crate::a::f()`).
    PathRef,
    /// Rust `mod name;`: the file declares a child module.
    ModDecl,
    /// `import('...')` with a literal specifier.
    Dynamic,
}

/// One import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    /// As written: `crate::a::b`, `..pkg.mod`, `./x`.
    pub spec: String,
    /// Names imported from it (Python `from x import a, b`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    /// Line of the import.
    pub line: u32,
    /// How it was written.
    pub kind: ImportKind,
}

/// Everything Rivet records about one file's content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extraction {
    /// Definitions.
    pub symbols: Vec<Symbol>,
    /// Imports and module references.
    pub imports: Vec<Import>,
    /// True when the file holds tests itself (Rust `#[test]`).
    pub has_inline_tests: bool,
    /// Things extraction could not follow, in plain words.
    pub notes: Vec<String>,
}

/// Analyses one file's content.
pub fn extract(lang: Language, src: &str) -> Extraction {
    match lang {
        Language::Rust => rust::extract(src),
        Language::Python => python::extract(src),
        Language::JavaScript | Language::TypeScript => js::extract(src),
    }
}

/// Index of the matching closer for every opening `{`, `(` and `[`.
/// Openers left unclosed map to the last token; stray closers are skipped.
pub(crate) fn match_brackets(toks: &[lex::Tok]) -> Vec<usize> {
    let last = toks.len().saturating_sub(1);
    let mut out = vec![usize::MAX; toks.len()];
    let mut stack: Vec<(usize, char)> = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            lex::Kind::Punct(c @ ('{' | '(' | '[')) => stack.push((i, c)),
            lex::Kind::Punct(c @ ('}' | ')' | ']')) => {
                let open = match c {
                    '}' => '{',
                    ')' => '(',
                    _ => '[',
                };
                if let Some(pos) = stack.iter().rposition(|(_, o)| *o == open) {
                    for (j, _) in stack.drain(pos..) {
                        out[j] = i;
                    }
                }
            }
            _ => {}
        }
    }
    for (j, _) in stack {
        out[j] = last;
    }
    out
}
