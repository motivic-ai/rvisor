#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end tests for `RuntimeControlMessage::GuestReady` driven by `/run/rvisor/ready`.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_kernel_abi::signal::{SIGKILL, SIGUSR1};
use rvisor_protocol::{
    Attempt, BlobId, ExitReason, FrameHeader, JobId, PROTOCOL_VERSION, PlacementEpoch,
    RuntimeControlMessage, RuntimeSnapshot, RuntimeStartColdBoot, RuntimeStartFromManifest,
    RuntimeStatus, RuntimeTerminate, SnapshotMode, SnapshotParts, SpawnMode,
};
use rvisor_warden::cli::ControlSocketArgs;
use rvisor_warden::control::run_control_socket_with_fs_launcher;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};
use rvisor_warden_control::{ExitJournal, WardenJobDir};

const WAIT: Duration = Duration::from_secs(30);

struct TempDir(tempfile::TempDir);

impl TempDir {
    fn new(label: &str) -> Self {
        Self(
            tempfile::Builder::new()
                .prefix(&format!("rvisor-guest-ready-{label}-"))
                .tempdir()
                .expect("create temp dir"),
        )
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        Self(Some(child))
    }

    fn take_stdin(&mut self) -> ChildStdin {
        self.0
            .as_mut()
            .expect("child present")
            .stdin
            .take()
            .expect("stdin piped")
    }

    fn take_stdout(&mut self) -> ChildStdout {
        self.0
            .as_mut()
            .expect("child present")
            .stdout
            .take()
            .expect("stdout piped")
    }

    fn wait_success(mut self) {
        let deadline = Instant::now() + WAIT;
        let child = self.0.as_mut().expect("child present");
        while child.try_wait().expect("try_wait").is_none() {
            assert!(Instant::now() < deadline, "rvisor-warden timed out");
            thread::sleep(Duration::from_millis(10));
        }
        let out = self
            .0
            .take()
            .expect("child present")
            .wait_with_output()
            .expect("wait_with_output");
        assert!(
            out.status.success(),
            "warden status={} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

/// Continuously drains guest stdout on a background thread so the pipe never fills,
/// while letting the test wait for arbitrary lines in order.
struct StdoutWatcher {
    rx: mpsc::Receiver<String>,
    handle: Option<thread::JoinHandle<()>>,
}

impl StdoutWatcher {
    fn spawn(stdout: ChildStdout) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let _ = tx.send(line.trim().to_owned());
                line.clear();
            }
        });
        Self {
            rx,
            handle: Some(handle),
        }
    }

    fn wait_line(&self, want: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for guest stdout line {want:?}"
            );
            match self.rx.recv_timeout(rem) {
                Ok(line) if line == want => return,
                Ok(_) => continue,
                Err(_) => panic!("guest stdout closed or timed out before line {want:?}"),
            }
        }
    }
}

impl Drop for StdoutWatcher {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let dir = TempDir::new("guest-build");
        let out = dir.path().join("ready_guest");
        let err_path = dir.path().join("rustc.stderr");
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/guests/ready_guest.rs");
        let target = if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        };
        let mut child = ChildGuard(Some(
            Command::new("rustc")
                .args(["--edition=2024", "--target", target])
                .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
                .args(["-C", "relocation-model=static", "-O", "-o"])
                .arg(&out)
                .arg(&src)
                .stdin(Stdio::null())
                .stderr(fs::File::create(&err_path).expect("create rustc stderr"))
                .spawn()
                .expect("spawn rustc for ready_guest"),
        ));
        let deadline = Instant::now() + Duration::from_secs(120);
        let status = loop {
            if let Some(st) = child
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait rustc")
            {
                let _ = child.0.take();
                break st;
            }
            assert!(Instant::now() < deadline, "rustc timed out");
            thread::sleep(Duration::from_millis(20));
        };
        assert!(
            status.success(),
            "rustc ready_guest failed: {}\n{}",
            status,
            fs::read_to_string(&err_path).unwrap_or_default()
        );
        fs::read(&out).expect("read compiled ready_guest")
    })
}

fn put_spec(store: &LocalDirStore, image: BlobId, args: &[&str]) -> BlobId {
    let mut argv = vec!["/ready_guest".to_owned()];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv,
            env: vec![],
            tty: false,
            options: ColdBootOptions::default(),
        })
        .expect("put cold boot spec")
        .0
}

