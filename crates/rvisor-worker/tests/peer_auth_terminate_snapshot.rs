#![forbid(unsafe_code)]

//! End-to-end tests for Issue #419: peer authentication of direct `TerminateRequest` and
//! `SnapshotRequest` frames on `rvisor-worker`'s `--listen` port.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    AdmitDecision, Attempt, AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, BlobClass,
    BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm, HostArch, JobId,
    JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    PlacementRecord, RECORD_VERSION, ReadyOutcome, SnapshotMode, SnapshotParts, SnapshotRequest,
    SnapshotStatus, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, TerminateRequest,
    TerminateStatus, WardenControlMessage, WardenSnapshotCommitted, WardenStatus, WorkerMessage,
};

const WORKER_ID: u64 = 419;
const LEADER: LeaderTerm = LeaderTerm(5);
const LEASE: LeaseTerm = LeaseTerm(7);
const EPOCH: PlacementEpoch = PlacementEpoch(2);
const WAIT: Duration = Duration::from_secs(15);
const PEER_KEY: &[u8] = b"issue-419-peer-auth-key";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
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
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---------------------------------------------------------------------------
// Minimal self-invoked mock warden speaking WardenControlMessage over UDS.
// ---------------------------------------------------------------------------

fn mock_warden_launcher(dir: &Path) -> PathBuf {
    mock_warden_launcher_with_env(dir, &[])
}

