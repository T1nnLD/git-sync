use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfigFile {
    pub(crate) config: Config,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) branch: String,
    #[serde(default = "default_remote")]
    pub(crate) remote: String,
    #[serde(default = "default_command_timeout_secs")]
    pub(crate) command_timeout_secs: u64,
    #[serde(default = "default_git_timeout_secs")]
    pub(crate) git_timeout_secs: u64,
    #[serde(default = "default_healthcheck_timeout_secs")]
    pub(crate) healthcheck_timeout_secs: u64,
    #[serde(default = "default_healthcheck_attempts")]
    pub(crate) healthcheck_attempts: u32,
    #[serde(default)]
    pub(crate) retry: RetryConfig,
    #[serde(default)]
    pub(crate) allow_dirty_reset: bool,
    #[serde(default)]
    pub(crate) allow_history_rewrite: bool,
    #[serde(default = "default_interval")]
    pub(crate) interval: f64,
    #[serde(default)]
    pub(crate) ignore: Vec<String>,
    #[serde(default)]
    pub(crate) deploy: Vec<String>,
    #[serde(default)]
    pub(crate) blue_green: BlueGreenConfig,
    #[serde(default)]
    pub(crate) tg_api: TgApiConfig,
    #[serde(default)]
    pub(crate) logging: LoggingConfig,
}

