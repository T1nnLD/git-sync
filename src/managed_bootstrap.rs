//! Foreground managed blue/green lifecycle. Durable last-good is authoritative.
use crate::{
    command_runner,
    config::LoggingConfig,
    managed_config::ManagedConfig,
    managed_layout::{ManagedLayout, read_private},
    managed_logging::ManagedLogs,
    managed_provision::{self, PreparedProject},
    managed_proxy::{ProxySpec, http_probe},
    managed_supervisor::ManagedChild,
    runtime_state::{DeploymentState, ManagedJournal, Phase},
};

struct ManagedRuntime {
    project: PreparedProject,
    logs: ManagedLogs,
}
impl std::ops::Deref for ManagedRuntime {
    type Target = PreparedProject;
    fn deref(&self) -> &PreparedProject {
        &self.project
    }
}
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    os::unix::fs::PermissionsExt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

pub(crate) fn run(path: &Path, input: &ManagedConfig) -> Result<()> {
    command_runner::install_signal_handlers()?;
    let layout = ManagedLayout::from_config_path(path)?;
    let config = if layout.managed_config.exists() {
        ManagedConfig::parse(&read_private(&layout.managed_config)?)?
    } else {
        input.clone()
    };
    check_dependencies(&config)?;
    let listen: SocketAddr = config.http.listen.parse()?;
    drop(TcpListener::bind(listen).context("managed listen address is unavailable")?);
    let project = managed_provision::prepare(path, &config)?;
    let logs = ManagedLogs::open(&project.layout.state_dir, &LoggingConfig::default())?;
    let project = ManagedRuntime { project, logs };
    project.logs.event("info", "Managed agent starting")?;
    let result = run_project(&project, listen);
    if let Err(error) = &result {
        project.logs.event("error", &format!("{error:#}"))?;
    }
    result
}

