#![forbid(unsafe_code)]

use rustix::io::Errno;
use std::net::UdpSocket;
use std::process::Command;

fn assert_tunnel_rejected(tunnel_args: &[&str]) {
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
        .arg("run")
        .args(tunnel_args)
        .args(["--run-ms", "0"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains("rvisor-infra-edge ready"), "{stdout}");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    for reason in [
        "loopback",
        "--tunnel",
        "no same-region tunnel key",
        "unsigned frames",
        "service-router --tun --tunnel-key-file",
    ] {
        assert!(stderr.contains(reason), "missing {reason:?} in {stderr:?}");
    }
}

#[test]
fn run_rejects_unspecified_ipv4_tunnel() {
    assert_tunnel_rejected(&["--tunnel", "0.0.0.0:0"]);
}

#[test]
fn run_rejects_unspecified_ipv6_tunnel() {
    assert_tunnel_rejected(&["--tunnel", "[::]:0"]);
}

#[test]
fn run_rejects_non_loopback_ipv4_tunnel() {
    assert_tunnel_rejected(&["--tunnel=192.0.2.1:0"]);
}

fn assert_run_ms_rejected(run_ms_args: &[&str]) {
    // A bind attempted before the duration is validated fails on this port instead.
    let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
        .args(["run", "--internet"])
        .arg(occupied.local_addr().unwrap().to_string())
        .args(run_ms_args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("--run-ms"), "{stderr}");
    assert!(!stdout.contains("rvisor-infra-edge ready"), "{stdout}");
}

#[test]
fn run_rejects_invalid_run_ms() {
    assert_run_ms_rejected(&["--run-ms", "abc"]);
}

#[test]
fn run_rejects_run_ms_without_a_value() {
    assert_run_ms_rejected(&["--run-ms"]);
}

#[test]
fn run_checks_tunnel_before_binding_internet() {
    let occupied = UdpSocket::bind("127.0.0.1:0").unwrap();
    let err = rvisor_infra_edge::run_cli(&[
        "run".into(),
        "--internet".into(),
        occupied.local_addr().unwrap().to_string(),
        "--tunnel".into(),
        "0.0.0.0:0".into(),
        "--run-ms".into(),
        "0".into(),
    ])
    .unwrap_err();
    assert!(err.contains("loopback --tunnel"), "{err}");
}

#[test]
fn run_accepts_loopback_ipv6_tunnel() {
    if let Err(err) = UdpSocket::bind("[::1]:0") {
        assert!(
            matches!(
                Errno::from_io_error(&err),
                Some(Errno::AFNOSUPPORT | Errno::ADDRNOTAVAIL)
            ),
            "unexpected IPv6 loopback bind error: {err}"
        );
        eprintln!("skipping IPv6 loopback tunnel test: cannot bind [::1]:0: {err}");
        return;
    }
    let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
        .args(["run", "--tunnel", "[::1]:0", "--run-ms", "0"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains(" tunnel=[::1]:"), "{stdout}");
}

#[test]
fn version_flags_print_binary_version_tag() {
    let expected = format!("rvisor-infra-edge {}", rvisor_protocol::BINARY_VERSION_TAG);
    for flag in ["-V", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success(), "{flag}: {output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.trim(), expected);
    }
}