fn mock_warden_launcher_with_env(dir: &Path, extra_env: &[(&str, &str)]) -> PathBuf {
    let path = dir.join("mock-warden.sh");
    let mut exports = String::new();
    for (k, v) in extra_env {
        exports.push_str(&format!("export {k}=\"{v}\"\n"));
    }
    let script = format!(
        "#!/bin/sh\n\
         {exports}\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) export RVISOR_PA419_WARDEN_SOCKET=\"$2\"; shift 2 ;;\n\
             --exit-journal) export RVISOR_PA419_WARDEN_JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         exec \"{}\" --exact peer_auth_mock_warden_helper --nocapture\n",
        std::env::current_exe().unwrap().display()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn peer_auth_mock_warden_helper() {
    let Ok(sock) = std::env::var("RVISOR_PA419_WARDEN_SOCKET") else {
        return;
    };
    let journal = std::env::var("RVISOR_PA419_WARDEN_JOURNAL").unwrap();
    run_mock_warden(Path::new(&sock), Path::new(&journal));
}

fn read_warden_frame(conn: &mut UnixStream) -> Option<(FrameHeader, WardenControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    conn.read_exact(&mut hdr_buf).ok()?;
    let hdr = FrameHeader::decode(&hdr_buf).ok()?;
    let mut full = hdr_buf.to_vec();
    full.resize(FrameHeader::WIRE_LEN + hdr.payload_len as usize, 0);
    conn.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    WardenControlMessage::decode_frame(&full).ok()
}

fn run_mock_warden(sock: &Path, journal: &Path) {
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap();
    let (mut conn, _) = listener.accept().unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    let Some((_, WardenControlMessage::StartColdBoot(start))) = read_warden_frame(&mut conn) else {
        return;
    };
    let ready = WardenControlMessage::Ready;
    let _ = conn.write_all(&ready.encode_frame(1).unwrap());

    let max_exec_version: u16 = std::env::var("RVISOR_PA419_MOCK_EXEC_VERSION")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(PROTOCOL_VERSION);
    let extra_bytes_file = std::env::var("RVISOR_PA419_EXTRA_BYTES_FILE").ok();
    let journal_exit = journal.to_path_buf();

    thread::spawn(move || {
        let mut dispatches_without_reply = 0usize;
        let mut bump_count = 0usize;
        while let Ok((mut peer, _)) = listener.accept() {
            let Some((
                hello,
                WardenControlMessage::Hello {
                    max_protocol_version,
                    ..
                },
            )) = read_warden_frame(&mut peer)
            else {
                continue;
            };
            let version = max_protocol_version.min(max_exec_version);
            let ready = WardenControlMessage::Ready.encode_frame(0).unwrap();
            let ack = WardenControlMessage::HelloAck {
                negotiated_protocol_version: version,
            };
            peer.write_all(&ready).unwrap();
            peer.write_all(
                &ack.encode_frame_with_version(PROTOCOL_VERSION, hello.correlation_id)
                    .unwrap(),
            )
            .unwrap();
            if version < PROTOCOL_VERSION {
                let _ = peer.set_read_timeout(Some(Duration::from_millis(500)));
                let mut probe = [0u8; 1];
                let status = match peer.read(&mut probe) {
                    Ok(0) => "clean-eof",
                    Ok(_) => "unexpected-frame",
                    Err(_) => "timeout-no-frame",
                };
                if let Some(ref path) = extra_bytes_file {
                    let tmp = format!("{path}.tmp");
                    let _ = fs::write(&tmp, status).and_then(|()| fs::rename(&tmp, path));
                }
                continue;
            }
            let Some((hdr, WardenControlMessage::Exec(exec))) = read_warden_frame(&mut peer) else {
                continue;
            };
            let stdout = match exec.argv[0].as_str() {
                "disconnect-after-dispatch" => {
                    dispatches_without_reply += 1;
                    continue;
                }
                "dispatch-count" => dispatches_without_reply.to_string().into_bytes(),
                "bump" => {
                    bump_count += 1;
                    bump_count.to_string().into_bytes()
                }
                "bump-count" => bump_count.to_string().into_bytes(),
                "timeout-now" => {
                    let timed_out = WardenControlMessage::ExecResult(
                        rvisor_protocol::WardenExecResult::Failed {
                            code: -110,
                            message: "sandbox exec: timed out".into(),
                        },
                    );
                    let _ = peer.write_all(
                        &timed_out
                            .encode_frame_with_version(version, hdr.correlation_id)
                            .unwrap(),
                    );
                    continue;
                }
                "hang-exec" => {
                    thread::spawn(move || {
                        let mut b = [0u8; 1];
                        let _ = peer.read(&mut b);
                    });
                    continue;
                }
                "hold-exec" => {
                    let ready_path = PathBuf::from(&exec.argv[1]);
                    let release_path = PathBuf::from(&exec.argv[2]);
                    let corr = hdr.correlation_id;
                    thread::spawn(move || {
                        let _ = fs::write(&ready_path, "ready");
                        let deadline = Instant::now() + Duration::from_secs(15);
                        while !release_path.exists() && Instant::now() < deadline {
                            thread::sleep(Duration::from_millis(10));
                        }
                        let result = WardenControlMessage::ExecResult(
                            rvisor_protocol::WardenExecResult::Exited {
                                exit_code: 0,
                                stdout: b"released".to_vec(),
                                stderr: vec![],
                            },
                        );
                        let _ = peer
                            .write_all(&result.encode_frame_with_version(version, corr).unwrap());
                    });
                    continue;
                }
                "exit-mid-exec" => {
                    drop(peer);
                    let rec = ExitRecord {
                        record_version: RECORD_VERSION,
                        job_id: start.job_id,
                        reason: ExitReason::Exited,
                        worker_id: WORKER_ID,
                        epoch: start.epoch,
                        attempt: start.attempt,
                        exit_code: 0,
                        exited_at_unix_ms: 1_700_000_000_000,
                        cpu_usec_total: 0,
                        mem_byte_ms_total: 0,
                    };
                    let _ = fs::write(&journal_exit, rec.encode().unwrap());
                    std::process::exit(0);
                }
                _ => exec.argv.join(" ").into_bytes(),
            };
            // Exercise lifecycle broadcasts and unrelated correlations interleaved with the reply.
            peer.write_all(&ready).unwrap();
            let stray =
                WardenControlMessage::ExecResult(rvisor_protocol::WardenExecResult::Failed {
                    code: -5,
                    message: "unrelated exec response".into(),
                });
            peer.write_all(
                &stray
                    .encode_frame_with_version(version, hdr.correlation_id + 1)
                    .unwrap(),
            )
            .unwrap();
            let result =
                WardenControlMessage::ExecResult(rvisor_protocol::WardenExecResult::Exited {
                    exit_code: 17,
                    stdout,
                    stderr: exec.workdir.unwrap_or_default().into_bytes(),
                });
            peer.write_all(
                &result
                    .encode_frame_with_version(version, hdr.correlation_id)
                    .unwrap(),
            )
            .unwrap();
        }
    });
    let mut negotiated = PROTOCOL_VERSION;
    while let Some((hdr, msg)) = read_warden_frame(&mut conn) {
        match msg {
            WardenControlMessage::Hello {
                max_protocol_version,
                ..
            } => {
                negotiated = max_protocol_version.min(PROTOCOL_VERSION);
                let ack = WardenControlMessage::HelloAck {
                    negotiated_protocol_version: negotiated,
                };
                let _ = conn.write_all(
                    &ack.encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            WardenControlMessage::Snapshot(snap) => {
                let committed = WardenControlMessage::SnapshotCommitted(WardenSnapshotCommitted {
                    manifest: BlobId::new(
                        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                        [0x55; 32],
                    ),
                    captured_parts: snap.parts,
                    bytes_written: 4096,
                });
                let _ = conn.write_all(
                    &committed
                        .encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            WardenControlMessage::QueryStatus => {
                let status = WardenControlMessage::Status(WardenStatus::Running);
                let _ = conn.write_all(
                    &status
                        .encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            WardenControlMessage::Terminate(_) => {
                let rec = ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: start.job_id,
                    reason: ExitReason::Killed,
                    worker_id: WORKER_ID,
                    epoch: start.epoch,
                    attempt: start.attempt,
                    exit_code: -9,
                    exited_at_unix_ms: 1_700_000_000_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                };
                let _ = fs::write(journal, rec.encode().unwrap());
                let exited = WardenControlMessage::Exited(rec);
                let _ = conn.write_all(
                    &exited
                        .encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
                return;
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Worker harness + helpers
// ---------------------------------------------------------------------------

struct Worker {
    _child: ChildGuard,
    cp: TcpStream,
    listen: SocketAddr,
}

fn read_msg(s: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    s.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode_worker(&hdr).unwrap();
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    s.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).unwrap();
    Some((h.correlation_id, msg))
}

fn send_msg(s: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    s.write_all(
        &msg.encode_frame_with_version(PROTOCOL_VERSION, corr)
            .unwrap(),
    )
    .unwrap();
}

fn sign_msg(key: &[u8], mut msg: WorkerMessage) -> WorkerMessage {
    let input = msg.peer_auth_input().unwrap();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), &input);
    assert!(msg.set_peer_auth(tag.as_ref().try_into().unwrap()));
    msg
}

fn start_worker(tmp: &TempDir, cp: &TcpListener, warden: &Path, extra: &[&str]) -> Worker {
    let addr_file = tmp.0.join("worker.addr");
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
        .arg("--control-plane")
        .arg(cp.local_addr().unwrap().to_string())
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--blob-dir")
        .arg(tmp.0.join("blobs"))
        .arg("--journal-dir")
        .arg(tmp.0.join("journal"))
        .arg("--warden-bin")
        .arg(warden)
        .arg("--addr-file")
        .arg(&addr_file)
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let child = ChildGuard(child);
    cp.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + WAIT;
    let mut conn = loop {
        match cp.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("worker did not join: {e}"),
        }
    };
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(WAIT)).unwrap();
    let (corr, join) = read_msg(&mut conn).unwrap();
    assert!(matches!(join, WorkerMessage::JoinRequest(_)));
    send_msg(
        &mut conn,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: WORKER_ID,
            lease_term: LEASE,
            lease_duration_ms: 120_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x24; 32],
            telemetry_interval_ms: 500,
        }),
        corr,
    );
    let deadline = Instant::now() + WAIT;
    let listen = loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && let Ok(a) = s.trim().parse()
        {
            break a;
        }
        assert!(Instant::now() < deadline, "no addr file");
        thread::sleep(Duration::from_millis(10));
    };
    Worker {
        _child: child,
        cp: conn,
        listen,
    }
}

impl Worker {
    fn next_non_telemetry(&mut self) -> WorkerMessage {
        loop {
            let (_, msg) = read_msg(&mut self.cp).expect("control-plane session ended");
            if !matches!(
                msg,
                WorkerMessage::TelemetryBatch(_) | WorkerMessage::LeaseRenewRequest(_)
            ) {
                return msg;
            }
        }
    }

    fn spawn(&mut self, job_id: JobId) {
        let mut request_id = [0u8; 16];
        request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id,
            job_id,
            attempt: Attempt(1),
            epoch: EPOCH,
            source: SpawnSource::ColdBoot {
                spec: BlobId::new(
                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                    [0xAA; 32],
                ),
            },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 10,
                memory_mib: 1,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 1,
            environment_id: 0,
            mesh_ids: [0; 4],
        };
        send_msg(
            &mut self.cp,
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LEADER,
                lease_term: LEASE,
                items: vec![item],
            }),
            job_id.sequence,
        );
        match self.next_non_telemetry() {
            WorkerMessage::SpawnAdmitReply(r) => assert_eq!(r.decision, AdmitDecision::Admitted),
            other => panic!("expected SpawnAdmitReply, got {other:?}"),
        }
        match self.next_non_telemetry() {
            WorkerMessage::SpawnReadyEvent(ev) => {
                assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }), "{ev:?}")
            }
            other => panic!("expected SpawnReadyEvent, got {other:?}"),
        }
    }

    fn wait_exit(&mut self, job_id: JobId) -> ExitRecord {
        loop {
            if let WorkerMessage::ExitReport(rep) = self.next_non_telemetry()
                && rep.record.job_id == job_id
            {
                send_msg(
                    &mut self.cp,
                    &WorkerMessage::ExitAck {
                        job_id,
                        attempt: rep.record.attempt,
                        epoch: rep.record.epoch,
                    },
                    0,
                );
                return rep.record;
            }
        }
    }

    fn rpc(&self, msg: WorkerMessage) -> WorkerMessage {
        let mut s = TcpStream::connect(self.listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 17);
        let (corr, reply) = read_msg(&mut s).expect("worker closed without reply");
        assert_eq!(corr, 17);
        reply
    }
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn fresh_request_id(seq: &std::sync::atomic::AtomicU64) -> rvisor_protocol::RequestId {
    let n = seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&n.to_le_bytes());
    id
}