impl Config {
    pub(crate) fn validate(&self) -> Result<()> {
        if !self.interval.is_finite() || !(0.1..=86400.0).contains(&self.interval) {
            bail!("interval must be finite and in 0.1..=86400 seconds");
        }
        validate_ref(&self.branch, "branch")?;
        validate_ref(&self.remote, "remote")?;
        for (name, value) in [
            ("command_timeout_secs", self.command_timeout_secs),
            ("git_timeout_secs", self.git_timeout_secs),
            ("healthcheck_timeout_secs", self.healthcheck_timeout_secs),
            (
                "tg_api.request_timeout_secs",
                self.tg_api.request_timeout_secs,
            ),
            ("retry.initial_delay_secs", self.retry.initial_delay_secs),
            ("retry.max_delay_secs", self.retry.max_delay_secs),
        ] {
            if !(1..=86400).contains(&value) {
                bail!("{name} must be in 1..=86400");
            }
        }
        if !(1..=100).contains(&self.healthcheck_attempts) {
            bail!("healthcheck_attempts must be in 1..=100");
        }
        if !(1..=100).contains(&self.retry.max_attempts) {
            bail!("retry.max_attempts must be in 1..=100");
        }
        if self.retry.initial_delay_secs > self.retry.max_delay_secs {
            bail!("retry.initial_delay_secs exceeds retry.max_delay_secs");
        }
        if !(1024..=1073741824).contains(&self.logging.max_bytes) {
            bail!("logging.max_bytes must be in 1024..=1073741824");
        }
        if !(1..=100).contains(&self.logging.retained_files) {
            bail!("logging.retained_files must be in 1..=100");
        }
        if !["trace", "debug", "info", "warn", "error"].contains(&self.logging.level.as_str()) {
            bail!("logging.level must be trace/debug/info/warn/error");
        }
        if !["text", "json"].contains(&self.logging.format.as_str()) {
            bail!("logging.format must be text/json");
        }
        for name in &self.logging.redact_env {
            if name.is_empty() || name.contains('=') || name.chars().any(|c| c.is_control()) {
                bail!("invalid logging.redact_env variable name");
            }
        }
        if self.blue_green.stop_old_delay_secs > 86400 {
            bail!("blue_green.stop_old_delay_secs must be in 0..=86400");
        }
        for command in &self.deploy {
            validate_foreground(command, "deploy")?;
        }
        if self.blue_green.enabled {
            for (name, commands) in [
                ("before_switch", &self.blue_green.before_switch),
                ("after_switch", &self.blue_green.after_switch),
                ("rollback", &self.blue_green.rollback),
                ("stop_old", &self.blue_green.stop_old),
            ] {
                for command in commands {
                    validate_foreground(command, &format!("blue_green.{name}"))?;
                }
            }
            validate_foreground(
                self.blue_green.verify_active.as_deref().unwrap_or(""),
                "blue_green.verify_active",
            )?;
            if self.blue_green.rollback.is_empty() {
                bail!("blue_green.rollback is required");
            }
            for command in &self.blue_green.rollback {
                validate_foreground(command, "blue_green.rollback")?;
            }
            if self.blue_green.blue.workdir.is_none() || self.blue_green.green.workdir.is_none() {
                bail!("both blue_green workdirs are required");
            }
        }
        validate_path(&self.logging.path, "logging.path")?;
        if self
            .logging
            .path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            bail!("logging.path must not contain parent directory traversal (..)");
        }
        validate_path(&self.blue_green.state_file, "blue_green.state_file")?;
        if self.tg_api.enabled {
            bail!("tg_api.enabled is unsupported: Telegram integration is not implemented");
        }
        if self.blue_green.enabled && !self.deploy.is_empty() {
            bail!("deploy conflicts with enabled blue_green");
        }
        for (name, slot) in [
            ("blue", &self.blue_green.blue),
            ("green", &self.blue_green.green),
        ] {
            if let Some(path) = &slot.workdir {
                validate_path(path, &format!("blue_green.{name}.workdir"))?;
            }
            if self.blue_green.enabled {
                for (hook, commands) in [
                    ("pre_deploy", &slot.pre_deploy),
                    ("deploy", &slot.deploy),
                    ("post_deploy", &slot.post_deploy),
                    ("cleanup_failed", &slot.cleanup_failed),
                    ("activate", &slot.activate),
                ] {
                    for command in commands {
                        validate_foreground(command, &format!("blue_green.{name}.{hook}"))?;
                    }
                }
                if slot.deploy.is_empty() || slot.deploy.iter().any(|x| x.trim().is_empty()) {
                    bail!("blue_green.{name}.deploy requires nonempty commands");
                }
                let healthcheck = slot.healthcheck.as_deref().unwrap_or("");
                validate_foreground(healthcheck, &format!("blue_green.{name}.healthcheck"))?;
                if slot.activate.is_empty() {
                    bail!("blue_green.{name}.activate is required");
                }
                for command in &slot.activate {
                    validate_foreground(command, &format!("blue_green.{name}.activate"))?;
                }
            }
        }
        Ok(())
    }

    /// Read-only path validation; does not create directories or execute Git/hooks.
    pub(crate) fn validate_paths(&self, repo_root: &Path, config_path: &Path) -> Result<()> {
        self.validate()?;
        let repo = repo_root
            .canonicalize()
            .context("invalid repository path")?;
        if !repo.is_dir() {
            bail!("repository path is not a directory");
        }
        validate_path(config_path, "config path")?;
        let base = config_path.parent().unwrap_or_else(|| Path::new("."));
        for (name, path) in [
            ("logging.path", &self.logging.path),
            ("blue_green.state_file", &self.blue_green.state_file),
        ] {
            let resolved = resolve(base, path);
            if resolved.is_dir() {
                bail!("{name} points to a directory");
            }
            if config_path
                .canonicalize()
                .ok()
                .is_some_and(|config| resolved.canonicalize().ok().as_ref() == Some(&config))
            {
                bail!("{name} conflicts with config path");
            }
        }
        if self.blue_green.enabled {
            let mut dirs = Vec::new();
            for (name, slot) in [
                ("blue", &self.blue_green.blue),
                ("green", &self.blue_green.green),
            ] {
                let path = slot.workdir.as_ref().with_context(|| {
                    format!("blue_green.{name}.workdir is required for isolated releases")
                })?;
                let dir = resolve(base, path)
                    .canonicalize()
                    .with_context(|| format!("invalid blue_green.{name}.workdir"))?;
                if !dir.is_dir() || dir.starts_with(&repo) || repo.starts_with(&dir) {
                    bail!(
                        "blue_green.{name}.workdir must be a separate directory outside the sync checkout"
                    );
                }
                dirs.push(dir);
            }
            if dirs[0].starts_with(&dirs[1]) || dirs[1].starts_with(&dirs[0]) {
                bail!("blue/green workdirs must be distinct and nonnested");
            }
        }
        Ok(())
    }

    /// Commands may contain arbitrary literal secrets; redact complete command strings.
    pub(crate) fn redacted_yaml(&self) -> Result<String> {
        let mut value = serde_yaml::to_value(ConfigFile {
            config: self.clone(),
        })?;
        redact(&mut value, None);
        serde_yaml::to_string(&value).context("failed to serialize effective config")
    }

    pub(crate) fn deploy_mode_label(&self) -> &'static str {
        if self.blue_green.enabled {
            "blue/green"
        } else if self.deploy.is_empty() {
            "sync-only"
        } else {
            "standard"
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlueGreenConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default = "default_state_file")]
    pub(crate) state_file: PathBuf,
    #[serde(default)]
    pub(crate) initial_active_slot: SlotName,
    #[serde(default)]
    pub(crate) before_switch: Vec<String>,
    #[serde(default)]
    pub(crate) rollback: Vec<String>,
    #[serde(default)]
    pub(crate) verify_active: Option<String>,
    #[serde(default)]
    pub(crate) stop_old: Vec<String>,
    #[serde(default)]
    pub(crate) stop_old_delay_secs: u64,
    #[serde(default)]
    pub(crate) after_switch: Vec<String>,
    #[serde(default)]
    pub(crate) blue: SlotConfig,
    #[serde(default)]
    pub(crate) green: SlotConfig,
}

