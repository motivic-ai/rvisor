#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! End-to-end test of `/run/rvisor/data` served by the real `rvisor-warden` binary.
//!
//! 1. With `--data-socket <sock>`, the static musl `data_guest` runs Dict, Ring, and Queue
//!    operations against a live `rvisor-infra-data` server through `/run/rvisor/data` and exits 0,
//!    and the host reads back the guest's written Dict value.
//! 2. Without `--data-socket`, `/run/rvisor/data` is not created, so opening it fails cleanly.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataService, ListenEndpoint, ObjectKind,
};
use rvisor_kernel_platform::SeccompTrapPlatform;

const GUEST_SRC: &str = include_str!("../../rvisor-warden-data/guest/data_guest.rs");
const WARDEN_BIN: &str = env!("CARGO_BIN_EXE_rvisor-warden");
const COMPILE_TIMEOUT: Duration = Duration::from_secs(120);
const RUN_TIMEOUT: Duration = Duration::from_secs(60);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_timeout(&mut self, timeout: Duration) -> Result<ExitStatus, String> {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().ok_or("child already reaped")?;
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                self.0 = None;
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out after {timeout:?}"));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn drain(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let _ = pipe.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    rx
}

fn run_bounded(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<(ExitStatus, String, String), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn failed: {e}"))?;
    let out = drain(child.stdout.take().expect("piped stdout"));
    let err = drain(child.stderr.take().expect("piped stderr"));
    let mut guard = ChildGuard(Some(child));
    let status = guard.wait_timeout(timeout);
    drop(guard);
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let collect = |rx: mpsc::Receiver<String>| {
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| "<pipe still held open>".into())
    };
    let stdout = collect(out);
    let stderr = collect(err);
    match status {
        Ok(s) => Ok((s, stdout, stderr)),
        Err(e) => Err(format!("{e}\nstdout:\n{stdout}\nstderr:\n{stderr}")),
    }
}

fn compile_guest(dir: &Path) -> Result<PathBuf, String> {
    let src = dir.join("data_guest.rs");
    let bin = dir.join("data_guest");
    fs::write(&src, GUEST_SRC).map_err(|e| e.to_string())?;
    let (status, stdout, stderr) = run_bounded(
        Command::new("rustc").args([
            "--edition=2024",
            "--target",
            "x86_64-unknown-linux-musl",
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-O",
            src.to_str().expect("utf8 path"),
            "-o",
            bin.to_str().expect("utf8 path"),
        ]),
        COMPILE_TIMEOUT,
    )?;
    if !status.success() {
        return Err(format!(
            "rustc failed ({status}):\nstdout:\n{stdout}\nstderr:\n{stderr}"
        ));
    }
    Ok(bin)
}

fn guest_args(tag: &str) -> [&str; 10] {
    [
        "file",
        "/run/rvisor/data",
        tag,
        "40",
        "16",
        "4",
        "8",
        "8",
        "16",
        "64",
    ]
}

#[test]
fn warden_binary_serves_rvisor_data_file_when_data_socket_is_configured() {
    if let Err(e) = SeccompTrapPlatform::new() {
        eprintln!("skipping: systrap unavailable: {e}");
        return;
    }

    let tmp = TempDir::new("rvisor-warden-data-file");
    let guest = compile_guest(&tmp.0).expect("compile data_guest");

    let sock = tmp.0.join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind data server")
    .spawn();

    let tag = "warden-bin";
    let (status, stdout, stderr) = run_bounded(
        Command::new(WARDEN_BIN)
            .args(["--platform", "systrap", "--data-socket"])
            .arg(&sock)
            .arg("--run")
            .arg(&guest)
            .arg("--")
            .args(guest_args(tag)),
        RUN_TIMEOUT,
    )
    .expect("run rvisor-warden");
    assert!(
        status.success(),
        "rvisor-warden exited {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    for expected in [
        "dict_put n=40 ",
        "dict_get n=40 ",
        "dict_get_loop n=40 ",
        "ring_append msgs=64 ",
        "queue_put_get msgs=128 ",
        "DATA_GUEST_OK transport=file",
    ] {
        assert!(
            stdout.contains(expected),
            "missing {expected:?} in stdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    let mut client = DataClient::connect_unix(&sock).expect("host client");
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "guest-bench",
            format!("{tag}-dict"),
        ))
        .expect("open guest dict");
    assert!(!dict.created, "guest dict must already exist");
    let got = client
        .dict_get(dict.object_id, &[b"k00000043"], false)
        .expect("dict_get");
    let item = got[0].as_ref().expect("guest key present");
    let mut want = vec![0u8; 64];
    want[..8].copy_from_slice(&43u64.to_le_bytes());
    for (i, b) in want.iter_mut().enumerate().skip(8) {
        *b = 43u8.wrapping_add(i as u8);
    }
    assert_eq!(item.value, want, "host sees the guest's written value");
    server.shutdown();
}

#[test]
fn warden_binary_omits_rvisor_data_file_without_data_socket() {
    if let Err(e) = SeccompTrapPlatform::new() {
        eprintln!("skipping: systrap unavailable: {e}");
        return;
    }

    let tmp = TempDir::new("rvisor-warden-no-data");
    let guest = compile_guest(&tmp.0).expect("compile data_guest");

    let (status, stdout, stderr) = run_bounded(
        Command::new(WARDEN_BIN)
            .args(["--platform", "systrap", "--run"])
            .arg(&guest)
            .arg("--")
            .args(guest_args("no-data")),
        RUN_TIMEOUT,
    )
    .expect("run rvisor-warden without --data-socket");
    assert!(
        !status.success(),
        "expected non-zero exit when /run/rvisor/data is absent\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains("DATA_GUEST_OK"),
        "guest should not have opened /run/rvisor/data\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}
