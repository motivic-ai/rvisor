#![forbid(unsafe_code)]

//! Deterministic integration tests for issue #403: a `TerminateRequest` racing
//! an in-flight `SnapshotMode::Stop` must never leave the sandbox stopped
//! (`ExitReason::Moved`) and resumable. And for issue #2112: a warden that ends a
//! stopped sandbox by itself while the worker still publishes the commit must not cost
//! the stop its manifest.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ENVELOPE_VERSION, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, DrainRequest, ExitReason, ExitRecord,
    FrameHeader, HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, ReadyOutcome, SnapshotMode, SnapshotParts,
    SnapshotRequest, SnapshotStatus, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    TerminateRequest, TerminateStatus, WorkerMessage,
};
use rvisor_warden_control::{ControlCommand, WardenControlServer, WardenSnapshotCommitted};
use rvisor_worker::{SnapshotCommitEvent, SnapshotCommittedHook, WorkerConfig};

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
            .expect("spawn child");
        Self(Some(child))
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_fake_warden_launcher(dir: &Path, mode: &str, rendezvous_sock: Option<&Path>) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join(format!("fake-warden-{mode}.sh"));
    let rendezvous_export = match rendezvous_sock {
        Some(p) => format!("export RVISOR_RACE_RENDEZVOUS=\"{}\"\n", p.display()),
        None => String::new(),
    };
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         BLOB=\"\"\n\
         JOURNAL=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --blob-dir) BLOB=\"$2\"; shift 2 ;;\n\
             --exit-journal) JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_RACE_WARDEN_CONTROL_SOCKET=\"$SOCK\"\n\
         export RVISOR_RACE_WARDEN_BLOB_DIR=\"$BLOB\"\n\
         export RVISOR_RACE_WARDEN_EXIT_JOURNAL=\"$JOURNAL\"\n\
         export RVISOR_RACE_WARDEN_MODE=\"{mode}\"\n\
         {rendezvous_export}\
         exec \"{}\" --exact fake_warden_race_helper --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script).expect("write fake warden launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

fn write_exit_journal_atomic(path: &Path, rec: &ExitRecord) {
    let tmp = path.with_extension("tmp");
    let buf = rec.encode().expect("encode exit record");
    fs::write(&tmp, buf).expect("write exit journal tmp");
    fs::rename(&tmp, path).expect("rename exit journal");
}

