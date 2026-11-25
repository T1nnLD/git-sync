use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    root: PathBuf,
    source: PathBuf,
    checkout: PathBuf,
    config: PathBuf,
}
fn command(mut cmd: Command) -> Output {
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if start.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            panic!(
                "command timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
fn checked(cmd: Command) -> Output {
    let out = command(cmd);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}
fn git(repo: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    cmd.current_dir(repo)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    checked(cmd)
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "git-sync-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        git(&source, &["init", "-b", "main"]);
        fs::write(source.join("app.txt"), "old\n").unwrap();
        git(&source, &["add", "."]);
        git(&source, &["commit", "-m", "initial"]);
        let checkout = root.join("checkout");
        git(
            &root,
            &[
                "clone",
                source.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
        );
        let config = root.join("agent.yaml");
        let f = Self {
            root,
            source,
            checkout,
            config,
        };
        f.configure(&[], "");
        f
    }
    fn configure(&self, deploy: &[&str], extra: &str) {
        let values: Vec<_> = deploy
            .iter()
            .map(|s| serde_yaml::Value::String((*s).into()))
            .collect();
        let commands = serde_yaml::to_string(&values).unwrap();
        let indented = commands
            .lines()
            .map(|line| format!("    {line}\n"))
            .collect::<String>();
        fs::write(&self.config, format!("config:\n  branch: main\n  logging:\n    enabled: false\n  deploy:\n{indented}{extra}")).unwrap();
    }
    fn update(&self, name: &str) -> String {
        fs::write(self.source.join(name), "new\n").unwrap();
        git(&self.source, &["add", "."]);
        git(&self.source, &["commit", "-m", "update"]);
        String::from_utf8(git(&self.source, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .into()
    }
    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_git-sync-rs"));
        cmd.current_dir(&self.checkout)
            .arg("-c")
            .arg(&self.config)
            .args(args)
            .env("NO_COLOR", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        command(cmd)
    }
    fn state_path(&self) -> PathBuf {
        self.checkout.join(".git/git-sync-runtime/state.yaml")
    }
    fn state(&self) -> serde_yaml::Value {
        serde_yaml::from_str(&fs::read_to_string(self.state_path()).unwrap()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn invalid_config_is_read_only_and_effective_config_redacts() {
    let f = Fixture::new();
    fs::write(&f.config, "config:\n  branch: main\n  interval: 0\n").unwrap();
    assert!(!f.run(&["--validate-config"]).status.success());
    assert!(!f.checkout.join(".git/git-sync-runtime").exists());
    f.configure(&["printf SUPER_PRIVATE_COMMAND"], "");
    let out = f.run(&["--print-effective-config"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("SUPER_PRIVATE_COMMAND"));
    assert!(!f.state_path().exists());
}

#[test]
fn failed_deploy_survives_restart_and_retries_without_new_commit() {
    let f = Fixture::new();
    let sha = f.update("app.txt");
    // A marker outside checkout makes this finite hook fail once, then succeed.
    let marker = f.root.join("attempts");
    let hook = format!(
        "if [ -f '{}' ]; then printf second >> '{}'; else printf first > '{}'; exit 23; fi",
        marker.display(),
        marker.display(),
        marker.display()
    );
    f.configure(&[&hook], "  retry:\n    allow_replay: true\n    initial_delay_secs: 1\n    max_delay_secs: 1\n    max_attempts: 3\n");
    let first = f.run(&["--once"]);
    assert!(!first.status.success());
    let state = f.state();
    assert_eq!(state["phase"].as_str(), Some("failed"));
    assert_eq!(state["target_sha"].as_str(), Some(sha.as_str()));
    assert!(state["deployed_sha"].is_null());
    assert_eq!(
        fs::read_to_string(f.checkout.join("app.txt")).unwrap(),
        "new\n"
    );
    std::thread::sleep(Duration::from_millis(1100));
    let second = f.run(&["--once"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let state = f.state();
    assert_eq!(state["phase"].as_str(), Some("complete"));
    assert_eq!(state["deployed_sha"].as_str(), Some(sha.as_str()));
    assert_eq!(state["attempts"].as_u64(), Some(2));
    assert_eq!(fs::read_to_string(marker).unwrap(), "firstsecond");
    assert!(!second.stdout.contains(&0x1b));
    assert!(!second.stderr.contains(&0x1b));
}

#[test]
fn background_deploy_is_rejected_before_state_creation() {
    let f = Fixture::new();
    f.configure(&["exit 23 &"], "");
    assert!(!f.run(&["--once"]).status.success());
    assert!(!f.state_path().exists());
}

#[test]
fn sync_only_records_success_and_non_tty_has_no_escape_codes() {
    let f = Fixture::new();
    let sha = f.update("app.txt");
    let out = f.run(&["--once"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = f.state();
    assert_eq!(state["synced_sha"].as_str(), Some(sha.as_str()));
    assert!(state["deployed_sha"].is_null());
    assert_eq!(state["phase"].as_str(), Some("complete"));
    assert!(!out.stdout.contains(&0x1b));
    assert!(!out.stderr.contains(&0x1b));
}

#[test]
fn dry_run_preserves_checkout_index_and_state() {
    let f = Fixture::new();
    f.update("app.txt");
    git(&f.checkout, &["fetch", "origin"]);
    let index = fs::read(f.checkout.join(".git/index")).unwrap();
    let file = fs::read(f.checkout.join("app.txt")).unwrap();
    let out = f.run(&["--dry-run"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(f.checkout.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(f.checkout.join("app.txt")).unwrap(), file);
    assert!(!f.state_path().exists());
}

#[test]
fn untracked_collision_fails_without_overwriting_local_file() {
    let f = Fixture::new();
    f.update("collision.txt");
    fs::write(f.checkout.join("collision.txt"), "local").unwrap();
    let out = f.run(&["--once"]);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(f.checkout.join("collision.txt")).unwrap(),
        "local"
    );
    assert!(!f.state_path().exists());
}

#[test]
fn missing_remote_branch_never_deploys_cached_ref() {
    let f = Fixture::new();
    f.update("app.txt");
    git(&f.checkout, &["fetch", "origin"]);
    git(&f.source, &["checkout", "-b", "replacement"]);
    git(&f.source, &["branch", "-D", "main"]);
    let marker = f.root.join("must-not-run");
    let hook = format!("touch '{}'", marker.display());
    f.configure(&[&hook], "");
    assert!(!f.run(&["--once"]).status.success());
    assert!(!marker.exists());
    assert!(!f.state_path().exists());
    assert_eq!(
        fs::read_to_string(f.checkout.join("app.txt")).unwrap(),
        "old\n"
    );
}

fn blue_green_fixture(
    activate_fails: bool,
    rollback_fails: bool,
) -> (Fixture, String, String, PathBuf) {
    let f = Fixture::new();
    let initial = String::from_utf8(git(&f.checkout, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    let blue = f.root.join("blue");
    let green = f.root.join("green");
    for path in [&blue, &green] {
        git(
            &f.checkout,
            &[
                "worktree",
                "add",
                "--detach",
                path.to_str().unwrap(),
                &initial,
            ],
        );
    }
    let route = f.root.join("route");
    fs::write(&route, format!("blue:{initial}")).unwrap();
    let mut state = serde_yaml::Mapping::new();
    for (key, value) in [
        ("phase", "complete"),
        ("active_slot", "blue"),
        ("blue_sha", initial.as_str()),
        ("deployed_sha", initial.as_str()),
        ("synced_sha", initial.as_str()),
    ] {
        state.insert(key.into(), value.into());
    }
    fs::create_dir_all(f.state_path().parent().unwrap()).unwrap();
    fs::write(f.state_path(), serde_yaml::to_string(&state).unwrap()).unwrap();
    let target = f.update("app.txt");
    let activate = format!(
        "printf '%s:%s' \"$GIT_SYNC_SLOT\" \"$GIT_SYNC_TARGET_SHA\" > '{}'{}",
        route.display(),
        if activate_fails { "; exit 23" } else { "" }
    );
    let rollback = if rollback_fails {
        "exit 24".to_owned()
    } else {
        format!(
            "printf '%s:%s' \"$GIT_SYNC_SLOT\" \"$GIT_SYNC_TARGET_SHA\" > '{}'",
            route.display()
        )
    };
    let verify = format!(
        "test \"$(cat '{}')\" = \"$GIT_SYNC_SLOT:$GIT_SYNC_TARGET_SHA\"",
        route.display()
    );
    let text = |value: &str| {
        serde_yaml::to_string(&serde_yaml::Value::String(value.into()))
            .unwrap()
            .trim()
            .to_owned()
    };
    let yaml = format!("config:\n  branch: main\n  logging:\n    enabled: false\n  retry:\n    allow_replay: true\n    initial_delay_secs: 1\n    max_delay_secs: 1\n  blue_green:\n    enabled: true\n    initial_active_slot: blue\n    verify_active: {}\n    rollback:\n      - {}\n    blue:\n      workdir: {}\n      deploy: [true]\n      healthcheck: 'true'\n      activate:\n        - {}\n    green:\n      workdir: {}\n      deploy: ['true']\n      healthcheck: 'true'\n      activate:\n        - {}\n", text(&verify), text(&rollback), text(blue.to_str().unwrap()), text(&activate), text(green.to_str().unwrap()), text(&activate)).replace("deploy: [true]", "deploy: ['true']");
    fs::write(&f.config, yaml).unwrap();
    (f, initial, target, route)
}

#[test]
fn blue_green_switches_verified_route_and_persists_release() {
    let (f, initial, target, route) = blue_green_fixture(false, false);
    let out = f.run(&["--once"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(route).unwrap(),
        format!("green:{target}")
    );
    let state = f.state();
    assert_eq!(state["active_slot"].as_str(), Some("green"));
    assert_eq!(state["green_sha"].as_str(), Some(target.as_str()));
    assert_eq!(state["blue_sha"].as_str(), Some(initial.as_str()));
    assert_eq!(state["deployed_sha"].as_str(), Some(target.as_str()));
    assert_eq!(
        String::from_utf8(git(&f.root.join("blue"), &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim(),
        initial
    );
}

#[test]
fn partial_activation_rolls_back_using_previous_release_sha() {
    let (f, initial, _, route) = blue_green_fixture(true, false);
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(
        fs::read_to_string(route).unwrap(),
        format!("blue:{initial}")
    );
    let state = f.state();
    assert_eq!(state["phase"].as_str(), Some("failed"));
    assert_eq!(state["active_slot"].as_str(), Some("blue"));
    assert_eq!(state["switched"].as_bool(), Some(false));
    assert_eq!(state["deployed_sha"].as_str(), Some(initial.as_str()));
}

#[test]
fn failed_rollback_requires_manual_recovery_and_prevents_replay() {
    let (f, initial, target, route) = blue_green_fixture(true, true);
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(f.state()["phase"].as_str(), Some("needs_recovery"));
    assert_eq!(f.state()["deployed_sha"].as_str(), Some(initial.as_str()));
    assert_eq!(
        fs::read_to_string(&route).unwrap(),
        format!("green:{target}")
    );
    let state_before = fs::read(f.state_path()).unwrap();
    fs::write(&route, "operator-inspecting").unwrap();
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(fs::read_to_string(&route).unwrap(), "operator-inspecting");
    assert_eq!(fs::read(f.state_path()).unwrap(), state_before);
}

#[test]
fn legacy_blue_green_state_is_not_silently_ignored() {
    let (f, initial, _, route) = blue_green_fixture(false, false);
    fs::remove_file(f.state_path()).unwrap();
    let legacy = f.root.join("legacy.yaml");
    fs::write(&legacy, "active_slot: blue\n").unwrap();
    let config = fs::read_to_string(&f.config).unwrap().replace(
        "    initial_active_slot: blue",
        &format!(
            "    initial_active_slot: blue\n    state_file: {}",
            legacy.display()
        ),
    );
    fs::write(&f.config, config).unwrap();
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(
        fs::read_to_string(route).unwrap(),
        format!("blue:{initial}")
    );
    assert_eq!(
        String::from_utf8(git(&f.checkout, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim(),
        initial
    );
    assert!(!f.state_path().exists());
}

#[test]
fn interrupted_deployment_state_is_not_automatically_replayed() {
    let f = Fixture::new();
    let marker = f.root.join("must-not-replay");
    f.configure(
        &[&format!("touch '{}'", marker.display())],
        "  retry:\n    allow_replay: true\n",
    );
    fs::create_dir_all(f.state_path().parent().unwrap()).unwrap();
    fs::write(f.state_path(), "phase: deploying\nattempts: 1\n").unwrap();
    let out = f.run(&["--once"]);
    assert!(!out.status.success());
    assert!(!marker.exists());
    assert_eq!(f.state()["phase"].as_str(), Some("needs_recovery"));
    assert!(!f.run(&["--once"]).status.success());
    assert!(!marker.exists());
}

#[test]
fn deploy_secrets_are_masked_in_console_state_and_log() {
    let f = Fixture::new();
    f.update("app.txt");
    let log = f.root.join("external.log");
    fs::write(&f.config, format!("config:\n  branch: main\n  deploy:\n    - 'printf \"%s\" \"$REVIEW_TOKEN\" >&2; exit 1'\n  logging:\n    enabled: true\n    path: {}\n    redact_env: [REVIEW_TOKEN]\n", log.display())).unwrap();
    let secret = "integration-credential-48219";
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git-sync-rs"));
    cmd.current_dir(&f.checkout)
        .arg("-c")
        .arg(&f.config)
        .arg("--once")
        .env("REVIEW_TOKEN", secret)
        .env("NO_COLOR", "1");
    let out = command(cmd);
    assert!(!out.status.success());
    let channels = [
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        fs::read_to_string(f.state_path()).unwrap(),
        fs::read_to_string(log).unwrap(),
    ];
    for text in &channels {
        assert!(!text.contains(secret), "credential leaked: {text}");
    }
    assert!(channels.iter().any(|text| text.contains("[REDACTED]")));
}

#[test]
fn tracked_edits_are_protected_and_ignore_only_controls_deploy_trigger() {
    let f = Fixture::new();
    f.update("app.txt");
    fs::write(f.checkout.join("app.txt"), "local tracked edit\n").unwrap();
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(
        fs::read_to_string(f.checkout.join("app.txt")).unwrap(),
        "local tracked edit\n"
    );
    assert!(!f.state_path().exists());
    git(&f.checkout, &["checkout", "--", "app.txt"]);
    let marker = f.root.join("deploy-marker");
    let hook = format!("printf deploy >> '{}'", marker.display());
    f.configure(&[&hook], "  ignore: [app.txt]\n");
    let ignored = f.run(&["--once"]);
    assert!(
        ignored.status.success(),
        "{}",
        String::from_utf8_lossy(&ignored.stderr)
    );
    assert_eq!(
        fs::read_to_string(f.checkout.join("app.txt")).unwrap(),
        "new\n"
    );
    assert!(!marker.exists());
    // A mixed commit updates ignored content too; only the other path triggers deploy.
    fs::write(f.source.join("app.txt"), "mixed update\n").unwrap();
    let sha = f.update("other.txt");
    let mixed = f.run(&["--once"]);
    assert!(
        mixed.status.success(),
        "{}",
        String::from_utf8_lossy(&mixed.stderr)
    );
    assert_eq!(
        fs::read_to_string(f.checkout.join("app.txt")).unwrap(),
        "mixed update\n"
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "deploy");
    assert_eq!(f.state()["deployed_sha"].as_str(), Some(sha.as_str()));
}

#[test]
fn disabled_replay_preserves_failed_attempt_without_running_hook_again() {
    let f = Fixture::new();
    f.update("app.txt");
    let marker = f.root.join("attempt-marker");
    let hook = format!("printf attempt >> '{}'; exit 1", marker.display());
    f.configure(
        &[&hook],
        "  retry:\n    allow_replay: false\n    initial_delay_secs: 1\n    max_delay_secs: 1\n",
    );
    assert!(!f.run(&["--once"]).status.success());
    let first_state = fs::read(f.state_path()).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let second = f.run(&["--once"]);
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stderr).contains("replay is disabled"));
    assert_eq!(fs::read_to_string(marker).unwrap(), "attempt");
    assert_eq!(fs::read(f.state_path()).unwrap(), first_state);
}

#[test]
fn checkout_paths_preserve_trailing_whitespace() {
    for suffix in [" ", "\n"] {
        let mut f = Fixture::new();
        let moved = f.root.join(format!("checkout{suffix}"));
        fs::rename(&f.checkout, &moved).unwrap();
        f.checkout = moved;
        let sha = f.update("app.txt");
        let out = f.run(&["--once"]);
        assert!(
            out.status.success(),
            "suffix {suffix:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(f.state()["synced_sha"].as_str(), Some(sha.as_str()));
    }
}

#[test]
fn invalid_active_worktree_fails_before_any_checkout_reset() {
    for unrelated in [false, true] {
        let (f, initial, _, route) = blue_green_fixture(false, false);
        if unrelated {
            let config = fs::read_to_string(&f.config).unwrap().replace(
                f.root.join("blue").to_str().unwrap(),
                f.source.to_str().unwrap(),
            );
            fs::write(&f.config, config).unwrap();
        } else {
            git(&f.root.join("blue"), &["checkout", "-b", "attached-slot"]);
        }
        let state_before = fs::read(f.state_path()).unwrap();
        let out = f.run(&["--once"]);
        assert!(
            !out.status.success(),
            "invalid active slot accepted; unrelated={unrelated}"
        );
        for repo in [&f.checkout, &f.root.join("green")] {
            assert_eq!(
                String::from_utf8(git(repo, &["rev-parse", "HEAD"]).stdout)
                    .unwrap()
                    .trim(),
                initial
            );
        }
        assert_eq!(
            fs::read_to_string(route).unwrap(),
            format!("blue:{initial}")
        );
        assert_eq!(fs::read(f.state_path()).unwrap(), state_before);
    }
}

#[test]
fn sigterm_cancels_live_deploy_and_its_process_group() {
    let f = Fixture::new();
    f.update("app.txt");
    let started = f.root.join("started");
    let delayed = f.root.join("delayed-child-effect");
    let hook = format!(
        "printf started > '{}'; sleep 3; printf survived > '{}'",
        started.display(),
        delayed.display()
    );
    f.configure(&[&hook], "");
    let mut child = Command::new(env!("CARGO_BIN_EXE_git-sync-rs"))
        .current_dir(&f.checkout)
        .arg("-c")
        .arg(&f.config)
        .arg("--once")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if !started.exists() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("deploy never started");
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("agent did not stop after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let phase = f.state()["phase"].as_str().unwrap().to_owned();
    assert!(
        matches!(phase.as_str(), "failed" | "needs_recovery"),
        "phase={phase}"
    );
    std::thread::sleep(Duration::from_millis(3200));
    assert!(
        !delayed.exists(),
        "deploy descendant survived agent cancellation"
    );
    assert!(!f.run(&["--once"]).status.success());
    assert!(!delayed.exists());
}

#[test]
fn state_symlink_replacement_fails_closed_without_replaying_hook() {
    let f = Fixture::new();
    f.update("app.txt");
    let sentinel = f.root.join("sentinel");
    fs::write(&sentinel, "do-not-change").unwrap();
    let attempts = f.root.join("attempt-counter");
    let hook = format!(
        "printf attempt >> '{}'; rm '{}'; ln -s '{}' '{}'",
        attempts.display(),
        f.state_path().display(),
        sentinel.display(),
        f.state_path().display()
    );
    f.configure(&[&hook], "  retry:\n    allow_replay: true\n");
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "do-not-change");
    assert!(
        fs::symlink_metadata(f.state_path())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "do-not-change");
    assert_eq!(fs::read_to_string(attempts).unwrap(), "attempt");
}

#[test]
fn local_committed_divergence_requires_explicit_history_rewrite() {
    let f = Fixture::new();
    fs::write(f.checkout.join("local-only.txt"), "local commit").unwrap();
    git(&f.checkout, &["add", "."]);
    git(&f.checkout, &["commit", "-m", "local divergence"]);
    let local_head = git(&f.checkout, &["rev-parse", "HEAD"]).stdout;
    let target = f.update("app.txt");
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(git(&f.checkout, &["rev-parse", "HEAD"]).stdout, local_head);
    assert!(f.checkout.join("local-only.txt").exists());
    assert!(!f.state_path().exists());
    f.configure(&[], "  allow_history_rewrite: true\n");
    let out = f.run(&["--once"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f.state()["synced_sha"].as_str(), Some(target.as_str()));
    assert!(!f.checkout.join("local-only.txt").exists());
}

#[test]
fn history_rewrite_opt_in_does_not_authorize_reset_of_another_branch() {
    let f = Fixture::new();
    git(&f.checkout, &["checkout", "-b", "personal"]);
    let head = git(&f.checkout, &["rev-parse", "HEAD"]).stdout;
    f.update("app.txt");
    f.configure(&[], "  allow_history_rewrite: true\n");
    let out = f.run(&["--once"]);
    assert!(!out.status.success());
    assert_eq!(git(&f.checkout, &["rev-parse", "HEAD"]).stdout, head);
    assert_eq!(
        String::from_utf8(git(&f.checkout, &["branch", "--show-current"]).stdout)
            .unwrap()
            .trim(),
        "personal"
    );
    assert!(!f.state_path().exists());
}

#[test]
fn failed_candidate_healthcheck_cleans_target_slot_without_switching_route() {
    let (f, initial, target, route) = blue_green_fixture(false, false);
    let cleaned = f.root.join("cleaned-slot");
    let cleanup = format!(
        "printf '%s:%s' \"$GIT_SYNC_SLOT\" \"$GIT_SYNC_TARGET_SHA\" > '{}'",
        cleaned.display()
    );
    let encoded = serde_yaml::to_string(&serde_yaml::Value::String(cleanup)).unwrap();
    let config = fs::read_to_string(&f.config).unwrap();
    let (prefix, green) = config.split_once("    green:\n").unwrap();
    let green = green.replace("healthcheck: 'true'", "healthcheck: 'false'");
    fs::write(
        &f.config,
        format!(
            "{prefix}    green:\n      cleanup_failed:\n        - {}\n{green}",
            encoded.trim()
        ),
    )
    .unwrap();
    assert!(!f.run(&["--once"]).status.success());
    assert_eq!(
        fs::read_to_string(cleaned).unwrap(),
        format!("green:{target}")
    );
    assert_eq!(
        fs::read_to_string(route).unwrap(),
        format!("blue:{initial}")
    );
    let state = f.state();
    assert_eq!(state["phase"].as_str(), Some("failed"));
    assert_eq!(state["active_slot"].as_str(), Some("blue"));
    assert_eq!(state["deployed_sha"].as_str(), Some(initial.as_str()));
    assert_eq!(state["switched"].as_bool(), Some(false));
}

#[test]
fn old_slot_cleanup_runs_after_durable_completed_state() {
    let (f, _, target, route) = blue_green_fixture(false, false);
    let marker = f.root.join("old-slot-stopped");
    let stop = format!(
        "grep -q '^phase: complete$' '{}' && grep -q '^active_slot: green$' '{}' && grep -q '^deployed_sha: {}$' '{}' && printf stopped > '{}'",
        f.state_path().display(),
        f.state_path().display(),
        target,
        f.state_path().display(),
        marker.display()
    );
    let encoded = serde_yaml::to_string(&serde_yaml::Value::String(stop)).unwrap();
    let config = fs::read_to_string(&f.config).unwrap().replace(
        "    initial_active_slot: blue",
        &format!(
            "    initial_active_slot: blue\n    stop_old_delay_secs: 0\n    stop_old:\n      - {}",
            encoded.trim()
        ),
    );
    fs::write(&f.config, config).unwrap();
    let out = f.run(&["--once"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read_to_string(marker).unwrap(), "stopped");
    assert_eq!(
        fs::read_to_string(route).unwrap(),
        format!("green:{target}")
    );
}
