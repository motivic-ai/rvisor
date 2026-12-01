#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Live PTY & `--tty` snapshot/restore tests (`Resume` and `Clone`) driven
//! through the real `rvisor-warden` binary and `RunningSandbox`.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_kernel_abi::signal::SIGUSR1;
use rvisor_kernel_fs::VfsSnapshot;
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{
    Attempt, BlobId, ExitReason, ExitRecord, FrameHeader, JobId, PlacementEpoch, SnapshotMode,
    SnapshotParts, SpawnMode, WardenControlMessage, WardenSnapshot, WardenStartColdBoot,
    WardenStartFromManifest, WardenTerminate,
};
use rvisor_warden::error::WardenError;
use rvisor_warden::fs_mount::{ConsoleFdSnapshot, ConsoleTtyState, SandboxFsConfig};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden::tty::TtySize;
use rvisor_warden_snapshot::{RestoreOptions, SnapshotError, SnapshotManifest};

const WAIT: Duration = Duration::from_secs(30);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let dir = TempDir::new("rvisor-pty-snap-guest-build");
        let out = dir.0.join("pty_snapshot_guest");
        let err_path = dir.0.join("rustc.stderr");
        let src =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/guests/pty_snapshot_guest.rs");
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        };
        let mut child = ChildGuard(
            Command::new("rustc")
                .args(["--edition=2024", "--target", target])
                .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
                .args(["-C", "relocation-model=static", "-O", "-o"])
                .arg(&out)
                .arg(&src)
                .stdin(Stdio::null())
                .stderr(fs::File::create(&err_path).expect("create rustc stderr"))
                .spawn()
                .expect("spawn rustc for pty_snapshot_guest"),
        );
        let deadline = Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(st) = child.0.try_wait().expect("try_wait rustc") {
                break st;
            }
            assert!(Instant::now() < deadline, "rustc timed out");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            status.success(),
            "rustc failed: {}",
            fs::read_to_string(&err_path).unwrap_or_default()
        );
        fs::read(&out).expect("read compiled pty_snapshot_guest")
    })
}

fn put_guest_spec(blob_dir: &Path, subcmd: &str, tty: bool) -> BlobId {
    let store = LocalDirStore::open(blob_dir).expect("open blob dir");
    let (image, _) = store.put_data(guest_elf()).expect("store guest ELF");
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["pty_snapshot_guest".into(), subcmd.into()],
            env: vec![],
            tty,
            options: Default::default(),
        })
        .expect("store cold boot spec");
    spec
}

struct Warden {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    conn: UnixStream,
    stdout: PathBuf,
    stderr: PathBuf,
}

