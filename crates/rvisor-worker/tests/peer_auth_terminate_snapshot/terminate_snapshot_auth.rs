use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, ExitReason, HostArch,
    JobId, LeaderTerm, PlacementRecord, SnapshotMode, SnapshotParts, SnapshotRequest,
    SnapshotStatus, TerminateRequest, TerminateStatus, WorkerMessage,
};

use crate::harness::{
    EPOCH, LEADER, LEASE, PEER_KEY, TempDir, WAIT, WORKER_ID, Worker, mock_warden_launcher,
    sign_msg, start_worker,
};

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
        spiffe_uri: String::new(),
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
