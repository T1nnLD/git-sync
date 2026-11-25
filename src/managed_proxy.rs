//! Private nginx configuration and bounded, header-only readiness probes.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
    time::{Duration, Instant},
};

pub(crate) const ROUTE_HEADER: &str = "X-Git-Sync-Route";
const MAX_HEADERS: usize = 16 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct ProxySpec {
    pub(crate) directory: PathBuf,
    pub(crate) listen: SocketAddr,
    pub(crate) upstream: SocketAddr,
    pub(crate) route_token: String,
    pub(crate) drain_timeout: Duration,
}

fn quoted_path(path: &std::path::Path) -> Result<String> {
    let text = path.to_str().context("nginx path must be UTF-8")?;
    ensure!(path.is_absolute(), "nginx paths must be absolute");
    ensure!(
        !text.chars().any(char::is_control) && !text.contains('$'),
        "nginx path contains unsupported control characters or dollar sign"
    );
    // Reject dollar signs because nginx expansion differs between directives.
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

impl ProxySpec {
    pub(crate) fn config_path(&self) -> PathBuf {
        self.directory.join("nginx.conf")
    }
    pub(crate) fn render(&self) -> Result<String> {
        ensure!(
            self.listen.port() >= 1024,
            "nginx listen port must be unprivileged"
        );
        ensure!(
            self.upstream.ip().is_loopback() && self.upstream.port() != 0,
            "nginx upstream must be a loopback socket"
        );
        ensure!(
            !self.route_token.is_empty()
                && self.route_token.len() <= 128
                && self
                    .route_token
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'),
            "invalid nginx route token"
        );
        ensure!(
            !self.drain_timeout.is_zero() && self.drain_timeout <= Duration::from_secs(300),
            "nginx drain timeout must be within 1ms..300s"
        );
        let pid = quoted_path(&self.directory.join("nginx.pid"))?;
        let body = quoted_path(&self.directory.join("client_temp"))?;
        let proxy = quoted_path(&self.directory.join("proxy_temp"))?;
        Ok(format!(
            r#"worker_processes 1;
daemon off;
master_process on;
pid {pid};
error_log stderr warn;
worker_shutdown_timeout {drain}ms;
events {{ worker_connections 1024; }}
http {{
    access_log off;
    client_max_body_size 0;
    client_body_temp_path {body};
    proxy_temp_path {proxy};
    map $http_upgrade $connection_upgrade {{ default upgrade; '' close; }}
    server {{
        listen {listen};
        server_name _;
        location / {{
            proxy_pass http://{upstream};
            proxy_http_version 1.1;
            proxy_set_header Host $http_host;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection $connection_upgrade;
            proxy_buffering off;
            proxy_request_buffering off;
            proxy_connect_timeout 3s;
            proxy_read_timeout 300s;
            proxy_send_timeout 300s;
            proxy_hide_header X-Git-Sync-Route;
            add_header X-Git-Sync-Route {token} always;
        }}
    }}
}}
"#,
            drain = self.drain_timeout.as_millis().max(1),
            listen = self.listen,
            upstream = self.upstream,
            token = self.route_token
        ))
    }
    pub(crate) fn foreground_args(&self) -> Vec<OsString> {
        vec![
            "-p".into(),
            self.directory.as_os_str().to_owned(),
            "-c".into(),
            self.config_path().into_os_string(),
        ]
    }
    /// Keep the existing config intact until the complete candidate passes nginx -t.
    /// Caller owns the directory and serializes config changes and reload signals.
    pub(crate) fn install(&self, nginx: &OsStr, timeout: Duration) -> Result<()> {
        let config = self.render()?;
        use crate::managed_layout::{private_if_present, reject_symlinks};
        ensure!(
            !self
                .directory
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
            "nginx path contains parent traversal"
        );
        let staged = self.directory.join("nginx.conf.pending");
        // Validate all nginx-controlled paths before mutating any of them.
        reject_symlinks(&self.directory)?;
        private_if_present(&self.directory)?;
        for name in ["client_temp", "proxy_temp"] {
            let path = self.directory.join(name);
            reject_symlinks(&path)?;
            private_if_present(&path)?;
        }
        for path in [
            self.config_path(),
            staged.clone(),
            self.directory.join("nginx.pid"),
        ] {
            reject_symlinks(&path)?;
            match fs::symlink_metadata(&path) {
                Ok(meta) => ensure!(
                    meta.is_file() && meta.uid() == unsafe { libc::geteuid() },
                    "nginx leaf must be an owned regular file"
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e).context("inspect nginx path"),
            }
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.directory)
            .context("create private nginx directory")?;
        private_if_present(&self.directory)?;
        for name in ["client_temp", "proxy_temp"] {
            let path = self.directory.join(name);
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .or_else(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        Ok(())
                    } else {
                        Err(e)
                    }
                })?;
            private_if_present(&path)?;
        }
        let mut created = false;
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&staged)
                .context("create candidate nginx config")?;
            created = true;
            file.write_all(config.as_bytes())?;
            file.sync_all()?;
            crate::command_runner::run_with_env(
                nginx,
                &[
                    "-t".into(),
                    "-p".into(),
                    self.directory.as_os_str().to_owned(),
                    "-c".into(),
                    staged.as_os_str().to_owned(),
                ],
                &self.directory,
                timeout,
                &[],
            )
            .context("validate private nginx config")?;
            fs::rename(&staged, self.config_path()).context("commit nginx configuration")?;
            fs::File::open(&self.directory)?.sync_all()?;
            Ok(())
        })();
        // Only remove our candidate when we created it (a pre-existing candidate
        // indicates a conflicting operation and must not be deleted).
        if result.is_err() && created {
            let _ = fs::remove_file(&staged);
        }
        result
    }
}

