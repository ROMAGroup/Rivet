#!/bin/bash
# Deploys one commit of Rivet to Fly and rolls back if it is not healthy.
# Run by .github/workflows/deploy.yml after CI passes on main; see
# docs/fly.md ("Automated deploys"). Never run it by hand.
#
# Environment:
#   FLY_API_TOKEN     app-scoped deploy token (from the production
#                     environment; flyctl reads it, this script never prints it)
#   RIVET_DEPLOY      kill switch: anything but "on" stops before touching Fly
#   DEPLOY_SHA        the commit to deploy (full 40-character id)
#   ALLOW_MIGRATIONS  "yes" only for a hand-started run that may change the
#                     database schema; anything else refuses such a deploy
# Optional, for tests: FLY_CONFIG (default fly.toml), MAIN_REF (default
# origin/main), PROBE_TRIES, PROBE_PAUSE, SETTLE_SECONDS, HEALTH_URL.
#
# Exit status: 0 deployed, or nothing to do; 1 deploy failed (rolled back
# when that was safe); 2 refused before deploying.
set -euo pipefail

config="${FLY_CONFIG:-fly.toml}"
main_ref="${MAIN_REF:-origin/main}"
probe_tries="${PROBE_TRIES:-12}"
probe_pause="${PROBE_PAUSE:-5}"
settle="${SETTLE_SECONDS:-30}"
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

# GitHub's setup-flyctl puts only `flyctl` on PATH; a desktop install also
# has `fly`. Call whichever is there, by its full path.
fly_cli="$(command -v flyctl || command -v fly || true)"
[ -n "$fly_cli" ] || refuse "neither flyctl nor fly is on PATH"
fly() { "$fly_cli" "$@"; }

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
# be rolled back by redeploying the old image. Such deploys are started by
# hand with migrations=yes, and are not rolled back automatically. The
# schema is the MIGRATIONS list in the store (SQL may be inline or in any
# file), so a change to that list or to the migrations folder counts.
migrations_of() {
    { git show "$1:$store_lib" 2>/dev/null || true; } | awk '/^(pub(\([a-z]+\))? )?const MIGRATIONS/ {on = 1} on {print} on && /\];/ {exit}'
}
if [ -z "$prev_sha" ]; then
    schema="unknown"
else
    before="$(migrations_of "$prev_sha")"; after="$(migrations_of "$sha")"
    if [ -z "$before" ] || [ -z "$after" ]; then
        schema="unknown"
    elif [ "$before" = "$after" ] && git diff --quiet "$prev_sha" "$sha" -- "$migrations_dir"; then
        schema="same"
    else
        schema="changed"
    fi
fi
if [ "$schema" != same ] && [ "${ALLOW_MIGRATIONS:-}" != yes ]; then
    refuse "the database schema may change (running commit: ${prev_sha:-unknown}); start the deploy workflow by hand with migrations=yes"
fi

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

say "deploying $sha to $app (running: ${prev_sha:-unknown}, schema: $schema)"
if fly deploy --app "$app" --config "$config" --ha=false --image-label "$sha" --wait-timeout 5m --yes \
    && verify "$sha"; then
    say "deployed $sha; $health_url answers ok"
    summary "Deployed \`$sha\` to $app."
    exit 0
fi

if [ "$schema" != same ]; then
    fail "$sha is not healthy, and the schema may have changed, so it was not rolled back automatically. Turn RIVET_DEPLOY off and follow docs/fly.md (Rolling back by hand)"
fi
say "rolling back to $prev_sha"
rollback_config="$(mktemp)" || fail "could not make a temporary file for the rollback"
git show "$prev_sha:$config" > "$rollback_config" || fail "could not read $config at $prev_sha for the rollback"
if fly deploy --app "$app" --config "$rollback_config" --ha=false --image "$prev_image" --wait-timeout 5m --yes \
    && verify "$prev_sha"; then
    fail "$sha was not healthy; rolled back to $prev_sha, which answers ok"
fi
fail "$sha was not healthy and the rollback to $prev_sha failed too; turn RIVET_DEPLOY off and follow docs/fly.md (Rolling back by hand)"
