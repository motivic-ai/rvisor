//! Shared test/benchmark harness for `manifest_spawn` and `manifest_spawn_bench`.

#![allow(dead_code)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, ExitRecord, FrameHeader, JobId, JobLimits, JobRuntime,
    JoinResponse, LeaderTerm, LeaseRenewResponse, LeaseTerm, PlacementEpoch, ReadyOutcome,
    SnapshotMode, SnapshotParts, SnapshotRequest, SnapshotResponse, SpawnBatch, SpawnItem,
    SpawnMode, SpawnSource, TerminateRequest, WorkerMessage,
};
use rvisor_worker::{SnapshotCommittedHook, WorkerConfig};

pub struct TempDir(pub PathBuf, tempfile::TempDir);

impl TempDir {
    pub fn new(prefix: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("{prefix}-"))
            .tempdir()
            .expect("create temp dir");
        let path = dir.path().to_path_buf();
        Self(path, dir)
    }
}

pub fn load_spinloop() -> Vec<u8> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf();
    let dir = std::env::var_os("RVISOR_X86_64_FIXTURES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target/fixtures/x86_64-linux-musl"));
    let built = dir.join("spinloop");
    if built.is_file() {
        return fs::read(&built).expect("read spinloop fixture");
    }
    let tmp = TempDir::new("rvisor-s6-fixture");
    let out = tmp.0.join("spinloop");
    let status = Command::new("rustc")
        .current_dir(&root)
        .args([
            "--edition=2024",
            "--target",
            "x86_64-unknown-linux-musl",
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&out)
        .arg(root.join("fixtures/spinloop.rs"))
        .status()
        .expect("invoke rustc (run `cargo xtask fixtures --arch x86_64`)");
    assert!(status.success(), "building spinloop fixture failed");
    fs::read(&out).expect("read compiled spinloop")
}

