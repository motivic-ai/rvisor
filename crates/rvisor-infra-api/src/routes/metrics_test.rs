use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use ring::hmac;
use rvisor_infra_log::{ShardLog, SharedShardLog, rpc::WorkerSummary};
use rvisor_protocol::{
    Attempt, CreateFlags, CreateMode, FrameHeader, HostArch, JobCreateRequest, JobId, JobKind,
    JobRuntime, JobTier, LeaderTerm, LeaseTerm, PlacementEpoch, PlacementKind, PlacementRecord,
    PreemptionOutcome, RECORD_VERSION, WorkerJobSeriesPoint, WorkerJobSeriesResponse,
    WorkerJobSeriesStatus, WorkerMessage,
};

use crate::json::{JsonValue, parse_json};
use crate::{ApiBackend, ApiConfig, ApiServer};

fn read_worker_frame(stream: &mut TcpStream) -> (FrameHeader, WorkerMessage) {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode header");
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read payload");
    let msg =
        WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload).expect("decode payload");
    (hdr, msg)
}

fn http_get(addr: SocketAddr, path: &str, token: &str) -> (u16, JsonValue) {
    let mut stream = TcpStream::connect(addr).expect("connect api");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").expect("http split");
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, parse_json(body).expect("parse json"))
}

fn spawn_mock_series_worker(
    expected_key: Vec<u8>,
    reply_status: WorkerJobSeriesStatus,
    points: Vec<WorkerJobSeriesPoint>,
) -> (SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (hdr, msg) = read_worker_frame(&mut conn);
        let WorkerMessage::JobSeriesRequest(req) = msg.clone() else {
            panic!("expected JobSeriesRequest, got {msg:?}");
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, &expected_key);
        let input = msg.peer_auth_input().expect("peer_auth_input");
        hmac::verify(&key, &input, &req.auth).expect("valid HMAC on JobSeriesRequest");

        let resp = WorkerMessage::JobSeriesResponse(WorkerJobSeriesResponse {
            job_id: req.job_id,
            attempt: req.attempt,
            status: reply_status,
            epoch: PlacementEpoch(1),
            interval_ms: if reply_status == WorkerJobSeriesStatus::Points {
                10_000
            } else {
                0
            },
            peaks_sampled: false,
            points,
        });
        conn.write_all(&resp.encode_frame(hdr.correlation_id).unwrap())
            .unwrap();
    });
    (addr, handle)
}

fn seed_job(log: &SharedShardLog, tenant_id: u64, worker_addr: Option<SocketAddr>) -> JobId {
    let req = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 0,
        tenant_id,
        request_id: [0x51; 16],
        manifest_digest: [0; 32],
        spec_digest: [0; 32],
        cpu_millis: 2000,
        memory_mib: 1024,
        deadline_unix_ms: u64::MAX / 2,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: rvisor_protocol::AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    let job_id = log
        .append_create(Some(LeaderTerm(1)), req, 1_000)
        .unwrap()
        .job_id;
    if let Some(addr) = worker_addr {
        log.register_worker(WorkerSummary {
            worker_id: 9,
            identity: "w-metrics".to_owned(),
            listen_addr: addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(3),
            total_cpu_millis: 4000,
            free_cpu_millis: 2000,
            total_memory_mib: 8192,
            free_memory_mib: 7168,
            reclaimable: false,
            draining: false,
            active_jobs: 1,
            spiffe_uri: String::new(),
        });
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord {
                record_version: RECORD_VERSION,
                kind: PlacementKind::Assigned,
                job_id,
                worker_id: 9,
                attempt: Attempt(1),
                epoch: PlacementEpoch(1),
                network_id: 1,
                egress_block: 0,
                placed_at_unix_ms: 1_100,
            },
        )
        .unwrap();
    }
    job_id
}

#[test]
fn sandbox_metrics_returns_signed_worker_points_and_statuses() {
    let peer_key = b"metrics-test-peer-key".to_vec();
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (worker_addr, worker_thread) = spawn_mock_series_worker(
        peer_key.clone(),
        WorkerJobSeriesStatus::Points,
        vec![WorkerJobSeriesPoint {
            t_unix_ms: 10_000,
            cpu_usec_total: 1_250_000,
            memory_bytes: 67_108_864,
            memory_peak_bytes: 71_303_168,
        }],
    );
    let job_id = seed_job(&log, 7, Some(worker_addr));

    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some("admin-key".into()))
            .with_peer_key(Some(peer_key)),
    )
    .unwrap();

    // Invalid range rejected with 400.
    let (bad_status, _) = http_get(
        api.local_addr(),
        &format!("/v1/sandboxes/{job_id}/metrics?from_unix_ms=200&to_unix_ms=100"),
        "admin-key",
    );
    assert_eq!(bad_status, 400);

    // Valid range returns exact JSON shape.
    let (status, body) = http_get(
        api.local_addr(),
        &format!("/v1/sandboxes/{job_id}/metrics?from_unix_ms=0&to_unix_ms=20000"),
        "admin-key",
    );
    assert_eq!(status, 200);
    let obj = body.as_object().expect("json object");
    assert_eq!(
        obj.get("job_id").and_then(JsonValue::as_str),
        Some(job_id.to_string().as_str())
    );
    assert_eq!(obj.get("attempt").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(
        obj.get("status").and_then(JsonValue::as_str),
        Some("points")
    );
    assert_eq!(
        obj.get("interval_ms").and_then(JsonValue::as_u64),
        Some(10_000)
    );
    assert_eq!(
        obj.get("peaks_sampled").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        obj.get("allocated_cpu_millis").and_then(JsonValue::as_u64),
        Some(2000)
    );
    assert_eq!(
        obj.get("allocated_memory_mib").and_then(JsonValue::as_u64),
        Some(1024)
    );
    let pts = obj
        .get("points")
        .and_then(JsonValue::as_array)
        .expect("points array");
    assert_eq!(pts.len(), 1);
    let pt0 = pts[0].as_object().unwrap();
    assert_eq!(
        pt0.get("t_unix_ms").and_then(JsonValue::as_u64),
        Some(10_000)
    );
    assert_eq!(
        pt0.get("cpu_usec_total").and_then(JsonValue::as_u64),
        Some(1_250_000)
    );
    assert_eq!(
        pt0.get("memory_bytes").and_then(JsonValue::as_u64),
        Some(67_108_864)
    );
    assert_eq!(
        pt0.get("memory_peak_bytes").and_then(JsonValue::as_u64),
        Some(71_303_168)
    );
    worker_thread.join().unwrap();
}

#[test]
fn sandbox_metrics_reports_not_placed_without_contacting_worker() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let job_id = seed_job(&log, 7, None);
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_api_key(Some("admin-key".into())),
    )
    .unwrap();

    let (status, body) = http_get(
        api.local_addr(),
        &format!("/v1/sandboxes/{job_id}/metrics"),
        "admin-key",
    );
    assert_eq!(status, 200);
    let obj = body.as_object().unwrap();
    assert_eq!(
        obj.get("status").and_then(JsonValue::as_str),
        Some("not_placed")
    );
    assert_eq!(obj.get("interval_ms").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(
        obj.get("allocated_cpu_millis").and_then(JsonValue::as_u64),
        Some(2000)
    );
    assert_eq!(
        obj.get("points")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        0
    );
}