fn run_project(project: &ManagedRuntime, listen: SocketAddr) -> Result<()> {
    let config = &project.config;
    let mut state = project.store.load()?;
    validate_recovery(&state)?;
    state.managed.get_or_insert_with(ManagedJournal::default);
    let (mut slot, mut sha) = match (&state.active_slot, &state.deployed_sha) {
        (Some(slot), Some(sha)) => (slot.clone(), sha.clone()),
        (None, None) => {
            let sha = project.initial_sha.clone();
            ensure!(
                managed_provision::slot_head(project, "blue")? == sha,
                "initial worktree differs from recorded commit; refusing to build"
            );
            ensure!(
                state.blue_sha.is_none() || state.blue_sha.as_deref() == Some(&sha),
                "initial worktree release disagrees with build marker"
            );
            if state.blue_sha.as_deref() != Some(&sha) {
                ensure!(
                    state.managed.as_ref().unwrap().candidate_sha.is_none()
                        && state.phase != Phase::Failed
                        && state.phase != Phase::Deploying,
                    "initial build failed or was interrupted; automatic replay refused"
                );
                intent(project, &mut state, "building", "blue", &sha)?;
                if let Err(error) = build(project, "blue", &sha) {
                    failed(project, &mut state, &sha)?;
                    return Err(error);
                }
                state.blue_sha = Some(sha.clone());
                project.store.save(&state)?;
            }
            ("blue".into(), sha)
        }
        _ => bail!("inconsistent last-good state; manual recovery required"),
    };
    ensure!(slot == "blue" || slot == "green", "invalid last-good slot");
    ensure!(
        managed_provision::slot_head(project, &slot)? == sha,
        "last-good worktree differs from persisted release; manual recovery required"
    );
    // Never replay a candidate build on restart, even if its completion was lost.
    if state.active_slot.is_some()
        && let Some(candidate) = state.managed.as_ref().unwrap().candidate_sha.clone()
    {
        state.managed.as_mut().unwrap().failed_sha = Some(candidate);
    }
    let (mut app, upstream) = ready_app(project, &slot, &sha)?;
    let mut spec = proxy_spec(project, listen, upstream)?;
    install(project, &spec)?;
    let mut proxy = launch_proxy(
        project,
        &spec,
        Duration::from_secs(config.timeouts.shutdown_secs),
    )?;
    wait_proxy(&mut proxy, &mut app, &spec, config)?;
    commit(project, &mut state, &slot, &sha, None)?;
    println!("Foreground ready: http://{}", config.http.listen);
    println!("Config: {:?}", project.layout.managed_config);
    println!("Log: {:?}", project.logs.path("agent")?);
    project
        .logs
        .event("info", &format!("Managed release ready: {slot} {sha}"))?;
    let outcome = monitor(
        project, &mut state, &mut slot, &mut sha, &mut spec, &mut app, &mut proxy,
    );
    let proxy_stop = proxy.stop();
    let app_stop = app.stop();
    if !command_runner::is_cancelled() {
        outcome?;
    }
    proxy_stop?;
    app_stop?;
    println!("Foreground processes stopped; managed files preserved");
    project.logs.event("info", "Managed processes stopped")?;
    Ok(())
}
fn intent(
    project: &ManagedRuntime,
    state: &mut DeploymentState,
    stage: &str,
    slot: &str,
    sha: &str,
) -> Result<()> {
    let journal = state.managed.as_mut().unwrap();
    journal.stage = stage.into();
    journal.candidate_slot = Some(slot.into());
    journal.candidate_sha = Some(sha.into());
    state.phase = Phase::Deploying;
    state.target_sha = Some(sha.into());
    project.store.save(state)?;
    project
        .logs
        .event("info", &format!("Release {slot} {sha}: {stage}"))
}
fn failed(project: &ManagedRuntime, state: &mut DeploymentState, sha: &str) -> Result<()> {
    let journal = state.managed.as_mut().unwrap();
    journal.stage = "failed".into();
    journal.failed_sha = Some(sha.into());
    journal.candidate_slot = None;
    journal.candidate_sha = None;
    state.phase = Phase::Failed;
    state.last_error = Some("managed candidate failed; command output suppressed".into());
    project.store.save(state)?;
    project
        .logs
        .event("error", &format!("Candidate rejected: {sha}"))
}
fn commit(
    project: &ManagedRuntime,
    state: &mut DeploymentState,
    slot: &str,
    sha: &str,
    cleanup: Option<String>,
) -> Result<()> {
    state.previous_slot = state.active_slot.clone();
    state.active_slot = Some(slot.into());
    state.deployed_sha = Some(sha.into());
    state.target_sha = Some(sha.into());
    state.phase = Phase::Complete;
    state.last_error = None;
    state.switched = false;
    if slot == "blue" {
        state.blue_sha = Some(sha.into());
    } else {
        state.green_sha = Some(sha.into());
    }
    let journal = state.managed.as_mut().unwrap();
    journal.stage = if cleanup.is_some() {
        "draining"
    } else {
        "ready"
    }
    .into();
    journal.candidate_slot = None;
    journal.candidate_sha = None;
    journal.cleanup_slot = cleanup;
    project.store.save(state)
}
fn release_env(slot: &str, sha: &str) -> Vec<(OsString, OsString)> {
    vec![
        ("GIT_SYNC_TARGET_SHA".into(), sha.into()),
        ("GIT_SYNC_SLOT".into(), slot.into()),
    ]
}
fn slot_path<'a>(project: &'a ManagedRuntime, slot: &str) -> Result<&'a Path> {
    match slot {
        "blue" => Ok(&project.layout.blue),
        "green" => Ok(&project.layout.green),
        _ => bail!("invalid slot"),
    }
}
fn build(project: &ManagedRuntime, slot: &str, sha: &str) -> Result<()> {
    if let Some(build) = &project.config.app.build {
        let sink = project.logs.sink("build")?;
        let env = release_env(slot, sha);
        sink.child_secrets(build, &env);
        sink.write("info", &format!("Build {slot} {sha}"))?;
        let result = command_runner::run_with_env(
            OsStr::new(&build[0]),
            &build[1..].iter().map(OsString::from).collect::<Vec<_>>(),
            slot_path(project, slot)?,
            Duration::from_secs(project.config.timeouts.build_secs),
            &env,
        );
        match result {
            Ok(output) => {
                sink.output("stdout", output.stdout.as_bytes())?;
                sink.output("stderr", output.stderr.as_bytes())?;
            }
            Err(error) => {
                sink.output("error", format!("{error:#}").as_bytes())?;
                bail!("managed build failed; inspect build log");
            }
        }
    }
    Ok(())
}
fn launch_app(
    project: &ManagedRuntime,
    slot: &str,
    sha: &str,
    address: SocketAddr,
) -> Result<ManagedChild> {
    let mut env = release_env(slot, sha);
    env.push(("PORT".into(), address.port().to_string().into()));
    ManagedChild::spawn_logged(
        &project.config.app.command,
        slot_path(project, slot)?,
        &env,
        Duration::from_secs(project.config.timeouts.shutdown_secs),
        Some(project.logs.sink(slot)?),
    )
}
fn ready_app(
    project: &ManagedRuntime,
    slot: &str,
    sha: &str,
) -> Result<(ManagedChild, SocketAddr)> {
    for _ in 0..project.config.retry.attempts {
        cancelled()?;
        let reservation = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = reservation.local_addr()?;
        drop(reservation);
        let mut child = launch_app(project, slot, sha, address)?;
        if wait_app(&mut child, address, &project.config).is_ok() {
            return Ok((child, address));
        }
        child.stop()?;
    }
    bail!("application did not become ready within the attempt budget")
}
fn proxy_spec(
    project: &ManagedRuntime,
    listen: SocketAddr,
    upstream: SocketAddr,
) -> Result<ProxySpec> {
    let mut random = [0u8; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(ProxySpec {
        directory: project.layout.runtime_dir.join("proxy"),
        listen,
        upstream,
        route_token: random.iter().map(|b| format!("{b:02x}")).collect(),
        drain_timeout: Duration::from_millis((project.config.drain_secs * 1000).max(1)),
    })
}
fn install(project: &ManagedRuntime, spec: &ProxySpec) -> Result<()> {
    spec.install(
        OsStr::new("nginx"),
        Duration::from_secs(project.config.timeouts.git_secs),
    )
}
struct DeployProcesses<'a> {
    app: &'a mut ManagedChild,
    proxy: &'a mut ManagedChild,
}
fn deploy(
    project: &ManagedRuntime,
    state: &mut DeploymentState,
    slot: &mut String,
    sha: &mut String,
    spec: &mut ProxySpec,
    processes: DeployProcesses<'_>,
    target: &str,
) -> Result<()> {
    let DeployProcesses { app, proxy } = processes;
    let candidate_slot = if slot == "blue" { "green" } else { "blue" };
    intent(project, state, "preparing", candidate_slot, target)?;
    let preparation = (|| -> Result<(ManagedChild, SocketAddr)> {
        managed_provision::prepare_candidate(project, slot, candidate_slot, target)?;
        intent(project, state, "building", candidate_slot, target)?;
        build(project, candidate_slot, target)?;
        ready_app(project, candidate_slot, target)
    })();
    let (mut candidate, upstream) = match preparation {
        Ok(candidate) => candidate,
        Err(error) => {
            failed(project, state, target)?;
            return Err(error);
        }
    };
    let next = proxy_spec(project, spec.listen, upstream)?;
    intent(project, state, "switching", candidate_slot, target)?;
    let switched = (|| -> Result<()> {
        install(project, &next)?;
        proxy.signal_reload()?;
        wait_proxy(proxy, &mut candidate, &next, &project.config)
    })();
    if let Err(error) = switched {
        // Cancellation shuts down the entire owned tree; durable last-good still
        // points to the previous release. Do not run cancelled command steps.
        if command_runner::is_cancelled() {
            return Err(error);
        }
        state.managed.as_mut().unwrap().stage = "rolling_back".into();
        project.store.save(state)?;
        let rollback = (|| -> Result<()> {
            install(project, spec)?;
            proxy.signal_reload()?;
            wait_proxy(proxy, app, spec, &project.config)
        })();
        if rollback.is_err() {
            state.phase = Phase::NeedsRecovery;
            state.last_error =
                Some("managed route rollback failed; restart last-good required".into());
            project.store.save(state)?;
            bail!("managed route rollback failed; last-good restart required");
        }
        candidate.stop()?;
        failed(project, state, target)?;
        return Err(error);
    }
    // Disk commit is the success boundary. If saving fails, Drop stops candidate
    // and the foreground owner stops the rest; persisted last-good wins restart.
    commit(project, state, candidate_slot, target, Some(slot.clone()))?;
    let mut old = std::mem::replace(app, candidate);
    *slot = candidate_slot.into();
    *sha = target.into();
    *spec = next;
    let drain = pause(Duration::from_secs(project.config.drain_secs));
    let cleanup = old.stop();
    // Drop retries group termination/reaping even after a partial stop error.
    drop(old);
    drain?;
    if cleanup.is_err() {
        // The last-good commit has already succeeded. Preserve the healthy new
        // release and the durable cleanup intent for operator/restart inspection.
        state.last_error = Some("old release cleanup failed; cleanup intent retained".into());
        project.store.save(state)?;
        eprintln!("Managed old release cleanup failed; serving committed release");
        return Ok(());
    }
    state.managed.as_mut().unwrap().cleanup_slot = None;
    state.managed.as_mut().unwrap().stage = "ready".into();
    project.store.save(state)?;
    println!("Managed release ready: {slot} {sha}");
    project
        .logs
        .event("info", &format!("Managed release ready: {slot} {sha}"))?;
    Ok(())
}
fn monitor(
    project: &ManagedRuntime,
    state: &mut DeploymentState,
    slot: &mut String,
    sha: &mut String,
    spec: &mut ProxySpec,
    app: &mut ManagedChild,
    proxy: &mut ManagedChild,
) -> Result<()> {
    let mut app_restarts = 0;
    let mut proxy_restarts = 0;
    let mut next_poll = Instant::now() + Duration::from_secs(project.config.polling_interval_secs);
    let mut fetch_failures = 0u32;
    let mut next_health = Instant::now() + Duration::from_secs(project.config.health.interval_secs);
    let mut app_failures = 0u32;
    let mut proxy_failures = 0u32;
    while !command_runner::is_cancelled() {
        let app_exited = app.poll()?.is_some();
        let proxy_exited = proxy.poll()?.is_some();
        if Instant::now() >= next_health && !app_exited && !proxy_exited {
            let timeout = Duration::from_secs(project.config.timeouts.healthcheck_secs);
            let app_ok = app.owns_listener(spec.upstream)?
                && http_probe(spec.upstream, &project.config.app.healthcheck, timeout)
                    .is_ok_and(|p| p.ready());
            let proxy_ok = app_ok
                && http_probe(
                    probe_address(spec.listen),
                    &project.config.app.healthcheck,
                    timeout,
                )
                .is_ok_and(|p| p.ready() && p.route_token.as_deref() == Some(&spec.route_token));
            app_failures = if app_ok {
                0
            } else {
                app_failures.saturating_add(1)
            };
            proxy_failures = if !app_ok || proxy_ok {
                0
            } else {
                proxy_failures.saturating_add(1)
            };
            next_health = Instant::now() + Duration::from_secs(project.config.health.interval_secs);
        }
        if app_exited || app_failures >= project.config.health.failures {
            ensure!(
                app_restarts < project.config.retry.attempts,
                "application restart budget exhausted"
            );
            app_restarts += 1;
            project.logs.event(
                "warn",
                "Application exited or failed health checks; restarting last-good",
            )?;
            app.stop()?;
            pause(Duration::from_secs(project.config.retry.delay_secs))?;
            *app = launch_app(project, slot, sha, spec.upstream)?;
            wait_app(app, spec.upstream, &project.config)?;
            app_failures = 0;
        }
        if proxy_exited || proxy_failures >= project.config.health.failures {
            ensure!(
                proxy_restarts < project.config.retry.attempts,
                "nginx restart budget exhausted"
            );
            proxy_restarts += 1;
            project
                .logs
                .event("warn", "Proxy exited or failed health checks; restarting")?;
            proxy.stop()?;
            pause(Duration::from_secs(project.config.retry.delay_secs))?;
            *proxy = launch_proxy(
                project,
                spec,
                Duration::from_secs(project.config.timeouts.shutdown_secs),
            )?;
            wait_proxy(proxy, app, spec, &project.config)?;
            proxy_failures = 0;
        }
        if Instant::now() >= next_poll {
            match managed_provision::fetch_target(project) {
                Ok(target) => {
                    fetch_failures = 0;
                    if state.managed.as_ref().unwrap().cleanup_slot.is_none()
                        && &target != sha
                        && state.managed.as_ref().unwrap().failed_sha.as_deref() != Some(&target)
                        && let Err(error) = deploy(
                            project,
                            state,
                            slot,
                            sha,
                            spec,
                            DeployProcesses { app, proxy },
                            &target,
                        )
                    {
                        if command_runner::is_cancelled() {
                            return Err(error);
                        }
                        if state.phase == Phase::NeedsRecovery {
                            return Err(error);
                        }
                        // Persist failures from every stage. A failed disk write
                        // cannot be treated as a safely rejected candidate.
                        let durable = project.store.load()?;
                        ensure!(
                            durable.phase == Phase::Failed
                                && durable
                                    .managed
                                    .as_ref()
                                    .and_then(|j| j.failed_sha.as_deref())
                                    == Some(target.as_str()),
                            "managed transition did not finish durably"
                        );
                        eprintln!("Managed candidate rejected; previous release retained");
                        project
                            .logs
                            .event("error", &format!("Managed candidate rejected: {error:#}"))?;
                    }
                }
                Err(_) => {
                    fetch_failures = fetch_failures.saturating_add(1);
                    if fetch_failures == 1 {
                        eprintln!("Managed fetch failed; serving current release");
                        project
                            .logs
                            .event("warn", "Managed fetch failed; serving current release")?;
                    }
                }
            }
            let base = project.config.polling_interval_secs;
            let backoff = base.saturating_mul(1u64 << fetch_failures.min(5));
            next_poll = Instant::now() + Duration::from_secs(backoff);
        }
        pause(Duration::from_millis(250))?;
    }
    Ok(())
}
/// Reject contradictory durable records before launching or modifying a slot.
pub(crate) fn validate_recovery(state: &DeploymentState) -> Result<()> {
    let valid_slot = |slot: &str| matches!(slot, "blue" | "green");
    let valid_sha =
        |sha: &str| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    for slot in [&state.active_slot, &state.previous_slot]
        .into_iter()
        .flatten()
    {
        ensure!(valid_slot(slot), "invalid persisted managed slot");
    }
    for sha in [&state.deployed_sha, &state.blue_sha, &state.green_sha]
        .into_iter()
        .flatten()
    {
        ensure!(valid_sha(sha), "invalid persisted managed release");
    }
    ensure!(
        state.active_slot.is_some() == state.deployed_sha.is_some(),
        "inconsistent last-good tuple"
    );
    if let Some(slot) = &state.active_slot {
        let recorded = if slot == "blue" {
            &state.blue_sha
        } else {
            &state.green_sha
        };
        ensure!(
            recorded == &state.deployed_sha,
            "last-good slot release disagrees with persisted SHA"
        );
    }
    let Some(journal) = &state.managed else {
        return Ok(());
    };
    ensure!(journal.version == 1, "unsupported managed state version");
    let transition = matches!(
        journal.stage.as_str(),
        "preparing" | "building" | "switching" | "rolling_back"
    );
    ensure!(
        transition || matches!(journal.stage.as_str(), "ready" | "failed" | "draining"),
        "unsupported managed journal stage"
    );
    ensure!(
        journal.candidate_slot.is_some() == journal.candidate_sha.is_some(),
        "inconsistent managed candidate tuple"
    );
    ensure!(
        transition == journal.candidate_slot.is_some(),
        "managed candidate disagrees with journal stage"
    );
    if let Some(slot) = &journal.candidate_slot {
        ensure!(
            valid_slot(slot) && state.active_slot.as_ref() != Some(slot),
            "candidate slot conflicts with last-good"
        );
    }
    for sha in [&journal.candidate_sha, &journal.failed_sha]
        .into_iter()
        .flatten()
    {
        ensure!(valid_sha(sha), "invalid managed candidate release");
    }
    ensure!(
        (journal.stage == "draining") == journal.cleanup_slot.is_some(),
        "cleanup intent disagrees with journal stage"
    );
    if let Some(slot) = &journal.cleanup_slot {
        ensure!(
            valid_slot(slot)
                && state.active_slot.is_some()
                && state.active_slot.as_ref() != Some(slot),
            "cleanup slot conflicts with last-good"
        );
    }
    Ok(())
}
fn launch_proxy(
    project: &ManagedRuntime,
    spec: &ProxySpec,
    shutdown: Duration,
) -> Result<ManagedChild> {
    let mut argv = vec!["nginx".to_owned()];
    for arg in spec.foreground_args() {
        argv.push(
            arg.into_string()
                .map_err(|_| anyhow::anyhow!("nginx path must be UTF-8"))?,
        );
    }
    ManagedChild::spawn_logged(
        &argv,
        &spec.directory,
        &[],
        shutdown,
        Some(project.logs.sink("proxy")?),
    )
}