/// Self-reexec helper acting as a v2 warden with deterministic stop/terminate synchronization.
#[test]
fn fake_warden_race_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_RACE_WARDEN_CONTROL_SOCKET") else {
        return;
    };
    let blob_dir = PathBuf::from(std::env::var("RVISOR_RACE_WARDEN_BLOB_DIR").unwrap());
    let exit_journal = PathBuf::from(std::env::var("RVISOR_RACE_WARDEN_EXIT_JOURNAL").unwrap());
    let mode = std::env::var("RVISOR_RACE_WARDEN_MODE").unwrap_or_else(|_| "immediate".into());
    let rendezvous = std::env::var("RVISOR_RACE_RENDEZVOUS").ok();

    let server = WardenControlServer::bind(&sock_path).expect("bind fake warden server");
    let start = loop {
        match server.recv_command_timeout(Duration::from_millis(20)) {
            Ok(Some(ControlCommand::StartColdBoot(s))) => break s,
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => return,
        }
    };
    server.notify_ready().expect("notify ready");

    let start_wall = Instant::now();
    let mut terminate_count = 0u32;
    while start_wall.elapsed() < Duration::from_secs(20) {
        match server.recv_command_timeout(Duration::from_millis(10)) {
            Ok(Some(ControlCommand::Snapshot {
                request,
                client_id,
                correlation_id,
            })) => {
                let store = LocalDirStore::open(&blob_dir).expect("open helper blob dir");
                let mut payload = b"RVSM".to_vec();
                payload.extend_from_slice(&start.job_id.to_le_bytes());
                payload.extend_from_slice(&request.epoch.0.to_le_bytes());
                payload.extend_from_slice(&now_unix_ms().to_le_bytes());
                let (manifest, _) = store
                    .put_index(&IndexEnvelope {
                        version: ENVELOPE_VERSION,
                        kind: IndexKind::Manifest,
                        refs: Vec::new(),
                        payload,
                    })
                    .expect("persist helper manifest");
                let _ = server.notify_snapshot_result(
                    client_id,
                    correlation_id,
                    Ok(WardenSnapshotCommitted {
                        manifest,
                        captured_parts: request.parts,
                        bytes_written: 0,
                    }),
                );
                if mode == "end_after_commit" {
                    // What the warden does when its hold on a stopped sandbox runs out. The
                    // test ends the hold, once the worker is publishing the commit.
                    let hold_over =
                        PathBuf::from(rendezvous.as_ref().unwrap()).with_extension("go");
                    let held = Instant::now();
                    while !hold_over.exists() && held.elapsed() < Duration::from_secs(15) {
                        thread::sleep(Duration::from_millis(2));
                    }
                    let rec = ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id: start.job_id,
                        reason: ExitReason::Moved,
                        worker_id: start.worker_id,
                        epoch: start.epoch,
                        attempt: start.attempt,
                        exit_code: 0,
                        exited_at_unix_ms: now_unix_ms(),
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    };
                    write_exit_journal_atomic(&exit_journal, &rec);
                    let _ = server.notify_exited(rec);
                    if let Some(ref rpath) = rendezvous
                        && let Ok(mut s) = UnixStream::connect(rpath)
                    {
                        let _ = s.write_all(b"1");
                    }
                    thread::sleep(Duration::from_millis(15));
                    break;
                }
            }
            Ok(Some(ControlCommand::Terminate(_t))) => {
                terminate_count += 1;
                if mode == "pause_after_first_terminate" && terminate_count == 1 {
                    if let Some(ref rpath) = rendezvous
                        && let Ok(mut s) = UnixStream::connect(rpath)
                    {
                        let _ = s.write_all(b"1");
                    }
                    // Stay alive until the racing TerminateRequest delivers the second Terminate.
                    continue;
                }
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason: ExitReason::Killed,
                    worker_id: start.worker_id,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code: 9,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                write_exit_journal_atomic(&exit_journal, &rec);
                let _ = server.notify_exited(rec);
                thread::sleep(Duration::from_millis(15));
                break;
            }
            Ok(Some(_)) | Ok(None) => continue,
            Err(_) => break,
        }
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream.set_nodelay(true).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                return stream;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("worker did not connect within {timeout:?}: {e}"),
        }
    }
}

fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    loop {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read frame header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read frame payload");
        full.extend_from_slice(&payload);
        let (hdr, msg) = WorkerMessage::decode_frame(&full).expect("decode WorkerMessage");
        if matches!(msg, WorkerMessage::TelemetryBatch(_)) {
            continue;
        }
        return (hdr, msg);
    }
}

fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).unwrap())
        .expect("write WorkerMessage");
}

fn spawn_and_join_worker(
    tmp: &TempDir,
    launcher: &Path,
) -> (ChildGuard, TcpStream, SocketAddr, LeaseTerm) {
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake cp");
    let cp_addr = cp_listener.local_addr().unwrap();

    let journal_dir = tmp.0.join("journal");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let worker_bin = env!("CARGO_BIN_EXE_rvisor-worker");

    let mut cmd = Command::new(worker_bin);
    cmd.args([
        "--control-plane",
        &cp_addr.to_string(),
        "--listen",
        "127.0.0.1:0",
        "--journal-dir",
        journal_dir.to_str().unwrap(),
        "--blob-dir",
        blob_dir.to_str().unwrap(),
        "--warden-bin",
        launcher.to_str().unwrap(),
    ]);
    let child = ChildGuard::spawn(&mut cmd);
    let (cp_stream, listen_addr, lease_term) = accept_join(&cp_listener);
    (child, cp_stream, listen_addr, lease_term)
}

