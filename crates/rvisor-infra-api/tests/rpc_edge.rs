#![forbid(unsafe_code)]

//! End-to-end integration tests for the production `rvisor-rpc` (`RVRP`) binary SDK edge
//! in `rvisor-infra-api` (Issue #98) and explicit HTTP `"kind"` validation (Issue #161).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MultiShardConfig, ShardEndpoint, TenantQuotaMode,
    TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{
    LogServer, ReadyReport, ShardLog, ShardLogConfig, SharedShardLog, SyncMode,
};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerMessage,
};
use rvisor_rpc::edge::{
    CreateSandboxRequest, EdgeServiceClient, ExecStreamChunk, ExecStreamRequest, GetSandboxRequest,
    JobTier, ListSandboxesRequest, METHOD_TERMINATE_SANDBOX, PreemptionOutcome, RestoreMode,
    RestoreSandboxRequest, SandboxExitReason, SandboxState, TerminateSandboxRequest,
    TerminateSandboxResponse,
};
use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, RecvItem, StatusCode, SyncClientConn,
    build_client_tls_config,
};

// ============================================================================
// Test Isolation Helpers (ephemeral ports, unique temp dirs, RAII guards)
// ============================================================================

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-api-rpc-edge-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-api");
        Self(Some(child))
    }

    fn stdout_mut(&mut self) -> &mut std::process::ChildStdout {
        self.0
            .as_mut()
            .expect("child present")
            .stdout
            .as_mut()
            .expect("piped stdout")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct RawHttpResp {
    status: u16,
    body: String,
}

fn http_post_json(
    addr: SocketAddr,
    path: &str,
    auth_token: Option<&str>,
    body: &str,
) -> RawHttpResp {
    http_post_json_idem(addr, path, auth_token, None, body)
}

fn http_post_json_idem(
    addr: SocketAddr,
    path: &str,
    auth_token: Option<&str>,
    idem_key: Option<&str>,
    body: &str,
) -> RawHttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect HTTP API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json\r\n"
    );
    if let Some(tok) = auth_token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if let Some(key) = idem_key {
        req.push_str(&format!("Idempotency-Key: {key}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write HTTP req");

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    let n = reader.read_line(&mut status_line).expect("read status");
    assert!(n > 0, "unexpected EOF reading status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid status line: {status_line:?}"));

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let hn = reader.read_line(&mut line).expect("read header");
        assert!(hn > 0, "unexpected EOF in headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse::<usize>().expect("parse Content-Length");
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    reader.read_exact(&mut body_bytes).expect("read body");
    RawHttpResp {
        status,
        body: String::from_utf8(body_bytes).expect("utf-8 body"),
    }
}

fn extract_json_str<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let start = body.find(&pat)? + pat.len();
    let rest = &body[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

// ============================================================================
// Mock Worker (`RVSP` TerminateRequest listener)
// ============================================================================

struct MockWorker {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<TerminateRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start(status: TerminateStatus) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let recv_c = Arc::clone(&received);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                            continue;
                        };
                        if let WorkerMessage::TerminateRequest(req) = msg {
                            recv_c.lock().unwrap().push(req);
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status,
                            });
                            let wire = reply
                                .encode_frame(hdr.correlation_id)
                                .expect("encode TerminateResponse");
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            received,
            stop,
            handle: Some(handle),
        }
    }

    fn take_received(&self) -> Vec<TerminateRequest> {
        std::mem::take(&mut *self.received.lock().unwrap())
    }
}

impl Drop for MockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ============================================================================
// Pure-Rust Ephemeral ECDSA P-256 TLS Chain Generator (zero committed keys)
// ============================================================================

struct EphemeralTlsMaterial {
    ca_cert_pem: Vec<u8>,
    server_cert_pem: Vec<u8>,
    server_key_pem: Vec<u8>,
}

fn generate_ephemeral_localhost_tls() -> EphemeralTlsMaterial {
    let rng = SystemRandom::new();

    const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
    const OID_EC_PUBKEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    const OID_PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
    const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
    const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
    const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
    const OID_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];
    const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];

    let sig_alg = der_seq(&[der_oid(OID_ECDSA_SHA256)]);
    let validity = der_seq(&[
        der_tlv(0x17, b"200101000000Z"),
        der_tlv(0x17, b"391231235959Z"),
    ]);

    let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .expect("generate CA P-256 PKCS#8");
    let ca_kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref(), &rng)
        .expect("parse CA keypair");
    let ca_name = der_seq(&[der_set(&[der_seq(&[
        der_oid(OID_CN),
        der_tlv(0x0c, b"rvisor-api-test-ca"),
    ])])]);
    let ca_spki = der_seq(&[
        der_seq(&[der_oid(OID_EC_PUBKEY), der_oid(OID_PRIME256V1)]),
        der_bit_string(ca_kp.public_key().as_ref(), 0),
    ]);
    let ca_exts = der_tlv(
        0xa3,
        &der_seq(&[
            der_seq(&[
                der_oid(OID_BASIC_CONSTRAINTS),
                der_tlv(0x01, &[0xff]),
                der_tlv(0x04, &der_seq(&[der_tlv(0x01, &[0xff])])),
            ]),
            der_seq(&[
                der_oid(OID_KEY_USAGE),
                der_tlv(0x01, &[0xff]),
                der_tlv(0x04, &der_bit_string(&[0x04], 2)),
            ]),
        ]),
    );
    let ca_tbs = der_seq(&[
        der_tlv(0xa0, &der_tlv(0x02, &[0x02])),
        der_tlv(0x02, &[0x01]),
        sig_alg.clone(),
        ca_name.clone(),
        validity.clone(),
        ca_name.clone(),
        ca_spki,
        ca_exts,
    ]);
    let ca_sig = ca_kp.sign(&rng, &ca_tbs).expect("sign CA TBS");
    let ca_der = der_seq(&[ca_tbs, sig_alg.clone(), der_bit_string(ca_sig.as_ref(), 0)]);

    let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .expect("generate leaf P-256 PKCS#8");
    let leaf_kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, leaf_pkcs8.as_ref(), &rng)
            .expect("parse leaf keypair");
    let leaf_name = der_seq(&[der_set(&[der_seq(&[
        der_oid(OID_CN),
        der_tlv(0x0c, b"localhost"),
    ])])]);
    let leaf_spki = der_seq(&[
        der_seq(&[der_oid(OID_EC_PUBKEY), der_oid(OID_PRIME256V1)]),
        der_bit_string(leaf_kp.public_key().as_ref(), 0),
    ]);
    let leaf_exts = der_tlv(
        0xa3,
        &der_seq(&[
            der_seq(&[
                der_oid(OID_BASIC_CONSTRAINTS),
                der_tlv(0x01, &[0xff]),
                der_tlv(0x04, &der_seq(&[])),
            ]),
            der_seq(&[
                der_oid(OID_KEY_USAGE),
                der_tlv(0x01, &[0xff]),
                der_tlv(0x04, &der_bit_string(&[0x80], 7)),
            ]),
            der_seq(&[
                der_oid(OID_EXT_KEY_USAGE),
                der_tlv(0x04, &der_seq(&[der_oid(OID_SERVER_AUTH)])),
            ]),
            der_seq(&[
                der_oid(OID_SAN),
                der_tlv(
                    0x04,
                    &der_seq(&[der_tlv(0x82, b"localhost"), der_tlv(0x87, &[127, 0, 0, 1])]),
                ),
            ]),
        ]),
    );
    let leaf_tbs = der_seq(&[
        der_tlv(0xa0, &der_tlv(0x02, &[0x02])),
        der_tlv(0x02, &[0x02]),
        sig_alg.clone(),
        ca_name,
        validity,
        leaf_name,
        leaf_spki,
        leaf_exts,
    ]);
    let leaf_sig = ca_kp.sign(&rng, &leaf_tbs).expect("sign leaf TBS");
    let leaf_der = der_seq(&[leaf_tbs, sig_alg, der_bit_string(leaf_sig.as_ref(), 0)]);

    EphemeralTlsMaterial {
        ca_cert_pem: pem_encode("CERTIFICATE", &ca_der),
        server_cert_pem: pem_encode("CERTIFICATE", &leaf_der),
        server_key_pem: pem_encode("PRIVATE KEY", leaf_pkcs8.as_ref()),
    }
}

fn der_tlv(tag: u8, val: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(val.len() + 5);
    out.push(tag);
    let len = val.len();
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    } else {
        out.push(0x83);
        out.push((len >> 16) as u8);
        out.push(((len >> 8) & 0xff) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(val);
    out
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x31, &body)
}

fn der_oid(body: &[u8]) -> Vec<u8> {
    der_tlv(0x06, body)
}

fn der_bit_string(bytes: &[u8], unused_bits: u8) -> Vec<u8> {
    let mut val = Vec::with_capacity(bytes.len() + 1);
    val.push(unused_bits);
    val.extend_from_slice(bytes);
    der_tlv(0x03, &val)
}

fn pem_encode(label: &str, der: &[u8]) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity((der.len() * 4) / 3 + 16);
    let mut i = 0;
    while i < der.len() {
        let b0 = der[i];
        let b1 = if i + 1 < der.len() { der[i + 1] } else { 0 };
        let b2 = if i + 2 < der.len() { der[i + 2] } else { 0 };
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        b64.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if i + 1 < der.len() {
            b64.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        if i + 2 < der.len() {
            b64.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        i += 3;
    }
    let mut pem = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).expect("ascii b64"));
        pem.push('\n');
    }
    pem.push_str(&format!("-----END {label}-----\n"));
    pem.into_bytes()
}

fn base_create_req(req_id: [u8; 16], name: &str) -> CreateSandboxRequest {
    CreateSandboxRequest {
        request_id: req_id,
        spec_digest: [0x11; 32],
        image_digest: [0x22; 32],
        tier: JobTier::OnDemand,
        preemption: PreemptionOutcome::Move,
        wait: false,
        cpu_millis: 1000,
        memory_mib: 512,
        name: name.to_owned(),
    }
}

// ============================================================================
// 1. Plaintext TCP End-to-End CRUD, Wait-Ready, Deadlines & Live Mock Worker Terminate
// ============================================================================

fn sandbox_api(batch_enabled: bool) -> (ApiServer, SharedShardLog, EdgeServiceClient) {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    )
    .with_batch_tier(batch_enabled)
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(cfg).unwrap();
    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    (server, log, EdgeServiceClient::new(conn))
}