fn spawn_job_warden(job_dir: &Path, blob_dir: &Path) -> ChildGuard {
    ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(job_dir)
            .arg("--blob-dir")
            .arg(blob_dir),
    )
}

fn connect_with_retry(sock: &Path) -> UnixStream {
    let deadline = Instant::now() + WAIT;
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => {
                s.set_read_timeout(Some(WAIT)).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("connect {} timed out: {e}", sock.display()),
        }
    }
}

fn send_frame(stream: &mut UnixStream, corr_id: u64, msg: &RuntimeControlMessage) {
    let frame = msg.encode_frame(corr_id).expect("encode warden frame");
    stream.write_all(&frame).expect("write warden frame");
}

fn try_read_frame(stream: &mut UnixStream) -> Option<(u64, RuntimeControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read = 0usize;
    while read < hdr_buf.len() {
        match stream.read(&mut hdr_buf[read..]) {
            Ok(0) if read == 0 => return None,
            Ok(0) => panic!("truncated frame header after {read} bytes"),
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => panic!("read frame header failed: {e}"),
        }
    }
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
    }
    let (h, msg) = RuntimeControlMessage::decode_frame(&full).expect("decode warden frame");
    Some((h.correlation_id, msg))
}

fn read_frame(stream: &mut UnixStream) -> (u64, RuntimeControlMessage) {
    try_read_frame(stream).expect("expected frame, got EOF")
}

fn start_cold(seq: u64, spec_blob: BlobId) -> RuntimeControlMessage {
    RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
        job_id: JobId::new(1, seq),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 30_000,
    })
}

fn start_manifest(
    job_id: JobId,
    attempt: u32,
    epoch: u64,
    manifest: BlobId,
    mode: SpawnMode,
) -> RuntimeControlMessage {
    RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
        job_id,
        worker_id: 1,
        attempt: Attempt(attempt),
        epoch: PlacementEpoch(epoch),
        manifest,
        spec_blob: BlobId::ZERO,
        mode,
        lease_deadline_ms: 30_000,
    })
}