fn accept_join(cp_listener: &TcpListener) -> (TcpStream, SocketAddr, LeaseTerm) {
    let mut cp_stream = accept_with_timeout(cp_listener, Duration::from_secs(5));
    let (hdr, msg) = read_worker_frame(&mut cp_stream);
    let listen_addr: SocketAddr = match msg {
        WorkerMessage::JoinRequest(req) => req.listen_addr.parse().expect("parse worker listen"),
        other => panic!("expected JoinRequest, got {other:?}"),
    };
    let lease_term = LeaseTerm(1);
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 7,
            lease_term,
            lease_duration_ms: 30_000,
            fence_margin_ms: 2_000,
            tunnel_key: [0x24; 32],
            telemetry_interval_ms: 60_000,
        }),
        hdr.correlation_id,
    );

    (cp_stream, listen_addr, lease_term)
}

fn spawn_job(cp_stream: &mut TcpStream, lease_term: LeaseTerm, job_id: JobId) {
    let mut req_id = [0u8; 16];
    req_id[..8].copy_from_slice(&(100 + job_id.sequence).to_le_bytes());
    let batch = SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term,
        items: vec![SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: req_id,
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            tenant_id: 1,
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            source: SpawnSource::ColdBoot {
                spec: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0x42; 32],
                ),
            },
            limits: JobLimits {
                cpu_millis: 500,
                memory_mib: 256,
            },
            deadline_unix_ms: now_unix_ms() + 60_000,
            environment_id: 0,
            mesh_ids: [0; 4],
        }],
    };
    write_worker_msg(cp_stream, &WorkerMessage::SpawnBatch(batch), 10);

    let (_, ack) = read_worker_frame(cp_stream);
    match ack {
        WorkerMessage::SpawnAdmitReply(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.decision, AdmitDecision::Admitted);
        }
        other => panic!("expected SpawnAdmitReply, got {other:?}"),
    }

    let (_, ready) = read_worker_frame(cp_stream);
    match ready {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert_eq!(ev.job_id, job_id);
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }));
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }
}

fn send_inbound(addr: SocketAddr, msg: &WorkerMessage, corr: u64) -> WorkerMessage {
    let mut stream = TcpStream::connect(addr).expect("connect worker inbound");
    stream.set_nodelay(true).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_worker_msg(&mut stream, msg, corr);
    let (_, resp) = read_worker_frame(&mut stream);
    resp
}