#[test]
fn keyed_exec_authenticates_command_and_fences_placement_before_warden_dispatch() {
    use rvisor_protocol::{WardenExec, WardenExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);
    let seq = std::sync::atomic::AtomicU64::new(1);
    let make_req = || WorkerExecRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        request_id: fresh_request_id(&seq),
        issued_unix_ms: now_unix_ms(),
        auth: [0; 32],
        exec: WardenExec {
            argv: vec!["/bin/sh".into(), "arg".into()],
            env: vec![("X".into(), "value".into())],
            workdir: Some("/chosen".into()),
            timeout_ms: 2000,
        },
    };
    let sign = |r| sign_msg(PEER_KEY, WorkerMessage::ExecRequest(r));
    let result = |msg| match w.rpc(msg) {
        WorkerMessage::ExecResponse(r) => r.result,
        other => panic!("expected exec response, got {other:?}"),
    };
    let failure = |msg, expected| {
        assert!(matches!(result(msg), WardenExecResult::Failed { code, .. } if code == expected));
    };
    failure(WorkerMessage::ExecRequest(make_req()), -3);
    let mut forged = sign(make_req());
    if let WorkerMessage::ExecRequest(r) = &mut forged {
        r.exec.argv[1] = "tampered".into();
    }
    failure(forged, -3);
    failure(
        sign(WorkerExecRequest {
            lease_term: LeaseTerm(0),
            ..make_req()
        }),
        -3,
    );
    failure(
        sign(WorkerExecRequest {
            leader_term: LeaderTerm(0),
            ..make_req()
        }),
        -116,
    );
    failure(
        sign(WorkerExecRequest {
            epoch: PlacementEpoch(0),
            ..make_req()
        }),
        -116,
    );
    failure(
        sign(WorkerExecRequest {
            job_id: JobId::new(0, 2),
            ..make_req()
        }),
        -3,
    );
    assert_eq!(
        result(sign(make_req())),
        WardenExecResult::Exited {
            exit_code: 17,
            stdout: b"/bin/sh arg".to_vec(),
            stderr: b"/chosen".to_vec(),
        }
    );

    let exec_command = |name: &str| {
        let mut r = make_req();
        r.exec.argv = vec![name.into()];
        sign(r)
    };
    failure(exec_command("disconnect-after-dispatch"), -5);
    assert!(
        matches!(result(exec_command("dispatch-count")), WardenExecResult::Exited { stdout, .. } if stdout == b"1")
    );

    let terminate = WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
        req: TerminateRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job,
            epoch: EPOCH,
            grace_ms: 0,
        },
        auth: [0; 32],
    });
    assert!(matches!(
        w.rpc(sign_msg(PEER_KEY, terminate)),
        WorkerMessage::TerminateResponse(_)
    ));
    w.wait_exit(job);
    assert!(
        matches!(w.rpc(sign(make_req())), WorkerMessage::ExecResponse(r)
        if matches!(r.result, WardenExecResult::Failed {code: -3, ..}))
    );
}

