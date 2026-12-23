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
    [ -e "$S/machines-fail" ] && { echo "Error: unauthorized" >&2; exit 1; }
    [ -e "$S/machines-garbage" ] && { echo "not json"; exit 0; }
    n="$(cat "$S/count")"
    jq -n --arg img "$(cat "$S/image")" --arg st "$(cat "$S/state")" --argjson n "$n" \
        --argjson mounts "$(cat "$S/mounts")" \
        '[range($n) | {id: "m\(.)", state: $st, config: {image: $img, mounts: $mounts}}]'
    exit 0 ;;
"volumes snapshots")
    # Snapshots are lines "<id> <status>"; "-" is an id Fly has not given yet.
    # Each list moves every unfinished one on: waiting, running, created.
    [ "$4" = vol_data1 ] && [[ " $* " == *" --app roma-rivet "* ]] || { echo "stub fly: wrong volume or app: $*" >&2; exit 9; }
    f="$S/snapshots"
    case "$3" in
    list)
        [ -e "$S/list-garbage" ] && { echo "not json"; exit 0; }
        n="$(cat "$S/list-fails" 2>/dev/null || echo 0)"
        [ "$n" -gt 0 ] && { echo $((n - 1)) > "$S/list-fails"; echo "Error: unauthorized" >&2; exit 1; }
        jq -Rn '[inputs | split(" ") | {id: (if .[0] == "-" then "" else .[0] end), status: .[1], size: 0}]' < "$f"
        [ -e "$S/stuck" ] || awk '$2 == "running" {print ($1 == "-" ? "vs_n" NR : $1), "created"; next} $2 == "waiting" {print $1, "running"; next} {print}' "$f" > "$f.new" && [ -e "$f.new" ] && mv "$f.new" "$f"
        exit 0 ;;
    create)
        n="$(cat "$S/create-fails" 2>/dev/null || echo 0)"
        [ "$n" -gt 0 ] && { echo $((n - 1)) > "$S/create-fails"; echo "Error: unauthorized" >&2; exit 1; }
        grep -qE 'waiting|running' "$f" && { echo "Error: snapshot is already scheduled" >&2; exit 1; }
        [ -e "$S/swap" ] && echo "registry.fly.io/roma-rivet:$(cat "$S/swap")" > "$S/image"
        [ -e "$S/scale" ] && echo 2 > "$S/count"
        [ -e "$S/lost" ] && : > "$S/machines-fail"
        cat "$S/create-as" 2>/dev/null >> "$f" || echo "- waiting" >> "$f"; echo "Scheduled to snapshot volume $4"; exit 0 ;;
    esac ;;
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
cp "$S/snapshots" "$S/snapshots-at-deploy"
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
if [[ "$*" == */readyz ]]; then
    # What Rivet says of itself: "ready", unless the running image has its
    # own answer in $S/says as "<label> <answer> <status>"; "late" is not
    # ready at the first question.
    echo "$l" >> "$S/asked"
    grep -qx "$l" "$S/late" 2>/dev/null && [ "$(grep -cx "$l" "$S/asked")" -lt 2 ] && { printf 'not ready: worker stalled 503'; exit 0; }
    if says="$(grep "^$l " "$S/says" 2>/dev/null)"; then
        [ "${says#* }" = "" ] && exit 28
        printf '%s' "${says#* }"; exit 0
    fi
    printf 'ready 200'; exit 0