/// Window 1: TerminateRequest arrives AFTER `stop_after_snapshot()` armed the
/// `Moved` rewrite and BEFORE `finalize_exit()` runs. The exit must be recorded
/// as `ExitReason::Killed`, and the `Stop` snapshot must return `AlreadyExited`.
#[test]
fn terminate_during_in_flight_stop_prevents_moved_exit() {
    let tmp = TempDir::new("rvisor-stop-term-w1");
    let rendezvous_path = tmp.0.join("rendezvous.sock");
    let rendezvous = UnixListener::bind(&rendezvous_path).expect("bind rendezvous");
    rendezvous.set_nonblocking(true).unwrap();

    let launcher = write_fake_warden_launcher(
        &tmp.0,
        "pause_after_first_terminate",
        Some(&rendezvous_path),
    );
    let (_child, mut cp_stream, listen_addr, lease_term) = spawn_and_join_worker(&tmp, &launcher);

    let job_id = JobId::new(1, 1);
    spawn_job(&mut cp_stream, lease_term, job_id);

    // 1. Start SnapshotMode::Stop on an inbound connection.
    let stop_handle = thread::spawn(move || {
        send_inbound(
            listen_addr,
            &WorkerMessage::SnapshotRequest(SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term,
                job_id,
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            20,
        )
    });

    // 2. Wait deterministically until the fake warden has received the first
    //    Terminate(grace=0) sent by `stop_after_snapshot()`.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rendezvous.accept() {
            Ok((mut s, _)) => {
                let mut b = [0u8; 1];
                s.read_exact(&mut b).expect("read rendezvous byte");
                break;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("fake warden did not reach stop_after_snapshot: {e}"),
        }
    }

    // 3. Deliver a racing TerminateRequest while the stop is in flight.
    let term_resp = send_inbound(
        listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        21,
    );
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.status, TerminateStatus::Delivered);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // 4. The Stop snapshot must see the racing terminate and report AlreadyExited.
    let stop_resp = stop_handle.join().expect("stop thread");
    match stop_resp {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(
                r.status,
                SnapshotStatus::AlreadyExited,
                "Stop must not commit when a racing Terminate wins: {r:?}"
            );
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    // 5. The ExitReport emitted to the control plane must be Killed, never Moved.
    let (hdr, exit_msg) = read_worker_frame(&mut cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(
                rep.record.reason,
                ExitReason::Killed,
                "ExitReport must be Killed, not Moved"
            );
            write_worker_msg(
                &mut cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }
}

/// Window 2: TerminateRequest arrives AFTER `finalize_exit()` already committed
/// `ExitReason::Moved` into `exit_outbox`, while `ExitReport(Moved)` is still
/// unacknowledged (and possibly already in flight to the scheduler).
///
/// Verifies that:
/// 1. The worker rewrites the outbox entry from `Moved` to `Killed` and emits
///    `ExitReport(Killed)` with a higher correlation ID.
/// 2. A stale `ExitAck` echoing the earlier `Moved` correlation ID is ignored
///    and does NOT drop the `Killed` entry or unblock the inbound terminate.
/// 3. Once the `ExitAck` for the `Killed` report arrives, the outbox clears and
///    the inbound `TerminateRequest` returns `AlreadyExited`.
#[test]
fn terminate_while_moved_exit_in_outbox_rewrites_to_killed_and_ignores_stale_ack() {
    let tmp = TempDir::new("rvisor-stop-term-w2");
    let launcher = write_fake_warden_launcher(&tmp.0, "immediate", None);
    let (_child, mut cp_stream, listen_addr, lease_term) = spawn_and_join_worker(&tmp, &launcher);

    let job_id = JobId::new(1, 2);
    spawn_job(&mut cp_stream, lease_term, job_id);

    // 1. Run SnapshotMode::Stop to completion on the worker (commits Moved to exit_outbox).
    let stop_resp = send_inbound(
        listen_addr,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term,
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        30,
    );
    let committed_manifest = match stop_resp {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "stop failed: {r:?}");
            assert!(!r.manifest.is_zero());
            r.manifest
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    };

    // 2. Receive the initial ExitReport(Moved) on the control plane, and intentionally
    //    withhold ExitAck so the entry remains unacknowledged in `exit_outbox`.
    let (moved_hdr, first_exit) = read_worker_frame(&mut cp_stream);
    let moved_rec = match first_exit {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(
                rep.result, committed_manifest,
                "Moved ExitReport must carry the committed stop manifest"
            );
            rep.record
        }
        other => panic!("expected ExitReport(Moved), got {other:?}"),
    };

    // 3. Send an inbound TerminateRequest while `Moved` is still unacked in `exit_outbox`.
    let (term_tx, term_rx) = mpsc::channel();
    let term_handle = thread::spawn(move || {
        let resp = send_inbound(
            listen_addr,
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term,
                job_id,
                epoch: PlacementEpoch(1),
                grace_ms: 1_000,
            }),
            31,
        );
        let _ = term_tx.send(resp);
    });

    // 4. Read ExitReports until we observe the rewritten ExitReason::Killed (skipping
    //    any periodic retry of Moved that may have raced before the rewrite).
    let killed_hdr = loop {
        let (hdr, msg) = read_worker_frame(&mut cp_stream);
        match msg {
            WorkerMessage::ExitReport(rep) if rep.record.job_id == job_id => {
                if rep.record.reason == ExitReason::Killed {
                    assert!(
                        hdr.correlation_id > moved_hdr.correlation_id,
                        "rewritten Killed ExitReport must have strictly newer correlation_id"
                    );
                    assert_eq!(
                        rep.result,
                        BlobId::ZERO,
                        "rewritten Killed ExitReport must clear the stop manifest result"
                    );
                    break hdr;
                }
            }
            other => panic!("unexpected frame while waiting for rewritten ExitReport: {other:?}"),
        }
    };

    // 5. Send a STALE ExitAck with `moved_hdr.correlation_id` (simulating an in-flight
    //    ack for the earlier Moved report). The worker MUST ignore it!
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::ExitAck {
            job_id: moved_rec.job_id,
            attempt: moved_rec.attempt,
            epoch: moved_rec.epoch,
        },
        moved_hdr.correlation_id,
    );

    // Confirm via DrainRequest (synchronously processed on the CP loop after the stale
    // ExitAck) that `pending_exits` is still 1 and the inbound terminate is still waiting.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term,
            deadline_ms: 5_000,
        }),
        32,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut cp_stream);
        match msg {
            WorkerMessage::DrainResponse(d) => {
                assert!(d.accepted);
                assert_eq!(
                    d.pending_exits, 1,
                    "stale ExitAck for Moved must NOT retire the rewritten Killed outbox entry"
                );
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame while awaiting DrainResponse: {other:?}"),
        }
    }
    assert!(
        matches!(term_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "inbound TerminateRequest must stay blocked until Killed ExitReport is acknowledged"
    );

    // 6. Now send the FRESH ExitAck matching `killed_hdr.correlation_id`.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::ExitAck {
            job_id: moved_rec.job_id,
            attempt: moved_rec.attempt,
            epoch: moved_rec.epoch,
        },
        killed_hdr.correlation_id,
    );

    // Inbound TerminateRequest must now unblock and return AlreadyExited.
    let term_resp = term_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("inbound TerminateRequest did not unblock after Killed ExitAck");
    term_handle.join().expect("terminate thread");
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job_id);
            assert_eq!(r.status, TerminateStatus::AlreadyExited);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    // Final DrainRequest confirms the outbox is now empty.
    write_worker_msg(
        &mut cp_stream,
        &WorkerMessage::DrainRequest(DrainRequest {
            lease_term,
            deadline_ms: 5_000,
        }),
        33,
    );
    loop {
        let (_, msg) = read_worker_frame(&mut cp_stream);
        match msg {
            WorkerMessage::DrainResponse(d) => {
                assert_eq!(d.pending_exits, 0);
                break;
            }
            WorkerMessage::ExitReport(_) => continue,
            other => panic!("unexpected frame while awaiting final DrainResponse: {other:?}"),
        }
    }
}

