# git-sync

A Rust Git synchronization and deployment agent for Unix. It fetches one configured remote branch, resolves a commit SHA, checks checkout safety, synchronizes to that SHA, and records deployment success only after required commands and readiness checks complete. Linux is the supported environment for the supplied systemd/nginx examples.

[Короткая инструкция на русском](QUICKSTART.ru.md) covers the recommended managed v2 setup and daily commands. The checkout-based instructions below also cover the existing v1 hook mode.

## Build and run

```bash
# Run from the repository root (the directory containing Cargo.toml).
cargo build --locked
cargo test --locked
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
```

The executable is `target/debug/git-sync` (or `target/release/git-sync` after
`cargo build --release --locked`). This repository includes the example
`git-sync.conf.yaml`, the Node demo at `src/server.js` (built-in modules only),
and the [development plan](MANAGED_MODE_PLAN.md) and [task history](TODO.md).

Run the binary from the repository it should synchronize. Use a dedicated deployment checkout, and keep configuration, secrets, persistent application data, and service definitions outside every synchronized checkout. Relative configuration paths resolve from the current directory when present, otherwise from the repository root; paths inside the configuration resolve relative to its file.

```bash
cd /srv/git-sync-demo-control
/path/to/git-sync -c /etc/git-sync/demo.yaml --validate-config
/path/to/git-sync -c /etc/git-sync/demo.yaml --once --no-tui
```

The configuration is read once; restart the agent to apply changes. A clean checkout does not implicitly trigger a first deployment. Use `--launch-deploy` to deploy the fetched target even when the checkout already matches it. The binary must exist outside a checkout that deployment can replace.

## CLI

Managed mode uses the strict [v2 example](examples/managed.yaml), which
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

Managed logs live in the project's state directory: five streams, 2 MiB per file
and three rotations each (40 MiB total). Child output also keeps bounded 64 KiB
tails. Build output is logged as bounded tails when the command finishes. Known
environment/flag secrets are masked; arbitrary literal or transformed secrets
cannot be inferred. Oversized lines are omitted. File errors reach the supervisor.
Early startup errors are available through the service's journalctl stderr.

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

Run the opt-in foreground live tests after installing nginx (Linux and loopback
socket access required). The application and build fixtures are Rust test helpers:

```bash
cargo test --locked --test managed_live -- --ignored --test-threads=1 --skip managed_systemd_cgroup --skip managed_idle_resource_budget
```

They use private temporary repositories, ports and nginx configuration. The CI
workflow also runs these tests. The obsolete Python harness has been removed;
its completed checks are described in [the historical report](tests/BLUE_GREEN_LIVE.md).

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
See the [measured resource report](benchmarks/MANAGED-2026-11-26.md): stripped
binary 1.94 MiB, peak sampled agent RSS 4.20 MiB, agent + nginx 15.98 MiB,
and mean CPU 0.2507% of one core over 602 seconds on the described local fixture.

V2 defaults: polling 10 seconds, three retry attempts with a five-second delay,
10-second drain; Git/build/startup/healthcheck/shutdown timeouts are respectively
60/300/30/5/10 seconds. App and optional build commands are argv arrays. Use native
Git SSH/credential helpers: credential-bearing repository URLs are rejected.
Remote URLs currently support HTTPS, SSH and scp syntax with DNS/IPv4 hosts;
absolute local paths are also supported. URL escapes, query strings and fragments
are unsupported; healthcheck is a plain ASCII absolute path. Listen requires a
numeric IP and port 1024–65535. Effective config output masks URL and all argv.

