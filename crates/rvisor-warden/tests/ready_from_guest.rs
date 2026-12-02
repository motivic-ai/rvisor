#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end tests for `ColdBootOptions::ready_from_guest` and held
//! `WardenControlMessage::Ready` backed by `/run/rvisor/ready`.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_kernel_abi::signal::{SIGKILL, SIGTERM, SIGUSR1};
use rvisor_protocol::{
    Attempt, BlobId, ExitReason, FrameHeader, JobId, PlacementEpoch, SnapshotMode, SnapshotParts,
    SpawnMode, WardenControlMessage, WardenSnapshot, WardenStartColdBoot, WardenStartFromManifest,
    WardenStatus, WardenTerminate,
};
use rvisor_warden::cli::ControlSocketArgs;
use rvisor_warden::control::run_control_socket_with_fs_launcher;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};
use rvisor_warden_control::{ExitJournal, WardenJobDir};

const WAIT: Duration = Duration::from_secs(30);
const NO_READY_PROBE: Duration = Duration::from_millis(150);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-ready-bit-{label}-{}-{n}",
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

    fn take_stdout(&mut self) -> std::process::ChildStdout {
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

fn guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let dir = TempDir::new("guest-build");
        let out = dir.0.join("ready_guest");
        let err_path = dir.0.join("rustc.stderr");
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

fn put_spec(store: &LocalDirStore, image: BlobId, args: &[&str], ready_from_guest: bool) -> BlobId {
    let mut argv = vec!["/ready_guest".to_owned()];
    argv.extend(args.iter().map(|s| (*s).to_owned()));
    store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv,
            env: vec![],
            tty: false,
            options: ColdBootOptions {
                ready_from_guest,
                ..Default::default()
            },
        })
        .expect("put cold boot spec")
        .0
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

fn send_frame(stream: &mut UnixStream, corr_id: u64, msg: &WardenControlMessage) {
    let frame = msg.encode_frame(corr_id).expect("encode warden frame");
    stream.write_all(&frame).expect("write warden frame");
}

fn read_frame(stream: &mut UnixStream) -> (u64, WardenControlMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    if hdr.payload_len > 0 {
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
    }
    let (h, msg) = WardenControlMessage::decode_frame(&full).expect("decode warden frame");
    (h.correlation_id, msg)
}

fn assert_no_frame_for(stream: &mut UnixStream, wait: Duration) {
    stream.set_read_timeout(Some(wait)).unwrap();
    let mut byte = [0u8; 1];
    match stream.read(&mut byte) {
        Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        Ok(0) => panic!("control socket reached EOF while waiting for Ready"),
        Ok(_) => panic!("unexpected frame arrived before guest wrote /run/rvisor/ready"),
        Err(err) => panic!("unexpected read error while waiting for Ready: {err}"),
    }
    stream.set_read_timeout(Some(WAIT)).unwrap();
}

fn wait_stdout_line(
    stdout: std::process::ChildStdout,
    want: &'static str,
) -> thread::JoinHandle<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line.trim() == want {
                let _ = tx.send(());
                break;
            }
            line.clear();
        }
        // Keep draining stdout so the guest never blocks on a full pipe.
        let mut sink = [0u8; 256];
        while reader.read(&mut sink).unwrap_or(0) > 0 {}
    });
    rx.recv_timeout(WAIT)
        .unwrap_or_else(|_| panic!("timed out waiting for guest stdout line {want:?}"));
    handle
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

