//! Conservative provisioning: never operate on the caller's checkout.
use crate::{
    command_runner,
    managed_config::ManagedConfig,
    managed_layout::{
        ManagedLayout, ownership_marker, private_if_present, read_private, reject_symlinks,
    },
    runtime_state::RuntimeStore,
};
use anyhow::{Context, Result, bail};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) struct PreparedProject {
    pub(crate) layout: ManagedLayout,
    pub(crate) config: ManagedConfig,
    pub(crate) initial_sha: String,
    pub(crate) store: RuntimeStore,
}

pub(crate) fn prepare(path: &Path, config: &ManagedConfig) -> Result<PreparedProject> {
    prepare_layout(ManagedLayout::from_config_path(path)?, config)
}

fn prepare_layout(layout: ManagedLayout, config: &ManagedConfig) -> Result<PreparedProject> {
    config.validate()?;
    for ancestor in layout.source_config.ancestors().skip(1) {
        if ancestor.join(".git").is_file() || ancestor.join(".git/HEAD").is_file() {
            for dir in [
                &layout.config_dir,
                &layout.data_dir,
                &layout.state_dir,
                &layout.runtime_dir,
            ] {
                if dir.starts_with(ancestor) {
                    bail!("managed directories must be outside the original checkout");
                }
            }
            break;
        }
    }
    let marker = ownership_marker(&layout.source_config);
    // Validate every existing project directory before claiming any of them.
    for dir in [
        &layout.config_dir,
        &layout.data_dir,
        &layout.state_dir,
        &layout.runtime_dir,
    ] {
        reject_symlinks(dir)?;
        private_if_present(dir)?;
        if dir.exists() {
            let ownership = dir.join("ownership");
            if ownership.exists() {
                if read_private(&ownership)? != marker {
                    bail!("managed ownership/provenance mismatch");
                }
            } else if fs::read_dir(dir)?.next().is_some() {
                bail!("refusing existing unowned managed directory; manual recovery required");
            }
        }
    }
    for dir in [
        &layout.config_dir,
        &layout.data_dir,
        &layout.state_dir,
        &layout.runtime_dir,
    ] {
        private_dirs(dir)?;
    }
    let lifetime_lock = RuntimeStore::open(&layout.state_dir)?;
    let effective = if layout.managed_config.exists() {
        ManagedConfig::parse(&read_private(&layout.managed_config)?)?
    } else {
        config.clone()
    };
    let git = Git {
        timeout: Duration::from_secs(effective.timeouts.git_secs),
    };
    if layout.repository.exists() {
        validate_repository(&git, &layout, &effective)?;
    }
    for slot in [&layout.blue, &layout.green] {
        reject_symlinks(slot)?;
        if slot.exists() {
            validate_slot(&git, &layout, slot)?;
        }
    }
    // A concurrent initializer may have completed since the first inspection.
    for dir in [
        &layout.config_dir,
        &layout.data_dir,
        &layout.state_dir,
        &layout.runtime_dir,
    ] {
        let ownership = dir.join("ownership");
        if ownership.exists() {
            if read_private(&ownership)? != marker {
                bail!("managed ownership/provenance mismatch");
            }
        } else {
            atomic_new(&ownership, marker.as_bytes())?;
        }
    }
    if !layout.managed_config.exists() {
        atomic_new(
            &layout.managed_config,
            serde_yaml::to_string(config)?.as_bytes(),
        )?;
    }
    let sha_path = layout.data_dir.join("initial-sha");
    let initial_sha = if layout.repository.exists() {
        validate_repository(&git, &layout, &effective)?;
        let sha = read_private(&sha_path).context(
            "incomplete repository initialization; manual recovery required (no files were reset)",
        )?;
        validate_sha(&sha)?;
        git.run(
            &layout.repository,
            &[
                "cat-file".into(),
                "-e".into(),
                format!("{sha}^{{commit}}").into(),
            ],
        )?;
        sha
    } else {
        if layout.blue.exists() || layout.green.exists() || sha_path.exists() {
            bail!("inconsistent managed repository; manual recovery required");
        }
        git.run(
            &layout.data_dir,
            &[
                "init".into(),
                "--bare".into(),
                layout.repository.as_os_str().into(),
            ],
        )?;
        git.run(
            &layout.repository,
            &[
                "remote".into(),
                "add".into(),
                "origin".into(),
                effective.repository.url.clone().into(),
            ],
        )?;
        git.run(
            &layout.repository,
            &[
                "fetch".into(),
                "--no-tags".into(),
                "origin".into(),
                format!("refs/heads/{}", effective.repository.branch).into(),
            ],
        )?;
        let sha = git
            .run(
                &layout.repository,
                &[
                    "rev-parse".into(),
                    "--verify".into(),
                    "FETCH_HEAD^{commit}".into(),
                ],
            )?
            .trim()
            .to_owned();
        validate_sha(&sha)?;
        atomic_new(&sha_path, sha.as_bytes())?;
        sha
    };
    for slot in [&layout.blue, &layout.green] {
        if !slot.exists() {
            if layout.state_dir.join("state.yaml").exists() {
                bail!("missing managed slot with deployment state; manual recovery required");
            }
            git.run(
                &layout.repository,
                &[
                    "worktree".into(),
                    "add".into(),
                    "--detach".into(),
                    slot.as_os_str().into(),
                    initial_sha.clone().into(),
                ],
            )?;
        }
        validate_slot(&git, &layout, slot)?;
    }
    Ok(PreparedProject {
        layout,
        config: effective,
        initial_sha,
        store: lifetime_lock,
    })
}