#[test]
fn exec_replay_guard_rejects_duplicate_out_of_window_and_preserves_id_on_bad_mac() {
    use rvisor_protocol::{
        EXEC_REQUEST_WINDOW_MS, WardenExec, WardenExecResult, WorkerExecRequest,
    };

    let tmp = TempDir::new("rv-exec-replay");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);

    let seq = std::sync::atomic::AtomicU64::new(100);
    let make_req = |cmd: &str, id: [u8; 16], issued: u64| WorkerExecRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        request_id: id,
        issued_unix_ms: issued,
        auth: [0; 32],
        exec: WardenExec {
            argv: vec![cmd.into()],
            env: vec![],
            workdir: None,
            timeout_ms: 2000,
        },
    };
    let sign = |r| sign_msg(PEER_KEY, WorkerMessage::ExecRequest(r));
    let exec_result = |msg| match w.rpc(msg) {
        WorkerMessage::ExecResponse(r) => r.result,
        other => panic!("expected exec response, got {other:?}"),
    };

    // 1. Capture an authenticated exec frame and send it twice byte-for-byte:
    // (a) a second write on the same connection gets no second execution (worker closes after 1 reply),
    // (b) reconnecting and resending the identical bytes is refused with -74 and runs once total.
    let id1 = fresh_request_id(&seq);
    let signed = sign(make_req("bump", id1, now_unix_ms()));
    let wire_bytes = signed
        .encode_frame_with_version(PROTOCOL_VERSION, 77)
        .unwrap();

    let mut conn = TcpStream::connect(w.listen).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    conn.write_all(&wire_bytes).unwrap();
    let (_, first_reply) = read_msg(&mut conn).expect("first exec reply");
    assert!(matches!(
        first_reply,
        WorkerMessage::ExecResponse(r)
            if matches!(r.result, WardenExecResult::Exited { ref stdout, .. } if stdout == b"1")
    ));
    // (a) Same connection: resending the exact frame must not run a second time.
    let _ = conn.write_all(&wire_bytes);
    assert!(read_msg(&mut conn).is_none());

    // (b) New connection: replaying the exact captured frame bytes is rejected with -74.
    let mut conn2 = TcpStream::connect(w.listen).unwrap();
    conn2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    conn2.write_all(&wire_bytes).unwrap();
    let (_, replay_reply) = read_msg(&mut conn2).expect("replay reply");
    assert!(matches!(
        replay_reply,
        WorkerMessage::ExecResponse(r)
            if matches!(
                r.result,
                WardenExecResult::Failed { code: -74, ref message }
                    if message == "duplicate exec request"
            )
    ));

    // Confirm side effect happened strictly once.
    let count = exec_result(sign(make_req(
        "bump-count",
        fresh_request_id(&seq),
        now_unix_ms(),
    )));
    assert!(matches!(count, WardenExecResult::Exited { ref stdout, .. } if stdout == b"1"));

    // 2. Out-of-window issued_unix_ms (both too old and too far in the future) is refused (-74).
    let now = now_unix_ms();
    for bad_ts in [
        now.saturating_sub(EXEC_REQUEST_WINDOW_MS + 5_000),
        now + EXEC_REQUEST_WINDOW_MS + 5_000,
    ] {
        let res = exec_result(sign(make_req("bump", fresh_request_id(&seq), bad_ts)));
        assert!(matches!(
            res,
            WardenExecResult::Failed { code: -74, ref message }
                if message == "exec request outside the accepted time window"
        ));
    }

    // 3. A bad MAC with id X must NOT consume X: the same id with a good MAC runs.
    let id_reuse = fresh_request_id(&seq);
    let ts = now_unix_ms();
    let bad_mac_req = WorkerMessage::ExecRequest(WorkerExecRequest {
        auth: [0xEE; 32],
        ..make_req("bump", id_reuse, ts)
    });
    assert!(matches!(
        exec_result(bad_mac_req),
        WardenExecResult::Failed { code: -3, .. }
    ));
    let good_mac_res = exec_result(sign(make_req("bump", id_reuse, ts)));
    assert!(
        matches!(good_mac_res, WardenExecResult::Exited { ref stdout, .. } if stdout == b"2"),
        "bad MAC must not consume request_id; got {good_mac_res:?}"
    );
}

