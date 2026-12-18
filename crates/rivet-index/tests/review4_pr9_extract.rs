//! Fourth independent review of #9 (lexical extraction), at head 76ef89d.
//! Goes in `crates/rivet-index/tests/`. Reviewer session
//! session_01DUMY7pPhMLkiJ7iBEwp4vV.
//!
//! Passes on the head. Fails when the impl arm takes any item end as its
//! body (dropping `.filter(|&b| toks[b].is_p('{'))`), which no test caught:
//! a bodiless impl then opens a scope that swallows the next item.

use rivet_index::extract::extract;
use rivet_index::lang::Language;

fn names(src: &str) -> Vec<String> {
    extract(Language::Rust, src).symbols.into_iter().map(|s| s.name).collect()
}

#[test]
fn rv4_impl_without_a_body_is_not_an_impl() {
    assert_eq!(names("impl Foo for Bar;\nfn after() {}\n"), vec!["after"]);
    assert_eq!(names("mod m { impl X for Y }\nfn after() {}\n"), vec!["m", "after"]);
}
