//! Linux foreground process ownership. The unreaped leader reserves its group ID
//! until cleanup is complete. Descendants that escape the group require a cgroup
//! supervisor; neither those nor supervisor SIGKILL are handled by this module.
use crate::managed_logging::{LogLines, ManagedLogSink, child_secrets};
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashSet, VecDeque},
    ffi::OsString,
    io::{self, Read},
    net::SocketAddr,
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const TAIL_LIMIT: usize = 64 * 1024;

#[derive(Default)]
struct Tail {
    bytes: VecDeque<u8>,
    truncated: bool,
}

#[derive(Debug)]
pub(crate) struct OutputTail {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) stdout_truncated: bool,
    pub(crate) stderr_truncated: bool,
}

pub(crate) struct ManagedChild {
    child: Child,
    log: Option<ManagedLogSink>,
    secrets: Vec<String>,
    status: Option<ExitStatus>,
    shutdown_timeout: Duration,
    stdout: Arc<Mutex<Tail>>,
    stderr: Arc<Mutex<Tail>>,
    cancel_readers: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
}

impl ManagedChild {
    #[cfg(test)]
    pub(crate) fn spawn(
        argv: &[String],
        cwd: &Path,
        env: &[(OsString, OsString)],
        shutdown_timeout: Duration,
    ) -> Result<Self> {
        Self::spawn_logged(argv, cwd, env, shutdown_timeout, None)
    }

    pub(crate) fn spawn_logged(
        argv: &[String],
        cwd: &Path,
        env: &[(OsString, OsString)],
        shutdown_timeout: Duration,
        log: Option<ManagedLogSink>,
    ) -> Result<Self> {
        let secrets = match &log {
            Some(log) => log.child_secrets(argv, env),
            None => child_secrets(argv, env, &[]),
        };
        let Some(program) = argv.first() else {
            bail!("managed command argv is empty")
        };
        if shutdown_timeout.is_zero() {
            bail!("managed shutdown timeout must be positive")
        }
        let child = Command::new(program)
            .args(&argv[1..])
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .context("start managed process")?;
        // Construct the owner immediately: any subsequent failure invokes cleanup.
        let mut owner = Self {
            child,
            log,
            secrets,
            status: None,
            shutdown_timeout,
            stdout: Arc::new(Mutex::new(Tail::default())),
            stderr: Arc::new(Mutex::new(Tail::default())),
            cancel_readers: Arc::new(AtomicBool::new(false)),
            readers: Vec::new(),
        };
        let stdout = owner.child.stdout.take().expect("piped stdout");
        let stderr = owner.child.stderr.take().expect("piped stderr");
        owner.readers.push(reader(
            stdout,
            owner.stdout.clone(),
            owner.cancel_readers.clone(),
            owner.log.clone().map(|sink| LogLines::new(sink, "stdout")),
        )?);
        owner.readers.push(reader(
            stderr,
            owner.stderr.clone(),
            owner.cancel_readers.clone(),
            owner.log.clone().map(|sink| LogLines::new(sink, "stderr")),
        )?);
        Ok(owner)
    }