/// A stopped job's durable exit outbox entry must preserve the committed stop
/// manifest in `ExitReport::result` across a worker process restart (journal
/// replay) between snapshot commit and `ExitAck`.
#[test]
fn stopped_job_exit_outbox_carries_manifest_across_worker_restart() {
    let tmp = TempDir::new("rvisor-stop-manifest-restart");
    let launcher = write_fake_warden_launcher(&tmp.0, "immediate", None);

    // 1. Start worker #1, spawn a sandbox, and run SnapshotMode::Stop.
    let (mut child1, mut cp_stream1, listen_addr1, lease_term1) =
        spawn_and_join_worker(&tmp, &launcher);
    let job_id = JobId::new(1, 3);
    spawn_job(&mut cp_stream1, lease_term1, job_id);

    let stop_resp = send_inbound(
        listen_addr1,
        &WorkerMessage::SnapshotRequest(SnapshotRequest {
            leader_term: LeaderTerm(1),
            lease_term: lease_term1,
            job_id,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }),
        40,
    );
    let committed_manifest = match stop_resp {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "stop failed: {r:?}");
            assert!(!r.manifest.is_zero());
            r.manifest
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    };

    // Receive the first ExitReport(Moved) carrying the stop manifest, then
    // intentionally withhold ExitAck and crash worker #1.
    let (_, first_exit) = read_worker_frame(&mut cp_stream1);
    match first_exit {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(rep.result, committed_manifest);
        }
        other => panic!("expected ExitReport(Moved) before restart, got {other:?}"),
    }
    child1.kill_and_reap();
    drop(cp_stream1);

    // 2. Restart worker #2 on the SAME journal-dir and blob-dir. It must replay
    //    the unacknowledged exit outbox entry with the exact same stop manifest.
    let (_child2, mut cp_stream2, _listen_addr2, _lease_term2) =
        spawn_and_join_worker(&tmp, &launcher);

    let (replayed_hdr, replayed_msg) = read_worker_frame(&mut cp_stream2);
    match replayed_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, job_id);
            assert_eq!(rep.record.attempt, Attempt(1));
            assert_eq!(rep.record.epoch, PlacementEpoch(1));
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(
                rep.result, committed_manifest,
                "replayed ExitReport after worker restart must carry the committed stop manifest"
            );
            write_worker_msg(
                &mut cp_stream2,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                replayed_hdr.correlation_id,
            );
        }
        other => panic!("expected replayed ExitReport(Moved) after restart, got {other:?}"),
    }
}

