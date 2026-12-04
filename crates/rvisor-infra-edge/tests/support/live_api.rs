#[allow(clippy::duplicate_mod)]
#[path = "temp_dir.rs"]
mod temp_dir;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use temp_dir::TempDir;

pub const ADMIN: &str = "test-location-admin";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Always builds, and runs the executable Cargo names: a binary left in a target directory by
/// another checkout, or in one Cargo is not using, would be run as is.
fn build_rvisor_infra_api() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        let exe = std::env::current_exe().unwrap();
        let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        cmd.current_dir(workspace).stderr(Stdio::inherit()).args([
            "build",
            "-q",
            "-p",
            "rvisor-infra-api",
            "--bin",
            "rvisor-infra-api",
            "--message-format=json-render-diagnostics",
        ]);
        if exe.ancestors().any(|dir| dir.ends_with("release")) {
            cmd.arg("--release");
        }
        let out = cmd.output().expect("build rvisor-infra-api");
        assert!(
            out.status.success(),
            "build rvisor-infra-api: {}",
            out.status
        );
        let name = format!("rvisor-infra-api{}", std::env::consts::EXE_SUFFIX);
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| json_string(l.split("\"executable\":\"").nth(1)?))
            .map(PathBuf::from)
            .find(|p| p.file_name().is_some_and(|n| n == name.as_str()))
            .expect("cargo reported no rvisor-infra-api executable")
    })
}

/// Decodes a JSON string from just after its opening quote to its closing one.
fn json_string(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => out.push(match chars.next()? {
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?
                }
                c => c,
            }),
            c => out.push(c),
        }
    }
}

#[test]
fn json_string_decodes_what_cargo_escapes_in_a_path() {
    assert_eq!(
        json_string(r#"/t/a\"b\\c/api","fresh":true"#).unwrap(),
        r#"/t/a"b\c/api"#
    );
    assert_eq!(
        json_string(r#"/t/caf\u00e9/\u0001x\n""#).unwrap(),
        "/t/caf\u{e9}/\u{1}x\n"
    );
    assert_eq!(json_string("/t/café\""), Some("/t/café".into()));
    assert_eq!(json_string("/t/unterminated"), None);
    assert_eq!(json_string(r#"/t/\ud83d""#), None);
}

pub struct LiveApi {
    pub addr: SocketAddr,
    pub internal_addr: SocketAddr,
    _child: ChildGuard,
    _dir: TempDir,
}

impl LiveApi {
    pub fn start(log: SocketAddr, signer: Option<&str>) -> Self {
        let dir = TempDir::new();
        let addr_file = dir.0.join("api.addr");
        let internal_addr_file = dir.0.join("api.internal.addr");
        let mut command = Command::new(build_rvisor_infra_api());
        command.args([
            "--log",
            &log.to_string(),
            "--listen",
            "127.0.0.1:0",
            "--internal-listen",
            "127.0.0.1:0",
            "--api-key",
            ADMIN,
            "--addr-file",
        ]);
        command.arg(&addr_file);
        command.arg("--internal-addr-file");
        command.arg(&internal_addr_file);
        command.env_remove("RVISOR_INGRESS_SIGNER_TOKEN");
        if let Some(token) = signer {
            command.args(["--ingress-signer-token", token]);
        }
        let mut child = ChildGuard(command.spawn().expect("spawn rvisor-infra-api"));
        let deadline = Instant::now() + Duration::from_secs(20);
        let (addr, internal_addr) = loop {
            if let Ok(contents) = fs::read_to_string(&addr_file)
                && let Ok(int_contents) = fs::read_to_string(&internal_addr_file)
            {
                break (
                    contents.trim().parse().expect("API listen address"),
                    int_contents
                        .trim()
                        .parse()
                        .expect("API internal listen address"),
                );
            }
            if let Some(status) = child.0.try_wait().unwrap() {
                panic!("API exited before writing its address: {status}");
            }
            assert!(Instant::now() < deadline, "waiting for API address file");
            thread::sleep(Duration::from_millis(10));
        };
        Self {
            addr,
            internal_addr,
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
        self.request_to(self.addr, method, path, key, body)
    }

    pub fn internal_request(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: &str,
    ) -> (u16, String) {
        self.request_to(self.internal_addr, method, path, key, body)
    }

    fn request_to(
        &self,
        addr: SocketAddr,
        method: &str,
        path: &str,
        key: Option<&str>,
        body: &str,
    ) -> (u16, String) {
        let timeout = Duration::from_secs(5);
        let mut stream = TcpStream::connect_timeout(&addr, timeout).unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let authorization = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\n{authorization}\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            addr,
            body.len()
        )
        .unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (headers, body) = raw.split_once("\r\n\r\n").expect("HTTP response");
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, body.to_owned())
    }

    pub fn router_token(&self, service: &str) -> String {
        let (status, body) = self.internal_request(
            "POST",
            &format!("/internal/v1/services/{service}/router-tokens"),
            Some(ADMIN),
            r#"{"tenant_id":100}"#,
        );
        assert_eq!(status, 201, "{body}");
        let (_, value) = body
            .split_once(r#""token":""#)
            .expect("issued router token");
        json_string(value).unwrap()
    }

    pub fn write_pool(&self, service: &str, jobs: &[JobId]) {
        let replicas = jobs
            .iter()
            .map(|job| format!(r#"{{"job_id":"{job}","endpoint":"127.0.0.1:8080"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let body = format!(
            r#"{{"hostname":"{service}.apps.rvisor.local","tenant_id":100,"target":{{"kind":"replica_pool","service_id":"{service}","network_id":100,"replicas":[{replicas}]}}}}"#
        );
        let (status, body) = self.request("POST", "/v1/ingress/routes", Some(ADMIN), &body);
        assert_eq!(status, 201, "{body}");
    }

    pub fn tenant_key(&self) -> String {
        let (status, body) = self.internal_request(
            "POST",
            "/internal/v1/tenants",
            Some(ADMIN),
            r#"{"tenant_id":100,"name":"location-test","issue_key":true}"#,
        );
        assert_eq!(status, 201, "{body}");
        let (_, value) = body.split_once(r#""api_key":""#).expect("issued API key");
        value.split_once('"').unwrap().0.to_owned()
    }
}
