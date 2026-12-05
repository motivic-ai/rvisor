#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! The console end to end with the real warden: an in-process `rvisor-worker` spawns
//! `rvisor-warden` (systrap) cold-booting the musl-static probe guest, which echoes what
//! it reads on fd 0; the test attaches on the worker's `--listen` socket.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::console::{
    CONSOLE_EXIT, CONSOLE_OUTPUT, CONSOLE_START, CONSOLE_STDIN, CONSOLE_STDIN_EOF,
    parse_console_exit, put_console_frame,
};
use rvisor_protocol::{
    AdmitDecision, Attempt, ConsoleAttachRequest, ConsoleReadRequest, ConsoleStatus, ExitReason,
    FrameHeader, JobId, JobLimits, JobRuntime, JoinResponse, LeaderTerm, LeaseRenewResponse,
    LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, ReadyOutcome, SpawnBatch, SpawnItem, SpawnMode,
    SpawnSource, WorkerMessage,
};
use rvisor_worker::WorkerConfig;

const WAIT: Duration = Duration::from_secs(60);
const LEASE: LeaseTerm = LeaseTerm(1);
const LEADER: LeaderTerm = LeaderTerm(1);
const EPOCH: PlacementEpoch = PlacementEpoch(1);

struct TempDir(tempfile::TempDir);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let dir = tempfile::Builder::new()
            .prefix(&format!("{prefix}-"))
            .tempdir()
            .expect("create temp dir");
        fs::create_dir_all(dir.path().join("blobs")).unwrap();
        fs::create_dir_all(dir.path().join("journal")).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

fn probe_elf(tmp: &Path) -> Vec<u8> {
    let out = tmp.join("rootfs_probe");
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/rootfs_probe.rs");
    let mut child = Command::new("rustc")
        .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
        .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
        .args(["-C", "relocation-model=static", "-O", "-o"])
        .arg(&out)
        .arg(&src)
        .stdin(Stdio::null())
        .spawn()
        .expect("spawn rustc for the probe guest");
    let deadline = Instant::now() + Duration::from_secs(120);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("rustc timed out building the probe");
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        status.success(),
        "rustc failed building the probe: {status}"
    );
    fs::read(&out).unwrap()
}

fn read_msg(s: &mut TcpStream) -> (u64, WorkerMessage) {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    s.read_exact(&mut hdr).expect("read worker header");
    let h = FrameHeader::decode(&hdr).unwrap();
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    s.read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read worker payload");
    let (h, msg) = WorkerMessage::decode_frame(&full).unwrap();
    (h.correlation_id, msg)
}

fn send(s: &mut TcpStream, msg: &WorkerMessage, corr: u64) {
    s.write_all(
        &msg.encode_frame_with_version(PROTOCOL_VERSION, corr)
            .unwrap(),
    )
    .unwrap();
}

fn next(cp: &mut TcpStream) -> WorkerMessage {
    loop {
        let (corr, msg) = read_msg(cp);
        match &msg {
            WorkerMessage::TelemetryBatch(_) => {}
            WorkerMessage::LeaseRenewRequest(req) => {
                let resp = WorkerMessage::LeaseRenewResponse(LeaseRenewResponse {
                    worker_id: req.worker_id,
                    lease_term: LEASE,
                    lease_duration_ms: 120_000,
                    fence_margin_ms: 5_000,
                    accepted: true,
                });
                send(cp, &resp, corr);
            }
            _ => return msg,
        }
    }
}

fn frame(s: &mut TcpStream, buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    loop {
        if buf.len() >= 5 {
            let len = u32::from_le_bytes(buf[1..5].try_into().unwrap()) as usize;
            if buf.len() >= 5 + len {
                let out = (buf[0], buf[5..5 + len].to_vec());
                buf.drain(..5 + len);
                return Some(out);
            }
        }
        let mut chunk = [0u8; 4096];
        match s.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => panic!("console read failed: {e}"),
        }
    }
}