#[test]
fn guest_ready_sent_once_only_after_guest_writes_node() {
    let tmp = TempDir::new("basic");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["wait-then-ready"]);

    let job_dir = tmp.path().join("job");
    let layout = WardenJobDir::new(&job_dir);
    let mut warden = spawn_job_warden(&job_dir, &blob_dir);
    let mut stdin = warden.take_stdin();
    let stdout = StdoutWatcher::spawn(warden.take_stdout());

    let mut conn = connect_with_retry(&layout.control_socket_path());
    send_frame(&mut conn, 1, &start_cold(101, spec_blob));
    assert_eq!(read_frame(&mut conn), (1, RuntimeControlMessage::Ready));

    // Synchronize on guest stdout proving the guest is live and waiting before any write.
    stdout.wait_line("waiting");
    send_frame(&mut conn, 2, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut conn),
        (2, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // Release the guest; it writes `/run/rvisor/ready` twice and prints `wrote-ready`.
    stdin.write_all(b"go\n").expect("write release line");
    stdin.flush().expect("flush stdin");
    stdout.wait_line("wrote-ready");

    assert_eq!(
        read_frame(&mut conn),
        (0, RuntimeControlMessage::GuestReady)
    );

    // FIFO QueryStatus confirms the guest's second write produced no second GuestReady.
    send_frame(&mut conn, 3, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut conn),
        (3, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    drop(stdin);
    let (corr, msg) = read_frame(&mut conn);
    assert_eq!(corr, 0);
    let RuntimeControlMessage::Exited(rec) = msg else {
        panic!("expected Exited, got {msg:?}");
    };
    assert_eq!(rec.reason, ExitReason::Exited);
    assert_eq!(rec.exit_code, 0);
    assert_eq!(
        ExitJournal::read_file(layout.exit_journal_path()).expect("read exit journal"),
        rec
    );

    drop(conn);
    warden.wait_success();
    drop(stdout);
}

#[test]
fn early_exit_without_write_sends_ready_then_exited_no_guest_ready() {
    let tmp = TempDir::new("early-exit");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");

    let cases: [(&str, &[&str], ExitReason, i32); 2] = [
        ("zero", &["exit-zero"], ExitReason::Exited, 0),
        (
            "signal",
            &["exit-signal", "10"],
            ExitReason::Signaled,
            SIGUSR1,
        ),
    ];

    for (idx, (label, args, want_reason, want_code)) in cases.into_iter().enumerate() {
        let spec_blob = put_spec(&store, image, args);
        let job_dir = tmp.path().join(format!("job-{label}"));
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let stdout = StdoutWatcher::spawn(warden.take_stdout());

        let mut conn = connect_with_retry(&layout.control_socket_path());
        let corr = 10 + idx as u64;
        send_frame(&mut conn, corr, &start_cold(200 + idx as u64, spec_blob));

        assert_eq!(read_frame(&mut conn), (corr, RuntimeControlMessage::Ready));
        let (exit_corr, msg) = read_frame(&mut conn);
        assert_eq!(exit_corr, 0, "{label}: spontaneous exit uses corr 0");
        let RuntimeControlMessage::Exited(rec) = msg else {
            panic!("{label}: expected Exited with no GuestReady, got {msg:?}");
        };
        assert_eq!(rec.reason, want_reason, "{label}");
        assert_eq!(rec.exit_code, want_code, "{label}");
        assert_eq!(
            ExitJournal::read_file(layout.exit_journal_path()).expect("read exit journal"),
            rec
        );
        assert_eq!(
            try_read_frame(&mut conn),
            None,
            "{label}: no frame may follow Exited"
        );

        drop(conn);
        warden.wait_success();
        drop(stdout);
    }
}

#[test]
fn immediate_write_and_exit_never_sends_guest_ready_after_exited() {
    let tmp = TempDir::new("immediate-exit");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["ready-then-exit"]);

    for iter in 0..20u64 {
        let job_dir = tmp.path().join(format!("iter-{iter}"));
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let stdout = StdoutWatcher::spawn(warden.take_stdout());

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(&mut conn, 1, &start_cold(300 + iter, spec_blob));

        assert_eq!(
            read_frame(&mut conn),
            (1, RuntimeControlMessage::Ready),
            "iter {iter}: Ready must arrive first"
        );

        let mut saw_guest_ready = 0usize;
        let rec = loop {
            match read_frame(&mut conn) {
                (0, RuntimeControlMessage::GuestReady) => {
                    saw_guest_ready += 1;
                    assert_eq!(
                        saw_guest_ready, 1,
                        "iter {iter}: GuestReady sent more than once"
                    );
                }
                (0, RuntimeControlMessage::Exited(rec)) => break rec,
                other => panic!("iter {iter}: unexpected frame after Ready: {other:?}"),
            }
        };
        assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
        // Read until EOF to prove no GuestReady frame ever follows Exited.
        assert_eq!(
            try_read_frame(&mut conn),
            None,
            "iter {iter}: frame arrived after Exited"
        );

        drop(conn);
        warden.wait_success();
        drop(stdout);
    }
}

