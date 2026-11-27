# Managed v2: подробный справочник

[← README](../README.md) · [Быстрый старт](../QUICKSTART.ru.md) · [Режим v1](LEGACY.md)

Подробности жизненного цикла, восстановления, ограничений и проверок. Технический справочник сохранён на английском; пошаговая инструкция — на русском по ссылке выше.

## Configuration and lifecycle

Managed mode uses the strict [v2 example](../examples/managed.yaml), which
can be validated outside a Git checkout. `init --dry-run` prints a
stable project identifier and planned XDG paths without creating files or services:

```bash
git-sync -c /path/to/managed.yaml --validate-config
git-sync -c /path/to/managed.yaml --print-effective-config
git-sync init -c /path/to/managed.yaml --dry-run
```

`init --foreground -c PATH` runs managed **blue/green deployment**: it creates
private managed directories, one bare Git repository and two detached worktrees,
runs an optional build, starts the blue app and private nginx, and checks HTTP
readiness. It polls the configured Git branch, builds and checks the inactive
slot, switches nginx, verifies the new route, records success, then drains and
stops the old app. It supervises both processes with bounded restart attempts.
The app runs in its slot worktree and must stay in the foreground, listen on
`127.0.0.1` at the supplied `PORT`, and return a successful HTTP status at
`app.healthcheck`. App and build commands execute directly as argv, without a shell.
Plain `init` provisions the project and enables one user-systemd service running
the same managed agent. It requires a reachable user bus and linger enabled for
that user (`loginctl enable-linger USER`, subject to host policy). It never enables
linger or uses sudo itself. A successful start request does not establish HTTP
readiness: inspect logs and probe the configured health URL.

Use `status`, `logs --stream agent --lines 100`, `start`, `stop`, `restart`, and
`remove`, each with `-c PATH`. Log streams are `agent`, `blue`, `green`, `proxy`,
and `build`. Status reports the lock, durable release state and systemd properties;
it is not an HTTP health check. Remove disables and stops only this project's
owned unit and preserves all project data. Repeated init accepts the same owned
unit while the agent is running. Changed installation settings require remove
and init again. Keep the executable at a stable path outside managed worktrees.
The unit snapshots HOME/PATH/XDG paths, not credentials or arbitrary environment.
Use persistent noninteractive Git authentication available to the service user.

The existing v1 hook mode remains available. `init --dry-run` does not check
dependencies, port availability or the remote. Project identity follows the
canonical original config path; moving that file changes identity. Provisioning
persists provenance, so subsequent init can use the managed config copy with the
same identity. Edit the printed **managed config** and restart the foreground
agent or service; the original input is not recopied over it. Missing XDG roots use HOME
defaults; missing XDG_RUNTIME_DIR uses the private project state/runtime directory.

## Deployment and recovery

Managed mode requires Linux procfs, Git, nginx and the app runtime. It checks that
the app process group owns its automatically selected loopback listener before
trusting readiness, and verifies a private nginx route token. An initial build
that failed or was interrupted is not automatically replayed. Failed candidate
SHAs are remembered and skipped on later polls; a new descendant commit can be
attempted. Restart serves the persisted last-good slot/SHA without rebuilding it.
An interrupted candidate is not automatically replayed. After inspection, stop
the agent and use `recover --retry-failed -c PATH`, then start it. Recovery requires
the runtime lock and free listen address, clears retry intent, and preserves the
last-good release and files. It refuses ambiguous rollback or pending cleanup;
restart normally to restore last-good/finish cleanup before authorizing a retry.
Build steps and external side effects must be safe to repeat before using recovery.

Before switching, failures leave the old route intact. If the proxy check fails
after switching, the agent restores and verifies the previous route. A failed
rollback or state write stops the managed process tree with an error. Initial
Git setup that was interrupted, or a last-good worktree whose HEAD disagrees with
state, requires inspection. Unknown state versions and inconsistent intent logs
are rejected. Forced agent death with surviving children is a separate limitation
described below; last-good recovery does not adopt arbitrary processes by PID.

