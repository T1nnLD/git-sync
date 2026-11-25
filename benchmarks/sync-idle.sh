#!/usr/bin/env bash
# Linux preliminary sync-only baseline. Never uses the caller's checkout as a fixture.
set -euo pipefail
binary=$(realpath "${1:?usage: sync-idle.sh RELEASE_BINARY [SECONDS=600] [WARMUP=20]}")
seconds=${2:-600}
warmup=${3:-20}
[[ $seconds =~ ^[1-9][0-9]*$ && $warmup =~ ^[0-9]+$ ]]
run=$(mktemp -d /tmp/git-sync-idle.XXXXXXXX)
pid=
cleanup() {
  if [[ -n $pid ]]; then
    kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM
printf 'raw artifacts: %s\n' "$run"
cp "$binary" "$run/agent"
strip "$run/agent"
{
  date -u +%FT%TZ
  uname -a
  rustc --version
  cargo --version
  git --version
  getconf GNU_LIBC_VERSION
  (nginx -v) 2>&1 || true
  lscpu
  cat /proc/self/cgroup
  cg=$(awk -F: '$1==0 {print $3}' /proc/self/cgroup)
  while :; do
    for limit in cpu.max memory.max; do
      f="/sys/fs/cgroup$cg/$limit"
      if [[ -r $f ]]; then printf '%s: ' "$f"; cat "$f"; fi
    done
    [[ $cg == / ]] && break
    cg=$(dirname "$cg")
  done
  file "$run/agent"
  stat -c 'stripped_bytes=%s' "$run/agent"
  sha256sum "$run/agent"
  ldd "$run/agent"
} > "$run/environment.txt"
git init -q --bare --initial-branch=main "$run/remote.git"
git clone -q "$run/remote.git" "$run/work"
printf 'isolated baseline fixture\n' > "$run/work/payload.txt"
git -C "$run/work" add payload.txt
git -C "$run/work" -c user.name=Baseline -c user.email=baseline@example.invalid commit -qm fixture
git -C "$run/work" push -q origin main
git -C "$run/work" count-objects -v > "$run/fixture.txt"
wc -c "$run/work/payload.txt" >> "$run/fixture.txt"
# Keep configuration outside worktree, so dirty-worktree protection remains enabled.
cat > "$run/config.yaml" <<'YAML'
config:
  branch: main
  interval: 10
  logging:
    enabled: false
YAML
(cd "$run/work"; exec "$run/agent" -c "$run/config.yaml" --no-tui) > "$run/agent.log" 2>&1 &
pid=$!
sleep "$warmup"
kill -0 "$pid"
hz=$(getconf CLK_TCK)
start=$(awk '{print $1}' /proc/uptime)
printf 'elapsed_s rss_kib pss_kib self_ticks waited_child_ticks\n' > "$run/samples.tsv"
for ((i=0; i<=seconds; i++)); do
  # /proc/stat comm may contain spaces; remove everything through the final ') '.
  statline=$(cat "/proc/$pid/stat")
  fields=${statline##*) }
  read -ra values <<< "$fields"
  rss=$(awk '/^VmRSS:/ {print $2}' "/proc/$pid/status")
  pss=$(awk '/^Pss:/ {print $2}' "/proc/$pid/smaps_rollup")
  elapsed=$(awk -v start="$start" '{printf "%.2f", $1-start}' /proc/uptime)
  printf '%s %s %s %s %s\n' "$elapsed" "$rss" "$pss" \
    "$((values[11]+values[12]))" "$((values[13]+values[14]))" >> "$run/samples.tsv"
  if ((i == 0 || i == seconds)); then
    ps -p "$pid" --ppid "$pid" -o pid,ppid,pgid,rss,comm > "$run/processes-$i.txt"
  fi
  if ((i < seconds)); then sleep 1; fi
done
awk -v hz="$hz" 'NR==2 {first=$4+$5; self=$4; child=$5; min=$2; start=$1} NR>1 {sum+=$2; n++; if($2<min)min=$2; if($2>max)max=$2; last=$4+$5; t=$1-start; ls=$4; lc=$5} END {printf "duration_s=%.2f\nrss_min_kib=%d\nrss_mean_kib=%.1f\nrss_max_kib=%d\ncpu_self_ticks=%d\ncpu_waited_child_ticks=%d\ncpu_total_percent_one_core=%.4f\n", t,min,sum/n,max,ls-self,lc-child,100*(last-first)/hz/t}' "$run/samples.tsv" | tee "$run/summary.txt"
printf 'CLK_TCK=%s\n' "$hz" >> "$run/summary.txt"
# TERM is handled by the agent; it owns termination/reaping of its Git commands.
cleanup
pid=
printf 'complete; artifacts retained in %s\n' "$run"