impl Warden {
    fn spawn(dir: &Path, name: &str, blob_dir: &Path) -> Self {
        let sock = dir.join(format!("{name}.sock"));
        let stdout = dir.join(format!("{name}.out"));
        let stderr = dir.join(format!("{name}.err"));
        let mut child = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&sock)
            .arg("--blob-dir")
            .arg(blob_dir)
            .arg("--exit-journal")
            .arg(dir.join(format!("{name}.exit")))
            .stdin(Stdio::piped())
            .stdout(fs::File::create(&stdout).expect("create warden stdout"))
            .stderr(fs::File::create(&stderr).expect("create warden stderr"))
            .spawn()
            .expect("spawn rvisor-warden");
        let stdin = child.stdin.take();
        let mut child = Some(child);
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(e) => {
                    if let Some(mut c) = child.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    panic!(
                        "warden {name} never bound its socket: {e}; stderr={}",
                        fs::read_to_string(&stderr).unwrap_or_default()
                    );
                }
            }
        };
        conn.set_read_timeout(Some(WAIT)).unwrap();
        Self {
            child,
            stdin,
            conn,
            stdout,
            stderr,
        }
    }

    fn write_stdin(&mut self, data: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(data).expect("write warden stdin");
        stdin.flush().expect("flush warden stdin");
    }

    fn stdout_bytes(&self) -> Vec<u8> {
        fs::read(&self.stdout).unwrap_or_default()
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout_bytes()).into_owned()
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn wait_stdout_contains(&self, needle: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let out = self.stdout_text();
            if out.contains(needle) {
                return out;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} in stdout={out:?} stderr={:?}",
                self.stderr_text()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn send(&mut self, msg: &WardenControlMessage, corr: u64) {
        let frame = match msg {
            WardenControlMessage::ConsoleResize { .. } => msg
                .encode_frame_with_version(rvisor_protocol::CONSOLE_PROTOCOL_VERSION, corr)
                .unwrap(),
            _ => msg.encode_frame(corr).unwrap(),
        };
        self.conn.write_all(&frame).expect("write warden frame");
    }

    fn try_recv(&mut self) -> Option<(u64, WardenControlMessage)> {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        match self.conn.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => return None,
            Err(e) => panic!("read warden header: {e}; stderr={}", self.stderr_text()),
        }
        let h = FrameHeader::decode(&hdr).expect("decode warden header");
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        self.conn
            .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .expect("read warden payload");
        let (h, msg) = WardenControlMessage::decode_frame(&frame).expect("decode warden frame");
        Some((h.correlation_id, msg))
    }

    fn recv(&mut self) -> (u64, WardenControlMessage) {
        self.try_recv().unwrap_or_else(|| {
            panic!(
                "warden closed control socket unexpectedly; stdout={:?} stderr={:?}",
                self.stdout_text(),
                self.stderr_text()
            )
        })
    }

    fn start_cold(&mut self, job_id: JobId, epoch: PlacementEpoch, spec_blob: BlobId) {
        self.send(
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch,
                spec_blob,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        assert_eq!(self.recv(), (1, WardenControlMessage::Ready));
    }

    fn start_from_manifest(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        manifest: BlobId,
        mode: SpawnMode,
    ) {
        self.send(
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id,
                worker_id: 1,
                attempt: Attempt(1),
                epoch,
                manifest,
                spec_blob: BlobId::ZERO,
                mode,
                lease_deadline_ms: 60_000,
            }),
            1,
        );
        assert_eq!(self.recv(), (1, WardenControlMessage::Ready));
    }

    fn snapshot(&mut self, epoch: PlacementEpoch, corr: u64) -> BlobId {
        self.send(
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch,
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            corr,
        );
        match self.recv() {
            (c, WardenControlMessage::SnapshotCommitted(done)) if c == corr => {
                assert_eq!(done.captured_parts, SnapshotParts::FS_AND_MEMORY);
                done.manifest
            }
            other => panic!(
                "expected SnapshotCommitted, got {other:?}; stderr={}",
                self.stderr_text()
            ),
        }
    }

    fn wait_exited(&mut self) -> ExitRecord {
        let rec = loop {
            match self.try_recv() {
                Some((_, WardenControlMessage::Exited(rec))) => break rec,
                Some(_) => {}
                None => panic!(
                    "warden closed without Exited; stdout={:?} stderr={:?}",
                    self.stdout_text(),
                    self.stderr_text()
                ),
            }
        };
        self.wait_child_exit();
        rec
    }

    fn kill_now(&mut self) {
        self.send(
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
            99,
        );
        let _ = self.try_recv();
        self.wait_child_exit();
    }

    fn wait_child_exit(&mut self) {
        drop(self.stdin.take());
        if let Some(mut c) = self.child.take() {
            let deadline = Instant::now() + WAIT;
            loop {
                if let Some(st) = c.try_wait().expect("try_wait warden") {
                    assert!(
                        st.success(),
                        "warden exited non-zero: {st}; stdout={:?} stderr={:?}",
                        self.stdout_text(),
                        self.stderr_text()
                    );
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = c.kill();
                    let _ = c.wait();
                    panic!("warden did not exit in time; stderr={}", self.stderr_text());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

impl Drop for Warden {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut c) = self.child.take() {
            if matches!(c.try_wait(), Ok(None)) {
                let _ = c.kill();
            }
            let _ = c.wait();
        }
    }
}

fn run_read_line_scenario(mode: SpawnMode) {
    let tmp = TempDir::new("rvisor-pty-snap-readline");
    let blob_dir = tmp.0.join("blobs");
    let spec = put_guest_spec(&blob_dir, "read_line", true);
    let job1 = JobId::new(11, 1);
    let e1 = PlacementEpoch(1);

    let mut w1 = Warden::spawn(&tmp.0, "orig", &blob_dir);
    w1.start_cold(job1, e1, spec);
    w1.wait_stdout_contains("READY");

    // Type half a line and wait until the pty echoes it back (so master_read_buf
    // is already drained and `canon_line` holds "half ").
    w1.write_stdin(b"half ");
    w1.wait_stdout_contains("half ");

    let manifest = w1.snapshot(e1, 2);
    w1.kill_now();

    let (job2, e2) = match mode {
        SpawnMode::Resume => (job1, PlacementEpoch(2)),
        SpawnMode::Clone => (JobId::new(11, 2), PlacementEpoch(1)),
    };
    let mut w2 = Warden::spawn(&tmp.0, "restored", &blob_dir);
    w2.start_from_manifest(job2, e2, manifest, mode);
    w2.write_stdin(b"line\n");

    let rec = w2.wait_exited();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));

    let out2 = w2.stdout_text();
    assert!(
        out2.contains("GOT:half line"),
        "restored guest did not receive complete line ({mode:?}): out2={out2:?}"
    );
    let before_got = out2.split("GOT:").next().unwrap_or("");
    assert!(
        !before_got.contains("half"),
        "echo of pre-snapshot prefix was duplicated ({mode:?}): out2={out2:?}"
    );
    assert!(
        before_got.contains("line"),
        "post-restore suffix echo missing ({mode:?}): out2={out2:?}"
    );
}

