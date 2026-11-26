mod command_runner;
mod config;
mod logging;
mod managed_bootstrap;
mod managed_config;
mod managed_control;
mod managed_layout;
mod managed_logging;
mod managed_provision;
mod managed_proxy;
mod managed_service;
mod managed_supervisor;
mod runtime_state;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::*;
use console::style;
use logging::Logger;
use runtime_state::{DeploymentState, Phase, RuntimeStore};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_RECENT_LOGS: usize = 10;
static UI_STATE: OnceLock<Mutex<UiState>> = OnceLock::new();
static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();
static TUI: AtomicBool = AtomicBool::new(false);

#[derive(Parser, Debug)]
#[command(
    name = "git-sync",
    version,
    about = "Bounded Git synchronization and supervised deployment agent"
)]
struct Args {
    #[arg(short = 'c', global = true, default_value = "./git-sync.conf.yaml")]
    config: PathBuf,
    #[command(subcommand)]
    command: Option<ManagedCommand>,
    #[arg(long, conflicts_with_all = ["validate_config", "print_effective_config", "dry_run", "launch_deploy"])]
    generate_config: bool,
    #[arg(long)]
    validate_config: bool,
    #[arg(long)]
    print_effective_config: bool,
    #[arg(long)]
    once: bool,
    #[arg(long)]
    no_tui: bool,
    #[arg(long, conflicts_with_all = ["launch_deploy", "retry_failed"])]
    dry_run: bool,
    /// Deploy the fetched target even if Git is already up to date.
    #[arg(long)]
    launch_deploy: bool,
    /// Authorize replay of a failed standard deployment after manual inspection.
    #[arg(long)]
    retry_failed: bool,
}

#[derive(Subcommand, Debug)]
enum ManagedCommand {
    /// Initialize a managed user service, or run deployment in the foreground.
    Init {
        /// Validate config and show managed paths without creating files or services.
        #[arg(long)]
        dry_run: bool,
        /// Run managed blue/green deployment in the foreground.
        #[arg(long, conflicts_with = "dry_run")]
        foreground: bool,
    },
    /// Show the agent, service and last recorded deployment state.
    Status,
    /// Read a bounded tail of a persistent project log.
    Logs {
        #[arg(long, default_value = "agent", value_parser = ["agent", "blue", "green", "proxy", "build"])]
        stream: String,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
        lines: u16,
    },
    /// Start the registered user service.
    Start,
    /// Stop the service and all its processes.
    Stop,
    /// Restart the registered user service.
    Restart,
    /// Remove service registration, preserving project data.
    Remove,
    /// Authorize a failed build/deploy retry after inspecting its side effects.
    Recover {
        #[arg(long)]
        retry_failed: bool,
    },
}

struct RuntimeContext {
    repo_root: PathBuf,
    config_path: PathBuf,
    common_dir: PathBuf,
    store: RuntimeStore,
}

fn main() {
    if let Err(error) = execute() {
        let message = redact(&format!("{error:#}"));
        eprintln!("git-sync: {message}");
        std::process::exit(1);
    }
}