impl Default for BlueGreenConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            state_file: default_state_file(),
            initial_active_slot: SlotName::Blue,
            before_switch: Vec::new(),
            rollback: Vec::new(),
            verify_active: None,
            stop_old: Vec::new(),
            stop_old_delay_secs: 0,
            after_switch: Vec::new(),
            blue: SlotConfig::default(),
            green: SlotConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SlotConfig {
    #[serde(default)]
    pub(crate) pre_deploy: Vec<String>,
    #[serde(default)]
    pub(crate) post_deploy: Vec<String>,
    #[serde(default)]
    pub(crate) cleanup_failed: Vec<String>,
    #[serde(default)]
    pub(crate) deploy: Vec<String>,
    #[serde(default)]
    pub(crate) healthcheck: Option<String>,
    #[serde(default)]
    pub(crate) activate: Vec<String>,
    #[serde(default)]
    pub(crate) workdir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SlotName {
    #[default]
    Blue,
    Green,
}

impl SlotName {
    pub(crate) fn inactive(self) -> Self {
        match self {
            Self::Blue => Self::Green,
            Self::Green => Self::Blue,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Green => "green",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TgApiConfig {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) endpoint: Option<String>,
    #[serde(default)]
    pub(crate) token_env: Option<String>,
    #[serde(default)]
    pub(crate) chat_id: Option<String>,
    #[serde(default = "default_timeout_secs")]
    pub(crate) request_timeout_secs: u64,
}

impl Default for TgApiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: None,
            token_env: None,
            chat_id: None,
            request_timeout_secs: default_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoggingConfig {
    #[serde(default = "default_log_max_bytes")]
    pub(crate) max_bytes: u64,
    #[serde(default = "default_retained_files")]
    pub(crate) retained_files: u32,
    #[serde(default = "default_log_level")]
    pub(crate) level: String,
    #[serde(default = "default_log_format")]
    pub(crate) format: String,
    #[serde(default)]
    pub(crate) redact_env: Vec<String>,
    #[serde(default = "default_logging_enabled")]
    pub(crate) enabled: bool,
    #[serde(default = "default_log_file")]
    pub(crate) path: PathBuf,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            max_bytes: default_log_max_bytes(),
            retained_files: default_retained_files(),
            level: default_log_level(),
            format: default_log_format(),
            redact_env: Vec::new(),
            enabled: default_logging_enabled(),
            path: default_log_file(),
        }
    }
}

pub(crate) fn default_interval() -> f64 {
    1.0
}

pub(crate) fn default_timeout_secs() -> u64 {
    5
}

pub(crate) fn default_state_file() -> PathBuf {
    PathBuf::from(".git-sync/blue-green-state.yaml")
}

pub(crate) fn default_logging_enabled() -> bool {
    true
}

pub(crate) fn default_log_file() -> PathBuf {
    PathBuf::from(".git-sync/git-sync.log")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetryConfig {
    #[serde(default = "default_max_attempts")]
    pub(crate) max_attempts: u32,
    #[serde(default = "default_initial_delay_secs")]
    pub(crate) initial_delay_secs: u64,
    #[serde(default = "default_max_delay_secs")]
    pub(crate) max_delay_secs: u64,
    #[serde(default)]
    pub(crate) allow_replay: bool,
}
impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            initial_delay_secs: default_initial_delay_secs(),
            max_delay_secs: default_max_delay_secs(),
            allow_replay: false,
        }
    }
}
pub(crate) fn default_remote() -> String {
    "origin".into()
}
pub(crate) fn default_command_timeout_secs() -> u64 {
    120
}
pub(crate) fn default_git_timeout_secs() -> u64 {
    30
}
pub(crate) fn default_healthcheck_timeout_secs() -> u64 {
    10
}
pub(crate) fn default_healthcheck_attempts() -> u32 {
    3
}
pub(crate) fn default_max_attempts() -> u32 {
    3
}
pub(crate) fn default_initial_delay_secs() -> u64 {
    5
}
pub(crate) fn default_max_delay_secs() -> u64 {
    300
}

