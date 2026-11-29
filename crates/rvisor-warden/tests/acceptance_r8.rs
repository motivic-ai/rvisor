#![forbid(unsafe_code)]

//! Black-box acceptance tests for Package R8 (`rvisor-warden` binary).
//!
//! Launches the `rvisor-warden` binary with fresh temporary directories and
//! speaks `rvisor_protocol::WardenControlMessage` over its listening Unix socket.
//! Do not weaken these tests; remove `#[ignore]` once passing.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm,
    PlacementEpoch, SandboxId, WardenControlMessage, WardenStartColdBoot, WardenTerminate,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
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
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        Self(Some(child))
    }

    fn wait_timeout(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(child) = self.0.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                let _ = self.0.take();
                return Some(status);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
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

fn fixtures_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("RVISOR_FIXTURES_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("target")
        .join("fixtures")
        .join("aarch64-linux-musl")
}

fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!(
                "rvisor-warden did not bind control socket {} within {:?}: {e}",
                sock.display(),
                timeout
            ),
        }
    }
}

fn read_warden_frame(stream: &mut UnixStream) -> WardenControlMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read frame payload");
    full.extend_from_slice(&payload);
    let (_, msg) = WardenControlMessage::decode_frame(&full).expect("decode warden frame");
    msg
}

fn run_fixture_cold_boot_and_sigterm(fixture_name: &str) {
    let fixture_path = fixtures_dir().join(fixture_name);
    assert!(
        fixture_path.is_file(),
        "missing gate fixture {} — run `cargo xtask fixtures`",
        fixture_path.display()
    );

    let tmp = TempDir::new("rvisor-r8");
    let sock_path = tmp.0.join("warden.sock");
    let blob_dir = tmp.0.join("blobs");
    let journal_path = tmp.0.join("exit.journal");
    fs::create_dir_all(&blob_dir).unwrap();

    // Note: Once B0 lands, R8 populates the blob directory with the image blob
    // and Spec index blob using rvisor-blob's directory format.
    let mut warden = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&sock_path)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--exit-journal")
            .arg(&journal_path),
    );

    let mut conn = connect_with_retry(&sock_path, Duration::from_secs(2));
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        sandbox_id: SandboxId::new(1, 1),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x11; 32],
        ),
        image_blob: BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
            [0x22; 32],
        ),
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start.encode_frame(1).unwrap())
        .expect("send StartColdBoot");

    assert_eq!(read_warden_frame(&mut conn), WardenControlMessage::Ready);

    let term = WardenControlMessage::Terminate(WardenTerminate { grace_ms: 5_000 });
    conn.write_all(&term.encode_frame(2).unwrap())
        .expect("send Terminate");

    let exited = read_warden_frame(&mut conn);
    match exited {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0);
        }
        other => panic!("expected WardenControlMessage::Exited(0), got {other:?}"),
    }

    let status = warden
        .wait_timeout(Duration::from_secs(5))
        .expect("warden should exit cleanly after guest terminates");
    assert!(status.success(), "warden exited with {status}");

    let journal_bytes = fs::read(&journal_path).expect("exit journal written");
    let rec = ExitRecord::decode(&journal_bytes).expect("decode ExitRecord from exit journal");
    assert_eq!(rec.reason, ExitReason::Exited);
    assert_eq!(rec.exit_code, 0);
}

#[test]
#[ignore = "acceptance: G1 R8"]
fn r8_cold_boot_spinloop_sigterm_exits_zero_and_journals() {
    run_fixture_cold_boot_and_sigterm("spinloop");
}

#[test]
#[ignore = "acceptance: G1 R8"]
fn r8_cold_boot_raw_sigaction_trampoline_exits_zero() {
    run_fixture_cold_boot_and_sigterm("spinloop-raw-sigaction");
}