fn execute() -> Result<()> {
    let args = Args::parse();
    if let Some(command) = args.command {
        if args.generate_config
            || args.validate_config
            || args.print_effective_config
            || args.once
            || args.no_tui
            || args.dry_run
            || args.launch_deploy
            || args.retry_failed
        {
            bail!("managed commands accept their own options; legacy run flags do not apply");
        }
        match command {
            ManagedCommand::Init { dry_run: true, .. } => return plan_managed_init(&args.config),
            ManagedCommand::Init { foreground, .. } => {
                let config =
                    managed_config::ManagedConfig::parse(&fs::read_to_string(&args.config)?)?;
                if foreground {
                    return managed_bootstrap::run(&args.config, &config);
                }
                let unit = managed_service::init(&args.config, &config)?;
                let layout = managed_layout::ManagedLayout::from_config_path(&args.config)?;
                println!("Service enabled and started: {unit} (application readiness is separate)");
                println!("Config: {:?}", layout.managed_config);
                println!("Check: git-sync status -c {:?}", layout.managed_config);
                println!("Logs: git-sync logs -c {:?}", layout.managed_config);
            }
            ManagedCommand::Status => println!("{}", managed_control::status(&args.config)?),
            ManagedCommand::Logs { stream, lines } => print!(
                "{}",
                managed_control::logs(&args.config, &stream, usize::from(lines))?
            ),
            ManagedCommand::Recover { retry_failed } => {
                println!("{}", managed_control::recover(&args.config, retry_failed)?)
            }
            other => {
                use managed_service::ServiceAction;
                let action = match other {
                    ManagedCommand::Start => ServiceAction::Start,
                    ManagedCommand::Stop => ServiceAction::Stop,
                    ManagedCommand::Restart => ServiceAction::Restart,
                    ManagedCommand::Remove => ServiceAction::Remove,
                    _ => unreachable!(),
                };
                println!("{}", managed_service::action(&args.config, action)?);
            }
        }
        return Ok(());
    }
    // Managed configuration belongs outside the source checkout. Read-only v2
    // commands must work before a repository has been provisioned.
    if !args.generate_config && args.config.is_file() {
        let yaml = fs::read_to_string(&args.config).context("read config")?;
        let document: serde_yaml::Value = serde_yaml::from_str(&yaml)
            .map_err(|_| anyhow::anyhow!("invalid configuration YAML"))?;
        if document
            .as_mapping()
            .is_some_and(|m| m.contains_key("version"))
        {
            let config = managed_config::ManagedConfig::parse(&yaml)?;
            if args.once || args.dry_run || args.launch_deploy || args.retry_failed {
                bail!("legacy deployment flags do not apply to managed configuration v2");
            }
            if args.print_effective_config {
                println!("{}", config.redacted_yaml()?);
                return Ok(());
            }
            if args.validate_config {
                println!(
                    "Managed configuration v2 is valid (dependencies and connectivity not checked)"
                );
                return Ok(());
            }
            return managed_bootstrap::run(&args.config, &config);
        }
    }
    command_runner::install_signal_handlers()?;
    let cwd = env::current_dir()?;
    let repo_root = git_path(&git(&cwd, &["rev-parse", "--show-toplevel"], 30)?)?.canonicalize()?;
    let config_path = if args.config.is_absolute() || args.config.exists() {
        args.config.clone()
    } else {
        repo_root.join(&args.config)
    };
    if args.generate_config {
        let branch = git(&repo_root, &["branch", "--show-current"], 30)?;
        let mut value = serde_yaml::Mapping::new();
        value.insert(
            "branch".into(),
            (if branch.trim().is_empty() {
                "main"
            } else {
                branch.trim()
            })
            .to_string()
            .into(),
        );
        let config: Config = serde_yaml::from_value(serde_yaml::Value::Mapping(value))?;
        let yaml = serde_yaml::to_string(&ConfigFile { config })?;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&config_path)
            .context("refusing to overwrite existing config; choose a new -c path")?;
        file.write_all(yaml.as_bytes())?;
        println!("Generated {}", config_path.display());
        return Ok(());
    }
    let config_path = config_path.canonicalize().context("resolve config path")?;
    let config_file: ConfigFile =
        serde_yaml::from_str(&fs::read_to_string(&config_path)?).context("parse config")?;
    let config = config_file.config;
    config.validate_paths(&repo_root, &config_path)?;
    validate_shell_config(&config)?;
    if args.print_effective_config {
        println!("{}", config.redacted_yaml()?);
        return Ok(());
    }
    if args.validate_config {
        println!("Configuration is valid (remote connectivity not checked)");
        return Ok(());
    }
    let common = git(
        &repo_root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        config.git_timeout_secs,
    )?;
    let common_dir = git_path(&common)?.canonicalize()?;
    // Lock the common Git directory, including all linked worktrees, before mutations.
    let store = RuntimeStore::open(&common_dir.join("git-sync-runtime"))?;
    let runtime = RuntimeContext {
        repo_root,
        config_path,
        common_dir,
        store,
    };
    if config.blue_green.enabled
        && resolve_relative_to_config(&runtime.config_path, &config.blue_green.state_file).exists()
    {
        bail!(
            "legacy blue_green.state_file exists; verify the live traffic route and migrate/archive that file before using runtime state"
        );
    }
    validate_slot_repositories(&runtime, &config)?;
    if args.dry_run {
        let (sha, changed) = target(&runtime, &config, false)?;
        let state = runtime.store.load()?;
        println!(
            "Dry run uses cached remote refs; no fetch, reset or hooks executed.\nTarget: {sha}\nRelevant changes: {changed}\nMode: {}\nPersisted phase: {:?}\nLast deployed SHA: {}",
            config.deploy_mode_label(),
            state.phase,
            state.deployed_sha.as_deref().unwrap_or("none")
        );
        preflight_checkout(&runtime.repo_root, &sha, &config)?;
        print_dry_run_plan(&runtime, &config, &state, &sha, changed)?;
        return Ok(());
    }
    let log_path = if config.logging.path == Path::new(".git-sync/git-sync.log") {
        runtime.common_dir.join("git-sync-runtime/agent.log")
    } else {
        resolve_relative_to_config(&runtime.config_path, &config.logging.path)
    };
    // The checkout is mutable. Logging into it can follow files supplied by a release.
    if log_path.starts_with(&runtime.repo_root) && !log_path.starts_with(&runtime.common_dir) {
        bail!("logging.path must be outside the synchronized checkout");
    }
    LOGGER
        .set(Mutex::new(Logger::new(&config.logging, &log_path)?))
        .ok();
    TUI.store(
        !args.no_tui && io::stdout().is_terminal(),
        Ordering::Relaxed,
    );
    ensure_ui_state();
    init_ui(&runtime, &config)?;
    let mut state = runtime.store.load()?;
    if matches!(state.phase, Phase::Deploying | Phase::Syncing) {
        state.phase = Phase::NeedsRecovery;
        state.last_error =
            Some("Interrupted operation: inspect side effects before authorizing replay".into());
        runtime.store.save(&state)?;
    }
    if args.retry_failed {
        if config.blue_green.enabled && (state.switched || state.phase == Phase::NeedsRecovery) {
            bail!(
                "blue/green recovery requires checking the real traffic route and state first; automatic replay refused"
            );
        }
        state.phase = Phase::Failed;
        state.attempts = 0;
        state.next_retry_unix_ms = 0;
        runtime.store.save(&state)?;
    }
    let mut force = args.launch_deploy;
    while !command_runner::is_cancelled() {
        let result = sync_iteration(&runtime, &config, &mut state, force, args.retry_failed);
        if result.is_ok() {
            force = false;
        }
        if let Err(error) = result {
            print_error(format!("sync failed: {error:#}"));
            update_dashboard(|d| {
                d.last_result = "error".into();
                d.last_error = shorten_plain(&redact(&format!("{error:#}")), 64);
            });
            if args.once {
                return Err(error);
            }
        }
        if args.once {
            break;
        }
        wait_until_next_poll(config.interval, "Waiting for next poll");
    }
    print_info("Agent stopped; supervised services remain running".into());
    Ok(())
}

fn plan_managed_init(path: &Path) -> Result<()> {
    let yaml = fs::read_to_string(path).context("read managed config")?;
    let mut config = managed_config::ManagedConfig::parse(&yaml)?;
    let layout = managed_layout::ManagedLayout::from_config_path(path)?;
    if layout.managed_config.exists() {
        config = managed_config::ManagedConfig::parse(&managed_layout::read_private(
            &layout.managed_config,
        )?)?;
    }
    println!("Managed init plan — no files or services changed");
    println!("Project: {}", layout.project_id);
    println!("Listen: {}", config.http.listen);
    for (label, path) in [
        ("Source config", &layout.source_config),
        ("Config directory", &layout.config_dir),
        ("Data directory", &layout.data_dir),
        ("State directory", &layout.state_dir),
        ("Runtime directory", &layout.runtime_dir),
        ("Managed config", &layout.managed_config),
        ("Git object store", &layout.repository),
        ("Blue worktree", &layout.blue),
        ("Green worktree", &layout.green),
        ("Private nginx config", &layout.proxy_config),
    ] {
        println!("{label}: {path:?}");
    }
    println!(
        "Dependencies, ports, remote connectivity and user-systemd prerequisites have not been checked. init enables a user service; init --foreground runs in this terminal."
    );
    Ok(())
}

