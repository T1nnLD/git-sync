//! Read-only managed layout planning. Identity belongs to the canonical original
//! config path (including raw non-UTF-8 bytes), not YAML contents. Managed copies
//! recover that identity only from private, ownership-checked provenance.
//! FNV-1a-128 is a versioned deterministic identifier, not a security digest.
use anyhow::{Context, Result, bail};
#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, PermissionsExt},
};
use std::{
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
};

#[derive(Debug)]
pub(crate) struct ManagedLayout {
    pub(crate) project_id: String,
    pub(crate) source_config: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) state_dir: PathBuf,
    pub(crate) runtime_dir: PathBuf,
    pub(crate) managed_config: PathBuf,
    /// One bare repository/object store; slots are detached linked worktrees.
    pub(crate) repository: PathBuf,
    pub(crate) blue: PathBuf,
    pub(crate) green: PathBuf,
    pub(crate) proxy_config: PathBuf,
}

impl ManagedLayout {
    pub(crate) fn from_config_path(path: &Path) -> Result<Self> {
        Self::with_environment(path, |name| std::env::var_os(name))
    }

    pub(crate) fn with_environment(
        path: &Path,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self> {
        let mut source_config =
            fs::canonicalize(path).context("cannot resolve source config path")?;
        if !source_config.is_file() {
            bail!("source config must be a regular file");
        }
        let home = || -> Result<PathBuf> {
            let home = env("HOME")
                .filter(|v| !v.is_empty())
                .context("HOME is required for XDG fallback")?;
            absolute_root(PathBuf::from(home))
        };
        let root = |name: &str, suffix: &str| -> Result<PathBuf> {
            match env(name).filter(|v| !v.is_empty()) {
                Some(value) => absolute_root(PathBuf::from(value)),
                None => absolute_root(home()?.join(suffix)),
            }
        };
        let config_root = root("XDG_CONFIG_HOME", ".config")?.join("git-sync-rs");
        if source_config.starts_with(&config_root) {
            let dir = source_config.parent().context("managed config parent")?;
            private_if_present(dir)?;
            let marker = read_private(&dir.join("ownership"))?;
            let original = original_from_marker(&marker)?;
            let expected = ownership_marker(&original);
            if marker != expected
                || source_config != config_root.join(project_id(&original)).join("config.yaml")
            {
                bail!("managed config provenance mismatch");
            }
            source_config = original;
        }
        let project_id = project_id(&source_config);
        let config_dir = config_root.join(&project_id);
        let data_dir = root("XDG_DATA_HOME", ".local/share")?
            .join("git-sync-rs")
            .join(&project_id);
        let state_dir = root("XDG_STATE_HOME", ".local/state")?
            .join("git-sync-rs")
            .join(&project_id);
        let runtime_dir = match env("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(value) => {
                let base = absolute_root(PathBuf::from(value))?;
                private_if_present(&base)?;
                base.join("git-sync-rs").join(&project_id)
            }
            None => state_dir.join("runtime"),
        };
        let layout = Self {
            managed_config: config_dir.join("config.yaml"),
            repository: data_dir.join("repository.git"),
            blue: data_dir.join("blue"),
            green: data_dir.join("green"),
            proxy_config: runtime_dir.join("proxy/nginx.conf"),
            project_id,
            source_config,
            config_dir,
            data_dir,
            state_dir,
            runtime_dir,
        };
        for dir in [
            &layout.config_dir,
            &layout.data_dir,
            &layout.state_dir,
            &layout.runtime_dir,
        ] {
            absolute_root(dir.clone())?;
            // The shared application namespace is also owned by this tool.
            if let Some(namespace) = dir.parent() {
                private_if_present(namespace)?;
            }
            private_if_present(dir)?;
        }
        for path in [
            &layout.managed_config,
            &layout.repository,
            &layout.blue,
            &layout.green,
            &layout.proxy_config,
        ] {
            reject_symlinks(path)?;
        }
        Ok(layout)
    }
}

fn project_id(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = path.as_os_str().as_bytes();
    #[cfg(not(unix))]
    let bytes = path.as_os_str().as_encoded_bytes();
    let mut hash = 0x6c62272e07bb014262b821756295c58du128;
    for byte in bytes {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(0x1000000000000000000013b);
    }
    format!("v1-{hash:032x}")
}

fn absolute_root(path: PathBuf) -> Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("managed directory roots must be absolute and contain no parent traversal");
    }
    reject_symlinks(&path)?;
    Ok(path)
}

pub(crate) fn reject_symlinks(path: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => bail!("managed path contains a symlink"),
            Ok(meta) if current != path && !meta.is_dir() => {
                bail!("managed path ancestor is not a directory")
            }
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e).context("cannot inspect managed directory"),
        }
    }
    Ok(())
}

pub(crate) fn private_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() {
                bail!("managed directory is not a directory");
            }
            #[cfg(unix)]
            if meta.uid() != unsafe { libc::geteuid() } || meta.permissions().mode() & 0o077 != 0 {
                bail!(
                    "existing managed directory must be owned by the current user and private (0700)"
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(e).context("cannot inspect managed directory permissions"),
    }
    Ok(())
}

