use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process_group};
use rvisor_blob::{BlobId, LocalDirStore};
use rvisor_image::{ImageBuildSpec, ImageConfig, IngestOptions, ingest_build_context, ingest_dir};
use rvisor_protocol::{
    AdmitDecision, Attempt, ExitRecord, ExitReport, FrameHeader, JobId, JobLimits, JobRuntime,
    JoinResponse, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome,
    RuntimeControlMessage, RuntimeTerminate, SpawnBatch, SpawnItem, SpawnMode, SpawnSource,
    WorkerMessage,
};

const STOP_WAIT: Duration = Duration::from_secs(3);

pub(crate) fn new_temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

pub(crate) struct Stack {
    worker: Option<Child>,
    cp: TcpListener,
    pub(crate) store: LocalDirStore,
    warden_bin: PathBuf,
    pub(crate) tmp: tempfile::TempDir,
}

impl Drop for Stack {
    fn drop(&mut self) {
        if let Ok(entries) = fs::read_dir(self.journal_dir()) {
            for sock in entries.flatten().map(|e| e.path()) {
                if sock.extension().is_some_and(|ext| ext == "sock") {
                    stop_supervisor(&sock);
                }
            }
        }
        if let Some(mut worker) = self.worker.take() {
            let _ = kill_process_group(Pid::from_child(&worker), Signal::KILL);
            let _ = worker.wait();
        }
    }
}

fn stop_supervisor(sock: &Path) {
    let Ok(mut conn) = UnixStream::connect(sock) else {
        return;
    };
    let terminate = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
    let _ = conn.write_all(&terminate.encode_frame(1).unwrap());
    let _ = conn.set_read_timeout(Some(STOP_WAIT));
    let mut reply = [0u8; 256];
    while matches!(conn.read(&mut reply), Ok(n) if n > 0) {}
    drop(conn);
    let _ = wait_until(STOP_WAIT, || (!sock.exists()).then_some(()));
}

impl Stack {
    pub(crate) fn new(prefix: &str) -> Self {
        let tmp = new_temp_dir(prefix);
        let store = LocalDirStore::open(tmp.path().join("blobs")).expect("open blob dir");
        let cp = TcpListener::bind("127.0.0.1:0").expect("bind mock control plane");
        let warden_bin = tmp.path().join("no-warden");
        Self {
            worker: None,
            cp,
            store,
            warden_bin,
            tmp,
        }
    }

    pub(crate) fn with_fake_warden(prefix: &str) -> Self {
        let mut stack = Self::new(prefix);
        stack.warden_bin = write_fake_warden_launcher(stack.tmp.path());
        stack
    }

    pub(crate) fn journal_dir(&self) -> PathBuf {
        self.tmp.path().join("journal")
    }