fn place_job(log: &SharedShardLog, id: JobId, epoch: u64) -> PlacementRecord {
    let placement = PlacementRecord::assigned(id, 7, Attempt(1), PlacementEpoch(epoch), 0, 0, 1);
    log.append_placement(LeaderTerm(1), placement).unwrap();
    placement
}

fn end_job(
    log: &SharedShardLog,
    placement: PlacementRecord,
    reason: ExitReason,
    snapshot: Option<[u8; 32]>,
) {
    let id = placement.job_id;
    if let Some(digest) = snapshot {
        log.record_manifest_owner(id, digest, log.query_job(id).incarnation)
            .unwrap();
    }
    log.append_exit(
        LeaderTerm(1),
        ExitRecord {
            record_version: RECORD_VERSION,
            job_id: id,
            worker_id: 7,
            attempt: Attempt(1),
            epoch: placement.epoch,
            reason,
            exit_code: 0,
            exited_at_unix_ms: 2,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
    )
    .unwrap();
}

fn resume_request(id: JobId, n: u8) -> RestoreSandboxRequest {
    RestoreSandboxRequest {
        request_id: [n; 16],
        manifest_digest: [0; 32],
        mode: RestoreMode::Resume,
        job_id: id.to_string(),
        tier: JobTier::OnDemand,
        preemption: PreemptionOutcome::Move,
        wait: false,
        cpu_millis: 0,
        memory_mib: 0,
        name: String::new(),
    }
}

#[test]
fn restore_with_zero_digest_uses_the_stopped_jobs_current_snapshot() {
    let (server, log, client) = sandbox_api(false);
    let opts = CallOptions::default();
    let snapshot = [0xab; 32];
    for (n, digest) in [(1, Some(snapshot)), (2, None)] {
        let job = client
            .create_sandbox(&base_create_req([n; 16], ""), &opts)
            .unwrap();
        let id: JobId = job.job_id.parse().unwrap();
        end_job(&log, place_job(&log, id, 1), ExitReason::Moved, digest);
        let req = resume_request(id, n + 2);
        let result = client.restore_sandbox(&req, &opts);
        let err = if digest.is_some() {
            let resumed = result.unwrap();
            assert_eq!(resumed.sandbox.job_id, id.to_string());
            assert_eq!(
                log.query_job(id).create_request.unwrap().manifest_digest,
                snapshot
            );
            end_job(&log, place_job(&log, id, 2), ExitReason::Moved, None);
            assert_eq!(log.query_job(id).last_snapshot, Some(snapshot));
            client
                .restore_sandbox(&resume_request(id, 5), &opts)
                .unwrap_err()
        } else {
            result.unwrap_err()
        };
        assert_eq!(err.code, StatusCode::InvalidArgument);
        let http = http_post_json(
            server.local_addr(),
            &format!("/v1/sandboxes/{id}/resume"),
            None,
            "{}",
        );
        assert_eq!(http.status, 400);
        assert_eq!(
            extract_json_str(&http.body, "message"),
            Some(err.message.as_str())
        );
        assert_eq!(
            err.message,
            "cannot resume a stopped sandbox with no current snapshot"
        );
        let clone = RestoreSandboxRequest {
            mode: RestoreMode::Clone,
            ..req
        };
        assert_eq!(
            client.restore_sandbox(&clone, &opts).unwrap_err().code,
            StatusCode::InvalidArgument
        );
    }
}

fn derive_idem_request_id(tenant_id: u64, route: &str, key: &str) -> [u8; 16] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.idempotency-key.v1\0");
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(route.as_bytes());
    ctx.update(b"\0");
    ctx.update(key.as_bytes());
    let digest = ctx.finish();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest.as_ref()[..16]);
    out
}

#[test]
fn digest_free_resume_retry_replays_after_later_stop_without_snapshot_on_http_and_rvrp() {
    let (server, log, client) = sandbox_api(false);
    let opts = CallOptions::default();
    let snapshot = [0xcd; 32];

    // RVRP four-step sequence (#2317):
    let rvrp_created = client
        .create_sandbox(&base_create_req([0x11; 16], ""), &opts)
        .unwrap();
    let rvrp_id: JobId = rvrp_created.job_id.parse().unwrap();
    end_job(
        &log,
        place_job(&log, rvrp_id, 1),
        ExitReason::Moved,
        Some(snapshot),
    );

    // 1. Accept digest-free resume with request_id [0x21; 16].
    let rvrp_resume = resume_request(rvrp_id, 0x21);
    let first = client.restore_sandbox(&rvrp_resume, &opts).unwrap();
    assert_eq!(first.sandbox.job_id, rvrp_id.to_string());
    assert_eq!(log.query_job(rvrp_id).incarnation, 2);

    // 2. Retry while incarnation 2 is pending -> replay.
    let while_pending = client.restore_sandbox(&rvrp_resume, &opts).unwrap();
    assert_eq!(while_pending.sandbox.job_id, rvrp_id.to_string());
    assert_eq!(log.query_job(rvrp_id).incarnation, 2);

    // 3. Incarnation 2 stops without a snapshot of its own.
    end_job(&log, place_job(&log, rvrp_id, 2), ExitReason::Moved, None);
    assert_eq!(log.query_job(rvrp_id).current_snapshot(), None);

    // 4. Retry with the original accepted request_id -> replay, NOT InvalidArgument.
    let after_stop = client.restore_sandbox(&rvrp_resume, &opts).unwrap();
    assert_eq!(after_stop.sandbox.job_id, rvrp_id.to_string());
    assert_eq!(log.query_job(rvrp_id).incarnation, 2);

    // 5. Fresh digest-free resume with a new request_id -> refused with InvalidArgument.
    let fresh_err = client
        .restore_sandbox(&resume_request(rvrp_id, 0x22), &opts)
        .unwrap_err();
    assert_eq!(fresh_err.code, StatusCode::InvalidArgument);
    assert_eq!(
        fresh_err.message,
        "cannot resume a stopped sandbox with no current snapshot"
    );

    // HTTP four-step sequence (#2317):
    let http_created = http_post_json_idem(
        server.local_addr(),
        "/v1/sandboxes",
        None,
        Some("31313131313131313131313131313131"),
        "{}",
    );
    assert_eq!(http_created.status, 201);
    let http_id: JobId = extract_json_str(&http_created.body, "job_id")
        .unwrap()
        .parse()
        .unwrap();
    end_job(
        &log,
        place_job(&log, http_id, 1),
        ExitReason::Moved,
        Some(snapshot),
    );

    let http_resume_path = format!("/v1/sandboxes/{http_id}/resume");
    let http_resume_key = "41414141414141414141414141414141";
    // 1. Accept digest-free resume.
    let r1 = http_post_json_idem(
        server.local_addr(),
        &http_resume_path,
        None,
        Some(http_resume_key),
        "{}",
    );
    assert_eq!(r1.status, 201, "body={}", r1.body);
    assert_eq!(log.query_job(http_id).incarnation, 2);

    // 2. Retry while incarnation 2 is pending -> 200 replay.
    let r2 = http_post_json_idem(
        server.local_addr(),
        &http_resume_path,
        None,
        Some(http_resume_key),
        "{}",
    );
    assert_eq!(r2.status, 200, "body={}", r2.body);
    assert_eq!(
        extract_json_str(&r2.body, "job_id"),
        Some(http_id.to_string().as_str())
    );

    // 3. Incarnation 2 stops without a snapshot of its own.
    end_job(&log, place_job(&log, http_id, 2), ExitReason::Moved, None);
    assert_eq!(log.query_job(http_id).current_snapshot(), None);

    // 4. Retry with the original accepted Idempotency-Key -> 200 replay, NOT 400.
    let r3 = http_post_json_idem(
        server.local_addr(),
        &http_resume_path,
        None,
        Some(http_resume_key),
        "{}",
    );
    assert_eq!(r3.status, 200, "body={}", r3.body);
    assert_eq!(
        extract_json_str(&r3.body, "job_id"),
        Some(http_id.to_string().as_str())
    );
    assert_eq!(log.query_job(http_id).incarnation, 2);

    // 5. Fresh digest-free resume with a new Idempotency-Key -> 400 invalid_request.
    let r4 = http_post_json_idem(
        server.local_addr(),
        &http_resume_path,
        None,
        Some("42424242424242424242424242424242"),
        "{}",
    );
    assert_eq!(r4.status, 400, "body={}", r4.body);
    assert_eq!(
        extract_json_str(&r4.body, "message"),
        Some("cannot resume a stopped sandbox with no current snapshot")
    );
}

#[test]
fn resumed_batch_uses_the_fronts_batch_gate() {
    let (enabled, log, client) = sandbox_api(true);
    let response = http_post_json(
        enabled.local_addr(),
        "/v1/sandboxes",
        None,
        r#"{"tier":"batch","within_ms":60000}"#,
    );
    assert_eq!(response.status, 201);
    let id = extract_json_str(&response.body, "job_id")
        .unwrap()
        .parse()
        .unwrap();
    end_job(
        &log,
        place_job(&log, id, 1),
        ExitReason::Moved,
        Some([0xab; 32]),
    );

    let disabled = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_rpc_listen("127.0.0.1:0".parse().unwrap()),
    )
    .unwrap();
    let disabled_client = EdgeServiceClient::new(
        ClientConn::connect(disabled.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap(),
    );
    let req = resume_request(id, 2);
    let opts = CallOptions::default();
    let err = disabled_client.restore_sandbox(&req, &opts).unwrap_err();
    let http = http_post_json(
        disabled.local_addr(),
        &format!("/v1/sandboxes/{id}/resume"),
        None,
        "{}",
    );
    assert_eq!((http.status, err.code), (501, StatusCode::Unimplemented));
    assert_eq!(
        extract_json_str(&http.body, "message"),
        Some(err.message.as_str())
    );

    let restored = client.restore_sandbox(&req, &opts).unwrap();
    assert!(!restored.deduplicated);
    assert_eq!(restored.sandbox.job_id, id.to_string());
    assert_eq!(restored.sandbox.tier, JobTier::Batch);
    assert_eq!(
        log.query_job(id)
            .create_request
            .unwrap()
            .flags
            .tier()
            .unwrap(),
        rvisor_protocol::JobTier::Batch
    );

    // Direct RVRP Batch create respects enable_batch_tier.
    let mut batch_create = base_create_req([0x99; 16], "rpc-batch");
    batch_create.tier = JobTier::Batch;
    let batch_err = disabled_client
        .create_sandbox(&batch_create, &opts)
        .unwrap_err();
    assert_eq!(batch_err.code, StatusCode::InvalidArgument);
    assert_eq!(batch_err.message, "tier `batch` is not enabled");
    let batch_created = client.create_sandbox(&batch_create, &opts).unwrap();
    let batch_got = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: batch_created.job_id,
            },
            &opts,
        )
        .unwrap();
    assert_eq!(batch_got.tier, JobTier::Batch);
}

