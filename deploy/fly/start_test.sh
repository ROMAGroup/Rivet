#!/bin/bash
# Tests deploy/fly/start.sh without Docker or Fly: runs it as root against a
# temporary data directory, with a stub `rivet` that only sleeps.
# Needs root, `setpriv`, `useradd` and a `rivet` user (created if missing).
# Usage: sudo deploy/fly/start_test.sh [path/to/start.sh]
# Review of Rivet PR #15. Claude-Session: https://claude.ai/code/session_01DUMY7qY2SKCd6R8J46eW9S
set -uo pipefail
start="$(realpath "${1:-$(dirname "$0")/start.sh}")"
[ "$(id -u)" = 0 ] || { echo "run as root"; exit 2; }
id rivet >/dev/null 2>&1 || useradd --system --home-dir /data --shell /usr/sbin/nologin rivet

work="$(mktemp -d)"
chmod 755 "$work"
mkdir -p "$work/bin" "$work/data" "$work/root"
cat > "$work/bin/rivet" <<'STUB'
#!/bin/sh
case "$1" in status|make-room) echo "$*" >> "$RIVET_DATA/../calls"; exit 0 ;; *) exec sleep 60 ;; esac
STUB
chmod 755 "$work/bin/rivet"
install -o rivet -g rivet /dev/null "$work/calls"
echo root-only > "$work/root/file"
mkdir "$work/root/dir"
openssl genrsa -out "$work/key.pem" 2048 2>/dev/null

fails=0
check() { if eval "$2"; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi; }
# A Windows clone with core.autocrlf would give these scripts CRLF endings,
# and the container then fails to start; .gitattributes forces LF.
# Fails if git itself fails (no .git, as in an export), not only on CRLF.
check "shell scripts are checked out with LF endings on every OS" \
    'attrs="$(cd "$(dirname "$start")" && git check-attr eol -- *.sh)" && [ -n "$attrs" ] && ! grep -qv ": eol: lf$" <<<"$attrs"'
check "start script has no carriage returns" '! grep -q $'"'"'\r'"'"' "$start"'
boot() {
    rm -f /run/rivet/github-app.pem
    PATH="$work/bin:$PATH" RIVET_DATA="$work/data" RIVET_GITHUB_CLIENT_ID=Iv1.x \
        RIVET_GITHUB_WEBHOOK_SECRET=canary-1 RIVET_GITHUB_WEBHOOK_SECRET_PREVIOUS=canary-2 \
        RIVET_GITHUB_PRIVATE_KEY_B64="$(base64 -w0 "$work/key.pem")" \
        bash "$start" > "$work/log" 2>&1 &
    pid=$!
    sleep 1
}
stop() { kill -TERM "$pid" 2>/dev/null; wait "$pid" 2>/dev/null; }
as_rivet() { setpriv --reuid=rivet --regid=rivet --init-groups "$@"; }

# First boot: store and key are set up as intended.
touch "$work/data/rivet.db.worker.beat"
boot
check "the last worker's sign of life is gone" '[ ! -e "$work/data/rivet.db.worker.beat" ]'
check "key file is mode 600 and owned by rivet" \
    '[ "$(stat -c %a:%U /run/rivet/github-app.pem)" = 600:rivet ]'
check "key file matches the secret" 'cmp -s "$work/key.pem" /run/rivet/github-app.pem'
children=$(pgrep -P "$pid" -x sleep | tr '\n' ' ')
check "both services run" '[ "$(wc -w <<< "$children")" -eq 2 ]'
check "room is made before the store is opened" \
    '[ "$(cut -d" " -f1 "$work/calls" | tr "\n" " ")" = "make-room status " ]'
owners=$(for c in $children; do stat -c %U "/proc/$c"; done | sort -u)
check "services run as rivet" '[ "$owners" = rivet ]'
leaks=$(for c in $children; do tr '\0' '\n' < "/proc/$c/environ"; done | grep -c PRIVATE_KEY_B64)
check "services don't see the base64 key" '[ "$leaks" = 0 ]'
has() { tr '\0' '\n' < "/proc/$1/environ" | grep -c "$2"; }
server=$(pgrep -o -P "$pid" -x sleep); worker=$(pgrep -n -P "$pid" -x sleep)
check "the server gets both webhook secrets" '[ "$(has "$server" canary)" = 2 ]'
check "the worker gets neither, but the other settings" '[ "$(has "$worker" canary)" = 0 ] && [ "$(has "$worker" RIVET_GITHUB_CLIENT_ID)" = 1 ]'
check "admin commands get the settings without them" 'grep -q RIVET_GITHUB_CLIENT_ID /run/rivet-admin/env && ! grep -q canary /run/rivet-admin/env'
kill -KILL "$(pgrep -n -P "$pid" -x sleep)"   # the worker, started last
sleep 1
check "script stops when the worker dies" '! kill -0 "$pid" 2>/dev/null'
wait "$pid"; code=$?
check "script exits non-zero when a service dies" '[ "$code" -ne 0 ]'

# The rivet user (say, a compromised service) plants links on the volume.
touch "$work/data/rivet.db"; chown rivet:rivet "$work/data/rivet.db"
as_rivet ln -s "$work/root/file" "$work/data/rivet.db-x"
rmdir "$work/data/repos" 2>/dev/null || true
as_rivet ln -s "$work/root/dir" "$work/data/repos"
boot; stop
check "a link named rivet.db-* doesn't hand root's file to rivet" \
    '[ "$(stat -c %U "$work/root/file")" = root ]'
check "a link named repos doesn't hand root's directory to rivet" \
    '[ "$(stat -c %U "$work/root/dir")" = root ]'

rm -rf -- "$work"
echo "$fails failed"
[ "$fails" -eq 0 ]