fn validate_ref(value: &str, name: &str) -> Result<()> {
    if value.is_empty()
        || value.starts_with('-')
        || value.starts_with('/')
        || value.ends_with('/')
        || value.ends_with('.')
        || value.contains("..")
        || value.contains("@{")
        || value == "@"
        || value.contains("//")
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
        || value
            .split('/')
            .any(|p| p.starts_with('.') || p.ends_with(".lock"))
    {
        bail!("invalid {name}: expected a safe Git reference name");
    }
    Ok(())
}
fn validate_path(path: &Path, name: &str) -> Result<()> {
    if path.as_os_str().is_empty() || path.to_string_lossy().chars().any(|c| c.is_control()) {
        bail!("invalid {name}: empty path or control character");
    }
    Ok(())
}
fn validate_foreground(command: &str, name: &str) -> Result<()> {
    if command.trim().is_empty() || command.trim_end().ends_with('&') {
        bail!("{name} must be a nonempty foreground command");
    }
    Ok(())
}
fn resolve(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        base.join(path)
    }
}
fn redact(value: &mut serde_yaml::Value, key: Option<&str>) {
    if matches!(
        key,
        Some(
            "deploy"
                | "verify_active"
                | "healthcheck"
                | "activate"
                | "before_switch"
                | "after_switch"
                | "pre_deploy"
                | "post_deploy"
                | "cleanup_failed"
                | "rollback"
                | "stop_old"
                | "endpoint"
                | "chat_id"
        )
    ) {
        match value {
            serde_yaml::Value::Null => (),
            serde_yaml::Value::Sequence(values) => {
                for value in values {
                    *value = serde_yaml::Value::String("[REDACTED]".into());
                }
            }
            _ => *value = serde_yaml::Value::String("[REDACTED]".into()),
        }
        return;
    }
    if let serde_yaml::Value::Mapping(values) = value {
        for (key, value) in values {
            redact(value, key.as_str());
        }
    }
}

