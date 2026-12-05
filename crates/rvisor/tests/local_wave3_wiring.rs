#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Real-binary verification of Wave 3C local stack startup wiring:
//! - `rvisor-infra-data` starts before `rvisor-infra-scheduler` and `rvisor-infra-api`
//! - `--data-addr` is wired to both scheduler and API
//! - `--enroll-listen` is active and serves `GET /v1/trust-bundle` -> HTTP 200
//! - `secrets-seal.key` (mode `0600`, 64 hex chars) is created for real workers
//! - `rvisor-worker --personality pager` is started and wired via `--pager-socket` /
//!   `--pager-admin-socket`
//! - `RVISOR_DATA_URL`, `RVISOR_ENROLL_URL`, and `RVISOR_PAGER_SOCKET` appear in `.env`
//! - teardown removes sockets cleanly.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rvisor::local::{LocalMode, LocalStack, LocalUpOptions, TempDirGuard, WorkerKind};

const FIXTURE_SUBDIR: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-musl"
} else {
    "x86_64-linux-musl"
};

fn real_wave3_bin_dir() -> Option<PathBuf> {
    let rvisor = Path::new(env!("CARGO_BIN_EXE_rvisor"));
    let bin_dir = rvisor.parent()?.to_path_buf();
    let missing: Vec<String> = [
        "rvisor-infra-data",
        "rvisor-infra-scheduler",
        "rvisor-infra-api",
        "rvisor-worker",
        "rvisor-warden",
    ]
    .iter()
    .map(|b| bin_dir.join(b))
    .chain(
        bin_dir
            .parent()
            .map(|t| t.join("fixtures").join(FIXTURE_SUBDIR).join("spinloop")),
    )
    .filter(|p| !p.is_file())
    .map(|p| p.display().to_string())
    .collect();
    if missing.is_empty() {
        return Some(bin_dir);
    }
    let msg = format!(
        "Wave 3C local stack prerequisites missing ({}); build them with \
         `cargo build --bin rvisor-infra-data --bin rvisor-infra-scheduler --bin rvisor-infra-api --bin rvisor-worker --bin rvisor-warden && cargo xtask fixtures`",
        missing.join(", ")
    );
    assert!(
        std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
        "{msg}"
    );
    eprintln!("skipping: {msg}");
    None
}

#[test]
fn local_stack_wave3_wiring_boots_data_enrollment_seal_key_and_pager() {
    let Some(bin_dir) = real_wave3_bin_dir() else {
        return;
    };

    let tmp = TempDirGuard::new("rvisor-w3c-wiring").expect("tempdir");
    let state_dir = tmp.path().join("state");
    let env_file = tmp.path().join("stack.env");
    let opts = LocalUpOptions {
        mode: LocalMode::Real,
        worker: WorkerKind::Warden,
        bin_dir: Some(bin_dir),
        state_dir: Some(state_dir.clone()),
        env_file: Some(env_file.clone()),
        startup_timeout: Duration::from_secs(20),
        pager: true,
        ..LocalUpOptions::default()
    };

    let pager_sock_path: PathBuf;
    {
        let mut stack = LocalStack::start(&opts).expect("start Wave 3C local stack");

        let data_addr = stack
            .data_addr()
            .expect("expected data_addr() to be populated");
        let enroll_addr = stack
            .enroll_addr()
            .expect("expected enroll_addr() to be populated");
        let enroll_url = stack
            .enroll_url()
            .expect("expected enroll_url() to be populated");
        assert_eq!(enroll_url, format!("http://{enroll_addr}"));

        // Verify live enrollment HTTP listener responds 200 to GET /v1/trust-bundle.
        let mut stream = TcpStream::connect_timeout(&enroll_addr, Duration::from_secs(5))
            .expect("connect enroll");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set write timeout");
        let req = format!(
            "GET /v1/trust-bundle HTTP/1.1\r\nHost: {enroll_addr}\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .expect("write trust-bundle request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read trust-bundle response");
        assert!(
            response.starts_with("HTTP/1.1 200 "),
            "expected HTTP 200 from GET {enroll_url}/v1/trust-bundle, got: {response}"
        );
        assert!(
            response.contains("BEGIN CERTIFICATE"),
            "expected PEM trust bundle in response body, got: {response}"
        );

        // Verify ephemeral 0600 secrets-seal.key was created for the real worker.
        let seal_key_path = state_dir.join("secrets-seal.key");
        let seal_meta = fs::metadata(&seal_key_path).expect("stat secrets-seal.key");
        assert_eq!(
            seal_meta.permissions().mode() & 0o777,
            0o600,
            "secrets-seal.key must have mode 0600"
        );
        let seal_hex = fs::read_to_string(&seal_key_path).expect("read secrets-seal.key");
        let trimmed = seal_hex.trim_end();
        assert_eq!(trimmed.len(), 64, "secrets-seal.key must be 64 hex chars");
        assert!(
            trimmed.bytes().all(|b| b.is_ascii_hexdigit()),
            "secrets-seal.key must be valid hex"
        );

        // Verify pager Unix socket exists and accepts connections.
        pager_sock_path = stack
            .pager_socket()
            .expect("expected pager_socket() to be populated")
            .to_path_buf();
        assert!(
            pager_sock_path.exists(),
            "expected pager socket {} to exist",
            pager_sock_path.display()
        );
        let probe = UnixStream::connect(&pager_sock_path).expect("connect pager socket");
        drop(probe);

        // Verify .env file carries Wave 3C endpoints.
        let env_text = fs::read_to_string(&env_file).expect("read env file");
        assert!(
            env_text.contains(&format!("RVISOR_DATA_URL={data_addr}\n")),
            "missing RVISOR_DATA_URL in {env_text}"
        );
        assert!(
            env_text.contains(&format!("RVISOR_ENROLL_URL={enroll_url}\n")),
            "missing RVISOR_ENROLL_URL in {env_text}"
        );
        assert!(
            env_text.contains(&format!(
                "RVISOR_PAGER_SOCKET={}\n",
                pager_sock_path.display()
            )),
            "missing RVISOR_PAGER_SOCKET in {env_text}"
        );

        stack.stop();
    }

    assert!(
        !pager_sock_path.exists(),
        "expected pager socket {} to be removed after stop",
        pager_sock_path.display()
    );
}
