# Legacy v1: Git checkout и shell hooks

[← README](../README.md) · [Managed v2](MANAGED.md) · [Примеры и provisioning](../examples/README.md)

Режим v1 подходит для существующих Bash hooks и внешнего supervisor. Он работает в подготовленном Git checkout; v2 сам создаёт репозиторий, два worktree и управляет приложением/nginx. Схемы конфигурации и команды запуска различаются: `init` относится к v2, а флаги `--once`, `--launch-deploy`, `--retry-failed` верхнего уровня — к v1. Технический справочник ниже сохранён на английском.

## Getting started

For checkout-based v1 mode, run the binary from the repository it should synchronize. Use a dedicated deployment checkout, and keep configuration, secrets, persistent application data, and service definitions outside every synchronized checkout. Relative configuration paths resolve from the current directory when present, otherwise from the repository root; paths inside the configuration resolve relative to its file.

```bash
cd /srv/git-sync-demo-control
/path/to/git-sync -c /etc/git-sync/demo.yaml --validate-config
/path/to/git-sync -c /etc/git-sync/demo.yaml --once --no-tui
```

The configuration is read once; restart the agent to apply changes. In v1 mode, a clean checkout does not implicitly trigger a first deployment. Use `--launch-deploy` to deploy the fetched target even when the checkout already matches it. The binary must exist outside a checkout that deployment can replace.

## CLI (v1)

| Option | Behavior |
| --- | --- |
| `-c PATH` | Configuration file; default `./git-sync.conf.yaml`. |
| `--generate-config` | Generate defaults for the current branch; refuses to overwrite an existing file. |
| `--validate-config` | Validate schema, bounds, configured paths and command form without fetch, reset or hooks; does not test remote connectivity. |
| `--print-effective-config` | Print defaults and configured values with command strings and Telegram endpoint/chat details redacted, after validation. |
| `--once` | Perform one iteration and exit; suitable for scheduled checks and automation. |
| `--dry-run` | Resolve the target from **cached remote refs**, display the plan and persisted phase, and check checkout safety. No fetch, reset or hooks; cached refs may be stale or absent. Acquires the runtime lock and may create its directory/lock file, but does not save deployment state. |
| `--no-tui` | Use plain output. Non-terminal stdout also disables the dashboard automatically. |
| `--launch-deploy` | Fetch first, then force deployment of that selected SHA. |
| `--retry-failed` | Authorize replay of a failed standard deployment after operator inspection; resets its retry counter. Does not authorize an ambiguous blue/green recovery. |

Successful runtime commands return status `0`; operational failures return `1`. In v1, `--once` returns `1` for a failed iteration; the v1 polling daemon reports iteration failures and continues until stopped. Argument syntax errors use clap's parser exit status. SIGINT/SIGTERM interrupt polling/owned commands; independently supervised v1 services remain running. Managed v2 stops its owned app and proxy groups.

## Configuration (v1 hook mode)

See [standard.yaml](../examples/standard.yaml), [blue-green.yaml](../examples/blue-green.yaml), and the [provisioning instructions](../examples/README.md). A minimal sync-only configuration is:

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

## Commands, services and logs (v1 hook mode)

Commands run as foreground Bash commands with `pipefail`, separate deadlines, and an owned process group. A failing command on the left of a pipeline fails the step. Output is drained while commands run, keeping bounded diagnostic tails of 64 KiB per stream. Timeouts/cancellation terminate the owned group and wait for the child. A trailing `&` is rejected; services must be started through a supervisor such as systemd or a container runtime. Avoid shell constructions that evade supervision. Deployment success means every required foreground step succeeded, so standard pipelines should include an explicit readiness check.

`logging` supports `path`, `max_bytes` (default 10 MiB), `retained_files` (three), `level` (`trace`, `debug`, `info`, `warn`, `error`), `format` (`text` or `json`), and `redact_env` (environment variable names). The default `.git-sync/git-sync.log` is redirected to the common Git directory's `git-sync-runtime/agent.log`. Explicit log paths must be outside the synchronized checkout. Logs rotate, strip terminal/control sequences, and surface write failures. Normal progress logs identify command steps without printing command plaintext.