#[test]
fn ready_from_guest_holds_ready_until_guest_writes_node() {
    let tmp = TempDir::new("holds");
    let blob_dir = tmp.0.join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["wait-then-ready"], true);

    let job_dir = tmp.0.join("job");
    let layout = WardenJobDir::new(&job_dir);
    let mut warden = spawn_job_warden(&job_dir, &blob_dir);
    let mut stdin = warden.take_stdin();
    let stdout = warden.take_stdout();

    let mut conn = connect_with_retry(&layout.control_socket_path());
    send_frame(
        &mut conn,
        1,
        &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id: JobId::new(1, 101),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 30_000,
        }),
    );

    // Wait for the guest to announce it is live and blocked on stdin before writing /run/rvisor/ready.
    let stdout_thread = wait_stdout_line(stdout, "waiting");

    // QueryStatus while held must report Idle (not Running), and arriving in order proves no
    // Ready frame was queued ahead of it.
    send_frame(&mut conn, 2, &WardenControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut conn),
        (2, WardenControlMessage::Status(WardenStatus::Idle))
    );
    assert_no_frame_for(&mut conn, NO_READY_PROBE);

    // Unblock the guest so it writes `1\n` to `/run/rvisor/ready`.
    stdin.write_all(b"go\n").expect("write release line");
    stdin.flush().expect("flush stdin");

    assert_eq!(read_frame(&mut conn), (1, WardenControlMessage::Ready));
    send_frame(&mut conn, 3, &WardenControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut conn),
        (3, WardenControlMessage::Status(WardenStatus::Running))
    );

    // Release the guest to exit cleanly.
    drop(stdin);
    let (corr, msg) = read_frame(&mut conn);
    assert_eq!(corr, 0);
    let WardenControlMessage::Exited(rec) = msg else {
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
    let _ = stdout_thread.join();
}

#[test]
fn ready_from_guest_exit_before_ready_emits_exited_without_ready() {
    let tmp = TempDir::new("exit-before-ready");
    let blob_dir = tmp.0.join("blobs");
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
        let spec_blob = put_spec(&store, image, args, true);
        let job_dir = tmp.0.join(format!("job-{label}"));
        let layout = WardenJobDir::new(&job_dir);
        let warden = spawn_job_warden(&job_dir, &blob_dir);

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            10 + idx as u64,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(1, 200 + idx as u64),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob,
                lease_deadline_ms: 30_000,
            }),
        );

        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(
            corr, 0,
            "{label}: spontaneous exit before Ready uses corr 0"
        );
        let WardenControlMessage::Exited(rec) = msg else {
            panic!("{label}: expected Exited with no Ready before it, got {msg:?}");
        };
        assert_eq!(rec.reason, want_reason, "{label}");
        assert_eq!(rec.exit_code, want_code, "{label}");
        assert_eq!(
            ExitJournal::read_file(layout.exit_journal_path()).expect("read exit journal"),
            rec
        );

        drop(conn);
        warden.wait_success();
    }
}