#[test]
fn reattach_replays_guest_ready_once_and_never_after_exit() {
    let tmp = TempDir::new("reattach");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["wait-then-ready"]);

    let job_dir = tmp.path().join("job");
    let layout = WardenJobDir::new(&job_dir);
    let mut warden = spawn_job_warden(&job_dir, &blob_dir);
    let mut stdin = warden.take_stdin();
    let stdout = StdoutWatcher::spawn(warden.take_stdout());

    let mut starter = connect_with_retry(&layout.control_socket_path());
    send_frame(&mut starter, 1, &start_cold(401, spec_blob));
    assert_eq!(read_frame(&mut starter), (1, RuntimeControlMessage::Ready));
    stdout.wait_line("waiting");

    // Client connected BEFORE the write sees Running and no GuestReady yet.
    let mut before_write = connect_with_retry(&layout.control_socket_path());
    send_frame(
        &mut before_write,
        10,
        &RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    assert_eq!(
        read_frame(&mut before_write),
        (
            10,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );
    send_frame(&mut before_write, 11, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut before_write),
        (11, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // Dropping the starting client must not affect the sandbox or other clients.
    drop(starter);

    // Unblock guest so it writes `/run/rvisor/ready`.
    stdin.write_all(b"go\n").expect("unblock guest");
    stdin.flush().expect("flush stdin");
    stdout.wait_line("wrote-ready");

    // Client connected before the write gets GuestReady when the write happens.
    assert_eq!(
        read_frame(&mut before_write),
        (0, RuntimeControlMessage::GuestReady)
    );

    // Client connecting AFTER the write gets GuestReady replayed once after HelloAck,
    // and a QueryStatus from it answers Running without a second GuestReady.
    let mut after_hello = connect_with_retry(&layout.control_socket_path());
    send_frame(
        &mut after_hello,
        20,
        &RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    assert_eq!(
        read_frame(&mut after_hello),
        (
            20,
            RuntimeControlMessage::HelloAck {
                negotiated_protocol_version: PROTOCOL_VERSION,
            }
        )
    );
    assert_eq!(
        read_frame(&mut after_hello),
        (0, RuntimeControlMessage::GuestReady)
    );
    send_frame(&mut after_hello, 21, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut after_hello),
        (21, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // Client connecting AFTER the write without Hello gets Status(Running) then GuestReady once.
    let mut after_query = connect_with_retry(&layout.control_socket_path());
    send_frame(&mut after_query, 30, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut after_query),
        (30, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    assert_eq!(
        read_frame(&mut after_query),
        (0, RuntimeControlMessage::GuestReady)
    );
    send_frame(&mut after_query, 31, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut after_query),
        (31, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    // Release guest to exit cleanly; keep `before_write` open so the warden stays in its
    // post-exit flush window while `after_exit` connects.
    drop(stdin);
    let (c, msg) = read_frame(&mut before_write);
    assert_eq!(c, 0);
    let RuntimeControlMessage::Exited(rec) = msg else {
        panic!("expected Exited on before_write, got {msg:?}");
    };
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
    assert_eq!(
        read_frame(&mut after_hello),
        (0, RuntimeControlMessage::Exited(rec))
    );
    assert_eq!(
        read_frame(&mut after_query),
        (0, RuntimeControlMessage::Exited(rec))
    );

    // A client connecting after exit receives Exited and no GuestReady.
    if let Ok(mut after_exit) = UnixStream::connect(layout.control_socket_path()) {
        let _ = after_exit.set_read_timeout(Some(WAIT));
        let _ = after_exit.set_write_timeout(Some(Duration::from_secs(5)));
        if after_exit
            .write_all(
                &RuntimeControlMessage::Hello {
                    min_protocol_version: PROTOCOL_VERSION,
                    max_protocol_version: PROTOCOL_VERSION,
                }
                .encode_frame(40)
                .unwrap(),
            )
            .is_ok()
            && let Some(first) = try_read_frame(&mut after_exit)
        {
            assert_eq!(
                first,
                (
                    40,
                    RuntimeControlMessage::HelloAck {
                        negotiated_protocol_version: PROTOCOL_VERSION,
                    }
                )
            );
            if after_exit
                .write_all(&RuntimeControlMessage::QueryStatus.encode_frame(41).unwrap())
                .is_ok()
                && let Some(second) = try_read_frame(&mut after_exit)
            {
                assert_eq!(
                    second,
                    (41, RuntimeControlMessage::Status(RuntimeStatus::Exited))
                );
                if let Some(third) = try_read_frame(&mut after_exit) {
                    assert_eq!(third, (41, RuntimeControlMessage::Exited(rec)));
                }
            }
        }
    }

    drop(after_query);
    drop(after_hello);
    drop(before_write);
    warden.wait_success();
    drop(stdout);
}

#[test]
fn terminate_with_grace_suppresses_guest_ready_from_sigterm_handler() {
    let tmp = TempDir::new("term-sigterm");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["sigterm-writes-ready"]);

    let job_dir = tmp.path().join("job");
    let layout = WardenJobDir::new(&job_dir);
    let mut warden = spawn_job_warden(&job_dir, &blob_dir);
    let stdout = StdoutWatcher::spawn(warden.take_stdout());

    let mut conn = connect_with_retry(&layout.control_socket_path());
    send_frame(&mut conn, 1, &start_cold(501, spec_blob));
    assert_eq!(read_frame(&mut conn), (1, RuntimeControlMessage::Ready));

    stdout.wait_line("handler-installed");

    // Request graceful termination; the guest's SIGTERM handler writes `/run/rvisor/ready`
    // before exiting 0, and the warden must suppress GuestReady once ending is requested.
    send_frame(
        &mut conn,
        2,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 5_000 }),
    );
    stdout.wait_line("sigterm-wrote-ready");

    let (corr, msg) = read_frame(&mut conn);
    assert_eq!(corr, 2);
    let RuntimeControlMessage::Exited(rec) = msg else {
        panic!("expected Exited with GuestReady suppressed after Terminate, got {msg:?}");
    };
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
    assert_eq!(try_read_frame(&mut conn), None);

    drop(conn);
    warden.wait_success();
    drop(stdout);
}

#[test]
fn manifest_resume_and_clone_preserve_guest_ready_state() {
    let tmp = TempDir::new("manifest");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let two_step_spec = put_spec(&store, image, &["two-step-wait"]);
    let wait_spec = put_spec(&store, image, &["wait-then-ready"]);

    // 1. Capture a snapshot BEFORE the guest writes `/run/rvisor/ready`.
    let unready_job = JobId::new(2, 1);
    let unready_manifest = {
        let job_dir = tmp.path().join("tpl-unready");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let _stdin = warden.take_stdin();
        let stdout = StdoutWatcher::spawn(warden.take_stdout());

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            1,
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: unready_job,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: two_step_spec,
                lease_deadline_ms: 30_000,
            }),
        );
        assert_eq!(read_frame(&mut conn), (1, RuntimeControlMessage::Ready));
        stdout.wait_line("waiting-1");

        send_frame(
            &mut conn,
            2,
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 2);
        let RuntimeControlMessage::SnapshotCommitted(committed) = msg else {
            panic!("expected SnapshotCommitted, got {msg:?}");
        };

        send_frame(
            &mut conn,
            3,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        assert!(matches!(
            read_frame(&mut conn),
            (3, RuntimeControlMessage::Exited(_))
        ));
        drop(conn);
        warden.wait_success();
        drop(stdout);
        committed.manifest
    };

    // 1a & 1b. Both Resume and Clone from an unready snapshot send Ready and NO GuestReady
    // until the restored guest writes `/run/rvisor/ready` (synchronized via guest stdout).
    for (label, job_id, mode) in [
        ("resume-unready", unready_job, SpawnMode::Resume),
        ("clone-unready", JobId::new(2, 2), SpawnMode::Clone),
    ] {
        let job_dir = tmp.path().join(label);
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let mut stdin = warden.take_stdin();
        let stdout = StdoutWatcher::spawn(warden.take_stdout());

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            10,
            &start_manifest(job_id, 2, 2, unready_manifest, mode),
        );
        assert_eq!(
            read_frame(&mut conn),
            (10, RuntimeControlMessage::Ready),
            "{label}"
        );

        // Step 1: prove restored guest is executing userspace code before writing ready.
        stdin.write_all(b"ping\n").expect("send post-restore ping");
        stdin.flush().expect("flush ping");
        stdout.wait_line("alive-after-restore");

        // FIFO QueryStatus confirms no GuestReady was emitted on restore.
        send_frame(&mut conn, 11, &RuntimeControlMessage::QueryStatus);
        assert_eq!(
            read_frame(&mut conn),
            (11, RuntimeControlMessage::Status(RuntimeStatus::Running)),
            "{label}: GuestReady must not arrive before restored guest writes node"
        );

        // Step 2: let the restored guest write `/run/rvisor/ready`.
        stdin.write_all(b"ready\n").expect("unblock ready write");
        stdin.flush().expect("flush ready");
        stdout.wait_line("wrote-ready");
        assert_eq!(
            read_frame(&mut conn),
            (0, RuntimeControlMessage::GuestReady),
            "{label}"
        );

        drop(stdin);
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 0, "{label}");
        let RuntimeControlMessage::Exited(rec) = msg else {
            panic!("{label}: expected Exited, got {msg:?}");
        };
        assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
        drop(conn);
        warden.wait_success();
        drop(stdout);
    }

    // 2. Capture a snapshot AFTER the guest wrote `/run/rvisor/ready`.
    let ready_job = JobId::new(2, 10);
    let ready_manifest = {
        let job_dir = tmp.path().join("tpl-ready");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let mut stdin = warden.take_stdin();
        let stdout = StdoutWatcher::spawn(warden.take_stdout());

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            20,
            &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
                job_id: ready_job,
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: wait_spec,
                lease_deadline_ms: 30_000,
            }),
        );
        assert_eq!(read_frame(&mut conn), (20, RuntimeControlMessage::Ready));
        stdout.wait_line("waiting");
        stdin.write_all(b"go\n").expect("unblock ready write");
        stdin.flush().expect("flush");
        stdout.wait_line("wrote-ready");
        assert_eq!(
            read_frame(&mut conn),
            (0, RuntimeControlMessage::GuestReady)
        );

        send_frame(
            &mut conn,
            21,
            &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 21);
        let RuntimeControlMessage::SnapshotCommitted(committed) = msg else {
            panic!("expected SnapshotCommitted, got {msg:?}");
        };

        send_frame(
            &mut conn,
            22,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        assert!(matches!(
            read_frame(&mut conn),
            (22, RuntimeControlMessage::Exited(_))
        ));
        drop(conn);
        warden.wait_success();
        drop(stdout);
        committed.manifest
    };

    // 2a & 2b. Both Resume and Clone from a ready snapshot inherit `ready = true` and emit
    // Ready followed immediately by GuestReady once without the guest writing again.
    for (label, job_id, mode) in [
        ("resume-ready", ready_job, SpawnMode::Resume),
        ("clone-ready", JobId::new(2, 11), SpawnMode::Clone),
    ] {
        let job_dir = tmp.path().join(label);
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let _stdin = warden.take_stdin();
        let stdout = StdoutWatcher::spawn(warden.take_stdout());

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            30,
            &start_manifest(job_id, 2, 2, ready_manifest, mode),
        );
        assert_eq!(
            read_frame(&mut conn),
            (30, RuntimeControlMessage::Ready),
            "{label}"
        );
        assert_eq!(
            read_frame(&mut conn),
            (0, RuntimeControlMessage::GuestReady),
            "{label}"
        );

        send_frame(&mut conn, 31, &RuntimeControlMessage::QueryStatus);
        assert_eq!(
            read_frame(&mut conn),
            (31, RuntimeControlMessage::Status(RuntimeStatus::Running)),
            "{label}: no duplicate GuestReady"
        );

        send_frame(
            &mut conn,
            32,
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        );
        assert!(matches!(
            read_frame(&mut conn),
            (32, RuntimeControlMessage::Exited(_))
        ));
        drop(conn);
        warden.wait_success();
        drop(stdout);
    }
}