fn slot_path<'a>(project: &'a PreparedProject, slot: &str) -> Result<&'a Path> {
    match slot {
        "blue" => Ok(&project.layout.blue),
        "green" => Ok(&project.layout.green),
        _ => bail!("invalid managed slot"),
    }
}

fn validated_git(project: &PreparedProject) -> Result<Git> {
    let git = Git {
        timeout: Duration::from_secs(project.config.timeouts.git_secs),
    };
    let marker = ownership_marker(&project.layout.source_config);
    for dir in [
        &project.layout.config_dir,
        &project.layout.data_dir,
        &project.layout.state_dir,
        &project.layout.runtime_dir,
    ] {
        reject_symlinks(dir)?;
        private_if_present(dir)?;
        if read_private(&dir.join("ownership"))? != marker {
            bail!("managed ownership/provenance mismatch");
        }
    }
    validate_repository(&git, &project.layout, &project.config)?;
    Ok(git)
}

const TARGET_REF: &str = "refs/heads/git-sync-target";

/// Fetch explicitly into a branch ref so Git rejects rewinds even when the
/// previous fetched commit failed deployment. Never reuse a cached ref on failure.
pub(crate) fn fetch_target(project: &PreparedProject) -> Result<String> {
    let git = validated_git(project)?;
    git.run(
        &project.layout.repository,
        &[
            "fetch".into(),
            "--no-tags".into(),
            "--no-recurse-submodules".into(),
            "origin".into(),
            format!(
                "refs/heads/{}:{TARGET_REF}",
                project.config.repository.branch
            )
            .into(),
        ],
    )?;
    let sha = git
        .run(
            &project.layout.repository,
            &[
                "rev-parse".into(),
                "--verify".into(),
                format!("{TARGET_REF}^{{commit}}").into(),
            ],
        )?
        .trim()
        .to_owned();
    validate_sha(&sha)?;
    Ok(sha)
}

pub(crate) fn slot_head(project: &PreparedProject, slot: &str) -> Result<String> {
    let path = slot_path(project, slot)?;
    let git = validated_git(project)?;
    validate_slot(&git, &project.layout, path)?;
    let sha = git
        .run(path, &["rev-parse".into(), "HEAD".into()])?
        .trim()
        .to_owned();
    validate_sha(&sha)?;
    Ok(sha)
}

