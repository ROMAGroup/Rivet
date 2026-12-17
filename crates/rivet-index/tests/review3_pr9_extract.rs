//! Third independent review of #9 (lexical extraction), at head d52633d.
//! Goes in `crates/rivet-index/tests/`. Reviewer session
//! session_01DUMY7osrjYH9CbW8zmBWBo.
//!
//! FAIL on the head (two misreads of ordinary Rust, no note either way):
//! - `rv3_impl_headers_with_array_types_are_impls`: the impl body is the
//!   next `{` or `;` (`Stops::brace_or_semi`), so the `;` inside `[T; N]`
//!   or `-> [u8; 2]` ends the header. The impl is dropped and its methods
//!   lose their `Type::` prefix.
//! - `rv3_const_generic_parameters_are_not_const_items`: `const` reads an
//!   item wherever `const NAME:` appears, so `<const N: usize>` in a fn,
//!   struct or impl header becomes a `const` symbol `N`.
//!
//! Pass on the head, and fail when bracket matching ignores the closer's
//! kind (`rposition` matching any opener), which no test caught:
//! - `rv3_closers_match_their_own_kind`.

use rivet_index::extract::extract;
use rivet_index::lang::Language;

fn symbols(src: &str) -> Vec<(String, String, u32, u32)> {
    extract(Language::Rust, src).symbols.into_iter().map(|s| (s.name, s.kind, s.start, s.end)).collect()
}

fn owned(v: &[(&str, &str, u32, u32)]) -> Vec<(String, String, u32, u32)> {
    v.iter().map(|(n, k, s, e)| (n.to_string(), k.to_string(), *s, *e)).collect()
}

#[test]
fn rv3_impl_headers_with_array_types_are_impls() {
    let src = "impl<const N: usize> Wrap for Buf<[u8; N]> {\n    fn wrap() {}\n}\n\
               impl Foo<[u8; 3]> for Bar {\n    fn foo() {}\n}\n\
               impl<F> Run for Job<F> where F: Fn(u8) -> [u8; 2] {\n    fn run() {}\n}\n";
    let got: Vec<_> = symbols(src).into_iter().filter(|s| s.1 != "const").collect();
    assert_eq!(
        got,
        owned(&[
            ("Buf", "impl", 1, 3),
            ("Buf::wrap", "fn", 2, 2),
            ("Bar", "impl", 4, 6),
            ("Bar::foo", "fn", 5, 5),
            ("Job", "impl", 7, 9),
            ("Job::run", "fn", 8, 8),
        ])
    );
}

#[test]
fn rv3_const_generic_parameters_are_not_const_items() {
    let src = "fn f<const N: usize>() {}\n\
               struct S<T, const M: usize>([T; M]);\n\
               const LIMIT: usize = 4;\n";
    let consts: Vec<_> = symbols(src).into_iter().filter(|s| s.1 == "const").collect();
    assert_eq!(consts, owned(&[("LIMIT", "const", 3, 3)]));
}

#[test]
fn rv3_closers_match_their_own_kind() {
    // `}` closes the `{` and the `(` left open inside it; the later `)`
    // has no opener left, so `f` after it is still a top-level fn.
    let src = "mod m { fn a() { let x = (1; }\n}\n) fn f() {}\n";
    let got = symbols(src);
    assert!(got.iter().any(|s| s.0 == "f" && s.1 == "fn"), "{got:?}");
    assert!(got.iter().any(|s| s.0 == "m::a"), "{got:?}");
}
