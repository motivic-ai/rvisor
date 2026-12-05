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

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm,
    PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, ReadyOutcome, RuntimeControlMessage,
    RuntimeSnapshotCommitted, RuntimeStatus, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    WorkerMessage,
};

pub(crate) const WORKER_ID: u64 = 419;
pub(crate) const LEADER: LeaderTerm = LeaderTerm(5);
pub(crate) const LEASE: LeaseTerm = LeaseTerm(7);
pub(crate) const EPOCH: PlacementEpoch = PlacementEpoch(2);
pub(crate) const WAIT: Duration = Duration::from_secs(15);
pub(crate) const PEER_KEY: &[u8] = b"issue-419-peer-auth-key";

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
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
// Minimal self-invoked mock warden speaking RuntimeControlMessage over UDS.
// ---------------------------------------------------------------------------

pub(crate) fn mock_warden_launcher(dir: &Path) -> PathBuf {
    mock_warden_launcher_with_env(dir, &[])
}

pub(crate) fn mock_warden_launcher_with_env(dir: &Path, extra_env: &[(&str, &str)]) -> PathBuf {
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

pub(crate) fn run_mock_warden_helper() {
    let Ok(sock) = std::env::var("RVISOR_PA419_WARDEN_SOCKET") else {
        return;
    };
    let journal = std::env::var("RVISOR_PA419_WARDEN_JOURNAL").unwrap();
    run_mock_warden(Path::new(&sock), Path::new(&journal));
}

fn read_warden_frame(conn: &mut UnixStream) -> Option<(FrameHeader, RuntimeControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    conn.read_exact(&mut hdr_buf).ok()?;
    let hdr = FrameHeader::decode(&hdr_buf).ok()?;
    let mut full = hdr_buf.to_vec();
    full.resize(FrameHeader::WIRE_LEN + hdr.payload_len as usize, 0);
    conn.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    RuntimeControlMessage::decode_frame(&full).ok()
}

fn run_mock_warden(sock: &Path, journal: &Path) {
    let _ = fs::remove_file(sock);
    let listener = UnixListener::bind(sock).unwrap();
    let (mut conn, _) = listener.accept().unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();

    let Some((_, RuntimeControlMessage::StartColdBoot(start))) = read_warden_frame(&mut conn)
    else {
        return;
    };
    let ready = RuntimeControlMessage::Ready;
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
                RuntimeControlMessage::Hello {
                    max_protocol_version,
                    ..
                },
            )) = read_warden_frame(&mut peer)
            else {
                continue;
            };
            let version = max_protocol_version.min(max_exec_version);
            let ready = RuntimeControlMessage::Ready.encode_frame(0).unwrap();
            let ack = RuntimeControlMessage::HelloAck {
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
            let Some((hdr, RuntimeControlMessage::Exec(exec))) = read_warden_frame(&mut peer)
            else {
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
                    let timed_out = RuntimeControlMessage::ExecResult(
                        rvisor_protocol::RuntimeExecResult::Failed {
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
                        let result = RuntimeControlMessage::ExecResult(
                            rvisor_protocol::RuntimeExecResult::Exited {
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
                RuntimeControlMessage::ExecResult(rvisor_protocol::RuntimeExecResult::Failed {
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
                RuntimeControlMessage::ExecResult(rvisor_protocol::RuntimeExecResult::Exited {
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
            RuntimeControlMessage::Hello {
                max_protocol_version,
                ..
            } => {
                negotiated = max_protocol_version.min(PROTOCOL_VERSION);
                let ack = RuntimeControlMessage::HelloAck {
                    negotiated_protocol_version: negotiated,
                };
                let _ = conn.write_all(
                    &ack.encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            RuntimeControlMessage::Snapshot(snap) => {
                let committed =
                    RuntimeControlMessage::SnapshotCommitted(RuntimeSnapshotCommitted {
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
            RuntimeControlMessage::QueryStatus => {
                let status = RuntimeControlMessage::Status(RuntimeStatus::Running);
                let _ = conn.write_all(
                    &status
                        .encode_frame_with_version(negotiated, hdr.correlation_id)
                        .unwrap(),
                );
            }
            RuntimeControlMessage::Terminate(_) => {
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
                let exited = RuntimeControlMessage::Exited(rec);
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

pub(crate) struct Worker {
    _child: ChildGuard,
    cp: TcpStream,
    pub(crate) listen: SocketAddr,
}

pub(crate) fn read_msg(s: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    s.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).unwrap();
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    s.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).unwrap();
    Some((h.correlation_id, msg))
}

pub(crate) fn send_msg(s: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    s.write_all(
        &msg.encode_frame_with_version(PROTOCOL_VERSION, corr)
            .unwrap(),
    )
    .unwrap();
}

pub(crate) fn sign_msg(key: &[u8], mut msg: WorkerMessage) -> WorkerMessage {
    let input = msg.peer_auth_input().unwrap();
    let tag = ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key), &input);
    assert!(msg.set_peer_auth(tag.as_ref().try_into().unwrap()));
    msg
}

pub(crate) fn start_worker(
    tmp: &TempDir,
    cp: &TcpListener,
    warden: &Path,
    extra: &[&str],
) -> Worker {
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

    pub(crate) fn spawn(&mut self, job_id: JobId) {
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
            runtime: JobRuntime::Warden,
            limits: JobLimits {
                cpu_millis: 10,
                memory_mib: 1,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 1,
            environment_id: 0,
            mesh_ids: [0; 4],
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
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

    pub(crate) fn wait_exit(&mut self, job_id: JobId) -> ExitRecord {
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

    pub(crate) fn rpc(&self, msg: WorkerMessage) -> WorkerMessage {
        let mut s = TcpStream::connect(self.listen).unwrap();
        s.set_read_timeout(Some(WAIT)).unwrap();
        s.set_write_timeout(Some(WAIT)).unwrap();
        send_msg(&mut s, &msg, 17);
        let (corr, reply) = read_msg(&mut s).expect("worker closed without reply");
        assert_eq!(corr, 17);
        reply
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

pub(crate) fn fresh_request_id(seq: &AtomicU64) -> rvisor_protocol::RequestId {
    let n = seq.fetch_add(1, Ordering::Relaxed);
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&n.to_le_bytes());
    id
}
