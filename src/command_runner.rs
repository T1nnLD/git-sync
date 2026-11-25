//! Bounded, synchronous Unix command execution. All commands own a process group.
use anyhow::{Context, Result, bail};
use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    io::{self, Read},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

const TAIL_LIMIT: usize = 64 * 1024;
static CANCELLED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_: libc::c_int) {
    request_cancellation();
}

pub(crate) fn request_cancellation() {
    CANCELLED.store(true, Ordering::Relaxed);
}

pub(crate) fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::Relaxed)
}

/// Install once, before launching commands. The handler only sets an atomic flag.
pub(crate) fn install_signal_handlers() -> Result<()> {
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handle_signal as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error()).context("install signal handler");
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct CommandOutput {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) status_code: Option<i32>,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
    pub(crate) stdout_valid_utf8: bool,
}

struct OwnedGroup(Child);
impl OwnedGroup {
    fn signal(&self, signal: libc::c_int) {
        // The child is placed in its own process group before exec.
        unsafe {
            libc::killpg(self.0.id() as libc::pid_t, signal);
        }
    }
}
impl Drop for OwnedGroup {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
        let _ = self.0.wait();
    }
}

fn nonblocking(pipe: &impl AsRawFd) -> Result<()> {
    let fd = pipe.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error()).context("configure command output pipe");
        }
    }
    Ok(())
}