fn validate_shell_config(config: &Config) -> Result<()> {
    for (name, commands) in [
        ("deploy", &config.deploy),
        ("before_switch", &config.blue_green.before_switch),
        ("after_switch", &config.blue_green.after_switch),
        ("rollback", &config.blue_green.rollback),
        ("stop_old", &config.blue_green.stop_old),
        ("blue deploy", &config.blue_green.blue.deploy),
        ("green deploy", &config.blue_green.green.deploy),
        ("blue activate", &config.blue_green.blue.activate),
        ("green activate", &config.blue_green.green.activate),
        ("blue pre_deploy", &config.blue_green.blue.pre_deploy),
        ("green pre_deploy", &config.blue_green.green.pre_deploy),
        ("blue post_deploy", &config.blue_green.blue.post_deploy),
        ("green post_deploy", &config.blue_green.green.post_deploy),
    ] {
        // Disabled slots may retain old sample commands; validate only active pipelines.
        if name != "deploy" && !config.blue_green.enabled {
            continue;
        }
        for command in commands {
            if command.trim().is_empty() || command.trim_end().ends_with('&') {
                bail!(
                    "{name} commands must be nonempty foreground commands; use a supervisor to start services"
                );
            }
        }
    }
    Ok(())
}

fn git(repo: &Path, args: &[&str], seconds: u64) -> Result<String> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let output = command_runner::run_with_limit(
        OsStr::new("git"),
        &args,
        repo,
        Duration::from_secs(seconds),
        16 * 1024 * 1024,
    )?;
    if output.stdout_truncated {
        bail!("Git output exceeds 16MiB; refusing an incomplete result");
    }
    if !output.stdout_valid_utf8 {
        bail!("Git output contains non-UTF8 paths; refusing lossy path comparison");
    }
    Ok(output.stdout)
}

fn git_path(output: &str) -> Result<PathBuf> {
    // Git appends one LF. Whitespace before it belongs to the filesystem path.
    let path = output
        .strip_suffix('\n')
        .context("Git path response is missing its terminating newline")?;
    if path.is_empty() {
        bail!("Git returned an empty path");
    }
    Ok(PathBuf::from(path))
}

fn validate_slot_repositories(runtime: &RuntimeContext, config: &Config) -> Result<()> {
    if !config.blue_green.enabled {
        return Ok(());
    }
    for slot in [&config.blue_green.blue, &config.blue_green.green] {
        let workdir = resolve_relative_to_config(
            &runtime.config_path,
            slot.workdir.as_deref().expect("validated slot path"),
        )
        .canonicalize()?;
        let common = git(
            &workdir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            config.git_timeout_secs,
        )?;
        if git_path(&common)?.canonicalize()? != runtime.common_dir {
            bail!("both slots must be linked worktrees of the synchronized repository");
        }
        if !git(
            &workdir,
            &["branch", "--show-current"],
            config.git_timeout_secs,
        )?
        .trim()
        .is_empty()
        {
            bail!("both slot worktrees must use detached HEAD");
        }
    }
    Ok(())
}

fn print_dry_run_plan(
    runtime: &RuntimeContext,
    config: &Config,
    state: &DeploymentState,
    sha: &str,
    relevant_changes: bool,
) -> Result<()> {
    let changes = git(
        &runtime.repo_root,
        &["diff", "--name-only", "--no-renames", "-z", sha, "--"],
        config.git_timeout_secs,
    )?;
    println!("Tracked paths whose working content differs from target (quoted):");
    if changes.is_empty() {
        println!("  none");
    }
    for path in changes.split('\0').filter(|path| !path.is_empty()) {
        println!("  {path:?}");
    }
    println!("Plan: reset full tracked tree to {sha}; ignore only affects the deploy trigger.");
    if matches!(
        state.phase,
        Phase::Syncing | Phase::Deploying | Phase::NeedsRecovery
    ) {
        println!("Deployment is blocked pending manual recovery of the interrupted operation.");
    } else if state.phase == Phase::Failed {
        println!(
            "Failed deployment remains pending; replay policy, target identity and backoff apply."
        );
    }
    if config.deploy_mode_label() == "sync-only"
        || (!relevant_changes && state.phase != Phase::Failed)
    {
        println!(
            "No deploy triggered by cached refs; --launch-deploy can explicitly force a first deployment."
        );
    } else if config.blue_green.enabled {
        let active = match state.active_slot.as_deref() {
            Some("blue") => SlotName::Blue,
            Some("green") => SlotName::Green,
            None => config.blue_green.initial_active_slot,
            _ => bail!("invalid persisted slot"),
        };
        let next = active.inactive();
        let slot = match next {
            SlotName::Blue => &config.blue_green.blue,
            SlotName::Green => &config.blue_green.green,
        };
        println!(
            "Deploy plan: verify current traffic; prepare {} worktree; {} pre-deploy, {} deploy, readiness check, {} post-deploy steps; activate and verify traffic; {} after-switch steps. Rollback on switch failure.",
            next.as_str(),
            slot.pre_deploy.len(),
            slot.deploy.len(),
            slot.post_deploy.len(),
            config.blue_green.after_switch.len()
        );
        println!(
            "Optional cleanup: {} failed-slot steps; {} old-slot steps after {} seconds.",
            slot.cleanup_failed.len(),
            config.blue_green.stop_old.len(),
            config.blue_green.stop_old_delay_secs
        );
    } else {
        println!(
            "Deploy plan: {} foreground steps; command bodies are withheld to protect secrets.",
            config.deploy.len()
        );
    }
    Ok(())
}

