#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};

use rvisor_rpc::edge::{
    CreateSandboxRequest, CreateSandboxResponse, ExecStreamChunk, ExecStreamRequest,
    GetSandboxRequest, ListSandboxesRequest, ListSandboxesResponse, METHOD_CREATE_SANDBOX,
    METHOD_GET_SANDBOX, METHOD_LIST_SANDBOXES, METHOD_STREAM_EXEC, METHOD_TERMINATE_SANDBOX,
    SandboxRecord, SandboxState, TerminateSandboxRequest, TerminateSandboxResponse,
};
use rvisor_rpc::{
    RequestContext, RpcError, RpcHandler, ServerStream, StatusCode, WireBuf, WireCursor,
    data_method_id,
};

pub const AUTH_TOKEN: &str = "rvisor-test-token-42";

// Data-service opcodes tested on the unified RVRP wire.
pub const OP_RING_APPEND: u16 = 0x0101;
pub const OP_RING_FETCH: u16 = 0x0102;
pub const OP_DATA_ERROR_DETAILS: u16 = 0x01FF;

// ============================================================================
// Pure safe Rust ephemeral ECDSA P-256 self-signed X.509 v3 cert generator
// (via `ring` only — zero `rcgen`, zero `openssl`, zero committed private keys)
// ============================================================================

pub struct EphemeralTlsMaterial {
    pub ca_cert_pem: Vec<u8>,
    pub server_cert_pem: Vec<u8>,
    pub server_key_pem: Vec<u8>,
}

