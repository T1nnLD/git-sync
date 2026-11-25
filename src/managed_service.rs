//! Project-scoped user systemd lifecycle. Never touches global nginx or system units.
use crate::{
    command_runner,
    managed_config::ManagedConfig,
    managed_layout::{ManagedLayout, ownership_marker, read_private, reject_symlinks},
    managed_provision,
};
use anyhow::{Context, Result, bail};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy)]
pub(crate) enum ServiceAction {
    Status,
    Start,
    Stop,
    Restart,
    Remove,
}

fn run(program: &str, args: &[OsString]) -> Result<String> {
    run_timeout(program, args, Duration::from_secs(30))
}
fn run_timeout(program: &str, args: &[OsString], timeout: Duration) -> Result<String> {
    let out = command_runner::run_with_env(OsStr::new(program), args, Path::new("/"), timeout, &[])
        .map_err(|_| {
            anyhow::anyhow!(
                "{program} operation failed; check the user systemd manager and session"
            )
        })?;
    if out.stdout_truncated || !out.stdout_valid_utf8 {
        bail!("invalid {program} response");
    }
    Ok(out.stdout)
}
fn systemctl(args: &[&str]) -> Result<String> {
    systemctl_timeout(args, Duration::from_secs(30))
}
fn systemctl_timeout(args: &[&str], timeout: Duration) -> Result<String> {
    let mut argv = vec![OsString::from("--user"), OsString::from("--no-pager")];
    argv.extend(args.iter().map(OsString::from));
    run_timeout("systemctl", &argv, timeout)
}
fn available(linger: bool) -> Result<()> {
    // Query a harmless fixed property, never dump the manager environment.
    systemctl(&["show", "--property=Version", "--value"])
        .context("user systemd is unavailable; log in with a systemd user session")?;
    if linger {
        let uid = unsafe { libc::geteuid() }.to_string();
        let value = run(
            "loginctl",
            &[
                "show-user".into(),
                uid.clone().into(),
                "--property=Linger".into(),
                "--value".into(),
            ],
        )
        .with_context(|| {
            format!("cannot verify persistent user service; run: loginctl enable-linger {uid}")
        })?;
        if value.trim() != "yes" {
            bail!("persistent user service requires lingering; run: loginctl enable-linger {uid}");
        }
    }
    Ok(())
}
fn unit_name(layout: &ManagedLayout) -> String {
    format!("git-sync-{}.service", layout.project_id)
}
fn unit_path(layout: &ManagedLayout) -> Result<PathBuf> {
    let root = layout
        .config_dir
        .parent()
        .and_then(Path::parent)
        .context("config root")?;
    let path = root.join("systemd/user").join(unit_name(layout));
    reject_symlinks(&path)?;
    Ok(path)
}
fn marker(layout: &ManagedLayout) -> String {
    format!("# git-sync-rs managed service v1 {}\n", layout.project_id)
}
fn owned(path: &Path, layout: &ManagedLayout) -> Result<String> {
    let text = read_private(path)?;
    if !text.starts_with(&marker(layout)) {
        bail!("refusing unrelated systemd unit");
    }
    Ok(text)
}
/// systemd syntax uses C escapes, percent specifiers, and (ExecStart only) dollars.
fn quote(value: &str, exec: bool) -> Result<String> {
    if value.chars().any(char::is_control) {
        bail!("service paths/environment cannot contain control characters");
    }
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            '$' if exec => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}
fn path_quote(path: &Path, exec: bool) -> Result<String> {
    quote(path.to_str().context("service paths must be UTF-8")?, exec)
}
fn render(layout: &ManagedLayout, executable: &Path, config: &ManagedConfig) -> Result<String> {
    if !executable.is_absolute() || executable.starts_with(&layout.data_dir) {
        bail!(
            "install the git-sync executable outside managed worktrees before enabling the service"
        );
    }
    let mut environment = String::new();
    // Do not persist arbitrary inherited variables or credentials.
    for name in [
        "HOME",
        "PATH",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
    ] {
        if let Some(value) = std::env::var_os(name).filter(|v| !v.is_empty()) {
            let value = value
                .to_str()
                .context("service environment must be UTF-8")?;
            if name == "PATH" && std::env::split_paths(value).any(|p| !p.is_absolute()) {
                bail!("service PATH entries must be absolute");
            }
            environment.push_str(&format!(
                "Environment={}\n",
                quote(&format!("{name}={value}"), false)?
            ));
        }
    }
    Ok(format!(
        "{}[Unit]\nDescription=git-sync managed project {}\nStartLimitIntervalSec=60\nStartLimitBurst=5\n\n[Service]\nType=exec\nExecStart={} init --foreground -c {}\nWorkingDirectory={}\n{}UMask=0077\nKillMode=control-group\nSendSIGKILL=yes\nTimeoutStopSec={}\nRestart=on-failure\nRestartSec=5\nStandardOutput=null\nStandardError=journal\n\n[Install]\nWantedBy=default.target\n",
        marker(layout),
        layout.project_id,
        path_quote(executable, true)?,
        path_quote(&layout.managed_config, true)?,
        path_quote(&layout.data_dir, false)?,
        environment,
        stop_seconds(config)
    ))
}

