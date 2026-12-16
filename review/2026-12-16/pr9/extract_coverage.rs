//! Hand-over tests for Rivet PR #9: key lines that no test in the PR
//! catches when broken (sabotage runs). All pass on the head.

use rivet_index::extract::lex::{Syntax, lex};
use rivet_index::extract::{ImportKind, extract};
use rivet_index::lang::Language;

fn idents(src: &str, s: Syntax) -> Vec<String> {
    lex(src, s).into_iter().filter_map(|t| t.ident().map(String::from)).collect()
}

fn imports(lang: Language, src: &str) -> Vec<(String, ImportKind)> {
    extract(lang, src).imports.into_iter().map(|i| (i.spec, i.kind)).collect()
}

fn names(lang: Language, src: &str) -> Vec<String> {
    extract(lang, src).symbols.into_iter().map(|s| s.name).collect()
}

#[test]
fn python_triple_quotes_hold_their_own_quote_char() {
    assert_eq!(idents("s = '''it's'''\nimport os", Syntax::Python), ["s", "import", "os"]);
    assert_eq!(idents("s = \"\"\"say \"hi\" now\"\"\"\nx", Syntax::Python), ["s", "x"]);
}

#[test]
fn escapes_do_not_end_strings() {
    assert_eq!(idents("let s = \"a\\\"b\"; fn f() {}", Syntax::Rust), ["let", "s", "fn", "f"]);
    assert_eq!(idents("const s = 'a\\'b'; x", Syntax::Js), ["const", "s", "x"]);
}

#[test]
fn js_division_after_values_and_slash_inside_regex_class() {
    assert_eq!(idents("a = 1 / 2 / c; d", Syntax::Js), ["a", "c", "d"]);
    assert_eq!(idents("a = 'x' / 2 / c; d", Syntax::Js), ["a", "c", "d"]);
    assert_eq!(idents("r = /[/]x/; d", Syntax::Js), ["r", "d"]);
}

#[test]
fn rust_mod_decl_inside_inline_mod_lives_below_it() {
    let got = imports(Language::Rust, "mod a {\n    mod b;\n}\nfn f() { mod c; }\n");
    assert_eq!(got, [("a::b".to_string(), ImportKind::ModDecl), ("c".to_string(), ImportKind::ModDecl)]);
}

#[test]
fn rust_paths_inside_inline_mods_are_rebased_or_dropped() {
    let src = "mod a {\n    use super::x;\n    use super::super::y;\n    use self::z;\n    use crate::w;\n    fn f() { super::p::q(); }\n}\n";
    let got = imports(Language::Rust, src);
    assert_eq!(
        got,
        [
            ("super::y".to_string(), ImportKind::Static),
            ("crate::w".to_string(), ImportKind::Static),
        ]
    );
}

#[test]
fn rust_path_refs_skip_std_single_segments_and_inner_segments() {
    let got = imports(Language::Rust, "fn f() { std::mem::take(x); core::x::y(); a::b(); v.collect::<V>(); <T as x::Y>::z(); }");
    assert_eq!(
        got,
        [("a::b".to_string(), ImportKind::PathRef), ("x::Y".to_string(), ImportKind::PathRef)]
    );
}

#[test]
fn rust_nested_fns_and_unions_and_path_attr() {
    assert_eq!(names(Language::Rust, "fn outer() {\n    fn inner() {}\n}"), ["outer", "outer::inner"]);
    assert_eq!(names(Language::Rust, "let union = 1; union U { a: u8 }"), ["U"]);
    let x = extract(Language::Rust, "#[path = \"x.rs\"]\nmod m;\n");
    assert_eq!(x.notes.len(), 1, "{:?}", x.notes);
}

#[test]
fn rust_impl_name_skips_fn_arrows_in_generics() {
    assert_eq!(names(Language::Rust, "impl<F: Fn() -> X> Run for Wrap<F> {}"), ["Wrap"]);
}

#[test]
fn rust_multiline_const_struct_literal_spans_to_its_semicolon() {
    let x = extract(Language::Rust, "const CFG: Config = Config {\n    a: 1,\n    b: 2,\n};\n");
    assert_eq!((x.symbols[0].start, x.symbols[0].end), (1, 4));
}

#[test]
fn python_continuations_and_computed_imports() {
    assert_eq!(names(Language::Python, "x = 1 + \\\n    def_like\ndef f(): pass\n"), ["f"]);
    let x = extract(Language::Python, "m = importlib.import_module(f'{p}.x')\n");
    assert!(x.imports.is_empty() && x.notes.len() == 1, "{x:?}");
}

#[test]
fn js_bindings_methods_generators_and_dotted_calls() {
    let src = "function* gen() {}\nfunction f() {\n  const inner = 1;\n}\nclass A {\n  m() {\n    foo(1) { }\n  }\n}\nobj.require('./no');\nimport('./a' + b);\nexport default x\nconst from = 1\n";
    assert_eq!(names(Language::JavaScript, src), ["gen", "f", "A", "A.m", "from"]);
    let x = extract(Language::JavaScript, src);
    assert!(x.imports.is_empty(), "{:?}", x.imports);
    assert_eq!(x.notes.len(), 1, "{:?}", x.notes);
}

#[test]
fn lexer_numbers_prefixes_and_division() {
    assert_eq!(idents("x = 1 / b / c; d", Syntax::Js), ["x", "b", "c", "d"]);
    assert_eq!(idents("x = 'a' / b / c; d", Syntax::Js), ["x", "b", "c", "d"]);
    assert_eq!(idents("for i in 0..len {}", Syntax::Rust), ["for", "i", "in", "len"]);
    assert_eq!(idents("x = rb'a'\ny = Br\"b\"\nz", Syntax::Python), ["x", "y", "z"]);
}

#[test]
fn rust_unclosed_mod_and_union_as_a_name_and_impl_arrows() {
    assert_eq!(names(Language::Rust, "mod a {\n    fn f() {}\n"), ["a", "a::f"]);
    assert_eq!(names(Language::Rust, "fn f() { let n = union as u8; }"), ["f"]);
    assert_eq!(names(Language::Rust, "impl<T: Fn() -> u8> Trait<T> for Holder {}"), ["Holder"]);
}

#[test]
fn python_backslash_continuation_and_js_keyword_names_in_imports() {
    let got = imports(Language::Python, "import os, \\\n    sys\n");
    assert_eq!(got, [("os".to_string(), ImportKind::Static), ("sys".to_string(), ImportKind::Static)]);
    let got = imports(Language::TypeScript, "import * as type from './types';\n");
    assert_eq!(got, [("./types".to_string(), ImportKind::Static)]);
}
