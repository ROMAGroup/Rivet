#!/bin/bash
# Snapshots Rivet's database volume, deploys one commit of Rivet to Fly and
# rolls back if it is not healthy.
# Run by .github/workflows/deploy.yml after CI passes on main; see
# docs/fly.md ("Automated deploys"). Never run it by hand.
#
# Environment:
#   FLY_API_TOKEN     app-scoped deploy token (from the production
#                     environment; flyctl reads it, this script never prints it)
#   RIVET_DEPLOY      kill switch: anything but "on" stops before touching Fly
#   DEPLOY_SHA        the commit to deploy (full 40-character id)
#   ALLOW_MIGRATIONS  "yes" only for a hand-started run: deploys even when the
#                     running commit is unknown, when a migration it runs is
#                     gone or edited, or when a schema change has no snapshot
# Optional, for tests: FLY_CONFIG (default fly.toml), MAIN_REF (default
# origin/main), PROBE_TRIES, PROBE_PAUSE, SETTLE_SECONDS, HEALTH_URL,
# SNAPSHOT_TRIES, SNAPSHOT_PAUSE.
#
# Exit status: 0 deployed, or nothing to do; 1 deploy failed (rolled back
# when that was safe); 2 refused before deploying.
set -euo pipefail

config="${FLY_CONFIG:-fly.toml}"
main_ref="${MAIN_REF:-origin/main}"
probe_tries="${PROBE_TRIES:-12}"
probe_pause="${PROBE_PAUSE:-5}"
settle="${SETTLE_SECONDS:-30}"
snapshot_tries="${SNAPSHOT_TRIES:-60}"
snapshot_pause="${SNAPSHOT_PAUSE:-10}"
migrations_dir=crates/rivet-store/src/migrations
store_lib=crates/rivet-store/src/lib.rs

say() { echo "deploy: $*"; }
summary() { [ -n "${GITHUB_STEP_SUMMARY:-}" ] && echo "$*" >> "$GITHUB_STEP_SUMMARY"; return 0; }
refuse() { say "refused: $*"; summary "Deploy refused: $*"; exit 2; }
fail() { say "FAILED: $*"; summary "Deploy failed: $*"; exit 1; }
trap 'say "FAILED: unexpected error at line $LINENO"; summary "Deploy failed: unexpected error at line $LINENO"' ERR

# Kill switch first, before any call to Fly.
[ "${RIVET_DEPLOY:-}" = on ] || refuse "the RIVET_DEPLOY kill switch is not \"on\""
[ -n "${FLY_API_TOKEN:-}" ] || refuse "FLY_API_TOKEN is not set (production environment secret)"
sha="${DEPLOY_SHA:-}"
[[ "$sha" =~ ^[0-9a-f]{40}$ ]] || refuse "DEPLOY_SHA is not a full commit id"
git cat-file -e "$sha^{commit}" 2>/dev/null || refuse "commit $sha is not in this checkout"

# Only the newest commit on main is deployed. An older run finishing late
# would otherwise put an older build over a newer one.
head="$(git rev-parse --verify --quiet "$main_ref^{commit}")" || refuse "$main_ref is not in this checkout"
[ "$sha" = "$head" ] || { say "skipped: $sha is not the tip of main ($head); that run deploys it"; exit 0; }

app="$(sed -n 's/^app *= *"\([a-z0-9-]*\)".*/\1/p' "$config" | head -n 1)"
[ -n "$app" ] || refuse "no app name in $config"
health_url="${HEALTH_URL:-https://$app.fly.dev/healthz}"
ready_url="${health_url%/healthz}/readyz"

# GitHub's setup-flyctl puts only `flyctl` on PATH; a desktop install also
# has `fly`. Call whichever is there, by its full path.
fly_cli="$(command -v flyctl || command -v fly || true)"
[ -n "$fly_cli" ] || refuse "neither flyctl nor fly is on PATH"
fly() { "$fly_cli" "$@"; }
fly_soon() { timeout 60 "$fly_cli" "$@"; }   # for calls that answer at once

# Rivet must run on exactly one Machine (one SQLite store on one volume).
machines() { fly machine list --app "$app" --json; }
list="$(machines)" || fail "could not list Machines"
count="$(jq 'length' <<< "$list" 2>/dev/null)" || fail "could not read the Machine list"
[ "$count" = 1 ] || refuse "expected exactly one Machine, found $count (the first deploy is by hand, docs/fly.md)"
prev_image="$(jq -r '.[0].config.image // empty' <<< "$list")"
[ -n "$prev_image" ] || refuse "the Machine has no image"

# The pipeline labels each image with its commit id. An image not labelled
# that way (the first deploy by hand) means the running commit is unknown.
label_of() { local i="${1%@*}"; i="${i##*/}"; [[ "$i" == *:* ]] && echo "${i##*:}"; return 0; }
prev_sha="$(label_of "$prev_image")"
[[ "$prev_sha" =~ ^[0-9a-f]{40}$ ]] && git cat-file -e "$prev_sha^{commit}" 2>/dev/null || prev_sha=""

