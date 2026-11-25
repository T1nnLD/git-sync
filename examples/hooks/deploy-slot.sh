#!/usr/bin/env bash
set -euo pipefail
case "${GIT_SYNC_SLOT:-}" in blue|green) ;; *) echo 'Invalid target slot' >&2; exit 2 ;; esac
# The agent has already checked out the selected SHA in this inactive worktree.
actual=$(git rev-parse --verify HEAD)
[[ "$actual" == "${GIT_SYNC_TARGET_SHA:?Missing target SHA}" ]]
[[ "$(git symbolic-ref -q HEAD || true)" == '' ]]
node --check src/server.js
systemctl --user restart "git-sync-demo@${GIT_SYNC_SLOT}.service"
