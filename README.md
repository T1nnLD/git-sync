<div align="center">

# git-sync

**Deploy an HTTP application from Git: build, verify, switch traffic.**

![Rust 2024](https://img.shields.io/badge/Rust-2024-orange?logo=rust)
![Linux · managed v2](https://img.shields.io/badge/Linux-managed_v2-blue?logo=linux&logoColor=white)
![Blue/green deployment](https://img.shields.io/badge/Deploy-blue_%2F_green-2ea44f)

[Quick start](#quick-start) · [Configuration](examples/managed.yaml) · [Managed v2 reference](docs/MANAGED.md) · [Releases](#build-test-and-release)

</div>

`git-sync` is a Rust agent that runs and updates an HTTP application from a single Git branch. In **managed v2** mode, it maintains two worktrees, **blue** and **green**, runs the application and a dedicated nginx instance, and watches for new commits.

| Capability | Purpose |
| --- | --- |
| Build in the inactive slot | Prepare the next release separately from the running application |
| Check application readiness and the nginx route | Record success only after verifying the new route |
| Attempt to restore the previous route after a failed switch | Keep the previous release available for recovery |
| Persist commit SHAs, deployment state, and logs | Identify the running release and investigate failures |
| Install a systemd user service | Manage the agent, application, and nginx without a system service |

Use **managed v2** to let the agent manage the application and nginx. [Legacy v1](docs/LEGACY.md) remains available for Bash hooks and an external supervisor; it uses different configuration and startup commands.

## How deployment works

![Deployment flow: prepare the inactive slot, check readiness, switch and verify nginx, record success, then drain the old slot. A failed switch triggers an attempt to restore and verify the previous route.](docs/assets/deployment.svg)

After a successful switch, the old slot has **10 seconds** by default to finish requests before shutdown. Preparation failures leave the current route in place. A failed switch triggers an attempt to restore and verify the previous route; if verification fails, the agent stops for recovery. Route rollback does not undo database migrations or external build actions. On first startup, the agent deploys immediately and has no previous release to restore.

## Quick start

### 1. Prepare the host

You need **Linux with procfs, Git, nginx, and your application's runtime**. Building the agent requires Rust with edition 2024 support. Automatic startup requires systemd user services, a reachable user bus, and **linger** enabled.

Build from this repository's root and install the agent outside the application's worktrees:

```bash
cargo build --release --locked
install -Dm755 target/release/git-sync "$HOME/.local/bin/git-sync"
export PATH="$HOME/.local/bin:$PATH"
```

Add `~/.local/bin` to your shell's `PATH` for future sessions. Keep the binary at this stable path; the service uses it.

Before installing the service, check the user bus and enable linger if needed:

```bash
systemctl --user show-environment >/dev/null
loginctl show-user "$USER" -p Linger
loginctl enable-linger "$USER"
```

Enabling linger depends on host policy; ask your administrator if elevated privileges are required. `git-sync` never enables linger or invokes `sudo` itself.

### 2. Describe the application

Create `~/myapp.yaml` **outside the repository being deployed**:

```yaml
version: 2
repository:
  url: git@github.com:you/project.git
  branch: main
app:
  command: ["node", "src/server.js"]
  healthcheck: /health
http:
  listen: 127.0.0.1:8080
```

Replace the repository URL, branch, and command with your own. This example uses Node.js; other HTTP applications work too. The application must stay in the foreground, listen on **`127.0.0.1:$PORT`** using the environment variable, return a successful HTTP status at `/health`, and shut down cleanly on SIGTERM. Set nginx's entry point separately with `http.listen`.

To install dependencies before startup, add `build: ["npm", "ci"]` under `app`. Build and application commands are argument arrays and run **without a shell**. Git access must work without interactive password prompts for the service user. Use SSH or a credential helper; keep tokens out of repository URLs. The unit does not copy secrets or `SSH_AUTH_SOCK` from your terminal.

### 3. Validate and start

```bash
git-sync init -c ~/myapp.yaml --dry-run
git-sync init -c ~/myapp.yaml

git-sync status -c ~/myapp.yaml
git-sync logs -c ~/myapp.yaml --stream agent --lines 100
curl --fail http://127.0.0.1:8080/health
```

`--dry-run` validates the configuration and shows planned paths. It does not check the remote, dependencies, or port availability. A successful service start does not establish HTTP readiness; the final command checks it and requires `curl`.

Without systemd user services, run in the terminal with `git-sync init -c ~/myapp.yaml --foreground`. This mode needs an external cgroup supervisor for automatic startup and cleanup of child processes after SIGKILL.

**Configuration ownership:** `init` prints the path to its **managed configuration copy**. Edit that copy and restart the agent; the original YAML is not copied again. Keep the original file at the same location because its canonical path determines the project ID. You can also pass the managed copy to `-c`.

## Everyday use

Push commits to the configured branch with `git push`. The agent polls every **10 seconds** by default. Add `-c ~/myapp.yaml` or the managed configuration path to the commands below.

| Command | Result |
| --- | --- |
| `git-sync status` | Service status and persisted release state; does not probe HTTP |
| `git-sync logs --stream agent --lines 100` | Recent agent log output |
| `git-sync logs --stream blue --lines 100` | Application output; `green`, `proxy`, and `build` are also available |
| `git-sync stop` / `start` / `restart` | Control the installed service |
| `git-sync remove` | Stop and remove the service while preserving project files |
| `git-sync --validate-config` | Validate YAML without starting the application |
| `git-sync --print-effective-config` | Show configuration with defaults and redacted URLs and command arguments |

Project logs rotate within a **40 MiB** total limit. `logs` reads only the current file, up to its last 64 KiB, and does not follow new output. For early service errors, use `journalctl --user -u SERVICE_NAME -n 50`; `init` prints the service name. System journal retention is configured separately.

### Recovering a failed deployment

Preparation failures leave the old route in place. A failed or interrupted candidate is not retried automatically, though a later commit can be processed. Restarting brings up the last successful release without rebuilding it.

After inspecting status and logs and fixing the cause, allow a retry:

```bash
git-sync stop -c ~/myapp.yaml
git-sync recover --retry-failed -c ~/myapp.yaml
git-sync start -c ~/myapp.yaml
```

First make sure the build and its external actions are safe to repeat. `recover` preserves the last successful release and project files. It refuses recovery if rollback is ambiguous or cleanup is incomplete. Follow the [recovery reference](docs/MANAGED.md#deployment-and-recovery) instead of deleting state manually.

## Operating limits

- **One host, two slots.** Health monitoring pauses during synchronous Git, build, and deployment operations. The agent does not provide cluster high availability.
- **Forward-only history.** Managed v2 rejects force-pushes, branch rewinds, submodules, and changes to tracked files in the candidate. Collisions between new tracked files and build artifacts block deployment.
- **Separate persistent data.** Keep databases, uploads, and secrets outside the worktrees. Route rollback does not reverse database migrations or external build actions.
- **Bounded connection lifetime.** WebSockets and streams may disconnect when drain or shutdown timeouts expire. Git storage and build artifacts have no automatic size limit yet.
- **Local HTTP by default.** The example listens on `127.0.0.1:8080`; public access and TLS need separate host configuration.

## Build, test, and release

Run source checks from the directory containing `Cargo.toml`:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

For checks with real nginx and systemd, see [live tests](docs/MANAGED.md#live-tests-and-resource-measurements). The [measurement report](benchmarks/MANAGED-2026-11-26.md) covers a specific historical build and test environment; it does not guarantee your application's resource use.

To release the agent, set the version in `Cargo.toml`, update `Cargo.lock`, and commit the changes. Push a matching `v<VERSION>` tag to run the release workflow. It validates the project and builds a Linux x86_64 archive containing `git-sync`, plus SHA-256 checksums, then creates a **draft GitHub Release**. Review the files and release notes before publishing. The [release guide (Russian)](docs/RELEASING.md) covers commands, compatibility, and failed workflow recovery.

Releasing the agent and deploying your application are separate operations: managed v2 watches the application's configured branch.

## Documentation

| Task | Reference |
| --- | --- |
| Follow setup in Russian | [Russian quick start](QUICKSTART.ru.md) |
| Configure managed v2 | [Minimal YAML](examples/managed.yaml) · [Full reference](docs/MANAGED.md) |
| Use legacy hooks or your own supervisor | [Legacy v1](docs/LEGACY.md) · [Provisioning examples](examples/README.md) |
| Release a new agent version | [GitHub Releases guide (Russian)](docs/RELEASING.md) |
| Review the architecture plan and remaining work | [Managed mode plan](MANAGED_MODE_PLAN.md) · [TODO](TODO.md) |