if [ -n "$prev_sha" ]; then
    [ "$prev_sha" = "$sha" ] && { say "nothing to do: $sha is already running"; exit 0; }
    if git merge-base --is-ancestor "$sha" "$prev_sha"; then
        refuse "running commit $prev_sha is newer than $sha; never deploy backwards"
    fi
fi

# An older build refuses a newer database schema, so a schema change cannot
# be rolled back by redeploying the old image: it needs a finished snapshot
# first, and is not rolled back automatically. The schema is the MIGRATIONS
# list in the store (SQL may be inline or in any file), so a change to that
# list or to the migrations folder counts.
#   same     no change
#   added    only new migrations after the ones the running commit has
#   unsafe   anything else: one is gone (a revert: the build would refuse the
#            database and crash), or edited (it never runs again, so the
#            database would differ from the code), or the list is unreadable
#   unknown  the running commit is unknown
# The list ends at a line starting with "];", as rustfmt writes it: SQL or a
# comment inside it may hold those characters too.
migrations_of() {
    { git show "$1:$store_lib" 2>/dev/null || true; } | awk '/^(pub(\([a-z]+\))? )?const MIGRATIONS/ {on = 1} on {print} on && /^\];/ {exit}'
}
schema=unknown
if [ -n "$prev_sha" ]; then
    before="$(migrations_of "$prev_sha")"; after="$(migrations_of "$sha")"
    files="$(git diff --no-renames --name-status "$prev_sha" "$sha" -- "$migrations_dir")"
    schema=unsafe
    if [ -n "$before" ] && [ -n "$after" ] && ! grep -qv '^A' <<< "${files:-A}"; then
        if [ "$before" = "$after" ] && [ -z "$files" ]; then
            schema=same
        # The old list without its closing line starts the new one.
        elif [[ "$after" == "${before%$'\n'*}"$'\n'* ]]; then
            schema=added
        fi
    fi
fi
if [ "${ALLOW_MIGRATIONS:-}" != yes ]; then
    [ "$schema" != unknown ] || refuse "the running commit is unknown; start the deploy workflow by hand with migrations=yes"
    [ "$schema" != unsafe ] || refuse "a migration that $prev_sha runs is gone, edited or unreadable in $sha; add a new migration instead (docs/fly.md, Schema changes)"
fi

# Snapshot the volume before every deploy, not only before a schema change:
# a backup step that rarely runs is one nobody knows is broken. Fly returns
# as soon as a snapshot is scheduled; it is usable only once its status is
# "created" (waiting, then running, before that) and it has an id.
volume="$(jq -r '(.[0].config.mounts // []) | if length == 1 then .[0].volume // "" else "" end' <<< "$list")"
snapshot=""
take_snapshot() {
    local i now busy known="" errors=0
    [[ "$volume" == vol_* ]] || { say "the Machine does not have exactly one volume"; return 1; }
    for ((i = 1; i <= snapshot_tries; i++)); do
        [ "$i" = 1 ] || sleep "$snapshot_pause"
        if ! now="$(fly_soon volumes snapshots list "$volume" --app "$app" --json)" \
            || ! jq -e 'type == "array"' <<< "$now" > /dev/null 2>&1; then
            say "could not list the snapshots of $volume"
            errors=$((errors + 1)); [ "$errors" -lt 6 ] || return 1
        elif [ -z "$known" ]; then
            # One already under way (Fly's daily one) may have no id yet, so
            # it could be taken for ours. Users report that Fly refuses a
            # second one meanwhile.
            busy="$(jq '[.[] | select(.status == "waiting" or .status == "running")] | length' <<< "$now")"
            [ "$busy" = 0 ] || { say "waiting for another snapshot of $volume to finish"; continue; }
            if fly_soon volumes snapshots create "$volume" --app "$app"; then
                known="$(jq -c '[.[].id]' <<< "$now")"
            else
                say "could not start a snapshot of $volume"
                errors=$((errors + 1)); [ "$errors" -lt 6 ] || return 1
            fi
        else
            snapshot="$(jq -r --argjson known "$known" \
                '[.[] | select(.status == "created" and (.id // "") != "") | .id] - $known | .[0] // empty' <<< "$now")"
            [ -z "$snapshot" ] || return 0
        fi
    done
    say "no finished snapshot of $volume after $snapshot_tries checks"
    return 1
}
if take_snapshot; then
    say "snapshot $snapshot of $volume is finished"
    summary "Snapshot before this deploy: \`$snapshot\`."
elif [ "$schema" = same ]; then
    # The old image can still run on this database, so a rollback is safe.
    echo "::warning::No snapshot was taken before this deploy; the next schema change will be refused until that works"
    summary "Warning: no snapshot was taken before this deploy."