pub fn put_spinloop_spec(blob_dir: &Path) -> BlobId {
    let store = LocalDirStore::open(blob_dir).expect("open blob dir");
    let (image, _) = store.put_data(&load_spinloop()).expect("store spinloop");
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["spinloop".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .expect("store cold boot spec");
    spec
}

pub struct ControlPlane {
    conn: TcpStream,
    version: u16,
    pub lease_term: LeaseTerm,
    backlog: Vec<WorkerMessage>,
}

impl ControlPlane {
    pub fn accept(listener: &TcpListener, version: u16) -> Self {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let conn = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("worker never connected: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut cp = Self {
            conn,
            version,
            lease_term: LeaseTerm(1),
            backlog: Vec::new(),
        };
        let (corr, msg) = cp.read();
        assert!(matches!(msg, WorkerMessage::JoinRequest(_)), "{msg:?}");
        cp.send(
            &WorkerMessage::JoinResponse(JoinResponse {
                negotiated_protocol_version: version,
                worker_id: 31,
                lease_term: cp.lease_term,
                lease_duration_ms: 120_000,
                fence_margin_ms: 5_000,
                tunnel_key: [0x31; 32],
                telemetry_interval_ms: 60_000,
            }),
            corr,
        );
        cp
    }

    fn send(&mut self, msg: &WorkerMessage, corr: u64) {
        let frame = msg.encode_frame_with_version(self.version, corr).unwrap();
        self.conn.write_all(&frame).expect("write to worker");
    }

    fn read(&mut self) -> (u64, WorkerMessage) {
        let mut hdr = [0u8; FrameHeader::WIRE_LEN];
        self.conn.read_exact(&mut hdr).expect("read worker header");
        let h = FrameHeader::decode(&hdr).expect("decode worker header");
        let mut frame = hdr.to_vec();
        frame.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
        self.conn
            .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
            .expect("read worker payload");
        let (h, msg) = WorkerMessage::decode_frame(&frame).expect("decode worker frame");
        (h.correlation_id, msg)
    }

    fn wait_for<T>(&mut self, mut pick: impl FnMut(&WorkerMessage) -> Option<T>) -> T {
        if let Some((i, found)) = self
            .backlog
            .iter()
            .enumerate()
            .find_map(|(i, m)| pick(m).map(|t| (i, t)))
        {
            self.backlog.remove(i);
            return found;
        }
        loop {
            let (corr, msg) = self.read();
            match &msg {
                WorkerMessage::LeaseRenewRequest(req) => {
                    let resp = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                        worker_id: req.worker_id,
                        lease_term: self.lease_term,
                        lease_duration_ms: 120_000,
                        fence_margin_ms: 5_000,
                        accepted: true,
                    });
                    self.send(&resp, corr);
                    continue;
                }
                WorkerMessage::ExitReport(rep) => {
                    let rec = rep.record;
                    self.ack_exit(&rec);
                }
                _ => {}
            }
            if let Some(found) = pick(&msg) {
                return found;
            }
            self.backlog.push(msg);
        }
    }

    fn ack_exit(&mut self, rec: &ExitRecord) {
        self.send(
            &WorkerMessage::ExitAck {
                job_id: rec.job_id,
                attempt: rec.attempt,
                epoch: rec.epoch,
            },
            0,
        );
    }

    pub fn spawn(&mut self, lease_term: LeaseTerm, items: Vec<SpawnItem>, corr: u64) {
        self.send(
            &WorkerMessage::SpawnBatch(SpawnBatch {
                leader_term: LeaderTerm(1),
                lease_term,
                items,
            }),
            corr,
        );
    }

    pub fn admit(&mut self, job_id: JobId, request_byte: u8) -> AdmitDecision {
        self.wait_for(|m| match m {
            WorkerMessage::SpawnAdmitReply(r)
                if r.job_id == job_id && r.request_id == [request_byte; 16] =>
            {
                Some(r.decision)
            }
            _ => None,
        })
    }

    pub fn ready(&mut self, job_id: JobId, epoch: PlacementEpoch) -> ReadyOutcome {
        self.wait_for(|m| match m {
            WorkerMessage::SpawnReadyEvent(ev) if ev.job_id == job_id && ev.epoch == epoch => {
                Some(ev.outcome.clone())
            }
            _ => None,
        })
    }

    pub fn snapshot(
        &mut self,
        job_id: JobId,
        epoch: PlacementEpoch,
        mode: SnapshotMode,
        corr: u64,
    ) -> SnapshotResponse {
        self.send(
            &WorkerMessage::SnapshotRequest(SnapshotRequest {
                leader_term: LeaderTerm(1),
                lease_term: self.lease_term,
                job_id,
                epoch,
                mode,
                parts: SnapshotParts::FS_AND_MEMORY,
            }),
            corr,
        );
        self.wait_for(|m| match m {
            WorkerMessage::SnapshotResponse(r) if r.job_id == job_id => Some(r.clone()),
            _ => None,
        })
    }

    pub fn exit_of(&mut self, job_id: JobId, epoch: PlacementEpoch) -> ExitRecord {
        self.wait_for(|m| match m {
            WorkerMessage::ExitReport(rep)
                if rep.record.job_id == job_id && rep.record.epoch == epoch =>
            {
                Some(rep.record)
            }
            _ => None,
        })
    }

    pub fn terminate(&mut self, job_id: JobId, epoch: PlacementEpoch) {
        self.send(
            &WorkerMessage::TerminateRequest(TerminateRequest {
                leader_term: LeaderTerm(1),
                lease_term: self.lease_term,
                job_id,
                epoch,
                grace_ms: 3_000,
            }),
            0,
        );
    }
}

pub fn item(
    request_byte: u8,
    job_id: JobId,
    epoch: PlacementEpoch,
    source: SpawnSource,
    mode: SpawnMode,
) -> SpawnItem {
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id: [request_byte; 16],
        job_id,
        attempt: Attempt(1),
        epoch,
        source,
        mode,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 100,
            memory_mib: 64,
        },
        deadline_unix_ms: 4_000_000_000_000,
        tenant_id: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

pub fn worker_config(
    cp_addr: SocketAddr,
    tmp: &Path,
    hook: Option<Arc<dyn SnapshotCommittedHook>>,
) -> WorkerConfig {
    let journal_dir = tmp.join("journal");
    fs::create_dir_all(&journal_dir).unwrap();
    WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir: tmp.join("blobs"),
        journal_dir,
        warden_bin: Some(PathBuf::from(env!("CARGO_BIN_EXE_rvisor-warden"))),
        identity: Some("s6-worker".into()),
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
        spec_validator: None,
        snapshot_committed_hook: hook,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        pager_sock: None,
        data_socket: None,
        data_worker_socket: None,
        data_namespace_prefix: None,
        gpu_broker_cgroup_parent: None,
        gpu_broker_uid: None,
        gpu_broker_gid: None,
        nvidia_driver_layer: None,
        net: None,
        vivid: None,
        tls: None,
        upgrade_handover_sock: None,
        drain_sock: None,
        drain_control: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
        bucket_credential_resolver: None,
        gpu_scrub_command: None,
        gpu_scrub_timeout_ms: 60_000,
        egress_proxy_admin_socket: None,
        egress_proxy_gateway_addr: None,
        secrets_seal_key_file: None,
    }
}
