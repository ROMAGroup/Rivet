#!/bin/bash
# Tests deploy/fly/pipeline.sh without Fly: a stub `fly` keeps one pretend
# Machine in files, a stub `curl` answers the health check for the image
# that Machine runs, and a throwaway Git repository holds the commits.
# Needs bash, git and jq. Usage: deploy/fly/pipeline_test.sh [path/to/pipeline.sh]
set -uo pipefail
pipeline="$(realpath "${1:-$(dirname "$0")/pipeline.sh}")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
S="$work/state"
mkdir -p "$work/bin" "$S" "$work/repo"

# The stub is installed as `flyctl` only, as GitHub's setup-flyctl does.
cat > "$work/bin/flyctl" <<'STUB'
#!/bin/bash
# Pretend Fly: one app, Machines described by files in $S.
echo "fly $*" >> "$S/calls"
label_of() { local i="${1##*/}"; echo "${i##*:}"; }
case "$1 $2" in
"machine list")
    n="$(cat "$S/count")"
    jq -n --arg img "$(cat "$S/image")" --arg st "$(cat "$S/state")" --argjson n "$n" \
        '[range($n) | {id: "m\(.)", state: $st, config: {image: $img}}]'
    exit 0 ;;
esac
[ "$1" = deploy ] || { echo "stub fly: unexpected $*" >&2; exit 9; }
shift
img="" label="" config=""
while [ $# -gt 0 ]; do
    case "$1" in
    --image) img="$2"; shift ;;
    --image-label) label="$2"; shift ;;
    --config) config="$2"; shift ;;
    esac
    shift
done
[ -n "$img" ] || img="registry.fly.io/roma-rivet:$label"
cp "$config" "$S/last-config"
l="$(label_of "$img")"
grep -qx "$l" "$S/refuse" 2>/dev/null && exit 1   # fails before touching the Machine
grep -qx "$l" "$S/ignored" 2>/dev/null && exit 0  # says it worked, changed nothing
echo "$img" > "$S/image"
echo 0 > "$S/probes"
grep -qx "$l" "$S/doubles" 2>/dev/null && echo 2 > "$S/count"   # left a second Machine
grep -qx "$l" "$S/broken" 2>/dev/null && exit 1     # switched, then failed its checks
exit 0
STUB
cat > "$work/bin/curl" <<'STUB'
#!/bin/bash
# Pretend health check: "ok" unless the running image is listed as
# unhealthy, or as crashing after its first few answers.
i="$(cat "$S/image")"; l="${i##*:}"
p=$(( $(cat "$S/probes") + 1 )); echo "$p" > "$S/probes"
grep -qx "$l" "$S/unhealthy" 2>/dev/null && exit 22
grep -qx "$l" "$S/crashes" 2>/dev/null && [ "$p" -gt 1 ] && exit 22
grep -qx "$l" "$S/flaky" 2>/dev/null && [ "$p" -eq 2 ] && exit 22   # down once, after starting well
grep -qx "$l" "$S/slow" 2>/dev/null && [ "$p" -eq 1 ] && exit 22    # not up at the first answer
echo ok
STUB
chmod 755 "$work/bin/flyctl" "$work/bin/curl"
# Other PATH layouts: only `fly` (a desktop install), and neither.
mkdir -p "$work/fly-only" "$work/no-fly"
ln -s "$work/bin/flyctl" "$work/fly-only/fly"
ln -s "$work/bin/curl" "$work/fly-only/curl"
ln -s "$work/bin/curl" "$work/no-fly/curl"
# The system PATH without any directory holding a real fly or flyctl, so a
# test never reaches Fly.
sys_path="$(printf '%s' "$PATH" | tr ':' '\n' | while read -r d; do
    [ -e "$d/fly" ] || [ -e "$d/flyctl" ] || printf '%s:' "$d"
done)"
sys_path="${sys_path%:}"