#[test]
fn ready_from_guest_pre_sink_write_sends_ready_once() {
    let tmp = TempDir::new("pre-sink-race");
    let blob_dir = tmp.0.join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["ready-immediately-then-wait"], true);

    let sock_path = tmp.0.join("warden.sock");
    let journal_path = tmp.0.join("exit.journal");
    let args = ControlSocketArgs {
        control_socket: sock_path.clone(),
        blob_dir: blob_dir.clone(),
        exit_journal: journal_path.clone(),
        pager_socket: None,
        platform: PlatformBackend::Auto,
        nic_socket: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace: None,
        guest_cgroup: None,
        gpus: None,
        export_root: None,
        export_root_from_job_dir: false,
        export_blob_dir: None,
        volumes: vec![],
    };

    let server_thread = thread::spawn(move || {
        run_control_socket_with_fs_launcher(&args, |boot, fs| {
            let sandbox = RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs)?;
            // Deterministically wait until the guest has already written `/run/rvisor/ready`
            // BEFORE returning to `control.rs`, so `set_ready_sink` runs after the write.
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
    send_frame(
        &mut conn,
        42,
        &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
            job_id: JobId::new(1, 301),
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 30_000,
        }),
    );

    // Exactly one Ready frame must arrive, followed by Status(Running) and then Exited.
    assert_eq!(read_frame(&mut conn), (42, WardenControlMessage::Ready));
    send_frame(&mut conn, 43, &WardenControlMessage::QueryStatus);
    assert_eq!(
        read_frame(&mut conn),
        (43, WardenControlMessage::Status(WardenStatus::Running))
    );
    send_frame(
        &mut conn,
        44,
        &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
    );
    let (corr, msg) = read_frame(&mut conn);
    assert_eq!(corr, 44);
    let WardenControlMessage::Exited(rec) = msg else {
        panic!("expected Exited after single Ready, got {msg:?}");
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
fn ready_from_guest_terminate_while_waiting_exits_without_ready() {
    let tmp = TempDir::new("terminate-while-waiting");
    let blob_dir = tmp.0.join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let spec_blob = put_spec(&store, image, &["wait-only"], true);

    for (idx, (grace_ms, want_reason, want_code)) in [
        (5_000u32, ExitReason::Signaled, SIGTERM),
        (0u32, ExitReason::Killed, SIGKILL),
    ]
    .into_iter()
    .enumerate()
    {
        let job_dir = tmp.0.join(format!("job-{grace_ms}"));
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let _stdin = warden.take_stdin();
        let stdout = warden.take_stdout();

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            1,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(1, 400 + idx as u64),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob,
                lease_deadline_ms: 30_000,
            }),
        );

        let stdout_thread = wait_stdout_line(stdout, "waiting");

        send_frame(&mut conn, 2, &WardenControlMessage::QueryStatus);
        assert_eq!(
            read_frame(&mut conn),
            (2, WardenControlMessage::Status(WardenStatus::Idle))
        );

        let term_corr = 100 + idx as u64;
        send_frame(
            &mut conn,
            term_corr,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms }),
        );
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, term_corr);
        let WardenControlMessage::Exited(rec) = msg else {
            panic!("grace_ms={grace_ms}: expected Exited without Ready, got {msg:?}");
        };
        assert_eq!(rec.reason, want_reason);
        assert_eq!(rec.exit_code, want_code);
        assert_eq!(
            ExitJournal::read_file(layout.exit_journal_path()).expect("read exit journal"),
            rec
        );

        drop(conn);
        warden.wait_success();
        let _ = stdout_thread.join();
    }
}

