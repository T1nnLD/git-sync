# Historical blue/green smoke test

This document preserves the method and checks of the completed historical
Node/nginx smoke test. The obsolete `blue_green_live.py` harness and its bytecode
have been removed. Python is not a project dependency. Historical evidence remains
in the original workspace's `.git-sync/reports/2026-10-27-blue-green/` directory;
that ignored runtime directory is not distributed with the standalone repository.

Supported live checks now use the Rust integration suite. From the repository
root, with Linux, Git, nginx and permission to bind loopback sockets:

```sh
cargo test --locked --test managed_live -- --ignored --test-threads=1 --skip managed_systemd_cgroup --skip managed_idle_resource_budget
```

See the [README](../README.md) for the separate systemd and resource checks, and
the [managed plan](../MANAGED_MODE_PLAN.md) for remaining validation work.

## Historical method

The removed harness used Python's standard library, Node.js, nginx, Git and a
previously built Rust agent. It did not install dependencies or use systemd,
sudo, production repositories, global process matching or privileged ports.
The description below records that historical method, not current run instructions.

Each independent scenario creates a private `/tmp/bg-live-*` fixture: local bare
origin, author repository, control clone, two detached linked worktrees, external
configuration, runtime state, logs, and private nginx configuration/temp paths.
The Python process supervises its own Node and nginx children. Agent hooks send
synchronous JSON requests to that supervisor over AF_UNIX. Services therefore do
not belong to the agent command runner's process groups. nginx runs in foreground;
reload targets its owned master PID. Readiness checks compare HTTP status, slot,
and full commit SHA. Inherited `GIT_*` overrides are removed from fixture commands.

The test checks blue v1 → green v2 → blue v3, a real candidate returning HTTP 503,
and a real nginx switch followed by an injected activation error and rollback to
the old slot/SHA. A background sampler requires continuous successful proxy HTTP
responses, including evidence that the partial switch served the candidate before
rollback. Failed candidates must be stopped by the agent's `cleanup_failed` hooks.
A temporary local failed phase does not block the next scenario because scenarios
have independent state and repositories.

The script exits nonzero on assertion, hook, startup, or cleanup failures. It keeps
all evidence: per-stage HTTP samples, agent exit status, action history, raw durable
state, and before/after PID snapshots in the output directory; full process logs
and repositories stay in the fixture directories named in `report.json`.
`finally` terminates and reaps only Popen children created by this test. nginx owns
its workers and terminates them with the master. Fixtures and evidence are never
removed automatically. Port allocation uses ephemeral loopback ports; an external
bind race is reported as a startup failure rather than retried against a different
service.