# Commits: c1 running, c2 a code change that also edits fly.toml, c3 a
# schema migration, c4 a plain change on top of c3.
cd "$work/repo"
git init -q -b main
git config user.email t@example.invalid; git config user.name t
mkdir -p crates/rivet-store/src/migrations
echo "create table a;" > crates/rivet-store/src/migrations/0001_initial.sql
printf 'app = "roma-rivet"\n[env]\n  RIVET_LOG = "info"\n' > fly.toml
lib=crates/rivet-store/src/lib.rs
printf '//! store\nconst MIGRATIONS: &[(i64, &str)] = &[\n    (1, include_str!("migrations/0001_initial.sql")),\n];\nfn other() {}\n' > $lib
git add -A; git commit -qm c1; c1="$(git rev-parse HEAD)"
echo code > code.rs; sed -i 's/info/debug/' fly.toml
git add -A; git commit -qm c2; c2="$(git rev-parse HEAD)"
echo "create table b;" > crates/rivet-store/src/migrations/0002_more.sql
git add -A; git commit -qm c3; c3="$(git rev-parse HEAD)"
sed -i 's|^];|    (2, include_str!("migrations/0002_more.sql")),\n];|' $lib
git add -A; git commit -qm c3b; c3="$(git rev-parse HEAD)"
echo more >> code.rs; echo "fn more() {}" >> $lib; git add -A; git commit -qm c4; c4="$(git rev-parse HEAD)"
# c5: a schema change with inline SQL, nothing under migrations/.
sed -i 's|^];|    (3, "ALTER TABLE a ADD c;"),\n];|' $lib
git add -A; git commit -qm c5; c5="$(git rev-parse HEAD)"
# c6: the store no longer has a MIGRATIONS list this script can read.
sed -i 's/const MIGRATIONS/const SCHEMA_STEPS/' $lib
git add -A; git commit -qm c6; c6="$(git rev-parse HEAD)"
# c7, on a side branch from c4: an existing migration edited in place, the
# MIGRATIONS list unchanged.
git checkout -q -b side "$c4"
echo "create table a2;" > crates/rivet-store/src/migrations/0001_initial.sql
git add -A; git commit -qm c7; c7="$(git rev-parse HEAD)"
git checkout -q main

