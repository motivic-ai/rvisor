#![forbid(unsafe_code)]

//! The standalone `rvisor-infra-edge service-router` binary fails closed (issue 278 ask 2):
//! no auth flags denies every request, `--public` must be explicit, and contradictory auth
//! flags refuse to start. Every child is killed and reaped by a guard; ports are `0`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct RouterChild(Child);

impl Drop for RouterChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn base_args(backend: SocketAddr) -> Vec<String> {
    [
        "service-router",
        "--listen",
        "127.0.0.1:0",
        "--service-id",
        "cli",
        "--backend",
        &backend.to_string(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// A loopback port with nothing listening: the router's upstream connect fails, so a request
/// that passes the gate comes back `502`.
fn dead_backend() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn spawn_router(extra: &[&str]) -> (RouterChild, SocketAddr) {
    let mut args = base_args(dead_backend());
    args.extend(extra.iter().map(|s| s.to_string()));
    let mut child = RouterChild(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn service-router"),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .expect("ready line");
    let addr = line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))
        .unwrap_or_else(|| panic!("no listen= in {line:?}"))
        .parse()
        .unwrap();
    (child, addr)
}

fn status(router: SocketAddr, authorization: Option<&str>) -> u16 {
    let mut s = TcpStream::connect_timeout(&router, Duration::from_secs(2)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = "GET / HTTP/1.1\r\nHost: cli.local\r\nConnection: close\r\n".to_owned();
    if let Some(a) = authorization {
        req.push_str(&format!("Authorization: {a}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let head = String::from_utf8_lossy(&raw);
    head.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or_else(|| panic!("bad response: {head}"))
}

#[test]
fn cli_router_denies_by_default_and_opens_only_on_explicit_public() {
    let (_g, at) = spawn_router(&[]);
    assert_eq!(status(at, None), 401, "no auth flags must deny");
    assert_eq!(status(at, Some("Bearer anything")), 401);

    let (_g, at) = spawn_router(&["--bearer-token", "cli-secret"]);
    assert_eq!(status(at, None), 401);
    assert_eq!(status(at, Some("Bearer cli-secret")), 502, "past the gate");

    let (_g, at) = spawn_router(&["--public"]);
    assert_eq!(status(at, None), 502, "--public admits a tokenless request");

    // `--api` with nothing listening: no snapshot ever lands, so everything is denied.
    let api = dead_backend().to_string();
    let (_g, at) = spawn_router(&["--api", &api, "--tenant-id", "7"]);
    assert_eq!(status(at, None), 401);
    assert_eq!(status(at, Some("Bearer rvst_00.11")), 401);
}

#[test]
fn cli_router_refuses_contradictory_auth_flags() {
    let api = dead_backend().to_string();
    for extra in [
        vec!["--public", "--bearer-token", "x"],
        vec!["--bearer-token", "x", "--public"],
        vec!["--api", api.as_str(), "--public"],
        vec!["--api", api.as_str(), "--bearer-token", "x"],
        vec!["--api-host-check"],
        vec!["--scale-from-zero"],
        vec!["--tls-remote-signer"],
        vec!["--api", api.as_str(), "--tls-remote-signer"],
        vec!["--tls-cert", "demo.apps.rvisor.local=1:/nonexistent.pem"],
        vec![
            "--api",
            api.as_str(),
            "--router-token",
            "rvrt_a.b",
            "--api-token",
            "signer-tok",
        ],
    ] {
        let mut args = base_args(dead_backend());
        args.extend(extra.iter().map(|s| s.to_string()));
        let out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .expect("run service-router");
        assert!(!out.status.success(), "{extra:?} must refuse to start");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.contains("ready"), "{extra:?} started: {stdout}");
    }
}

#[test]
fn cli_router_refuses_cold_start_timeout_above_ceiling() {
    let api = dead_backend().to_string();
    for extra in [
        vec!["--public", "--cold-start-timeout-ms", "60001"],
        vec![
            "--api",
            api.as_str(),
            "--api-host-check",
            "--scale-from-zero",
            "--cold-start-timeout-ms",
            "60001",
        ],
        vec!["--public", "--cold-start-timeout-ms", "0"],
    ] {
        let mut args = base_args(dead_backend());
        args.extend(extra.iter().map(|s| s.to_string()));
        let out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .expect("run service-router");
        assert!(!out.status.success(), "{extra:?} must refuse to start");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout.contains("ready"), "{extra:?} started: {stdout}");
        assert!(
            stderr.contains("60000"),
            "{extra:?} error should name the 60000 ms limit, got stderr: {stderr}"
        );
    }

    // At the ceiling (60000 ms), startup succeeds cleanly.
    let (_g, at) = spawn_router(&["--public", "--cold-start-timeout-ms", "60000"]);
    assert_eq!(status(at, None), 502);
}

#[test]
fn cli_router_scale_from_zero_requires_api_host_check() {
    let api = dead_backend().to_string();
    let mut args = base_args(dead_backend());
    args.extend(
        ["--api", api.as_str(), "--scale-from-zero"]
            .into_iter()
            .map(str::to_owned),
    );
    let out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
        .args(&args)
        .stdin(Stdio::null())
        .output()
        .expect("run service-router");
    assert!(
        !out.status.success(),
        "--api --scale-from-zero without --api-host-check must fail"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("ready"), "unexpected ready: {stdout}");
    assert!(
        stderr.contains("--api-host-check"),
        "stderr must name --api-host-check, got: {stderr}"
    );
}