fn wait_app(child: &mut ManagedChild, address: SocketAddr, config: &ManagedConfig) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(config.timeouts.startup_secs);
    loop {
        cancelled()?;
        ensure_running(child)?;
        if child.owns_listener(address)?
            && http_probe(
                address,
                &config.app.healthcheck,
                Duration::from_secs(config.timeouts.healthcheck_secs)
                    .min(deadline.saturating_duration_since(Instant::now())),
            )
            .is_ok_and(|p| p.ready())
        {
            ensure_running(child)?;
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "application readiness deadline exceeded"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn wait_proxy(
    proxy: &mut ManagedChild,
    app: &mut ManagedChild,
    spec: &ProxySpec,
    config: &ManagedConfig,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(config.timeouts.startup_secs);
    let address = probe_address(spec.listen);
    loop {
        cancelled()?;
        ensure_running(proxy)?;
        ensure_running(app)?;
        if http_probe(
            address,
            &config.app.healthcheck,
            Duration::from_secs(config.timeouts.healthcheck_secs)
                .min(deadline.saturating_duration_since(Instant::now())),
        )
        .is_ok_and(|p| p.ready() && p.route_token.as_deref() == Some(&spec.route_token))
        {
            ensure_running(proxy)?;
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "private nginx readiness deadline exceeded"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn probe_address(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        });
    }
    address
}

fn ensure_running(child: &mut ManagedChild) -> Result<()> {
    if child.poll()?.is_some() {
        let tail = child.output_tail();
        bail!(
            "managed process exited before readiness (captured stdout={} bytes, stderr={} bytes, truncated={}; content suppressed)",
            tail.stdout.len(),
            tail.stderr.len(),
            tail.stdout_truncated || tail.stderr_truncated
        );
    }
    Ok(())
}
fn cancelled() -> Result<()> {
    ensure!(
        !command_runner::is_cancelled(),
        "foreground bootstrap cancelled"
    );
    Ok(())
}
fn pause(duration: Duration) -> Result<()> {
    let until = Instant::now() + duration;
    while Instant::now() < until {
        cancelled()?;
        thread::sleep(
            until
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100)),
        );
    }
    Ok(())
}
pub(crate) fn check_dependencies(config: &ManagedConfig) -> Result<()> {
    executable("git")?;
    executable("nginx")?;
    if !config.app.command[0].contains('/') || Path::new(&config.app.command[0]).is_absolute() {
        executable(&config.app.command[0])?;
    }
    Ok(())
}