fn git_diff(repo: &Path, args: &[&str], config: &Config) -> Result<bool> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let output = command_runner::run_status(
        OsStr::new("git"),
        &args,
        repo,
        Duration::from_secs(config.git_timeout_secs),
    )?;
    match output.status_code {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!("Git diff failed: {}", output.stderr),
    }
}

fn target(runtime: &RuntimeContext, config: &Config, fetch: bool) -> Result<(String, bool)> {
    let reference = format!("refs/remotes/{}/{}", config.remote, config.branch);
    if fetch {
        let refspec = format!("+refs/heads/{}:{reference}", config.branch);
        git(
            &runtime.repo_root,
            &["fetch", "--no-tags", "--", &config.remote, &refspec],
            config.git_timeout_secs,
        )?;
    }
    let sha = git(
        &runtime.repo_root,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
        config.git_timeout_secs,
    )?
    .trim()
    .to_string();
    let excludes: Vec<String> = config
        .ignore
        .iter()
        .map(|p| format!(":(exclude){p}"))
        .collect();
    let mut args = vec!["diff", "--quiet", "HEAD", &sha, "--", "."];
    args.extend(excludes.iter().map(String::as_str));
    let changed = git_diff(&runtime.repo_root, &args, config)?;
    Ok((sha, changed))
}

fn preflight_checkout(repo: &Path, sha: &str, config: &Config) -> Result<()> {
    let branch = git(repo, &["branch", "--show-current"], config.git_timeout_secs)?;
    if !branch.trim().is_empty() && branch.trim() != config.branch {
        bail!(
            "checked-out branch differs from config.branch; refusing to rewrite another local branch"
        );
    }
    if !config.allow_history_rewrite {
        let args: Vec<OsString> = ["merge-base", "--is-ancestor", "HEAD", sha]
            .iter()
            .map(OsString::from)
            .collect();
        let output = command_runner::run_status(
            OsStr::new("git"),
            &args,
            repo,
            Duration::from_secs(config.git_timeout_secs),
        )?;
        match output.status_code {
            Some(0) => {}
            Some(1) => bail!(
                "local history diverges from target; preserve local commits or explicitly enable allow_history_rewrite for a disposable checkout"
            ),
            _ => bail!("cannot verify Git ancestry: {}", output.stderr),
        }
    }
    // Reject hidden index changes instead of trusting skip-worktree/assume-unchanged.
    let flags = git(repo, &["ls-files", "-v", "-z"], config.git_timeout_secs)?;
    if flags
        .split('\0')
        .filter(|x| !x.is_empty())
        .any(|entry| entry.starts_with('S') || entry.as_bytes()[0].is_ascii_lowercase())
    {
        bail!(
            "legacy skip-worktree/assume-unchanged flags detected; back up local files and clear flags manually before syncing"
        );
    }
    let tree = git(repo, &["ls-tree", "-r", "-z", sha], config.git_timeout_secs)?;
    if tree.split('\0').any(|entry| entry.starts_with("160000 ")) {
        bail!("submodules are not supported; refusing partial deployment");
    }
    let unstaged = git_diff(repo, &["diff", "--quiet"], config)?;
    let staged = git_diff(repo, &["diff", "--quiet", "--cached"], config)?;
    if (staged || unstaged) && !config.allow_dirty_reset {
        bail!(
            "local tracked changes found; preserve them or explicitly enable allow_dirty_reset for a disposable checkout"
        );
    }
    // Include ignored untracked files: reset --hard can overwrite them too.
    let untracked = git(
        repo,
        &["ls-files", "--others", "-z"],
        config.git_timeout_secs,
    )?;
    let target_files = git(
        repo,
        &["ls-tree", "-r", "--name-only", "-z", sha],
        config.git_timeout_secs,
    )?;
    for local in untracked.split('\0').filter(|x| !x.is_empty()) {
        for remote in target_files.split('\0').filter(|x| !x.is_empty()) {
            let (local, remote) = (Path::new(local), Path::new(remote));
            if local.starts_with(remote) || remote.starts_with(local) {
                bail!(
                    "untracked path conflicts with target release; preserve local files before reset"
                );
            }
        }
    }
    Ok(())
}

