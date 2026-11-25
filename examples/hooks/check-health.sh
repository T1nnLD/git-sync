#!/usr/bin/env bash
set -euo pipefail
case "${GIT_SYNC_SLOT:-}" in blue) port=3001 ;; green) port=3002 ;; *) exit 2 ;; esac
curl --silent --show-error --fail --max-time 5 "http://127.0.0.1:$port/health" |
  node /opt/git-sync-hooks/verify-health.js "${GIT_SYNC_SLOT}" "${GIT_SYNC_TARGET_SHA:?}"
