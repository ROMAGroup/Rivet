//! Second independent review of #9 (lexical extraction), at head 24da892.
//! Goes in `crates/rivet-index/tests/`. Extraction reads untrusted files
//! of up to 1 MiB, so every input must cost linear time.
//!
//! FAIL on the head (the two defects):
//! - `rv2_unmatched_closers_extract_in_linear_time`: `match_brackets`
//!   (extract/mod.rs) searches the whole open-bracket stack for every
//!   closer that has no opener of its kind. 128 Ki `(` then 128 Ki `}`
//!   took 8.4 s (Rust) and 10.6 s (JS) in a release build.
//! - `rv2_impl_headers_extract_in_linear_time`: every `impl` at an item
//!   start scans its whole header in `impl_name` (extract/rust.rs). When
//!   no name is found nothing is skipped, so `]impl<` repeated scans the
//!   rest of the file once per `impl`: 256 KiB took 12.8 s in release,
//!   141 s in debug.
//!
//! Pass on the head, and each fails when one guard is broken:
//! - `rv2_js_imports_inside_brackets_stay_linear`: the 4,000-token window
//!   in `from_clause` removed.
//! - `rv2_deep_fn_and_impl_nesting_is_reported_not_followed`: the depth
//!   skip removed for `fn`/`trait` or for `impl` bodies.
//! - `rv2_python_def_at_end_of_file_spans_its_last_string`: the end-of-file
//!   span using `last_line` reverted to `line`.

use rivet_index::extract::extract;
use rivet_index::lang::Language;
use std::sync::mpsc;
use std::time::Duration;

/// Extracts on its own thread and fails after `budget` instead of
/// waiting for a quadratic run to finish. The budget is generous for a
/// debug build of a linear extractor (256 KiB of the existing adversarial
/// inputs take under 1.1 s in debug).
fn within(budget: Duration, lang: Language, src: String, what: &str) {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(move || {
            let _ = extract(lang, &src);
            let _ = tx.send(());
        })
        .unwrap();
    assert!(rx.recv_timeout(budget).is_ok(), "{lang:?} {what}: not done within {budget:?}");
}

#[test]
fn rv2_unmatched_closers_extract_in_linear_time() {
    let n = 128 << 10;
    for lang in [Language::Rust, Language::JavaScript] {
        let src = "(".repeat(n) + &"}".repeat(n);
        within(Duration::from_secs(3), lang, src, "128 Ki `(` then 128 Ki `}`");
    }
}

#[test]
fn rv2_impl_headers_extract_in_linear_time() {
    let unit = "]impl<";
    let src = unit.repeat((256 << 10) / unit.len()) + "{}";
    within(Duration::from_secs(3), Language::Rust, src, "256 KiB of `]impl<`");
}

#[test]
fn rv2_js_imports_inside_brackets_stay_linear() {
    let unit = "import ( ";
    let src = unit.repeat((256 << 10) / unit.len());
    within(Duration::from_secs(3), Language::JavaScript, src, "256 KiB of `import (`");
}

#[test]
fn rv2_deep_fn_and_impl_nesting_is_reported_not_followed() {
    for open in ["fn a() { ", "impl A { ", "trait A { "] {
        let n = 200;
        let src = format!("{}{}\nfn after() {{}}\n", open.repeat(n), "}".repeat(n));
        let x = extract(Language::Rust, &src);
        assert_eq!(x.symbols.len(), 64 + 1, "{open:?}: the deep ones dropped, `after` kept");
        assert_eq!(x.symbols.last().map(|s| s.name.as_str()), Some("after"), "{open:?}");
        assert_eq!(x.notes.len(), 1, "{open:?}: {:?}", x.notes);
    }
}

#[test]
fn rv2_python_def_at_end_of_file_spans_its_last_string() {
    let src = "def f():\n    return '''a\nb\nc'''";
    let x = extract(Language::Python, src);
    let got: Vec<(&str, u32, u32)> = x.symbols.iter().map(|s| (s.name.as_str(), s.start, s.end)).collect();
    assert_eq!(got, [("f", 1, 4)]);
}