pub(crate) fn default_log_max_bytes() -> u64 {
    10485760
}
pub(crate) fn default_retained_files() -> u32 {
    3
}
pub(crate) fn default_log_level() -> String {
    "info".into()
}
pub(crate) fn default_log_format() -> String {
    "text".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(extra: &str) -> Config {
        serde_yaml::from_str::<ConfigFile>(&format!("config:\n  branch: main\n{extra}"))
            .unwrap()
            .config
    }
    #[test]
    fn defaults_validate() {
        let c = config("");
        c.validate().unwrap();
        assert_eq!(c.remote, "origin");
        assert_eq!(c.command_timeout_secs, 120);
        assert!(!c.retry.allow_replay);
    }
    #[test]
    fn rejects_nonfinite_and_out_of_range_interval() {
        for value in [".inf", ".nan", "-.inf", "0", "0.09", "86401"] {
            assert!(
                config(&format!("  interval: {value}\n"))
                    .validate()
                    .is_err(),
                "{value}"
            );
        }
    }
    #[test]
    fn rejects_unknown_fields_at_each_level() {
        for extra in [
            "  typo: true",
            "  retry: {typo: 1}",
            "  blue_green: {blue: {typo: 1}}",
            "  tg_api: {typo: 1}",
            "  logging: {typo: 1}",
        ] {
            assert!(
                serde_yaml::from_str::<ConfigFile>(&format!("config:\n  branch: main\n{extra}"))
                    .is_err()
            );
        }
    }
    #[test]
    fn rejects_unsafe_refs() {
        for value in [
            "-main", "x..y", "x@{y", "a b", "x.lock", ".hidden", "a//b", "a\\b",
        ] {
            assert!(validate_ref(value, "branch").is_err());
        }
    }
    #[test]
    fn retry_and_timeout_limits() {
        for extra in [
            "  command_timeout_secs: 0",
            "  git_timeout_secs: 86401",
            "  healthcheck_attempts: 0",
            "  retry: {max_attempts: 0}",
            "  retry: {initial_delay_secs: 100, max_delay_secs: 10}",
        ] {
            assert!(config(extra).validate().is_err());
        }
    }
    #[test]
    fn requires_complete_blue_green() {
        assert!(config("  blue_green: {enabled: true}").validate().is_err());
        let c = config(
            "  blue_green:\n    enabled: true\n    blue: {deploy: [build], healthcheck: 'curl localhost', activate: [switch]}\n    green: {deploy: [build], healthcheck: 'curl localhost &', activate: [switch]}",
        );
        assert!(c.validate().is_err());
    }
    #[test]
    fn validates_all_bluegreen_safety_commands() {
        let mut c = config(
            "  blue_green:\n    enabled: true\n    verify_active: check-route\n    rollback: [restore-route]\n    blue: {workdir: /tmp/blue, deploy: [build], healthcheck: check, activate: [switch]}\n    green: {workdir: /tmp/green, deploy: [build], healthcheck: check, activate: [switch]}",
        );
        c.validate().unwrap();
        c.blue_green.green.healthcheck = Some("check &".into());
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("green.healthcheck")
        );
        c.blue_green.green.healthcheck = Some("check".into());
        c.blue_green.blue.activate = vec!["switch &".into()];
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("blue.activate")
        );
        c.blue_green.blue.activate = vec!["switch".into()];
        c.blue_green.verify_active = Some("secret-route-check".into());
        assert!(!c.redacted_yaml().unwrap().contains("secret-route-check"));
        c.blue_green.rollback.clear();
        assert!(c.validate().unwrap_err().to_string().contains("rollback"));
    }
    #[test]
    fn history_rewrite_requires_explicit_opt_in() {
        let c = config("");
        assert!(!c.allow_history_rewrite);
        let enabled = config("  allow_history_rewrite: true");
        enabled.validate().unwrap();
        assert!(enabled.allow_history_rewrite);
        let yaml = serde_yaml::to_string(&ConfigFile { config: c }).unwrap();
        assert!(yaml.contains("allow_history_rewrite: false"));
    }
    #[test]
    fn cleanup_defaults_bounds_and_serialization() {
        let mut c = config("");
        assert_eq!(c.blue_green.stop_old_delay_secs, 0);
        assert!(c.blue_green.blue.cleanup_failed.is_empty());
        let yaml = serde_yaml::to_string(&ConfigFile { config: c.clone() }).unwrap();
        assert!(yaml.contains("stop_old_delay_secs: 0"));
        assert!(yaml.contains("cleanup_failed: []"));
        c.blue_green.stop_old_delay_secs = 86400;
        c.validate().unwrap();
        c.blue_green.stop_old_delay_secs = 86401;
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("stop_old_delay_secs")
        );
    }
    #[test]
    fn validates_enabled_hooks_and_redacts_failed_cleanup() {
        let mut c = config(
            "  blue_green:\n    enabled: true\n    verify_active: check-route\n    rollback: [restore]\n    blue: {workdir: /tmp/blue, deploy: [build], healthcheck: check, activate: [switch]}\n    green: {workdir: /tmp/green, deploy: [build], healthcheck: check, activate: [switch]}",
        );
        c.blue_green.green.cleanup_failed = vec!["stop-secret-service &".into()];
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("green.cleanup_failed")
        );
        c.blue_green.green.cleanup_failed = vec!["stop-secret-service".into()];
        c.validate().unwrap();
        assert!(!c.redacted_yaml().unwrap().contains("stop-secret-service"));
        c.blue_green.after_switch = vec!["required-hook &".into()];
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("after_switch")
        );
        c.blue_green.after_switch.clear();
        c.blue_green.blue.pre_deploy = vec![" ".into()];
        assert!(
            c.validate()
                .unwrap_err()
                .to_string()
                .contains("blue.pre_deploy")
        );
    }
    #[test]
    fn paths_allow_spaces_but_reject_control_characters() {
        for path in ["valid path/log.txt", " leading and trailing "] {
            validate_path(Path::new(path), "test").unwrap();
        }
        for path in ["", "bad\npath", "bad\tpath", "bad\0path"] {
            assert!(validate_path(Path::new(path), "test").is_err());
        }
    }
    #[test]
    fn redacts_commands_and_telegram_details() {
        let c = config(
            "  deploy: ['TOKEN=secret do-thing']\n  tg_api: {endpoint: 'https://secret', chat_id: secret}",
        );
        let yaml = c.redacted_yaml().unwrap();
        assert!(!yaml.contains("secret"));
        assert!(yaml.contains("REDACTED"));
    }
    #[test]
    fn telegram_is_explicitly_unsupported() {
        assert!(
            config("  tg_api: {enabled: true}")
                .validate()
                .unwrap_err()
                .to_string()
                .contains("unsupported")
        );
    }
}