fi
p=$(( $(cat "$S/probes") + 1 )); echo "$p" > "$S/probes"
grep -qx "$l" "$S/unhealthy" 2>/dev/null && exit 22
grep -qx "$l" "$S/crashes" 2>/dev/null && [ "$p" -gt 1 ] && exit 22
grep -qx "$l" "$S/flaky" 2>/dev/null && [ "$p" -eq 2 ] && exit 22   # down once, after starting well
grep -qx "$l" "$S/slow" 2>/dev/null && [ "$p" -eq 1 ] && exit 22    # not up at the first answer
echo ok
STUB
printf '#!/bin/bash\necho "$1" >> "$S/sleeps"\n' > "$work/bin/sleep"   # waits are recorded, not waited
printf '#!/bin/bash\necho "$*" >> "$S/timeouts"; shift; exec "$@"\n' > "$work/bin/timeout"
chmod 755 "$work/bin/timeout" "$work/bin/flyctl" "$work/bin/curl" "$work/bin/sleep"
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
# c6b, after c6: the list is unreadable in both commits.
echo c >> code.rs; git commit -qam c6b; c6b="$(git rev-parse HEAD)"
# c7, on a side branch from c4: an existing migration edited in place, the
# MIGRATIONS list unchanged.
git checkout -q -b side "$c4"
echo "create table a2;" > crates/rivet-store/src/migrations/0001_initial.sql
git add -A; git commit -qm c7; c7="$(git rev-parse HEAD)"
# c8, after c4: the schema change reverted, so the database is newer than it.
git checkout -q -b reverted "$c4"
git rm -q crates/rivet-store/src/migrations/0002_more.sql; sed -i '/0002_more/d' $lib
git add -A; git commit -qm c8; c8="$(git rev-parse HEAD)"
# c9, after c4: a new migration listed before an old one.
git checkout -q -b reordered "$c4"
sed -i 's|^    (2,|    (3, "ALTER TABLE a ADD d;"),\n    (2,|' $lib
git add -A; git commit -qm c9; c9="$(git rev-parse HEAD)"
# c10 and c11: inline SQL holding "];", then one more migration after it.
git checkout -q -b brackets "$c4"
sed -i 's|^];|    (3, "ALTER TABLE a ADD [e];"),\n];|' $lib; git commit -qam c10; c10="$(git rev-parse HEAD)"
sed -i 's|^];|    (4, "ALTER TABLE a ADD f;"),\n];|' $lib; git commit -qam c11; c11="$(git rev-parse HEAD)"
# c4b, after c4 on another branch: no schema change, so without c5's.
git checkout -q -b sibling "$c4"; echo b >> code.rs; git commit -qam c4b; c4b="$(git rev-parse HEAD)"
git checkout -q main

