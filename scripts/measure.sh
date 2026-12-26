#!/bin/bash
# temporary: measure.sh <script>; run from the crate or workspace root
export RUST_BACKTRACE=0
cargo test --no-run 2>/dev/null
cat > /tmp/runner.sh <<'R'
#!/bin/bash
case "$1" in */rustdoctest*) exec "$@";; esac
TIMEFORMAT="TIMED %R wall %U user %S sys $(basename $1)"
time "$@" >/tmp/one.out 2>&1 </dev/null || { echo "ALONE FAILED $1"; tail -30 /tmp/one.out; }
R
for t in /tmp /dev/shm; do echo "=== alone, one after another, TMPDIR=$t"; s=$(date +%s)
 TMPDIR=$t CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER="bash /tmp/runner.sh" cargo test 2>&1 | grep -E "TIMED|ALONE|panicked" | awk '!/TIMED 0\.[0-2]/' ; echo "total $(( $(date +%s)-s )) s"; done
for t in /tmp /dev/shm; do for c in "2 4" "3 3" "4 2" "4 4"; do set -- $c; for i in 1 2; do s=$(date +%s); TMPDIR=$t TEST_JOBS=$1 RUST_TEST_THREADS=$2 bash $S > /tmp/all.out 2>&1; echo "=== $1 programs, $2 threads, $t: exit $? after $(( $(date +%s)-s )) s"; grep -E "panicked|test programs" /tmp/all.out; done; done; done
exit 0
