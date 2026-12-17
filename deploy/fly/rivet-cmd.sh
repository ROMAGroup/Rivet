#!/bin/bash
# Runs a rivet command as the service user with the service's settings.
# For `fly ssh console`, for example:
#   rivet-cmd reconcile --db /data/rivet.db --data /data/repos --repo github:OWNER/NAME
set -euo pipefail
# shellcheck source=/dev/null
source /run/rivet-admin/env
exec setpriv --reuid=rivet --regid=rivet --init-groups rivet "$@"