#[test]
fn exec_replay_cache_full_refuses_busy_without_evicting_and_admits_after_expiry() {
    use rvisor_protocol::EXEC_REQUEST_WINDOW_MS;
    use rvisor_worker::worker::{ExecReplayCache, ExecReplayError};

    let mut cache = ExecReplayCache::with_capacity_and_window(2, EXEC_REQUEST_WINDOW_MS);
    let job = JobId::new(0, 1);
    let t0 = 1_700_000_000_000u64;
    let id1 = [1u8; 16];
    let id2 = [2u8; 16];
    let id3 = [3u8; 16];

    assert_eq!(cache.check_and_insert(job, EPOCH, id1, t0, t0), Ok(()));
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id2, t0 + 10, t0 + 10),
        Ok(())
    );
    assert_eq!(cache.len(), 2);

    // Full of live entries -> Busy without evicting id1 or id2.
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id3, t0 + 20, t0 + 20),
        Err(ExecReplayError::Busy)
    );
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id1, t0, t0 + 20),
        Err(ExecReplayError::Duplicate)
    );
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id2, t0 + 10, t0 + 20),
        Err(ExecReplayError::Duplicate)
    );

    // At exact expiry of id1 (t0 + window), id1 is still in window and must remain cached.
    let at_id1_edge = t0 + EXEC_REQUEST_WINDOW_MS;
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id1, t0, at_id1_edge),
        Err(ExecReplayError::Duplicate)
    );
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id3, at_id1_edge, at_id1_edge),
        Err(ExecReplayError::Busy)
    );

    // 1 ms past id1's expiry, id1 ages out and id3 is admitted while id2 stays live.
    let after_id1 = at_id1_edge + 1;
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id3, after_id1, after_id1),
        Ok(())
    );
    assert_eq!(cache.len(), 2);
    assert_eq!(
        cache.check_and_insert(job, EPOCH, id2, t0 + 10, after_id1),
        Err(ExecReplayError::Duplicate)
    );
}

#[test]
fn exec_refuses_older_warden_at_hello_v2_without_sending_exec_payload() {
    use rvisor_protocol::{WardenExec, WardenExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec-v2-warden");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let probe_file = tmp.0.join("after_hello.txt");
    let warden = mock_warden_launcher_with_env(
        &tmp.0,
        &[
            ("RVISOR_PA419_MOCK_EXEC_VERSION", "2"),
            (
                "RVISOR_PA419_EXTRA_BYTES_FILE",
                probe_file.to_str().unwrap(),
            ),
        ],
    );
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &warden,
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);

    let req = WorkerExecRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        request_id: [0x5A; 16],
        issued_unix_ms: now_unix_ms(),
        auth: [0; 32],
        exec: WardenExec {
            argv: vec!["/bin/true".into()],
            env: vec![],
            workdir: None,
            timeout_ms: 2000,
        },
    };
    let reply = w.rpc(sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req)));
    assert!(
        matches!(
            reply,
            WorkerMessage::ExecResponse(ref r)
                if matches!(r.result, WardenExecResult::Failed { code: -95, .. })
        ),
        "expected -95 for v2 warden, got {reply:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while !probe_file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let observed = fs::read_to_string(&probe_file).expect("mock warden wrote post-hello status");
    assert_eq!(
        observed, "clean-eof",
        "worker must close without sending Msg::Exec after HelloAck(2)"
    );
}