#[test]
fn resume_retry_reports_the_killed_job_and_fresh_resumes_are_refused() {
    let (server, log, client) = sandbox_api(false);
    let opts = CallOptions::default();
    let job = client
        .create_sandbox(
            &CreateSandboxRequest {
                tier: JobTier::Spot,
                preemption: PreemptionOutcome::Stop,
                ..base_create_req([1; 16], "resumable")
            },
            &opts,
        )
        .unwrap();
    let id: JobId = job.job_id.parse().unwrap();
    end_job(
        &log,
        place_job(&log, id, 1),
        ExitReason::Moved,
        Some([0xab; 32]),
    );
    let resume_idem = "resume-retry-killed-02";
    let mut req = resume_request(id, 2);
    req.request_id = derive_idem_request_id(1, "/v1/sandboxes/resume", resume_idem);
    let resumed = client.restore_sandbox(&req, &opts).unwrap();
    assert!(!resumed.deduplicated);
    assert_eq!(
        (resumed.sandbox.tier, resumed.sandbox.preemption),
        (JobTier::Spot, PreemptionOutcome::Stop)
    );
    assert_eq!(resumed.sandbox.name, "resumable");
    let placement = place_job(&log, id, 2);
    log.report_ready(ReadyReport {
        job_id: id,
        attempt: placement.attempt,
        epoch: placement.epoch,
        control_endpoint: String::new(),
        ready: true,
        error_code: 0,
        error_message: String::new(),
    });
    let get = GetSandboxRequest {
        job_id: id.to_string(),
    };
    assert_eq!(
        client.get_sandbox(&get, &opts).unwrap().state,
        SandboxState::Running
    );
    let fresh = resume_request(id, 3);
    assert_eq!(
        client.restore_sandbox(&fresh, &opts).unwrap_err().code,
        StatusCode::AlreadyExists
    );
    end_job(&log, placement, ExitReason::Killed, None);
    assert_eq!(
        client.restore_sandbox(&fresh, &opts).unwrap_err().code,
        StatusCode::FailedPrecondition
    );
    let retry = client.restore_sandbox(&req, &opts).unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.sandbox, client.get_sandbox(&get, &opts).unwrap());
    assert_eq!(retry.sandbox.exit_reason, SandboxExitReason::Killed);
    let http = http_post_json_idem(
        server.local_addr(),
        &format!("/v1/sandboxes/{id}/resume"),
        None,
        Some(resume_idem),
        "{}",
    );
    assert_eq!(http.status, 200);
    assert_eq!(extract_json_str(&http.body, "reason"), Some("killed"));
}

#[test]
fn get_and_list_report_killed_and_exited_reasons() {
    let (_server, log, client) = sandbox_api(false);
    let opts = CallOptions::default();
    let mut expected_records = Vec::new();
    for (n, reason, expected) in [
        (1, Some(ExitReason::Killed), SandboxExitReason::Killed),
        (2, Some(ExitReason::Exited), SandboxExitReason::Exited),
        (3, Some(ExitReason::Signaled), SandboxExitReason::Signaled),
        (4, Some(ExitReason::Moved), SandboxExitReason::Moved),
        (5, Some(ExitReason::Failed), SandboxExitReason::Failed),
        (6, None, SandboxExitReason::None),
    ] {
        let job = client
            .create_sandbox(&base_create_req([n; 16], ""), &opts)
            .unwrap();
        let id: JobId = job.job_id.parse().unwrap();
        if let Some(reason) = reason {
            end_job(&log, place_job(&log, id, 1), reason, None);
        }
        let record = client
            .get_sandbox(
                &GetSandboxRequest {
                    job_id: id.to_string(),
                },
                &opts,
            )
            .unwrap();
        assert_eq!(record.exit_reason, expected);
        expected_records.push((id, expected));
    }
    // Above 256 jobs the list uses shard summaries without per-job queries.
    let mut filler = log.query_job(expected_records[0].0).create_request.unwrap();
    for n in 0..251u128 {
        filler.request_id = n.to_le_bytes();
        log.append_create(Some(LeaderTerm(1)), filler, 1).unwrap();
    }
    for limit in [6, 257] {
        let list = client
            .list_sandboxes(&ListSandboxesRequest { limit }, &opts)
            .unwrap();
        assert_eq!(list.sandboxes.len(), limit as usize);
        for ((id, reason), record) in expected_records.iter().zip(list.sandboxes) {
            assert_eq!(record.job_id, id.to_string());
            assert_eq!(record.exit_reason, *reason);
        }
    }
}

#[test]
fn plaintext_crud_wait_ready_and_terminate_against_mock_worker() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(5)));
    let worker = MockWorker::start(TerminateStatus::Delivered);
    shared_log.register_worker(WorkerSummary {
        worker_id: 77,
        identity: "worker-77".to_owned(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(9),
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 16384,
        free_memory_mib: 16384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log.clone()),
    )
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer with RVRP");
    let rpc_addr = server.rpc_addr().expect("rpc_addr present");

    let conn = ClientConn::connect(rpc_addr, ClientConnectConfig::default()).expect("connect RVRP");
    assert_eq!(conn.negotiated_version(), 2);
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    // Create sandbox #1 (non-blocking, named, Spot/Stop, custom CPU/mem).
    let mut req1 = base_create_req([0x01; 16], "alpha-sb");
    req1.tier = JobTier::Spot;
    req1.preemption = PreemptionOutcome::Stop;
    req1.cpu_millis = 2000;
    req1.memory_mib = 1024;
    let c1 = client.create_sandbox(&req1, &opts).expect("create #1");
    assert_eq!(c1.state, SandboxState::Pending);
    assert!(!c1.deduplicated);

    let c1_id: JobId = c1.job_id.parse().unwrap();
    let g1 = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: c1.job_id.clone(),
            },
            &opts,
        )
        .expect("get #1");
    assert_eq!(g1.state, SandboxState::Pending);
    assert_eq!(g1.tier, JobTier::Spot);
    assert_eq!(g1.preemption, PreemptionOutcome::Stop);
    assert_eq!(g1.cpu_millis, 2000);
    assert_eq!(g1.memory_mib, 1024);
    assert_eq!(g1.name, "alpha-sb");

    // Create sandbox #2 with `wait: true`, default CPU/mem (0 -> 1000/512),
    // and image_digest fallback when spec_digest is zero.
    let log_bg = shared_log.clone();
    let expected_job2 = JobId::new(0, c1_id.sequence + 1);
    let placer = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let st = log_bg.query_job(expected_job2);
            if st.found {
                let placement = PlacementRecord::assigned(
                    expected_job2,
                    77,
                    Attempt(1),
                    PlacementEpoch(3),
                    1,
                    0,
                    1_000,
                );
                log_bg
                    .append_placement(LeaderTerm(5), placement)
                    .expect("append placement");
                log_bg.report_ready(ReadyReport {
                    job_id: expected_job2,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(3),
                    control_endpoint: "127.0.0.1:9999".to_owned(),
                    ready: true,
                    error_code: 0,
                    error_message: String::new(),
                });
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("expected job2 never appeared in log");
    });

    let req2 = CreateSandboxRequest {
        request_id: [0x02; 16],
        spec_digest: [0u8; 32],
        image_digest: [0xAB; 32],
        tier: JobTier::OnDemand,
        preemption: PreemptionOutcome::Move,
        wait: true,
        cpu_millis: 0,
        memory_mib: 0,
        name: "beta-sb".to_owned(),
    };
    let c2 = client
        .create_sandbox(&req2, &opts)
        .expect("create #2 wait_ready");
    placer.join().unwrap();
    assert_eq!(c2.job_id, expected_job2.to_string());
    assert_eq!(c2.state, SandboxState::Running);
    assert_eq!(c2.worker_id, 77);
    assert_eq!(c2.attempt, 1);
    assert_eq!(c2.epoch, 3);

    // Verify default CPU/mem and image_digest fallback persisted in ShardLog.
    let q2 = shared_log.query_job(expected_job2);
    assert_eq!(q2.create_request.unwrap().spec_digest, [0xAB; 32]);
    let g2 = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: c2.job_id.clone(),
            },
            &opts,
        )
        .expect("get #2");
    assert_eq!(g2.cpu_millis, 1000);
    assert_eq!(g2.memory_mib, 512);
    assert_eq!(g2.state, SandboxState::Running);
    assert_eq!(g2.worker_id, 77);
    assert_eq!(g2.name, "beta-sb");

    // ListSandboxes full & limited.
    let all = client
        .list_sandboxes(&ListSandboxesRequest { limit: 0 }, &opts)
        .expect("list all");
    assert_eq!(all.sandboxes.len(), 2);
    assert_eq!(all.sandboxes[0].name, "alpha-sb");
    assert_eq!(all.sandboxes[1].name, "beta-sb");

    let lim1 = client
        .list_sandboxes(&ListSandboxesRequest { limit: 1 }, &opts)
        .expect("list limit=1");
    assert_eq!(lim1.sandboxes.len(), 1);
    assert_eq!(lim1.sandboxes[0].job_id, c1.job_id);

    // Terminate sandbox #2 -> verifies live RVSP TerminateRequest delivery to mock worker.
    let term = client
        .terminate_sandbox(
            &TerminateSandboxRequest {
                job_id: c2.job_id.clone(),
                grace_ms: 2500,
            },
            &opts,
        )
        .expect("terminate #2");
    assert_eq!(term.status, TerminateStatus::Delivered as u8);
    assert_eq!(term.exit_code, 0);

    let received = worker.take_received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].job_id, expected_job2);
    assert_eq!(received[0].leader_term, LeaderTerm(5));
    assert_eq!(received[0].lease_term, LeaseTerm(9));
    assert_eq!(received[0].epoch, PlacementEpoch(3));
    assert_eq!(received[0].grace_ms, 2500);

    // Commit ExitRecord and verify GetSandbox + TerminateSandbox report AlreadyExited + exit_code.
    shared_log
        .append_exit(
            LeaderTerm(5),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: expected_job2,
                attempt: Attempt(1),
                epoch: PlacementEpoch(3),
                worker_id: 77,
                reason: ExitReason::Exited,
                exit_code: 42,
                exited_at_unix_ms: 1_700_000_005_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("append exit");

    let g2_exited = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: c2.job_id.clone(),
            },
            &opts,
        )
        .expect("get exited #2");
    assert_eq!(g2_exited.state, SandboxState::Exited);
    assert_eq!(g2_exited.exit_code, 42);
    assert_eq!(g2_exited.exit_count, 1);

    let term_again = client
        .terminate_sandbox(
            &TerminateSandboxRequest {
                job_id: c2.job_id.clone(),
                grace_ms: 1000,
            },
            &opts,
        )
        .expect("terminate already exited");
    assert_eq!(term_again.status, TerminateStatus::AlreadyExited as u8);
    assert_eq!(term_again.exit_code, 42);

    // Unknown method ID -> Unimplemented.
    let err_unimpl = client
        .conn()
        .call_unary(99, &[], &opts)
        .expect_err("unknown method must fail");
    assert_eq!(err_unimpl.code, StatusCode::Unimplemented);

    // Deadline enforcement on `wait: true` against an unplaced sandbox.
    let mut slow_req = base_create_req([0x03; 16], "never-placed");
    slow_req.wait = true;
    let t0 = Instant::now();
    let err_dl = client
        .create_sandbox(
            &slow_req,
            &CallOptions::default().with_deadline(Duration::from_millis(80)),
        )
        .expect_err("wait_ready should hit deadline");
    assert_eq!(err_dl.code, StatusCode::DeadlineExceeded);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "deadline wait took too long: {:?}",
        t0.elapsed()
    );
}

