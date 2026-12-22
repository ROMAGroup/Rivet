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
pub const EXTRACTOR_VERSION: u32 = 2;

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
    // Openers of each kind on the stack. A closer whose kind has none is
    // skipped without a scan: every scan that finds its opener removes what
    // it passed over, so the whole match stays linear.
    let slot = |c: char| match c {
        '{' => 0,
        '(' => 1,
        _ => 2,
    };
    let mut open = [0usize; 3];
    for (i, t) in toks.iter().enumerate() {
        match t.kind {
            lex::Kind::Punct(c @ ('{' | '(' | '[')) => {
                open[slot(c)] += 1;
                stack.push((i, c));
            }
            lex::Kind::Punct(c @ ('}' | ')' | ']')) => {
                let want = match c {
                    '}' => '{',
                    ')' => '(',
                    _ => '[',
                };
                if open[slot(want)] == 0 {
                    continue;
                }
                if let Some(pos) = stack.iter().rposition(|(_, o)| *o == want) {
                    for (j, o) in stack.drain(pos..) {
                        open[slot(o)] -= 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn closes(src: &str) -> Vec<usize> {
        match_brackets(&lex::lex(src, lex::Syntax::Rust))
    }

    #[test]
    fn brackets_match_by_kind_and_unclosed_ones_run_to_the_end() {
        // ( [ { } ] )  and a stray ] that matches nothing
        assert_eq!(closes("( [ { } ] ) ]"), vec![5, 4, 3, usize::MAX, usize::MAX, usize::MAX, usize::MAX]);
        // A closer with an opener further down closes everything above it.
        assert_eq!(closes("{ ( [ }"), vec![3, 3, 3, usize::MAX]);
        assert_eq!(closes("( {"), vec![1, 1]);
    }

    #[test]
    fn closers_whose_openers_were_used_up_are_not_searched_for() {
        // A matched pair first, then many openers of another kind and
        // closers of the first: each closer must not scan the stack.
        let n = 64 * 1024;
        let src = format!("{{}} {} {}", "( ".repeat(n), "} ".repeat(n));
        let started = std::time::Instant::now();
        let out = closes(&src);
        assert_eq!(out[0], 1);
        assert!(out[2..2 + n].iter().all(|&c| c == out.len() - 1), "unclosed ( run to the end");
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
    }
}