#[test]
fn live_pty_tty_canonical_half_line_resume() {
    run_read_line_scenario(SpawnMode::Resume);
}

#[test]
fn live_pty_tty_canonical_half_line_clone() {
    run_read_line_scenario(SpawnMode::Clone);
}

fn run_raw_winsize_scenario(mode: SpawnMode) {
    let tmp = TempDir::new("rvisor-pty-snap-rawws");
    let blob_dir = tmp.0.join("blobs");
    let spec = put_guest_spec(&blob_dir, "raw_winsize", true);
    let job1 = JobId::new(12, 1);
    let e1 = PlacementEpoch(1);

    let mut w1 = Warden::spawn(&tmp.0, "orig", &blob_dir);
    w1.start_cold(job1, e1, spec);
    w1.wait_stdout_contains("READY");

    let manifest = w1.snapshot(e1, 2);
    w1.kill_now();

    let (job2, e2) = match mode {
        SpawnMode::Resume => (job1, PlacementEpoch(2)),
        SpawnMode::Clone => (JobId::new(12, 2), PlacementEpoch(1)),
    };
    let mut w2 = Warden::spawn(&tmp.0, "restored", &blob_dir);
    w2.start_from_manifest(job2, e2, manifest, mode);

    // Send single raw byte (no newline) to prove raw mode (ICANON cleared) survived.
    w2.write_stdin(b"c");
    let check_out = w2.wait_stdout_contains("CHECK:");
    assert!(
        check_out.contains("vmin=1:ws=37x111:winch=0"),
        "raw mode or winsize not preserved ({mode:?}): out={check_out:?}"
    );
    // Verify ICANON(0x2) | ECHO(0x8) | ISIG(0x1) are all cleared in lflag.
    let lflag_hex = check_out
        .split("lflag=")
        .nth(1)
        .and_then(|s| s.split(':').next())
        .expect("lflag field");
    let lflag = u32::from_str_radix(lflag_hex, 16).expect("parse lflag hex");
    assert_eq!(lflag & 0x0b, 0, "expected raw lflag, got {lflag:#x}");

    // Resize after restore and verify SIGWINCH delivery + new TIOCGWINSZ.
    w2.send(
        &WardenControlMessage::ConsoleResize {
            rows: 50,
            cols: 140,
        },
        3,
    );
    let after_out = w2.wait_stdout_contains("AFTER_RESIZE:");
    assert!(
        after_out.contains("AFTER_RESIZE:ws=50x140:winch=1"),
        "post-restore resize/SIGWINCH failed ({mode:?}): out={after_out:?}"
    );

    let rec = w2.wait_exited();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
}