#[test]
fn exec_per_job_cap_limits_one_sandbox_without_starving_another() {
    use rvisor_protocol::{WardenExec, WardenExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec-per-job");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job1 = JobId::new(0, 1);
    let job2 = JobId::new(0, 2);
    w.spawn(job1);
    w.spawn(job2);

    let seq = std::sync::atomic::AtomicU64::new(700);
    let listen = w.listen;
    let send_exec = |job_id: JobId, argv: Vec<String>, timeout_ms: u64| {
        let req = WorkerExecRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id,
            epoch: EPOCH,
            request_id: fresh_request_id(&seq),
            issued_unix_ms: now_unix_ms(),
            auth: [0; 32],
            exec: WardenExec {
                argv,
                env: vec![],
                workdir: None,
                timeout_ms,
            },
        };
        let msg = sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req));
        let mut s = TcpStream::connect(listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 77);
        match read_msg(&mut s).expect("exec reply").1 {
            WorkerMessage::ExecResponse(r) => r.result,
            other => panic!("expected exec response, got {other:?}"),
        }
    };

    let release_file = tmp.0.join("release");
    let mut ready_files = Vec::new();
    let mut holders = Vec::new();
    for i in 0..4 {
        let ready = tmp.0.join(format!("ready-{i}"));
        let release = release_file.clone();
        ready_files.push(ready.clone());
        let id = fresh_request_id(&seq);
        let req = WorkerExecRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job1,
            epoch: EPOCH,
            request_id: id,
            issued_unix_ms: now_unix_ms(),
            auth: [0; 32],
            exec: WardenExec {
                argv: vec![
                    "hold-exec".into(),
                    ready.to_str().unwrap().into(),
                    release.to_str().unwrap().into(),
                ],
                env: vec![],
                workdir: None,
                timeout_ms: 10_000,
            },
        };
        let msg = sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req));
        holders.push(thread::spawn(move || {
            let mut s = TcpStream::connect(listen).unwrap();
            s.set_read_timeout(Some(WAIT)).unwrap();
            send_msg(&mut s, &msg, 77);
            match read_msg(&mut s).expect("held exec reply").1 {
                WorkerMessage::ExecResponse(r) => r.result,
                other => panic!("expected exec response, got {other:?}"),
            }
        }));
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    for ready in &ready_files {
        while !ready.exists() {
            assert!(
                Instant::now() < deadline,
                "holder did not reach mock warden"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    // 5th exec on job1 is refused with -16 (per-job cap = 4).
    let fifth = send_exec(job1, vec!["bump".into()], 2000);
    assert!(
        matches!(fifth, WardenExecResult::Failed { code: -16, .. }),
        "expected -16 on 5th concurrent exec for job1, got {fifth:?}"
    );

    // Another job on the same worker still gets a slot.
    let other = send_exec(job2, vec!["bump".into()], 2000);
    assert!(
        matches!(other, WardenExecResult::Exited { exit_code: 17, ref stdout, .. } if stdout == b"1"),
        "expected job2 exec to succeed while job1 holds 4 slots, got {other:?}"
    );

    // Release the 4 held execs and verify job1's slots are freed.
    fs::write(&release_file, "go").unwrap();
    for h in holders {
        let res = h.join().unwrap();
        assert!(
            matches!(res, WardenExecResult::Exited { exit_code: 0, .. }),
            "expected held exec to complete, got {res:?}"
        );
    }
    let after = send_exec(job1, vec!["bump".into()], 2000);
    assert!(
        matches!(after, WardenExecResult::Exited { exit_code: 17, .. }),
        "expected job1 slot to be reusable after release, got {after:?}"
    );
}

#[test]
fn exec_timeout_releases_worker_slots_and_mid_exec_exit_maps_to_esrch() {
    use rvisor_protocol::{WardenExec, WardenExecResult, WorkerExecRequest};

    let tmp = TempDir::new("rv-exec-slots");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, PEER_KEY).unwrap();
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &mock_warden_launcher(&tmp.0),
        &["--peer-key-file", key_file.to_str().unwrap()],
    );
    let job = JobId::new(0, 1);
    w.spawn(job);

    let seq = std::sync::atomic::AtomicU64::new(500);
    let run_cmd = |cmd: &str, timeout_ms: u64| {
        let req = WorkerExecRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job,
            epoch: EPOCH,
            request_id: fresh_request_id(&seq),
            issued_unix_ms: now_unix_ms(),
            auth: [0; 32],
            exec: WardenExec {
                argv: vec![cmd.into()],
                env: vec![],
                workdir: None,
                timeout_ms,
            },
        };
        match w.rpc(sign_msg(PEER_KEY, WorkerMessage::ExecRequest(req))) {
            WorkerMessage::ExecResponse(r) => r.result,
            other => panic!("expected exec response, got {other:?}"),
        }
    };

    // Run 10 (> MAX_CONCURRENT_EXECS = 8) timed-out execs in sequence, plus one transport-level hang timeout.
    for _ in 0..10 {
        assert!(matches!(
            run_cmd("timeout-now", 200),
            WardenExecResult::Failed { code: -110, .. }
        ));
    }
    assert!(matches!(
        run_cmd("hang-exec", 50),
        WardenExecResult::Failed { code: -110, .. }
    ));
    // All slots must be released: a normal exec still succeeds.
    assert!(matches!(
        run_cmd("bump", 2000),
        WardenExecResult::Exited { exit_code: 17, .. }
    ));

    // When the warden exits in the middle of an exec, worker maps disconnect to -3 (not -5).
    let mid_exit = run_cmd("exit-mid-exec", 2000);
    assert!(
        matches!(mid_exit, WardenExecResult::Failed { code: -3, .. }),
        "expected -3 when sandbox exits mid-exec, got {mid_exit:?}"
    );
}

