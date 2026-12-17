//! Hand-over tests for Rivet PR #9: wrong symbols or imports on common
//! real syntax. Drop into crates/rivet-index/tests/.

use rivet_index::extract::extract;
use rivet_index::lang::Language;

fn syms(lang: Language, src: &str) -> Vec<(String, String, u32, u32)> {
    extract(lang, src).symbols.into_iter().map(|s| (s.name, s.kind, s.start, s.end)).collect()
}

fn specs(lang: Language, src: &str) -> Vec<String> {
    extract(lang, src).imports.into_iter().map(|i| i.spec).collect()
}

/// rust.rs:125-133: `impl Trait` in argument or return position is taken
/// for an `impl` block: head yields `f::Display` and `g::Iterator` as
/// `impl` symbols and qualifies items in the body under them.
#[test]
fn rust_impl_trait_in_signatures_is_not_an_impl_block() {
    let src = "fn f(x: impl Display) {\n    fn inner() {}\n}\nfn g() -> impl Iterator<Item = u8> {\n    std::iter::empty()\n}\n";
    let got = syms(Language::Rust, src);
    let want: Vec<(String, String, u32, u32)> = [("f", "fn", 1, 3), ("f::inner", "fn", 2, 2), ("g", "fn", 4, 6)]
        .iter()
        .map(|(n, k, a, b)| (n.to_string(), k.to_string(), *a, *b))
        .collect();
    assert_eq!(got, want);
}

/// lex.rs:203-206 with `Cursor::quoted`: JS `'` and `"` strings run across
/// newlines, so an apostrophe in JSX text (.jsx/.tsx are lexed as JS)
/// swallows the following lines. Head misses `./b`.
#[test]
fn jsx_apostrophe_does_not_hide_following_imports() {
    let src = "const a = () => <p>Don't do that</p>;\nimport b from './b';\nexport function after() {}\n";
    assert_eq!(specs(Language::JavaScript, src), ["./b"]);
    assert_eq!(syms(Language::TypeScript, src).iter().filter(|s| s.0 == "after").count(), 1);
}

/// lex.rs:93-95 via `python_string(.., raw)`: in Python a backslash still
/// escapes the quote inside a raw string (`r"\""` is one string), but the
/// lexer ends it at the escaped quote and the rest of the file is read as
/// one string. Head finds no import and no def.
#[test]
fn python_raw_string_with_escaped_quote_ends_in_the_right_place() {
    for src in [
        "QUOTE = re.compile(r\"[\\\"']\")\nimport os\ndef after(): pass\n",
        "p = r'\\''\nimport os\ndef after(): pass\n",
    ] {
        assert_eq!(specs(Language::Python, src), ["os"], "{src:?}");
        assert_eq!(syms(Language::Python, src).len(), 1, "{src:?}");
    }
}

/// python.rs:17-20: a def's end is the *start* line of its last token, so
/// a function ending in a multi-line string (a docstring-only stub, a
/// returned SQL query) ends too early and edits to its last lines map to
/// no symbol. Head says f ends on line 2.
#[test]
fn python_def_ending_in_multiline_string_spans_the_string() {
    let src = "def f():\n    return \"\"\"a\nb\nc\"\"\"\ndef g(): pass\n";
    let got = syms(Language::Python, src);
    assert_eq!(got[0], ("f".to_string(), "def".to_string(), 1, 4));
}