fn drain(
    pipe: &mut impl Read,
    tail: &mut VecDeque<u8>,
    eof: &mut bool,
    truncated: &mut bool,
    limit: usize,
) -> Result<()> {
    let mut buffer = [0u8; 8192];
    // Bound each turn so an endlessly writing stream cannot prevent timeout checks.
    for _ in 0..32 {
        match pipe.read(&mut buffer) {
            Ok(0) => {
                *eof = true;
                break;
            }
            Ok(n) => {
                if n >= limit {
                    *truncated |= !tail.is_empty() || n > limit;
                    tail.clear();
                    tail.extend(&buffer[n - limit..n]);
                } else {
                    let excess = (tail.len() + n).saturating_sub(limit);
                    *truncated |= excess > 0;
                    tail.drain(..excess);
                    tail.extend(&buffer[..n]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("read command output"),
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn run(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
) -> Result<CommandOutput> {
    run_with_env(program, args, cwd, timeout, &[])
}

pub(crate) fn run_with_env(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
    env: &[(OsString, OsString)],
) -> Result<CommandOutput> {
    run_inner(program, args, cwd, timeout, (env, &[]), true, TAIL_LIMIT)
}

pub(crate) fn run_status(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
) -> Result<CommandOutput> {
    run_status_with_limit(program, args, cwd, timeout, TAIL_LIMIT)
}

pub(crate) fn run_with_limit(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
    limit: usize,
) -> Result<CommandOutput> {
    run_inner(program, args, cwd, timeout, (&[], &[]), true, limit)
}

pub(crate) fn run_status_with_limit(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
    limit: usize,
) -> Result<CommandOutput> {
    run_inner(program, args, cwd, timeout, (&[], &[]), false, limit)
}

pub(crate) fn run_with_env_removed(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
    env: &[(OsString, OsString)],
    remove_env: &[OsString],
) -> Result<CommandOutput> {
    run_inner(
        program,
        args,
        cwd,
        timeout,
        (env, remove_env),
        true,
        TAIL_LIMIT,
    )
}

fn run_inner(
    program: &OsStr,
    args: &[OsString],
    cwd: &Path,
    timeout: Duration,
    environment: (&[(OsString, OsString)], &[OsString]),
    checked: bool,
    limit: usize,
) -> Result<CommandOutput> {
    if limit == 0 {
        bail!("command output limit must be positive");
    }
    if is_cancelled() {
        bail!("command cancelled before start");
    }
    if timeout.is_zero() {
        bail!("command timeout must be positive");
    }
    let (env, remove_env) = environment;
    let started = Instant::now();
    let mut command = Command::new(program);
    for key in remove_env {
        command.env_remove(key);
    }
    let child = command
        .args(args)
        .envs(env.iter().map(|(key, value)| (key, value)))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("failed to start command")?;
    let mut group = OwnedGroup(child);
    let mut stdout = group.0.stdout.take().expect("piped stdout");
    let mut stderr = group.0.stderr.take().expect("piped stderr");
    nonblocking(&stdout)?;
    nonblocking(&stderr)?;
    let (mut out, mut err) = (VecDeque::new(), VecDeque::new());
    let (mut out_eof, mut err_eof) = (false, false);
    let (mut stdout_truncated, mut stderr_truncated) = (false, false);
    let mut status = None;
    let mut stopped: Option<(&str, Instant)> = None;
    loop {
        drain(
            &mut stdout,
            &mut out,
            &mut out_eof,
            &mut stdout_truncated,
            limit,
        )?;
        drain(
            &mut stderr,
            &mut err,
            &mut err_eof,
            &mut stderr_truncated,
            limit,
        )?;
        if status.is_none() {
            status = group.0.try_wait().context("wait for command")?;
        }
        if stopped.is_none() && (is_cancelled() || started.elapsed() >= timeout) {
            stopped = Some((
                if is_cancelled() {
                    "cancelled"
                } else {
                    "timed out"
                },
                Instant::now(),
            ));
            group.signal(libc::SIGTERM);
        }
        if let Some((_, stop_time)) = stopped
            && stop_time.elapsed() >= Duration::from_millis(150)
        {
            group.signal(libc::SIGKILL);
            if status.is_none() {
                status = Some(group.0.wait().context("reap stopped command")?);
            }
            // An escaped descendant must not keep this call blocked via inherited pipes.
            drain(
                &mut stdout,
                &mut out,
                &mut out_eof,
                &mut stdout_truncated,
                limit,
            )?;
            drain(
                &mut stderr,
                &mut err,
                &mut err_eof,
                &mut stderr_truncated,
                limit,
            )?;
            break;
        }
        if status.is_some() && out_eof && err_eof {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let status = status.expect("child status collected");
    let out: Vec<u8> = out.into_iter().collect();
    let output = CommandOutput {
        stdout_valid_utf8: std::str::from_utf8(&out).is_ok(),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err.into_iter().collect::<Vec<_>>()).into_owned(),
        status_code: status.code(),
        stdout_truncated,
        stderr_truncated,
    };
    if let Some((reason, _)) = stopped {
        bail!(
            "command {reason} after {:?}; {status}; stdout tail{}: {}; stderr tail{}: {}",
            started.elapsed(),
            if output.stdout_truncated {
                " (truncated)"
            } else {
                ""
            },
            output.stdout,
            if output.stderr_truncated {
                " (truncated)"
            } else {
                ""
            },
            output.stderr
        );
    }
    if checked && !status.success() {
        bail!(
            "command failed with {status}; stdout tail{}: {}; stderr tail{}: {}",
            if output.stdout_truncated {
                " (truncated)"
            } else {
                ""
            },
            output.stdout,
            if output.stderr_truncated {
                " (truncated)"
            } else {
                ""
            },
            output.stderr
        );
    }
    Ok(output)
}

/// Reject unquoted shell background operators. Quoted strings and escaped ampersands
/// remain legal; this is a guardrail for trusted shell configuration, not a sandbox.
fn reject_background(command: &str) -> Result<()> {
    let chars: Vec<char> = command.chars().collect();
    let mut quote = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && quote != Some('\'') {
            i += 2;
            continue;
        }
        if c == '\'' || c == '"' {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() {
                quote = Some(c);
            }
        }
        if quote.is_none() && c == '&' {
            if chars.get(i + 1) == Some(&'&') {
                i += 2;
                continue;
            }
            if chars.get(i + 1) != Some(&'>') && (i == 0 || chars[i - 1] != '>') {
                bail!(
                    "background shell commands are unsupported; use a supervisor service command"
                );
            }
        }
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn shell(command: &str, cwd: &Path, timeout: Duration) -> Result<CommandOutput> {
    shell_with_env(command, cwd, timeout, &[])
}

pub(crate) fn shell_with_env(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    env: &[(OsString, OsString)],
) -> Result<CommandOutput> {
    reject_background(command)?;
    run_with_env(
        OsStr::new("bash"),
        &["-o".into(), "pipefail".into(), "-c".into(), command.into()],
        cwd,
        timeout,
        env,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn execute(command: &str) -> Result<CommandOutput> {
        shell(command, &std::env::temp_dir(), Duration::from_secs(3))
    }
    #[test]
    fn environment_is_per_child() {
        let output = shell_with_env(
            "printf '%s' \"$SLOT\"",
            &std::env::temp_dir(),
            Duration::from_secs(1),
            &[("SLOT".into(), "green value".into())],
        )
        .unwrap();
        assert_eq!(output.stdout, "green value");
    }
    #[test]
    fn success() {
        let output = execute("printf hello; printf diagnostic >&2").unwrap();
        assert_eq!(output.stdout, "hello");
        assert_eq!(output.stderr, "diagnostic");
    }
    #[test]
    fn exit_status_is_preserved() {
        let error = execute("printf failed >&2; exit 23")
            .unwrap_err()
            .to_string();
        assert!(error.contains("23") && error.contains("failed"), "{error}");
    }
    #[test]
    fn status_returns_nonzero() {
        let result = run_status(
            OsStr::new("bash"),
            &["-c".into(), "exit 1".into()],
            &std::env::temp_dir(),
            Duration::from_secs(1),
        )
        .unwrap();
        assert_eq!(result.status_code, Some(1));
        assert!(!result.stdout_truncated && !result.stderr_truncated);
        assert!(result.stdout_valid_utf8);
    }
    #[test]
    fn custom_limit_and_whitespace_preservation() {
        let result = run_with_limit(
            OsStr::new("bash"),
            &["-c".into(), "printf 'abcd \n\n'".into()],
            &std::env::temp_dir(),
            Duration::from_secs(1),
            3,
        )
        .unwrap();
        assert_eq!(result.stdout, " \n\n");
        assert!(result.stdout_truncated);
        let result = execute(r"printf 'file \n\0'").unwrap();
        assert_eq!(result.stdout.as_bytes(), b"file \n\0");
    }
    #[test]
    fn pipeline_failure() {
        assert!(execute("false | cat").is_err());
    }
    #[test]
    fn background_rejected() {
        for command in ["exit 23 &", "sleep 1 & wait", "sleep 1 & # comment"] {
            assert!(
                execute(command)
                    .unwrap_err()
                    .to_string()
                    .contains("supervisor")
            );
        }
        assert_eq!(execute("printf '&' && true").unwrap().stdout, "&");
    }
    #[test]
    fn bounded_both_streams() {
        let output = execute("for ((i=0;i<20000;i++)); do printf 0123456789; printf abcdefghij >&2; done; printf END; printf FIN >&2").unwrap();
        assert_eq!(output.stdout.len(), TAIL_LIMIT);
        assert_eq!(output.stderr.len(), TAIL_LIMIT);
        assert!(output.stdout_truncated && output.stderr_truncated);
        assert!(output.stdout.ends_with("END") && output.stderr.ends_with("FIN"));
    }
    #[test]
    fn timeout_kills_descendants() {
        // The child ignores TERM and would write a marker unless the group is killed.
        let directory = std::env::temp_dir().join(format!(
            "git-sync-runner-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let start = Instant::now();
        let error = run(
            OsStr::new("bash"),
            &[
                "-c".into(),
                "(trap '' TERM; sleep 0.5; printf orphan > marker) & wait".into(),
            ],
            &directory,
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(2));
        thread::sleep(Duration::from_millis(550));
        assert!(
            !directory.join("marker").exists(),
            "descendant survived timeout"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