fn executable(program: &str) -> Result<()> {
    let valid = |path: &Path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let found = if program.contains('/') {
        valid(Path::new(program))
    } else {
        std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| valid(&d.join(program))))
    };
    ensure!(
        found,
        "required executable is unavailable; install Git, nginx and the application runtime before init"
    );
    Ok(())
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    fn last_good() -> DeploymentState {
        let sha = "a".repeat(40);
        DeploymentState {
            active_slot: Some("blue".into()),
            deployed_sha: Some(sha.clone()),
            blue_sha: Some(sha),
            phase: Phase::Complete,
            managed: Some(ManagedJournal::default()),
            ..DeploymentState::default()
        }
    }
    #[test]
    fn accepts_legacy_and_interrupted_candidate_without_changing_last_good() {
        let mut state = last_good();
        state.managed = None;
        validate_recovery(&state).unwrap();
        state.managed = Some(ManagedJournal {
            stage: "building".into(),
            candidate_slot: Some("green".into()),
            candidate_sha: Some("b".repeat(40)),
            ..ManagedJournal::default()
        });
        state.phase = Phase::Deploying;
        validate_recovery(&state).unwrap();
        assert_eq!(state.active_slot.as_deref(), Some("blue"));
        assert_eq!(state.deployed_sha, state.blue_sha);
    }
    #[test]
    fn rejects_unknown_stage_partial_candidate_and_active_candidate() {
        for change in 0..4 {
            let mut state = last_good();
            let journal = state.managed.as_mut().unwrap();
            match change {
                0 => journal.stage = "future_stage".into(),
                1 => {
                    journal.stage = "building".into();
                    journal.candidate_slot = Some("green".into());
                }
                2 => {
                    journal.stage = "building".into();
                    journal.candidate_slot = Some("blue".into());
                    journal.candidate_sha = Some("b".repeat(40));
                }
                _ => state.blue_sha = Some("b".repeat(40)),
            }
            assert!(validate_recovery(&state).is_err());
        }
    }
    #[test]
    fn drain_requires_distinct_cleanup_slot_and_committed_last_good() {
        let mut state = last_good();
        state.managed.as_mut().unwrap().stage = "draining".into();
        assert!(validate_recovery(&state).is_err());
        state.managed.as_mut().unwrap().cleanup_slot = Some("blue".into());
        assert!(validate_recovery(&state).is_err());
        state.managed.as_mut().unwrap().cleanup_slot = Some("green".into());
        validate_recovery(&state).unwrap();
    }
}