// ============================================================================
// 2. TLS 1.3 End-to-End & Private-Key Debug Redaction
// ============================================================================

#[test]
fn tls13_end_to_end_crud_and_debug_redaction() {
    let tls = generate_ephemeral_localhost_tls();
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_api_key(Some("tls-admin-secret".to_owned()))
    .with_rpc_listen("127.0.0.1:0".parse().unwrap())
    .with_rpc_tls_pem(tls.server_cert_pem.clone(), tls.server_key_pem.clone());

    let dbg = format!("{api_cfg:?}");
    assert!(
        !dbg.contains("BEGIN PRIVATE KEY"),
        "ApiConfig Debug leaked TLS private key PEM!"
    );
    assert!(
        !dbg.contains("tls-admin-secret"),
        "ApiConfig Debug leaked api_key!"
    );
    assert!(dbg.contains("rpc_tls_pem: Some(\"<redacted>\")"));

    let server = ApiServer::start(api_cfg).expect("start TLS ApiServer");
    let rpc_addr = server.rpc_addr().expect("rpc_addr");

    // Plaintext client connecting to TLS server must fail cleanly.
    let plain_res = ClientConn::connect(
        rpc_addr,
        ClientConnectConfig {
            connect_timeout: Duration::from_millis(300),
            ..ClientConnectConfig::default()
        },
    );
    assert!(
        plain_res.is_err(),
        "plaintext client must not complete handshake against TLS RVRP server"
    );

    // Verified rustls TLS 1.3 client succeeds end-to-end.
    let client_tls = build_client_tls_config(&tls.ca_cert_pem).expect("build client TLS");
    let conn = ClientConn::connect(
        rpc_addr,
        ClientConnectConfig {
            tls: Some(client_tls),
            tls_server_name: "localhost".to_owned(),
            ..ClientConnectConfig::default()
        },
    )
    .expect("connect TLS 1.3 RVRP");
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::with_auth("tls-admin-secret").with_deadline(Duration::from_secs(5));

    let created = client
        .create_sandbox(&base_create_req([0x10; 16], "tls-box"), &opts)
        .expect("TLS create");
    let got = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: created.job_id.clone(),
            },
            &opts,
        )
        .expect("TLS get");
    assert_eq!(got.name, "tls-box");

    // Bidirectional StreamExec over TLS 1.3.
    let mut exec = client.open_stream_exec(&opts).expect("open TLS exec");
    exec.send(
        &ExecStreamRequest {
            job_id: created.job_id,
            stdin_chunk: b"encrypted-hello".to_vec(),
        }
        .encode(),
    )
    .expect("send over TLS");
    match exec.recv_next().expect("recv over TLS") {
        RecvItem::Data(b) => {
            let chunk = ExecStreamChunk::decode(&b).expect("decode chunk");
            assert_eq!(chunk.seq, 0);
            assert_eq!(chunk.data, b"encrypted-hello");
        }
        other => panic!("expected Data, got {other:?}"),
    }
    exec.close_send().expect("half-close");
    assert_eq!(exec.recv_next().expect("end ok"), RecvItem::EndOk);
}

// ============================================================================
// 3. Auth, Privilege Separation, Multi-Tenant Isolation & HTTP <-> RVRP Dedup
// ============================================================================

