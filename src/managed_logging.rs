//! Fixed-name, per-project managed logs: five streams, four 2 MiB files each.
use crate::{
    config::LoggingConfig,
    logging::{Logger, sanitize},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const LINE_LIMIT: usize = 8192;
const LABELS: [&str; 5] = ["agent", "blue", "green", "proxy", "build"];

#[derive(Clone)]
pub(crate) struct ManagedLogSink {
    inner: Arc<Mutex<Sink>>,
}
struct Sink {
    logger: Logger,
    failure: Option<String>,
    redact_env: Vec<String>,
}
pub(crate) struct ManagedLogs {
    sinks: HashMap<&'static str, ManagedLogSink>,
    directory: PathBuf,
}
impl ManagedLogs {
    pub(crate) fn open(state_dir: &Path, config: &LoggingConfig) -> Result<Self> {
        let directory = state_dir.join("logs");
        let mut sinks = HashMap::new();
        for label in LABELS {
            let cfg = LoggingConfig {
                max_bytes: MAX_BYTES.min(config.max_bytes),
                retained_files: 3,
                ..config.clone()
            };
            let logger = Logger::new(&cfg, &directory.join(format!("{label}.log")))?;
            sinks.insert(
                label,
                ManagedLogSink {
                    inner: Arc::new(Mutex::new(Sink {
                        logger,
                        failure: None,
                        redact_env: config.redact_env.clone(),
                    })),
                },
            );
        }
        Ok(Self { sinks, directory })
    }
    pub(crate) fn sink(&self, label: &str) -> Result<ManagedLogSink> {
        self.sinks
            .get(label)
            .cloned()
            .context("unknown managed log label")
    }
    pub(crate) fn path(&self, label: &str) -> Result<PathBuf> {
        if !LABELS.contains(&label) {
            bail!("unknown managed log label")
        }
        Ok(self.directory.join(format!("{label}.log")))
    }
    pub(crate) fn event(&self, level: &str, message: &str) -> Result<()> {
        self.sink("agent")?.write(level, message)
    }
}
impl ManagedLogSink {
    pub(crate) fn output(&self, stream: &'static str, bytes: &[u8]) -> Result<()> {
        let mut lines = LogLines::new(self.clone(), stream);
        lines.push(bytes);
        lines.flush();
        self.check()
    }
    pub(crate) fn write(&self, level: &str, message: &str) -> Result<()> {
        let mut sink = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = &sink.failure {
            bail!("managed logging failed: {error}")
        }
        if let Err(error) = sink.logger.log(level, message) {
            let error = format!("{error:#}");
            sink.failure = Some(error.clone());
            bail!("managed logging failed: {error}");
        }
        Ok(())
    }
    pub(crate) fn check(&self) -> Result<()> {
        let sink = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(error) = &sink.failure {
            bail!("managed logging failed: {error}")
        }
        Ok(())
    }
    pub(crate) fn child_secrets(
        &self,
        argv: &[String],
        env: &[(OsString, OsString)],
    ) -> Vec<String> {
        let mut sink = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let secrets = child_secrets(argv, env, &sink.redact_env);
        sink.logger.add_secrets(&secrets);
        secrets
    }
}
pub(crate) fn child_secrets(
    argv: &[String],
    env: &[(OsString, OsString)],
    configured: &[String],
) -> Vec<String> {
    let sensitive = |name: &str| {
        let upper = name.to_ascii_uppercase();
        configured.iter().any(|v| v == name)
            || [
                "TOKEN",
                "PASSWORD",
                "PASSWD",
                "SECRET",
                "API_KEY",
                "API-KEY",
                "CREDENTIAL",
            ]
            .iter()
            .any(|part| upper.contains(part))
    };
    let mut secrets: Vec<String> = std::env::vars_os()
        .chain(env.iter().cloned())
        .filter(|(key, _)| sensitive(&key.to_string_lossy()))
        .map(|(_, value)| value.to_string_lossy().into_owned())
        .filter(|v| !v.is_empty())
        .collect();
    let mut next_secret = false;
    for arg in argv.iter().skip(1) {
        if next_secret {
            secrets.push(arg.clone());
            next_secret = false;
        }
        if let Some((key, value)) = arg.split_once('=') {
            if sensitive(key) && !value.is_empty() {
                secrets.push(value.to_owned());
            }
        } else if arg.starts_with('-') && sensitive(arg) {
            next_secret = true;
        }
    }
    secrets.sort();
    secrets.dedup();
    secrets
}
/// Each reader owns one buffer. Oversized lines are omitted in full so a secret
/// cannot be exposed by splitting it across records. Binary controls are sanitized.
pub(crate) struct LogLines {
    sink: ManagedLogSink,
    stream: &'static str,
    pending: Vec<u8>,
    oversized: bool,
}
impl LogLines {
    pub(crate) fn new(sink: ManagedLogSink, stream: &'static str) -> Self {
        Self {
            sink,
            stream,
            pending: Vec::new(),
            oversized: false,
        }
    }
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.flush();
            } else if !self.oversized {
                if self.pending.len() == LINE_LIMIT {
                    self.pending.clear();
                    self.oversized = true;
                } else {
                    self.pending.push(byte);
                }
            }
        }
    }
    pub(crate) fn flush(&mut self) {
        if self.oversized || !self.pending.is_empty() {
            let message = if self.oversized {
                "[oversized output line omitted]".into()
            } else {
                String::from_utf8_lossy(&self.pending).into_owned()
            };
            // Sticky error is checked by the supervisor, never lost in this thread.
            let _ = self
                .sink
                .write("info", &format!("{} {message}", self.stream));
        }
        self.pending.clear();
        self.oversized = false;
    }
}
impl Drop for LogLines {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Read only a bounded suffix, rejecting special files and links before use.
pub(crate) fn tail_file(path: &Path, maximum: usize) -> Result<String> {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        if fs::symlink_metadata(ancestor)?.file_type().is_symlink() {
            bail!("log path contains a symlink")
        }
    }
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .context("open managed log")?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        bail!("managed log must be a private owned regular file without hard links")
    }
    let maximum = maximum.min(64 * 1024);
    file.seek(SeekFrom::Start(
        metadata.len().saturating_sub(maximum as u64),
    ))?;
    let mut bytes = Vec::with_capacity(maximum);
    file.take(maximum as u64).read_to_end(&mut bytes)?;
    // Preserve line structure while stripping terminal controls.
    Ok(String::from_utf8_lossy(&bytes)
        .split('\n')
        .map(|line| sanitize(line, &[]))
        .collect::<Vec<_>>()
        .join("\n"))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    pub(crate) struct Temp(pub PathBuf);
    impl Temp {
        pub(crate) fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "managed-logs-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn bounded_fragments_redaction_and_rotations() {
        let temp = Temp::new();
        let logs = ManagedLogs::open(
            &temp.0,
            &LoggingConfig {
                max_bytes: 256,
                ..Default::default()
            },
        )
        .unwrap();
        let sink = logs.sink("blue").unwrap();
        sink.child_secrets(
            &["app".into(), "--password=argv-secret".into()],
            &[("APP_SECRET".into(), "private-value".into())],
        );
        let mut lines = LogLines::new(sink.clone(), "stdout");
        lines.push(b"private-");
        lines.push(b"value argv-secret\x1b[31m\n");
        let text = fs::read_to_string(logs.path("blue").unwrap()).unwrap();
        assert!(text.contains("[REDACTED] [REDACTED]"));
        assert!(
            !text.contains("private") && !text.contains("argv-secret") && !text.contains('\x1b')
        );
        for _ in 0..100 {
            lines.push(&[b'x'; 8192]);
        }
        assert!(lines.pending.len() <= LINE_LIMIT);
        lines.push(b"\n");
        assert!(
            fs::read_to_string(logs.path("blue").unwrap())
                .unwrap()
                .contains("oversized output line omitted")
        );
        for _ in 0..1000 {
            lines.push(b"a reasonably long record for rotation verification\n");
        }
        for entry in fs::read_dir(temp.0.join("logs")).unwrap() {
            let metadata = entry.unwrap().metadata().unwrap();
            assert!(metadata.len() <= 256);
            assert_eq!(metadata.mode() & 0o777, 0o600);
        }
        assert!(fs::read_dir(temp.0.join("logs")).unwrap().count() <= LABELS.len() * 4);
        assert!(tail_file(&logs.path("blue").unwrap(), 37).unwrap().len() <= 37);
    }
    #[test]
    fn rejects_links_before_changing_existing_permissions() {
        let temp = Temp::new();
        fs::create_dir(temp.0.join("logs")).unwrap();
        let original = temp.0.join("original");
        fs::write(&original, "preserve").unwrap();
        fs::set_permissions(&original, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&original, temp.0.join("logs/agent.log.1")).unwrap();
        assert!(ManagedLogs::open(&temp.0, &LoggingConfig::default()).is_err());
        assert_eq!(fs::metadata(&original).unwrap().mode() & 0o777, 0o644);
    }
    #[test]
    fn line_writer_failure_is_sticky() {
        let temp = Temp::new();
        let logs = ManagedLogs::open(&temp.0, &LoggingConfig::default()).unwrap();
        let sink = logs.sink("blue").unwrap();
        fs::rename(temp.0.join("logs"), temp.0.join("saved")).unwrap();
        std::os::unix::fs::symlink("saved", temp.0.join("logs")).unwrap();
        let mut lines = LogLines::new(sink.clone(), "stderr");
        lines.push(b"will fail\n");
        assert!(sink.check().is_err());
        assert!(sink.write("info", "still failed").is_err());
    }
}