fn sync_iteration(
    runtime: &RuntimeContext,
    config: &Config,
    state: &mut DeploymentState,
    force: bool,
    authorize_retry: bool,
) -> Result<()> {
    update_dashboard(|d| {
        d.iterations += 1;
        d.last_result = "checking remote".into();
    });
    if matches!(
        state.phase,
        Phase::NeedsRecovery | Phase::Syncing | Phase::Deploying
    ) {
        bail!(
            "manual recovery required: {}",
            state
                .last_error
                .as_deref()
                .unwrap_or("unknown operation outcome")
        );
    }
    let (sha, relevant_changes) = target(runtime, config, true)?;
    let pending = state.phase == Phase::Failed;
    if pending && state.target_sha.as_deref() != Some(&sha) {
        bail!(
            "new remote SHA is waiting while a previous deployment failed; recover the previous operation first"
        );
    }
    if pending {
        if !(config.retry.allow_replay || authorize_retry) {
            bail!(
                "deploy failed; replay is disabled. Inspect hooks and use --retry-failed or retry.allow_replay for idempotent pipelines"
            );
        }
        if state.attempts >= config.retry.max_attempts {
            bail!("deploy retry limit reached; inspect failure before --retry-failed");
        }
        if !runtime_state::retry_due(state, now_ms()) {
            bail!(
                "deploy retry backoff is active until {}",
                state.next_retry_unix_ms
            );
        }
    }
    preflight_checkout(&runtime.repo_root, &sha, config)?;
    let needs_deploy =
        config.deploy_mode_label() != "sync-only" && (force || pending || relevant_changes);
    let head = git(
        &runtime.repo_root,
        &["rev-parse", "HEAD"],
        config.git_timeout_secs,
    )?;
    let dirty = git_diff(&runtime.repo_root, &["diff", "--quiet"], config)?
        || git_diff(&runtime.repo_root, &["diff", "--quiet", "--cached"], config)?;
    if head.trim() == sha && !needs_deploy && !dirty {
        update_dashboard(|d| {
            d.last_result = "clean".into();
            d.last_error = state.last_error.clone().unwrap_or_else(|| "n/a".into());
        });
        return Ok(());
    }
    state.target_sha = Some(sha.clone());
    if !pending {
        state.attempts = 0;
    }
    state.phase = Phase::Syncing;
    checkpoint(runtime, state)?;
    git(
        &runtime.repo_root,
        &["reset", "--hard", &sha],
        config.git_timeout_secs,
    )?;
    state.synced_sha = Some(sha.clone());
    if needs_deploy {
        state.phase = Phase::Deploying;
        state.attempts += 1;
        checkpoint(runtime, state)?;
        let outcome = if config.blue_green.enabled {
            blue_green_deploy(runtime, config, state, &sha)
        } else {
            run_commands(
                "deploy",
                &config.deploy,
                &runtime.repo_root,
                config,
                &[(OsString::from("GIT_SYNC_TARGET_SHA"), OsString::from(&sha))],
            )
        };
        if let Err(error) = outcome {
            if state.phase != Phase::NeedsRecovery {
                state.phase = Phase::Failed;
            }
            state.last_error = Some(redact(&format!("{error:#}")));
            state.next_retry_unix_ms = now_ms().saturating_add(runtime_state::retry_delay_ms(
                state.attempts,
                config.retry.initial_delay_secs * 1000,
                config.retry.max_delay_secs * 1000,
            ));
            checkpoint(runtime, state)?;
            return Err(error);
        }
        state.deployed_sha = Some(sha.clone());
    }
    state.phase = Phase::Complete;
    state.last_error = None;
    state.next_retry_unix_ms = 0;
    checkpoint(runtime, state)?;
    update_dashboard(|d| {
        d.last_sync = dashboard_timestamp();
        if needs_deploy {
            d.last_deploy = dashboard_timestamp();
        }
        d.last_result = "complete".into();
        d.last_error = "n/a".into();
    });
    print_success(format!(
        "Synced {sha}; deploy {}",
        if needs_deploy {
            "completed"
        } else {
            "not required"
        }
    ));
    Ok(())
}

fn run_commands(
    label: &str,
    commands: &[String],
    workdir: &Path,
    config: &Config,
    vars: &[(OsString, OsString)],
) -> Result<()> {
    for (i, command) in commands.iter().enumerate() {
        let name = format!("{label} step {}/{}", i + 1, commands.len());
        run_with_status(name.clone(), || {
            command_runner::shell_with_env(
                command,
                workdir,
                Duration::from_secs(config.command_timeout_secs),
                vars,
            )
            .map(|_| ())
        })
        .with_context(|| name.clone())?;
        print_info(format!("{name} completed"));
    }
    Ok(())
}

fn healthcheck(
    command: &str,
    workdir: &Path,
    config: &Config,
    vars: &[(OsString, OsString)],
) -> Result<()> {
    let mut last = None;
    for i in 0..config.healthcheck_attempts {
        match command_runner::shell_with_env(
            command,
            workdir,
            Duration::from_secs(config.healthcheck_timeout_secs),
            vars,
        ) {
            Ok(_) => return Ok(()),
            Err(error) => last = Some(error),
        }
        if command_runner::is_cancelled() {
            break;
        }
        if i + 1 < config.healthcheck_attempts {
            interruptible_sleep(Duration::from_millis(200));
        }
    }
    Err(last.expect("validated positive healthcheck attempts")).context("healthcheck failed")
}

