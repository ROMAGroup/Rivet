//! Hand-over tests for Rivet PR #9 (lexical extraction): untrusted source
//! must never panic, abort or take super-linear time. Drop into
//! crates/rivet-index/tests/.

use rivet_index::extract::extract;
use rivet_index::lang::Language;
use std::time::{Duration, Instant};

/// rust.rs:42-44: a `use` with no `;` as the file's last token slices
/// `toks[i + 1..end]` with end < i + 1 and panics.
#[test]
fn rust_use_at_end_of_file_does_not_panic() {
    for src in ["use", "fn f() {}\nuse", "use use", "pub use"] {
        let x = std::panic::catch_unwind(|| extract(Language::Rust, src));
        assert!(x.is_ok(), "panicked on {src:?}");
    }
}

/// rust.rs:296: `use_tree` recurses once per `{` level, so a deeply nested
/// `use` aborts the whole process with a stack overflow (not catchable).
/// Runs on a 2 MiB thread, the default for spawned and tokio threads.
#[test]
fn rust_deeply_nested_use_tree_does_not_overflow_the_stack() {
    let n = 50_000; // about 250 KB, well under the 1 MiB file limit
    let src = format!("use {}x{};\nfn after() {{}}\n", "a::{".repeat(n), "}".repeat(n));
    let h = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || extract(Language::Rust, &src).symbols.len())
        .unwrap();
    assert_eq!(h.join().unwrap(), 1, "the fn after the use must still be found");
}

fn timed(lang: Language, unit: &str, bytes: usize) -> Duration {
    let src = unit.repeat(bytes / unit.len());
    let t = Instant::now();
    let _ = extract(lang, &src);
    t.elapsed()
}

/// rust.rs `find`/`find_body` and js.rs `body_start`/`binding_end` scan to
/// the end of the file once per keyword when no terminator follows, so
/// crafted files take quadratic time: 480 KB of `const a = 1 ` took 7.9 s
/// in a release build on the head (786 KB: 19.8 s). Budget is generous
/// for a debug build of a linear extractor.
#[test]
fn adversarial_files_extract_in_linear_time() {
    let budget = Duration::from_secs(3);
    for (lang, unit) in [
        (Language::Rust, "fn a "),
        (Language::Rust, "impl "),
        (Language::JavaScript, "const a = 1 "),
        (Language::JavaScript, "function a "),
    ] {
        let took = timed(lang, unit, 256 << 10);
        assert!(took < budget, "{lang:?} {unit:?} x 256 KiB took {took:?}");
    }
}
