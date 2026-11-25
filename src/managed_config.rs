//! Strict, opt-in managed configuration. Commands are direct argv, never shell text.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedConfig {
    pub(crate) version: u32,
    pub(crate) repository: ManagedRepository,
    pub(crate) app: ManagedApp,
    pub(crate) http: ManagedHttp,
    #[serde(default = "polling_default")]
    pub(crate) polling_interval_secs: u64,
    #[serde(default)]
    pub(crate) retry: ManagedRetry,
    #[serde(default)]
    pub(crate) health: ManagedHealth,
    #[serde(default)]
    pub(crate) timeouts: ManagedTimeouts,
    #[serde(default = "drain_default")]
    pub(crate) drain_secs: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedRepository {
    pub(crate) url: String,
    pub(crate) branch: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedApp {
    pub(crate) command: Vec<String>,
    #[serde(default)]
    pub(crate) build: Option<Vec<String>>,
    pub(crate) healthcheck: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedHttp {
    pub(crate) listen: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ManagedHealth {
    pub(crate) interval_secs: u64,
    pub(crate) failures: u32,
}
impl Default for ManagedHealth {
    fn default() -> Self {
        Self {
            interval_secs: 10,
            failures: 3,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ManagedRetry {
    pub(crate) attempts: u32,
    pub(crate) delay_secs: u64,
}
impl Default for ManagedRetry {
    fn default() -> Self {
        Self {
            attempts: 3,
            delay_secs: 5,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ManagedTimeouts {
    pub(crate) git_secs: u64,
    pub(crate) build_secs: u64,
    pub(crate) startup_secs: u64,
    pub(crate) healthcheck_secs: u64,
    pub(crate) shutdown_secs: u64,
}
impl Default for ManagedTimeouts {
    fn default() -> Self {
        Self {
            git_secs: 60,
            build_secs: 300,
            startup_secs: 30,
            healthcheck_secs: 5,
            shutdown_secs: 10,
        }
    }
}
fn polling_default() -> u64 {
    10
}
fn drain_default() -> u64 {
    10
}

impl ManagedConfig {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        let config: Self = serde_yaml::from_str(input).map_err(|error| {
            if let Some(location) = error.location() {
                anyhow::anyhow!(
                    "invalid managed v2 configuration at line {}, column {}",
                    location.line(),
                    location.column()
                )
            } else {
                anyhow::anyhow!("invalid managed v2 configuration")
            }
        })?;
        config.validate()?;
        Ok(config)
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.version != 2 {
            bail!("managed configuration version must be 2");
        }
        validate_url(&self.repository.url)?;
        let branch = &self.repository.branch;
        if branch.is_empty()
            || branch.starts_with('-')
            || branch.starts_with('/')
            || branch.ends_with('/')
            || branch.ends_with('.')
            || branch.contains("..")
            || branch.contains("@{")
            || branch == "@"
            || branch.contains("//")
            || branch
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
            || branch
                .split('/')
                .any(|p| p.starts_with('.') || p.ends_with(".lock"))
        {
            bail!("repository.branch must be a safe Git branch name");
        }
        validate_argv(&self.app.command, "app.command")?;
        if let Some(build) = &self.app.build {
            validate_argv(build, "app.build")?;
        }
        let path = &self.app.healthcheck;
        if !path.starts_with('/')
            || path.starts_with("//")
            || path.len() > 2048
            || path
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || !c.is_ascii())
            || path.contains(['?', '#', '\\', '%'])
            || path.split('/').any(|s| s == "." || s == "..")
        {
            bail!("app.healthcheck must be a plain absolute HTTP path without query or escapes");
        }
        let listen: SocketAddr = self
            .http
            .listen
            .parse()
            .context("http.listen must be a numeric IP address and port")?;
        if listen.port() < 1024 {
            bail!("http.listen port must be in 1024..=65535");
        }
        if listen.ip().is_multicast() {
            bail!("http.listen cannot be multicast");
        }
        for (name, value) in [
            ("polling_interval_secs", self.polling_interval_secs),
            ("health.interval_secs", self.health.interval_secs),
            ("retry.delay_secs", self.retry.delay_secs),
            ("timeouts.git_secs", self.timeouts.git_secs),
            ("timeouts.build_secs", self.timeouts.build_secs),
            ("timeouts.startup_secs", self.timeouts.startup_secs),
            ("timeouts.healthcheck_secs", self.timeouts.healthcheck_secs),
            ("timeouts.shutdown_secs", self.timeouts.shutdown_secs),
        ] {
            if !(1..=86400).contains(&value) {
                bail!("{name} must be in 1..=86400 seconds");
            }
        }
        if !(1..=10).contains(&self.retry.attempts) {
            bail!("retry.attempts must be in 1..=10");
        }
        if !(1..=10).contains(&self.health.failures) {
            bail!("health.failures must be in 1..=10");
        }
        if self.drain_secs > 300 {
            bail!("drain_secs must be in 0..=300 seconds");
        }
        Ok(())
    }
    /// Arbitrary argv may contain secrets without recognizable names. Mask every
    /// element, including the executable, instead of guessing credential syntax.
    pub(crate) fn redacted_yaml(&self) -> Result<String> {
        let mut safe = self.clone();
        safe.repository.url = "<redacted>".into();
        for arg in &mut safe.app.command {
            *arg = "<redacted>".into();
        }
        if let Some(build) = &mut safe.app.build {
            for arg in build {
                *arg = "<redacted>".into();
            }
        }
        serde_yaml::to_string(&safe).context("failed to serialize managed configuration")
    }
}
fn validate_argv(args: &[String], name: &str) -> Result<()> {
    if args.is_empty()
        || args.len() > 256
        || args[0].trim().is_empty()
        || args[0].starts_with('-')
        || args
            .iter()
            .any(|a| a.len() > 32768 || a.chars().any(char::is_control))
    {
        bail!("{name} must be a nonempty argv array without control characters");
    }
    Ok(())
}

/// Deliberately narrow Git transports: HTTPS without userinfo, SSH with the
/// safe SSH account, scp-style user@host:path, or absolute local paths.
/// No URL parser dependency or custom remote helpers are needed.
fn validate_url(url: &str) -> Result<()> {
    let invalid = || {
        anyhow::anyhow!(
            "repository.url must be credential-free HTTPS/SSH, git@host:path, or an absolute local path"
        )
    };
    if url.is_empty()
        || url.len() > 4096
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
        || url.contains(['?', '#', '%', '\\'])
    {
        return Err(invalid());
    }
    if url.starts_with('/') {
        return Ok(());
    }
    if !url.contains("://")
        && let Some((user, rest)) = url.split_once('@')
    {
        if !safe_user(user) {
            return Err(invalid());
        }
        let (host, path) = rest.split_once(':').ok_or_else(invalid)?;
        if safe_host(host) && !path.is_empty() && !path.starts_with('-') && !path.contains('@') {
            return Ok(());
        }
        return Err(invalid());
    }
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    let (authority, path) = rest.split_once('/').ok_or_else(invalid)?;
    if path.is_empty() || path.contains('@') {
        return Err(invalid());
    }
    let authority = match scheme {
        "https" if !authority.contains('@') => authority,
        "ssh" => {
            let (user, host) = authority.split_once('@').ok_or_else(invalid)?;
            if !safe_user(user) {
                return Err(invalid());
            }
            host
        }
        _ => return Err(invalid()),
    };
    let host = if let Some((host, port)) = authority.split_once(':') {
        if port.parse::<u16>().ok().filter(|p| *p != 0).is_none() {
            return Err(invalid());
        }
        host
    } else {
        authority
    };
    if !safe_host(host) {
        return Err(invalid());
    }
    Ok(())
}
fn safe_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with(['-', '.'])
        && !host.ends_with('.')
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}
fn safe_user(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;
    const MINIMAL: &str = "version: 2\nrepository:\n  url: git@github.com:you/project.git\n  branch: master\napp:\n  command: [node, src/server.js]\n  healthcheck: /health\nhttp:\n  listen: 127.0.0.1:8080\n";
    #[test]
    fn defaults_and_roundtrip() {
        let c = ManagedConfig::parse(MINIMAL).unwrap();
        assert_eq!(c.polling_interval_secs, 10);
        assert_eq!(c.retry.attempts, 3);
        assert_eq!(c.timeouts.build_secs, 300);
        assert_eq!(c.drain_secs, 10);
        assert_eq!(c.health.interval_secs, 10);
        assert_eq!(c.health.failures, 3);
        ManagedConfig::parse(&serde_yaml::to_string(&c).unwrap()).unwrap();
    }
    #[test]
    fn strict_schema_and_version() {
        for text in [
            MINIMAL.replace("version: 2", "version: 1"),
            format!("{MINIMAL}unknown: true\n"),
            MINIMAL.replace("branch: master", "branch: master\n  token: secret"),
            MINIMAL.replace("[node, src/server.js]", "node src/server.js"),
            MINIMAL.replace("[node, src/server.js]", "[]"),
            format!("{MINIMAL}health: {{ interval_secs: 0 }}\n"),
            format!("{MINIMAL}health: {{ failures: 11 }}\n"),
        ] {
            assert!(ManagedConfig::parse(&text).is_err(), "{text}");
        }
    }
    #[test]
    fn url_policy() {
        for url in [
            "https://github.com/org/repo.git",
            "ssh://git@example.org:2222/a.git",
            "ssh://deploy_bot@example.org/project.git",
            "custom-user@example.org:project.git",
            "git@example.org:a.git",
            "/tmp/local-repo.git",
        ] {
            validate_url(url).unwrap();
        }
        for url in [
            "https://token@example.org/a",
            "https://u:p@example.org/a",
            "https://example.org/a?token=x",
            "ssh://user:secret@example.org/a",
            "ext::evil",
            "file:///tmp/repo",
            "-repo",
            "relative/repo",
            "https://example.org/a%0a",
            "git@-host:a",
            "git@host:",
        ] {
            assert!(validate_url(url).is_err(), "{url}");
        }
    }
    #[test]
    fn unsafe_inputs_and_bounds() {
        for branch in [
            "-main",
            "a..b",
            "a@{x",
            "a/.hidden",
            "a.lock",
            "a\nb",
            "a//b",
            "@",
        ] {
            let mut c = ManagedConfig::parse(MINIMAL).unwrap();
            c.repository.branch = branch.into();
            assert!(c.validate().is_err());
        }
        for path in [
            "health",
            "//host/a",
            "/a?x",
            "/a%0d",
            "/../health",
            "/a\r\nx",
            "/a#x",
        ] {
            let mut c = ManagedConfig::parse(MINIMAL).unwrap();
            c.app.healthcheck = path.into();
            assert!(c.validate().is_err());
        }
        for listen in [
            "localhost:8080",
            "127.0.0.1:0",
            "0.0.0.0:80",
            "224.0.0.1:8080",
            "127.0.0.1:65536",
        ] {
            let mut c = ManagedConfig::parse(MINIMAL).unwrap();
            c.http.listen = listen.into();
            assert!(c.validate().is_err());
        }
        let mut c = ManagedConfig::parse(MINIMAL).unwrap();
        c.timeouts.git_secs = 0;
        assert!(c.validate().is_err());
        c.timeouts.git_secs = 60;
        c.retry.attempts = 11;
        assert!(c.validate().is_err());
        c.retry.attempts = 3;
        c.drain_secs = 301;
        assert!(c.validate().is_err());
    }
    #[test]
    fn build_argv_and_redaction() {
        let mut c = ManagedConfig::parse(MINIMAL).unwrap();
        c.app.build = Some(vec!["builder-secret".into(), "secret-value".into()]);
        c.app.command.push("password-value".into());
        c.validate().unwrap();
        let rendered = c.redacted_yaml().unwrap();
        for secret in [
            "builder-secret",
            "secret-value",
            "password-value",
            "github.com",
        ] {
            assert!(!rendered.contains(secret));
        }
        c.app.build = Some(vec![]);
        assert!(c.validate().is_err());
        c.app.build = Some(vec!["build\ncmd".into()]);
        assert!(c.validate().is_err());
    }
    #[test]
    fn example_is_valid() {
        ManagedConfig::parse(include_str!("../examples/managed.yaml")).unwrap();
    }
    #[test]
    fn partial_overrides_keep_defaults_and_parse_errors_hide_secrets() {
        let c = ManagedConfig::parse(&format!(
            "{MINIMAL}retry:\n  attempts: 2\ntimeouts:\n  build_secs: 90\ndrain_secs: 0\n"
        ))
        .unwrap();
        assert_eq!(c.retry.delay_secs, 5);
        assert_eq!(c.timeouts.git_secs, 60);
        assert_eq!(c.timeouts.build_secs, 90);
        let invalid = MINIMAL.replace("version: 2", "version: private-token-value");
        let error = format!("{:#}", ManagedConfig::parse(&invalid).unwrap_err());
        assert!(!error.contains("private-token-value"));
    }
}
