//! Durable deployment bookkeeping and a kernel-owned singleton lock.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    #[default]
    Idle,
    Syncing,
    Deploying,
    Failed,
    Complete,
    NeedsRecovery,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct DeploymentState {
    pub managed: Option<ManagedJournal>,
    pub target_sha: Option<String>,
    pub deployed_sha: Option<String>,
    pub synced_sha: Option<String>,
    pub phase: Phase,
    pub attempts: u32,
    pub next_retry_unix_ms: u64,
    pub last_error: Option<String>,
    pub active_slot: Option<String>,
    pub previous_slot: Option<String>,
    pub blue_sha: Option<String>,
    pub green_sha: Option<String>,
    pub switched: bool,
}

/// Managed-only intent log; the outer active_slot/deployed_sha remain last-good.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ManagedJournal {
    pub version: u32,
    pub stage: String,
    pub candidate_slot: Option<String>,
    pub candidate_sha: Option<String>,
    pub failed_sha: Option<String>,
    pub cleanup_slot: Option<String>,
}
impl Default for ManagedJournal {
    fn default() -> Self {
        Self {
            version: 1,
            stage: "ready".into(),
            candidate_slot: None,
            candidate_sha: None,
            failed_sha: None,
            cleanup_slot: None,
        }
    }
}

pub(crate) struct RuntimeStore {
    dir: PathBuf,
    _lock: File,
}