#[derive(Debug)]
pub(crate) struct HttpProbe {
    pub(crate) status: u16,
    pub(crate) route_token: Option<String>,
}
impl HttpProbe {
    pub(crate) fn ready(&self) -> bool {
        (200..300).contains(&self.status)
    }
}
fn remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "HTTP probe deadline exceeded");
    Ok(remaining)
}

/// Reads bounded headers; discards body bytes arriving in the final fixed chunk.
pub(crate) fn http_probe(address: SocketAddr, path: &str, timeout: Duration) -> Result<HttpProbe> {
    ensure!(!timeout.is_zero(), "HTTP probe timeout must be positive");
    ensure!(
        path.starts_with('/')
            && path.len() <= 4096
            && path.bytes().all(|b| b > 32 && b < 127)
            && !path.contains('#'),
        "invalid HTTP readiness path"
    );
    let deadline = Instant::now()
        .checked_add(timeout)
        .context("HTTP probe timeout too large")?;
    let mut stream = TcpStream::connect_timeout(&address, remaining(deadline)?)
        .context("HTTP probe connection failed")?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    let mut sent = 0;
    while sent < request.len() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        let n = stream
            .write(&request.as_bytes()[sent..])
            .context("HTTP probe write failed")?;
        ensure!(n != 0, "HTTP probe write ended early");
        sent += n;
    }
    let mut headers = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        ensure!(
            headers.len() < MAX_HEADERS,
            "HTTP probe headers exceed limit"
        );
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let count = stream.read(&mut chunk).context("HTTP probe read failed")?;
        ensure!(count != 0, "HTTP probe headers ended early");
        headers.extend_from_slice(&chunk[..count]);
        if let Some(end) = headers.windows(4).position(|window| window == b"\r\n\r\n") {
            ensure!(end + 4 <= MAX_HEADERS, "HTTP probe headers exceed limit");
            headers.truncate(end + 4);
            break;
        }
    }
    remaining(deadline)?;
    let text = std::str::from_utf8(&headers).context("invalid HTTP response headers")?;
    let mut lines = text.split("\r\n");
    let first = lines.next().context("missing HTTP status")?;
    let mut fields = first.splitn(3, ' ');
    ensure!(
        matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1")),
        "unsupported HTTP response version"
    );
    let code = fields.next().context("missing HTTP status code")?;
    ensure!(
        code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()),
        "invalid HTTP status code"
    );
    let status = code.parse::<u16>()?;
    ensure!((100..600).contains(&status), "invalid HTTP status code");
    let mut route_token = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').context("invalid HTTP header")?;
        if name.eq_ignore_ascii_case(ROUTE_HEADER) {
            let value = value.trim();
            ensure!(
                route_token.is_none()
                    && !value.is_empty()
                    && value.len() <= 128
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "invalid HTTP route token"
            );
            route_token = Some(value.to_owned());
        }
    }
    Ok(HttpProbe {
        status,
        route_token,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn spec() -> ProxySpec {
        ProxySpec {
            directory: PathBuf::from("/tmp/private \"dir"),
            listen: "[::1]:8080".parse().unwrap(),
            upstream: "[::1]:19000".parse().unwrap(),
            route_token: "release_abc-1".into(),
            drain_timeout: Duration::from_secs(2),
        }
    }
    #[test]
    fn config_is_private_and_ipv6_safe() {
        let rendered = spec().render().unwrap();
        for needle in [
            "listen [::1]:8080;",
            "proxy_pass http://[::1]:19000;",
            "worker_processes 1;",
            "daemon off;",
            "access_log off;",
            "worker_shutdown_timeout 2000ms;",
            "proxy_request_buffering off;",
            "proxy_buffering off;",
            "proxy_hide_header X-Git-Sync-Route;",
            "\\\"dir",
        ] {
            assert!(rendered.contains(needle), "missing {needle}");
        }
    }
    #[test]
    fn injection_and_external_upstream_rejected() {
        let mut s = spec();
        s.route_token = "bad; include /etc/nginx;".into();
        assert!(s.render().is_err());
        s = spec();
        s.directory = "/tmp/new\nline".into();
        assert!(s.render().is_err());
        s.directory = "/tmp/$variable".into();
        assert!(s.render().is_err());
        s = spec();
        s.upstream = "192.0.2.1:8080".parse().unwrap();
        assert!(s.render().is_err());
    }
    #[test]
    fn probe_paths_reject_request_injection() {
        for path in [
            "/\r\nX: bad",
            "/with space",
            "http://localhost/",
            "/#fragment",
        ] {
            assert!(
                http_probe("127.0.0.1:1".parse().unwrap(), path, Duration::from_secs(1)).is_err()
            );
        }
    }
    fn serve(response: Vec<u8>, delay: Duration) -> (SocketAddr, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let join = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        // The client deadline may expire before connect when
                        // other parallel tests occupy the scheduler.
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("fixture accept: {error}"),
                }
            };
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request);
            std::thread::sleep(delay);
            let _ = socket.write_all(&response);
        });
        (address, join)
    }
    #[test]
    fn probe_returns_only_status_and_route() {
        let (address, server) = serve(
            b"HTTP/1.1 204 No Content\r\nX-Git-Sync-Route: release_1\r\n\r\nSECRET BODY".to_vec(),
            Duration::ZERO,
        );
        let probe = http_probe(address, "/health", Duration::from_secs(1)).unwrap();
        assert!(probe.ready());
        assert_eq!(probe.route_token.as_deref(), Some("release_1"));
        server.join().unwrap();
    }
    #[test]
    fn probe_rejects_truncation_and_oversize() {
        for response in [
            b"HTTP/1.1 200 OK\r\n".to_vec(),
            [
                b"HTTP/1.1 200 OK\r\nX: ".as_slice(),
                vec![b'a'; MAX_HEADERS].as_slice(),
            ]
            .concat(),
        ] {
            let (address, server) = serve(response, Duration::ZERO);
            assert!(http_probe(address, "/", Duration::from_secs(1)).is_err());
            server.join().unwrap();
        }
    }
    #[test]
    fn probe_obeys_whole_deadline() {
        let (address, server) = serve(
            b"HTTP/1.1 200 OK\r\n\r\n".to_vec(),
            Duration::from_millis(400),
        );
        let start = Instant::now();
        assert!(http_probe(address, "/", Duration::from_millis(100)).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        server.join().unwrap();
    }
}