    pub(crate) fn start_worker(&mut self) {
        assert!(self.worker.is_none(), "previous worker still running");
        let child = Command::new(env!("CARGO_BIN_EXE_rvisor-worker"))
            .arg("--control-plane")
            .arg(self.cp.local_addr().unwrap().to_string())
            .args(["--listen", "127.0.0.1:0", "--blob-dir"])
            .arg(self.tmp.path().join("blobs"))
            .arg("--journal-dir")
            .arg(self.journal_dir())
            .arg("--warden-bin")
            .arg(&self.warden_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .process_group(0)
            .spawn()
            .expect("spawn worker");
        self.worker = Some(child);
    }

    pub(crate) fn crash_worker(&mut self) {
        let mut worker = self.worker.take().expect("worker is running");
        let _ = worker.kill();
        let _ = worker.wait();
    }

    pub(crate) fn join(&self, lease_term: u64, lease_ms: u64, margin_ms: u64) -> TcpStream {
        self.cp.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            match self.cp.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("worker did not connect: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_nodelay(true).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        conn.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        let (hdr, msg) = read_frame(&mut conn);
        assert!(
            matches!(msg, WorkerMessage::JoinRequest(_)),
            "expected JoinRequest, got {msg:?}"
        );
        send_frame(
            &mut conn,
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: PROTOCOL_VERSION,
                worker_id: 1,
                lease_term: LeaseTerm(lease_term),
                lease_duration_ms: lease_ms,
                fence_margin_ms: margin_ms,
                tunnel_key: [0x24; 32],
                telemetry_interval_ms: 500,
            }),
            hdr.correlation_id,
        );
        conn
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn send_frame(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode frame");
    stream.write_all(&frame).expect("write frame");
}

pub(crate) fn read_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    loop {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read header");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
        let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        full.extend_from_slice(&hdr_buf);
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        let (hdr, msg) = WorkerMessage::decode_frame(&full).expect("decode message");
        if matches!(msg, WorkerMessage::TelemetryBatch(_)) {
            continue;
        }
        return (hdr, msg);
    }
}

pub(crate) fn read_exit_report(stream: &mut TcpStream, expected_job: JobId) -> (u64, ExitReport) {
    loop {
        let (hdr, msg) = read_frame(stream);
        if let WorkerMessage::ExitReport(rep) = msg
            && rep.record.job_id == expected_job
        {
            return (hdr.correlation_id, rep);
        }
    }
}

fn build_base_image(store: &LocalDirStore, root: &Path) -> BlobId {
    let base_dir = root.join("base-rootfs");
    fs::create_dir_all(base_dir.join("etc")).expect("mkdir base etc");
    fs::write(base_dir.join("etc/os-release"), b"NAME=rvisor-test-base\n")
        .expect("write os-release");
    ingest_dir(
        store,
        &base_dir,
        ImageConfig {
            env: vec!["BASE_ENV=from-base".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest base image")
    .image_id
}

pub(crate) fn put_run_free_build_spec(store: &LocalDirStore, root: &Path, label: &str) -> BlobId {
    let base_id = build_base_image(store, &root.join(format!("base-{label}")));
    let ctx_dir = root.join(format!("ctx-{label}"));
    fs::create_dir_all(&ctx_dir).expect("mkdir ctx");
    fs::write(
        ctx_dir.join("Dockerfile"),
        "FROM base:test\nCOPY hello.txt /app/hello.txt\nENV BUILT=yes\n",
    )
    .expect("write Dockerfile");
    fs::write(ctx_dir.join("hello.txt"), b"hello-from-image-build").expect("write hello.txt");
    let ctx = ingest_build_context(store, &ctx_dir, &IngestOptions::default())
        .expect("ingest build context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    spec.store(store).expect("store ImageBuildSpec").0
}

pub(crate) fn put_slow_copy_build_spec(store: &LocalDirStore, root: &Path, steps: usize) -> BlobId {
    let base_id = build_base_image(store, &root.join("base-slow"));
    let ctx_dir = root.join("ctx-slow");
    fs::create_dir_all(&ctx_dir).expect("mkdir slow ctx");
    let mut dockerfile = String::from("FROM base:test\n");
    for i in 0..steps {
        dockerfile.push_str(&format!("COPY payload.bin /out/f{i:04}.bin\n"));
    }
    fs::write(ctx_dir.join("Dockerfile"), dockerfile).expect("write slow Dockerfile");
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    fs::write(ctx_dir.join("payload.bin"), payload).expect("write payload.bin");
    let ctx = ingest_build_context(store, &ctx_dir, &IngestOptions::default())
        .expect("ingest slow build context");
    let spec = ImageBuildSpec::new(ctx.image_id).with_stage_base_blob("base:test", base_id);
    spec.store(store).expect("store slow ImageBuildSpec").0
}

pub(crate) fn make_image_build_item(seq: u64, spec: BlobId) -> SpawnItem {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&seq.to_le_bytes());
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id: JobId::new(1, seq),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ImageBuild { spec },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id: 7,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

pub(crate) fn spawn_and_wait_ready(
    conn: &mut TcpStream,
    lease_term: u64,
    corr: u64,
    item: &SpawnItem,
) -> ReadyOutcome {
    send_frame(
        conn,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(lease_term),
            items: vec![item.clone()],
        }),
        corr,
    );
    let mut admitted = false;
    loop {
        let (_, msg) = read_frame(conn);
        match msg {
            WorkerMessage::SpawnAdmitReply(reply) if reply.job_id == item.job_id => {
                assert_eq!(reply.decision, AdmitDecision::Admitted);
                admitted = true;
            }
            WorkerMessage::SpawnReadyEvent(reply) if reply.job_id == item.job_id => {
                assert!(admitted, "SpawnReadyEvent before SpawnAdmitReply");
                return reply.outcome;
            }
            _ => {}
        }
    }
}

pub(crate) fn ack_exit(conn: &mut TcpStream, corr: u64, record: ExitRecord) {
    send_frame(
        conn,
        &WorkerMessage::ExitAck {
            job_id: record.job_id,
            attempt: record.attempt,
            epoch: record.epoch,
        },
        corr,
    );
}

fn write_fake_warden_launcher(dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join("fake-warden.sh");
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         JOURNAL=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --exit-journal) JOURNAL=\"$2\"; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_IMG_DISPATCH_FAKE_WARDEN_SOCK=\"$SOCK\"\n\
         export RVISOR_IMG_DISPATCH_FAKE_WARDEN_JOURNAL=\"$JOURNAL\"\n\
         exec \"{}\" --exact fake_warden_exit_zero_helper --nocapture\n",
        exe.display()
    );
    fs::write(&script_path, script).expect("write fake warden launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}
