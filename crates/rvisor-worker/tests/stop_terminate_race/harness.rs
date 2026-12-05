use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    AdmitDecision, Attempt, BlobClass, BlobId, BlobTag, ExitRecord, FrameHeader, HashAlgorithm,
    JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION,
    PlacementEpoch, ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode, SpawnSource, WorkerMessage,
};

pub(crate) fn new_temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

pub(crate) struct ChildGuard(Option<Child>);

impl ChildGuard {
    pub(crate) fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child");
        Self(Some(child))
    }

    pub(crate) fn kill_and_reap(&mut self) {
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

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn write_fake_warden_launcher(
    dir: &Path,
    mode: &str,
    rendezvous_sock: Option<&Path>,
) -> PathBuf {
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

pub(crate) fn write_exit_journal_atomic(path: &Path, rec: &ExitRecord) {
    let tmp = path.with_extension("tmp");
    let buf = rec.encode().expect("encode exit record");
    fs::write(&tmp, buf).expect("write exit journal tmp");
    fs::rename(&tmp, path).expect("rename exit journal");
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

pub(crate) fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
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

pub(crate) fn write_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    stream
        .write_all(&msg.encode_frame(corr).unwrap())
        .expect("write WorkerMessage");
}

pub(crate) fn spawn_and_join_worker(
    tmp: &tempfile::TempDir,
    launcher: &Path,
) -> (ChildGuard, TcpStream, SocketAddr, LeaseTerm) {
    let cp_listener = TcpListener::bind("127.0.0.1:0").expect("bind fake cp");
    let cp_addr = cp_listener.local_addr().unwrap();

    let journal_dir = tmp.path().join("journal");
    let blob_dir = tmp.path().join("blobs");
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

pub(crate) fn accept_join(cp_listener: &TcpListener) -> (TcpStream, SocketAddr, LeaseTerm) {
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

pub(crate) fn spawn_job(cp_stream: &mut TcpStream, lease_term: LeaseTerm, job_id: JobId) {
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
            sealed_secrets: Vec::new(),
            vivid_cpu_tag: None,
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

pub(crate) fn send_inbound(addr: SocketAddr, msg: &WorkerMessage, corr: u64) -> WorkerMessage {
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
