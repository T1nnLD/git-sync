//! Read-only inspection and explicit retry bookkeeping for stopped managed agents.
use crate::{
    managed_bootstrap::validate_recovery,
    managed_config::ManagedConfig,
    managed_layout::{ManagedLayout, ownership_marker, read_private, reject_symlinks},
    managed_logging::{child_secrets, tail_file},
    runtime_state::{DeploymentState, ManagedJournal, Phase, RuntimeStore},
};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, OpenOptions},
    io,
    net::{SocketAddr, TcpListener},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

pub(crate) fn status(config_path: &Path) -> Result<String> {
    let layout = ManagedLayout::from_config_path(config_path)?;
    let mut report = status_layout(&layout)?;
    let unit = layout
        .config_dir
        .parent()
        .and_then(Path::parent)
        .context("managed config root")?
        .join("systemd/user")
        .join(format!("git-sync-{}.service", layout.project_id));
    if fs::symlink_metadata(&unit).is_ok() {
        let service = crate::managed_service::action(
            config_path,
            crate::managed_service::ServiceAction::Status,
        );
        match service {
            Ok(properties) => report.push_str(&format!("\nService:\n{properties}")),
            Err(error) => report.push_str(&format!(
                "\nService status unavailable: {}",
                clean(&format!("{error:#}"))
            )),
        }
    }
    Ok(report)
}
fn status_layout(layout: &ManagedLayout) -> Result<String> {
    let running = lock_held(&layout.state_dir.join("instance.lock"))?;
    let state_path = layout.state_dir.join("state.yaml");
    let state = match fs::symlink_metadata(&state_path) {
        Ok(_) => read_state(&state_path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => DeploymentState::default(),
        Err(error) => return Err(error).context("inspect managed deployment state"),
    };
    validate_recovery(&state)?;
    Ok(format!(
        "Project: {}\nAgent: {}\nActive slot: {}\nDeployed SHA: {}\nPhase: {:?}\nJournal: {}\nLast error: {}",
        layout.project_id,
        if running {
            "running (lock held)"
        } else {
            "stopped (lock free)"
        },
        state.active_slot.as_deref().unwrap_or("none"),
        state.deployed_sha.as_deref().unwrap_or("none"),
        state.phase,
        state
            .managed
            .as_ref()
            .map(|journal| journal.stage.as_str())
            .unwrap_or("none"),
        clean(state.last_error.as_deref().unwrap_or("none"))
    ))
}
fn clean(text: &str) -> String {
    crate::logging::sanitize(text, &child_secrets(&[], &[], &[]))
}
fn read_state(path: &Path) -> Result<DeploymentState> {
    let text = read_private(path).context("read managed deployment state")?;
    let value: serde_yaml::Value =
        serde_yaml::from_str(&text).context("corrupt managed deployment state")?;
    ensure!(
        value.is_mapping(),
        "managed deployment state must be a mapping"
    );
    serde_yaml::from_value(value).context("invalid managed deployment state")
}
fn lock_held(path: &Path) -> Result<bool> {
    reject_symlinks(path)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("inspect managed instance lock"),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.nlink() == 1
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0,
        "managed lock must be private, owned and regular"
    );
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // No contents, permissions or timestamps are modified by this probe.
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        Ok(true)
    } else {
        Err(error).context("inspect managed instance lock ownership")
    }
}

pub(crate) fn logs(config_path: &Path, label: &str, lines: usize) -> Result<String> {
    validate_label(label)?;
    logs_layout(&ManagedLayout::from_config_path(config_path)?, label, lines)
}
fn validate_label(label: &str) -> Result<()> {
    ensure!(
        ["agent", "blue", "green", "proxy", "build"].contains(&label),
        "log stream must be agent, blue, green, proxy or build"
    );
    Ok(())
}
fn logs_layout(layout: &ManagedLayout, label: &str, lines: usize) -> Result<String> {
    validate_label(label)?;
    let text = tail_file(
        &layout.state_dir.join("logs").join(format!("{label}.log")),
        64 * 1024,
    )?;
    let bounded: Vec<_> = text.lines().collect();
    let start = bounded.len().saturating_sub(lines.clamp(1, 1000));
    Ok(bounded[start..].join("\n"))
}

pub(crate) fn recover(config_path: &Path, retry_failed: bool) -> Result<String> {
    ensure!(
        retry_failed,
        "recovery requires explicit --retry-failed; inspect status and logs first"
    );
    recover_layout(&ManagedLayout::from_config_path(config_path)?)
}
fn recover_layout(layout: &ManagedLayout) -> Result<String> {
    let marker = ownership_marker(&layout.source_config);
    for directory in [
        &layout.config_dir,
        &layout.data_dir,
        &layout.state_dir,
        &layout.runtime_dir,
    ] {
        ensure!(
            read_private(&directory.join("ownership"))? == marker,
            "managed ownership/provenance mismatch"
        );
    }
    // Acquire before loading state so the journal cannot change during recovery.
    let store = RuntimeStore::open(&layout.state_dir)?;
    let mut state = read_state(&layout.state_dir.join("state.yaml"))?;
    validate_recovery(&state)?;
    ensure!(
        state.phase != Phase::NeedsRecovery
            && state
                .managed
                .as_ref()
                .is_none_or(|journal| journal.cleanup_slot.is_none()),
        "ambiguous rollback or pending cleanup; restart normally to finish cleanup before retry recovery"
    );
    let config = ManagedConfig::parse(&read_private(&layout.managed_config)?)?;
    let address: SocketAddr = config
        .http
        .listen
        .parse()
        .context("parse managed listen address")?;
    let _listener = TcpListener::bind(address).context(
        "managed listen address is unavailable; stop the remaining proxy before recovery",
    )?;
    state.managed = Some(ManagedJournal::default());
    state.phase = if state.active_slot.is_some() {
        Phase::Complete
    } else {
        Phase::Idle
    };
    state.target_sha = state.deployed_sha.clone();
    state.attempts = 0;
    state.next_retry_unix_ms = 0;
    state.last_error = None;
    state.switched = false;
    validate_recovery(&state)?;
    store.save(&state)?;
    Ok("Cleared failed/interrupted retry intent; last-good release and all project files preserved. Start the agent to retry.".into())
}