/// Generate an ephemeral 2-cert ECDSA P-256 chain (root CA with `cA=TRUE` signing
/// an end-entity `localhost` / `127.0.0.1` leaf cert with `cA=FALSE`) using `ring`.
/// Accepted strictly by both `rustls-webpki` and OpenSSL 3.x TLS 1.3.
pub fn generate_ephemeral_localhost_tls() -> EphemeralTlsMaterial {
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

    // 1. Ephemeral Test Root CA (BasicConstraints: cA=TRUE, KeyUsage: keyCertSign)
    let ca_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .expect("ring generate CA P-256 PKCS#8");
    let ca_kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, ca_pkcs8.as_ref(), &rng)
        .expect("parse CA keypair");
    let ca_name = der_seq(&[der_set(&[der_seq(&[
        der_oid(OID_CN),
        der_tlv(0x0c, b"rvisor-test-ca"),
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
                der_tlv(0x04, &der_bit_string(&[0x04], 2)), // keyCertSign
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

    // 2. End-entity leaf cert for localhost / 127.0.0.1 (BasicConstraints: cA=FALSE, signed by CA)
    let leaf_pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .expect("ring generate leaf P-256 PKCS#8");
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
                der_tlv(0x04, &der_seq(&[])), // cA defaults to FALSE
            ]),
            der_seq(&[
                der_oid(OID_KEY_USAGE),
                der_tlv(0x01, &[0xff]),
                der_tlv(0x04, &der_bit_string(&[0x80], 7)), // digitalSignature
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
    let leaf_sig = ca_kp.sign(&rng, &leaf_tbs).expect("sign leaf TBS with CA");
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

// ============================================================================
// Reference EdgeService + DataService handler for 11-property conformance tests
// ============================================================================

pub struct ConformanceHandler {
    pub require_auth: bool,
    pub next_seq: AtomicU64,
    pub sandboxes: Mutex<HashMap<(u16, u64), SandboxRecord>>,
    pub exec_cancelled_observed: AtomicBool,
    pub slow_stream_blocked_ms: AtomicU64,
    pub last_meta_seen: Mutex<Vec<(String, String)>>,
    pub last_flags_seen: Mutex<u8>,
    pub ring_items: Mutex<Vec<Vec<u8>>>,
}

impl ConformanceHandler {
    pub fn new(require_auth: bool) -> Arc<Self> {
        Arc::new(Self {
            require_auth,
            next_seq: AtomicU64::new(1),
            sandboxes: Mutex::new(HashMap::new()),
            exec_cancelled_observed: AtomicBool::new(false),
            slow_stream_blocked_ms: AtomicU64::new(0),
            last_meta_seen: Mutex::new(Vec::new()),
            last_flags_seen: Mutex::new(0),
            ring_items: Mutex::new(Vec::new()),
        })
    }

    fn check_auth(&self, ctx: &RequestContext) -> Result<(), RpcError> {
        if !self.require_auth {
            return Ok(());
        }
        match ctx.auth_token.as_deref() {
            Some(tok) if tok == AUTH_TOKEN => Ok(()),
            _ => Err(RpcError::new(
                StatusCode::Unauthenticated,
                "missing or invalid bearer token",
            )),
        }
    }
}

impl RpcHandler for ConformanceHandler {
    fn is_streaming(&self, method_id: u16) -> bool {
        method_id == METHOD_STREAM_EXEC
    }

    fn handle_unary(&self, ctx: &RequestContext, req_body: &[u8]) -> Result<Vec<u8>, RpcError> {
        *self.last_flags_seen.lock().unwrap() = ctx.flags;
        *self.last_meta_seen.lock().unwrap() = ctx.metadata.clone();

        // Data-service opcodes on unified RVRP framing (0x1000..=0x1FFF)
        if ctx.method_id == data_method_id(OP_RING_APPEND) {
            let mut cur = WireCursor::new(req_body);
            let _obj_id = cur.read_u64()?;
            let count = cur.read_u32()? as usize;
            let mut ring = self.ring_items.lock().unwrap();
            let first = ring.len() as u64;
            for _ in 0..count {
                ring.push(cur.read_bytes()?);
            }
            let last = ring.len().saturating_sub(1) as u64;
            let tail = ring.len() as u64;
            let mut wb = WireBuf::with_capacity(24);
            wb.put_u64(first);
            wb.put_u64(last);
            wb.put_u64(tail);
            return Ok(wb.into_vec());
        }
        if ctx.method_id == data_method_id(OP_RING_FETCH) {
            let mut cur = WireCursor::new(req_body);
            let _obj_id = cur.read_u64()?;
            let _reader = cur.read_string()?;
            let from_seq = cur.read_u64()? as usize;
            let max_items = cur.read_u32()? as usize;
            let ring = self.ring_items.lock().unwrap();
            let end = (from_seq + max_items).min(ring.len());
            let mut wb = WireBuf::with_capacity(128);
            wb.put_u64(end as u64);
            wb.put_u64(ring.len() as u64);
            wb.put_u32((end.saturating_sub(from_seq)) as u32);
            for (i, item) in ring[from_seq..end].iter().enumerate() {
                wb.put_u64((from_seq + i) as u64);
                wb.put_bytes(item);
            }
            return Ok(wb.into_vec());
        }
        if ctx.method_id == data_method_id(OP_DATA_ERROR_DETAILS) {
            let mut det = WireBuf::with_capacity(16);
            det.put_u64(4200);
            det.put_u64(100);
            return Err(RpcError::with_details(
                StatusCode::RingLagged,
                "ring cursor lagged behind retention window",
                det.into_vec(),
            ));
        }

        self.check_auth(ctx)?;

        match ctx.method_id {
            METHOD_CREATE_SANDBOX => {
                let req = CreateSandboxRequest::decode(req_body)?;
                if req.name.is_empty() {
                    return Err(RpcError::new(
                        StatusCode::InvalidArgument,
                        "name must be non-empty",
                    ));
                }
                if req.name == "sleep-deadline" {
                    while Instant::now() < ctx.deadline_at {
                        thread::sleep(Duration::from_millis(5));
                    }
                    return Err(RpcError::new(
                        StatusCode::DeadlineExceeded,
                        "server handler deadline exceeded",
                    ));
                }
                let job_seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
                let job_shard = 1u16;
                let rec = SandboxRecord {
                    job_shard,
                    job_seq,
                    state: SandboxState::Running,
                    tier: req.tier,
                    preemption: req.preemption,
                    worker_id: 7,
                    attempt: 1,
                    epoch: 1,
                    cpu_millis: req.cpu_millis,
                    memory_mib: req.memory_mib,
                    exit_code: 0,
                    exit_count: 0,
                    name: req.name,
                    last_snapshot: [0; 32],
                    exit_reason: rvisor_rpc::edge::SandboxExitReason::None,
                };
                self.sandboxes
                    .lock()
                    .unwrap()
                    .insert((job_shard, job_seq), rec);
                Ok(CreateSandboxResponse {
                    job_shard,
                    job_seq,
                    state: SandboxState::Running,
                    deduplicated: false,
                    worker_id: 7,
                    attempt: 1,
                    epoch: 1,
                }
                .encode())
            }
            METHOD_GET_SANDBOX => {
                let req = GetSandboxRequest::decode(req_body)?;
                let map = self.sandboxes.lock().unwrap();
                let Some(rec) = map.get(&(req.job_shard, req.job_seq)) else {
                    return Err(RpcError::new(StatusCode::NotFound, "sandbox not found"));
                };
                Ok(rec.encode())
            }
            METHOD_LIST_SANDBOXES => {
                let req = ListSandboxesRequest::decode(req_body)?;
                let map = self.sandboxes.lock().unwrap();
                let mut items: Vec<SandboxRecord> = map.values().cloned().collect();
                items.sort_by_key(|s| (s.job_shard, s.job_seq));
                if req.limit > 0 && items.len() > req.limit as usize {
                    items.truncate(req.limit as usize);
                }
                Ok(ListSandboxesResponse { sandboxes: items }.encode())
            }
            METHOD_TERMINATE_SANDBOX => {
                let req = TerminateSandboxRequest::decode(req_body)?;
                let existed = self
                    .sandboxes
                    .lock()
                    .unwrap()
                    .remove(&(req.job_shard, req.job_seq))
                    .is_some();
                if !existed {
                    return Err(RpcError::new(StatusCode::NotFound, "sandbox not found"));
                }
                Ok(TerminateSandboxResponse {
                    job_shard: req.job_shard,
                    job_seq: req.job_seq,
                    status: 1,
                    exit_code: 0,
                }
                .encode())
            }
            other => Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown unary method {other}"),
            )),
        }
    }

    fn handle_stream(
        &self,
        ctx: &RequestContext,
        stream: &mut ServerStream,
    ) -> Result<(), RpcError> {
        self.check_auth(ctx)?;
        if ctx.method_id != METHOD_STREAM_EXEC {
            return Err(RpcError::new(
                StatusCode::Unimplemented,
                format!("unknown stream method {}", ctx.method_id),
            ));
        }

        // Modes encoded via `ExecStreamRequest`:
        // - `stdin_chunk == b"wait-cancel"`: spin until client cancels or deadline hits
        // - `stdin_chunk == b"drop-mid-stream"`: emit 1 chunk, then abruptly drop TCP
        // - `stdin_chunk == b"slow-drain"`: sleep 150ms for GOAWAY test, then emit final chunk
        // - `chunk_count > 0 && chunk_bytes > 0`: bulk stream `chunk_count` x `chunk_bytes` for flow-control test
        // - otherwise: bidirectional echo of every `stdin_chunk`, followed by `total=<bytes>` on HALF_CLOSE
        let mut total_stdin = 0usize;
        let mut seq_out = 0u32;
        while let Some(raw) = stream.recv_next()? {
            let req = ExecStreamRequest::decode(&raw)?;
            if req.stdin_chunk == b"wait-cancel" {
                while !stream.is_cancelled() && !stream.deadline_exceeded() {
                    thread::sleep(Duration::from_millis(5));
                }
                if stream.is_cancelled() {
                    self.exec_cancelled_observed.store(true, Ordering::Release);
                    return Err(RpcError::new(
                        StatusCode::Cancelled,
                        "observed client cancel",
                    ));
                }
                return Err(RpcError::new(
                    StatusCode::DeadlineExceeded,
                    "exec deadline exceeded",
                ));
            }
            if req.stdin_chunk == b"drop-mid-stream" {
                stream.send_data(
                    &ExecStreamChunk {
                        seq: 0,
                        data: b"partial-before-drop".to_vec(),
                    }
                    .encode(),
                )?;
                thread::sleep(Duration::from_millis(20));
                stream.force_drop_connection();
                return Ok(());
            }
            if req.stdin_chunk == b"slow-drain" {
                thread::sleep(Duration::from_millis(150));
                stream.send_data(
                    &ExecStreamChunk {
                        seq: 0,
                        data: b"finished-during-drain".to_vec(),
                    }
                    .encode(),
                )?;
                return Ok(());
            }
            if req.chunk_count > 0 && req.chunk_bytes > 0 {
                let payload = vec![b'L'; req.chunk_bytes as usize];
                let t0 = Instant::now();
                for i in 0..req.chunk_count {
                    stream.send_data(
                        &ExecStreamChunk {
                            seq: i,
                            data: payload.clone(),
                        }
                        .encode(),
                    )?;
                }
                self.slow_stream_blocked_ms
                    .store(t0.elapsed().as_millis() as u64, Ordering::Release);
                return Ok(());
            }
            if !req.stdin_chunk.is_empty() {
                total_stdin += req.stdin_chunk.len();
                stream.send_data(
                    &ExecStreamChunk {
                        seq: seq_out,
                        data: req.stdin_chunk,
                    }
                    .encode(),
                )?;
                seq_out += 1;
            }
        }
        stream.send_data(
            &ExecStreamChunk {
                seq: seq_out,
                data: format!("total={total_stdin}").into_bytes(),
            }
            .encode(),
        )?;
        Ok(())
    }
}