    // WNOWAIT is essential: try_wait would release the PID before group cleanup.
    fn exited(&self) -> Result<bool> {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result == 0 {
                return Ok(unsafe { info.si_pid() } != 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error).context("inspect managed process");
            }
        }
    }

    fn signal(&self, signal: i32) -> Result<()> {
        // Never called after wait(): the group ID cannot have been reused yet.
        if self.status.is_some() {
            return Ok(());
        }
        if unsafe { libc::killpg(self.child.id() as libc::pid_t, signal) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(error).context("signal managed process group")
        }
    }

    pub(crate) fn poll(&mut self) -> Result<Option<ExitStatus>> {
        if self.status.is_none() && self.exited()? {
            self.stop()?;
        }
        if let Some(log) = &self.log {
            log.check()?;
        }
        Ok(self.status)
    }

    pub(crate) fn signal_reload(&mut self) -> Result<()> {
        if self.poll()?.is_some() {
            bail!("cannot reload exited managed process")
        }
        // nginx reload belongs to its master, not the worker process group.
        // poll leaves a running or zombie leader unreaped, reserving its PID.
        if unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGHUP) } != 0 {
            return Err(io::Error::last_os_error()).context("reload managed master");
        }
        Ok(())
    }

    /// Snapshot ownership check for readiness, not a permanent guarantee about
    /// subsequent requests. Inspect socket inodes, not the shared network namespace
    /// exposed by /proc/PID/net/tcp. Requires readable Linux procfs.
    pub(crate) fn owns_listener(&mut self, address: SocketAddr) -> Result<bool> {
        let SocketAddr::V4(address) = address else {
            bail!("listener ownership requires IPv4 loopback")
        };
        if !address.ip().is_loopback() {
            bail!("listener ownership requires IPv4 loopback")
        }
        if self.poll()?.is_some() {
            return Ok(false);
        }
        let expected_ip = u32::from_ne_bytes(address.ip().octets());
        let mut inodes = HashSet::new();
        for line in std::fs::read_to_string("/proc/net/tcp")
            .context("read TCP listener table")?
            .lines()
            .skip(1)
        {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() < 10 {
                bail!("malformed procfs TCP table")
            }
            if fields[3] != "0A" {
                continue;
            }
            let (ip, port) = fields[1]
                .split_once(':')
                .context("malformed TCP local address")?;
            let ip = u32::from_str_radix(ip, 16).context("parse TCP local address")?;
            let port = u16::from_str_radix(port, 16).context("parse TCP port")?;
            if port == address.port() && (ip == expected_ip || ip == 0) {
                inodes.insert(format!("socket:[{}]", fields[9]));
            }
        }
        if inodes.is_empty() {
            return Ok(false);
        }
        let group = self.child.id();
        let mut matched = false;
        for entry in
            std::fs::read_dir("/proc").context("enumerate processes for listener ownership")?
        {
            let entry = entry?;
            if entry.file_name().to_string_lossy().parse::<u32>().is_err() {
                continue;
            }
            let path = entry.path();
            if process_group(&path)? != Some(group) {
                continue;
            }
            let fds = match std::fs::read_dir(path.join("fd")) {
                Ok(fds) => fds,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).context("enumerate managed process descriptors"),
            };
            let mut process_matched = false;
            for fd in fds {
                let target = match std::fs::read_link(fd?.path()) {
                    Ok(target) => target,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e).context("inspect managed process descriptor"),
                };
                process_matched |= inodes.contains(target.to_string_lossy().as_ref());
            }
            // Recheck membership after reading descriptors to reject a process
            // which exited or moved groups during the snapshot.
            matched |= process_matched && process_group(&path)? == Some(group);
        }
        if self.exited()? {
            return Ok(false);
        }
        Ok(matched)
    }

    pub(crate) fn stop(&mut self) -> Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        let term = self.signal(libc::SIGTERM);
        // Keep the leader waitable throughout the grace period, including when
        // it has exited already: its descendants may still need escalation.
        let started = Instant::now();
        while started.elapsed() < self.shutdown_timeout {
            thread::sleep(
                (self.shutdown_timeout - started.elapsed().min(self.shutdown_timeout))
                    .min(Duration::from_millis(20)),
            );
        }
        self.signal(libc::SIGKILL)?;
        self.status = Some(self.child.wait().context("reap managed process")?);
        self.finish_readers();
        term
    }

    fn finish_readers(&mut self) {
        self.cancel_readers.store(true, Ordering::Release);
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }

    pub(crate) fn output_tail(&self) -> OutputTail {
        let out = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
        let err = self.stderr.lock().unwrap_or_else(|e| e.into_inner());
        OutputTail {
            stdout: sanitize_tail(&out, &self.secrets),
            stderr: sanitize_tail(&err, &self.secrets),
            stdout_truncated: out.truncated,
            stderr_truncated: err.truncated,
        }
    }
}

fn sanitize_tail(tail: &Tail, secrets: &[String]) -> String {
    let bytes: Vec<_> = tail.bytes.iter().copied().collect();
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    // Replace raw multiline secrets before preserving the line structure.
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret, "[REDACTED]");
        if tail.truncated {
            // The ring boundary may cut through the first secret in the tail.
            for (index, _) in secret.char_indices().skip(1) {
                if text.starts_with(&secret[index..]) {
                    text.replace_range(..secret.len() - index, "[REDACTED]");
                    break;
                }
            }
        }
    }
    text.split('\n')
        .map(|line| crate::logging::sanitize(line, secrets))
        .collect::<Vec<_>>()
        .join("\n")
}

