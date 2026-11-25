//! Opt-in real bootstrap: cargo test --test managed_live -- --ignored --test-threads=1
//! Requires nginx, Git, Linux /proc and permission to bind loopback sockets.
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::{fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[test]
#[ignore = "helper entered only by the managed application argv"]
fn fixture_app() {
    if fs::read_to_string("source.txt").ok().as_deref() != Some("original source\n") {
        return;
    }
    let Ok(port) = std::env::var("PORT") else {
        return;
    };
    let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    // This marker represents a transient runtime failure, cleared by a restart.
    let _ = fs::remove_file("runtime-health-fail");
    fs::write("fixture.pid", std::process::id().to_string()).unwrap();
    println!("fixture application started");
    let release = std::env::var("GIT_SYNC_TARGET_SHA").unwrap();
    let slot = std::env::var("GIT_SYNC_SLOT").unwrap();
    let body = format!("{slot}:{release}");
    for connection in listener.incoming() {
        let mut socket = connection.unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut request = [0; 4096];
        let Ok(n) = socket.read(&mut request) else {
            continue;
        };
        let request = String::from_utf8_lossy(&request[..n]).to_ascii_lowercase();
        if request.starts_with("get /stream ") || request.starts_with("get /hold ") {
            let hold = request.starts_with("get /hold ");
            thread::spawn(move || {
                if socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nalpha\r\n").is_err() { return; }
                if hold {
                    loop {
                        thread::sleep(Duration::from_millis(100));
                        if socket.write_all(b"1\r\nx\r\n").is_err() {
                            break;
                        }
                    }
                } else {
                    thread::sleep(Duration::from_secs(2));
                    fs::write("fixture-stream-finished", "done").unwrap();
                    let _ = socket.write_all(b"5\r\nomega\r\n0\r\n\r\n");
                }
            });
            continue;
        }
        if request.starts_with("get /ws ") {
            thread::spawn(move || {
                // Fixed RFC handshake nonce and tiny masked frame used only by this fixture.
                if socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n").is_err() { return; }
                let mut frame = [0; 8];
                if socket.read_exact(&mut frame).is_ok()
                    && frame == [0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2]
                {
                    let _ = socket.write_all(&[0x81, 2, b'h', b'i']);
                }
            });
            continue;
        }
        let status = if Path::new("health-fail").exists()
            || Path::new("runtime-health-fail").exists()
            || (Path::new("route-fail").exists()
                && !request.contains(&format!("host: 127.0.0.1:{port}\r\n")))
        {
            "503 Unavailable"
        } else {
            "200 OK"
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(reply.as_bytes());
    }
}

#[test]
#[ignore = "helper entered only by the managed build argv"]
fn fixture_build() {
    if std::env::var_os("GIT_SYNC_TARGET_SHA").is_none()
        || fs::read_to_string("source.txt").ok().as_deref() != Some("original source\n")
    {
        return;
    }
    let count = fs::read_to_string("fixture-build-count")
        .unwrap_or_else(|_| "0".into())
        .parse::<u32>()
        .unwrap();
    fs::write("fixture-build-count", (count + 1).to_string()).unwrap();
}

struct Fixture {
    root: PathBuf,
    address: SocketAddr,
    sha: String,
}
impl Fixture {
    fn new(fail_health: bool) -> Self {
        assert!(
            Command::new("nginx").arg("-v").output().is_ok(),
            "install nginx before running this opt-in test"
        );
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("managed-live-{}-{unique}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let origin = root.join("origin");
        fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-b", "main"]);
        fs::write(origin.join("source.txt"), "original source\n").unwrap();
        if fail_health {
            fs::write(origin.join("health-fail"), "503\n").unwrap();
        }
        git(&origin, &["add", "."]);
        git(
            &origin,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        );
        let sha = git(&origin, &["rev-parse", "HEAD"]).trim().to_owned();
        let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reservation.local_addr().unwrap();
        drop(reservation);
        let exe = std::env::current_exe().unwrap();
        let app = serde_yaml::to_string(&vec![
            exe.to_str().unwrap(),
            "--ignored",
            "--exact",
            "fixture_app",
            "--nocapture",
        ])
        .unwrap();
        let build = serde_yaml::to_string(&vec![
            exe.to_str().unwrap(),
            "--ignored",
            "--exact",
            "fixture_build",
            "--nocapture",
        ])
        .unwrap();
        // YAML block sequences are nested beneath the corresponding argv key.
        let indent = |value: &str| {
            value
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect::<String>()
        };
        let config = format!(
            "version: 2\nrepository:\n  url: {}\n  branch: main\napp:\n  command:\n{}  build:\n{}  healthcheck: /health\nhttp:\n  listen: {address}\nretry:\n  attempts: 2\n  delay_secs: 1\ntimeouts:\n  git_secs: 10\n  build_secs: 5\n  startup_secs: 3\n  healthcheck_secs: 1\n  shutdown_secs: 1\ndrain_secs: 1\n",
            origin.display(),
            indent(&app),
            indent(&build)
        );
        let config = format!(
            "{config}polling_interval_secs: 1\nhealth:\n  interval_secs: 1\n  failures: 2\n"
        );
        fs::write(root.join("input.yaml"), config).unwrap();
        Self { root, address, sha }
    }
    fn cli(&self) -> Command {
        let mut command = Command::new(
            std::env::var_os("GIT_SYNC_TEST_BINARY")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_git-sync-rs").into()),
        );
        command
            .current_dir(&self.root)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE");
        command
    }
    fn command(&self, config: &Path) -> Command {
        let mut command = self.cli();
        command.args(["init", "--foreground", "-c"]).arg(config);
        command
    }
    fn start(&self, config: &Path, suffix: &str) -> Agent {
        let log = self.root.join(format!("agent-{suffix}.log"));
        let file = fs::File::create(&log).unwrap();
        let child = self
            .command(config)
            .stdin(Stdio::null())
            .stdout(file.try_clone().unwrap())
            .stderr(file)
            .process_group(0)
            .spawn()
            .unwrap();
        Agent {
            child,
            root: self.root.clone(),
            log,
        }
    }
    fn project(&self, base: &str) -> PathBuf {
        let entries = fs::read_dir(self.root.join(base).join("git-sync-rs"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        entries[0].path()
    }
    fn source_unchanged(&self) {
        assert_eq!(
            fs::read_to_string(self.root.join("origin/source.txt")).unwrap(),
            "original source\n"
        );
        assert_eq!(
            git(&self.root.join("origin"), &["status", "--porcelain"]),
            ""
        );
        assert_eq!(
            git(&self.root.join("origin"), &["rev-parse", "HEAD"]).trim(),
            self.sha
        );
    }
    fn commit(&self, marker: &str) -> String {
        let origin = self.root.join("origin");
        fs::write(origin.join(marker), marker).unwrap();
        git(&origin, &["add", "."]);
        git(
            &origin,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-m",
                marker,
            ],
        );
        git(&origin, &["rev-parse", "HEAD"]).trim().to_owned()
    }
    fn count(&self, slot: &str) -> u32 {
        fs::read_to_string(self.project("data").join(slot).join("fixture-build-count"))
            .unwrap_or_else(|_| "0".into())
            .parse()
            .unwrap()
    }
    fn state(&self) -> serde_yaml::Value {
        serde_yaml::from_str(&fs::read_to_string(self.project("state").join("state.yaml")).unwrap())
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
#[ignore = "requires real nginx and loopback sockets"]
fn managed_health_restart_logs_and_explicit_recovery() {
    let f = Fixture::new(false);
    let config = f.root.join("input.yaml");
    let mut agent = f.start(&config, "health");
    agent.ready(&f);
    let blue = f.project("data").join("blue");
    let old = pid(&blue.join("fixture.pid")).unwrap();
    fs::write(blue.join("runtime-health-fail"), "fail until restart").unwrap();
    assert!(
        wait_until(Duration::from_secs(12), || {
            pid(&blue.join("fixture.pid")).is_some_and(|id| id != old)
                && response(f.address).is_some_and(|s| s.starts_with("HTTP/1.1 200"))
        }),
        "{}",
        agent.diagnostics()
    );
    assert!(!alive(old));
    assert_eq!(f.count("blue"), 1);
    let call = |args: &[&str]| f.cli().args(args).arg("-c").arg(&config).output().unwrap();
    let status = call(&["status"]);
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("running (lock held)"));
    let logs = call(&["logs", "--stream", "blue", "--lines", "20"]);
    assert!(logs.status.success(), "{logs:?}");
    assert!(String::from_utf8_lossy(&logs.stdout).contains("fixture application started"));
    let recovery = call(&["recover", "--retry-failed"]);
    assert!(
        !recovery.status.success(),
        "recovery must refuse a running agent"
    );
    assert!(String::from_utf8_lossy(&recovery.stderr).contains("another git-sync instance"));
    agent.stop();
    let state_path = f.project("state").join("state.yaml");
    let mut state = f.state();
    state["phase"] = "failed".into();
    state["managed"]["stage"] = "failed".into();
    state["managed"]["failed_sha"] = f.sha.clone().into();
    fs::write(&state_path, serde_yaml::to_string(&state).unwrap()).unwrap();
    let before = fs::read(&state_path).unwrap();
    assert!(!call(&["recover"]).status.success());
    assert_eq!(before, fs::read(&state_path).unwrap());
    let recovery = call(&["recover", "--retry-failed"]);
    assert!(recovery.status.success(), "{recovery:?}");
    assert!(f.state()["managed"]["failed_sha"].is_null());
    assert_eq!(f.state()["deployed_sha"].as_str(), Some(f.sha.as_str()));
    assert_eq!(f.count("blue"), 1);
    f.source_unchanged();
}

#[test]
#[ignore = "requires a real user systemd bus; run separately from foreground CI"]
fn managed_systemd_cgroup_survives_agent_sigkill() {
    struct Unit(String);
    impl Unit {
        fn property(&self, name: &str) -> String {
            let out = Command::new("systemctl")
                .args(["--user", "show", "--value", "--property", name, &self.0])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap().trim().into()
        }
        fn stop(&self) {
            let out = Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }
    impl Drop for Unit {
        fn drop(&mut self) {
            let _ = Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .output();
            let _ = Command::new("systemctl")
                .args(["--user", "reset-failed", &self.0])
                .output();
        }
    }
    let f = Fixture::new(false);
    let unit = Unit(format!(
        "git-sync-test-{}-{}.service",
        std::process::id(),
        f.address.port()
    ));
    let mut command = Command::new("systemd-run");
    command.args(["--user", "--collect", "--unit", &unit.0]);
    for property in [
        "Type=exec",
        "Restart=on-failure",
        "RestartSec=1",
        "KillMode=control-group",
        "TimeoutStopSec=8",
        "UMask=0077",
    ] {
        command.arg(format!("--property={property}"));
    }
    command.arg(format!("--property=WorkingDirectory={}", f.root.display()));
    for (key, value) in [
        ("HOME", f.root.clone()),
        ("XDG_CONFIG_HOME", f.root.join("config")),
        ("XDG_DATA_HOME", f.root.join("data")),
        ("XDG_STATE_HOME", f.root.join("state")),
    ] {
        command.arg(format!("--setenv={key}={}", value.display()));
    }
    command.args([
        "--setenv=XDG_RUNTIME_DIR=",
        "--setenv=GIT_CONFIG_NOSYSTEM=1",
    ]);
    command.arg(format!("--setenv=PATH={}", std::env::var("PATH").unwrap()));
    let out = command
        .arg(env!("CARGO_BIN_EXE_git-sync-rs"))
        .args(["init", "--foreground", "-c"])
        .arg(f.root.join("input.yaml"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let ready = || {
        response(f.address).is_some_and(|s| s.starts_with("HTTP/1.1 200") && s.ends_with(&f.sha))
    };
    assert!(wait_until(Duration::from_secs(15), ready));
    let main: i32 = unit.property("MainPID").parse().unwrap();
    let app_path = f.project("data").join("blue/fixture.pid");
    let proxy_path = f.project("state").join("runtime/proxy/nginx.pid");
    let old_app = pid(&app_path).unwrap();
    let old_proxy = pid(&proxy_path).unwrap();
    signal(main, libc::SIGKILL);
    assert!(wait_until(Duration::from_secs(20), || {
        pid(&app_path).is_some_and(|id| id != old_app) && ready()
    }));
    assert!(!alive(old_app) && !alive(old_proxy));
    assert_ne!(unit.property("MainPID"), main.to_string());
    assert_eq!(f.count("blue"), 1);
    let new_app = pid(&app_path).unwrap();
    let new_proxy = pid(&proxy_path).unwrap();
    unit.stop();
    assert!(!alive(new_app) && !alive(new_proxy));
    assert!(TcpListener::bind(f.address).is_ok());
    f.source_unchanged();
}

#[test]
#[ignore = "10-minute release benchmark; run separately with GIT_SYNC_TEST_BINARY"]
fn managed_idle_resource_budget() {
    assert!(
        std::env::var_os("GIT_SYNC_TEST_BINARY").is_some(),
        "select a release binary explicitly"
    );
    fn usage(id: i32) -> (u64, u64) {
        let stat = fs::read_to_string(format!("/proc/{id}/stat")).unwrap();
        let fields: Vec<_> = stat
            .rsplit_once(") ")
            .unwrap()
            .1
            .split_whitespace()
            .collect();
        let ticks = [11, 12, 13, 14]
            .iter()
            .map(|&i| fields[i].parse::<u64>().unwrap())
            .sum();
        let pages = fields[21].parse::<u64>().unwrap();
        (
            ticks,
            pages * unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64 / 1024,
        )
    }
    let f = Fixture::new(false);
    let config = f.root.join("input.yaml");
    fs::write(
        &config,
        fs::read_to_string(&config)
            .unwrap()
            .replace("interval_secs: 1\n", "interval_secs: 10\n"),
    )
    .unwrap();
    let mut agent = f.start(&config, "budget");
    agent.ready(&f);
    let app = pid(&f.project("data").join("blue/fixture.pid")).unwrap();
    let proxy = pid(&f.project("state").join("runtime/proxy/nginx.pid")).unwrap();
    let children_path = format!("/proc/{proxy}/task/{proxy}/children");
    let workers = fs::read_to_string(&children_path)
        .unwrap()
        .split_whitespace()
        .map(|s| s.parse::<i32>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(workers.len(), 1);
    let hertz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
    thread::sleep(Duration::from_secs(2));
    let initial = usage(agent.child.id() as i32).0 + usage(proxy).0 + usage(workers[0]).0;
    let start = Instant::now();
    let mut max_agent = 0;
    let mut max_service = 0;
    let mut final_ticks = initial;
    println!("elapsed_s,agent_rss_kib,nginx_rss_kib,app_rss_kib,service_cpu_ticks,hertz");
    for sample in 0..=60 {
        if sample != 0 {
            thread::sleep(Duration::from_secs(10));
        }
        assert!(
            agent.child.try_wait().unwrap().is_none(),
            "{}",
            agent.diagnostics()
        );
        let a = usage(agent.child.id() as i32);
        let m = usage(proxy);
        let w = usage(workers[0]);
        final_ticks = a.0 + m.0 + w.0;
        max_agent = max_agent.max(a.1);
        max_service = max_service.max(a.1 + m.1 + w.1);
        println!(
            "{:.3},{},{},{},{},{}",
            start.elapsed().as_secs_f64(),
            a.1,
            m.1 + w.1,
            usage(app).1,
            final_ticks - initial,
            hertz
        );
        assert!(response(f.address).is_some_and(|s| s.starts_with("HTTP/1.1 200")));
    }
    let cpu = 100.0 * (final_ticks - initial) as f64 / hertz / start.elapsed().as_secs_f64();
    agent.stop();
    println!(
        "max_agent_kib={max_agent}; max_service_kib={max_service}; mean_service_cpu_percent={cpu:.4}"
    );
    assert!(max_agent <= 20 * 1024);
    assert!(max_service <= 50 * 1024);
    assert!(cpu <= 0.5, "CPU budget exceeded: {cpu}");
    assert_eq!(f.count("blue"), 1);
    f.source_unchanged();
}

#[test]
#[ignore = "requires real nginx and loopback sockets"]
fn streaming_websocket_and_bounded_drain() {
    let f = Fixture::new(false);
    let mut agent = f.start(&f.root.join("input.yaml"), "streaming");
    agent.ready(&f);
    let connect = |request: &[u8]| {
        let mut socket = TcpStream::connect(f.address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        socket.write_all(request).unwrap();
        socket
    };
    let mut stream =
        connect(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let mut first = Vec::new();
    while !first.windows(5).any(|w| w == b"alpha") {
        let mut bytes = [0; 1024];
        let n = stream.read(&mut bytes).unwrap();
        assert!(n > 0 && first.len() < 16384);
        first.extend_from_slice(&bytes[..n]);
    }
    assert!(
        !f.project("data")
            .join("blue/fixture-stream-finished")
            .exists(),
        "proxy buffered the stream until completion"
    );
    stream.read_to_end(&mut first).unwrap();
    assert!(first.windows(5).any(|w| w == b"omega"));
    let mut ws = connect(b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n");
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        ws.read_exact(&mut byte).unwrap();
        headers.push(byte[0]);
        assert!(headers.len() <= 16384);
    }
    assert!(headers.starts_with(b"HTTP/1.1 101"));
    assert!(String::from_utf8_lossy(&headers).contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    ws.write_all(&[0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
        .unwrap();
    let mut frame = [0; 4];
    ws.read_exact(&mut frame).unwrap();
    assert_eq!(frame, [0x81, 2, b'h', b'i']);
    let mut held = connect(b"GET /hold HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    let mut first = [0; 1024];
    assert!(held.read(&mut first).unwrap() > 0);
    let old = pid(&f.project("data").join("blue/fixture.pid")).unwrap();
    let target = f.commit("streaming-update");
    assert!(wait_until(Duration::from_secs(12), || response(f.address)
        .is_some_and(|s| s.ends_with(&target))));
    // A still-open stream must not keep the old worker/app alive indefinitely.
    let started = Instant::now();
    let mut remainder = Vec::new();
    held.read_to_end(&mut remainder).unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(wait_until(Duration::from_secs(4), || !alive(old)));
    agent.stop();
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    condition()
}
fn response(address: SocketAddr) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(300)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .set_write_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut bytes = Vec::new();
    stream.take(8192).read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}
fn pid(path: &Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}
fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}
fn signal(pid: i32, signal: i32) {
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

struct Agent {
    child: Child,
    root: PathBuf,
    log: PathBuf,
}
impl Agent {
    fn diagnostics(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
    fn ready(&mut self, fixture: &Fixture) {
        let ready = wait_until(Duration::from_secs(15), || {
            assert!(
                self.child.try_wait().unwrap().is_none(),
                "agent exited: {}",
                self.diagnostics()
            );
            self.diagnostics().contains("Foreground ready:")
                && response(fixture.address).is_some_and(|text| {
                    text.starts_with("HTTP/1.1 200")
                        && text.to_ascii_lowercase().contains("x-git-sync-route:")
                        && text.ends_with(&fixture.sha)
                })
        });
        assert!(ready, "proxy failed readiness: {}", self.diagnostics());
    }
    fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        assert!(
            wait_until(timeout, || self.child.try_wait().unwrap().is_some()),
            "agent failed to exit: {}",
            self.diagnostics()
        );
        self.child.wait().unwrap()
    }
    fn stop(&mut self) {
        signal(self.child.id() as i32, libc::SIGTERM);
        assert!(
            self.wait_exit(Duration::from_secs(8)).success(),
            "{}",
            self.diagnostics()
        );
    }
    fn owned_pids(&self) -> Vec<i32> {
        // The app and nginx each lead separate groups; discover only our private files.
        fn collect(path: &Path, found: &mut Vec<i32>, depth: usize) {
            if depth == 0 {
                return;
            }
            let Ok(entries) = fs::read_dir(path) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    collect(&path, found, depth - 1);
                } else if matches!(
                    path.file_name().and_then(|s| s.to_str()),
                    Some("fixture.pid" | "nginx.pid")
                ) && let Some(id) = pid(&path)
                {
                    found.push(id);
                }
            }
        }
        let mut pids = Vec::new();
        collect(&self.root.join("data"), &mut pids, 5);
        collect(&self.root.join("state"), &mut pids, 7);
        pids.retain(|id| {
            fs::read_to_string(format!("/proc/{id}/status"))
                .ok()
                .is_some_and(|status| {
                    status
                        .lines()
                        .find_map(|line| line.strip_prefix("PPid:"))
                        .and_then(|text| text.trim().parse::<u32>().ok())
                        == Some(self.child.id())
                })
        });
        pids
    }
}
impl Drop for Agent {
    fn drop(&mut self) {
        let children = self.owned_pids();
        if self.child.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(self.child.id() as i32, libc::SIGTERM);
            }
            if !wait_until(Duration::from_secs(5), || {
                self.child.try_wait().ok().flatten().is_some()
            }) {
                unsafe {
                    libc::killpg(self.child.id() as i32, libc::SIGKILL);
                }
            }
        }
        let _ = self.child.wait();
        for id in children {
            // Never signal the test runner's group or an unrelated reused PID.
            let command = fs::read(format!("/proc/{id}/cmdline")).unwrap_or_default();
            let text = String::from_utf8_lossy(&command);
            let fixture_exe = std::env::current_exe().unwrap();
            if unsafe { libc::getpgid(id) } == id
                && (text.contains(fixture_exe.to_str().unwrap())
                    || text.contains(self.root.to_str().unwrap()))
            {
                unsafe {
                    libc::killpg(id, libc::SIGKILL);
                }
            }
        }
    }
}

#[test]
#[ignore = "requires nginx, Git, Linux /proc and loopback socket permission"]
fn foreground_bootstrap_restart_and_repeat_init() {
    let fixture = Fixture::new(false);
    let mut agent = fixture.start(&fixture.root.join("input.yaml"), "first");
    agent.ready(&fixture);
    let data = fixture.project("data");
    let blue = data.join("blue");
    let repository = fs::canonicalize(data.join("repository.git")).unwrap();
    for slot in ["blue", "green"] {
        let worktree = data.join(slot);
        assert_eq!(git(&worktree, &["rev-parse", "HEAD"]).trim(), fixture.sha);
        let common = git(
            &worktree,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        );
        assert_eq!(fs::canonicalize(common.trim()).unwrap(), repository);
        let output = Command::new("git")
            .current_dir(&worktree)
            .args(["symbolic-ref", "-q", "HEAD"])
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "managed slot must have detached HEAD"
        );
    }
    assert_eq!(
        fs::read_to_string(blue.join("fixture-build-count")).unwrap(),
        "1"
    );
    let app_pid = pid(&blue.join("fixture.pid")).unwrap();
    let proxy_pid = pid(&fixture.project("state").join("runtime/proxy/nginx.pid")).unwrap();
    let mut duplicate = fixture.start(&fixture.root.join("input.yaml"), "duplicate");
    assert!(!duplicate.wait_exit(Duration::from_secs(8)).success());
    assert!(alive(app_pid) && alive(proxy_pid));
    drop(duplicate);
    signal(app_pid, libc::SIGKILL);
    assert!(
        wait_until(Duration::from_secs(8), || pid(&blue.join("fixture.pid"))
            .is_some_and(|id| id != app_pid)),
        "app was not restarted: {}",
        agent.diagnostics()
    );
    let restarted_pid = pid(&blue.join("fixture.pid")).unwrap();
    agent.ready(&fixture);
    assert_eq!(
        fs::read_to_string(blue.join("fixture-build-count")).unwrap(),
        "1"
    );
    agent.stop();
    assert!(wait_until(Duration::from_secs(3), || !alive(restarted_pid)
        && !alive(proxy_pid)));
    assert!(response(fixture.address).is_none());
    let managed_config = fixture.project("config").join("config.yaml");
    let mut repeated = fixture.start(&managed_config, "repeat");
    repeated.ready(&fixture);
    assert_eq!(
        fs::read_to_string(blue.join("fixture-build-count")).unwrap(),
        "1"
    );
    let repeated_app = pid(&blue.join("fixture.pid")).unwrap();
    let repeated_proxy = pid(&fixture.project("state").join("runtime/proxy/nginx.pid")).unwrap();
    repeated.stop();
    assert!(wait_until(Duration::from_secs(3), || !alive(repeated_app)
        && !alive(repeated_proxy)));
    fixture.source_unchanged();
}

#[test]
#[ignore = "requires nginx, Git, Linux /proc and loopback socket permission"]
fn readiness_failure_stops_owned_processes() {
    let fixture = Fixture::new(true);
    let mut agent = fixture.start(&fixture.root.join("input.yaml"), "unhealthy");
    assert!(!agent.wait_exit(Duration::from_secs(15)).success());
    let app_pid = pid(&fixture.project("data").join("blue/fixture.pid")).unwrap();
    assert!(wait_until(Duration::from_secs(3), || !alive(app_pid)));
    assert!(response(fixture.address).is_none());
    assert!(agent.diagnostics().contains("did not become ready"));
    fixture.source_unchanged();
}

fn wait_release(fixture: &Fixture, agent: &mut Agent, slot: &str, sha: &str) {
    let expected = format!("{slot}:{sha}");
    assert!(
        wait_until(Duration::from_secs(20), || {
            assert!(
                agent.child.try_wait().unwrap().is_none(),
                "{}",
                agent.diagnostics()
            );
            response(fixture.address)
                .is_some_and(|text| text.starts_with("HTTP/1.1 200") && text.ends_with(&expected))
                && fixture.state()["deployed_sha"].as_str() == Some(sha)
                && fixture.state()["active_slot"].as_str() == Some(slot)
        }),
        "release {expected} not activated: {}",
        agent.diagnostics()
    );
}

#[test]
#[ignore = "requires nginx, Git, Linux /proc and loopback socket permission"]
fn polling_switches_both_slots_without_http_outage_and_drains_old_app() {
    let fixture = Fixture::new(false);
    let mut agent = fixture.start(&fixture.root.join("input.yaml"), "switch");
    agent.ready(&fixture);
    let data = fixture.project("data");
    let blue_pid = pid(&data.join("blue/fixture.pid")).unwrap();
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let sampling = running.clone();
    let address = fixture.address;
    let sampler = thread::spawn(move || {
        let mut failures = Vec::new();
        let mut count = 0;
        while sampling.load(std::sync::atomic::Ordering::Relaxed) {
            let reply = response(address);
            if !reply
                .as_ref()
                .is_some_and(|text| text.starts_with("HTTP/1.1 200"))
            {
                failures.push(reply);
            }
            count += 1;
            thread::sleep(Duration::from_millis(20));
        }
        (count, failures)
    });
    let green_sha = fixture.commit("second-release");
    wait_release(&fixture, &mut agent, "green", &green_sha);
    assert!(wait_until(Duration::from_secs(5), || !alive(blue_pid)));
    let green_pid = pid(&data.join("green/fixture.pid")).unwrap();
    let blue_sha = fixture.commit("third-release");
    wait_release(&fixture, &mut agent, "blue", &blue_sha);
    assert!(wait_until(Duration::from_secs(5), || !alive(green_pid)));
    running.store(false, std::sync::atomic::Ordering::Relaxed);
    let (count, failures) = sampler.join().unwrap();
    assert!(count > 20);
    assert!(
        failures.is_empty(),
        "HTTP failures during switch: {failures:?}"
    );
    assert_eq!((fixture.count("blue"), fixture.count("green")), (2, 1));
    agent.stop();
}

fn rejected_release(marker: &str) {
    let fixture = Fixture::new(false);
    let mut agent = fixture.start(&fixture.root.join("input.yaml"), marker);
    agent.ready(&fixture);
    let good = fixture.commit("healthy-green");
    wait_release(&fixture, &mut agent, "green", &good);
    let data = fixture.project("data");
    let active_pid = pid(&data.join("green/fixture.pid")).unwrap();
    let rejected = fixture.commit(marker);
    assert!(
        wait_until(Duration::from_secs(20), || {
            fixture.state()["managed"]["failed_sha"].as_str() == Some(rejected.as_str())
        }),
        "candidate failure not recorded: {}",
        agent.diagnostics()
    );
    wait_release(&fixture, &mut agent, "green", &good);
    assert!(alive(active_pid));
    let candidate_pid = pid(&data.join("blue/fixture.pid")).unwrap();
    assert!(wait_until(Duration::from_secs(5), || !alive(candidate_pid)));
    let counts = (fixture.count("blue"), fixture.count("green"));
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        (fixture.count("blue"), fixture.count("green")),
        counts,
        "rejected SHA must not rebuild on every poll"
    );
    agent.stop();
    let config = fixture.project("config").join("config.yaml");
    let mut restarted = fixture.start(&config, "persisted-green");
    wait_release(&fixture, &mut restarted, "green", &good);
    thread::sleep(Duration::from_secs(2));
    assert_eq!(
        (fixture.count("blue"), fixture.count("green")),
        counts,
        "restart must reuse last-good green without building old or rejected releases"
    );
    restarted.stop();
}

#[test]
#[ignore = "requires nginx, Git, Linux /proc and loopback socket permission"]
fn unhealthy_update_preserves_last_good_green_across_restart() {
    rejected_release("health-fail");
}

#[test]
#[ignore = "requires nginx, Git, Linux /proc and loopback socket permission"]
fn partial_proxy_switch_rolls_back_to_last_good_green() {
    rejected_release("route-fail");
}

#[test]
#[ignore = "requires nginx, Git, Linux /proc and loopback socket permission"]
fn persisted_interrupted_build_restores_green_without_replaying_candidate() {
    let fixture = Fixture::new(false);
    let mut agent = fixture.start(&fixture.root.join("input.yaml"), "before-interruption");
    agent.ready(&fixture);
    let good = fixture.commit("last-good-green");
    wait_release(&fixture, &mut agent, "green", &good);
    agent.stop();
    let interrupted = fixture.commit("interrupted-candidate");
    let counts = (fixture.count("blue"), fixture.count("green"));
    // Model the durable intent left by interruption, after all owned processes
    // have exited. This exercises journal recovery without orphaning children.
    let mut state = fixture.state();
    state["phase"] = "deploying".into();
    state["managed"]["stage"] = "building".into();
    state["managed"]["candidate_slot"] = "blue".into();
    state["managed"]["candidate_sha"] = interrupted.clone().into();
    state["managed"]["cleanup_slot"] = serde_yaml::Value::Null;
    fs::write(
        fixture.project("state").join("state.yaml"),
        serde_yaml::to_string(&state).unwrap(),
    )
    .unwrap();
    let mut restored = fixture.start(
        &fixture.project("config").join("config.yaml"),
        "after-interruption",
    );
    wait_release(&fixture, &mut restored, "green", &good);
    thread::sleep(Duration::from_secs(3));
    assert_eq!(
        fixture.state()["managed"]["failed_sha"].as_str(),
        Some(interrupted.as_str())
    );
    assert_eq!((fixture.count("blue"), fixture.count("green")), counts);
    restored.stop();
}