impl Drop for RuntimeStore {
    fn drop(&mut self) {
        // Concurrent process spawning can briefly inherit this descriptor between
        // fork and exec despite CLOEXEC. Release the owner's lock explicitly so
        // that such a child cannot prolong the lifetime after the store is dropped.
        unsafe { libc::flock(self._lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn reject_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("runtime path must not be a symlink: {}", path.display())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("inspect {}", path.display())),
    }
}

impl RuntimeStore {
    /// `path` is a dedicated directory under the resolved Git administrative dir.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        reject_symlink(path)?;
        match fs::create_dir(path) {
            Ok(()) => fs::set_permissions(path, fs::Permissions::from_mode(0o700))?,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err).context("create runtime directory"),
        }
        reject_symlink(path)?;
        if !fs::metadata(path)?.is_dir() {
            bail!("runtime path is not a directory");
        }
        let lock_path = path.join("instance.lock");
        reject_symlink(&lock_path)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&lock_path)
            .context("open instance lock")?;
        if !lock.metadata()?.is_file() {
            bail!("instance lock is not a regular file");
        }
        // flock is associated with this open file description; closing it releases
        // the lock even when the agent crashes. Never delete the lock file.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("another git-sync instance holds the runtime lock");
        }
        Ok(Self {
            dir: path.to_path_buf(),
            _lock: lock,
        })
    }

    pub(crate) fn load(&self) -> Result<DeploymentState> {
        let path = self.dir.join("state.yaml");
        reject_symlink(&path)?;
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(DeploymentState::default());
            }
            Err(err) => return Err(err).context("read deployment state"),
        };
        if !file.metadata()?.is_file() {
            bail!("deployment state is not a regular file");
        }
        let value: serde_yaml::Value = serde_yaml::from_reader(file)
            .context("corrupt deployment state; manual recovery required")?;
        if !value.is_mapping() {
            bail!("deployment state must contain a YAML mapping; manual recovery required");
        }
        serde_yaml::from_value(value).context("invalid deployment state; manual recovery required")
    }

    pub(crate) fn save(&self, state: &DeploymentState) -> Result<()> {
        reject_symlink(&self.dir)?;
        let path = self.dir.join("state.yaml");
        reject_symlink(&path)?;
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let (temp, mut file) = loop {
            let temp = self.dir.join(format!(
                ".state-{}-{}.tmp",
                std::process::id(),
                SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temp)
            {
                Ok(file) => break (temp, file),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err).context("create temporary deployment state"),
            }
        };
        let result = (|| -> Result<()> {
            file.write_all(serde_yaml::to_string(state)?.as_bytes())?;
            file.sync_all().context("flush deployment state")?;
            reject_symlink(&path)?;
            fs::rename(&temp, &path).context("replace deployment state")?;
            File::open(&self.dir)?
                .sync_all()
                .context("flush runtime directory")?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// Attempt 1 waits `initial_ms`; multiplication saturates before applying the cap.
pub(crate) fn retry_delay_ms(attempt: u32, initial_ms: u64, maximum_ms: u64) -> u64 {
    initial_ms
        .saturating_mul(
            1u64.checked_shl(attempt.saturating_sub(1))
                .unwrap_or(u64::MAX),
        )
        .min(maximum_ms)
}

pub(crate) fn retry_due(state: &DeploymentState, now_unix_ms: u64) -> bool {
    now_unix_ms >= state.next_retry_unix_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "git-sync-state-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn runtime(&self) -> PathBuf {
            self.0.join("runtime")
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    #[test]
    fn persists_and_replaces_atomically() {
        let temp = Temp::new();
        let store = RuntimeStore::open(&temp.runtime()).unwrap();
        assert_eq!(store.load().unwrap(), DeploymentState::default());
        let mut state = DeploymentState {
            target_sha: Some("abc".into()),
            phase: Phase::Deploying,
            ..Default::default()
        };
        store.save(&state).unwrap();
        assert_eq!(store.load().unwrap(), state);
        state.phase = Phase::Complete;
        store.save(&state).unwrap();
        assert_eq!(store.load().unwrap(), state);
        assert_eq!(
            fs::metadata(temp.runtime().join("state.yaml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(temp.runtime()).unwrap().count(), 2);
    }
    #[test]
    fn corrupt_state_fails_closed() {
        let temp = Temp::new();
        let store = RuntimeStore::open(&temp.runtime()).unwrap();
        for data in ["[broken", "", "null", "phase: imaginary", "unknown: true"] {
            fs::write(temp.runtime().join("state.yaml"), data).unwrap();
            assert!(store.load().is_err(), "{data:?}");
        }
    }
    #[test]
    fn lock_excludes_second_open_and_releases_on_drop() {
        let temp = Temp::new();
        let store = RuntimeStore::open(&temp.runtime()).unwrap();
        assert!(RuntimeStore::open(&temp.runtime()).is_err());
        drop(store);
        assert!(RuntimeStore::open(&temp.runtime()).is_ok());
    }
    #[test]
    fn rejects_symlink_paths() {
        let temp = Temp::new();
        let target = temp.0.join("target");
        fs::create_dir(&target).unwrap();
        symlink(&target, temp.runtime()).unwrap();
        assert!(RuntimeStore::open(&temp.runtime()).is_err());
        fs::remove_file(temp.runtime()).unwrap();
        fs::create_dir(temp.runtime()).unwrap();
        symlink(temp.0.join("missing"), temp.runtime().join("instance.lock")).unwrap();
        assert!(RuntimeStore::open(&temp.runtime()).is_err());
        fs::remove_file(temp.runtime().join("instance.lock")).unwrap();
        let store = RuntimeStore::open(&temp.runtime()).unwrap();
        symlink(temp.0.join("missing"), temp.runtime().join("state.yaml")).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&DeploymentState::default()).is_err());
    }
    #[test]
    fn bounded_exponential_backoff() {
        assert_eq!(retry_delay_ms(0, 100, 1000), 100);
        assert_eq!(retry_delay_ms(1, 100, 1000), 100);
        assert_eq!(retry_delay_ms(3, 100, 1000), 400);
        assert_eq!(retry_delay_ms(u32::MAX, 100, 1000), 1000);
        assert_eq!(retry_delay_ms(65, u64::MAX, 1000), 1000);
        let state = DeploymentState {
            next_retry_unix_ms: 123,
            ..Default::default()
        };
        assert!(!retry_due(&state, 122));
        assert!(retry_due(&state, 123));
    }
}
