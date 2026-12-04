#![forbid(unsafe_code)]

//! End-to-end integration tests for `SocketDataUpstreamRelay`, SVID mTLS 1.3 helpers,
//! CLI fail-closed validation, 3-node mTLS 1.3 Raft leader redirect + failover, SSRF guard,
//! and strict non-idempotent write safety.

#[allow(dead_code, unused_imports)]
#[path = "../../../rvisor-warden-data/src/lib.rs"]
mod warden_data;

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustls::client::danger::HandshakeSignatureValid;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use rustls_pki_types::{CertificateDer, UnixTime};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, BoundAddress, Consistency, CreateOrOpenReq, DATA_FRAME_MAGIC,
    DATA_PROTO_VERSION, DataRaftPeerMtlsConfig, DataRaftStateMachine, DataServer, DataServerHandle,
    DataService, DataServiceConfig, FLAG_RESPONSE, FLAG_STREAM_END, FRAME_HEADER_LEN, ObjectKind,
    Opcode, RaftDataLog, RawFrameHeader, StatusCode as DataStatusCode, SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_svid::pem::{
    PemSvidError, PemSvidReloader, SvidPemPaths, load_svid_from_pem_files, write_svid_pem_files,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    ParsedCert, PeerPolicy, RotatingSvidStore, SvidClientCertVerifier, SvidId, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::JobId;
use rvisor_worker_data::{
    CliParseOutcome, DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME,
    DEFAULT_SVID_RELOAD_INTERVAL_MS, RVDT_FLAG_RESPONSE, RVDT_HEADER_LEN, RVDT_MAGIC,
    RVDT_STATUS_DRAINING, RVDT_STATUS_NOT_LEADER, RVDT_VERSION, SocketDataUpstreamRelay,
    StatusCode, UpstreamDataRelay, UpstreamEndpoint, WorkerDataConfig, WorkerDataDaemon,
    WorkerDataError, build_data_upstream_client_tls, parse_cli_args, parse_endpoint_list,
    parse_server_name, run_data_relay_main,
};

use warden_data::WardenDataClient;

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-worker-data-mtls-{label}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create unique test temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn new_authority(trust_domain: &str) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now_unix_secs(),
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority")
}

fn issue_leaf(authority: &TwoLoopAuthority, trust_domain: &str, role: &SvidRole) -> LeafSvid {
    let svid_id = SvidId::from_role(trust_domain, role).expect("SvidId::from_role");
    authority
        .issue_leaf(&svid_id, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue_leaf")
}

fn pem_paths(dir: &Path, prefix: &str, trust_domain: &str) -> SvidPemPaths {
    SvidPemPaths::new(
        dir.join(format!("{prefix}-cert.pem")),
        dir.join(format!("{prefix}-key.pem")),
        dir.join(format!("{prefix}-bundle.pem")),
        trust_domain,
    )
}

fn leaf_serial(leaf: &LeafSvid) -> Vec<u8> {
    ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
        .expect("parse leaf cert")
        .serial
}

fn encode_rvdt_request(opcode: Opcode, stream_id: u64, payload: &[u8]) -> Vec<u8> {
    let hdr = RawFrameHeader {
        magic: DATA_FRAME_MAGIC,
        version: DATA_PROTO_VERSION,
        flags: 0,
        opcode: opcode as u16,
        status: 0,
        stream_id,
        payload_len: payload.len() as u32,
    };
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&hdr.encode());
    frame.extend_from_slice(payload);
    frame
}

fn decode_rvdt_response(frame: &[u8]) -> (RawFrameHeader, &[u8]) {
    assert!(
        frame.len() >= FRAME_HEADER_LEN,
        "response frame shorter than 24 bytes: {}",
        frame.len()
    );
    let hdr_bytes: [u8; FRAME_HEADER_LEN] = frame[..FRAME_HEADER_LEN].try_into().unwrap();
    let hdr = RawFrameHeader::decode(&hdr_bytes);
    assert_eq!(hdr.magic, DATA_FRAME_MAGIC);
    assert_eq!(hdr.version, DATA_PROTO_VERSION);
    assert_ne!(hdr.flags & FLAG_RESPONSE, 0);
    assert_eq!(FRAME_HEADER_LEN + hdr.payload_len as usize, frame.len());
    (hdr, &frame[FRAME_HEADER_LEN..])
}

fn build_hello_frame(stream_id: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u16(DATA_PROTO_VERSION);
    w.write_u16(DATA_PROTO_VERSION);
    w.write_str("worker-data-test");
    encode_rvdt_request(Opcode::Hello, stream_id, w.as_slice())
}

fn build_ping_frame(stream_id: u64, nonce: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(nonce);
    encode_rvdt_request(Opcode::Ping, stream_id, w.as_slice())
}