/// Blocks in the commit hook until the test lets it go.
struct GatedHook {
    entered: Mutex<mpsc::Sender<SnapshotCommitEvent>>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl SnapshotCommittedHook for GatedHook {
    fn on_snapshot_committed(&self, event: SnapshotCommitEvent) {
        let _ = self.entered.lock().unwrap().send(event);
        let _ = self
            .release
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30));
    }
}

struct PublishingStop {
    _tmp: TempDir,
    worker: thread::JoinHandle<std::io::Result<()>>,
    cp_stream: TcpStream,
    listen_addr: SocketAddr,
    lease_term: LeaseTerm,
    job_id: JobId,
    manifest: BlobId,
    release: mpsc::Sender<()>,
    stop: thread::JoinHandle<WorkerMessage>,
}

/// An in-process worker with one job whose `Stop` snapshot committed: the commit hook is
/// still running, and the warden's hold has run out, so it has ended the stopped sandbox by
/// itself and reported it `Moved`.
fn stop_whose_warden_ended_while_the_commit_is_published(
    prefix: &str,
    sequence: u64,
) -> PublishingStop {
    let tmp = TempDir::new(prefix);
    let rendezvous_path = tmp.0.join("rendezvous.sock");
    let rendezvous = UnixListener::bind(&rendezvous_path).expect("bind rendezvous");
    rendezvous.set_nonblocking(true).unwrap();
    let launcher = write_fake_warden_launcher(&tmp.0, "end_after_commit", Some(&rendezvous_path));

    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let hook = Arc::new(GatedHook {
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });

    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake cp");
    let blob_dir = tmp.0.join("blobs");
    fs::create_dir_all(&blob_dir).unwrap();
    let cfg = WorkerConfig {
        control_plane: cp_listener.local_addr().unwrap().to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir: tmp.0.join("journal"),
        warden_bin: Some(launcher),
        identity: Some("inproc-worker".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: rvisor_worker::DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size: 0,
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_scrub_command: None,
        gpu_scrub_timeout_ms: 60_000,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: None,
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        spec_validator: None,
        snapshot_committed_hook: Some(hook as Arc<dyn SnapshotCommittedHook>),
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
    };
    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));
    let (mut cp_stream, listen_addr, lease_term) = accept_join(&cp_listener);

    let job_id = JobId::new(1, sequence);
    spawn_job(&mut cp_stream, lease_term, job_id);

    let stop = thread::spawn(move || {
        send_inbound(
            listen_addr,
            &WorkerMessage::SnapshotRequest(SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term,
                job_id,
                epoch: PlacementEpoch(1),
                mode: SnapshotMode::Stop,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            20,
        )
    });

    let event = entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the commit hook did not run");
    assert_eq!(event.job_id, job_id);
    assert_eq!(event.mode, SnapshotMode::Stop);

    fs::write(rendezvous_path.with_extension("go"), b"").expect("end the warden's hold");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match rendezvous.accept() {
            Ok((mut s, _)) => {
                let mut b = [0u8; 1];
                s.read_exact(&mut b).expect("read rendezvous byte");
                break;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("fake warden did not end by itself: {e}"),
        }
    }

    PublishingStop {
        _tmp: tmp,
        worker,
        cp_stream,
        listen_addr,
        lease_term,
        job_id,
        manifest: event.manifest_blob_id,
        release: release_tx,
        stop,
    }
}