#[test]
fn auth_tenancy_privilege_separation_isolation_and_http_rvrp_dedup() {
    let temp = temp_dir("multi-shard-dedup");
    let mut servers = Vec::new();
    let mut endpoints = Vec::new();
    for sid in 0..4u16 {
        let dir = temp.path().join(format!("shard-{sid}"));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = ShardLogConfig::persistent(&dir, sid, LeaderTerm(1));
        cfg.sync_mode = SyncMode::Buffered;
        let log = ShardLog::open_with_config(cfg).expect("open shard log");
        let srv = LogServer::bind("127.0.0.1:0", SharedShardLog::new(log)).expect("bind shard");
        endpoints.push(ShardEndpoint::single(sid, srv.local_addr()));
        servers.push(srv);
    }

    let tenants = TenantRegistry::new();
    let mut t10 = TenantRecord::new(10, "tenant-ten", TenantQuotaMode::SplitAcrossShards);
    t10.on_demand = TierQuota::unlimited();
    t10.spot = TierQuota::unlimited();
    tenants.create_tenant(t10).unwrap();
    let t10_key = tenants.issue_api_key(10, "k10").unwrap().plaintext_key;

    let mut t20 = TenantRecord::new(20, "tenant-twenty", TenantQuotaMode::SplitAcrossShards);
    t20.on_demand = TierQuota::unlimited();
    t20.spot = TierQuota::unlimited();
    tenants.create_tenant(t20).unwrap();
    let t20_key = tenants.issue_api_key(20, "k20").unwrap().plaintext_key;

    let mut t30 = TenantRecord::new(30, "tenant-disabled", TenantQuotaMode::HomeShard);
    t30.enabled = false;
    tenants.create_tenant(t30).unwrap();
    let t30_key = tenants.issue_api_key(30, "k30").unwrap().plaintext_key;

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::MultiShard(MultiShardConfig::new(endpoints).with_batch_window(Duration::ZERO)),
    )
    .with_api_key(Some("admin-root-key".to_owned()))
    .with_ingress_signer_token(Some("internal-signer-secret".to_owned()))
    .with_tenants(tenants)
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());

    let mut api = ApiServer::start(api_cfg).expect("start multi-shard ApiServer");
    let http_addr = api.local_addr();
    let rpc_addr = api.rpc_addr().expect("rpc_addr");

    let conn = ClientConn::connect(rpc_addr, ClientConnectConfig::default()).expect("connect");
    let client = EdgeServiceClient::new(conn);

    // Missing / invalid / ingress_signer_token / duplicate / non-Bearer -> Unauthenticated.
    let err_missing = client
        .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &CallOptions::default())
        .expect_err("missing token must fail");
    assert_eq!(err_missing.code, StatusCode::Unauthenticated);

    let err_bad = client
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::with_auth("wrong-key"),
        )
        .expect_err("wrong token must fail");
    assert_eq!(err_bad.code, StatusCode::Unauthenticated);

    // Strict privilege separation: ingress_signer_token MUST be rejected on SDK RPC edge.
    let err_signer = client
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::with_auth("internal-signer-secret"),
        )
        .expect_err("ingress_signer_token must be rejected");
    assert_eq!(err_signer.code, StatusCode::Unauthenticated);

    let err_signer_meta = client
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::default().with_meta("Authorization", "Bearer internal-signer-secret"),
        )
        .expect_err("ingress_signer_token via metadata must be rejected");
    assert_eq!(err_signer_meta.code, StatusCode::Unauthenticated);

    // Duplicate authorization metadata & wrong scheme -> Unauthenticated.
    let err_dup = client
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::default()
                .with_meta("authorization", format!("Bearer {t10_key}"))
                .with_meta("Authorization", format!("Bearer {t10_key}")),
        )
        .expect_err("duplicate authorization metadata must fail");
    assert_eq!(err_dup.code, StatusCode::Unauthenticated);

    let err_scheme = client
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::default().with_meta("authorization", format!("Basic {t10_key}")),
        )
        .expect_err("non-Bearer scheme must fail");
    assert_eq!(err_scheme.code, StatusCode::Unauthenticated);

    // Disabled tenant -> PermissionDenied.
    let err_disabled = client
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::with_auth(&t30_key),
        )
        .expect_err("disabled tenant must be rejected");
    assert_eq!(err_disabled.code, StatusCode::PermissionDenied);

    // Authorization via case-insensitive metadata works.
    let meta_opts_10 =
        CallOptions::default().with_meta("Authorization", format!("bearer {t10_key}"));
    let opts_10 = CallOptions::with_auth(&t10_key);
    let opts_20 = CallOptions::with_auth(&t20_key);
    let opts_admin = CallOptions::with_auth("admin-root-key");

    // Cross-tenant RequestId & alias isolation: identical 16-byte request_id & name produce
    // distinct JobIds and independent aliases.
    let shared_req_id = [0xAA; 16];
    let sb10 = client
        .create_sandbox(&base_create_req(shared_req_id, "svc-main"), &meta_opts_10)
        .expect("tenant 10 create");
    assert!(!sb10.deduplicated);

    let sb20 = client
        .create_sandbox(&base_create_req(shared_req_id, "svc-main"), &opts_20)
        .expect("tenant 20 create with identical request_id");
    assert!(!sb20.deduplicated);
    assert_ne!(sb10.job_id, sb20.job_id);

    // Cross-tenant isolation: Tenant 20 cannot get, terminate, or stream-exec Tenant 10's sandbox.
    let err_get = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: sb10.job_id.clone(),
            },
            &opts_20,
        )
        .expect_err("cross-tenant get must return NotFound");
    assert_eq!(err_get.code, StatusCode::NotFound);

    let err_term = client
        .terminate_sandbox(
            &TerminateSandboxRequest {
                job_id: sb10.job_id.clone(),
                grace_ms: 500,
            },
            &opts_20,
        )
        .expect_err("cross-tenant terminate must return NotFound");
    assert_eq!(err_term.code, StatusCode::NotFound);

    let mut cross_exec = client.open_stream_exec(&opts_20).expect("open stream");
    cross_exec
        .send(
            &ExecStreamRequest {
                job_id: sb10.job_id.clone(),
                stdin_chunk: b"probe".to_vec(),
            }
            .encode(),
        )
        .expect("send exec");
    let err_exec = cross_exec
        .recv_next()
        .expect_err("cross-tenant stream_exec must return NotFound");
    assert_eq!(err_exec.code, StatusCode::NotFound);

    // ListSandboxes isolation: each tenant sees only its own; admin sees both.
    let l10 = client
        .list_sandboxes(&ListSandboxesRequest { limit: 100 }, &opts_10)
        .unwrap();
    assert_eq!(l10.sandboxes.len(), 1);
    assert_eq!(l10.sandboxes[0].job_id, sb10.job_id);

    let l20 = client
        .list_sandboxes(&ListSandboxesRequest { limit: 100 }, &opts_20)
        .unwrap();
    assert_eq!(l20.sandboxes.len(), 1);
    assert_eq!(l20.sandboxes[0].job_id, sb20.job_id);

    let l_admin = client
        .list_sandboxes(&ListSandboxesRequest { limit: 100 }, &opts_admin)
        .unwrap();
    assert_eq!(l_admin.sandboxes.len(), 2);

    // HTTP -> RVRP same-tenant idempotent deduplication across 4 shards!
    let idem_http_first = "http-first-dedup-55";
    let req_http_first = derive_idem_request_id(10, "/v1/sandboxes", idem_http_first);
    let http_resp = http_post_json_idem(
        http_addr,
        "/v1/sandboxes",
        Some(&t10_key),
        Some(idem_http_first),
        r#"{"tier":"on-demand","ram_mib":256}"#,
    );
    assert_eq!(
        http_resp.status, 201,
        "HTTP create failed: {}",
        http_resp.body
    );
    let http_job_id = extract_json_str(&http_resp.body, "job_id").expect("HTTP job_id");

    let rvrp_retry = client
        .create_sandbox(&base_create_req(req_http_first, ""), &opts_10)
        .expect("RVRP retry of HTTP create");
    assert!(
        rvrp_retry.deduplicated,
        "expected deduplicated=true on RVRP retry"
    );
    assert_eq!(rvrp_retry.job_id, http_job_id);

    for (key, opts, tid, idem_key) in [
        (t10_key.as_str(), &opts_10, 10u64, "vivid-conflict-51"),
        ("admin-root-key", &opts_admin, 1u64, "vivid-conflict-52"),
    ] {
        let request_id = derive_idem_request_id(tid, "/v1/sandboxes", idem_key);
        let http = http_post_json_idem(
            http_addr,
            "/v1/sandboxes",
            Some(key),
            Some(idem_key),
            r#"{"runtime":"vivid"}"#,
        );
        assert_eq!(http.status, 201, "{}", http.body);
        let job: JobId = extract_json_str(&http.body, "job_id")
            .unwrap()
            .parse()
            .unwrap();
        let log = servers[usize::from(job.shard)].shared_log();
        let before = log.query_job(job);
        assert_eq!(
            before.create_request.unwrap().runtime,
            rvisor_protocol::JobRuntime::Vivid
        );
        let retry = CreateSandboxRequest {
            spec_digest: [0; 32],
            image_digest: [0; 32],
            preemption: PreemptionOutcome::Terminate,
            ..base_create_req(request_id, "")
        };
        let err = client.create_sandbox(&retry, opts).unwrap_err();
        assert_eq!(err.code, StatusCode::AlreadyExists);
        assert_eq!(err.message, "request_id conflicts with an existing sandbox");
        assert_eq!(log.query_job(job), before);
    }

    // RVRP -> HTTP same-tenant idempotent deduplication across 4 shards!
    let idem_rvrp_first = "rvrp-first-dedup-66";
    let req_rvrp_first = derive_idem_request_id(10, "/v1/sandboxes", idem_rvrp_first);
    let rvrp_first = client
        .create_sandbox(&base_create_req(req_rvrp_first, ""), &opts_10)
        .expect("RVRP first create");
    assert!(!rvrp_first.deduplicated);

    let retry = client
        .create_sandbox(&base_create_req(req_rvrp_first, ""), &opts_10)
        .unwrap();
    assert!(retry.deduplicated);
    assert_eq!(retry.job_id, rvrp_first.job_id);

    let http_retry = http_post_json_idem(
        http_addr,
        "/v1/sandboxes",
        Some(&t10_key),
        Some(idem_rvrp_first),
        r#"{"tier":"on-demand","ram_mib":512}"#,
    );
    assert_eq!(
        http_retry.status, 200,
        "expected HTTP 200 OK dedup, got {}: {}",
        http_retry.status, http_retry.body
    );
    assert_eq!(
        extract_json_str(&http_retry.body, "job_id").unwrap(),
        rvrp_first.job_id
    );

    // RVRP takes `image_digest` as the spec when `spec_digest` is zero; HTTP rejects
    // `image_digest` on cold create (400), while retrying without it dedups and a different
    // `spec_digest` is a 409 conflict.
    let idem_image_only = "rvrp-image-only-77";
    let req_image_only = derive_idem_request_id(10, "/v1/sandboxes", idem_image_only);
    let rvrp_image_only = client
        .create_sandbox(
            &CreateSandboxRequest {
                spec_digest: [0u8; 32],
                ..base_create_req(req_image_only, "")
            },
            &opts_10,
        )
        .expect("RVRP create naming only image_digest");
    let rejected_img = http_post_json_idem(
        http_addr,
        "/v1/sandboxes",
        Some(&t10_key),
        Some(idem_image_only),
        &format!(
            r#"{{"image_digest":"{}","tier":"on-demand","ram_mib":512}}"#,
            "22".repeat(32)
        ),
    );
    assert_eq!(rejected_img.status, 400, "{}", rejected_img.body);
    let http_same = http_post_json_idem(
        http_addr,
        "/v1/sandboxes",
        Some(&t10_key),
        Some(idem_image_only),
        r#"{"tier":"on-demand","ram_mib":512}"#,
    );
    assert_eq!(http_same.status, 200, "{}", http_same.body);
    assert_eq!(
        extract_json_str(&http_same.body, "job_id").unwrap(),
        rvrp_image_only.job_id
    );
    let other_runtime = r#"{"runtime":"vivid","ram_mib":512}"#;
    let http_other = http_post_json_idem(
        http_addr,
        "/v1/sandboxes",
        Some(&t10_key),
        Some(idem_image_only),
        other_runtime,
    );
    assert_eq!(http_other.status, 409, "{}", http_other.body);

    api.shutdown();
    for mut s in servers {
        s.shutdown();
    }

    // Also verify privilege separation in legacy open mode (no api_key, no tenants, but signer set).
    let open_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)))),
    )
    .with_ingress_signer_token(Some("open-mode-signer".to_owned()))
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let open_srv = ApiServer::start(open_cfg).expect("start open-mode ApiServer");
    let open_conn =
        ClientConn::connect(open_srv.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let open_cli = EdgeServiceClient::new(open_conn);
    assert!(
        open_cli
            .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &CallOptions::default())
            .is_ok()
    );
    let open_err = open_cli
        .list_sandboxes(
            &ListSandboxesRequest { limit: 10 },
            &CallOptions::with_auth("open-mode-signer"),
        )
        .expect_err("ingress_signer_token must be rejected even in open mode");
    assert_eq!(open_err.code, StatusCode::Unauthenticated);
}

// ============================================================================
// 4. Shared Per-Tenant Rate Limits & Per-Tier Quotas Across HTTP and RVRP
// ============================================================================

