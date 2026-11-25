#!/usr/bin/env bash
set -euo pipefail
[[ "$EUID" -eq 0 ]]
exec 9>/run/lock/git-sync-demo-proxy.lock
/usr/bin/flock -w 10 9
case "${1:-}" in blue|green) ;; *) exit 2 ;; esac
# Root-owned directory and sources; never read paths or shell from deploy user.
cd /etc/nginx/git-sync-demo
previous=$(readlink active.conf)
restore() {
  ln -s -- "$previous" active.conf.next
  mv -Tf -- active.conf.next active.conf
  /usr/sbin/nginx -t && /usr/bin/systemctl reload nginx.service
}
trap 'restore' ERR
ln -s -- "$1.conf" active.conf.next
mv -Tf -- active.conf.next active.conf
/usr/sbin/nginx -t
/usr/bin/systemctl reload nginx.service
trap - ERR