fn build_create_object_frame(stream_id: u64, kind: ObjectKind, name: &str) -> Vec<u8> {
    let req = CreateOrOpenReq {
        kind,
        namespace: "default".into(),
        name: name.into(),
        session_id: 0,
        consistency: Consistency::Regional,
        durable_default: true,
        capacity: 0,
        max_bytes: 0,
        ttl_ms: 0,
        obj_flags: 0,
        min_val: None,
        max_val: None,
        home_region: String::new(),
    };
    let mut w = BinWriter::new();
    req.encode(&mut w);
    encode_rvdt_request(Opcode::CreateOrOpenObject, stream_id, w.as_slice())
}

fn build_dict_put_frame(stream_id: u64, object_id: u64, key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    w.write_bytes(value);
    encode_rvdt_request(Opcode::DictPut, stream_id, w.as_slice())
}

fn build_dict_get_frame(stream_id: u64, object_id: u64, key: &[u8]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_u32(1);
    w.write_bytes(key);
    encode_rvdt_request(Opcode::DictGet, stream_id, w.as_slice())
}

fn build_counter_add_frame(stream_id: u64, object_id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    w.write_i64(delta);
    encode_rvdt_request(Opcode::CounterAdd, stream_id, w.as_slice())
}

fn build_counter_get_frame(stream_id: u64, object_id: u64) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(object_id);
    encode_rvdt_request(Opcode::CounterGet, stream_id, w.as_slice())
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(addr) => *addr,
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

fn s(args: &[&str]) -> Vec<String> {
    args.iter().map(|v| (*v).to_owned()).collect()
}

fn encode_mock_ok_reply(stream_id: u64, opcode: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(RVDT_HEADER_LEN + payload.len());
    frame.extend_from_slice(&RVDT_MAGIC);
    frame.extend_from_slice(&RVDT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(RVDT_FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&0u16.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn read_one_rvdt_request(stream: &mut std::net::TcpStream) -> std::io::Result<(u16, u64, Vec<u8>)> {
    let mut hdr = [0u8; RVDT_HEADER_LEN];
    stream.read_exact(&mut hdr)?;
    let opcode = u16::from_le_bytes([hdr[8], hdr[9]]);
    let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
    let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
    let mut body = vec![0u8; len];
    if len > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((opcode, stream_id, body))
}

type ObservedClientCerts = Arc<Mutex<Vec<(SvidId, Vec<u8>)>>>;

#[derive(Debug)]
struct RecordingClientCertVerifier {
    inner: SvidClientCertVerifier,
    observed: ObservedClientCerts,
}

impl ClientCertVerifier for RecordingClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let verified = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        let parsed = ParsedCert::from_der(end_entity.as_ref()).expect("parse verified client cert");
        let svid_id = parsed.spiffe_id().expect("extract verified client svid");
        self.observed.lock().unwrap().push((svid_id, parsed.serial));
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// An upstream for one connection: reads one request, counts it, writes `answer` and closes.
fn spawn_upstream_answering(
    answer: Vec<u8>,
) -> (SocketAddr, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    let upstream = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("primary accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        if read_one_rvdt_request(&mut stream).is_ok() {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        let _ = stream.write_all(&answer);
    });
    (addr, requests, upstream)
}

fn recording_mtls_server_config(
    authority: &TwoLoopAuthority,
) -> (ServerConfig, ObservedClientCerts) {
    let server_role = SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "data-1");
    let leaf = issue_leaf(authority, TRUST_DOMAIN, &server_role);
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("server resolver"));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let inner = SvidClientCertVerifier::new(
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_region(
            TRUST_DOMAIN,
            REGION,
            [SvidRoleKind::Worker, SvidRoleKind::Log],
        ),
    );
    let verifier = Arc::new(RecordingClientCertVerifier {
        inner,
        observed: Arc::clone(&observed),
    });
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3 server config")
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(resolver);
    cfg.send_tls13_tickets = 0;
    (cfg, observed)
}

fn spawn_recording_mtls_data_server(
    authority: &TwoLoopAuthority,
) -> (DataServerHandle, SocketAddr, ObservedClientCerts) {
    let (cfg, observed) = recording_mtls_server_config(authority);
    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, Arc::new(cfg))
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());
    (handle, addr, observed)
}

fn build_reloading_relay(
    addr: SocketAddr,
    paths: &SvidPemPaths,
) -> (Arc<SocketDataUpstreamRelay>, PemSvidReloader) {
    let loaded = load_svid_from_pem_files(paths).expect("initial load_svid_from_pem_files");
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded);
    let client_tls = build_data_upstream_client_tls(
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("build_data_upstream_client_tls");
    let relay = Arc::new(
        SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
            .expect("new_cluster")
            .with_handshake_timeout(Duration::from_secs(3))
            .with_failover_timeout(Duration::from_secs(2))
            .with_tls_config(
                client_tls,
                parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap(),
            )
            .expect("with_tls_config"),
    );
    (relay, reloader)
}

mod cli_and_raft;
mod security_and_pool;
mod svid_rotation;