#[test]
fn shared_rate_limit_and_per_tier_quota_across_http_and_rvrp() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();

    let mut t42 = TenantRecord::new(42, "quota-tenant", TenantQuotaMode::HomeShard);
    t42.on_demand = TierQuota::new(1, 50, 2048);
    t42.spot = TierQuota::new(5, 2, 4096).with_burst(2);
    tenants.create_tenant(t42).unwrap();
    let t42_key = tenants.issue_api_key(42, "k42").unwrap().plaintext_key;

    let mut t43 = TenantRecord::new(43, "mem-tenant", TenantQuotaMode::HomeShard);
    t43.on_demand = TierQuota::new(10, 50, 512);
    tenants.create_tenant(t43).unwrap();
    let t43_key = tenants.issue_api_key(43, "k43").unwrap().plaintext_key;

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_tenants(tenants)
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");

    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts_42 = CallOptions::with_auth(&t42_key);
    let opts_43 = CallOptions::with_auth(&t43_key);

    // Consume Tenant 42's 1 OnDemand slot via HTTP.
    let od1_key = "d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1";
    let od1_id = derive_idem_request_id(42, "/v1/sandboxes", od1_key);
    let resp = http_post_json_idem(
        server.local_addr(),
        "/v1/sandboxes",
        Some(&t42_key),
        Some(od1_key),
        r#"{"tier":"on-demand","ram_mib":256}"#,
    );
    assert_eq!(resp.status, 201, "HTTP OnDemand #1 failed: {}", resp.body);

    // Second OnDemand via RVRP hits concurrent_jobs quota -> ResourceExhausted + structured details.
    let err_od2 = client
        .create_sandbox(&base_create_req([0xD2; 16], ""), &opts_42)
        .expect_err("second OnDemand must hit quota");
    assert_eq!(err_od2.code, StatusCode::ResourceExhausted);
    let det = String::from_utf8_lossy(&err_od2.details);
    assert!(
        det.contains("concurrent_jobs_exceeded") && det.contains("tier=on-demand"),
        "unexpected quota details: {det:?}"
    );

    // Idempotent retry of od1_id over RVRP MUST still succeed even while at quota cap!
    let retry_od1 = client
        .create_sandbox(&base_create_req(od1_id, ""), &opts_42)
        .expect("idempotent retry at cap must succeed");
    assert!(retry_od1.deduplicated);

    // Spot tier has its own quota and burst=2: 2 creates succeed, 3rd hits rate limit!
    for i in 0..2u8 {
        let mut req = base_create_req([0xE0 + i; 16], "");
        req.tier = JobTier::Spot;
        client.create_sandbox(&req, &opts_42).expect("spot create");
    }
    let mut spot3 = base_create_req([0xE9; 16], "");
    spot3.tier = JobTier::Spot;
    let err_rl = client
        .create_sandbox(&spot3, &opts_42)
        .expect_err("3rd spot create should exceed burst=2 rate limit");
    assert_eq!(err_rl.code, StatusCode::ResourceExhausted);
    let rl_det = String::from_utf8_lossy(&err_rl.details);
    assert!(
        rl_det.contains("rate_limit_exceeded") && rl_det.contains("retry_after_ms="),
        "unexpected rate limit details: {rl_det:?}"
    );

    // Memory quota denial on Tenant 43 -> ResourceExhausted + memory_quota_exceeded details.
    let mut big_mem = base_create_req([0xF1; 16], "");
    big_mem.memory_mib = 1024;
    let err_mem = client
        .create_sandbox(&big_mem, &opts_43)
        .expect_err("oversized memory_mib must hit memory quota");
    assert_eq!(err_mem.code, StatusCode::ResourceExhausted);
    let mem_det = String::from_utf8_lossy(&err_mem.details);
    assert!(
        mem_det.contains("memory_quota_exceeded"),
        "unexpected memory quota details: {mem_det:?}"
    );
}

// ============================================================================
// 5. StreamExec: Bidi Echo, Flow Control, OOM Caps, Cancel & Deadline Expiry
// ============================================================================

#[test]
fn stream_exec_bidi_backpressure_caps_cancel_and_deadline() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");

    let conn = ClientConn::connect(
        server.rpc_addr().unwrap(),
        ClientConnectConfig {
            initial_stream_window: 16 * 1024,
            initial_conn_window: 64 * 1024,
            ..ClientConnectConfig::default()
        },
    )
    .unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    let sb = client
        .create_sandbox(&base_create_req([0x71; 16], "exec-box"), &opts)
        .expect("create exec sandbox");

    // 5a. Bidirectional echo + half-close (also tests empty job_id on subsequent frames).
    let mut echo = client.open_stream_exec(&opts).expect("open echo stream");
    for (idx, part) in ["hello-", "rvrp-", "edge"].iter().enumerate() {
        echo.send(
            &ExecStreamRequest {
                job_id: if idx == 0 {
                    sb.job_id.clone()
                } else {
                    String::new()
                },
                stdin_chunk: part.as_bytes().to_vec(),
            }
            .encode(),
        )
        .expect("send echo part");
        match echo.recv_next().expect("recv echo part") {
            RecvItem::Data(b) => {
                let c = ExecStreamChunk::decode(&b).unwrap();
                assert_eq!(c.seq, idx as u32);
                assert_eq!(c.data, part.as_bytes());
            }
            other => panic!("expected Data, got {other:?}"),
        }
    }
    echo.close_send().expect("half-close");
    assert_eq!(echo.recv_next().expect("EndOk"), RecvItem::EndOk);

    // 5b. Flow-control streaming (64 KiB across 16 KiB stream window via 16 x 4 KiB chunks).
    let mut bulk = client.open_stream_exec(&opts).expect("open bulk stream");
    let payload = vec![b'x'; 4096];
    for expected_seq in 0..16u32 {
        bulk.send(
            &ExecStreamRequest {
                job_id: if expected_seq == 0 {
                    sb.job_id.clone()
                } else {
                    String::new()
                },
                stdin_chunk: payload.clone(),
            }
            .encode(),
        )
        .expect("send bulk chunk");
        match bulk.recv_next().expect("recv bulk chunk") {
            RecvItem::Data(b) => {
                let c = ExecStreamChunk::decode(&b).unwrap();
                assert_eq!(c.seq, expected_seq);
                assert_eq!(c.data.len(), 4096);
            }
            other => panic!("expected bulk chunk {expected_seq}, got {other:?}"),
        }
    }
    bulk.close_send().expect("half-close bulk");
    assert_eq!(bulk.recv_next().expect("bulk EndOk"), RecvItem::EndOk);

    // 5c. Reject malformed job_id and mid-stream target sandbox switching.
    let mut bad_id = client.open_stream_exec(&opts).unwrap();
    bad_id
        .send(
            &ExecStreamRequest {
                job_id: "not-a-job-id".to_owned(),
                stdin_chunk: b"x".to_vec(),
            }
            .encode(),
        )
        .unwrap();
    assert_eq!(
        bad_id.recv_next().unwrap_err().code,
        StatusCode::InvalidArgument
    );

    let other_sb = client
        .create_sandbox(&base_create_req([0x72; 16], "exec-box-2"), &opts)
        .expect("create second exec sandbox");
    let mut switch_st = client.open_stream_exec(&opts).unwrap();
    switch_st
        .send(
            &ExecStreamRequest {
                job_id: sb.job_id.clone(),
                stdin_chunk: b"first".to_vec(),
            }
            .encode(),
        )
        .unwrap();
    assert!(matches!(switch_st.recv_next().unwrap(), RecvItem::Data(_)));
    switch_st
        .send(
            &ExecStreamRequest {
                job_id: other_sb.job_id.clone(),
                stdin_chunk: b"second".to_vec(),
            }
            .encode(),
        )
        .unwrap();
    assert_eq!(
        switch_st.recv_next().unwrap_err().code,
        StatusCode::InvalidArgument
    );

    // 5d. Mid-stream CANCEL interrupts open stream promptly and keeps connection healthy.
    let mut cancel_st = client.open_stream_exec(&opts).unwrap();
    cancel_st
        .send(
            &ExecStreamRequest {
                job_id: sb.job_id.clone(),
                stdin_chunk: b"open".to_vec(),
            }
            .encode(),
        )
        .unwrap();
    assert!(matches!(cancel_st.recv_next().unwrap(), RecvItem::Data(_)));
    cancel_st.cancel();
    drop(cancel_st);

    // Connection must still serve unary RPCs immediately after CANCEL.
    let got = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: sb.job_id.clone(),
            },
            &opts,
        )
        .expect("connection healthy after cancel");
    assert_eq!(got.name, "exec-box");

    // 5e. Deadline expiry terminates open stream promptly with DeadlineExceeded.
    let short_opts = CallOptions::default().with_deadline(Duration::from_millis(90));
    let mut dl_st = client.open_stream_exec(&short_opts).unwrap();
    let t0 = Instant::now();
    dl_st
        .send(
            &ExecStreamRequest {
                job_id: sb.job_id.clone(),
                stdin_chunk: b"wait".to_vec(),
            }
            .encode(),
        )
        .unwrap();
    let err = loop {
        match dl_st.recv_next() {
            Ok(RecvItem::Data(_)) => continue,
            Ok(other) => panic!("expected DeadlineExceeded, got {other:?}"),
            Err(e) => break e,
        }
    };
    assert_eq!(err.code, StatusCode::DeadlineExceeded);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "deadline stream took too long: {:?}",
        t0.elapsed()
    );
}

// ============================================================================
// 6. Graceful GOAWAY Drain (`ApiServer::initiate_rpc_drain`)
// ============================================================================

#[test]
fn graceful_goaway_drain_finishes_inflight_and_rejects_new() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");

    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    let sb = client
        .create_sandbox(&base_create_req([0x81; 16], "drain-box"), &opts)
        .expect("create drain sandbox");

    // Open an in-flight stream and exchange the first chunk before initiating drain.
    let mut inflight = client.open_stream_exec(&opts).expect("open inflight");
    inflight
        .send(
            &ExecStreamRequest {
                job_id: sb.job_id.clone(),
                stdin_chunk: b"chunk-0".to_vec(),
            }
            .encode(),
        )
        .expect("send inflight 0");
    match inflight.recv_next().expect("recv inflight 0") {
        RecvItem::Data(b) => {
            let c = ExecStreamChunk::decode(&b).unwrap();
            assert_eq!(c.seq, 0);
            assert_eq!(c.data, b"chunk-0");
        }
        other => panic!("expected inflight chunk 0, got {other:?}"),
    }

    server.initiate_rpc_drain();

    // Wait briefly for GOAWAY frame delivery.
    let wait_deadline = Instant::now() + Duration::from_secs(2);
    while !client.conn().is_draining() && Instant::now() < wait_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        client.conn().is_draining(),
        "expected client to observe GOAWAY drain"
    );

    // New RPCs on the draining connection must be refused with Unavailable.
    let err_new = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: sb.job_id.clone(),
            },
            &opts,
        )
        .expect_err("new stream after GOAWAY must fail");
    assert_eq!(err_new.code, StatusCode::Unavailable);

    // The already in-flight stream must complete remaining chunks and EndOk cleanly!
    for expected_seq in 1..3u32 {
        let data = format!("chunk-{expected_seq}").into_bytes();
        inflight
            .send(
                &ExecStreamRequest {
                    job_id: String::new(),
                    stdin_chunk: data.clone(),
                }
                .encode(),
            )
            .expect("send inflight follow-up");
        match inflight.recv_next().expect("recv inflight chunk") {
            RecvItem::Data(b) => {
                let c = ExecStreamChunk::decode(&b).unwrap();
                assert_eq!(c.seq, expected_seq);
                assert_eq!(c.data, data);
            }
            other => panic!("expected inflight chunk {expected_seq}, got {other:?}"),
        }
    }
    inflight.close_send().expect("half-close inflight");
    assert_eq!(
        inflight.recv_next().expect("inflight EndOk"),
        RecvItem::EndOk
    );
}

// ============================================================================
// 7. CLI Flag Validation, Live Binary Startup & HTTP `"kind"` Validation (#161)
// ============================================================================

