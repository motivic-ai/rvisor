use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const ADMIN: &str = "test-location-admin";

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rvisor-edge-location-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).expect("create fresh API directory");
        Self(path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Always builds: a binary left in the target directory by another checkout would be run as is.
fn build_rvisor_infra_api() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        let exe = std::env::current_exe().unwrap();
        let release = exe.ancestors().any(|dir| dir.ends_with("release"));
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace.join("target"));
        let profile = if release { "release" } else { "debug" };
        let binary = target
            .join(profile)
            .join(format!("rvisor-infra-api{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        cmd.current_dir(workspace).args([
            "build",
            "-q",
            "-p",
            "rvisor-infra-api",
            "--bin",
            "rvisor-infra-api",
        ]);
        if release {
            cmd.arg("--release");
        }
        assert!(cmd.status().expect("build rvisor-infra-api").success());
        assert!(
            binary.is_file(),
            "missing API binary at {}",
            binary.display()
        );
        binary
    })
}

pub struct LiveApi {
    pub addr: SocketAddr,
    _child: ChildGuard,
    _dir: TempDirGuard,
}

impl LiveApi {
    pub fn start(log: SocketAddr) -> Self {
        let dir = TempDirGuard::new();
        let addr_file = dir.0.join("api.addr");
        let mut child = ChildGuard(
            Command::new(build_rvisor_infra_api())
                .args([
                    "--log",
                    &log.to_string(),
                    "--listen",
                    "127.0.0.1:0",
                    "--api-key",
                    ADMIN,
                    "--addr-file",
                ])
                .arg(&addr_file)
                .spawn()
                .expect("spawn rvisor-infra-api"),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let addr = loop {
            if let Ok(contents) = fs::read_to_string(&addr_file) {
                break contents.trim().parse().expect("API listen address");
            }
            if let Some(status) = child.0.try_wait().unwrap() {
                panic!("API exited before writing its address: {status}");
            }
            assert!(Instant::now() < deadline, "waiting for API address file");
            thread::sleep(Duration::from_millis(10));
        };
        Self {
            addr,
            _child: child,
            _dir: dir,
        }
    }

    pub fn request(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: &str,
    ) -> (u16, String) {
        let timeout = Duration::from_secs(5);
        let mut stream = TcpStream::connect_timeout(&self.addr, timeout).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let authorization = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{authorization}\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.addr,
            body.len()
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").expect("HTTP response");
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body.to_owned())
    }

    pub fn tenant_key(&self) -> String {
        let (status, body) = self.request(
            "POST",
            "/v1/tenants",
            Some(ADMIN),
            r#"{"tenant_id":100,"name":"location-test","issue_key":true}"#,
        );
        assert_eq!(status, 201, "{body}");
        let (_, value) = body.split_once(r#""api_key":""#).expect("issued API key");
        value.split_once('"').unwrap().0.to_owned()
    }
}