#[test]
fn pre_sink_write_sends_ready_then_guest_ready_once() {
    let tmp = TempDir::new("pre-sink-race");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["ready-immediately-then-wait"]);

    let sock_path = tmp.path().join("warden.sock");
    let journal_path = tmp.path().join("exit.journal");
    let args = ControlSocketArgs {
        control_socket: sock_path.clone(),
        blob_dir: blob_dir.clone(),
        exit_journal: journal_path.clone(),
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: None,
        net_policy_enforced: false,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        gpu_resume_stall_ms: 180_000,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
        buckets: vec![],
    };

    let server_thread = thread::spawn(move || {
        run_control_socket_with_fs_launcher(&args, |boot, fs| {
            let sandbox = RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs)?;
            // Wait until the guest has already written `/run/rvisor/ready` BEFORE returning
            // to `control.rs`, so `set_ready_sink` runs strictly after the guest's write.
            let deadline = Instant::now() + WAIT;
            while !sandbox.guestfs().is_ready() {
                assert!(
                    Instant::now() < deadline,
                    "guest did not write /run/rvisor/ready before sink install"
                );
                thread::sleep(Duration::from_millis(1));
            }
            Ok(sandbox)
        })
    });

    let mut conn = connect_with_retry(&sock_path);
    send_frame(&mut conn, 42, &start_cold(601, spec_blob));

    assert_eq!(read_frame(&mut conn), (42, RuntimeControlMessage::Ready));
    assert_eq!(
        read_frame(&mut conn),
        (0, RuntimeControlMessage::GuestReady)
    );

    send_frame(&mut conn, 43, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut conn),
        (43, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );

    send_frame(
        &mut conn,
        44,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (corr, msg) = read_frame(&mut conn);
    assert_eq!(corr, 44);
    let RuntimeControlMessage::Exited(rec) = msg else {
        panic!("expected Exited after single GuestReady, got {msg:?}");
    };
    assert_eq!(rec.reason, ExitReason::Killed);
    assert_eq!(rec.exit_code, SIGKILL);
    assert_eq!(
        ExitJournal::read_file(&journal_path).expect("read exit journal"),
        rec
    );

    drop(conn);
    let outcome = server_thread
        .join()
        .expect("server thread panicked")
        .expect("control socket outcome");
    assert_eq!(outcome.exit_record, Some(rec));
    assert_eq!(outcome.live_frames_after_teardown, 0);
}