#[test]
fn cli_rpc_flag_validation_live_startup_and_http_kind_validation() {
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-api");
    let temp = temp_dir("cli-flags");

    // 7a. --rpc-tls-cert without --rpc-tls-key fails cleanly.
    let out1 = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            temp.path().to_str().unwrap(),
            "--rpc-listen",
            "127.0.0.1:0",
            "--rpc-tls-cert",
            "dummy-cert.pem",
        ])
        .output()
        .expect("run rvisor-infra-api");
    assert!(!out1.status.success(), "expected non-zero exit");
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        stderr1.contains("--rpc-tls-key"),
        "expected stderr to mention --rpc-tls-key, got: {stderr1}"
    );

    // 7b. TLS flags without --rpc-listen fail cleanly.
    let out2 = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            temp.path().to_str().unwrap(),
            "--rpc-tls-cert",
            "dummy-cert.pem",
            "--rpc-tls-key",
            "dummy-key.pem",
        ])
        .output()
        .expect("run rvisor-infra-api");
    assert!(!out2.status.success(), "expected non-zero exit");
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr2.contains("--rpc-listen"),
        "expected stderr to mention --rpc-listen, got: {stderr2}"
    );

    // 7c. Live binary startup with both HTTP and RVRP listeners + HTTP `"kind"` validation (#161).
    let state_dir = temp.path().join("live-state");
    fs::create_dir_all(&state_dir).unwrap();
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--rpc-listen",
        "127.0.0.1:0",
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--api-key",
        "cli-secret-key",
    ]);
    let mut child = ChildGuard::spawn(&mut cmd);

    let mut reader = BufReader::new(child.stdout_mut());
    let mut line1 = String::new();
    let mut line2 = String::new();
    let mut line3 = String::new();
    reader.read_line(&mut line1).expect("read listening line");
    reader
        .read_line(&mut line2)
        .expect("read internal_listen line");
    reader.read_line(&mut line3).expect("read rpc_listen line");

    let http_addr: SocketAddr = line1
        .trim()
        .strip_prefix("listening=")
        .unwrap_or_else(|| panic!("unexpected line1: {line1:?}"))
        .parse()
        .expect("parse http addr");
    let _internal_addr: SocketAddr = line2
        .trim()
        .strip_prefix("internal_listen=")
        .unwrap_or_else(|| panic!("unexpected line2: {line2:?}"))
        .parse()
        .expect("parse internal addr");
    let rpc_addr: SocketAddr = line3
        .trim()
        .strip_prefix("rpc_listen=")
        .unwrap_or_else(|| panic!("unexpected line3: {line3:?}"))
        .parse()
        .expect("parse rpc addr");

    // Live RVRP call against CLI-spawned server.
    let conn = ClientConn::connect(rpc_addr, ClientConnectConfig::default()).expect("connect CLI");
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::with_auth("cli-secret-key");
    let created = client
        .create_sandbox(&base_create_req([0x91; 16], "cli-sb"), &opts)
        .expect("CLI RVRP create");
    let got = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: created.job_id,
            },
            &opts,
        )
        .expect("CLI RVRP get");
    assert_eq!(got.name, "cli-sb");

    // Issue #161: Explicit `"kind"` validation on HTTP POST /v1/sandboxes.
    let ok_sb = http_post_json(
        http_addr,
        "/v1/sandboxes",
        Some("cli-secret-key"),
        r#"{"kind":"sandbox","tier":"on-demand"}"#,
    );
    assert_eq!(ok_sb.status, 201, "kind=sandbox failed: {}", ok_sb.body);

    for (img_body, expected_kind) in [
        (r#"{"kind":"image-build"}"#, "image-build"),
        (r#"{"kind":"image_build"}"#, "image_build"),
    ] {
        let resp = http_post_json(http_addr, "/v1/sandboxes", Some("cli-secret-key"), img_body);
        assert_eq!(
            resp.status, 501,
            "expected 501 for {img_body}, got {}: {}",
            resp.status, resp.body
        );
        assert!(
            resp.body.contains(r#""error":"unsupported_job_kind""#),
            "expected unsupported_job_kind in {}",
            resp.body
        );
        assert!(
            resp.body.contains(expected_kind),
            "expected {expected_kind} in {}",
            resp.body
        );
    }

    for (body, name) in [
        (r#"{"kind":"function"}"#, "function"),
        (r#"{"kind":"workflow"}"#, "workflow"),
    ] {
        let resp = http_post_json(http_addr, "/v1/sandboxes", Some("cli-secret-key"), body);
        assert_eq!(resp.status, 501, "{body}: {}", resp.body);
        assert!(
            resp.body.contains(r#""error":"unsupported_job_kind""#),
            "{}",
            resp.body
        );
        assert!(resp.body.contains(name), "expected {name} in {}", resp.body);
    }

    let batch = http_post_json(
        http_addr,
        "/v1/sandboxes",
        Some("cli-secret-key"),
        r#"{"kind":"sandbox","tier":"batch","within_ms":60000}"#,
    );
    assert_eq!(
        batch.status, 501,
        "tier=batch without --enable-batch-tier: {}",
        batch.body
    );
    assert!(
        batch.body.contains(r#""error":"unsupported_job_tier""#),
        "{}",
        batch.body
    );
    assert!(batch.body.contains("batch"), "{}", batch.body);

    for bad_body in [r#"{"kind":"bogus"}"#, r#"{"kind":123}"#] {
        let resp = http_post_json(http_addr, "/v1/sandboxes", Some("cli-secret-key"), bad_body);
        assert_eq!(
            resp.status, 400,
            "expected 400 for {bad_body}, got {}: {}",
            resp.status, resp.body
        );
        assert!(
            resp.body.contains(r#""error":"invalid_job_kind""#),
            "expected invalid_job_kind in {}",
            resp.body
        );
    }
}

// ============================================================================
// 8. Adversarial Regressions: M1 Auth Smuggling, M2 Alias ABA, M3 HoL, m1 Flood
// ============================================================================

#[test]
fn auth_dual_channel_smuggling_open_mode_signer_and_control_chars() {
    // 8a. Authenticated mode: dual-channel smuggling, duplicate metadata, and control chars.
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_api_key(Some("valid-admin-key".to_owned()))
    .with_ingress_signer_token(Some("signer-key-xyz".to_owned()))
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start auth ApiServer");
    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let client = EdgeServiceClient::new(conn);

    // Dual-channel smuggling: BOTH auth_token AND authorization metadata (even if valid!).
    let dual_opts = CallOptions::with_auth("valid-admin-key")
        .with_meta("Authorization", "Bearer valid-admin-key");
    let err_dual = client
        .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &dual_opts)
        .expect_err("dual-channel auth must be rejected");
    assert_eq!(err_dual.code, StatusCode::Unauthenticated);

    // Duplicate authorization metadata.
    let dup_opts = CallOptions::default()
        .with_meta("authorization", "Bearer valid-admin-key")
        .with_meta("Authorization", "Bearer valid-admin-key");
    assert_eq!(
        client
            .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &dup_opts)
            .unwrap_err()
            .code,
        StatusCode::Unauthenticated
    );

    // Control characters, whitespace, DEL, and non-ASCII rejected on both channels.
    for bad in [
        "valid-admin-key\r\n",
        "valid\0key",
        "valid\x1fkey",
        "valid\x7fkey",
        "valid key",
        "valid\u{00A0}key",
    ] {
        assert_eq!(
            client
                .list_sandboxes(
                    &ListSandboxesRequest { limit: 10 },
                    &CallOptions::with_auth(bad)
                )
                .unwrap_err()
                .code,
            StatusCode::Unauthenticated,
            "expected Unauthenticated for auth_token={bad:?}"
        );
        assert_eq!(
            client
                .list_sandboxes(
                    &ListSandboxesRequest { limit: 10 },
                    &CallOptions::default().with_meta("authorization", format!("Bearer {bad}")),
                )
                .unwrap_err()
                .code,
            StatusCode::Unauthenticated,
            "expected Unauthenticated for authorization metadata={bad:?}"
        );
    }

    // 8b. Open mode (no admin key, no tenants, ingress_signer_token configured):
    // rejects ingress_signer_token on BOTH channels and on dual-channel smuggling.
    let open_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let open_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(open_log),
    )
    .with_ingress_signer_token(Some("open-signer-secret".to_owned()))
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let open_srv = ApiServer::start(open_cfg).expect("start open ApiServer");
    let open_conn =
        ClientConn::connect(open_srv.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let open_cli = EdgeServiceClient::new(open_conn);

    // Plain open-mode call succeeds.
    assert!(
        open_cli
            .list_sandboxes(&ListSandboxesRequest { limit: 10 }, &CallOptions::default())
            .is_ok()
    );

    // Signer token in auth_token -> Unauthenticated.
    assert_eq!(
        open_cli
            .list_sandboxes(
                &ListSandboxesRequest { limit: 10 },
                &CallOptions::with_auth("open-signer-secret"),
            )
            .unwrap_err()
            .code,
        StatusCode::Unauthenticated
    );

    // Signer token in authorization metadata -> Unauthenticated.
    assert_eq!(
        open_cli
            .list_sandboxes(
                &ListSandboxesRequest { limit: 10 },
                &CallOptions::default().with_meta("Authorization", "Bearer open-signer-secret"),
            )
            .unwrap_err()
            .code,
        StatusCode::Unauthenticated
    );

    // Signer token smuggled in authorization metadata alongside a dummy auth_token -> Unauthenticated.
    assert_eq!(
        open_cli
            .list_sandboxes(
                &ListSandboxesRequest { limit: 10 },
                &CallOptions::with_auth("dummy")
                    .with_meta("Authorization", "Bearer open-signer-secret"),
            )
            .unwrap_err()
            .code,
        StatusCode::Unauthenticated
    );
}

#[test]
fn idempotent_retry_never_rolls_back_rebound_or_deleted_alias() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let tenants = TenantRegistry::new();
    let mut t50 = TenantRecord::new(50, "alias-aba-tenant", TenantQuotaMode::HomeShard);
    t50.on_demand = TierQuota::unlimited();
    tenants.create_tenant(t50).unwrap();
    let t50_key = tenants.issue_api_key(50, "k50").unwrap().plaintext_key;

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log.clone()),
    )
    .with_tenants(tenants)
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");

    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::with_auth(&t50_key);

    // Invalid alias syntax must fail fast BEFORE creating a job in the shard log.
    let bad_name_err = client
        .create_sandbox(&base_create_req([0xA0; 16], "bad_alias!"), &opts)
        .expect_err("invalid alias must fail");
    assert_eq!(bad_name_err.code, StatusCode::InvalidArgument);
    assert!(
        shared_log.list_jobs().is_empty(),
        "invalid alias must not create an orphan sandbox"
    );

    // 1. Create sandbox A with name="web".
    let req_a = base_create_req([0xA1; 16], "web");
    let resp_a = client.create_sandbox(&req_a, &opts).expect("create A");
    assert!(!resp_a.deduplicated);
    let job_a: JobId = resp_a.job_id.parse().unwrap();
    assert_eq!(server.aliases().get(50, "web").unwrap().job_id, job_a);

    assert_eq!(
        server
            .aliases()
            .lookup_by_network(job_a.private_network_id().unwrap(), "web"),
        Some(job_a)
    );

    // 2. Rebind "web" to sandbox B.
    let req_b = base_create_req([0xB2; 16], "web");
    let resp_b = client.create_sandbox(&req_b, &opts).expect("create B");
    assert!(!resp_b.deduplicated);
    let job_b: JobId = resp_b.job_id.parse().unwrap();
    assert_ne!(job_a, job_b);
    assert_eq!(server.aliases().get(50, "web").unwrap().job_id, job_b);

    assert_eq!(
        server
            .aliases()
            .lookup_by_network(job_a.private_network_id().unwrap(), "web"),
        None
    );

    // 3. Replay A's CreateSandbox request_id with name="web": must return deduplicated A
    //    WITHOUT rolling back "web" -> A!
    let replay_a1 = client
        .create_sandbox(&req_a, &opts)
        .expect("idempotent replay A #1");
    assert!(replay_a1.deduplicated);
    assert_eq!(replay_a1.job_id, job_a.to_string());
    assert_eq!(
        server.aliases().get(50, "web").unwrap().job_id,
        job_b,
        "stale idempotent retry rolled back rebound alias!"
    );

    // 4. Delete "web" and replay A again: must NOT resurrect "web" -> A!
    assert!(server.aliases().delete(50, "web").is_some());
    assert!(server.aliases().get(50, "web").is_none());

    let replay_a2 = client
        .create_sandbox(&req_a, &opts)
        .expect("idempotent replay A #2");
    assert!(replay_a2.deduplicated);
    assert_eq!(replay_a2.job_id, job_a.to_string());
    assert!(
        server.aliases().get(50, "web").is_none(),
        "stale idempotent retry resurrected deleted alias!"
    );
}

#[test]
fn terminate_off_event_loop_prevents_hol_blocking_on_shared_conn() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(2)));
    let worker = MockWorker::start(TerminateStatus::Delivered);
    shared_log.register_worker(WorkerSummary {
        worker_id: 88,
        identity: "worker-88".to_owned(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(4),
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 16384,
        free_memory_mib: 16384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log.clone()),
    )
    .with_terminate_wait_timeout(Duration::from_millis(800))
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");
    let rpc_addr = server.rpc_addr().unwrap();

    let conn = ClientConn::connect(rpc_addr, ClientConnectConfig::default()).unwrap();
    let client = Arc::new(EdgeServiceClient::new(conn));
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    // Create an unplaced sandbox whose TerminateSandbox will wait ~500ms for placement,
    // plus a sibling sandbox for concurrent queries.
    let sb_unplaced = client
        .create_sandbox(&base_create_req([0xC1; 16], "slow-term"), &opts)
        .unwrap();
    let sb_other = client
        .create_sandbox(&base_create_req([0xC2; 16], "fast-sibling"), &opts)
        .unwrap();

    // Launch slow TerminateSandbox (waiting 500ms on placement) on the shared multiplexed ClientConn.
    let cli_bg = Arc::clone(&client);
    let term_handle = thread::spawn(move || {
        let t0 = Instant::now();
        let res = cli_bg.terminate_sandbox(
            &TerminateSandboxRequest {
                job_id: sb_unplaced.job_id,
                grace_ms: 500,
            },
            &CallOptions::default().with_deadline(Duration::from_millis(500)),
        );
        (res, t0.elapsed())
    });

    // Give TerminateSandbox time to enter its placement-wait loop on its stream thread.
    thread::sleep(Duration::from_millis(40));

    // Sibling PING, GetSandbox, and CreateSandbox on the EXACT SAME ClientConn must finish
    // in milliseconds while TerminateSandbox is still blocked!
    let t_siblings = Instant::now();
    let ping_rtt = client
        .conn()
        .ping(Duration::from_secs(2))
        .expect("sibling PING must succeed promptly");
    let got = client
        .get_sandbox(
            &GetSandboxRequest {
                job_id: sb_other.job_id,
            },
            &opts,
        )
        .expect("sibling GetSandbox must succeed promptly");
    assert_eq!(got.name, "fast-sibling");
    let created = client
        .create_sandbox(&base_create_req([0xC3; 16], "sibling-create"), &opts)
        .expect("sibling CreateSandbox must succeed promptly");
    let sibling_elapsed = t_siblings.elapsed();

    assert!(
        sibling_elapsed < Duration::from_millis(250),
        "sibling RPCs were head-of-line blocked by TerminateSandbox! elapsed={sibling_elapsed:?}, ping={ping_rtt:?}"
    );

    let (term_res, term_elapsed) = term_handle.join().unwrap();
    assert_eq!(term_res.unwrap_err().code, StatusCode::DeadlineExceeded);
    assert!(
        term_elapsed >= Duration::from_millis(450),
        "expected slow terminate to wait ~500ms, waited {term_elapsed:?}"
    );

    // Also verify SyncClientConn::call_unary_slice works seamlessly with stream-dispatched TerminateSandbox.
    let job_placed: JobId = created.job_id.parse().unwrap();
    shared_log
        .append_placement(
            LeaderTerm(2),
            PlacementRecord::assigned(job_placed, 88, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap();
    let mut sync_conn =
        SyncClientConn::connect(rpc_addr, ClientConnectConfig::default()).expect("sync connect");
    let req_bytes = TerminateSandboxRequest {
        job_id: job_placed.to_string(),
        grace_ms: 1234,
    }
    .encode();
    let raw_resp = sync_conn
        .call_unary_slice(METHOD_TERMINATE_SANDBOX, &req_bytes, &opts)
        .expect("SyncClientConn terminate must succeed");
    let term_resp = TerminateSandboxResponse::decode(raw_resp).expect("decode terminate resp");
    assert_eq!(term_resp.status, TerminateStatus::Delivered as u8);
    assert_eq!(worker.take_received()[0].grace_ms, 1234);
}

#[test]
fn stream_exec_bounds_infinite_empty_frames_with_resource_exhausted() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    )
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");

    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(10));

    let sb = client
        .create_sandbox(&base_create_req([0xD9; 16], "empty-flood"), &opts)
        .unwrap();

    let empty_frame = ExecStreamRequest {
        job_id: sb.job_id,
        stdin_chunk: Vec::new(),
    }
    .encode();

    let mut st = client.open_stream_exec(&opts).unwrap();
    // Send 16,385 empty frames (exceeding MAX_EXEC_TOTAL_CHUNKS = 16,384).
    for _ in 0..16_385 {
        if st.send(&empty_frame).is_err() {
            break;
        }
    }
    let _ = st.close_send();

    let err = st
        .recv_next()
        .expect_err("empty ExecStreamRequest flood must be capped");
    assert_eq!(err.code, StatusCode::ResourceExhausted);
}