/// Versioned provenance preserves the original path's raw Unix bytes.
pub(crate) fn ownership_marker(path: &Path) -> String {
    let hex: String = path
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!(
        "git-sync-managed-v1\n{}\n{}\n{hex}\n",
        project_id(path),
        unsafe { libc::geteuid() }
    )
}
fn original_from_marker(marker: &str) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let parts: Vec<_> = marker.lines().collect();
    if parts.len() != 4 || parts[0] != "git-sync-managed-v1" || parts[3].len() % 2 != 0 {
        bail!("invalid managed provenance");
    }
    let bytes: Result<Vec<u8>, _> = parts[3]
        .as_bytes()
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap_or(""), 16))
        .collect();
    let path = PathBuf::from(OsString::from_vec(
        bytes.context("invalid provenance path")?,
    ));
    if !path.is_absolute() {
        bail!("invalid provenance path");
    }
    Ok(path)
}
pub(crate) fn read_private(path: &Path) -> Result<String> {
    use std::os::unix::fs::OpenOptionsExt;
    reject_symlinks(path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.permissions().mode() & 0o077 != 0
        || meta.nlink() != 1
        || meta.len() > 1024 * 1024
    {
        bail!("managed file must be private, owned and regular");
    }
    use std::io::Read;
    let mut text = String::new();
    file.take(1024 * 1024 + 1).read_to_string(&mut text)?;
    if text.len() > 1024 * 1024 {
        bail!("managed file exceeds size limit");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "managed-layout-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("original.yaml"), "secret YAML never hashed").unwrap();
            Self(path)
        }
        fn plan(&self, overrides: &[(&str, OsString)]) -> Result<ManagedLayout> {
            ManagedLayout::with_environment(&self.0.join("original.yaml"), |key| {
                overrides
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.clone())
                    .or_else(|| (key == "HOME").then(|| self.0.as_os_str().to_owned()))
            })
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    #[test]
    fn identity_and_fallback_are_stable_and_read_only() {
        let f = Fixture::new();
        let a = f.plan(&[]).unwrap();
        fs::write(f.0.join("original.yaml"), "changed secret").unwrap();
        let b = f.plan(&[("XDG_CONFIG_HOME", OsString::new())]).unwrap();
        assert_eq!(a.project_id, b.project_id);
        assert!(a.config_dir.starts_with(f.0.join(".config/git-sync-rs")));
        assert!(a.data_dir.starts_with(f.0.join(".local/share/git-sync-rs")));
        assert_eq!(a.runtime_dir, a.state_dir.join("runtime"));
        assert!(!a.data_dir.exists());
        assert_ne!(a.project_id, Fixture::new().plan(&[]).unwrap().project_id);
    }
    #[test]
    fn rejects_relative_or_traversing_roots() {
        let f = Fixture::new();
        for value in ["relative", "/tmp/../unsafe"] {
            assert!(f.plan(&[("XDG_DATA_HOME", value.into())]).is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_and_public_runtime() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        symlink(&f.0, f.0.join("link")).unwrap();
        assert!(
            f.plan(&[("XDG_DATA_HOME", f.0.join("link").into_os_string())])
                .is_err()
        );
        fs::set_permissions(&f.0, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            f.plan(&[("XDG_RUNTIME_DIR", f.0.clone().into_os_string())])
                .is_err()
        );
        fs::set_permissions(&f.0, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            f.plan(&[("XDG_RUNTIME_DIR", f.0.clone().into_os_string())])
                .is_ok()
        );
    }
    #[cfg(unix)]
    #[test]
    fn raw_non_utf8_paths_have_distinct_identity() {
        use std::os::unix::ffi::OsStringExt;
        let a = PathBuf::from(OsString::from_vec(b"/tmp/config-\xff".to_vec()));
        let b = PathBuf::from(OsString::from_vec(b"/tmp/config-\xfe".to_vec()));
        assert_eq!(project_id(&a), project_id(&a));
        assert_ne!(project_id(&a), project_id(&b));
    }

    #[test]
    fn rejects_managed_copy_without_provenance() {
        let f = Fixture::new();
        let layout = f.plan(&[]).unwrap();
        fs::create_dir_all(&layout.config_dir).unwrap();
        fs::write(&layout.managed_config, "version: 2").unwrap();
        let result = ManagedLayout::with_environment(&layout.managed_config, |key| {
            (key == "HOME").then(|| f.0.as_os_str().to_owned())
        });
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn original_symlink_uses_canonical_identity() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let original = f.plan(&[]).unwrap();
        let alias = f.0.join("alias.yaml");
        symlink(&original.source_config, &alias).unwrap();
        let aliased = ManagedLayout::with_environment(&alias, |key| {
            (key == "HOME").then(|| f.0.as_os_str().to_owned())
        })
        .unwrap();
        assert_eq!(original.project_id, aliased.project_id);
    }
    #[test]
    fn private_reads_reject_hardlinks_and_oversized_files() {
        let f = Fixture::new();
        let path = f.0.join("private");
        fs::write(&path, "small").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_private(&path).unwrap(), "small");
        let alias = f.0.join("alias");
        fs::hard_link(&path, &alias).unwrap();
        assert!(read_private(&path).is_err());
        fs::remove_file(alias).unwrap();
        fs::write(&path, vec![b'a'; 1024 * 1024 + 1]).unwrap();
        assert!(read_private(&path).is_err());
    }
}
