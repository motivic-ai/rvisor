use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, ExitReason, ExitRecord, FrameHeader, HashAlgorithm, JobId,
    JobLimits, JobRuntime, JoinResponse, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    RECORD_VERSION, ReadyOutcome, RuntimeControlMessage, SpawnItem, SpawnMode, SpawnSource,
    WorkerMessage,
};
use rvisor_worker::{
    DEFAULT_IMDS_POLL_INTERVAL_MS, JobLifecycleHook, JobSpawnContext, WorkerConfig,
};

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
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

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(crate) fn send_worker_msg(stream: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker msg");
    stream.write_all(&frame).expect("write worker frame");
    stream.flush().expect("flush");
}

pub(crate) fn recv_worker_msg(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read hdr");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg = WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .expect("decode worker msg");
    (hdr, msg)
}

fn send_warden_msg(stream: &mut UnixStream, msg: &RuntimeControlMessage, corr: u64) {
    let frame = msg.encode_frame(corr).expect("encode warden msg");
    stream.write_all(&frame).expect("write warden frame");
    stream.flush().expect("flush warden");
}

fn recv_warden_msg(stream: &mut UnixStream) -> io::Result<(FrameHeader, RuntimeControlMessage)> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf)?;
    let hdr = FrameHeader::decode(&hdr_buf).map_err(|e| io::Error::other(format!("{e:?}")))?;
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload)?;
    let msg = RuntimeControlMessage::decode_payload(hdr.version, hdr.msg_type, &payload)
        .map_err(|e| io::Error::other(format!("{e:?}")))?;
    Ok((hdr, msg))
}

/// Stand-in warden helper invoked via `exec` from a launcher script so
/// `rvisor-worker` owns the helper PID directly.
#[test]
fn lifecycle_fake_warden_helper() {
    let Ok(sock_path) = std::env::var("RVISOR_LC_WARDEN_SOCKET") else {
        return;
    };
    let mode = std::env::var("RVISOR_LC_WARDEN_MODE").unwrap_or_else(|_| "exit_clean".into());
    let marker_dir = std::env::var("RVISOR_LC_WARDEN_MARKER_DIR").ok();

    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind fake warden socket");
    let (mut stream, _) = listener.accept().expect("accept worker connection");

    let (_, first) = match recv_warden_msg(&mut stream) {
        Ok(m) => m,
        Err(_) => return,
    };

    let (job_id, worker_id, attempt, epoch) = match first {
        RuntimeControlMessage::StartColdBoot(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        RuntimeControlMessage::StartFromManifest(s) => (s.job_id, s.worker_id, s.attempt, s.epoch),
        _ => return,
    };

    // Record that `Start*` was received (including whether `after_spawn` marker already existed).
    if let Some(ref dir) = marker_dir {
        let hook_marker = Path::new(dir).join(format!("hook-{}-{}", job_id.shard, job_id.sequence));
        let saw_hook_before_start = hook_marker.exists();
        let start_marker =
            Path::new(dir).join(format!("start-{}-{}", job_id.shard, job_id.sequence));
        let _ = fs::write(
            &start_marker,
            format!(
                "pid={} saw_hook_before_start={}\n",
                std::process::id(),
                saw_hook_before_start
            ),
        );
    }

    match mode.as_str() {
        "fail_start" => {
            send_warden_msg(
                &mut stream,
                &RuntimeControlMessage::Error {
                    code: 42,
                    message: "simulated start failure".into(),
                },
                1,
            );
        }
        "exit_clean" => {
            send_warden_msg(&mut stream, &RuntimeControlMessage::Ready, 1);
            thread::sleep(Duration::from_millis(20));
            send_warden_msg(
                &mut stream,
                &RuntimeControlMessage::Exited(ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Exited,
                    worker_id,
                    epoch,
                    attempt,
                    exit_code: 0,
                    exited_at_unix_ms: now_unix_ms(),
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                }),
                2,
            );
        }
        "wait_terminate" => {
            send_warden_msg(&mut stream, &RuntimeControlMessage::Ready, 1);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            while let Ok((_, msg)) = recv_warden_msg(&mut stream) {
                if matches!(msg, RuntimeControlMessage::Terminate(_)) {
                    send_warden_msg(
                        &mut stream,
                        &RuntimeControlMessage::Exited(ExitRecord {
                            record_version: RECORD_VERSION,
                            job_id,
                            reason: ExitReason::Killed,
                            worker_id,
                            epoch,
                            attempt,
                            exit_code: -15,
                            exited_at_unix_ms: now_unix_ms(),
                            cpu_usec_total: 0,
                            mem_byte_ms_total: 0,
                        }),
                        3,
                    );
                    return;
                }
            }
        }
        _ => {}
    }
}