#[test]
fn live_pty_raw_mode_winsize_and_resize_sigwinch_resume() {
    run_raw_winsize_scenario(SpawnMode::Resume);
}

#[test]
fn live_pty_raw_mode_winsize_and_resize_sigwinch_clone() {
    run_raw_winsize_scenario(SpawnMode::Clone);
}

fn run_ctrl_c_scenario(mode: SpawnMode) {
    let tmp = TempDir::new("rvisor-pty-snap-ctrlc");
    let blob_dir = tmp.0.join("blobs");
    let spec = put_guest_spec(&blob_dir, "ctrl_c", true);
    let job1 = JobId::new(13, 1);
    let e1 = PlacementEpoch(1);

    let mut w1 = Warden::spawn(&tmp.0, "orig", &blob_dir);
    w1.start_cold(job1, e1, spec);
    let ready_out = w1.wait_stdout_contains("READY:");
    let child_pid: u32 = ready_out
        .split("READY:")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("child pid")
        .parse()
        .expect("parse child pid");

    let manifest = w1.snapshot(e1, 2);
    w1.kill_now();

    let (job2, e2) = match mode {
        SpawnMode::Resume => (job1, PlacementEpoch(2)),
        SpawnMode::Clone => (JobId::new(13, 2), PlacementEpoch(1)),
    };
    let mut w2 = Warden::spawn(&tmp.0, "restored", &blob_dir);
    w2.start_from_manifest(job2, e2, manifest, mode);

    // Type ^C; it must reach the foreground child process group (not clobbered by init).
    w2.write_stdin(b"\x03");
    let expected = format!("CHILD_SIGINT:{child_pid}");
    let out2 = w2.wait_stdout_contains(&expected);
    assert!(out2.contains(&expected), "out2={out2:?}");

    let rec = w2.wait_exited();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
}

#[test]
fn live_pty_ctrl_c_reaches_foreground_pgrp_resume() {
    run_ctrl_c_scenario(SpawnMode::Resume);
}

#[test]
fn live_pty_ctrl_c_reaches_foreground_pgrp_clone() {
    run_ctrl_c_scenario(SpawnMode::Clone);
}

fn run_guest_pty_pair_scenario(mode: SpawnMode) {
    let tmp = TempDir::new("rvisor-pty-snap-pair");
    let blob_dir = tmp.0.join("blobs");
    let spec = put_guest_spec(&blob_dir, "guest_pty_pair", false);
    let job1 = JobId::new(14, 1);
    let e1 = PlacementEpoch(1);

    let mut w1 = Warden::spawn(&tmp.0, "orig", &blob_dir);
    w1.start_cold(job1, e1, spec);
    let ready_out = w1.wait_stdout_contains("READY:1");
    assert!(ready_out.contains("READY:1"), "ready_out={ready_out:?}");

    let manifest = w1.snapshot(e1, 2);
    w1.kill_now();

    let (job2, e2) = match mode {
        SpawnMode::Resume => (job1, PlacementEpoch(2)),
        SpawnMode::Clone => (JobId::new(14, 2), PlacementEpoch(1)),
    };
    let mut w2 = Warden::spawn(&tmp.0, "restored", &blob_dir);
    w2.start_from_manifest(job2, e2, manifest, mode);

    w2.write_stdin(b"g");
    let out2 = w2.wait_stdout_contains("PTY_OK:1");
    assert!(out2.contains("PTY_OK:1"), "out2={out2:?}");

    let rec = w2.wait_exited();
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
}