#[test]
fn keyed_worker_rejects_unauthenticated_and_tampered_terminate_and_snapshot() {
    let tmp = TempDir::new("rvisor-pa419-keyed");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, [PEER_KEY, b"\n"].concat()).unwrap();
    let warden = mock_warden_launcher(&tmp.0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &warden,
        &["--peer-key-file", key_file.to_str().unwrap()],
    );

    let job = JobId::new(0, 1);
    w.spawn(job);

    let term_req = TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 500,
    };

    // 1. Plain unauthenticated TerminateRequest (valid terms AND stale-leader oracle probe) -> NotFound.
    for req in [
        term_req,
        TerminateRequest {
            leader_term: LeaderTerm(0),
            ..term_req
        },
    ] {
        match w.rpc(WorkerMessage::TerminateRequest(req)) {
            WorkerMessage::TerminateResponse(r) => {
                assert_eq!(r.job_id, job);
                assert_eq!(
                    r.status,
                    TerminateStatus::NotFound,
                    "unauthenticated TerminateRequest must return NotFound, never StaleTerm or Delivered"
                );
            }
            other => panic!("expected TerminateResponse, got {other:?}"),
        }
    }

    // 2. AuthenticatedTerminateRequest with zero MAC, wrong key, or tampered fields -> NotFound.
    let unsigned_term =
        WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
            req: term_req,
            auth: [0; 32],
        });
    let wrong_key_term = sign_msg(b"wrong-key", unsigned_term.clone());
    let good_term = sign_msg(PEER_KEY, unsigned_term.clone());
    let mut tampered_job = good_term.clone();
    if let WorkerMessage::AuthenticatedTerminateRequest(m) = &mut tampered_job {
        m.req.job_id = JobId::new(0, 2);
    }
    let mut tampered_grace = good_term.clone();
    if let WorkerMessage::AuthenticatedTerminateRequest(m) = &mut tampered_grace {
        m.req.grace_ms = 0;
    }

    for bad in [unsigned_term, wrong_key_term, tampered_job, tampered_grace] {
        match w.rpc(bad) {
            WorkerMessage::TerminateResponse(r) => {
                assert_eq!(r.status, TerminateStatus::NotFound);
            }
            other => panic!("expected TerminateResponse, got {other:?}"),
        }
    }

    // 3. Plain unauthenticated SnapshotRequest (valid terms AND stale-leader oracle probe) -> NotFound.
    let snap_req = SnapshotRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    };
    for req in [
        snap_req,
        SnapshotRequest {
            leader_term: LeaderTerm(0),
            ..snap_req
        },
    ] {
        match w.rpc(WorkerMessage::SnapshotRequest(req)) {
            WorkerMessage::SnapshotResponse(r) => {
                assert_eq!(r.job_id, job);
                assert_eq!(r.epoch, EPOCH);
                assert_eq!(
                    r.status,
                    SnapshotStatus::NotFound,
                    "unauthenticated SnapshotRequest must return NotFound, never StaleTerm or Committed"
                );
            }
            other => panic!("expected SnapshotResponse, got {other:?}"),
        }
    }

    // 4. AuthenticatedSnapshotRequest with zero MAC, wrong key, or tampered fields -> NotFound.
    let unsigned_snap = WorkerMessage::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
        req: snap_req,
        auth: [0; 32],
    });
    let wrong_key_snap = sign_msg(b"wrong-key", unsigned_snap.clone());
    let good_snap = sign_msg(PEER_KEY, unsigned_snap.clone());
    let mut tampered_snap = good_snap.clone();
    if let WorkerMessage::AuthenticatedSnapshotRequest(m) = &mut tampered_snap {
        m.req.mode = SnapshotMode::Stop;
    }
    for bad in [unsigned_snap, wrong_key_snap, tampered_snap] {
        match w.rpc(bad) {
            WorkerMessage::SnapshotResponse(r) => {
                assert_eq!(r.status, SnapshotStatus::NotFound);
            }
            other => panic!("expected SnapshotResponse, got {other:?}"),
        }
    }

    // 5. Properly signed AuthenticatedSnapshotRequest commits the snapshot (proving job stayed alive!).
    match w.rpc(good_snap) {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.job_id, job);
            assert_eq!(r.epoch, EPOCH);
            assert_eq!(r.status, SnapshotStatus::Committed, "{r:?}");
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    // 6. Properly signed AuthenticatedTerminateRequest delivers terminate and exits the job.
    match w.rpc(good_term) {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.job_id, job);
            assert_eq!(r.status, TerminateStatus::Delivered);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }
    let rec = w.wait_exit(job);
    assert_eq!(rec.reason, ExitReason::Killed);
}

