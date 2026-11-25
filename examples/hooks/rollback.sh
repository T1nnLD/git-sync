#!/usr/bin/env bash
set -euo pipefail
case "${GIT_SYNC_SLOT:-}" in blue|green) ;; *) exit 2 ;; esac
sudo -n /usr/bin/systemctl start "git-sync-proxy@${GIT_SYNC_SLOT}.service"