Secret values from `logging.redact_env` and environment names containing `TOKEN`, `PASSWORD`, `SECRET`, or `API_KEY` are masked in diagnostics. Supply secrets through environment/secret management; unknown literal secrets or transformed values cannot be reliably inferred. Effective-config output redacts entire shell commands rather than trying to parse their arguments.

## Persistent state and recovery (v1 hook mode)

All linked worktrees share an OS lock and persistent state under `<git-common-dir>/git-sync-runtime/`. The agent holds the lock for its entire runtime; a second instance fails before synchronization. Do not delete the lock file to bypass another process. State includes the target, synced and successfully deployed SHAs, phase, attempts/backoff, last error, slot SHAs, and switching uncertainty. Updates use a same-directory temporary file, file sync, atomic rename and directory sync. Corrupt or ambiguous state stops automatic deployment.

After an interrupted syncing/deploying operation, the agent records `needs_recovery`. Stop the agent, inspect durable state, actual checkout/service releases, external hook side effects and traffic routing, then decide how to reconcile. For an inspected standard operation, `--retry-failed --once` authorizes replay. Do not delete state merely to clear an error: that discards deployment history and can conceal traffic ambiguity. A Git reset alone is never recorded as a successful deployment. Sync-only runs record synchronization separately.

Blue/green requires both slots to define isolated workdirs, deploy commands, foreground healthchecks, and activation commands. `verify_active` and explicit `rollback` are required. Workdirs must be separate nonnested detached linked Git worktrees outside the control checkout, sharing its Git common directory. The active release is checked against durable slot SHA and actual traffic before the inactive worktree is prepared. Slot hooks run as pre-deploy → deploy → readiness → post-deploy; traffic switching runs before-switch → activate → verify-active → after-switch. `after_switch` is mandatory when configured: its failure triggers rollback and verification just like an activation/traffic-check failure. Before-switch failures run only the target slot's optional `cleanup_failed`, then verify the old route and release; a cleanup command error is a warning and does not establish that cleanup succeeded. Failure of the old-route verification requires recovery. All configured hooks must be nonempty foreground commands.

Success is verified and persisted before optional `stop_old`. `stop_old_delay_secs` defaults to zero and accepts 0–86400 seconds; a configured delay allows requests to drain before stopping the old slot. Stop only its exact supervised instance. Cleanup/old-slot stop errors are reported as warnings without claiming cleanup succeeded or reclassifying an already successful traffic switch.

Hooks receive `GIT_SYNC_SLOT`, `GIT_SYNC_PREVIOUS_SLOT`, and `GIT_SYNC_TARGET_SHA`. During normal activation these identify the new slot, old slot, and new SHA. During rollback and its verification they identify the **restored old slot, failed new slot, and old release SHA**. Verify both route and release identity. Switching failure triggers configured rollback followed by route verification; rollback failure or interrupted switching requires manual reconciliation. Automatic replay is refused when traffic outcome is ambiguous. Existing legacy `blue_green.state_file` files block operation: verify the live route, reconcile with runtime state, and explicitly migrate/archive the legacy file before proceeding.

The [Node + nginx example](../examples/README.md) supplies real proxy switching through an administrator-installed restricted service and retains the old slot for rollback. It requires provisioning and bootstrap; it does not install privileged services itself.

## Scope and validation

`config.rs` validates the schema and effective configuration; `command_runner.rs` owns bounded command execution; `runtime_state.rs` manages durable state/locking; `logging.rs` handles rotation/redaction; `main.rs` coordinates Git, deployment and the dashboard. Unit and temporary-repository integration tests cover failure/retry behavior, safety checks, process bounds and blue/green outcomes. CI runs formatting, clippy and tests on Ubuntu and never deploys.

Telegram configuration remains reserved: `tg_api.enabled: true` is rejected because integration is not implemented. Metrics/exporter integration and other P2 operational features are not implemented. Configuration validation does not prove that remote credentials, a supervisor, readiness checks, or privileged proxy provisioning work; validate those prerequisites in the deployment environment.