| Option | Behavior |
| --- | --- |
| `-c PATH` | Configuration file; default `./git-sync.conf.yaml`. |
| `init --dry-run -c PATH` | Validate managed v2 config and print planned paths; no provisioning or service launch yet. |
| `init -c PATH` | Provision managed v2 and enable its user-systemd service; requires user bus and linger. |
| `init --foreground -c PATH` | Provision and supervise managed blue/green updates in the current process. |
| `status`, `logs`, `start`, `stop`, `restart`, `remove` | Inspect and control managed v2; use `-c PATH` for the project. Remove preserves project files. |
| `recover --retry-failed -c PATH` | Explicitly clear a stopped managed project's retry prohibition, preserving last-good and files. |
| `--generate-config` | Generate defaults for the current branch; refuses to overwrite an existing file. |
| `--validate-config` | Validate schema, bounds, configured paths and command form without fetch, reset or hooks; does not test remote connectivity. |
| `--print-effective-config` | Print defaults and configured values with command strings and Telegram endpoint/chat details redacted, after validation. |
| `--once` | Perform one iteration and exit; suitable for scheduled checks and automation. |
| `--dry-run` | Resolve the target from **cached remote refs**, display the plan and persisted phase, and check checkout safety. No fetch, reset or hooks; cached refs may be stale or absent. Acquires the runtime lock and may create its directory/lock file, but does not save deployment state. |
| `--no-tui` | Use plain output. Non-terminal stdout also disables the dashboard automatically. |
| `--launch-deploy` | Fetch first, then force deployment of that selected SHA. |
| `--retry-failed` | Authorize replay of a failed standard deployment after operator inspection; resets its retry counter. Does not authorize an ambiguous blue/green recovery. |

Successful runtime commands return status `0`; operational failures return `1`. With `--once`, a failed iteration returns `1`; the polling daemon reports iteration failures and continues until stopped. Argument syntax errors use clap's parser exit status. SIGINT/SIGTERM interrupt polling/owned commands; independently supervised services remain running.

## Configuration

See [standard.yaml](examples/standard.yaml), [blue-green.yaml](examples/blue-green.yaml), and the [provisioning instructions](examples/README.md). A minimal sync-only configuration is:

```yaml
config:
  branch: main
  remote: origin
  interval: 10
  deploy: []
  logging:
    enabled: true
```

Unknown YAML fields are errors, including nested configuration fields. `interval` must be finite and between 0.1 and 86400 seconds. Timeout/delay fields must be between 1 and 86400 seconds; retry and healthcheck attempt counts between 1 and 100. Defaults are command timeout 120 seconds, Git timeout 30 seconds, healthcheck timeout 10 seconds, and three healthcheck attempts. Healthcheck retries have a short bounded pause.

`retry` defaults to three attempts, an initial delay of five seconds, a maximum delay of 300 seconds, and **`allow_replay: false`**. That default is intentional: migrations, activation commands, and other hooks may have nonrepeatable side effects. Enable automatic replay only for an inspected idempotent pipeline. Backoff grows exponentially up to its configured cap; failures retain their SHA and diagnostic state. A newer remote SHA waits while an earlier failed deployment needs recovery.

`ignore` contains Git pathspec patterns excluded from the decision to trigger deployment. It **does not preserve local files**: synchronization still updates the full tracked tree, including ignored paths. Empty commits and different SHAs with equal relevant trees synchronize without deploying unless explicitly forced. No skip-worktree/assume-unchanged flags are written. Existing such flags cause refusal; back up local data and clear them manually before proceeding.

Tracked local edits block reset by default. `allow_dirty_reset: true` explicitly opts into destructive replacement of tracked local edits and is appropriate only for disposable deployment checkouts. This flag governs uncommitted tracked edits only. Committed divergence uses the separate `allow_history_rewrite` flag (default `false`): HEAD must be an ancestor of the fetched target, including in a slot worktree, unless this explicit opt-in permits replacement after a force-push or local divergent commits. Review and back up those commits first. An attached control checkout must be on the configured branch; detached control checkouts are accepted. Neither opt-in changes the other policy. Untracked collisions with the target release still block synchronization, including collisions involving ignored untracked files. Submodules and invalid UTF-8 Git output/file names are unsupported and fail closed. Git paths are read using NUL separation. Git output is bounded to 16 MiB; truncation is an error rather than an incomplete safety check.

## Commands, services and logs

Commands run as foreground Bash commands with `pipefail`, separate deadlines, and an owned process group. A failing command on the left of a pipeline fails the step. Output is drained while commands run, keeping bounded diagnostic tails of 64 KiB per stream. Timeouts/cancellation terminate the owned group and wait for the child. A trailing `&` is rejected; services must be started through a supervisor such as systemd or a container runtime. Avoid shell constructions that evade supervision. Deployment success means every required foreground step succeeded, so standard pipelines should include an explicit readiness check.

