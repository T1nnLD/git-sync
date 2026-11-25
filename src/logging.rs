//! Bounded, sanitized application logging. File errors are reported to callers.
use crate::config::LoggingConfig;
use anyhow::{Context, Result, bail};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn sanitize(message: &str, secrets: &[String]) -> String {
    // Strip complete terminal escape sequences, including OSC hyperlinks/titles.
    let mut clean = String::new();
    let mut chars = message.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            if c == '\x1b' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_control() {
            clean.push(c);
        } else if c == '\n' || c == '\r' || c == '\t' {
            clean.push(' ');
        }
    }
    let mut ordered: Vec<_> = secrets.iter().filter(|s| !s.is_empty()).collect();
    ordered.sort_by_key(|s| std::cmp::Reverse(s.len()));
    // Mask both raw and control-cleaned secrets.
    for secret in ordered {
        clean = clean.replace(secret.as_str(), "[REDACTED]");
        let plain = sanitize(secret, &[]);
        if !plain.is_empty() {
            clean = clean.replace(&plain, "[REDACTED]");
        }
    }
    clean
}

// Paths must have trusted ancestors. These checks reject static symlinks and
// shared writable directories (except sticky directories such as /tmp).
// They do not replace openat-based resolution against concurrent path replacement
// by the owning user; configured log directories remain part of the trust boundary.
fn check_path(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(m) if m.file_type().is_symlink() => {
                bail!("log path contains a symlink: {}", ancestor.display())
            }
            Ok(m) if m.is_dir() && m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0 => {
                bail!(
                    "log directory must not be writable by group/others: {}",
                    ancestor.display()
                );
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("inspect log path"),
        }
    }
    Ok(())
}
fn open_file(path: &Path) -> Result<File> {
    check_path(path)?;
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .context("open application log")?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("application log must be a regular file");
    }
    if metadata.nlink() != 1 {
        bail!("application log must not have hard links");
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}
fn priority(level: &str) -> Option<u8> {
    match level.to_ascii_lowercase().as_str() {
        "trace" => Some(0),
        "debug" => Some(1),
        "info" => Some(2),
        "warn" | "warning" => Some(3),
        "error" => Some(4),
        "off" => Some(5),
        _ => None,
    }
}
fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub(crate) struct Logger {
    path: PathBuf,
    file: Option<File>,
    secrets: Vec<String>,
    maximum: u64,
    retained: u32,
    level: u8,
    json: bool,
    enabled: bool,
}
impl Logger {
    pub(crate) fn new(config: &LoggingConfig, resolved_path: &Path) -> Result<Self> {
        let level = priority(&config.level).context("invalid logging level")?;
        if !matches!(config.format.as_str(), "text" | "json") {
            bail!("invalid logging format");
        }
        if config.max_bytes < 128 {
            bail!("logging max_bytes must be at least 128");
        }
        let secrets = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| {
                let name_upper = name.to_ascii_uppercase();
                config.redact_env.contains(name)
                    || ["TOKEN", "PASSWORD", "SECRET", "API_KEY"]
                        .iter()
                        .any(|part| name_upper.contains(part))
            })
            .map(|(_, value)| value)
            .filter(|v| !v.is_empty())
            .collect();
        let file = if config.enabled {
            check_path(resolved_path)?;
            if let Some(parent) = resolved_path.parent() {
                fs::create_dir_all(parent)?;
            }
            for index in 0..=config.retained_files {
                let path = if index == 0 {
                    resolved_path.to_owned()
                } else {
                    let mut path = resolved_path.as_os_str().to_owned();
                    path.push(format!(".{index}"));
                    PathBuf::from(path)
                };
                check_path(&path)?;
                match fs::symlink_metadata(&path) {
                    Ok(metadata) => {
                        if !metadata.is_file() || metadata.nlink() != 1 {
                            bail!("application log must be a regular file without hard links");
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("inspect retained log"),
                }
            }
            for index in 1..=config.retained_files {
                let mut path = resolved_path.as_os_str().to_owned();
                path.push(format!(".{index}"));
                let path = PathBuf::from(path);
                if path.exists() {
                    let file = open_file(&path)?;
                    if file.metadata()?.len() > config.max_bytes {
                        file.set_len(config.max_bytes)?;
                    }
                }
            }
            let file = open_file(resolved_path)?;
            if file.metadata()?.len() > config.max_bytes {
                file.set_len(config.max_bytes)?;
            }
            Some(file)
        } else {
            None
        };
        Ok(Self {
            path: resolved_path.to_owned(),
            file,
            secrets,
            maximum: config.max_bytes,
            retained: config.retained_files,
            level,
            json: config.format == "json",
            enabled: config.enabled,
        })
    }
    pub(crate) fn add_secrets(&mut self, secrets: &[String]) {
        self.secrets
            .extend(secrets.iter().filter(|v| !v.is_empty()).cloned());
        self.secrets.sort();
        self.secrets.dedup();
    }
    pub(crate) fn sanitize(&self, message: &str) -> String {
        sanitize(message, &self.secrets)
    }
    fn rotated(&self, index: u32) -> PathBuf {
        let mut name = self.path.as_os_str().to_owned();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
    fn rotate(&mut self) -> Result<()> {
        check_path(&self.path)?;
        for i in 1..=self.retained {
            let path = self.rotated(i);
            check_path(&path)?;
            match fs::symlink_metadata(&path) {
                Ok(metadata) if !metadata.is_file() || metadata.nlink() != 1 => {
                    bail!("retained log must be a regular file without hard links")
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("inspect retained log"),
            }
        }
        if let Some(file) = &mut self.file {
            file.flush()?;
        }
        self.file.take();
        if self.retained == 0 {
            fs::remove_file(&self.path)?;
        } else {
            let oldest = self.rotated(self.retained);
            match fs::remove_file(oldest) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).context("remove oldest log"),
            }
            for i in (1..self.retained).rev() {
                match fs::rename(self.rotated(i), self.rotated(i + 1)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).context("rotate application log"),
                }
            }
            fs::rename(&self.path, self.rotated(1))?;
        }
        self.file = Some(open_file(&self.path)?);
        Ok(())
    }
    pub(crate) fn log(&mut self, level: &str, message: &str) -> Result<()> {
        let severity = priority(level).context("invalid log message level")?;
        if !self.enabled || severity < self.level || self.level == 5 {
            return Ok(());
        }
        let level = level.to_ascii_lowercase();
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut message = self.sanitize(message);
        // Reserve framing space and JSON's worst-case escaping expansion.
        let budget = (self.maximum.saturating_sub(100) / 2) as usize;
        if message.len() > budget {
            let mut end = budget;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        let line = if self.json {
            format!(
                "{{\"timestamp\":{timestamp},\"level\":{},\"message\":{}}}\n",
                json_string(&level),
                json_string(&message)
            )
        } else {
            format!("{timestamp} {level} {message}\n")
        };
        check_path(&self.path)?;
        if self.file.is_none() {
            self.file = Some(open_file(&self.path)?);
        }
        if self
            .file
            .as_ref()
            .unwrap()
            .metadata()?
            .len()
            .saturating_add(line.len() as u64)
            > self.maximum
        {
            self.rotate()?;
        }
        let file = self.file.as_mut().unwrap();
        file.write_all(line.as_bytes())
            .context("write application log")?;
        file.flush().context("flush application log")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "logging-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn masks_and_removes_terminal_controls() {
        let secrets = vec!["password".into(), "password-long".into()];
        assert_eq!(
            sanitize(
                "\x1b[31mpassword-long\x1b[0m\nnext\0\x1b]title\x07",
                &secrets
            ),
            "[REDACTED] next"
        );
    }
    #[test]
    fn rotation_is_bounded() {
        let t = Temp::new();
        let p = t.0.join("agent.log");
        let cfg = LoggingConfig {
            max_bytes: 256,
            retained_files: 2,
            ..Default::default()
        };
        let mut logger = Logger::new(&cfg, &p).unwrap();
        for _ in 0..100 {
            logger.log("info", &"x".repeat(1000)).unwrap();
        }
        assert_eq!(fs::read_dir(&t.0).unwrap().count(), 3);
        for entry in fs::read_dir(&t.0).unwrap() {
            let m = entry.unwrap().metadata().unwrap();
            assert!(m.len() <= 256);
            assert_eq!(m.permissions().mode() & 0o777, 0o600);
        }
    }
    #[test]
    fn symlinks_are_rejected() {
        use std::os::unix::fs::symlink;
        let t = Temp::new();
        let p = t.0.join("agent.log");
        symlink("missing", &p).unwrap();
        assert!(Logger::new(&LoggingConfig::default(), &p).is_err());
        let dir = t.0.join("linked");
        symlink(&t.0, &dir).unwrap();
        assert!(Logger::new(&LoggingConfig::default(), &dir.join("other.log")).is_err());
        fs::remove_file(&p).unwrap();
        let cfg = LoggingConfig {
            max_bytes: 128,
            ..Default::default()
        };
        let mut logger = Logger::new(&cfg, &p).unwrap();
        symlink("missing", logger.rotated(1)).unwrap();
        assert!(logger.rotate().is_err());
    }
    #[test]
    fn hardlinks_are_rejected_without_changing_original() {
        let t = Temp::new();
        let original = t.0.join("original");
        let log = t.0.join("agent.log");
        fs::write(&original, "preserve").unwrap();
        fs::set_permissions(&original, fs::Permissions::from_mode(0o644)).unwrap();
        fs::hard_link(&original, &log).unwrap();
        assert!(Logger::new(&LoggingConfig::default(), &log).is_err());
        assert_eq!(fs::read_to_string(&original).unwrap(), "preserve");
        assert_eq!(fs::metadata(&original).unwrap().mode() & 0o777, 0o644);
    }
    #[test]
    fn json_encoding_and_level_filter() {
        let t = Temp::new();
        let p = t.0.join("agent.log");
        let cfg = LoggingConfig {
            format: "json".into(),
            level: "warn".into(),
            ..Default::default()
        };
        let mut logger = Logger::new(&cfg, &p).unwrap();
        logger.log("info", "hidden").unwrap();
        logger.log("error", "quote \" slash \\ newline\n").unwrap();
        let text = fs::read_to_string(&p).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&text).unwrap();
        assert_eq!(value["level"].as_str(), Some("error"));
        assert_eq!(
            value["message"].as_str(),
            Some("quote \" slash \\ newline ")
        );
        assert_eq!(text.lines().count(), 1);
    }
}