#[cfg(test)]
mod installation_tests {
    use super::*;
    fn isolated() -> ProxySpec {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        ProxySpec {
            directory: std::env::temp_dir()
                .join(format!("git-sync-nginx-{}-{unique}", std::process::id())),
            listen: "127.0.0.1:18080".parse().unwrap(),
            upstream: "127.0.0.1:18081".parse().unwrap(),
            route_token: "candidate1".into(),
            drain_timeout: Duration::from_secs(1),
        }
    }
    #[test]
    fn failed_validation_preserves_previous_config() {
        let spec = isolated();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&spec.directory)
            .unwrap();
        fs::write(spec.config_path(), b"previous config").unwrap();
        assert!(
            spec.install(OsStr::new("/bin/false"), Duration::from_secs(1))
                .is_err()
        );
        assert_eq!(fs::read(spec.config_path()).unwrap(), b"previous config");
        assert!(!spec.directory.join("nginx.conf.pending").exists());
        fs::remove_dir_all(&spec.directory).unwrap();
    }
    #[test]
    fn symlinks_are_rejected_without_touching_external_targets() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let spec = isolated();
        let outside = spec.directory.with_extension("outside");
        fs::DirBuilder::new().mode(0o755).create(&outside).unwrap();
        fs::write(outside.join("sentinel"), b"untouched").unwrap();
        let original_mode = fs::metadata(&outside).unwrap().permissions().mode();
        symlink(&outside, &spec.directory).unwrap();
        assert!(
            spec.install(OsStr::new("/bin/true"), Duration::from_secs(1))
                .is_err()
        );
        fs::remove_file(&spec.directory).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&spec.directory)
            .unwrap();
        for leaf in [
            "client_temp",
            "proxy_temp",
            "nginx.conf",
            "nginx.pid",
            "nginx.conf.pending",
        ] {
            symlink(outside.join("sentinel"), spec.directory.join(leaf)).unwrap();
            assert!(
                spec.install(OsStr::new("/bin/true"), Duration::from_secs(1))
                    .is_err()
            );
            fs::remove_file(spec.directory.join(leaf)).unwrap();
        }
        assert_eq!(
            fs::metadata(&outside).unwrap().permissions().mode(),
            original_mode
        );
        assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"untouched");
        assert_eq!(fs::read_dir(&spec.directory).unwrap().count(), 0);
        fs::remove_dir_all(&spec.directory).unwrap();
        fs::remove_dir_all(&outside).unwrap();
    }
    #[test]
    #[ignore = "run cargo test managed_proxy -- --ignored with local socket permission and nginx installed"]
    fn real_nginx_validates_isolated_config_when_installed() {
        if std::process::Command::new("nginx")
            .arg("-v")
            .output()
            .is_err()
        {
            return;
        }
        let spec = isolated();
        let result = spec.install(OsStr::new("nginx"), Duration::from_secs(3));
        fs::remove_dir_all(&spec.directory).unwrap();
        result.unwrap();
    }
}