`logging` supports `path`, `max_bytes` (default 10 MiB), `retained_files` (three), `level` (`trace`, `debug`, `info`, `warn`, `error`), `format` (`text` or `json`), and `redact_env` (environment variable names). The default `.git-sync/git-sync.log` is redirected to the common Git directory's `git-sync-runtime/agent.log`. Explicit log paths must be outside the synchronized checkout. Logs rotate, strip terminal/control sequences, and surface write failures. Normal progress logs identify command steps without printing command plaintext.

Secret values from `logging.redact_env` and environment names containing `TOKEN`, `PASSWORD`, `SECRET`, or `API_KEY` are masked in diagnostics. Supply secrets through environment/secret management; unknown literal secrets or transformed values cannot be reliably inferred. Effective-config output redacts entire shell commands rather than trying to parse their arguments.

## Persistent state and recovery

All linked worktrees share an OS lock and persistent state under `<git-common-dir>/git-sync-runtime/`. The agent holds the lock for its entire runtime; a second instance fails before synchronization. Do not delete the lock file to bypass another process. State includes the target, synced and successfully deployed SHAs, phase, attempts/backoff, last error, slot SHAs, and switching uncertainty. Updates use a same-directory temporary file, file sync, atomic rename and directory sync. Corrupt or ambiguous state stops automatic deployment.

After an interrupted syncing/deploying operation, the agent records `needs_recovery`. Stop the agent, inspect durable state, actual checkout/service releases, external hook side effects and traffic routing, then decide how to reconcile. For an inspected standard operation, `--retry-failed --once` authorizes replay. Do not delete state merely to clear an error: that discards deployment history and can conceal traffic ambiguity. A Git reset alone is never recorded as a successful deployment. Sync-only runs record synchronization separately.

Blue/green requires both slots to define isolated workdirs, deploy commands, foreground healthchecks, and activation commands. `verify_active` and explicit `rollback` are required. Workdirs must be separate nonnested detached linked Git worktrees outside the control checkout, sharing its Git common directory. The active release is checked against durable slot SHA and actual traffic before the inactive worktree is prepared. Slot hooks run as pre-deploy → deploy → readiness → post-deploy; traffic switching runs before-switch → activate → verify-active → after-switch. `after_switch` is mandatory when configured: its failure triggers rollback and verification just like an activation/traffic-check failure. Before-switch failures run only the target slot's optional `cleanup_failed`, then verify the old route and release; a cleanup command error is a warning and does not establish that cleanup succeeded. Failure of the old-route verification requires recovery. All configured hooks must be nonempty foreground commands.

Success is verified and persisted before optional `stop_old`. `stop_old_delay_secs` defaults to zero and accepts 0–86400 seconds; a configured delay allows requests to drain before stopping the old slot. Stop only its exact supervised instance. Cleanup/old-slot stop errors are reported as warnings without claiming cleanup succeeded or reclassifying an already successful traffic switch.

Hooks receive `GIT_SYNC_SLOT`, `GIT_SYNC_PREVIOUS_SLOT`, and `GIT_SYNC_TARGET_SHA`. During normal activation these identify the new slot, old slot, and new SHA. During rollback and its verification they identify the **restored old slot, failed new slot, and old release SHA**. Verify both route and release identity. Switching failure triggers configured rollback followed by route verification; rollback failure or interrupted switching requires manual reconciliation. Automatic replay is refused when traffic outcome is ambiguous. Existing legacy `blue_green.state_file` files block operation: verify the live route, reconcile with runtime state, and explicitly migrate/archive the legacy file before proceeding.

The [Node + nginx example](examples/README.md) supplies real proxy switching through an administrator-installed restricted service and retains the old slot for rollback. It requires provisioning and bootstrap; it does not install privileged services itself.

## Scope and validation

`config.rs` validates the schema and effective configuration; `command_runner.rs` owns bounded command execution; `runtime_state.rs` manages durable state/locking; `logging.rs` handles rotation/redaction; `main.rs` coordinates Git, deployment and the dashboard. Unit and temporary-repository integration tests cover failure/retry behavior, safety checks, process bounds and blue/green outcomes. CI runs formatting, clippy and tests on Ubuntu and never deploys.

Telegram configuration remains reserved: `tg_api.enabled: true` is rejected because integration is not implemented. Metrics/exporter integration and other P2 operational features are not implemented. Configuration validation does not prove that remote credentials, a supervisor, readiness checks, or privileged proxy provisioning work; validate those prerequisites in the deployment environment.