fn slot_vars(slot: SlotName, previous: SlotName, sha: &str) -> Vec<(OsString, OsString)> {
    [
        ("GIT_SYNC_SLOT", slot.as_str()),
        ("GIT_SYNC_PREVIOUS_SLOT", previous.as_str()),
        ("GIT_SYNC_TARGET_SHA", sha),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect()
}

fn blue_green_deploy(
    runtime: &RuntimeContext,
    config: &Config,
    state: &mut DeploymentState,
    sha: &str,
) -> Result<()> {
    validate_slot_repositories(runtime, config)?;
    let active = match state.active_slot.as_deref() {
        Some("blue") => SlotName::Blue,
        Some("green") => SlotName::Green,
        None => config.blue_green.initial_active_slot,
        _ => bail!("invalid persisted slot"),
    };
    let next = active.inactive();
    let old_slot = match active {
        SlotName::Blue => &config.blue_green.blue,
        SlotName::Green => &config.blue_green.green,
    };
    let old_workdir = resolve_relative_to_config(
        &runtime.config_path,
        old_slot.workdir.as_deref().expect("validated slot workdir"),
    )
    .canonicalize()?;
    let previous_sha = git(
        &old_workdir,
        &["rev-parse", "HEAD"],
        config.git_timeout_secs,
    )?
    .trim()
    .to_string();
    let recorded_old = match active {
        SlotName::Blue => state.blue_sha.as_deref(),
        SlotName::Green => state.green_sha.as_deref(),
    };
    if recorded_old.is_some_and(|value| value != previous_sha) {
        bail!(
            "active worktree SHA differs from durable slot state; inspect traffic before deployment"
        );
    }
    let old_vars = slot_vars(active, next, &previous_sha);
    healthcheck(config.blue_green.verify_active.as_deref().expect("validated traffic check"),&runtime.repo_root,config,&old_vars)
        .context("active traffic route does not match the expected old slot/release; refusing to modify target slot")?;
    match active {
        SlotName::Blue => state.blue_sha = Some(previous_sha.clone()),
        SlotName::Green => state.green_sha = Some(previous_sha.clone()),
    };
    let slot = match next {
        SlotName::Blue => &config.blue_green.blue,
        SlotName::Green => &config.blue_green.green,
    };
    let workdir = resolve_relative_to_config(
        &runtime.config_path,
        slot.workdir.as_deref().expect("validated slot workdir"),
    )
    .canonicalize()?;
    let common = git(
        &workdir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        config.git_timeout_secs,
    )?;
    if git_path(&common)?.canonicalize()? != runtime.common_dir {
        bail!("slot must be a linked worktree of the synchronized repository");
    }
    if !git(
        &workdir,
        &["branch", "--show-current"],
        config.git_timeout_secs,
    )?
    .trim()
    .is_empty()
    {
        bail!("slot worktrees must use detached HEAD");
    }
    preflight_checkout(&workdir, sha, config)?;
    git(&workdir, &["reset", "--hard", sha], config.git_timeout_secs)?;
    let vars = slot_vars(next, active, sha);
    state.active_slot = Some(active.as_str().into());
    state.previous_slot = Some(active.as_str().into());
    state.switched = false;
    checkpoint(runtime, state)?;
    let prepared = (|| -> Result<()> {
        run_commands("pre_deploy", &slot.pre_deploy, &workdir, config, &vars)?;
        run_commands("slot deploy", &slot.deploy, &workdir, config, &vars)?;
        healthcheck(
            slot.healthcheck.as_deref().expect("validated healthcheck"),
            &workdir,
            config,
            &vars,
        )?;
        run_commands("post_deploy", &slot.post_deploy, &workdir, config, &vars)?;
        run_commands(
            "before_switch",
            &config.blue_green.before_switch,
            &runtime.repo_root,
            config,
            &vars,
        )?;
        Ok(())
    })();
    if let Err(error) = prepared {
        cleanup_failed_slot(slot, &workdir, config, &vars);
        if let Err(route_error) = healthcheck(
            config
                .blue_green
                .verify_active
                .as_deref()
                .expect("validated traffic check"),
            &runtime.repo_root,
            config,
            &old_vars,
        ) {
            state.phase = Phase::NeedsRecovery;
            return Err(error).context(format!(
                "pre-switch failure; old traffic could not be verified: {route_error:#}"
            ));
        }
        return Err(error).context("new slot preparation failed; previous traffic route verified");
    }
    // Persist uncertainty before the external traffic mutation. A crash must fail closed.
    state.switched = true;
    checkpoint(runtime, state)?;
    let switched = (|| -> Result<()> {
        run_commands("activate", &slot.activate, &workdir, config, &vars)?;
        healthcheck(
            config
                .blue_green
                .verify_active
                .as_deref()
                .expect("validated traffic check"),
            &runtime.repo_root,
            config,
            &vars,
        )?;
        run_commands(
            "after_switch",
            &config.blue_green.after_switch,
            &runtime.repo_root,
            config,
            &vars,
        )?;
        Ok(())
    })();
    if let Err(error) = switched {
        let rollback_vars = slot_vars(active, next, &previous_sha);
        let rollback = (|| -> Result<()> {
            run_commands(
                "rollback",
                &config.blue_green.rollback,
                &runtime.repo_root,
                config,
                &rollback_vars,
            )?;
            healthcheck(
                config
                    .blue_green
                    .verify_active
                    .as_deref()
                    .expect("validated traffic check"),
                &runtime.repo_root,
                config,
                &rollback_vars,
            )
        })();
        if let Err(recovery) = rollback {
            state.phase = Phase::NeedsRecovery;
            bail!("switch failed: {error:#}; rollback failed: {recovery:#}");
        }
        state.switched = false;
        checkpoint(runtime, state)?;
        cleanup_failed_slot(slot, &workdir, config, &vars);
        return Err(error).context("switch failed; previous traffic route restored");
    }
    state.active_slot = Some(next.as_str().into());
    match next {
        SlotName::Blue => state.blue_sha = Some(sha.into()),
        SlotName::Green => state.green_sha = Some(sha.into()),
    };
    state.switched = false;
    // Successful routing is durable before optional old-service cleanup.
    state.deployed_sha = Some(sha.into());
    state.phase = Phase::Complete;
    state.last_error = None;
    state.next_retry_unix_ms = 0;
    if let Err(error) = runtime.store.save(state) {
        state.phase = Phase::NeedsRecovery;
        return Err(error);
    }
    if !config.blue_green.stop_old.is_empty() {
        interruptible_sleep(Duration::from_secs(config.blue_green.stop_old_delay_secs));
    }
    if let Err(error) = run_commands(
        "stop_old",
        &config.blue_green.stop_old,
        &runtime.repo_root,
        config,
        &vars,
    ) {
        print_warn(format!(
            "Traffic switch succeeded; old slot cleanup failed: {error:#}"
        ));
    }
    update_dashboard(|d| d.active_slot = slot_badge(next));
    Ok(())
}

fn cleanup_failed_slot(
    slot: &SlotConfig,
    workdir: &Path,
    config: &Config,
    vars: &[(OsString, OsString)],
) {
    if let Err(error) = run_commands(
        "cleanup_failed",
        &slot.cleanup_failed,
        workdir,
        config,
        vars,
    ) {
        print_warn(format!(
            "failed target slot cleanup did not complete: {error:#}"
        ));
    }
}

fn checkpoint(runtime: &RuntimeContext, state: &mut DeploymentState) -> Result<()> {
    if let Err(error) = runtime.store.save(state) {
        state.phase = Phase::NeedsRecovery;
        state.last_error =
            Some("Could not durably checkpoint operation; manual inspection required".into());
        return Err(error).context("failed to persist deployment state");
    }
    Ok(())
}

fn resolve_relative_to_config(config_path: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        config_path.parent().unwrap_or(Path::new(".")).join(path)
    }
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}
fn interruptible_sleep(duration: Duration) {
    let end = Instant::now() + duration;
    while Instant::now() < end && !command_runner::is_cancelled() {
        thread::sleep(Duration::from_millis(50).min(end.saturating_duration_since(Instant::now())));
    }
}
fn redact(message: &str) -> String {
    if let Some(logger) = LOGGER.get() {
        logger.lock().expect("logger mutex").sanitize(message)
    } else {
        logging::sanitize(message, &[])
    }
}