fn expect_no_frame_within(stream: &TcpStream, wait: Duration) {
    stream.set_read_timeout(Some(wait)).unwrap();
    let got = stream.peek(&mut [0u8; 1]);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    match got {
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        other => panic!("the worker sent a frame while the commit was published: {other:?}"),
    }
}

/// The warden holds a stopped sandbox for a few seconds and then ends it by itself. When
/// that happens while the worker still publishes the commit, the exit is recorded only
/// after the hook returns, as `Moved` with the manifest, and the stop answers `Committed`.
#[test]
fn a_stop_whose_warden_ends_while_the_commit_is_published_keeps_its_manifest() {
    let mut t = stop_whose_warden_ended_while_the_commit_is_published("rvisor-stop-publish", 4);

    expect_no_frame_within(&t.cp_stream, Duration::from_millis(300));
    t.release.send(()).unwrap();

    match t.stop.join().expect("stop thread") {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "stop failed: {r:?}");
            assert_eq!(r.manifest, t.manifest);
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    let (hdr, exit_msg) = read_worker_frame(&mut t.cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, t.job_id);
            assert_eq!(rep.record.reason, ExitReason::Moved);
            assert_eq!(
                rep.result, t.manifest,
                "the Moved exit must carry the manifest the hook was given"
            );
            write_worker_msg(
                &mut t.cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }

    drop(t.cp_stream);
    t.worker
        .join()
        .expect("worker thread")
        .expect("worker exits cleanly when the control plane closes");
}

/// A terminate that arrives in the same window takes the exit: it is recorded at once,
/// while the hook still runs, as `Killed` with no manifest, though the warden's own record
/// says `Moved`; and the stop answers `AlreadyExited`.
#[test]
fn a_terminate_while_the_commit_is_published_ends_the_job_for_good() {
    let mut t = stop_whose_warden_ended_while_the_commit_is_published("rvisor-stop-publish-t", 5);

    let term_resp = send_inbound(
        t.listen_addr,
        &WorkerMessage::TerminateRequest(TerminateRequest {
            leader_term: LeaderTerm(1),
            lease_term: t.lease_term,
            job_id: t.job_id,
            epoch: PlacementEpoch(1),
            grace_ms: 1_000,
        }),
        21,
    );
    match term_resp {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, t.job_id);
            assert_eq!(r.status, TerminateStatus::AlreadyExited);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }

    let (hdr, exit_msg) = read_worker_frame(&mut t.cp_stream);
    match exit_msg {
        WorkerMessage::ExitReport(rep) => {
            assert_eq!(rep.record.job_id, t.job_id);
            assert_eq!(rep.record.reason, ExitReason::Killed);
            assert_eq!(rep.result, BlobId::ZERO);
            write_worker_msg(
                &mut t.cp_stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
        }
        other => panic!("expected ExitReport, got {other:?}"),
    }

    t.release.send(()).unwrap();
    match t.stop.join().expect("stop thread") {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::AlreadyExited, "{r:?}");
            assert!(r.manifest.is_zero());
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    drop(t.cp_stream);
    t.worker
        .join()
        .expect("worker thread")
        .expect("worker exits cleanly when the control plane closes");
}