fn stop_seconds(config: &ManagedConfig) -> u64 {
    3 * config.timeouts.shutdown_secs + config.drain_secs + 5
}
fn installed_config(layout: &ManagedLayout) -> Result<ManagedConfig> {
    if read_private(&layout.config_dir.join("ownership"))?
        != ownership_marker(&layout.source_config)
    {
        bail!("managed config provenance mismatch");
    }
    ManagedConfig::parse(&read_private(&layout.managed_config)?)
}

fn publish_unit(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temporary = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::hard_link(&temporary, path)?;
        fs::remove_file(&temporary)?;
        fs::File::open(path.parent().context("unit directory")?)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn init(config_path: &Path, config: &ManagedConfig) -> Result<String> {
    config.validate()?;
    let layout = ManagedLayout::from_config_path(config_path)?;
    let path = unit_path(&layout)?;
    let executable = fs::canonicalize(std::env::current_exe()?)?;
    let effective = if layout.managed_config.exists() {
        installed_config(&layout)?
    } else {
        config.clone()
    };
    let text = render(&layout, &executable, &effective)?;
    crate::managed_bootstrap::check_dependencies(&effective)?;
    // All availability and ownership checks precede repository/config mutation.
    available(true)?;
    if path.exists() && owned(&path, &layout)? != text {
        bail!(
            "owned service differs; remove the service before changing its installation settings (project data is preserved)"
        );
    }
    if !path.exists() {
        let prepared = managed_provision::prepare(config_path, &effective)?;
        // Release the runtime lock before the foreground service acquires it.
        drop(prepared);
    }
    if !path.exists() {
        let parent = path.parent().context("unit directory")?;
        reject_symlinks(parent)?;
        fs::create_dir_all(parent)?;
        let meta = fs::metadata(parent)?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            bail!("systemd user unit directory must be owned and not writable by others");
        }
        publish_unit(&path, text.as_bytes())?;
    }
    systemctl(&["daemon-reload"])?;
    let name = unit_name(&layout);
    systemctl(&["enable", "--now", "--", &name])?;
    Ok(name)
}

pub(crate) fn action(config_path: &Path, action: ServiceAction) -> Result<String> {
    let layout = ManagedLayout::from_config_path(config_path)?;
    let path = unit_path(&layout)?;
    owned(&path, &layout)?;
    available(false)?;
    let name = unit_name(&layout);
    let timeout = Duration::from_secs(stop_seconds(&installed_config(&layout)?) + 30);
    match action {
        ServiceAction::Status => systemctl(&[
            "show",
            "--property=Id,LoadState,ActiveState,SubState,UnitFileState,MainPID,ExecMainCode,ExecMainStatus,NRestarts,Result",
            "--",
            &name,
        ]),
        ServiceAction::Start => systemctl(&["start", "--", &name]),
        ServiceAction::Stop => systemctl_timeout(&["stop", "--", &name], timeout),
        ServiceAction::Restart => systemctl_timeout(&["restart", "--", &name], timeout),
        ServiceAction::Remove => {
            systemctl_timeout(&["disable", "--now", "--", &name], timeout)?;
            owned(&path, &layout)?;
            fs::remove_file(&path)?;
            systemctl(&["daemon-reload"])?;
            Ok(format!("Removed {name}; project data preserved"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn systemd_quoting_is_literal() {
        assert_eq!(
            quote("/a b/%/$/\\/\"", true).unwrap(),
            "\"/a b/%%/$$/\\\\/\\\"\""
        );
        assert_eq!(quote("PATH=/a$b:%x", false).unwrap(), "\"PATH=/a$b:%%x\"");
        for text in ["bad\nline", "bad\r", "bad\0", "bad\t"] {
            assert!(quote(text, true).is_err());
        }
    }
    #[test]
    fn unit_publication_never_replaces_existing_file() {
        let dir = std::env::temp_dir().join(format!("managed-unit-publish-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.service");
        publish_unit(&path, b"unrelated").unwrap();
        assert!(publish_unit(&path, b"replacement").is_err());
        assert_eq!(read_private(&path).unwrap(), "unrelated");
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn generated_unit_has_bounded_group_cleanup_and_owned_identity() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("managed-unit-render-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let source = root.join("original.yaml");
        fs::write(&source, "fixture").unwrap();
        let layout = ManagedLayout::with_environment(&source, |key| {
            (key == "HOME").then(|| root.as_os_str().to_owned())
        })
        .unwrap();
        let config = ManagedConfig::parse("version: 2\nrepository:\n  url: /tmp/source\n  branch: main\napp:\n  command: [node, server.js]\n  healthcheck: /health\nhttp:\n  listen: 127.0.0.1:8080\n").unwrap();
        let text = render(
            &layout,
            Path::new("/usr/local/bin/git-sync fixture%$"),
            &config,
        )
        .unwrap();
        for expected in [
            "Type=exec",
            "KillMode=control-group",
            "SendSIGKILL=yes",
            "TimeoutStopSec=45",
            "UMask=0077",
            "Restart=on-failure",
            "StartLimitBurst=5",
            "init --foreground -c",
            "fixture%%$$",
        ] {
            assert!(text.contains(expected), "{expected}");
        }
        assert!(render(&layout, &layout.blue.join("binary"), &config).is_err());
        let path = root.join("unit.service");
        publish_unit(&path, text.as_bytes()).unwrap();
        assert_eq!(owned(&path, &layout).unwrap(), text);
        fs::write(&path, "[Service]\nExecStart=/bin/true\n").unwrap();
        assert!(owned(&path, &layout).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