#[test]
fn unkeyed_worker_serves_loopback_plain_terminate_and_snapshot() {
    let tmp = TempDir::new("rvisor-pa419-unkeyed");
    let warden = mock_warden_launcher(&tmp.0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(&tmp, &cp, &warden, &[]);

    let job = JobId::new(0, 1);
    w.spawn(job);

    // Loopback plain SnapshotRequest succeeds.
    let snap = SnapshotRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    };
    match w.rpc(WorkerMessage::SnapshotRequest(snap)) {
        WorkerMessage::SnapshotResponse(r) => {
            assert_eq!(r.status, SnapshotStatus::Committed, "{r:?}");
        }
        other => panic!("expected SnapshotResponse, got {other:?}"),
    }

    // Loopback plain TerminateRequest succeeds.
    let term = TerminateRequest {
        leader_term: LEADER,
        lease_term: LEASE,
        job_id: job,
        epoch: EPOCH,
        grace_ms: 500,
    };
    match w.rpc(WorkerMessage::TerminateRequest(term)) {
        WorkerMessage::TerminateResponse(r) => {
            assert_eq!(r.status, TerminateStatus::Delivered);
        }
        other => panic!("expected TerminateResponse, got {other:?}"),
    }
    let rec = w.wait_exit(job);
    assert_eq!(rec.reason, ExitReason::Killed);
}

fn start_api(w: &Worker, log: SharedShardLog, peer_key: Option<&[u8]>) -> (ApiServer, String) {
    log.register_worker(WorkerSummary {
        worker_id: WORKER_ID,
        identity: "w".into(),
        listen_addr: w.listen.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LEASE,
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 8192,
        free_memory_mib: 8192,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard))
        .unwrap();
    let api_key = tenants.issue_api_key(1, "k1").unwrap().plaintext_key;
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_tenants(tenants)
            .with_peer_key(peer_key.map(<[u8]>::to_vec)),
    )
    .unwrap();
    (api, api_key)
}

fn http_post(addr: SocketAddr, path: &str, api_key: &str, body: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: t\r\nAuthorization: Bearer {api_key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = Vec::new();
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    (status, text)
}

#[test]
fn api_with_peer_key_terminates_keyed_worker_and_wrong_key_cannot() {
    let tmp = TempDir::new("rvisor-pa419-api");
    let key_file = tmp.0.join("peer.key");
    fs::write(&key_file, [PEER_KEY, b"\n"].concat()).unwrap();
    let warden = mock_warden_launcher(&tmp.0);
    let cp = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut w = start_worker(
        &tmp,
        &cp,
        &warden,
        &["--peer-key-file", key_file.to_str().unwrap()],
    );

    let log = SharedShardLog::new(ShardLog::in_memory(0, LEADER));
    let (good_api, good_key) = start_api(&w, log.clone(), Some(PEER_KEY));
    let (bad_api, bad_key) = start_api(&w, log.clone(), Some(b"wrong-key"));
    let (unkeyed_api, unkeyed_key) = start_api(&w, log.clone(), None);

    // Create a sandbox via the API so the log has a create record, then record placement and spawn it.
    let (create_status, create_raw) = http_post(
        good_api.local_addr(),
        "/v1/sandboxes",
        &good_key,
        r#"{"image":"test"}"#,
    );
    assert_eq!(create_status, 201, "{create_raw}");
    let job = JobId::new(0, 1);
    log.append_placement(
        LEADER,
        PlacementRecord::assigned(job, WORKER_ID, Attempt(1), EPOCH, 0, 0, 1_000),
    )
    .unwrap();
    w.spawn(job);

    // Wrong-key and unkeyed APIs cannot terminate the job on the keyed worker.
    for (api, key) in [(&bad_api, &bad_key), (&unkeyed_api, &unkeyed_key)] {
        let (st, raw) = http_post(
            api.local_addr(),
            "/v1/sandboxes/job-0000000000000001/terminate",
            key,
            r#"{"grace_ms":500}"#,
        );
        assert_ne!(
            st, 200,
            "unauthenticated or wrong-key API must not terminate keyed worker: {raw}"
        );
    }

    // Matching-key API terminates the job cleanly.
    let (st, raw) = http_post(
        good_api.local_addr(),
        "/v1/sandboxes/job-0000000000000001/terminate",
        &good_key,
        r#"{"grace_ms":500}"#,
    );
    assert_eq!(st, 200, "{raw}");
    let rec = w.wait_exit(job);
    assert_eq!(rec.reason, ExitReason::Killed);
}