#[test]
fn ready_from_guest_manifest_resume_and_clone() {
    let tmp = TempDir::new("manifest");
    let blob_dir = tmp.0.join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open store");
    let (image, _) = store.put_data(guest_elf()).expect("put guest elf");
    let plain_wait_spec = put_spec(&store, image, &["wait-then-ready"], false);
    let ready_wait_spec = put_spec(&store, image, &["wait-then-ready"], true);

    // 1. Capture a manifest while `/run/rvisor/ready` is still `0` (before guest writes it).
    let unready_manifest = {
        let job_dir = tmp.0.join("tpl-unready");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let _stdin = warden.take_stdin();
        let stdout = warden.take_stdout();

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            1,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(2, 1),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: plain_wait_spec,
                lease_deadline_ms: 30_000,
            }),
        );
        assert_eq!(read_frame(&mut conn), (1, WardenControlMessage::Ready));
        let stdout_thread = wait_stdout_line(stdout, "waiting");

        send_frame(
            &mut conn,
            2,
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 2);
        let WardenControlMessage::SnapshotCommitted(committed) = msg else {
            panic!("expected SnapshotCommitted, got {msg:?}");
        };

        send_frame(
            &mut conn,
            3,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let _ = read_frame(&mut conn);
        drop(conn);
        warden.wait_success();
        let _ = stdout_thread.join();
        committed.manifest
    };

    // 1a. Clone from unready manifest WITH `ready_wait_spec`: Ready is held until guest writes it.
    {
        let job_dir = tmp.0.join("clone-unready-held");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let mut stdin = warden.take_stdin();

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            10,
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id: JobId::new(2, 2),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                manifest: unready_manifest,
                spec_blob: ready_wait_spec,
                mode: SpawnMode::Clone,
                lease_deadline_ms: 30_000,
            }),
        );
        // Wait first so restore has finished and the guest is running, then verify no Ready
        // arrived and QueryStatus still reports Idle.
        assert_no_frame_for(&mut conn, NO_READY_PROBE);
        send_frame(&mut conn, 11, &WardenControlMessage::QueryStatus);
        assert_eq!(
            read_frame(&mut conn),
            (11, WardenControlMessage::Status(WardenStatus::Idle))
        );

        stdin.write_all(b"go\n").expect("unblock restored guest");
        stdin.flush().expect("flush stdin");
        assert_eq!(read_frame(&mut conn), (10, WardenControlMessage::Ready));
        send_frame(&mut conn, 12, &WardenControlMessage::QueryStatus);
        assert_eq!(
            read_frame(&mut conn),
            (12, WardenControlMessage::Status(WardenStatus::Running))
        );

        drop(stdin);
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 0);
        let WardenControlMessage::Exited(rec) = msg else {
            panic!("expected Exited, got {msg:?}");
        };
        assert_eq!(rec.reason, ExitReason::Exited);
        assert_eq!(rec.exit_code, 0);
        drop(conn);
        warden.wait_success();
    }

    // 1b. Clone from unready manifest with `spec_blob: BlobId::ZERO`: Ready arrives at once.
    {
        let job_dir = tmp.0.join("clone-unready-zero-spec");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let _stdin = warden.take_stdin();

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            20,
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id: JobId::new(2, 3),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                manifest: unready_manifest,
                spec_blob: BlobId::ZERO,
                mode: SpawnMode::Clone,
                lease_deadline_ms: 30_000,
            }),
        );
        assert_eq!(read_frame(&mut conn), (20, WardenControlMessage::Ready));
        send_frame(
            &mut conn,
            21,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let _ = read_frame(&mut conn);
        drop(conn);
        warden.wait_success();
    }

    // 2. Capture a manifest AFTER `/run/rvisor/ready` became `1`, then resume WITH `ready_wait_spec`:
    //    because the snapshot restores `ready = true`, Ready must arrive immediately.
    let ready_manifest = {
        let job_dir = tmp.0.join("tpl-ready");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let mut stdin = warden.take_stdin();
        let stdout = warden.take_stdout();

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            30,
            &WardenControlMessage::StartColdBoot(WardenStartColdBoot {
                job_id: JobId::new(2, 4),
                worker_id: 1,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                spec_blob: ready_wait_spec,
                lease_deadline_ms: 30_000,
            }),
        );
        let stdout_thread = wait_stdout_line(stdout, "waiting");
        stdin
            .write_all(b"go\n")
            .expect("unblock guest to write ready");
        stdin.flush().expect("flush stdin");
        assert_eq!(read_frame(&mut conn), (30, WardenControlMessage::Ready));

        send_frame(
            &mut conn,
            31,
            &WardenControlMessage::Snapshot(WardenSnapshot {
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Fork,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
        );
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 31);
        let WardenControlMessage::SnapshotCommitted(committed) = msg else {
            panic!("expected SnapshotCommitted, got {msg:?}");
        };

        send_frame(
            &mut conn,
            32,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let _ = read_frame(&mut conn);
        drop(conn);
        warden.wait_success();
        let _ = stdout_thread.join();
        committed.manifest
    };

    {
        let job_dir = tmp.0.join("resume-ready");
        let layout = WardenJobDir::new(&job_dir);
        let mut warden = spawn_job_warden(&job_dir, &blob_dir);
        let _stdin = warden.take_stdin();

        let mut conn = connect_with_retry(&layout.control_socket_path());
        send_frame(
            &mut conn,
            40,
            &WardenControlMessage::StartFromManifest(WardenStartFromManifest {
                job_id: JobId::new(2, 4),
                worker_id: 1,
                attempt: Attempt(2),
                epoch: PlacementEpoch(2),
                manifest: ready_manifest,
                spec_blob: ready_wait_spec,
                mode: SpawnMode::Resume,
                lease_deadline_ms: 30_000,
            }),
        );
        // Must arrive immediately without any write to stdin.
        assert_eq!(read_frame(&mut conn), (40, WardenControlMessage::Ready));
        send_frame(
            &mut conn,
            41,
            &WardenControlMessage::Terminate(WardenTerminate { grace_ms: 0 }),
        );
        let (corr, msg) = read_frame(&mut conn);
        assert_eq!(corr, 41);
        assert!(matches!(msg, WardenControlMessage::Exited(_)));
        drop(conn);
        warden.wait_success();
    }
}