#[derive(Clone, Default)]
struct UiState {
    header_lines: Vec<String>,
    recent_logs: Vec<String>,
    dashboard: DashboardState,
    status_line: String,
}

#[derive(Clone)]
struct DashboardState {
    iterations: u64,
    last_sync: String,
    last_deploy: String,
    active_slot: String,
    next_poll: String,
    last_result: String,
    last_error: String,
}

impl Default for DashboardState {
    fn default() -> Self {
        Self {
            iterations: 0,
            last_sync: "n/a".to_string(),
            last_deploy: "n/a".to_string(),
            active_slot: "n/a".to_string(),
            next_poll: "n/a".to_string(),
            last_result: "boot".to_string(),
            last_error: "n/a".to_string(),
        }
    }
}

fn ensure_ui_state() {
    UI_STATE.get_or_init(|| Mutex::new(UiState::default()));
}
fn init_ui(runtime: &RuntimeContext, config: &Config) -> Result<()> {
    let active_slot = if config.blue_green.enabled {
        match runtime
            .store
            .load()
            .map(|s| match s.active_slot.as_deref() {
                Some("green") => SlotName::Green,
                Some("blue") => SlotName::Blue,
                _ => config.blue_green.initial_active_slot,
            }) {
            Ok(slot) => slot_badge(slot),
            Err(_) => "unknown".to_string(),
        }
    } else {
        "n/a".to_string()
    };

    let header_lines = vec![
        format!(
            "{}",
            style("==============================================================").cyan()
        ),
        format!(
            "{}   {}",
            style("git-sync").bold().cyan(),
            style("sync • deploy • rollout • dashboard").dim()
        ),
        format!(
            "{}",
            style("==============================================================").cyan()
        ),
        format!(
            "{} {}",
            meta_label("repo"),
            style(runtime.repo_root.display()).white()
        ),
        format!(
            "{} {}",
            meta_label("config"),
            style(runtime.config_path.display()).white()
        ),
        format!("{} {}", meta_label("branch"), style(&config.branch).cyan()),
        format!("{} {:.1}s", meta_label("interval"), config.interval),
        format!(
            "{} {}",
            meta_label("deploy"),
            style(config.deploy_mode_label()).bold()
        ),
        format!(
            "{} {}",
            meta_label("log"),
            if config.logging.enabled {
                style(
                    (if config.logging.path == Path::new(".git-sync/git-sync.log") {
                        runtime.common_dir.join("git-sync-runtime/agent.log")
                    } else {
                        resolve_relative_to_config(&runtime.config_path, &config.logging.path)
                    })
                    .display(),
                )
                .white()
                .to_string()
            } else {
                style("disabled").dim().to_string()
            }
        ),
        format!(
            "{} {}",
            meta_label("tg_api"),
            if config.tg_api.enabled {
                style("enabled").green().bold().to_string()
            } else {
                style("disabled").dim().to_string()
            }
        ),
    ];

    with_ui_state(|ui| {
        ui.header_lines = header_lines;
        ui.recent_logs.clear();
        ui.dashboard = DashboardState {
            active_slot,
            next_poll: format!("every {:.1}s", config.interval),
            ..DashboardState::default()
        };
        ui.status_line = format!("{} booting dashboard", style("BOOT").cyan().bold());
    });

    render_ui();
    Ok(())
}

fn with_ui_state<R>(func: impl FnOnce(&mut UiState) -> R) -> R {
    let mutex = UI_STATE.get_or_init(|| Mutex::new(UiState::default()));
    let mut state = mutex.lock().expect("ui mutex poisoned");
    func(&mut state)
}

fn snapshot_ui_state() -> UiState {
    let mutex = UI_STATE.get_or_init(|| Mutex::new(UiState::default()));
    mutex.lock().expect("ui mutex poisoned").clone()
}

fn render_ui() {
    if !TUI.load(Ordering::Relaxed) {
        return;
    }
    let state = snapshot_ui_state();
    let mut stdout = io::stdout().lock();
    let _ = write!(stdout, "\x1b[H\x1b[2J");

    for line in &state.header_lines {
        let _ = writeln!(stdout, "{line}");
    }

    let _ = writeln!(stdout);
    for line in dashboard_lines(&state.dashboard) {
        let _ = writeln!(stdout, "{line}");
    }

    let _ = writeln!(stdout);
    let _ = writeln!(
        stdout,
        "{} {}",
        style("::").cyan().bold(),
        style("Recent Events").bold().white()
    );

    let logs_to_show = state.recent_logs.len().min(MAX_RECENT_LOGS);
    let blank_lines = MAX_RECENT_LOGS.saturating_sub(logs_to_show);
    for _ in 0..blank_lines {
        let _ = writeln!(stdout);
    }
    for line in state
        .recent_logs
        .iter()
        .rev()
        .take(logs_to_show)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let _ = writeln!(stdout, "{line}");
    }

    let _ = writeln!(stdout);
    let _ = write!(stdout, "{}", state.status_line);
    let _ = stdout.flush();
}

fn dashboard_lines(dashboard: &DashboardState) -> Vec<String> {
    vec![
        format!(
            "{}",
            style("--------------------------------------------------------------").dim()
        ),
        format!(
            "{} {}   {} {}   {} {}",
            style("polls").dim(),
            style(dashboard.iterations).bold(),
            style("result").dim(),
            style(&dashboard.last_result).cyan(),
            style("next").dim(),
            style(&dashboard.next_poll).yellow()
        ),
        format!(
            "{} {}   {} {}   {} {}",
            style("sync").dim(),
            style(&dashboard.last_sync).white(),
            style("deploy").dim(),
            style(&dashboard.last_deploy).white(),
            style("slot").dim(),
            dashboard.active_slot
        ),
        format!(
            "{} {}",
            style("error").dim(),
            if dashboard.last_error == "n/a" {
                style("n/a").dim().to_string()
            } else {
                style(&dashboard.last_error).red().to_string()
            }
        ),
        format!(
            "{}",
            style("--------------------------------------------------------------").dim()
        ),
    ]
}