pub(crate) fn write_warden_launcher(dir: &Path, mode: &str, marker_dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    let script_path = dir.join(format!("lc-warden-{mode}.sh"));
    let script = format!(
        "#!/bin/sh\n\
         SOCK=\"\"\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             --control-socket) SOCK=\"$2\"; shift 2 ;;\n\
             --blob-dir|--exit-journal) shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         export RVISOR_LC_WARDEN_SOCKET=\"$SOCK\"\n\
         export RVISOR_LC_WARDEN_MODE=\"{mode}\"\n\
         export RVISOR_LC_WARDEN_MARKER_DIR=\"{}\"\n\
         exec \"{}\" --exact harness::lifecycle_fake_warden_helper --nocapture\n",
        marker_dir.display(),
        exe.display()
    );
    fs::write(&script_path, script).expect("write launcher");
    let mut perms = fs::metadata(&script_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod launcher");
    script_path
}

pub(crate) fn make_worker_config(
    cp_addr: SocketAddr,
    tmp: &Path,
    warden_bin: PathBuf,
    warden_pool_size: usize,
) -> WorkerConfig {
    let blob_dir = tmp.join("blobs");
    let journal_dir = tmp.join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    WorkerConfig {
        control_plane: cp_addr.to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir,
        journal_dir,
        warden_bin: Some(warden_bin),
        identity: Some("lc-test-worker".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: None,
        region_id: 0,
        az_id: 0,
        vpc_id: 0,
        imds_endpoint: None,
        imds_poll_interval_ms: DEFAULT_IMDS_POLL_INTERVAL_MS,
        warden_pool_size,
        exposure_reserve_ms: None,
        initial_drain_rate_bps: None,
        pass_interval_ms: 0,
        inherit_warden_stdout: false,
        peer_key_file: None,
        cgroup_root: None,
        pager_admin_sock: None,
        pager_sock: None,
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
        drain_sock: None,
        drain_control: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
        egress_proxy_admin_socket: None,
        egress_proxy_gateway_addr: None,
        secrets_seal_key_file: None,
        bucket_credential_resolver: None,
    }
}

pub(crate) fn accept_and_join(listener: &TcpListener) -> TcpStream {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("accept worker failed: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (hdr, msg) = recv_worker_msg(&mut stream);
    assert!(matches!(msg, WorkerMessage::JoinRequest(_)));
    send_worker_msg(
        &mut stream,
        &WorkerMessage::JoinResponse(JoinResponse {
            worker_id: 7,
            lease_term: LeaseTerm(1),
            lease_duration_ms: 30_000,
            fence_margin_ms: 5_000,
            telemetry_interval_ms: 60_000,
            tunnel_key: [0u8; 32],
            negotiated_protocol_version: PROTOCOL_VERSION,
        }),
        hdr.correlation_id,
    );
    stream
}

pub(crate) fn make_spawn_item(job_id: JobId, tenant_id: u64, epoch: u64) -> SpawnItem {
    let mut request_id = [0u8; 16];
    request_id[..8].copy_from_slice(&job_id.sequence.to_le_bytes());
    request_id[8..].copy_from_slice(&epoch.to_le_bytes());
    SpawnItem {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        request_id,
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        source: SpawnSource::ColdBoot {
            spec: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0xAA; 32],
            ),
        },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Warden,
        limits: JobLimits {
            cpu_millis: 1500,
            memory_mib: 128,
        },
        deadline_unix_ms: now_unix_ms() + 60_000,
        tenant_id,
        environment_id: 0,
        mesh_ids: [0; 4],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: None,
    }
}

pub(crate) fn wait_for_ready_or_fail(stream: &mut TcpStream, job_id: JobId) -> ReadyOutcome {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (_, msg) = recv_worker_msg(stream);
        if let WorkerMessage::SpawnReadyEvent(ev) = msg
            && ev.job_id == job_id
        {
            return ev.outcome;
        }
    }
    panic!("timed out waiting for SpawnReadyEvent for {job_id:?}");
}

