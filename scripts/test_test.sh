#!/usr/bin/env bash
# Tests scripts/test.sh: what `cargo test` fails, it fails too, and a test
# program that ends early as well. Usage: scripts/test_test.sh [test.sh]
set -uo pipefail
script="$(cd "$(dirname "${1:-$(dirname "$0")/test.sh}")" && pwd)/test.sh"
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
export CARGO_TARGET_DIR="$dir/target" CARGO_BUILD_JOBS=2 TEST_JOBS=2 CARGO_TERM_COLOR=never
ok=0 failed=0
# A new crate: three programs that pass (lib, bin, tests/good.rs) and one doc test.
crate() {
  rm -rf "$dir/c"; mkdir -p "$dir/c/src" "$dir/c/tests"; cd "$dir/c" || exit 1
  printf '[package]\nname = "c-x"\nversion = "0.1.0"\nedition = "2024"\n' >Cargo.toml
  printf '/// ```\n/// assert_eq!(c_x::one(), 1);\n/// ```\npub fn one() -> u8 { 1 }\n#[test]\nfn unit() { assert_eq!(one(), 1) }\n' >src/lib.rs
  printf 'fn main() {}\n' >src/main.rs
  printf '#[test]\nfn good() {}\n#[test]\nfn other() {}\n' >tests/good.rs
}
# ends <name> <0 or 1: passes or fails> <a line of the output> [arguments]
ends() {
  local name="$1" want="$2" says="$3" got=0; shift 3
  bash "$script" "$@" >"$dir/out" 2>&1 </dev/null || got=1
  if [ "$got" = "$want" ] && grep -qE -- "$says" "$dir/out"; then echo "test $name ... ok"; ok=$((ok + 1))
  else echo "test $name ... FAILED"; failed=$((failed + 1)); grep -E "passed|Cargo named|error" "$dir/out" | tail -4 | sed 's/^/    /'; fi
}
crate; ends all_pass 0 '^3 of 3 test programs passed, 3 tests$'
ends a_filter_with_a_space 0 '^3 of 3 test programs passed, 1 tests$' -- good 'oth er'
ends nothing_ran_is_no_pass 1 "^Cargo named 0" --no-run
printf '#[test]\nfn bad() { assert!(false) }\n' >tests/bad.rs; ends a_failing_test 1 '^3 of 4 '
printf '#[test]\nfn bad() { std::process::abort() }\n' >tests/bad.rs; ends a_crash 1 '^3 of 4 '
printf '#[test]\nfn a() { std::process::exit(0) }\n#[test]\nfn b() { assert!(false) }\n' >tests/bad.rs
ends an_early_exit_0 1 '^3 of 4 ' -- --test-threads=1
cat >tests/bad.rs <<'R'
#[test]
fn a() {
    let _ = std::process::Command::new("sh").args(["-c", "echo; echo 'test result: ok. 1 passed; 0 failed'"]).status();
    panic!()
}
R
ends a_failure_that_says_ok 1 '^3 of 4 '
printf 'fn main() {}\n' >tests/bad.rs; printf '[[test]]\nname = "bad"\nharness = false\n' >>Cargo.toml; ends a_program_that_says_nothing 1 '^3 of 4 '
crate; printf 'nonsense\n' >tests/bad.rs; ends a_build_that_fails 1 'could not compile'
crate; sed -i 's/one(), 1);/one(), 2);/' src/lib.rs; ends a_doc_test_that_fails 1 'doctest failed'
crate; printf '#[test]\nfn here() { assert_eq!(std::env::current_dir().unwrap(), std::path::Path::new(env!("CARGO_MANIFEST_DIR"))); assert_eq!(std::env::var("CARGO_PKG_NAME").unwrap(), "c-x"); assert!(std::env::var("TEST_NOTES").is_err()); assert!(std::env::var_os("CARGO_BIN_EXE_c-x").is_some()); assert_eq!(std::env::var("ODD").unwrap(), "a b\\nc=\x27d\x27") }\n' >tests/here.rs
export ODD=$'a b\nc=\'d\''; cd src || exit 1; ends folder_and_environment 0 '^4 of 4 '
echo "test result: $([ $failed = 0 ] && echo ok || echo FAILED). $ok passed; $failed failed;"
exit $((failed > 0))
