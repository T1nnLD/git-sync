#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  blue) checkout=/srv/git-sync-demo-blue; port=3001 ;;
  green) checkout=/srv/git-sync-demo-green; port=3002 ;;
  standard) checkout=/srv/git-sync-demo-control; port=3000 ;;
  *) echo 'Expected blue, green, or standard' >&2; exit 2 ;;
esac
cd "$checkout"
export RELEASE_SHA
RELEASE_SHA=$(git rev-parse --verify HEAD)
export GIT_SYNC_SLOT="$1" PORT="$port"
exec /usr/bin/node src/server.js