fn update_dashboard(func: impl FnOnce(&mut DashboardState)) {
    with_ui_state(|ui| func(&mut ui.dashboard));
    render_ui();
}

fn push_recent_log(line: String) {
    with_ui_state(|ui| {
        ui.recent_logs.push(line);
        if ui.recent_logs.len() > MAX_RECENT_LOGS {
            let extra = ui.recent_logs.len() - MAX_RECENT_LOGS;
            ui.recent_logs.drain(0..extra);
        }
    });
}

fn set_status_line(message: String) {
    with_ui_state(|ui| {
        ui.status_line = message;
    });
    render_ui();
}

fn log_file_only(level: &str, message: &str) {
    if let Some(logger) = LOGGER.get() {
        let mut logger = logger.lock().expect("logger mutex poisoned");
        if let Err(error) = logger.log(
            match level {
                "ERR" => "error",
                "OK" | "CMD" | "SECTION" => "info",
                "STATUS" => "debug",
                _ => level,
            },
            message,
        ) {
            eprintln!("log write failed: {}", logger.sanitize(&error.to_string()));
        }
    }
}

fn write_log_and_render(level: &str, terminal_line: String, log_message: String) {
    let terminal_line = redact(&terminal_line);
    let log_message = redact(&log_message);
    if !TUI.load(Ordering::Relaxed) {
        println!("[{level}] {log_message}");
    }
    push_recent_log(terminal_line);
    log_file_only(level, &log_message);
    render_ui();
}

fn meta_label(name: &str) -> String {
    style(format!("{name:>8}")).dim().to_string()
}

fn print_info(message: String) {
    write_log_and_render(
        "INFO",
        format!("{} {}", style("INFO").cyan().bold(), message),
        message,
    );
}

fn print_success(message: String) {
    write_log_and_render(
        "OK",
        format!("{} {}", style("OK").green().bold(), message),
        message,
    );
}

fn print_warn(message: String) {
    write_log_and_render(
        "WARN",
        format!("{} {}", style("WARN").yellow().bold(), message),
        message,
    );
}

fn print_error(message: String) {
    write_log_and_render(
        "ERR",
        format!("{} {}", style("ERR").red().bold(), message),
        message,
    );
}

fn slot_badge(slot: SlotName) -> String {
    match slot {
        SlotName::Blue => style(" BLUE ").white().on_blue().bold().to_string(),
        SlotName::Green => style(" GREEN ").black().on_green().bold().to_string(),
    }
}

fn shorten_plain(command: &str, max_chars: usize) -> String {
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = compact.chars().count();

    if char_count <= max_chars {
        compact
    } else {
        let shortened = compact
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>();
        format!("{shortened}…")
    }
}

fn run_with_status<T, F>(message: String, work: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    if !TUI.load(Ordering::Relaxed) {
        return work();
    }
    let keep_running = Arc::new(AtomicBool::new(true));
    let spinner_flag = Arc::clone(&keep_running);
    let spinner_message = message.clone();
    let started_at = Instant::now();

    let spinner_thread = thread::spawn(move || {
        let mut frame_index = 0usize;
        while spinner_flag.load(Ordering::Relaxed) {
            let elapsed = format_elapsed(started_at.elapsed());
            set_status_line(format!(
                "{} {} {}",
                style(SPINNER_FRAMES[frame_index % SPINNER_FRAMES.len()])
                    .cyan()
                    .bold(),
                spinner_message,
                style(format!("({elapsed})")).dim()
            ));
            frame_index += 1;
            thread::sleep(Duration::from_millis(90));
        }
    });

    let result = work();
    keep_running.store(false, Ordering::Relaxed);
    let _ = spinner_thread.join();

    let elapsed = format_elapsed(started_at.elapsed());

    match result {
        Ok(value) => {
            set_status_line(format!(
                "{} {} {}",
                style("OK").green().bold(),
                message,
                style(format!("({elapsed})")).dim()
            ));
            log_file_only("STATUS", &format!("ok: {message} ({elapsed})"));
            Ok(value)
        }
        Err(error) => {
            set_status_line(format!(
                "{} {} {}",
                style("ERR").red().bold(),
                message,
                style(format!("({elapsed})")).dim()
            ));
            log_file_only("STATUS", &format!("err: {message} ({elapsed})"));
            Err(error)
        }
    }
}

fn wait_until_next_poll(interval_seconds: f64, base_message: &str) {
    let total = Duration::from_secs_f64(interval_seconds.max(0.0));
    let started_at = Instant::now();

    loop {
        let elapsed = started_at.elapsed();
        if elapsed >= total || command_runner::is_cancelled() {
            break;
        }

        let remaining = total.saturating_sub(elapsed);
        let formatted_remaining = format_remaining(remaining);

        update_dashboard(|dashboard| {
            dashboard.next_poll = formatted_remaining.clone();
        });

        set_status_idle(&format!(
            "{base_message} • next poll in {formatted_remaining}"
        ));
        thread::sleep(Duration::from_millis(200));
    }

    update_dashboard(|dashboard| {
        dashboard.next_poll = "now".to_string();
    });
}

fn set_status_idle(message: &str) {
    set_status_line(format!(
        "{} {}",
        style("IDLE").cyan().bold(),
        style(message).dim()
    ));
}

fn format_elapsed(duration: Duration) -> String {
    if duration.as_secs() >= 1 {
        format!("{:.2}s", duration.as_secs_f64())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

fn format_remaining(duration: Duration) -> String {
    if duration.as_secs() >= 10 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

fn dashboard_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_else(|_| Duration::from_secs(0));
    let total_seconds = now.as_secs() % 86_400;
    let hours = total_seconds / 3_600;
    let minutes = (total_seconds % 3_600) / 60;
    let seconds = total_seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02} utc")
}