/// Update only the caller's inactive slot. Preserve build outputs and other
/// untracked files; reject dirty tracked files and every target-path collision.
/// The deployment coordinator must stop the candidate process before calling.
pub(crate) fn prepare_candidate(
    project: &PreparedProject,
    active_slot: &str,
    slot: &str,
    target: &str,
) -> Result<()> {
    slot_path(project, active_slot)?;
    let path = slot_path(project, slot)?;
    if slot == active_slot {
        bail!("cannot prepare active managed slot");
    }
    validate_sha(target)?;
    let git = validated_git(project)?;
    validate_slot(&git, &project.layout, slot_path(project, active_slot)?)?;
    validate_slot(&git, &project.layout, path)?;
    let active_head = slot_head(project, active_slot)?;
    git.run(
        &project.layout.repository,
        &[
            "merge-base".into(),
            "--is-ancestor".into(),
            active_head.into(),
            target.into(),
        ],
    )
    .context("managed target must descend from the active commit")?;
    git.run(
        &project.layout.repository,
        &[
            "cat-file".into(),
            "-e".into(),
            format!("{target}^{{commit}}").into(),
        ],
    )?;
    let flags = git.run(path, &["ls-files".into(), "-v".into(), "-z".into()])?;
    if flags
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .any(|entry| !entry.starts_with("H "))
    {
        bail!("candidate has unsupported index flags; manual recovery required");
    }
    if !git
        .run(
            path,
            &[
                "status".into(),
                "--porcelain".into(),
                "--untracked-files=no".into(),
            ],
        )?
        .is_empty()
    {
        bail!("candidate has tracked changes; manual recovery required");
    }
    let tree = git.run(
        &project.layout.repository,
        &["ls-tree".into(), "-r".into(), "-z".into(), target.into()],
    )?;
    let mut targets = Vec::new();
    for entry in tree.split('\0').filter(|entry| !entry.is_empty()) {
        let (metadata, name) = entry.split_once('\t').context("invalid Git tree")?;
        if metadata.starts_with("160000 ") {
            bail!("managed submodules are unsupported");
        }
        targets.push(Path::new(name));
    }
    let untracked = git.run(path, &["ls-files".into(), "--others".into(), "-z".into()])?;
    for name in untracked.split('\0').filter(|name| !name.is_empty()) {
        let name = Path::new(name);
        if targets
            .iter()
            .any(|target| target.starts_with(name) || name.starts_with(target))
        {
            bail!("candidate untracked file collides with target; manual recovery required");
        }
    }
    git.run(path, &["reset".into(), "--keep".into(), target.into()])?;
    validate_slot(&git, &project.layout, path)
}

