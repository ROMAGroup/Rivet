//! Per-file analysis: symbols and imports, by language.
//!
//! Extraction is lexical (a tokenizer plus structural matching), so it is
//! fast, deterministic and never runs project code. It does not type-check
//! or expand macros; what it cannot see it reports as a note, and the
//! passport carries those notes as unknowns.

mod js;
mod jsx;
pub mod lex;
mod python;
mod rust;

use crate::lang::Language;
use serde::{Deserialize, Serialize};

/// Bump when extraction output changes, so cached results are recomputed.
/// 3: results are limited in size. 4: JSX text is not code.
pub const EXTRACTOR_VERSION: u32 = 4;

/// Tokens read from one file. Code has about one per four bytes, so a file
/// of the largest size Rivet reads stays well below.
const MAX_TOKENS: usize = 400_000;
/// Longest qualified name or import path kept.
const MAX_TEXT: usize = 1000;
/// Memory one file's results may take: [`FACTS_PER_BYTE`] for each byte of
/// source, [`MIN_FACTS`] more for small files, never over [`MAX_FACTS`].
/// Every definition of an ordinary length fits.
const FACTS_PER_BYTE: usize = 32;
const MIN_FACTS: usize = 64 * 1024;
const MAX_FACTS: usize = 8 * 1024 * 1024;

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
    /// True when the file holds more than Rivet keeps for one file. Nothing
    /// else is recorded then: half a list would read as the whole one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub too_large: bool,
}

impl Extraction {
    /// About how many bytes of memory this takes.
    pub fn cost(&self) -> usize {
        let mut b = Budget { left: usize::MAX, ..Budget::default() };
        b.spend(self);
        usize::MAX - b.left
    }
}

/// What one file's results may still take, checked while they are made.
#[derive(Debug, Default)]
struct Budget {
    left: usize,
    symbols: usize,
    imports: usize,
    notes: usize,
}

impl Budget {
    fn new(src: &str) -> Budget {
        Budget { left: (MIN_FACTS + FACTS_PER_BYTE * src.len()).min(MAX_FACTS), ..Budget::default() }
    }

    /// Counts what `out` gained since the last call. False when that is more
    /// than is left, or longer than Rivet keeps.
    fn spend(&mut self, out: &Extraction) -> bool {
        // The structs, their short strings and the allocator's overhead.
        const ITEM: usize = 128;
        const NAME: usize = 48;
        let symbols = out.symbols[self.symbols..].iter().map(|s| (ITEM, s.name.len()));
        let imports = out.imports[self.imports..]
            .iter()
            .map(|i| (ITEM + i.names.iter().map(|n| NAME + n.len()).sum::<usize>(), i.spec.len()));
        let notes = out.notes[self.notes..].iter().map(|n| (NAME, n.len()));
        let mut fits = true;
        for (fixed, text) in symbols.chain(imports).chain(notes) {
            fits &= text <= MAX_TEXT && fixed + text <= self.left;
            self.left = self.left.saturating_sub(fixed + text);
        }
        (self.symbols, self.imports, self.notes) = (out.symbols.len(), out.imports.len(), out.notes.len());
        fits
    }
}

/// Analyses one file's content. JavaScript may hold JSX; for a `.tsx` file
/// use [`extract_file`].
pub fn extract(lang: Language, src: &str) -> Extraction {
    extract_file(lang, lang == Language::JavaScript, src)
}

/// As [`extract`]; `jsx` says whether JavaScript or TypeScript may hold JSX
/// ([`crate::lang::may_hold_jsx`]). In plain TypeScript `<T>x` is a cast.
pub fn extract_file(lang: Language, jsx: bool, src: &str) -> Extraction {
    let syntax = match lang {
        Language::Rust => lex::Syntax::Rust,
        Language::Python => lex::Syntax::Python,
        Language::JavaScript | Language::TypeScript if jsx => lex::Syntax::Jsx,
        Language::JavaScript | Language::TypeScript => lex::Syntax::Js,
    };
    let toks = lex::lex_up_to(src, syntax, MAX_TOKENS);
    let mut budget = Budget::new(src);
    let found = match lang {
        _ if toks.len() > MAX_TOKENS => None,
        Language::Rust => rust::extract(&toks, &mut budget),
        Language::Python => python::extract(&toks, &mut budget),
        Language::JavaScript | Language::TypeScript => js::extract(&toks, &mut budget),
    };
    found.unwrap_or_else(|| Extraction { too_large: true, ..Extraction::default() })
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

    /// Stopping at the end would give the same answer after holding it all.
    #[test]
    fn extraction_stops_where_the_budget_runs_out() {
        let n = 5000;
        let long = "A".repeat(900);
        let stopped = |lang, syntax, src: String| {
            let toks = lex::lex(&src, syntax);
            let mut b = Budget { left: 100_000, ..Budget::default() };
            let got = match lang {
                Language::Rust => rust::extract(&toks, &mut b),
                Language::Python => python::extract(&toks, &mut b),
                _ => js::extract(&toks, &mut b),
            };
            assert!(got.is_none());
            b.symbols + b.imports
        };
        use lex::Syntax::{Js, Python, Rust};
        let members = [
            stopped(Language::JavaScript, Js, format!("class {long}{{{}}}", "m(){}".repeat(n))),
            stopped(Language::Python, Python, format!("class {long}:\n{}", " def m():0\n".repeat(n))),
            stopped(Language::Rust, Rust, format!("mod {long}{{{}}}", "fn m(){}".repeat(n))),
        ];
        assert!(members.iter().all(|k| *k < 120), "{members:?}");
        // One statement with many paths: stopped inside it.
        assert_eq!(stopped(Language::Rust, Rust, format!("use {long}::{{{}}};", "b,".repeat(n))), 0);
        assert_eq!(lex::lex_up_to("a;a;a;", Js, 3).len(), 4);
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