pub(crate) fn wait_for_exit_report(stream: &mut TcpStream, job_id: JobId) -> ExitRecord {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let (hdr, msg) = recv_worker_msg(stream);
        if let WorkerMessage::ExitReport(rep) = msg
            && rep.record.job_id == job_id
        {
            send_worker_msg(
                stream,
                &WorkerMessage::ExitAck {
                    job_id: rep.record.job_id,
                    attempt: rep.record.attempt,
                    epoch: rep.record.epoch,
                },
                hdr.correlation_id,
            );
            return rep.record;
        }
    }
    panic!("timed out waiting for ExitReport for {job_id:?}");
}

#[derive(Clone, Debug)]
pub(crate) enum HookEvent {
    AfterSpawn {
        hook: &'static str,
        ctx: JobSpawnContext,
        start_marker_existed_before_hook: bool,
    },
    OnExitCommitted {
        hook: &'static str,
        job_id: JobId,
        attempt: u32,
        epoch: PlacementEpoch,
    },
}

pub(crate) struct RecordingHook {
    name: &'static str,
    marker_dir: PathBuf,
    events: Arc<Mutex<Vec<HookEvent>>>,
    fail_after_spawn: AtomicBool,
}

impl RecordingHook {
    pub(crate) fn new(
        name: &'static str,
        marker_dir: PathBuf,
        events: Arc<Mutex<Vec<HookEvent>>>,
    ) -> Self {
        Self {
            name,
            marker_dir,
            events,
            fail_after_spawn: AtomicBool::new(false),
        }
    }

    pub(crate) fn failing(
        name: &'static str,
        marker_dir: PathBuf,
        events: Arc<Mutex<Vec<HookEvent>>>,
    ) -> Self {
        Self {
            name,
            marker_dir,
            events,
            fail_after_spawn: AtomicBool::new(true),
        }
    }
}

impl JobLifecycleHook for RecordingHook {
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()> {
        let start_marker = self.marker_dir.join(format!(
            "start-{}-{}",
            ctx.job_id.shard, ctx.job_id.sequence
        ));
        let start_marker_existed_before_hook = start_marker.exists();
        let hook_marker = self
            .marker_dir
            .join(format!("hook-{}-{}", ctx.job_id.shard, ctx.job_id.sequence));
        let _ = fs::write(&hook_marker, format!("pid={}\n", ctx.pid));

        self.events.lock().unwrap().push(HookEvent::AfterSpawn {
            hook: self.name,
            ctx: *ctx,
            start_marker_existed_before_hook,
        });

        if self.fail_after_spawn.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "injected after_spawn failure",
            ));
        }
        Ok(())
    }

    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch) {
        self.events
            .lock()
            .unwrap()
            .push(HookEvent::OnExitCommitted {
                hook: self.name,
                job_id,
                attempt,
                epoch,
            });
    }
}

pub(crate) fn wait_until<F: Fn() -> bool>(timeout: Duration, f: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    f()
}