#[test]
fn live_pty_guest_owned_pair_buffered_both_directions_resume() {
    run_guest_pty_pair_scenario(SpawnMode::Resume);
}

#[test]
fn live_pty_guest_owned_pair_buffered_both_directions_clone() {
    run_guest_pty_pair_scenario(SpawnMode::Clone);
}

struct ConsoleSinkGuard {
    buf: Arc<Mutex<Vec<u8>>>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ConsoleSinkGuard {
    fn capture() -> Self {
        static SINK_LOCK: Mutex<()> = Mutex::new(());
        let lock = SINK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink_buf = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |bytes| {
            sink_buf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(bytes);
        })));
        Self { buf, _lock: lock }
    }

    fn text(&self) -> String {
        let bytes = self.buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn clear(&self) {
        self.buf.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

impl Drop for ConsoleSinkGuard {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn rewrite_manifest(
    store: &Arc<dyn BlobStore>,
    manifest_id: &BlobId,
    mutate: impl FnOnce(&Arc<dyn BlobStore>, &mut SnapshotManifest),
) -> BlobId {
    let mut manifest = SnapshotManifest::load(store.as_ref(), manifest_id).expect("load manifest");
    mutate(store, &mut manifest);
    manifest
        .commit(store.as_ref())
        .expect("commit mutated manifest")
        .0
}

#[test]
fn live_pty_restore_follows_manifest_when_request_tty_disagrees() {
    let tmp = TempDir::new("rvisor-pty-snap-manifest-wins");
    let blob_dir = tmp.0.join("blobs");
    let e1 = PlacementEpoch(1);

    // 1. Capture a real `Live` `--tty` manifest using guest readiness (`READY_TTY`), no sleeps.
    let spec_tty = put_guest_spec(&blob_dir, "disagree_tty", true);
    let mut w_tty = Warden::spawn(&tmp.0, "orig_tty", &blob_dir);
    w_tty.start_cold(JobId::new(15, 1), e1, spec_tty);
    w_tty.wait_stdout_contains("READY_TTY");
    let manifest_live = w_tty.snapshot(e1, 2);
    w_tty.kill_now();

    // 2. Capture a real `None` (non-tty) manifest using guest readiness (`READY_PLAIN`), no sleeps.
    let spec_plain = put_guest_spec(&blob_dir, "disagree_plain", false);
    let mut w_plain = Warden::spawn(&tmp.0, "orig_plain", &blob_dir);
    w_plain.start_cold(JobId::new(15, 2), e1, spec_plain);
    w_plain.wait_stdout_contains("READY_PLAIN");
    let manifest_plain = w_plain.snapshot(e1, 2);
    w_plain.kill_now();

    // 3. Capture a `--tty` manifest for the `Closed` hung-up slave check (`READY_CLOSED`), no sleeps.
    let spec_closed = put_guest_spec(&blob_dir, "disagree_closed", true);
    let mut w_closed = Warden::spawn(&tmp.0, "orig_closed", &blob_dir);
    w_closed.start_cold(JobId::new(15, 3), e1, spec_closed);
    w_closed.wait_stdout_contains("READY_CLOSED");
    let manifest_closed_base = w_closed.snapshot(e1, 2);
    w_closed.kill_now();

    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("open store"));

    // Convert `manifest_closed_base` into a valid `ConsoleTtyState::Closed` manifest whose
    // console PTY master was already hung up while the guest still holds slave fds 0/1/2.
    let manifest_closed_hungup = rewrite_manifest(&store, &manifest_closed_base, |st, m| {
        let rvfs_ref = m
            .fs_roots
            .iter_mut()
            .find(|r| r.fs_kind == "vfs_rvfs0001")
            .expect("RVFS0001 entry");
        let mut vfs = VfsSnapshot::decode(&st.get_verified(&rvfs_ref.root_blob).unwrap()).unwrap();
        assert_eq!(vfs.ptys.len(), 1);
        vfs.ptys[0].master_open = false;
        vfs.ptys[0].hung_up = true;
        vfs.ptys[0].pts_unpublished = true;
        rvfs_ref.root_blob = st.put_data(&vfs.encode()).unwrap().0;

        let cfds_ref = m
            .fs_roots
            .iter_mut()
            .find(|r| r.fs_kind == "console_fds_v2")
            .expect("console_fds_v2 entry");
        let mut cfds =
            ConsoleFdSnapshot::decode(&st.get_verified(&cfds_ref.root_blob).unwrap()).unwrap();
        assert!(matches!(cfds.console_tty, ConsoleTtyState::Live(_)));
        cfds.console_tty = ConsoleTtyState::Closed;
        cfds_ref.root_blob = st.put_data(&cfds.encode()).unwrap().0;
    });

    // Also build a zero-PTY `ConsoleTtyState::Closed` manifest (console PTY already destroyed).
    let manifest_closed_destroyed = rewrite_manifest(&store, &manifest_plain, |st, m| {
        let cfds_ref = m
            .fs_roots
            .iter_mut()
            .find(|r| r.fs_kind == "console_fds_v2")
            .expect("console_fds_v2 entry");
        let mut cfds =
            ConsoleFdSnapshot::decode(&st.get_verified(&cfds_ref.root_blob).unwrap()).unwrap();
        cfds.console_tty = ConsoleTtyState::Closed;
        cfds_ref.root_blob = st.put_data(&cfds.encode()).unwrap().0;
    });

    let sink = ConsoleSinkGuard::capture();

    // Case A: `Live` manifest restored with `tty: None` (both Resume and Clone) must have a
    // terminal and deliver guest output through the restored PTY.
    for (label, opts) in [
        ("live/resume", RestoreOptions::resume(1)),
        (
            "live/clone",
            RestoreOptions::clone_sandbox(1, JobId::new(15, 10), None),
        ),
    ] {
        sink.clear();
        let (mut sb, _) = RunningSandbox::restore_on_backend_with_fs(
            PlatformBackend::Auto,
            &store,
            &manifest_live,
            opts,
            SandboxFsConfig {
                tty: None,
                ..SandboxFsConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("{label}: restore failed: {e}"));
        assert!(sb.has_tty(), "{label}: must keep terminal from manifest");
        sb.send_signal(SIGUSR1).expect("send SIGUSR1");
        let comp = sb
            .recv_completion_timeout(WAIT)
            .unwrap_or_else(|| panic!("{label}: guest timed out"));
        sb.finish_after_completion();
        assert!(
            matches!(
                comp.result,
                Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
            ),
            "{label}: unexpected exit {comp:?}"
        );
        let out = sink.text();
        assert!(
            out.contains("POST_TTY:ws=24x80"),
            "{label}: missing post-restore TTY output, got {out:?}"
        );
    }

    // Case B: `None` manifest restored with `tty: Some(...)` (both Resume and Clone) must NOT
    // have a terminal and must still write through its restored non-tty console.
    for (label, opts) in [
        ("none/resume", RestoreOptions::resume(1)),
        (
            "none/clone",
            RestoreOptions::clone_sandbox(1, JobId::new(15, 20), None),
        ),
    ] {
        sink.clear();
        let (mut sb, _) = RunningSandbox::restore_on_backend_with_fs(
            PlatformBackend::Auto,
            &store,
            &manifest_plain,
            opts,
            SandboxFsConfig {
                tty: Some(TtySize::default()),
                ..SandboxFsConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("{label}: restore failed: {e}"));
        assert!(
            !sb.has_tty(),
            "{label}: must follow manifest (no terminal) despite tty=Some request"
        );
        sb.send_signal(SIGUSR1).expect("send SIGUSR1");
        let comp = sb
            .recv_completion_timeout(WAIT)
            .unwrap_or_else(|| panic!("{label}: guest timed out"));
        sb.finish_after_completion();
        assert!(
            matches!(
                comp.result,
                Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
            ),
            "{label}: unexpected exit {comp:?}"
        );
        let out = sink.text();
        assert!(
            out.contains("POST_PLAIN:ok"),
            "{label}: missing post-restore console output, got {out:?}"
        );
    }

    // Case C: `Closed` manifest (hung-up PTY slave still open) restored with `tty: None`
    // (both Resume and Clone) keeps `has_tty() == true` and guest observes EOF on fd 0.
    for (label, opts) in [
        ("closed-hungup/resume", RestoreOptions::resume(1)),
        (
            "closed-hungup/clone",
            RestoreOptions::clone_sandbox(1, JobId::new(15, 30), None),
        ),
    ] {
        let (mut sb, _) = RunningSandbox::restore_on_backend_with_fs(
            PlatformBackend::Auto,
            &store,
            &manifest_closed_hungup,
            opts,
            SandboxFsConfig {
                tty: None,
                ..SandboxFsConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("{label}: restore failed: {e}"));
        assert!(
            sb.has_tty(),
            "{label}: Closed manifest must keep has_tty() == true despite tty=None request"
        );
        sb.send_signal(SIGUSR1).expect("send SIGUSR1");
        let comp = sb
            .recv_completion_timeout(WAIT)
            .unwrap_or_else(|| panic!("{label}: guest timed out"));
        sb.finish_after_completion();
        assert!(
            matches!(
                comp.result,
                Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
            ),
            "{label}: unexpected exit {comp:?}"
        );
    }

    // Case D: `Closed` manifest (console PTY already destroyed) restored with `tty: None`
    // (both Resume and Clone) keeps `has_tty() == true`.
    for (label, opts) in [
        ("closed-destroyed/resume", RestoreOptions::resume(1)),
        (
            "closed-destroyed/clone",
            RestoreOptions::clone_sandbox(1, JobId::new(15, 40), None),
        ),
    ] {
        sink.clear();
        let (mut sb, _) = RunningSandbox::restore_on_backend_with_fs(
            PlatformBackend::Auto,
            &store,
            &manifest_closed_destroyed,
            opts,
            SandboxFsConfig {
                tty: None,
                ..SandboxFsConfig::default()
            },
        )
        .unwrap_or_else(|e| panic!("{label}: restore failed: {e}"));
        assert!(
            sb.has_tty(),
            "{label}: Closed manifest must keep has_tty() == true despite tty=None request"
        );
        sb.send_signal(SIGUSR1).expect("send SIGUSR1");
        let comp = sb
            .recv_completion_timeout(WAIT)
            .unwrap_or_else(|| panic!("{label}: guest timed out"));
        sb.finish_after_completion();
        assert!(
            matches!(
                comp.result,
                Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
            ),
            "{label}: unexpected exit {comp:?}"
        );
        let out = sink.text();
        assert!(
            out.contains("POST_PLAIN:ok"),
            "{label}: missing post-restore output, got {out:?}"
        );
    }
}

#[test]
fn live_pty_rejects_console_tty_manifest_without_rvfs() {
    let tmp = TempDir::new("rvisor-pty-snap-no-rvfs");
    let blob_dir = tmp.0.join("blobs");
    let e1 = PlacementEpoch(1);

    let spec = put_guest_spec(&blob_dir, "disagree_tty", true);
    let mut w = Warden::spawn(&tmp.0, "orig", &blob_dir);
    w.start_cold(JobId::new(16, 1), e1, spec);
    w.wait_stdout_contains("READY_TTY");
    let manifest_id = w.snapshot(e1, 2);
    w.kill_now();

    let store: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("open store"));

    // Strip RVFS0001 while keeping console_fds_v2 with ConsoleTtyState::Live(_).
    let live_no_rvfs = rewrite_manifest(&store, &manifest_id, |_, m| {
        m.fs_roots.retain(|r| r.fs_kind != "vfs_rvfs0001");
    });
    let err_live = RunningSandbox::restore_on_backend_with_fs(
        PlatformBackend::Auto,
        &store,
        &live_no_rvfs,
        RestoreOptions::resume(1),
        SandboxFsConfig::default(),
    )
    .err()
    .expect("Live console_fds_v2 without RVFS0001 must fail closed");
    assert!(
        matches!(
            err_live,
            WardenError::Snapshot(SnapshotError::InvalidManifest(_))
        ),
        "expected InvalidManifest for Live without RVFS0001, got {err_live:?}"
    );

    // Strip RVFS0001 while keeping console_fds_v2 with ConsoleTtyState::Closed.
    let closed_no_rvfs = rewrite_manifest(&store, &manifest_id, |st, m| {
        m.fs_roots.retain(|r| r.fs_kind != "vfs_rvfs0001");
        let cfds_ref = m
            .fs_roots
            .iter_mut()
            .find(|r| r.fs_kind == "console_fds_v2")
            .expect("console_fds_v2 entry");
        let mut cfds =
            ConsoleFdSnapshot::decode(&st.get_verified(&cfds_ref.root_blob).unwrap()).unwrap();
        cfds.console_tty = ConsoleTtyState::Closed;
        cfds_ref.root_blob = st.put_data(&cfds.encode()).unwrap().0;
    });
    let err_closed = RunningSandbox::restore_on_backend_with_fs(
        PlatformBackend::Auto,
        &store,
        &closed_no_rvfs,
        RestoreOptions::resume(1),
        SandboxFsConfig::default(),
    )
    .err()
    .expect("Closed console_fds_v2 without RVFS0001 must fail closed");
    assert!(
        matches!(
            err_closed,
            WardenError::Snapshot(SnapshotError::InvalidManifest(_))
        ),
        "expected InvalidManifest for Closed without RVFS0001, got {err_closed:?}"
    );
}

#[test]
fn live_pty_direct_run_tty_snapshot_roundtrip() {
    let tmp = TempDir::new("rvisor-pty-cli-roundtrip");
    let elf_path = tmp.0.join("guest");
    let blob_dir = tmp.0.join("blobs");
    let out_path = tmp.0.join("stdout");
    let err_path = tmp.0.join("stderr");
    fs::write(&elf_path, guest_elf()).expect("write guest");
    let mut perms = fs::metadata(&elf_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&elf_path, perms).unwrap();

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--tty")
            .arg("--tty-size")
            .arg("30x100")
            .arg("--run")
            .arg(&elf_path)
            .arg("--snapshot-roundtrip")
            .arg(&blob_dir)
            .arg("--")
            .arg("roundtrip_ready")
            .stdin(Stdio::piped())
            .stdout(fs::File::create(&out_path).expect("create stdout"))
            .stderr(fs::File::create(&err_path).expect("create stderr"))
            .spawn()
            .expect("spawn rvisor-warden --tty --snapshot-roundtrip"),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(st) = child.0.try_wait().expect("try_wait") {
            break st;
        }
        assert!(
            Instant::now() < deadline,
            "--tty --snapshot-roundtrip timed out"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let stdout = fs::read_to_string(&out_path).unwrap_or_default();
    let stderr = fs::read_to_string(&err_path).unwrap_or_default();
    assert!(
        status.success(),
        "--tty --snapshot-roundtrip failed: status={status} stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stdout.contains("snapshot_ms=") && stdout.contains("restore_ms="),
        "unexpected stdout={stdout:?}"
    );
}