#[test]
fn list_sandboxes_above_256_jobs_preserves_tier_preemption_and_limits_over_remote_log() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let log_server = LogServer::bind("127.0.0.1:0", shared_log).expect("bind remote log");

    let api_cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(log_server.local_addr()),
    )
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    let server = ApiServer::start(api_cfg).expect("start ApiServer");

    let conn =
        ClientConn::connect(server.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(30));

    // Create 257 sandboxes (> LIST_ENRICH_QUERY_CAP = 256) with mixed tiers, preemption outcomes,
    // and requested CPU/memory limits so `ListSandboxes` uses the `JobSummary` list row directly.
    const TOTAL: usize = 257;
    let mut expected = Vec::with_capacity(TOTAL);
    for i in 0..TOTAL {
        let mut req_id = [0u8; 16];
        req_id[0] = 0xE1;
        req_id[8..16].copy_from_slice(&(i as u64).to_le_bytes());
        let (tier, preemption) = match i % 3 {
            0 => (
                rvisor_rpc::edge::JobTier::Spot,
                rvisor_rpc::edge::PreemptionOutcome::Stop,
            ),
            1 => (
                rvisor_rpc::edge::JobTier::Spot,
                rvisor_rpc::edge::PreemptionOutcome::Terminate,
            ),
            _ => (
                rvisor_rpc::edge::JobTier::OnDemand,
                rvisor_rpc::edge::PreemptionOutcome::Move,
            ),
        };
        let cpu_millis = 250 + ((i as u32 % 8) * 250);
        let memory_mib = 256 + ((i as u32 % 4) * 256);
        let mut req = base_create_req(req_id, "");
        req.tier = tier;
        req.preemption = preemption;
        req.cpu_millis = cpu_millis;
        req.memory_mib = memory_mib;
        let created = client
            .create_sandbox(&req, &opts)
            .expect("create sandbox for >256 list test");
        expected.push((created.job_id, tier, preemption, cpu_millis, memory_mib));
    }

    let list = client
        .list_sandboxes(&ListSandboxesRequest { limit: 0 }, &opts)
        .expect("list 257 sandboxes");
    assert_eq!(list.sandboxes.len(), TOTAL);
    for (rec, (job_id, tier, preemption, cpu_millis, memory_mib)) in
        list.sandboxes.iter().zip(expected.iter())
    {
        assert_eq!(&rec.job_id, job_id);
        assert_eq!(rec.tier, *tier, "job {job_id} tier mismatch");
        assert_eq!(
            rec.preemption, *preemption,
            "job {job_id} preemption mismatch"
        );
        assert_eq!(
            rec.cpu_millis, *cpu_millis,
            "job {job_id} cpu_millis mismatch"
        );
        assert_eq!(
            rec.memory_mib, *memory_mib,
            "job {job_id} memory_mib mismatch"
        );
    }
}