fails=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi; }
# reset <running label> [machine count] [state]
reset() {
    rm -f "$S"/*
    echo "registry.fly.io/roma-rivet:$1" > "$S/image"
    echo "${2:-1}" > "$S/count"; echo "${3:-started}" > "$S/state"; echo 0 > "$S/probes"
    : > "$S/calls"
}
# run <commit to deploy> [main tip] [extra VAR=value ...]
run() {
    local sha="$1" tip="${2:-$1}"; shift 2 2>/dev/null || shift
    env -i PATH="${BIN:-$work/bin}:$sys_path" HOME="$work" S="$S" \
        RIVET_DEPLOY=on FLY_API_TOKEN=tok-do-not-print DEPLOY_SHA="$sha" MAIN_REF="$tip" \
        PROBE_TRIES=2 PROBE_PAUSE=0 SETTLE_SECONDS=0 "$@" \
        bash "$pipeline" > "$work/out" 2>&1
    code=$?
}
running() { local i; i="$(cat "$S/image")"; echo "${i##*:}"; }
deploys() { grep -c '^fly deploy' "$S/calls"; }

reset "$c1"; run "$c2" "$c2" RIVET_DEPLOY=off
check "kill switch off: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "$c2" "$c2" RIVET_DEPLOY=
check "kill switch unset: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "$c2" "$c2" FLY_API_TOKEN=
check "no token: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "abc" "$c2"
check "short commit id: refused" '[ $code = 2 ] && [ ! -s "$S/calls" ]'

reset "$c1"; BIN="$work/no-fly" run "$c2"
check "neither flyctl nor fly on PATH: refused, nothing deployed" '[ $code = 2 ] && [ ! -s "$S/calls" ] && [ "$(running)" = "$c1" ]'
reset "$c1"; BIN="$work/fly-only" run "$c2"
check "only fly on PATH (desktop install): deployed" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && [ "$(deploys)" = 1 ]'

reset "$c1"; run "$c2" "$c4"
check "not the tip of main: skipped, nothing deployed" '[ $code = 0 ] && [ "$(running)" = "$c1" ] && [ ! -s "$S/calls" ]'

reset "$c1"; run "$c2"
check "plain change: deployed and labelled with its commit" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && [ "$(deploys)" = 1 ]'
check "deploy keeps one Machine (--ha=false)" 'grep -q -- "--ha=false" "$S/calls"'
check "token never printed" '! grep -q tok-do-not-print "$work/out"'

reset "$c2"; run "$c2"
check "already running: nothing to do" '[ $code = 0 ] && [ "$(deploys)" = 0 ]'
reset "$c2"; run "$c1"
check "older than the running commit: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(running)" = "$c2" ]'

reset "$c1" 2; run "$c2"
check "two Machines: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c1" 0; run "$c2"
check "no Machine yet (first deploy is by hand): refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'

reset "deployment-01JF0000"; run "$c2"
check "running commit unknown: refused without migrations=yes" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "deployment-01JF0000"; run "$c2" "$c2" ALLOW_MIGRATIONS=yes
check "running commit unknown, started by hand: deployed" '[ $code = 0 ] && [ "$(running)" = "$c2" ]'

reset "$c2"; run "$c3"
check "schema change: refused without migrations=yes" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c2"; run "$c3" "$c3" ALLOW_MIGRATIONS=yes
check "schema change, started by hand: deployed" '[ $code = 0 ] && [ "$(running)" = "$c3" ]'
reset "$c3"; run "$c4"
check "plain change after a schema change, store code edited: deployed" '[ $code = 0 ] && [ "$(running)" = "$c4" ]'
reset "$c4"; run "$c5" "$c5"
check "inline schema change outside migrations/: refused without migrations=yes" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c5"; run "$c6" "$c6"
check "MIGRATIONS list not found: treated as a schema change" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c4"; run "$c7" "$c7"
check "migration file edited, MIGRATIONS list unchanged: refused without migrations=yes" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'

reset "$c1"; echo "$c2" > "$S/unhealthy"; run "$c2"
check "unhealthy: rolled back to the running image" '[ $code = 1 ] && [ "$(running)" = "$c1" ] && [ "$(deploys)" = 2 ]'
check "rollback uses the running commit's fly.toml" 'grep -q "RIVET_LOG = \"info\"" "$S/last-config"'
check "rollback is reported" 'grep -q "rolled back to $c1" "$work/out"'

reset "$c1"; echo "$c2" > "$S/crashes"; run "$c2"
check "healthy at first, then crashing: rolled back" '[ $code = 1 ] && [ "$(running)" = "$c1" ]'
reset "$c1"; echo "$c2" > "$S/flaky"; run "$c2"
check "down once at the check after the pause: rolled back" '[ $code = 1 ] && [ "$(running)" = "$c1" ]'
reset "$c1"; echo "$c2" > "$S/broken"; run "$c2"
check "fly deploy fails after switching: rolled back" '[ $code = 1 ] && [ "$(running)" = "$c1" ]'
reset "$c1"; echo "$c2" > "$S/refuse"; run "$c2"
check "fly deploy fails before switching: still on the running image" '[ $code = 1 ] && [ "$(running)" = "$c1" ]'

reset "$c1"; echo "$c2" > "$S/ignored"; run "$c2"
check "fly deploy reports success but the old image still runs: failed" '[ $code = 1 ] && [ "$(running)" = "$c1" ]'

reset "$c1"; printf '%s\n%s\n' "$c1" "$c2" > "$S/unhealthy"; run "$c2"
check "rollback unhealthy too: fails loudly" '[ $code = 1 ] && grep -q "rollback to $c1 failed too" "$work/out"'

reset "$c2"; echo "$c3" > "$S/unhealthy"; run "$c3" "$c3" ALLOW_MIGRATIONS=yes
check "unhealthy after a schema change: not rolled back" '[ $code = 1 ] && [ "$(deploys)" = 1 ] && grep -q "not rolled back" "$work/out"'

reset "$c1"; echo "$c2" > "$S/slow"; run "$c2"
check "slow to start, then healthy: deployed" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && [ "$(deploys)" = 1 ]'
reset "$c1"; echo "$c2" > "$S/doubles"; run "$c2"
check "two Machines after deploy: counted as unhealthy" '[ $code = 1 ] && [ "$(deploys)" = 2 ]'

reset "$c1" 1 stopped; run "$c2"
# The stub keeps the Machine stopped whatever is deployed, so the rollback fails too.
check "Machine not started after deploy: counted as unhealthy" '[ $code = 1 ] && [ "$(deploys)" = 2 ]'

echo
[ "$fails" = 0 ] && { echo "pipeline: all checks passed"; exit 0; }
echo "pipeline: $fails check(s) failed"
exit 1
