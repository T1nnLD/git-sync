use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);
const CONFIG: &str = "version: 2\nrepository:\n  url: git@example.invalid:project.git\n  branch: main\napp:\n  command: [app, private-argument]\n  healthcheck: /health\nhttp:\n  listen: 127.0.0.1:8080\n";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "managed-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("input.yaml"), CONFIG).unwrap();
        Self(path)
    }
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_git-sync-rs"))
            .current_dir(&self.0)
            .env("HOME", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_STATE_HOME", self.0.join("state"))
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .args(args)
            .output()
            .unwrap()
    }
    fn unchanged(&self) {
        assert_eq!(fs::read_dir(&self.0).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(self.0.join("input.yaml")).unwrap(),
            CONFIG
        );
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn v2_read_only_commands_work_without_a_checkout() {
    let f = Fixture::new();
    for flag in ["--validate-config", "--print-effective-config"] {
        let out = f.run(&["-c", "input.yaml", flag]);
        assert!(out.status.success(), "{:?}", out);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("private-argument"));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("example.invalid"));
    }
    f.unchanged();
}

#[test]
fn init_plan_is_stable_read_only_and_accepts_config_after_subcommand() {
    let f = Fixture::new();
    let before = f.run(&["-c", "input.yaml", "init", "--dry-run"]);
    let after = f.run(&["init", "--dry-run", "-c", "input.yaml"]);
    assert!(before.status.success(), "{:?}", before);
    assert!(after.status.success(), "{:?}", after);
    assert_eq!(before.stdout, after.stdout);
    let text = String::from_utf8_lossy(&before.stdout);
    assert!(text.contains("Blue worktree"));
    assert!(text.contains("--foreground"));
    assert!(!text.contains("private-argument"));
    f.unchanged();
}

#[test]
fn missing_runtime_fails_before_provisioning() {
    let f = Fixture::new();
    for args in [
        vec!["init", "--foreground", "-c", "input.yaml"],
        vec!["-c", "input.yaml"],
    ] {
        let out = f.run(&args);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("required executable is unavailable")
        );
    }
    f.unchanged();
}

#[test]
fn inspection_and_explicit_recovery_do_not_create_a_project() {
    let f = Fixture::new();
    let out = f.run(&["status", "-c", "input.yaml"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped (lock free)"));
    for args in [
        vec!["logs", "-c", "input.yaml"],
        vec!["logs", "--stream", "../input", "-c", "input.yaml"],
        vec!["logs", "--lines", "1001", "-c", "input.yaml"],
        vec!["recover", "-c", "input.yaml"],
        vec!["recover", "--retry-failed", "-c", "input.yaml"],
    ] {
        let out = f.run(&args);
        assert!(!out.status.success(), "{out:?}");
    }
    f.unchanged();
}

#[test]
fn service_init_lifecycle_is_owned_idempotent_and_preserves_data() {
    use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};
    let f = Fixture::new();
    let origin = f.0.join("origin");
    fs::create_dir(&origin).unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=f@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&origin)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let config = CONFIG
        .replace("git@example.invalid:project.git", origin.to_str().unwrap())
        .replace("[app, private-argument]", "[sh, -c, 'exit 0']");
    fs::write(f.0.join("input.yaml"), config).unwrap();
    let bin = f.0.join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, script) in [
        ("nginx", "#!/bin/sh\nexit 0\n"),
        ("loginctl", "#!/bin/sh\ncat \"$TEST_LINGER_FILE\"\n"),
        (
            "systemctl",
            "#!/bin/sh\nprintf '%s ' \"$@\" >> \"$TEST_SERVICE_CALLS\"\nprintf '\\n' >> \"$TEST_SERVICE_CALLS\"\nprintf 'test-manager\\n'\n",
        ),
    ] {
        let path = bin.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let linger = f.0.join("linger");
    let calls = f.0.join("calls");
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_git-sync-rs"))
            .current_dir(&f.0)
            .env("HOME", &f.0)
            .env("PATH", &path)
            .env("XDG_CONFIG_HOME", f.0.join("config"))
            .env("XDG_DATA_HOME", f.0.join("data"))
            .env("XDG_STATE_HOME", f.0.join("state"))
            .env_remove("XDG_RUNTIME_DIR")
            .env("TEST_LINGER_FILE", &linger)
            .env("TEST_SERVICE_CALLS", &calls)
            .args(args)
            .args(["-c", "input.yaml"])
            .output()
            .unwrap()
    };
    fs::write(&linger, "no\n").unwrap();
    let out = run(&["init"]);
    assert!(!out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("enable-linger"));
    assert!(!f.0.join("data").exists() && !f.0.join("config").exists());
    fs::write(&linger, "yes\n").unwrap();
    let out = run(&["init"]);
    assert!(out.status.success(), "{out:?}");
    let state_dir = fs::read_dir(f.0.join("state/git-sync-rs"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lock = fs::File::open(state_dir.join("instance.lock")).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    // Repeated init must not try to provision a running project's worktrees.
    let out = run(&["init"]);
    assert!(out.status.success(), "{out:?}");
    drop(lock);
    let unit = fs::read_dir(f.0.join("config/systemd/user"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let text = fs::read_to_string(&unit).unwrap();
    assert!(text.contains("KillMode=control-group"));
    assert!(!text.contains("TEST_LINGER") && !text.contains("TEST_SERVICE"));
    for action in ["start", "stop", "restart", "remove"] {
        let out = run(&[action]);
        assert!(out.status.success(), "{action}: {out:?}");
    }
    assert!(!unit.exists());
    assert!(state_dir.exists() && f.0.join("data/git-sync-rs").exists());
    assert!(
        fs::read_to_string(&calls)
            .unwrap()
            .contains("disable --now -- git-sync-")
    );
    fs::write(&unit, "unrelated service").unwrap();
    fs::set_permissions(&unit, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!run(&["remove"]).status.success());
    assert_eq!(fs::read_to_string(unit).unwrap(), "unrelated service");
}

#[test]
fn legacy_flags_cannot_silently_change_init_semantics() {
    let f = Fixture::new();
    let out = f.run(&["-c", "input.yaml", "--launch-deploy", "init", "--dry-run"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("legacy run flags"));
    f.unchanged();
}

#[test]
fn unknown_version_and_malformed_yaml_fail_without_echoing_values() {
    let f = Fixture::new();
    for value in [
        CONFIG.replace("version: 2", "version: 3"),
        CONFIG.replace("version: 2", "version: private-token-value"),
        "version: 2\nsecret: [private-token-value\n".into(),
    ] {
        fs::write(f.0.join("input.yaml"), value).unwrap();
        let out = f.run(&["-c", "input.yaml", "--validate-config"]);
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("private-token-value"));
        assert_eq!(fs::read_dir(&f.0).unwrap().count(), 1);
    }
}