fn validate_sha(sha: &str) -> Result<()> {
    if ![40, 64].contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("invalid initial commit identity");
    }
    Ok(())
}
fn validate_repository(git: &Git, layout: &ManagedLayout, config: &ManagedConfig) -> Result<()> {
    reject_symlinks(&layout.repository)?;
    for entry in ["config", "HEAD", "objects", "refs", "worktrees"] {
        reject_symlinks(&layout.repository.join(entry))?;
    }
    if git
        .run(
            &layout.repository,
            &["rev-parse".into(), "--is-bare-repository".into()],
        )?
        .trim()
        != "true"
    {
        bail!("managed repository is not bare");
    }
    if git
        .run(
            &layout.repository,
            &["remote".into(), "get-url".into(), "origin".into()],
        )?
        .trim()
        != config.repository.url
    {
        bail!("managed repository origin mismatch");
    }
    Ok(())
}
fn validate_slot(git: &Git, layout: &ManagedLayout, slot: &Path) -> Result<()> {
    reject_symlinks(slot)?;
    reject_symlinks(&slot.join(".git"))?;
    let link =
        fs::read_to_string(slot.join(".git")).context("existing slot is not a linked worktree")?;
    let admin = PathBuf::from(
        link.strip_suffix('\n')
            .unwrap_or(&link)
            .strip_prefix("gitdir: ")
            .context("invalid worktree gitdir")?,
    );
    reject_symlinks(&admin)?;
    for entry in ["HEAD", "gitdir", "commondir", "index", "config.worktree"] {
        reject_symlinks(&admin.join(entry))?;
    }
    let canonical_repo = fs::canonicalize(&layout.repository)?;
    if !fs::canonicalize(&admin)?.starts_with(canonical_repo.join("worktrees"))
        || fs::read_to_string(admin.join("gitdir"))?
            .strip_suffix('\n')
            .context("invalid worktree backlink")?
            != slot
                .join(".git")
                .to_str()
                .context("non UTF-8 worktree path unsupported")?
    {
        bail!("worktree ownership mismatch");
    }
    let common = git.run(
        slot,
        &[
            "rev-parse".into(),
            "--path-format=absolute".into(),
            "--git-common-dir".into(),
        ],
    )?;
    if fs::canonicalize(common.strip_suffix('\n').unwrap_or(&common))? != canonical_repo {
        bail!("slot does not share managed object store");
    }
    let head = fs::read_to_string(admin.join("HEAD"))?;
    validate_sha(head.trim()).context("managed worktree must have detached HEAD")?;
    let tree = git.run(slot, &["ls-tree".into(), "-r".into(), "HEAD".into()])?;
    if tree.lines().any(|line| line.starts_with("160000 ")) {
        bail!("managed submodules are unsupported");
    }
    Ok(())
}
struct Git {
    timeout: Duration,
}
impl Git {
    fn run(&self, cwd: &Path, args: &[OsString]) -> Result<String> {
        let mut safe = vec![
            "-c".into(),
            "core.hooksPath=/dev/null".into(),
            "-c".into(),
            "protocol.ext.allow=never".into(),
        ];
        safe.extend_from_slice(args);
        let remove: Vec<OsString> = std::env::vars_os()
            .map(|(key, _)| key)
            .filter(|key| {
                use std::os::unix::ffi::OsStrExt;
                key.as_bytes().starts_with(b"GIT_")
                    && ![
                        "GIT_SSH",
                        "GIT_SSH_COMMAND",
                        "GIT_SSH_VARIANT",
                        "GIT_ASKPASS",
                    ]
                    .iter()
                    .any(|allowed| key == OsStr::new(allowed))
            })
            .collect();
        let out = command_runner::run_with_env_removed(OsStr::new("git"), &safe, cwd, self.timeout, &[("GIT_TERMINAL_PROMPT".into(), "0".into())], &remove).map_err(|_| anyhow::anyhow!("managed Git operation failed (details suppressed to protect repository credentials)"))?;
        if out.stdout_truncated || !out.stdout_valid_utf8 {
            bail!("invalid or oversized Git output");
        }
        Ok(out.stdout)
    }
}
fn private_dirs(path: &Path) -> Result<()> {
    reject_symlinks(path)?;
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        private_dirs(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    private_if_present(path)
}
fn atomic_new(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    reject_symlinks(path)?;
    if path.exists() {
        bail!("refusing to overwrite managed file");
    }
    let temp = path.with_extension(format!(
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
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        // link provides atomic no-replace publication even if another writer races.
        fs::hard_link(&temp, path)?;
        fs::remove_file(&temp)?;
        File::open(path.parent().context("managed parent")?)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::Command,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        root: PathBuf,
        config: ManagedConfig,
    }
    impl Fixture {
        fn commit(&self, path: &str, contents: &str) {
            let source = self.root.join("source");
            fs::write(source.join(path), contents).unwrap();
            for args in [vec!["add", path], vec!["commit", "-m", "update"]] {
                assert!(
                    Command::new("git")
                        .args(args)
                        .current_dir(&source)
                        .output()
                        .unwrap()
                        .status
                        .success()
                );
            }
        }
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "managed-provision-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            let repo = root.join("source");
            fs::create_dir(&repo).unwrap();
            for args in [
                vec!["init", "-b", "main"],
                vec!["config", "user.name", "Test"],
                vec!["config", "user.email", "test@example.org"],
            ] {
                assert!(
                    Command::new("git")
                        .env_remove("GIT_DIR")
                        .env_remove("GIT_INDEX_FILE")
                        .args(args)
                        .current_dir(&repo)
                        .output()
                        .unwrap()
                        .status
                        .success()
                );
            }
            fs::write(repo.join("tracked"), "initial").unwrap();
            assert!(
                Command::new("git")
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_INDEX_FILE")
                    .args(["add", "tracked"])
                    .current_dir(&repo)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            assert!(
                Command::new("git")
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_INDEX_FILE")
                    .args(["commit", "-m", "initial"])
                    .current_dir(&repo)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            let config = ManagedConfig::parse(&format!("version: 2\nrepository:\n  url: {}\n  branch: main\napp:\n  command: [true]\n  healthcheck: /health\nhttp:\n  listen: 127.0.0.1:8080\n", repo.display()).replace("[true]", "['true']")).unwrap();
            fs::write(
                root.join("original.yaml"),
                serde_yaml::to_string(&config).unwrap(),
            )
            .unwrap();
            Self { root, config }
        }
        fn layout(&self) -> ManagedLayout {
            ManagedLayout::with_environment(&self.root.join("original.yaml"), |key| {
                (key == "HOME").then(|| self.root.as_os_str().to_owned())
            })
            .unwrap()
        }
        fn prepare(&self) -> Result<PreparedProject> {
            prepare_layout(self.layout(), &self.config)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
    #[test]
    fn history_rewrites_and_hidden_index_edits_are_rejected() {
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        f.commit("tracked", "next");
        let target = fetch_target(&p).unwrap();
        prepare_candidate(&p, "blue", "green", &target).unwrap();
        assert!(prepare_candidate(&p, "green", "blue", &p.initial_sha).is_err());
        for flag in ["--assume-unchanged", "--skip-worktree"] {
            assert!(
                Command::new("git")
                    .args(["update-index", flag, "tracked"])
                    .current_dir(&p.layout.blue)
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
            fs::write(p.layout.blue.join("tracked"), "hidden edit").unwrap();
            assert!(prepare_candidate(&p, "green", "blue", &target).is_err());
            assert_eq!(
                fs::read_to_string(p.layout.blue.join("tracked")).unwrap(),
                "hidden edit"
            );
        }
    }
    #[test]
    fn deployment_state_prevents_recreating_missing_slot() {
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        p.store
            .save(&crate::runtime_state::DeploymentState::default())
            .unwrap();
        let green = p.layout.green.clone();
        drop(p);
        fs::remove_dir_all(&green).unwrap();
        assert!(f.prepare().is_err());
        assert!(!green.exists());
    }
    #[test]
    fn fetch_prepare_preserves_active_outputs_and_accepts_restart() {
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        let original = slot_head(&p, "blue").unwrap();
        f.commit("tracked", "new");
        let target = fetch_target(&p).unwrap();
        assert_ne!(target, original);
        fs::write(p.layout.green.join("output"), "build output").unwrap();
        assert!(prepare_candidate(&p, "blue", "blue", &target).is_err());
        prepare_candidate(&p, "blue", "green", &target).unwrap();
        assert_eq!(slot_head(&p, "blue").unwrap(), original);
        assert_eq!(slot_head(&p, "green").unwrap(), target);
        assert_eq!(
            fs::read_to_string(p.layout.green.join("output")).unwrap(),
            "build output"
        );
        drop(p);
        let p = f.prepare().unwrap();
        assert_eq!(slot_head(&p, "green").unwrap(), target);
    }
    #[test]
    fn collisions_dirty_and_foreign_slots_fail_before_mutation() {
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        f.commit("output", "remote output");
        let target = fetch_target(&p).unwrap();
        fs::write(p.layout.green.join("output"), "local output").unwrap();
        assert!(prepare_candidate(&p, "blue", "green", &target).is_err());
        assert_eq!(
            fs::read_to_string(p.layout.green.join("output")).unwrap(),
            "local output"
        );
        fs::remove_file(p.layout.green.join("output")).unwrap();
        fs::write(p.layout.green.join("tracked"), "local edit").unwrap();
        assert!(prepare_candidate(&p, "blue", "green", &target).is_err());
        fs::write(p.layout.green.join(".git"), "foreign").unwrap();
        assert!(prepare_candidate(&p, "blue", "green", &target).is_err());
        assert_eq!(slot_head(&p, "blue").unwrap(), p.initial_sha);
    }
    #[test]
    fn fetch_rewind_rejects_replaying_an_earlier_failed_target() {
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        let a = fetch_target(&p).unwrap();
        f.commit("tracked", "B");
        let b = fetch_target(&p).unwrap();
        f.commit("tracked", "C");
        let c = fetch_target(&p).unwrap();
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert!(
            Command::new("git")
                .args(["reset", "--hard", &b])
                .current_dir(f.root.join("source"))
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(fetch_target(&p).is_err());
        let git = validated_git(&p).unwrap();
        assert_eq!(
            git.run(
                &p.layout.repository,
                &["rev-parse".into(), TARGET_REF.into()]
            )
            .unwrap()
            .trim(),
            c
        );
        assert_eq!(slot_head(&p, "blue").unwrap(), a);
    }
    #[test]
    fn fetch_missing_branch_does_not_reuse_previous_target() {
        let f = Fixture::new();
        let mut p = f.prepare().unwrap();
        fetch_target(&p).unwrap();
        p.config.repository.branch = "missing".into();
        assert!(fetch_target(&p).is_err());
        p.config.repository.branch = "main".into();
        fs::rename(f.root.join("source"), f.root.join("source-away")).unwrap();
        assert!(fetch_target(&p).is_err());
    }
    #[test]
    fn shared_detached_idempotent_preserves_every_checkout() {
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        fs::write(p.layout.blue.join("local"), "keep").unwrap();
        fs::write(f.root.join("source/tracked"), "user change").unwrap();
        let sha = p.initial_sha.clone();
        let managed_contents = fs::read(&p.layout.managed_config).unwrap();
        assert!(
            f.prepare().is_err(),
            "lifetime lock must exclude concurrent init"
        );
        drop(p);
        let p = f.prepare().unwrap();
        assert_eq!(sha, p.initial_sha);
        assert_eq!(
            managed_contents,
            fs::read(&p.layout.managed_config).unwrap()
        );
        assert_eq!(
            fs::read_to_string(p.layout.blue.join("local")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_to_string(f.root.join("source/tracked")).unwrap(),
            "user change"
        );
        let mapped = ManagedLayout::with_environment(&p.layout.managed_config, |key| {
            (key == "HOME").then(|| f.root.as_os_str().to_owned())
        })
        .unwrap();
        assert_eq!(mapped.project_id, p.layout.project_id);
        assert!(p.layout.repository.join("objects").is_dir());
        assert!(p.layout.blue.join(".git").is_file());
    }
    #[test]
    fn refuses_wrong_marker_foreign_slot_and_symlink() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        let marker = p.layout.data_dir.join("ownership");
        let slot = p.layout.green.clone();
        drop(p);
        fs::write(&marker, "foreign").unwrap();
        assert!(f.prepare().is_err());
        fs::write(&marker, ownership_marker(&f.layout().source_config)).unwrap();
        fs::write(slot.join(".git"), "foreign").unwrap();
        assert!(f.prepare().is_err());
        let f2 = Fixture::new();
        let layout = f2.layout();
        private_dirs(&layout.config_dir).unwrap();
        symlink(
            f2.root.join("original.yaml"),
            layout.config_dir.join("ownership"),
        )
        .unwrap();
        assert!(f2.prepare().is_err());
    }
    #[test]
    fn git_environment_cannot_redirect_provisioning() {
        if std::env::var_os("MANAGED_ENV_CHILD").is_some() {
            let f = Fixture::new();
            f.prepare().unwrap();
            assert!(!Path::new(&std::env::var_os("GIT_INDEX_FILE").unwrap()).exists());
            return;
        }
        let f = Fixture::new();
        let foreign = f.root.join("source/.git");
        let index = f.root.join("foreign-index");
        let before = fs::read(foreign.join("HEAD")).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "managed_provision::tests::git_environment_cannot_redirect_provisioning",
                "--nocapture",
            ])
            .env("MANAGED_ENV_CHILD", "1")
            .env("GIT_DIR", &foreign)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(before, fs::read(foreign.join("HEAD")).unwrap());
        assert!(!index.exists());
    }
    #[test]
    fn unsafe_metadata_and_incomplete_repository_fail_without_reset() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let p = f.prepare().unwrap();
        let config = p.layout.managed_config.clone();
        let sha = p.layout.data_dir.join("initial-sha");
        let local = p.layout.blue.join("untracked");
        fs::write(&local, "preserve").unwrap();
        drop(p);
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.prepare().is_err());
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_file(sha).unwrap();
        assert!(f.prepare().is_err());
        assert_eq!(fs::read_to_string(local).unwrap(), "preserve");
    }
}