#[test]
fn stalled_client_does_not_block_guest_ready_or_terminate() {
    let tmp = TempDir::new("stalled-client");
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["wait-then-ready"]);

    let job_dir = tmp.path().join("job");
    let layout = WardenJobDir::new(&job_dir);
    let mut warden = spawn_job_warden(&job_dir, &blob_dir);
    let mut stdin = warden.take_stdin();
    let stdout = StdoutWatcher::spawn(warden.take_stdout());

    let mut healthy = connect_with_retry(&layout.control_socket_path());
    send_frame(&mut healthy, 1, &start_cold(701, spec_blob));
    assert_eq!(read_frame(&mut healthy), (1, RuntimeControlMessage::Ready));
    stdout.wait_line("waiting");

    let mut stalled = connect_with_retry(&layout.control_socket_path());
    send_frame(&mut stalled, 10, &RuntimeControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut stalled),
        (10, RuntimeControlMessage::Status(RuntimeStatus::Running))
    );
    // Each 20-byte Ready triggers a 74-byte Error reply until the server->client buffer fills.
    stalled
        .set_write_timeout(Some(Duration::from_millis(100)))
        .expect("set stalled write timeout");
    let fill_frame = RuntimeControlMessage::Ready.encode_frame(999).unwrap();
    let fill_deadline = Instant::now() + Duration::from_secs(5);
    let mut written = 0usize;
    loop {
        match stalled.write_all(&fill_frame) {
            Ok(()) => {
                written += 1;
                assert!(
                    Instant::now() < fill_deadline,
                    "stalled socket buffer did not fill within 5s after {written} frames"
                );
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                assert!(written > 0, "stalled write timed out before any frame");
                break;
            }
            Err(e) => panic!("unexpected write error while filling stalled socket: {e}"),
        }
    }

    let t_ready = Instant::now();
    stdin.write_all(b"go\n").expect("unblock guest");
    stdin.flush().expect("flush stdin");
    stdout.wait_line("wrote-ready");

    assert_eq!(
        read_frame(&mut healthy),
        (0, RuntimeControlMessage::GuestReady)
    );
    let ready_elapsed = t_ready.elapsed();
    assert!(
        ready_elapsed < Duration::from_millis(750),
        "GuestReady on healthy client took {ready_elapsed:?} (default write timeout is 2s)"
    );

    let t_term = Instant::now();
    send_frame(
        &mut healthy,
        2,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
    );
    let (corr, msg) = read_frame(&mut healthy);
    assert_eq!(corr, 2);
    let RuntimeControlMessage::Exited(rec) = msg else {
        panic!("expected Exited on healthy client, got {msg:?}");
    };
    assert_eq!(rec.reason, ExitReason::Killed);
    assert_eq!(rec.exit_code, SIGKILL);
    let term_elapsed = t_term.elapsed();
    assert!(
        term_elapsed < Duration::from_millis(1_500),
        "Terminate->Exited on healthy client took {term_elapsed:?} (default write timeout is 2s)"
    );
    assert_eq!(
        ExitJournal::read_file(layout.exit_journal_path()).expect("read exit journal"),
        rec
    );

    drop(stalled);
    drop(healthy);
    drop(stdin);
    warden.wait_success();
    drop(stdout);
}