fn process_group(path: &Path) -> Result<Option<u32>> {
    let stat = match std::fs::read_to_string(path.join("stat")) {
        Ok(stat) => stat,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("read process group membership"),
    };
    // comm can itself contain spaces and parentheses.
    let fields = stat.rsplit_once(')').context("malformed process stat")?.1;
    let group = fields
        .split_whitespace()
        .nth(2)
        .context("missing process group")?
        .parse()
        .context("parse process group")?;
    Ok(Some(group))
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if self.status.is_none() {
            // Drop is immediate and unconditional even if graceful stop failed.
            let _ = self.signal(libc::SIGKILL);
            if let Ok(status) = self.child.wait() {
                self.status = Some(status);
            }
        }
        self.finish_readers();
    }
}

fn reader(
    mut pipe: impl Read + AsRawFd + Send + 'static,
    tail: Arc<Mutex<Tail>>,
    cancel: Arc<AtomicBool>,
    mut log: Option<LogLines>,
) -> Result<JoinHandle<()>> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error()).context("configure managed output pipe");
    }
    thread::Builder::new()
        .name("managed-output".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            let mut buffer = [0u8; 8192];
            loop {
                // Bound draining even if an escaped descendant writes forever.
                for _ in 0..32 {
                    match pipe.read(&mut buffer) {
                        Ok(0) => return,
                        Ok(n) => {
                            if let Some(log) = &mut log {
                                log.push(&buffer[..n]);
                            }
                            let mut tail = tail.lock().unwrap_or_else(|e| e.into_inner());
                            let excess = (tail.bytes.len() + n).saturating_sub(TAIL_LIMIT);
                            tail.truncated |= excess != 0;
                            tail.bytes.drain(..excess);
                            tail.bytes.extend(&buffer[..n]);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => return,
                    }
                }
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let mut descriptor = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe {
                    libc::poll(&mut descriptor, 1, 100);
                }
            }
        })
        .context("start managed output reader")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "subprocess fixture"]
    fn listener_helper() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        println!("LISTENER={}", listener.local_addr().unwrap());
        std::io::stdout().flush().unwrap();
        thread::sleep(Duration::from_secs(30));
        drop(listener);
    }

    #[test]
    fn listener_ownership_rejects_other_process_and_accepts_child() {
        let helper_name = format!(
            "{}::listener_helper",
            module_path!().split_once("::").unwrap().1
        );
        let executable = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut child = ManagedChild::spawn(
            &[
                executable,
                "--ignored".into(),
                "--exact".into(),
                helper_name,
                "--nocapture".into(),
            ],
            &std::env::temp_dir(),
            &[],
            Duration::from_millis(20),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let address = loop {
            let output = child.output_tail().stdout;
            if let Some(address) = output
                .lines()
                .find_map(|line| line.strip_prefix("LISTENER="))
            {
                break address.parse::<SocketAddr>().unwrap();
            }
            assert!(Instant::now() < deadline, "{output}");
            thread::sleep(Duration::from_millis(10));
        };
        assert!(child.owns_listener(address).unwrap());
        let foreign = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(!child.owns_listener(foreign.local_addr().unwrap()).unwrap());
        child.stop().unwrap();
        assert!(!child.owns_listener(address).unwrap());
    }
    fn spawn(script: &str) -> ManagedChild {
        ManagedChild::spawn(
            &["bash".into(), "-c".into(), script.into()],
            &std::env::temp_dir(),
            &[],
            Duration::from_millis(60),
        )
        .unwrap()
    }
    fn wait(child: &mut ManagedChild) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.poll().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }
    #[test]
    fn logged_output_keeps_bounded_tails_and_redacts_fragmented_secret() {
        let temp = super::super::managed_logging::tests::Temp::new();
        let logs = crate::managed_logging::ManagedLogs::open(
            &temp.0,
            &crate::config::LoggingConfig {
                max_bytes: 256,
                ..Default::default()
            },
        )
        .unwrap();
        let mut child = ManagedChild::spawn_logged(
            &["bash".into(), "-c".into(), "printf top-; sleep 0.02; printf 'secret\\n'; for ((i=0;i<5000;i++)); do printf 'some log record\\n'; done; for ((i=0;i<20000;i++)); do printf abcdefghij >&2; done; printf END >&2".into()],
            &temp.0, &[("APP_SECRET".into(), "top-secret".into())], Duration::from_millis(10), Some(logs.sink("blue").unwrap()),
        ).unwrap();
        assert!(wait(&mut child).success());
        let tail = child.output_tail();
        assert!(tail.stderr_truncated);
        assert!(tail.stderr.ends_with("END"));
        assert!(!tail.stdout.contains("top-secret"));
        for entry in std::fs::read_dir(temp.0.join("logs")).unwrap() {
            let entry = entry.unwrap();
            assert!(entry.metadata().unwrap().len() <= 256);
            assert!(
                !std::fs::read_to_string(entry.path())
                    .unwrap()
                    .contains("top-secret")
            );
        }
    }
    #[test]
    fn logged_output_failure_reaches_supervisor_poll() {
        let temp = super::super::managed_logging::tests::Temp::new();
        let logs = crate::managed_logging::ManagedLogs::open(
            &temp.0,
            &crate::config::LoggingConfig::default(),
        )
        .unwrap();
        std::fs::rename(temp.0.join("logs"), temp.0.join("saved")).unwrap();
        std::os::unix::fs::symlink("saved", temp.0.join("logs")).unwrap();
        let mut child = ManagedChild::spawn_logged(
            &[
                "bash".into(),
                "-c".into(),
                "printf 'failure\\n'; sleep 10".into(),
            ],
            &temp.0,
            &[],
            Duration::from_millis(10),
            Some(logs.sink("blue").unwrap()),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if child.poll().is_err() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        child.stop().unwrap();
    }
    #[test]
    fn foreground_exit_and_repeated_stop() {
        let mut child = spawn("printf hello; exit 23");
        assert_eq!(wait(&mut child).code(), Some(23));
        assert_eq!(child.output_tail().stdout, "hello");
        child.stop().unwrap();
        child.stop().unwrap();
        assert!(child.signal_reload().is_err());
    }
    #[test]
    fn noisy_output_is_bounded_on_both_streams() {
        let mut child = spawn(
            "for ((i=0;i<20000;i++)); do printf 0123456789; printf abcdefghij >&2; done; printf END; printf FIN >&2",
        );
        assert!(wait(&mut child).success());
        let tail = child.output_tail();
        assert_eq!(tail.stdout.len(), TAIL_LIMIT);
        assert_eq!(tail.stderr.len(), TAIL_LIMIT);
        assert!(tail.stdout_truncated && tail.stderr_truncated);
        assert!(tail.stdout.ends_with("END") && tail.stderr.ends_with("FIN"));
    }
    #[test]
    fn ignored_term_is_escalated_and_reaped() {
        let mut child = spawn("trap '' TERM; printf ready; while :; do sleep 1; done");
        let deadline = Instant::now() + Duration::from_secs(2);
        while child.output_tail().stdout != "ready" {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let started = Instant::now();
        child.stop().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.poll().unwrap().unwrap().signal(), Some(libc::SIGKILL));
    }
    #[test]
    fn natural_leader_exit_cleans_descendants() {
        let marker = std::env::temp_dir().join(format!(
            "managed-descendant-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "(trap '' TERM; sleep 0.4; printf orphan > '{}') & exit 0",
            marker.display()
        );
        let mut child = spawn(&script);
        assert!(wait(&mut child).success());
        thread::sleep(Duration::from_millis(450));
        assert!(!marker.exists(), "descendant survived leader exit");
    }
    #[test]
    fn bad_spawn_is_reported() {
        assert!(
            ManagedChild::spawn(
                &["/nonexistent/git-sync-managed-command".into()],
                Path::new("/tmp"),
                &[],
                Duration::from_secs(1)
            )
            .is_err()
        );
    }

    #[test]
    fn argv_and_environment_are_passed_without_shell_interpretation() {
        let mut child = ManagedChild::spawn(
            &[
                "bash".into(),
                "-c".into(),
                "printf '%s|%s' \"$VALUE\" \"$1\"".into(),
                "fixture".into(),
                "$(touch unwanted) & literal".into(),
            ],
            &std::env::temp_dir(),
            &[("VALUE".into(), "green value".into())],
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(wait(&mut child).success());
        assert_eq!(
            child.output_tail().stdout,
            "green value|$(touch unwanted) & literal"
        );
    }

    #[test]
    fn drop_kills_and_reaps_live_leader() {
        let child = spawn("sleep 30");
        let pid = child.child.id() as libc::pid_t;
        drop(child);
        // A successfully reaped direct child is no longer waitable.
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn reload_signals_only_leader() {
        let mut child = spawn(
            "trap 'printf leader-reloaded' HUP; (trap 'printf child-reloaded' HUP; printf child-ready; while :; do sleep 0.02; done) & while :; do sleep 0.02; done",
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !child.output_tail().stdout.contains("child-ready") {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        child.signal_reload().unwrap();
        while !child.output_tail().stdout.contains("leader-reloaded") {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(60));
        assert!(!child.output_tail().stdout.contains("child-reloaded"));
        child.stop().unwrap();
    }
}