Managed updates require fast-forward history relative to both the active release
and the last fetched target, including a failed candidate. This prevents a branch
rewind from silently replaying an earlier failed build. Updates reject submodules, hidden index
flags and tracked modifications in the candidate slot. Untracked build outputs
are preserved; a collision with tracked paths in the next release blocks that
candidate. Builds must manage their own generated artifacts, and persistent app
data belongs outside the worktrees. Only the two worktrees are maintained; Git
object storage and arbitrary build-output retention are not yet size-bounded.
Remote failures use capped backoff while the current app continues serving.

SIGINT/SIGTERM stop the owned app/proxy groups. The installed systemd unit uses
`KillMode=control-group` and bounded shutdown to clean up children after agent
SIGKILL, then restarts the last-good release. Foreground mode needs an external
cgroup supervisor for this guarantee. Logout/reboot have not been tested here.

## Logs and supervision

Managed logs live in the project's state directory: five streams, 2 MiB per file
and three rotations each (40 MiB total). Child output also keeps bounded 64 KiB
tails. Build output is logged as bounded tails when the command finishes. Known
environment/flag secrets are masked; arbitrary literal or transformed secrets
cannot be inferred. Oversized lines are omitted. File errors reach the supervisor.
Service stderr, including early startup errors, is available with
`journalctl --user -u UNIT -n 50` (init prints the unit name). The host's journal
retention is separate from the 40 MiB project log limit. `logs` reads only the
selected current log file, up to its last 64 KiB and 1–1000 requested lines;
it does not follow output or read rotated files.

Ongoing HTTP checks default to `health: { interval_secs: 10, failures: 3 }`.
Consecutive failures trigger a bounded restart of the same release without a
build. Direct app and routed proxy health are checked separately. Checks pause
during synchronous Git/build/deploy operations and resume afterward; this is not
an independent high-availability watchdog. Restart budgets are per agent run;
systemd additionally rate-limits agent restarts. Live tests cover incremental
chunked responses, WebSocket upgrade/frame forwarding, and forced end of a long
stream within the configured drain/shutdown period during a deployment. Long
connections can be interrupted at that deadline. Automatic Git/build-artifact
retention remains pending.

## Live tests and resource measurements

Run the opt-in foreground live tests after installing nginx (Linux and loopback
socket access required). The application and build fixtures are Rust test helpers:

```bash
cargo test --locked --test managed_live -- --ignored --test-threads=1 --skip managed_systemd_cgroup --skip managed_idle_resource_budget
```

They use private temporary repositories, ports and nginx configuration. The CI
workflow also runs these tests. The obsolete Python harness has been removed;
its completed checks are described in [the historical report](../tests/BLUE_GREEN_LIVE.md).

The separate systemd test creates and removes a transient user unit, without
changing linger or installing a permanent service. Run it only where a real
user manager is available:

```bash
cargo test --locked --test managed_live managed_systemd_cgroup_survives_agent_sigkill -- --ignored --exact
```

The ten-minute resource check requires an explicitly selected release binary:

```bash
cargo build --release --locked
GIT_SYNC_TEST_BINARY="$PWD/target/release/git-sync" cargo test --locked --test managed_live managed_idle_resource_budget -- --ignored --exact --nocapture
```

It samples agent/nginx RSS and CPU including reaped Git children, reports app
memory separately, and checks the 20/50 MiB RSS and 0.5% CPU idle budgets. This
local-remote fixture does not measure a real application's build/deploy cost.
See the [measured resource report](../benchmarks/MANAGED-2026-11-26.md) for the historical
artifact and fixture: stripped
binary 1.94 MiB, peak sampled agent RSS 4.20 MiB, agent + nginx 15.98 MiB,
and mean CPU 0.2507% of one core over 602 seconds on the described local fixture.
These measurements do not establish resource usage for the current checkout or
for a different application or remote.

## Defaults and accepted values

V2 defaults: polling 10 seconds, three app-readiness attempts and a per-agent-run
budget of three restarts each for the app and proxy, with five seconds before a restart;
10-second drain; Git/build/startup/healthcheck/shutdown timeouts are respectively
60/300/30/5/10 seconds. App and optional build commands are argv arrays. Use native
Git SSH/credential helpers: credential-bearing repository URLs are rejected.
Remote URLs currently support HTTPS, SSH and scp syntax with DNS/IPv4 hosts;
absolute local paths are also supported. URL escapes, query strings and fragments
are unsupported; healthcheck is a plain ASCII absolute path. Listen requires a
numeric IP and port 1024–65535. Effective config output masks URL and all argv.