elif [ "${ALLOW_MIGRATIONS:-}" = yes ]; then
    say "no finished snapshot; going on because this run was started with migrations=yes"
    summary "Warning: no snapshot was taken before this deploy, which may change the database schema."
else
    refuse "the database schema may change and there is no finished snapshot of the volume; see docs/fly.md (Schema changes)"
fi

# The wait can take minutes. If the Machine changed meanwhile, everything
# decided above (never backwards, the schema, what to roll back to) is stale.
list="$(machines)" || fail "could not list Machines"
[ "$(jq -r 'if length == 1 then .[0].config.image // "" else "" end' <<< "$list")" = "$prev_image" ] \
    || refuse "the running image changed during the snapshot"

probe() { [ "$(curl -fsS --max-time 10 "$health_url" 2>/dev/null || true)" = ok ]; }
# Up within the wait: a new Machine takes a while to start.
healthy() {
    local i
    for ((i = 1; i <= probe_tries; i++)); do
        probe && return 0
        sleep "$probe_pause"
    done
    return 1
}
# Then up every time, with no retries: a Machine in a crash loop comes back
# between restarts, so a retrying check would let it through.
steady() {
    local i
    for ((i = 1; i <= 3; i++)); do
        probe || return 1
        [ "$i" = 3 ] || sleep "$probe_pause"
    done
}
# Healthy now, still healthy after a pause, and running the expected image.
verify() {
    local want="$1" now
    healthy || return 1
    sleep "$settle"
    steady || return 1
    now="$(machines)" || return 1
    [ "$(jq 'length' <<< "$now")" = 1 ] || return 1
    [ "$(jq -r '.[0].state' <<< "$now")" = started ] || return 1
    [ "$(label_of "$(jq -r '.[0].config.image // empty' <<< "$now")")" = "$want" ]
}

# What Rivet says of its own work: "ready", "not ready: <why>", "none" from a
# build that is older than the question, or "no answer". Never more than these
# words, whatever comes back: it ends up in the log.
readiness() {
    local got
    # The answer can wait 10 seconds for the database.
    got="$(curl -sS --max-time 15 -w ' %{http_code}' "$ready_url" 2>/dev/null)" || got=""
    case "$got" in
    "ready 200") echo ready ;;
    *" 404") echo none ;;
    *) grep -oxE 'not ready: [a-z ]{1,30} 503' <<< "$got" | sed 's/ 503$//' | grep . || echo "no answer" ;;
    esac
}
# Ready within the wait: the worker starts after the server. On top of
# verify, never instead of it. What was wrong before the deploy already is
# not its doing, and rolling back would keep out the build that repairs it;
# `rolled_back` allows a build from before there was a /readyz.
works() {
    local i now=""
    for ((i = 1; i <= probe_tries; i++)); do
        now="$(readiness)"
        [ "$now" != ready ] || return 0
        [ "${1:-}:$now" != rolled_back:none ] || return 0
        [ "$i" = "$probe_tries" ] || sleep "$probe_pause"
    done
    case "$was:$now" in
    *": no answer" | "no answer:"* | none:none) ;;
    "$now:$now" | "none:not ready: disk full" | "none:not ready: queue old")
        echo "::warning::Rivet is $now, as before this deploy; see docs/fly.md (Running it)"
        summary "Warning: Rivet is $now, as before this deploy."
        return 0 ;;
    esac
    say "Rivet is up but does not work: $now"
    return 1
}
was="$(readiness)"

say "deploying $sha to $app (running: ${prev_sha:-unknown}, schema: $schema)"
if fly deploy --app "$app" --config "$config" --ha=false --image-label "$sha" --wait-timeout 5m --yes \
    && verify "$sha" && works; then
    say "deployed $sha; $health_url answers ok"
    summary "Deployed \`$sha\` to $app."
    exit 0
fi

if [ "$schema" != same ]; then
    fail "$sha is not healthy, and the schema may have changed, so it was not rolled back automatically. Snapshot from before it: ${snapshot:-none taken by this run}. Turn RIVET_DEPLOY off and follow docs/fly.md (Rolling back by hand)"
fi
say "rolling back to $prev_sha"
rollback_config="$(mktemp)" || fail "could not make a temporary file for the rollback"
git show "$prev_sha:$config" > "$rollback_config" || fail "could not read $config at $prev_sha for the rollback"
if fly deploy --app "$app" --config "$rollback_config" --ha=false --image "$prev_image" --wait-timeout 5m --yes \
    && verify "$prev_sha" && works rolled_back; then
    fail "$sha was not healthy; rolled back to $prev_sha, which answers ok"
fi
fail "$sha was not healthy and the rollback to $prev_sha failed too; turn RIVET_DEPLOY off and follow docs/fly.md (Rolling back by hand)"
