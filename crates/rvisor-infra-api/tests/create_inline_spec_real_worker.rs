#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! A create from inline `image`/`argv`/`tty` boots the musl `spinloop` fixture on a real
//! scheduler, worker and warden, and the terminate records one exit.
//!
//! Skips when the sibling binaries (`rvisor-infra-scheduler`, `rvisor-worker`, `rvisor-warden`)
//! or `cargo xtask fixtures` output are missing, unless `RVISOR_REQUIRE_REAL_WORKER=1`.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore};

const FIXTURE_SUBDIR: &str = if cfg!(target_arch = "aarch64") {
    "aarch64-linux-musl"
} else {
    "x86_64-linux-musl"
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-api-inline-real-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// SIGTERM the exact PID (the worker reaps its wardens on it), SIGKILL after a bounded wait.
struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.0.id().to_string()])
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.0.try_wait(), Ok(None)) {
            thread::sleep(Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(cmd: &mut Command) -> ChildGuard {
    ChildGuard(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn stack process"),
    )
}

fn wait_for_addr_file(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(path)
            && let Ok(addr) = s.trim().parse()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("{} was not written in time", path.display());
}

fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("status line");
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line {line:?}"));
    let mut len = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line).expect("header line");
        let h = line.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().expect("content-length");
        }
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).expect("body");
    (status, String::from_utf8(body).expect("utf-8 body"))
}

fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":\"");
    let start = body.find(&needle)? + needle.len();
    Some(&body[start..start + body[start..].find('"')?])
}

/// `(<target>/<profile>, spinloop bytes)`, or `None` (skip) when anything is missing.
fn real_parts() -> Option<(PathBuf, Vec<u8>)> {
    let bin_dir = Path::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
        .parent()?
        .to_path_buf();
    let fixture = bin_dir
        .parent()?
        .join("fixtures")
        .join(FIXTURE_SUBDIR)
        .join("spinloop");
    let mut missing: Vec<PathBuf> = ["rvisor-infra-scheduler", "rvisor-worker", "rvisor-warden"]
        .iter()
        .map(|b| bin_dir.join(b))
        .chain([fixture.clone()])
        .filter(|p| !p.is_file())
        .collect();
    let bytes = fs::read(&fixture).ok();
    if bytes.is_none() && missing.is_empty() {
        missing.push(fixture);
    }
    if !missing.is_empty() {
        assert!(
            std::env::var_os("RVISOR_REQUIRE_REAL_WORKER").is_none(),
            "RVISOR_REQUIRE_REAL_WORKER is set but {missing:?} are missing"
        );
        eprintln!("skipping: {missing:?} missing (cargo build the bins, cargo xtask fixtures)");
        return None;
    }
    Some((bin_dir, bytes?))
}

#[test]
fn inline_tty_spec_boots_spinloop_on_a_real_worker() {
    let Some((bin_dir, spinloop)) = real_parts() else {
        return;
    };
    let dir = TempDir::new("e2e");
    let blobs = dir.0.join("blobs");
    let (image, _) = LocalDirStore::open(&blobs)
        .unwrap()
        .put_data(&spinloop)
        .unwrap();
    let image_hex: String = image
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let sched_addr_file = dir.0.join("sched.addr");
    let _sched = spawn(
        Command::new(bin_dir.join("rvisor-infra-scheduler"))
            .args(["--listen", "127.0.0.1:0", "--state-dir"])
            .arg(dir.0.join("sched"))
            .arg("--addr-file")
            .arg(&sched_addr_file)
            .args(["--lease-duration-ms", "300000"]),
    );
    let sched = wait_for_addr_file(&sched_addr_file).to_string();

    let api_addr_file = dir.0.join("api.addr");
    let _api = spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--scheduler",
                &sched,
                "--state-dir",
            ])
            .arg(dir.0.join("api"))
            .arg("--addr-file")
            .arg(&api_addr_file)
            .arg("--blob-dir")
            .arg(&blobs)
            .arg("--image-alias")
            .arg(format!("spin={image_hex}")),
    );
    let api = wait_for_addr_file(&api_addr_file);

    let _worker = spawn(
        Command::new(bin_dir.join("rvisor-worker"))
            .args([
                "--control-plane",
                &sched,
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
            ])
            .arg(&blobs)
            .arg("--journal-dir")
            .arg(dir.0.join("journal"))
            .arg("--warden-bin")
            .arg(bin_dir.join("rvisor-warden")),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !http(api, "GET", "/v1/workers", "").1.contains("worker_id") {
        assert!(Instant::now() < deadline, "no worker joined in 30 s");
        thread::sleep(Duration::from_millis(50));
    }

    let (status, body) = http(
        api,
        "POST",
        "/v1/sandboxes",
        r#"{"image":"spin","argv":["spinloop"],"tty":true,"wait_ready":true,"wait_timeout_ms":20000}"#,
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(field(&body, "state"), Some("running"), "{body}");
    let job = field(&body, "job_id").unwrap().to_owned();
    let spec = LocalDirStore::open(&blobs)
        .unwrap()
        .get_cold_boot_spec(&rvisor_blob::BlobId::new(
            rvisor_blob::BlobTag::new(
                rvisor_blob::HashAlgorithm::Sha256Leaf,
                rvisor_blob::BlobClass::Index,
            ),
            {
                let hex = field(&body, "spec_digest").expect("spec_digest");
                std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            },
        ))
        .unwrap();
    assert_eq!(spec.image, image);
    assert!(spec.tty);

    let (status, body) = http(api, "POST", &format!("/v1/sandboxes/{job}/terminate"), "{}");
    assert_eq!(status, 200, "{body}");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (_, body) = http(api, "GET", &format!("/v1/sandboxes/{job}"), "");
        if body.contains("\"exit_count\":1") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no exit recorded in 20 s: {body}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}
