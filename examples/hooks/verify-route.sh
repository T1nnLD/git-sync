#!/usr/bin/env bash
set -euo pipefail
case "${GIT_SYNC_SLOT:-}" in blue|green) ;; *) exit 2 ;; esac
# The agent supplies the restored slot and its old SHA during rollback.
curl --silent --show-error --fail --max-time 5 http://127.0.0.1:8088/health |
  node /opt/git-sync-hooks/verify-health.js "${GIT_SYNC_SLOT}" "${GIT_SYNC_TARGET_SHA:?}"