fails=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi; }
# reset <running label> [machine count] [state]
reset() {
    rm -f "$S"/*
    echo "registry.fly.io/roma-rivet:$1" > "$S/image"
    echo "${2:-1}" > "$S/count"; echo "${3:-started}" > "$S/state"; echo 0 > "$S/probes"
    echo '[{"volume": "vol_data1", "path": "/data"}]' > "$S/mounts"
    echo "vs_old created" > "$S/snapshots"
    : > "$S/calls"
}
# run <commit to deploy> [main tip] [extra VAR=value ...]
run() {
    local sha="$1" tip="${2:-$1}"; shift 2 2>/dev/null || shift
    env -i PATH="${BIN:-$work/bin}:$sys_path" HOME="$work" S="$S" \
        RIVET_DEPLOY=on ALLOW_MIGRATIONS=no FLY_API_TOKEN=tok-do-not-print DEPLOY_SHA="$sha" MAIN_REF="$tip" \
        PROBE_TRIES=2 PROBE_PAUSE=0 SETTLE_SECONDS=0 \
        SNAPSHOT_TRIES=8 SNAPSHOT_PAUSE=0 GITHUB_STEP_SUMMARY="$S/summary" "$@" \
        bash "$pipeline" > "$work/out" 2>&1
    code=$?
}
running() { local i; i="$(cat "$S/image")"; echo "${i##*:}"; }
deploys() { grep -c '^fly deploy' "$S/calls"; }
creates() { grep -c '^fly volumes snapshots create' "$S/calls"; }
# The new snapshot was finished when the deploy began, and the log names it.
backed_up() { grep -qx "vs_n$1 created" "$S/snapshots-at-deploy" && grep -q "snapshot vs_n$1 of vol_data1 is finished" "$work/out"; }

reset "$c1"; run "$c2" "$c2" RIVET_DEPLOY=off
check "kill switch off: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "$c2" "$c2" RIVET_DEPLOY=
check "kill switch unset: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "$c2" "$c2" FLY_API_TOKEN=
check "no token: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "abc" "$c2"
check "short commit id: refused" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run main "$c2"
check "branch name instead of a commit id: refused, not skipped" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "$(printf 'a%.0s' {1..40})" "$c2"
check "commit not in the checkout: refused, not skipped" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
reset "$c1"; run "$c2" origin/missing
check "main not in the checkout: refused, not skipped" '[ $code = 2 ] && [ ! -s "$S/calls" ]'
printf '[env]\n  RIVET_LOG = "info"\n' > "$work/no-app.toml"
reset "$c1"; run "$c2" "$c2" FLY_CONFIG="$work/no-app.toml"
check "no app name in fly.toml: refused, Fly never called" '[ $code = 2 ] && [ ! -s "$S/calls" ]'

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

reset "$c1"; : > "$S/machines-fail"; run "$c2"
check "Machines cannot be listed: failed, nothing deployed" '[ $code = 1 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ] && grep -q "could not list Machines" "$work/out"'
reset "$c1"; : > "$S/machines-garbage"; run "$c2"
check "Machine list unreadable: failed, nothing deployed" '[ $code = 1 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ] && grep -q "could not read the Machine list" "$work/out"'
reset "$c1"; echo > "$S/image"; run "$c2" "$c2" ALLOW_MIGRATIONS=yes
check "Machine without an image: refused, also by hand" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ]'
reset "$c1"; : > "$S/lost"; run "$c2"
check "Machines cannot be listed after the snapshot: failed, nothing deployed" '[ $code = 1 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 1 ]'

reset "deployment-01JF0000"; run "$c2"
check "running commit unknown: refused without migrations=yes" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ]'
reset "deployment-01JF0000"; run "$c2" "$c2" ALLOW_MIGRATIONS=yes
check "running commit unknown, started by hand: deployed" '[ $code = 0 ] && [ "$(running)" = "$c2" ]'
reset "deployment-01JF0000"; run "$c2" "$c2" ALLOW_MIGRATIONS=true
check "ALLOW_MIGRATIONS other than yes: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c2"; echo 99 > "$S/create-fails"; run "$c3" "$c3" ALLOW_MIGRATIONS=true
check "ALLOW_MIGRATIONS other than yes, snapshot denied: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'

reset "$c2"; run "$c3"
check "schema change: snapshot finished first, then deployed" '[ $code = 0 ] && [ "$(running)" = "$c3" ] && [ "$(creates)" = 1 ] && backed_up 2'
check "snapshot named in the run summary" 'grep -q "vs_n2" "$S/summary"'
reset "$c3"; run "$c4"
check "plain change after a schema change, store code edited: deployed" '[ $code = 0 ] && [ "$(running)" = "$c4" ] && grep -q "schema: same" "$work/out"'
check "plain change: snapshot taken too" '[ "$(creates)" = 1 ] && backed_up 2'

# Each kind of schema change needs the snapshot: with none, it is refused.
for change in "SQL in migrations/:$c2:$c3" "inline SQL outside migrations/:$c4:$c5" \
    "migration after SQL holding ];:$c10:$c11"; do
    IFS=: read -r what from to <<< "$change"
    reset "$from"; echo 99 > "$S/create-fails"; run "$to"
    check "$what, snapshot denied: refused, nothing deployed" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 6 ]'
    reset "$from"; run "$to"
    check "$what: deployed after a finished snapshot" '[ $code = 0 ] && [ "$(running)" = "$to" ] && backed_up 2'
done
# A migration the running commit has must still be there, unchanged.
for change in "migration reverted:$c4:$c8" "running commit has a migration main lacks:$c5:$c4b" \
    "MIGRATIONS list not found:$c5:$c6" "MIGRATIONS list not found in either:$c6:$c6b" "migration file edited, list unchanged:$c4:$c7" "migration added before an old one:$c4:$c9"; do
    IFS=: read -r what from to <<< "$change"
    reset "$from"; run "$to"
    check "$what: refused before the snapshot" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ] && grep -q "gone, edited or unreadable" "$work/out"'
    reset "$from"; run "$to" "$to" ALLOW_MIGRATIONS=yes
    check "$what, started by hand: deployed after a snapshot" '[ $code = 0 ] && [ "$(running)" = "$to" ] && backed_up 2'
done
reset "$c2"; : > "$S/stuck"; echo "vs_new running" > "$S/create-as"; run "$c3"
check "schema change, snapshot has an id but is still running: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c1"; echo "$c4" > "$S/swap"; run "$c2"
check "another image put on the Machine during the snapshot: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(running)" = "$c4" ]'
reset "$c1"; : > "$S/scale"; run "$c2"
check "a second Machine appears during the snapshot: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c2"; run "$c3"
check "snapshot calls are given 60 seconds" '[ "$(grep -c "^60 " "$S/timeouts")" = "$(grep -c "^fly volumes" "$S/calls")" ]'
reset "$c2"; : > "$S/stuck"; run "$c3" "$c3" SNAPSHOT_TRIES= SNAPSHOT_PAUSE=
check "by default checks 60 times, 10 seconds apart" '[ $code = 2 ] && [ "$(grep -cx 10 "$S/sleeps")" = 59 ]'
reset "$c2"; : > "$S/stuck"; run "$c3"
check "schema change, snapshot never finishes: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 1 ]'
reset "$c2"; echo 99 > "$S/list-fails"; run "$c3"
check "schema change, snapshots cannot be listed: refused after 6 tries" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(grep -c "snapshots list" "$S/calls")" = 6 ]'
reset "$c2"; : > "$S/list-garbage"; run "$c3"
check "schema change, snapshot list unreadable: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ]'
reset "$c2"; echo '[]' > "$S/mounts"; run "$c3"
check "schema change, no volume on the Machine: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ]'
reset "$c2"; echo '[{"volume": "vol_data1"}, {"volume": "vol_b"}]' > "$S/mounts"; run "$c3"
check "schema change, two volumes: refused" '[ $code = 2 ] && [ "$(deploys)" = 0 ] && [ "$(creates)" = 0 ]'
reset "$c2"; echo 2 > "$S/create-fails"; run "$c3"
check "snapshot fails to start twice, then works: deployed" '[ $code = 0 ] && [ "$(creates)" = 3 ] && backed_up 2'
reset "$c2"; echo 2 > "$S/list-fails"; run "$c3"
check "snapshot list fails twice, then works: deployed" '[ $code = 0 ] && backed_up 2'
reset "$c2"; echo "- running" >> "$S/snapshots"; run "$c3"
check "another snapshot under way: waits, then takes its own" '[ $code = 0 ] && [ "$(creates)" = 1 ] && backed_up 3'
reset "$c2"; echo "- waiting" >> "$S/snapshots"; run "$c3"
check "another snapshot scheduled: waits, asks once" '[ $code = 0 ] && [ "$(creates)" = 1 ] && backed_up 3'
reset "$c2"; echo "vs_bad failed" >> "$S/snapshots"; run "$c3"
check "an older failed snapshot is ignored" '[ $code = 0 ] && backed_up 3'
reset "$c2"; : > "$S/snapshots"; run "$c3"
check "no earlier snapshots: deployed" '[ $code = 0 ] && backed_up 1'
reset "$c2"; echo 99 > "$S/create-fails"; run "$c3" "$c3" ALLOW_MIGRATIONS=yes
check "schema change, snapshot denied, started by hand: deployed" '[ $code = 0 ] && [ "$(running)" = "$c3" ] && grep -q "Warning: no snapshot" "$S/summary"'
reset "$c1"; echo 99 > "$S/create-fails"; run "$c2"
check "plain change, snapshot denied: deployed with a warning" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && grep -q "^::warning::No snapshot" "$work/out" && grep -q "Warning: no snapshot" "$S/summary"'

reset "$c1"; echo "$c2" > "$S/unhealthy"; run "$c2"
check "unhealthy: rolled back to the running image" '[ $code = 1 ] && [ "$(running)" = "$c1" ] && [ "$(deploys)" = 2 ]'
check "rollback uses the running commit's fly.toml" 'grep -q "RIVET_LOG = \"info\"" "$S/last-config"'
check "rollback is reported" 'grep -q "rolled back to $c1" "$work/out"'

sed 's/debug/new/' fly.toml > untracked.toml
reset "$c1"; echo "$c2" > "$S/unhealthy"; run "$c2" "$c2" FLY_CONFIG=untracked.toml
check "running commit's config cannot be read: failed, no rollback with another" '[ $code = 1 ] && [ "$(deploys)" = 1 ] && grep -q "could not read untracked.toml at $c1" "$work/out"'
rm untracked.toml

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

reset "$c2"; echo "$c3" > "$S/unhealthy"; run "$c3"
check "unhealthy after a schema change: not rolled back, snapshot named" '[ $code = 1 ] && [ "$(deploys)" = 1 ] && grep -q "not rolled back.*vs_n2" "$work/out"'

for change in "unknown:deployment-01JF0000:$c2" "unsafe:$c4:$c7"; do
    IFS=: read -r what from to <<< "$change"
    reset "$from"; echo "$to" > "$S/unhealthy"; run "$to" "$to" ALLOW_MIGRATIONS=yes
    check "unhealthy after a hand-started deploy, schema $what: not rolled back" '[ $code = 1 ] && [ "$(deploys)" = 1 ] && grep -q "not rolled back" "$work/out"'
done
reset "$c1"; echo "$c2" > "$S/slow"; run "$c2"
check "slow to start, then healthy: deployed" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && [ "$(deploys)" = 1 ]'
reset "$c1"; echo "$c2" > "$S/doubles"; run "$c2"
check "two Machines after deploy: counted as unhealthy" '[ $code = 1 ] && [ "$(deploys)" = 2 ]'

# Up, but does Rivet work? On top of the health check.
reset "$c1"; run "$c2"
check "readiness is asked before and after a deploy" '[ $code = 0 ] && [ "$(tr "\n" " " < "$S/asked")" = "$c1 $c2 " ]'
reset "$c1"; echo "$c2" > "$S/late"; run "$c2"
check "the worker starts a little later than the server: deployed" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && [ "$(grep -cx "$c2" "$S/asked")" = 2 ]'
for wrong in "not ready: worker stalled 503" "not ready: queue old 503" "not ready: disk full 503" "not ready: database failing 503" \
    "not found 404" "" "ready 503" "bad gateway 502" "NOT READY: x 503"; do
    reset "$c1"; echo "$c2 $wrong" > "$S/says"; run "$c2"
    check "healthy but says \"$wrong\", which it did not before: rolled back" '[ $code = 1 ] && [ "$(running)" = "$c1" ] && [ "$(deploys)" = 2 ] && grep -q "does not work" "$work/out"'
done
reset "$c1"; printf '%s\n' "$c1 not ready: queue old 503" "$c2 not ready: queue old 503" > "$S/says"; run "$c2"
check "not ready for the same reason as before: deployed with a warning" '[ $code = 0 ] && [ "$(running)" = "$c2" ] && grep -q "^::warning::Rivet is not ready: queue old, as before" "$work/out" && grep -q "Warning: Rivet is not ready" "$S/summary"'
reset "$c1"; printf '%s\n' "$c1 not ready: queue old 503" "$c2 not ready: worker stalled 503" > "$S/says"; run "$c2"
check "not ready for another reason than before: rolled back" '[ $code = 1 ] && [ "$(deploys)" = 2 ]'
reset "$c1"; printf '%s\n' "$c1 " "$c2 " > "$S/says"; run "$c2"
check "no answer before or after: rolled back, and that fails too" '[ $code = 1 ] && grep -q "rollback to $c1 failed too" "$work/out"'
# The first deploy of the build that knows the question.
for wrong in "queue old:0:1" "disk full:0:1" "worker stalled:1:2" "database failing:1:2"; do
    IFS=: read -r what want n <<< "$wrong"
    reset "$c1"; printf '%s\n' "$c1 not found 404" "$c2 not ready: $what 503" > "$S/says"; run "$c2"
    check "the build before has no /readyz, then $what: $([ "$want" = 0 ] && echo "deployed with a warning" || echo "rolled back")" '[ $code = "$want" ] && [ "$(deploys)" = "$n" ] && { [ "$want" = 0 ] || grep -q "rolled back to $c1" "$work/out"; }'
done
reset "$c1"; printf '%s\n' "$c1 not found 404" "$c2 not found 404" > "$S/says"; run "$c2"
check "neither has a /readyz: the new one has to: rolled back" '[ $code = 1 ] && grep -q "rolled back to $c1" "$work/out"'
reset "$c1"; echo "$c2 not ready: \$(id) 503" > "$S/says"; run "$c2"
check "words that are not Rivet's are not repeated" '[ $code = 1 ] && grep -q "does not work: no answer" "$work/out" && ! grep -q "(id)" "$work/out"'
reset "$c1"; echo "$c2" > "$S/unhealthy"; echo "$c2 ready 200" > "$S/says"; run "$c2"
check "ready but not healthy: rolled back" '[ $code = 1 ] && [ "$(running)" = "$c1" ]'

reset "$c1" 1 stopped; run "$c2"
# The stub keeps the Machine stopped whatever is deployed, so the rollback fails too.
check "Machine not started after deploy: counted as unhealthy" '[ $code = 1 ] && [ "$(deploys)" = 2 ]'

echo
[ "$fails" = 0 ] && { echo "pipeline: all checks passed"; exit 0; }
echo "pipeline: $fails check(s) failed"
exit 1