#[test]
fn guest_stdio_reaches_an_attached_client_through_the_worker() {
    let tmp = TempDir::new("rvisor-console-real-warden");
    let store = LocalDirStore::open(tmp.path().join("blobs")).unwrap();
    let (image, _) = store.put_data(&probe_elf(tmp.path())).unwrap();
    let (spec, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image,
            argv: vec!["/bin/probe".into(), "noroot".into(), "stdin".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    let launcher = tmp.path().join("warden-systrap.sh");
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\nexec \"{}\" --platform systrap \"$@\"\n",
            env!("CARGO_BIN_EXE_rvisor-warden")
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();

    let cp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_file = tmp.path().join("worker.addr");
    let cfg = WorkerConfig {
        control_plane: cp_listener.local_addr().unwrap().to_string(),
        listen: "127.0.0.1:0".into(),
        blob_dir: tmp.path().join("blobs"),
        journal_dir: tmp.path().join("journal"),
        warden_bin: Some(launcher),
        identity: Some("console-worker".into()),
        reclaimable: false,
        reclaim_notice_ms: 0,
        addr_file: Some(addr_file.clone()),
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
        snapshot_committed_hook: None,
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
    };
    let worker = thread::spawn(move || rvisor_worker::worker::run(cfg));

    cp_listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + WAIT;
    let mut cp = loop {
        match cp_listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("worker never connected: {e}"),
        }
    };
    cp.set_nonblocking(false).unwrap();
    cp.set_read_timeout(Some(WAIT)).unwrap();
    let (corr, join) = read_msg(&mut cp);
    assert!(matches!(join, WorkerMessage::JoinRequest(_)), "{join:?}");
    send(
        &mut cp,
        &WorkerMessage::JoinResponse(JoinResponse {
            negotiated_protocol_version: PROTOCOL_VERSION,
            worker_id: 41,
            lease_term: LEASE,
            lease_duration_ms: 120_000,
            fence_margin_ms: 5_000,
            tunnel_key: [0x41; 32],
            telemetry_interval_ms: 60_000,
        }),
        corr,
    );
    let listen: SocketAddr = loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && let Ok(a) = s.trim().parse()
        {
            break a;
        }
        assert!(Instant::now() < deadline, "worker wrote no addr file");
        thread::sleep(Duration::from_millis(10));
    };

    let job = JobId::new(2, 1);
    send(
        &mut cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LEADER,
            lease_term: LEASE,
            items: vec![SpawnItem {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                request_id: [0xC1; 16],
                job_id: job,
                attempt: Attempt(1),
                epoch: EPOCH,
                source: SpawnSource::ColdBoot { spec },
                mode: SpawnMode::Clone,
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
            }],
        }),
        7,
    );
    match next(&mut cp) {
        WorkerMessage::SpawnAdmitReply(r) => assert_eq!(r.decision, AdmitDecision::Admitted),
        other => panic!("expected SpawnAdmitReply, got {other:?}"),
    }
    match next(&mut cp) {
        WorkerMessage::SpawnReadyEvent(ev) => {
            assert!(matches!(ev.outcome, ReadyOutcome::Ready { .. }), "{ev:?}")
        }
        other => panic!("expected SpawnReadyEvent, got {other:?}"),
    }

    let mut s = TcpStream::connect(listen).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    send(
        &mut s,
        &WorkerMessage::ConsoleAttachRequest(ConsoleAttachRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job,
            epoch: EPOCH,
            offset: 0,
            auth: [0; 32],
        }),
        9,
    );
    match read_msg(&mut s).1 {
        WorkerMessage::ConsoleAttachResponse(r) => assert_eq!(r.status, ConsoleStatus::Ok),
        other => panic!("expected ConsoleAttachResponse, got {other:?}"),
    }
    let mut out = Vec::new();
    put_console_frame(&mut out, CONSOLE_STDIN, b"ping-through-the-worker");
    put_console_frame(&mut out, CONSOLE_STDIN_EOF, &[]);
    s.write_all(&out).unwrap();

    let mut buf = Vec::new();
    let (mut output, mut starts, mut exit) = (Vec::new(), Vec::new(), None);
    while let Some((ty, payload)) = frame(&mut s, &mut buf) {
        match ty {
            CONSOLE_START => starts.push(u64::from_le_bytes(payload.try_into().unwrap())),
            CONSOLE_OUTPUT => {
                assert!(exit.is_none(), "output after Exit");
                output.extend_from_slice(&payload);
            }
            CONSOLE_EXIT => exit = Some(parse_console_exit(&payload).unwrap()),
            other => panic!("unexpected frame type {other}"),
        }
    }
    let text = String::from_utf8_lossy(&output).into_owned();
    assert_eq!(starts, [0]);
    assert!(
        text.lines().any(|l| l == "stdin=ping-through-the-worker"),
        "{text}"
    );
    assert!(text.ends_with("done\n"), "{text}");
    assert_eq!(exit, Some((ExitReason::Exited, 0)), "{text}");

    let rec = loop {
        if let WorkerMessage::ExitReport(rep) = next(&mut cp) {
            break rep.record;
        }
    };
    assert_eq!((rec.reason, rec.exit_code), (ExitReason::Exited, 0));
    send(
        &mut cp,
        &WorkerMessage::ExitAck {
            job_id: job,
            attempt: rec.attempt,
            epoch: rec.epoch,
        },
        0,
    );

    let mut r = TcpStream::connect(listen).unwrap();
    r.set_read_timeout(Some(WAIT)).unwrap();
    send(
        &mut r,
        &WorkerMessage::ConsoleReadRequest(ConsoleReadRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id: job,
            epoch: EPOCH,
            offset: 0,
            max_len: 1 << 20,
            auth: [0; 32],
        }),
        10,
    );
    match read_msg(&mut r).1 {
        WorkerMessage::ConsoleReadResponse(resp) => {
            assert_eq!((resp.status, resp.offset), (ConsoleStatus::Ok, 0));
            assert_eq!(resp.data, output);
        }
        other => panic!("expected ConsoleReadResponse, got {other:?}"),
    }

    drop(cp);
    worker
        .join()
        .expect("worker thread panicked")
        .expect("worker exit");
}
