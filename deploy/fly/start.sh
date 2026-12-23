#!/bin/bash
# Starts Rivet's webhook server and worker on one Fly Machine, against the
# store on the volume at $RIVET_DATA. Runs as root only to prepare the
# volume and the key file, then runs both processes as the `rivet` user.
# If either process exits, this script exits and Fly restarts the Machine.
set -euo pipefail
umask 027

data="${RIVET_DATA:-/data}"
db="$data/rivet.db"
as_rivet=(setpriv --reuid=rivet --regid=rivet --init-groups)

mkdir -p "$data/repos"
chown -h rivet:rivet "$data" "$data/repos"
[ -e "$db" ] && chown -h rivet:rivet "$db"*

# The App's private key arrives as a Fly secret holding the .pem file,
# base64-encoded. Write it to a file only the rivet user can read; Rivet
# reads keys from files, never from the environment.
if [ -n "${RIVET_GITHUB_PRIVATE_KEY_B64:-}" ]; then
    install -d -m 700 -o rivet -g rivet /run/rivet
    key=/run/rivet/github-app.pem
    (umask 077 && printf '%s' "$RIVET_GITHUB_PRIVATE_KEY_B64" | base64 -d > "$key")
    chown rivet:rivet "$key"
    export RIVET_GITHUB_PRIVATE_KEY_FILE="$key"
fi
unset RIVET_GITHUB_PRIVATE_KEY_B64

# Save Rivet's settings for `rivet-cmd`, so admin commands run over
# `fly ssh console` see the same configuration as the services. None of them
# needs the webhook secret.
install -d -m 700 /run/rivet-admin
(umask 077 && declare -px | grep '^declare -x RIVET_' | grep -v '^declare -x RIVET_GITHUB_WEBHOOK_SECRET' > /run/rivet-admin/env || true)

# glibc keeps freed memory for each thread, and `rivet serve` starts one for
# each connection: large bodies left it holding a third more than it used.
export MALLOC_ARENA_MAX=2

# A full volume would keep the store from opening at all. Git mirrors can be
# fetched again, so they give way first.
"${as_rivet[@]}" rivet make-room --data "$data/repos" || true

# Create or migrate the store once, before two processes open it.
"${as_rivet[@]}" rivet status --db "$db" > /dev/null

# Left by the last worker. What `/readyz` says is about this one.
rm -f "$db.worker.beat"

"${as_rivet[@]}" rivet serve --db "$db" --addr 0.0.0.0:8080 &
serve=$!
# The webhook secret is for the server only: the worker reads what strangers
# wrote, and runs Git on it.
env -u RIVET_GITHUB_WEBHOOK_SECRET -u RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS -u RIVET_GITHUB_WEBHOOK_SECRET_FILE \
    "${as_rivet[@]}" rivet worker --db "$db" --data "$data/repos" &
worker=$!

trap 'kill -TERM "$serve" "$worker" 2>/dev/null' TERM INT
status=0
wait -n "$serve" "$worker" || status=$?
kill -TERM "$serve" "$worker" 2>/dev/null || true
wait || true
exit "$status"
