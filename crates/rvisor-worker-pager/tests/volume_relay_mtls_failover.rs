#![forbid(unsafe_code)]

//! Integration tests for `rvisor-worker-pager` multi-endpoint Raft volume relay failover,
//! untrusted-`leader_hint` SSRF defense, idempotency safety, `rvisor-infra-svid` mTLS 1.3
//! transport (`SocketVolumeRelayBackend::with_tls_config` + `mtls` helpers), and CLI `--tls-*` /
//! multi-`--volume-addr` validation.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch, TenantId};
use rvisor_warden_volume::{
    FileKind, InodeAttr, ROOT_INODE, VolumeFrameHeader, VolumeMessage, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse, WireVolumeError,
};
use rvisor_worker_pager::{
    DEFAULT_VOLUME_TLS_SERVER_NAME, PagerError, SocketVolumeRelayBackend, VolumeRelayBackend,
    VolumeRelayEndpoint, build_peer_stream_mtls_configs, build_volume_relay_client_tls,
    load_svid_from_pem_files, parse_server_name, run_pager_main,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west-2";

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-pager-relay-mtls-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority")
}

fn der_to_pem(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        b64.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn write_svid_pems(
    dir: &Path,
    prefix: &str,
    leaf: &LeafSvid,
    authority: &TwoLoopAuthority,
) -> (PathBuf, PathBuf, PathBuf) {
    let cert_path = dir.join(format!("{prefix}.crt.pem"));
    let key_path = dir.join(format!("{prefix}.key.pem"));
    let bundle_path = dir.join(format!("{prefix}.ca.pem"));

    let mut chain_pem = String::new();
    for cert in &leaf.cert_chain_der {
        chain_pem.push_str(&der_to_pem("CERTIFICATE", cert.as_ref()));
    }
    let key_pem = der_to_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der);
    let mut bundle_pem = String::new();
    for anchor in authority.trust_bundle_store().current().anchors() {
        bundle_pem.push_str(&der_to_pem("CERTIFICATE", &anchor.raw_der));
    }

    fs::write(&cert_path, chain_pem).expect("write cert chain");
    fs::write(&key_path, key_pem).expect("write private key");
    fs::write(&bundle_path, bundle_pem).expect("write trust bundle");
    (cert_path, key_path, bundle_path)
}

fn encode_open_session(
    corr_id: u64,
    volume_id: u64,
    job_id: JobId,
    placement_epoch: PlacementEpoch,
) -> Vec<u8> {
    encode_open_session_with_tenant(corr_id, volume_id, 0, job_id, placement_epoch)
}

fn encode_open_session_with_tenant(
    corr_id: u64,
    volume_id: u64,
    tenant_id: u64,
    job_id: JobId,
    placement_epoch: PlacementEpoch,
) -> Vec<u8> {
    VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: 0,
        seq: 0,
        request: VolumeRequest::OpenSession {
            volume_id,
            tenant_id,
            job_id,
            placement_epoch,
            client_instance: 0,
            held_leases: Vec::new(),
        },
    })
    .encode_frame(corr_id)
    .expect("encode OpenSession")
}

fn encode_lookup(corr_id: u64, session_id: u64, seq: u64, name: &str) -> Vec<u8> {
    VolumeMessage::Request(VolumeRequestEnvelope {
        session_id,
        seq,
        request: VolumeRequest::Lookup {
            parent: ROOT_INODE,
            name: name.to_owned(),
        },
    })
    .encode_frame(corr_id)
    .expect("encode Lookup")
}

fn decode_response(frame: &[u8]) -> Result<VolumeResponse, WireVolumeError> {
    let (_hdr, msg) = VolumeMessage::decode_frame(frame).expect("decode RVVM frame");
    match msg {
        VolumeMessage::Response(res) => res,
        other => panic!("expected VolumeMessage::Response, got {other:?}"),
    }
}

#[derive(Clone)]
enum MockAction {
    /// Reply with `NotLeader` (wire code 27) and an optional `leader hint`.
    NotLeader(Option<String>),
    /// Serve `OpenSession` (returning `session_id`) and `Lookup` (returning dummy attr).
    Leader { session_id: u64 },
    /// Enforce `(volume_id -> expected_tenant_id)` on `OpenSession`, recording every observed
    /// `(volume_id, tenant_id)`, and serve `PollRecalls` / `AnnouncePause` / `Lookup`.
    TenantEnforcing {
        owners: Arc<std::sync::Mutex<std::collections::HashMap<u64, u64>>>,
        next_session_id: Arc<std::sync::atomic::AtomicU64>,
        seen_opens: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
    },
    /// Pause `OpenSession` after reading the request until `release` is signaled, then return `session_id`.
    DelayedOpenSession {
        session_id: u64,
        arrived: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        release: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    },
    /// Read one request frame and immediately drop the connection (simulating mid-flight crash).
    CrashMidFlight,
}

struct MockRvvmServer {
    addr: SocketAddr,
    action: Arc<std::sync::Mutex<MockAction>>,
    requests: Arc<AtomicUsize>,
    accepts: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockRvvmServer {
    fn start(action: MockAction, tls: Option<Arc<ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock RVVM server");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local_addr");
        let action = Arc::new(std::sync::Mutex::new(action));
        let requests = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let action_bg = Arc::clone(&action);
        let requests_bg = Arc::clone(&requests);
        let accepts_bg = Arc::clone(&accepts);
        let stop_bg = Arc::clone(&stop);

        let join = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepts_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let action_c = Arc::clone(&action_bg);
                        let reqs_c = Arc::clone(&requests_bg);
                        let stop_c = Arc::clone(&stop_bg);
                        let tls_c = tls.clone();
                        conns.push(thread::spawn(move || {
                            handle_mock_conn(stream, tls_c, action_c, reqs_c, stop_c);
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        });

        Self {
            addr,
            action,
            requests,
            accepts,
            stop,
            join: Some(join),
        }
    }

    fn set_action(&self, next: MockAction) {
        *self.action.lock().unwrap() = next;
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn accept_count(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for MockRvvmServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum MockStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl Read for MockStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for MockStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

fn handle_mock_conn(
    mut tcp: TcpStream,
    tls: Option<Arc<ServerConfig>>,
    action: Arc<std::sync::Mutex<MockAction>>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
) {
    let mut stream = match tls {
        Some(cfg) => {
            let Ok(mut conn) = ServerConnection::new(cfg) else {
                return;
            };
            while conn.is_handshaking() {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match conn.complete_io(&mut tcp) {
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(_) => return,
                }
            }
            MockStream::Tls(Box::new(StreamOwned::new(conn, tcp)))
        }
        None => MockStream::Plain(tcp),
    };

    while !stop.load(Ordering::Relaxed) {
        let mut hdr_buf = [0u8; VolumeFrameHeader::WIRE_LEN];
        match stream.read_exact(&mut hdr_buf) {
            Ok(()) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => continue,
            Err(_) => return,
        }
        let Ok(hdr) = VolumeFrameHeader::decode(&hdr_buf) else {
            return;
        };
        let mut body = vec![0u8; hdr.payload_len as usize];
        if stream.read_exact(&mut body).is_err() {
            return;
        }
        let mut full = Vec::with_capacity(hdr_buf.len() + body.len());
        full.extend_from_slice(&hdr_buf);
        full.extend_from_slice(&body);
        let Ok((_h, msg)) = VolumeMessage::decode_frame(&full) else {
            return;
        };
        requests.fetch_add(1, Ordering::SeqCst);

        let cur = action.lock().unwrap().clone();
        let reply = match cur {
            MockAction::CrashMidFlight => return,
            MockAction::NotLeader(hint) => {
                let text = match hint {
                    Some(h) => format!("not volume log leader at term 3 (leader hint: {h})"),
                    None => "not volume log leader at term 3".into(),
                };
                VolumeMessage::Response(Err(WireVolumeError {
                    code: 27,
                    message: text,
                }))
            }
            MockAction::TenantEnforcing {
                owners,
                next_session_id,
                seen_opens,
            } => match msg {
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request:
                        VolumeRequest::OpenSession {
                            volume_id,
                            tenant_id,
                            ..
                        },
                    ..
                }) => {
                    seen_opens.lock().unwrap().push((volume_id, tenant_id));
                    match owners.lock().unwrap().get(&volume_id).copied() {
                        Some(owner) if owner == tenant_id => {
                            let sid = next_session_id.fetch_add(1, Ordering::Relaxed);
                            VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
                                session_id: sid,
                                leader_term: LeaderTerm(1),
                                revoked_leases: Vec::new(),
                            }))
                        }
                        Some(_) | None => VolumeMessage::Response(Err(WireVolumeError {
                            code: rvisor_warden_volume::wire_code::NO_SUCH_VOLUME,
                            message: format!("no such volume: {volume_id}"),
                        })),
                    }
                }
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::PollRecalls { .. },
                    ..
                }) => VolumeMessage::Response(Ok(VolumeResponse::Recalls {
                    notices: Vec::new(),
                })),
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::AnnouncePause { .. },
                    ..
                }) => VolumeMessage::Response(Ok(VolumeResponse::Unit)),
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::Lookup { .. },
                    ..
                }) => VolumeMessage::Response(Ok(VolumeResponse::Attr {
                    attr: InodeAttr {
                        symlink_target: None,
                        inode: 100,
                        parent: ROOT_INODE,
                        kind: FileKind::Regular,
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        size: 4096,
                        nlink: 1,
                        mtime_unix_ms: 1_234,
                        atime_unix_ms: 1_234,
                    },
                })),
                other => VolumeMessage::Response(Err(WireVolumeError {
                    code: 20,
                    message: format!("unexpected mock request: {other:?}"),
                })),
            },
            MockAction::DelayedOpenSession {
                session_id,
                arrived,
                release,
            } => match msg {
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::OpenSession { .. },
                    ..
                }) => {
                    {
                        let (lock, cv) = &*arrived;
                        *lock.lock().unwrap() = true;
                        cv.notify_all();
                    }
                    {
                        let (lock, cv) = &*release;
                        let mut ready = lock.lock().unwrap();
                        while !*ready {
                            ready = cv.wait(ready).unwrap();
                        }
                    }
                    VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
                        session_id,
                        leader_term: LeaderTerm(1),
                        revoked_leases: Vec::new(),
                    }))
                }
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::Lookup { .. },
                    ..
                }) => VolumeMessage::Response(Ok(VolumeResponse::Attr {
                    attr: InodeAttr {
                        symlink_target: None,
                        inode: 100,
                        parent: ROOT_INODE,
                        kind: FileKind::Regular,
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        size: 4096,
                        nlink: 1,
                        mtime_unix_ms: 1_234,
                        atime_unix_ms: 1_234,
                    },
                })),
                other => VolumeMessage::Response(Err(WireVolumeError {
                    code: 20,
                    message: format!("unexpected mock request: {other:?}"),
                })),
            },
            MockAction::Leader { session_id } => match msg {
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::OpenSession { .. },
                    ..
                }) => VolumeMessage::Response(Ok(VolumeResponse::SessionOpened {
                    session_id,
                    leader_term: LeaderTerm(3),
                    revoked_leases: Vec::new(),
                })),
                VolumeMessage::Request(VolumeRequestEnvelope {
                    request: VolumeRequest::Lookup { .. },
                    ..
                }) => VolumeMessage::Response(Ok(VolumeResponse::Attr {
                    attr: InodeAttr {
                        symlink_target: None,
                        inode: 100,
                        parent: ROOT_INODE,
                        kind: FileKind::Regular,
                        mode: 0o644,
                        uid: 0,
                        gid: 0,
                        size: 4096,
                        nlink: 1,
                        mtime_unix_ms: 1_234,
                        atime_unix_ms: 1_234,
                    },
                })),
                other => VolumeMessage::Response(Err(WireVolumeError {
                    code: 20,
                    message: format!("unexpected mock request: {other:?}"),
                })),
            },
        };
        let encoded = reply
            .encode_frame(hdr.correlation_id)
            .expect("encode reply");
        if stream.write_all(&encoded).is_err() || stream.flush().is_err() {
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// Test 1: SVID PEM loader + CLI --tls-* & multi---volume-addr validation
// ---------------------------------------------------------------------------

#[test]
fn svid_pem_loader_and_cli_tls_validation() {
    let dir = TempDir::new("pem-cli");
    let now = now_unix_secs();
    let auth1 = new_authority(now);
    let auth2 = new_authority(now);

    let w1_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w1")).unwrap();
    let w2_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w2")).unwrap();
    let leaf1 = auth1
        .issue_leaf(&w1_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf2 = auth1
        .issue_leaf(&w2_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let (cert1, key1, bundle1) = write_svid_pems(dir.path(), "w1", &leaf1, &auth1);
    let (_cert2, key2, _bundle2) = write_svid_pems(dir.path(), "w2", &leaf2, &auth1);
    let (_cert_other, _key_other, wrong_bundle) =
        write_svid_pems(dir.path(), "other", &leaf1, &auth2);

    // Valid PEM triple loads cleanly.
    let mat = load_svid_from_pem_files(&cert1, &key1, &bundle1, TRUST_DOMAIN).unwrap();
    assert_eq!(mat.svid_id, w1_id);

    // Fail-closed negative checks.
    assert!(load_svid_from_pem_files(&cert1, &key2, &bundle1, TRUST_DOMAIN).is_err());
    assert!(load_svid_from_pem_files(&cert1, &key1, &bundle1, "other.internal").is_err());
    assert!(load_svid_from_pem_files(&cert1, &key1, &wrong_bundle, TRUST_DOMAIN).is_err());

    // Volume relay & peer-stream TLS config validation.
    assert!(
        build_volume_relay_client_tls(
            mat.resolver.clone(),
            mat.trust_bundle.clone(),
            "",
            REGION,
            None,
        )
        .is_err()
    );
    assert!(
        build_volume_relay_client_tls(
            mat.resolver.clone(),
            mat.trust_bundle.clone(),
            TRUST_DOMAIN,
            "",
            None,
        )
        .is_err()
    );
    assert!(
        build_volume_relay_client_tls(
            mat.resolver.clone(),
            mat.trust_bundle.clone(),
            TRUST_DOMAIN,
            REGION,
            Some(String::new()),
        )
        .is_err()
    );
    let (peer_srv, peer_cli) = build_peer_stream_mtls_configs(
        mat.resolver.clone(),
        mat.trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
    )
    .expect("peer stream mTLS configs");
    let _ = (peer_srv, peer_cli);
    assert!(
        build_peer_stream_mtls_configs(
            mat.resolver.clone(),
            mat.trust_bundle.clone(),
            TRUST_DOMAIN,
            "",
        )
        .is_err()
    );

    // Multi-endpoint parsing + deduplication + Unix+TLS fail-closed.
    let backend = SocketVolumeRelayBackend::parse_list(&[
        "127.0.0.1:7001,127.0.0.1:7002".into(),
        "127.0.0.1:7002,127.0.0.1:7003".into(),
    ])
    .unwrap();
    assert_eq!(
        backend.endpoints(),
        &[
            VolumeRelayEndpoint::Tcp("127.0.0.1:7001".into()),
            VolumeRelayEndpoint::Tcp("127.0.0.1:7002".into()),
            VolumeRelayEndpoint::Tcp("127.0.0.1:7003".into()),
        ]
    );
    assert!(!backend.is_tls());
    assert!(SocketVolumeRelayBackend::parse("").is_err());
    assert!(SocketVolumeRelayBackend::parse("127.0.0.1:7001,").is_err());

    let client_tls = build_volume_relay_client_tls(
        mat.resolver.clone(),
        mat.trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
        Some("vol-0".into()),
    )
    .unwrap();
    let sni = parse_server_name(DEFAULT_VOLUME_TLS_SERVER_NAME).unwrap();
    let unix_backend = SocketVolumeRelayBackend::parse("unix:///tmp/does-not-matter.sock").unwrap();
    assert!(
        unix_backend
            .with_tls_config(sni.clone(), client_tls.clone())
            .is_err(),
        "TLS must fail closed on Unix domain --volume-addr"
    );
    let tls_backend = backend.with_tls_config(sni, client_tls).unwrap();
    assert!(tls_backend.is_tls());

    // CLI `run_pager_main` fail-closed checks:
    let cache = dir.path().join("cache").to_string_lossy().into_owned();
    // 1. Partial --tls-* flags rejected.
    let err = run_pager_main(&[
        "--cache-dir".into(),
        cache.clone(),
        "--tls-cert".into(),
        cert1.to_string_lossy().into_owned(),
    ])
    .unwrap_err();
    assert!(matches!(err, PagerError::InvalidConfig(_)));

    // 2. Unix --volume-addr combined with full valid --tls-* flags rejected.
    let err = run_pager_main(&[
        "--cache-dir".into(),
        cache.clone(),
        "--volume-addr".into(),
        format!("unix://{}", dir.path().join("vol.sock").display()),
        "--tls-cert".into(),
        cert1.to_string_lossy().into_owned(),
        "--tls-key".into(),
        key1.to_string_lossy().into_owned(),
        "--tls-trust-bundle".into(),
        bundle1.to_string_lossy().into_owned(),
        "--tls-trust-domain".into(),
        TRUST_DOMAIN.into(),
        "--tls-region".into(),
        REGION.into(),
    ])
    .unwrap_err();
    assert!(matches!(err, PagerError::InvalidConfig(_)));

    // 3. Empty --tls-volume-cluster rejected.
    let err = run_pager_main(&[
        "--cache-dir".into(),
        cache.clone(),
        "--tls-cert".into(),
        cert1.to_string_lossy().into_owned(),
        "--tls-key".into(),
        key1.to_string_lossy().into_owned(),
        "--tls-trust-bundle".into(),
        bundle1.to_string_lossy().into_owned(),
        "--tls-trust-domain".into(),
        TRUST_DOMAIN.into(),
        "--tls-region".into(),
        REGION.into(),
        "--tls-volume-cluster".into(),
        String::new(),
    ])
    .unwrap_err();
    assert!(matches!(err, PagerError::InvalidConfig(_)));

    // 4. Positive CLI startup with valid --tls-* + comma-separated & repeated --volume-addr.
    run_pager_main(&[
        "--cache-dir".into(),
        cache,
        "--volume-addr".into(),
        "127.0.0.1:7001,127.0.0.1:7002".into(),
        "--volume-addr".into(),
        "127.0.0.1:7003".into(),
        "--tls-cert".into(),
        cert1.to_string_lossy().into_owned(),
        "--tls-key".into(),
        key1.to_string_lossy().into_owned(),
        "--tls-trust-bundle".into(),
        bundle1.to_string_lossy().into_owned(),
        "--tls-trust-domain".into(),
        TRUST_DOMAIN.into(),
        "--tls-region".into(),
        REGION.into(),
        "--tls-volume-cluster".into(),
        "vol-0".into(),
        "--tls-volume-server-name".into(),
        DEFAULT_VOLUME_TLS_SERVER_NAME.into(),
        "--exit-after-ms".into(),
        "50".into(),
    ])
    .expect("valid mTLS + multi-endpoint pager CLI should start and exit cleanly");
}

// ---------------------------------------------------------------------------
// Test 2: Multi-endpoint NotLeader redirect, SSRF guard, crash failover,
//         and non-idempotent mid-flight crash safety
// ---------------------------------------------------------------------------

#[test]
fn relay_multi_endpoint_not_leader_redirect_ssrf_guard_and_failover() {
    let job_id = JobId::new(1, 7);
    let tenant_id: TenantId = 1;
    let epoch = PlacementEpoch(3);
    let vol_id = 42u64;

    // Unconfigured rogue listener: must NEVER receive any connection even if advertised in a
    // follower's `NotLeader` leader_hint!
    let rogue = MockRvvmServer::start(MockAction::Leader { session_id: 999 }, None);

    let mut node2 = MockRvvmServer::start(MockAction::Leader { session_id: 77 }, None);
    let node1 = MockRvvmServer::start(MockAction::NotLeader(Some(node2.addr.to_string())), None);
    let node0 = MockRvvmServer::start(MockAction::NotLeader(Some(rogue.addr.to_string())), None);

    let relay = SocketVolumeRelayBackend::with_cluster_timeout(
        vec![
            VolumeRelayEndpoint::Tcp(node0.addr.to_string()),
            VolumeRelayEndpoint::Tcp(node1.addr.to_string()),
            VolumeRelayEndpoint::Tcp(node2.addr.to_string()),
        ],
        Duration::from_secs(5),
    )
    .unwrap();

    // 1. OpenSession starts at node0 (rogue hint -> ignored!), rotates to node1 (valid hint ->
    //    jumps straight to node2), succeeds with session_id = 77.
    let open_frame = encode_open_session(1, vol_id, job_id, epoch);
    let reply = relay
        .forward(job_id, tenant_id, epoch, vol_id, 0, &open_frame)
        .expect("OpenSession should redirect to node2");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::SessionOpened { session_id: 77, .. })
    ));
    assert_eq!(
        rogue.accept_count(),
        0,
        "unconfigured rogue leader_hint must NEVER be dialed"
    );

    // 2. Subsequent Lookup (seq=1) goes straight to active leader node2 with zero extra hops.
    let n0_before = node0.request_count();
    let n1_before = node1.request_count();
    let lookup1 = encode_lookup(2, 77, 1, "hello.txt");
    let reply = relay
        .forward(job_id, tenant_id, epoch, vol_id, 1, &lookup1)
        .expect("steady-state Lookup on node2");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::Attr { attr }) if attr.size == 4096
    ));
    assert_eq!(node0.request_count(), n0_before);
    assert_eq!(node1.request_count(), n1_before);

    // 3. Kill node2 and promote node1 to leader. Idempotent Lookup (seq=2) fails over cleanly
    //    to node1 despite the dead pooled connection to node2.
    node2.shutdown();
    node1.set_action(MockAction::Leader { session_id: 77 });
    node0.set_action(MockAction::NotLeader(Some(node1.addr.to_string())));

    let lookup2 = encode_lookup(3, 77, 2, "after-failover.txt");
    let reply = relay
        .forward(job_id, tenant_id, epoch, vol_id, 2, &lookup2)
        .expect("idempotent Lookup must fail over to node1 after node2 crash");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::Attr { attr }) if attr.size == 4096
    ));

    // 4. Non-idempotent safety: configure active leader node1 to drop mid-flight after reading a
    //    frame (`ReadIo`). A non-idempotent OpenSession MUST fail immediately rather than
    //    blindly retrying on node0 (which could duplicate a committed session).
    node1.set_action(MockAction::CrashMidFlight);
    node0.set_action(MockAction::Leader { session_id: 88 });
    let n0_before_crash = node0.request_count();
    let open2 = encode_open_session(4, vol_id, job_id, epoch);
    let err = relay
        .forward(job_id, tenant_id, epoch, vol_id, 0, &open2)
        .expect_err("non-idempotent OpenSession must not auto-retry on ReadIo mid-flight crash");
    assert!(matches!(err, PagerError::Io(_)));
    assert_eq!(
        node0.request_count(),
        n0_before_crash,
        "node0 must not receive a retried non-idempotent OpenSession after ReadIo"
    );

    // 5. Idempotent Lookup (seq=3) DOES fail over cleanly past CrashMidFlight on node1 to node0!
    let lookup3 = encode_lookup(5, 77, 3, "retry-idempotent.txt");
    let reply = relay
        .forward(job_id, tenant_id, epoch, vol_id, 3, &lookup3)
        .expect("idempotent Lookup should fail over from CrashMidFlight node1 to node0");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::Attr { attr }) if attr.size == 4096
    ));
}

// ---------------------------------------------------------------------------
// Test 3: End-to-end `rvisor-infra-svid` mTLS 1.3 relay failover & auth
// ---------------------------------------------------------------------------

#[test]
fn relay_end_to_end_svid_mtls_failover_and_peer_authorization() {
    let now = now_unix_secs();
    let authority = new_authority(now);
    let untrusted_auth = new_authority(now);
    let trust_bundle: TrustBundleStore = authority.trust_bundle_store();

    let make_server_tls = |auth: &TwoLoopAuthority, cluster: &str, node: &str| {
        let svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, cluster, node)).unwrap();
        let leaf = auth.issue_leaf(&svid, now, DEFAULT_LEAF_TTL_SECS).unwrap();
        let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
        let policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]);
        build_mtls_server_config(resolver, auth.trust_bundle_store(), policy).unwrap()
    };

    let srv1_tls = make_server_tls(&authority, "vol-shard-0", "node-1");
    let srv0_tls = make_server_tls(&authority, "vol-shard-0", "node-0");
    let wrong_cluster_tls = make_server_tls(&authority, "vol-shard-99", "node-rogue");

    let srv1 = MockRvvmServer::start(MockAction::Leader { session_id: 501 }, Some(srv1_tls));
    let srv0 = MockRvvmServer::start(
        MockAction::NotLeader(Some(srv1.addr.to_string())),
        Some(srv0_tls),
    );
    let wrong_cluster_srv = MockRvvmServer::start(
        MockAction::Leader { session_id: 999 },
        Some(wrong_cluster_tls),
    );

    let sni = parse_server_name(DEFAULT_VOLUME_TLS_SERVER_NAME).unwrap();
    let job_id = JobId::new(2, 9);
    let tenant_id: TenantId = 2;
    let epoch = PlacementEpoch(1);
    let vol_id = 90u64;

    // 1. Authorized `Worker` SVID client follows NotLeader hint from srv0 -> srv1 over mTLS 1.3!
    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-0")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());
    let worker_tls = build_volume_relay_client_tls(
        worker_resolver,
        trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
        Some("vol-shard-0".into()),
    )
    .unwrap();

    let relay = SocketVolumeRelayBackend::with_cluster_timeout(
        vec![
            VolumeRelayEndpoint::Tcp(srv0.addr.to_string()),
            VolumeRelayEndpoint::Tcp(srv1.addr.to_string()),
        ],
        Duration::from_secs(5),
    )
    .unwrap()
    .with_tls_config(sni.clone(), Arc::clone(&worker_tls))
    .unwrap();

    let open = encode_open_session(10, vol_id, job_id, epoch);
    let reply = relay
        .forward(job_id, tenant_id, epoch, vol_id, 0, &open)
        .expect("Worker mTLS OpenSession must redirect srv0 -> srv1");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::SessionOpened {
            session_id: 501,
            ..
        })
    ));

    let lookup = encode_lookup(11, 501, 1, "secret.bin");
    let reply = relay
        .forward(job_id, tenant_id, epoch, vol_id, 1, &lookup)
        .expect("Worker mTLS Lookup on srv1");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::Attr { attr }) if attr.size == 4096
    ));

    // 2. Wrong-cluster server (`vol-shard-99`) is rejected by client verifier expecting `vol-shard-0`.
    let wrong_cluster_relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(wrong_cluster_srv.addr.to_string()),
        Duration::from_secs(3),
    )
    .with_tls_config(sni.clone(), worker_tls)
    .unwrap();
    assert!(
        wrong_cluster_relay
            .forward(job_id, tenant_id, epoch, vol_id, 0, &open)
            .is_err(),
        "client expecting vol-shard-0 must reject server SVID for vol-shard-99"
    );

    // 3. Unauthorized `Edge` SVID client is rejected by the `Worker`-only mTLS server.
    let edge_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-0")).unwrap();
    let edge_leaf = authority
        .issue_leaf(&edge_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let edge_tls = build_volume_relay_client_tls(
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        trust_bundle,
        TRUST_DOMAIN,
        REGION,
        Some("vol-shard-0".into()),
    )
    .unwrap();
    let edge_relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(srv1.addr.to_string()),
        Duration::from_secs(3),
    )
    .with_tls_config(sni.clone(), edge_tls)
    .unwrap();
    assert!(
        edge_relay
            .forward(job_id, tenant_id, epoch, vol_id, 0, &open)
            .is_err(),
        "Edge SVID must be rejected by Worker-only volume mTLS server"
    );

    // 4. Untrusted CA client is rejected.
    let untrusted_leaf = untrusted_auth
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let untrusted_tls = build_volume_relay_client_tls(
        Arc::new(RotatingSvidStore::new(&untrusted_leaf).unwrap()),
        untrusted_auth.trust_bundle_store(),
        TRUST_DOMAIN,
        REGION,
        None,
    )
    .unwrap();
    let untrusted_relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(srv1.addr.to_string()),
        Duration::from_secs(3),
    )
    .with_tls_config(sni, untrusted_tls)
    .unwrap();
    assert!(
        untrusted_relay
            .forward(job_id, tenant_id, epoch, vol_id, 0, &open)
            .is_err(),
        "untrusted CA must fail mTLS handshake"
    );

    // 5. Plaintext client is rejected by mTLS server.
    let plain_relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(srv1.addr.to_string()),
        Duration::from_secs(3),
    );
    assert!(
        plain_relay
            .forward(job_id, tenant_id, epoch, vol_id, 0, &open)
            .is_err(),
        "plaintext relay must fail against mTLS server"
    );
}

// ---------------------------------------------------------------------------
// Test 4: Stalled/trickling TLS handshake strictly respects deadline and
//         fails over to a healthy mTLS leader within `self.timeout`
// ---------------------------------------------------------------------------

#[test]
fn stalled_tls_handshake_respects_deadline_and_fails_over() {
    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let trust_bundle = authority.trust_bundle_store();

    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-stall")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_tls = build_volume_relay_client_tls(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
        Some("vol-stall".into()),
    )
    .unwrap();
    let sni = parse_server_name(DEFAULT_VOLUME_TLS_SERVER_NAME).unwrap();

    // Spawn a healthy mTLS leader.
    let vol_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-stall", "node-1")).unwrap();
    let vol_leaf = authority
        .issue_leaf(&vol_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let server_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]);
    let server_tls = build_mtls_server_config(
        Arc::new(RotatingSvidStore::new(&vol_leaf).unwrap()),
        trust_bundle,
        server_policy,
    )
    .unwrap();
    let healthy = MockRvvmServer::start(MockAction::Leader { session_id: 777 }, Some(server_tls));

    // Spawn a trickling peer that accepts TCP, consumes ClientHello, sends 1 TLS record header
    // byte (0x16), and then stalls until the test finishes.
    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    stall_listener.set_nonblocking(true).unwrap();
    let stall_stop = Arc::new(AtomicBool::new(false));
    let stall_stop_bg = Arc::clone(&stall_stop);
    let stall_thread = thread::spawn(move || {
        let mut held = Vec::new();
        while !stall_stop_bg.load(Ordering::Relaxed) {
            match stall_listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    // Send a single incomplete TLS record byte (Handshake record type 0x16) and
                    // stall, exercising rustls `complete_io` partial-progress deadline tracking.
                    let _ = s.write_all(&[0x16]);
                    let _ = s.flush();
                    held.push(s);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        drop(held);
    });
    struct StopGuard {
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
    }
    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }
    let _stall_guard = StopGuard {
        stop: stall_stop,
        join: Some(stall_thread),
    };

    let job_id = JobId::new(1, 90);
    let tenant_id = 90u64;
    let epoch = PlacementEpoch(1);
    let open = encode_open_session(1, 55, job_id, epoch);

    // 1. Single-endpoint relay against the trickling TLS peer must time out promptly near its
    //    configured timeout (not double or loop indefinitely).
    let single_timeout = Duration::from_millis(250);
    let single_relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(stall_addr.to_string()),
        single_timeout,
    )
    .with_tls_config(sni.clone(), Arc::clone(&worker_tls))
    .unwrap();
    let start = std::time::Instant::now();
    let err = single_relay
        .forward(job_id, tenant_id, epoch, 55, 0, &open)
        .unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(err, PagerError::Io(_)),
        "expected Io timeout against stalled TLS peer, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1500),
        "stalled TLS handshake exceeded bounded timeout: elapsed={elapsed:?}"
    );

    // 2. Multi-endpoint relay [stalled_tls_peer, healthy_leader] caps per-endpoint connect budget
    //    so it fails over cleanly to the healthy mTLS leader within the overall timeout.
    let cluster_relay = SocketVolumeRelayBackend::with_cluster_timeout(
        vec![
            VolumeRelayEndpoint::Tcp(stall_addr.to_string()),
            VolumeRelayEndpoint::Tcp(healthy.addr.to_string()),
        ],
        Duration::from_millis(800),
    )
    .unwrap()
    .with_tls_config(sni, worker_tls)
    .unwrap();
    let reply = cluster_relay
        .forward(job_id, tenant_id, epoch, 55, 0, &open)
        .expect("cluster relay should fail over past stalled TLS peer to healthy mTLS leader");
    assert!(matches!(
        decode_response(&reply),
        Ok(VolumeResponse::SessionOpened {
            session_id: 777,
            ..
        })
    ));
    assert_eq!(healthy.requests.load(Ordering::Relaxed), 1);
}

#[test]
fn volume_relay_stamps_authoritative_tenant_and_guards_non_session_rpcs() {
    let vol_t7 = 700u64;
    let vol_t8 = 800u64;
    let owners = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    owners.lock().unwrap().insert(vol_t8, 8);
    let seen_opens = Arc::new(std::sync::Mutex::new(Vec::new()));
    let srv = MockRvvmServer::start(
        MockAction::TenantEnforcing {
            owners: Arc::clone(&owners),
            next_session_id: Arc::new(std::sync::atomic::AtomicU64::new(500)),
            seen_opens: Arc::clone(&seen_opens),
        },
        None,
    );

    let relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(srv.addr.to_string()),
        Duration::from_secs(2),
    );
    let job_t8 = JobId::new(1, 88);
    let job_t7 = JobId::new(1, 77);
    let epoch = PlacementEpoch(1);

    // 1. Sandbox registered for tenant 8 sends OpenSession with spoofed tenant_id = 7 for vol_t7
    //    while vol_t7 does NOT exist yet, then again after vol_t7 is created for tenant 7.
    //    Relay MUST overwrite tenant_id to 8 before forwarding, and both replies must be
    //    byte-identical NO_SUCH_VOLUME error frames (no existence oracle).
    let spoofed_open = encode_open_session_with_tenant(1, vol_t7, 7, job_t8, epoch);
    let missing_reply = relay
        .forward(job_t8, 8, epoch, vol_t7, 0, &spoofed_open)
        .expect("relay forwards stamped OpenSession for missing volume");
    owners.lock().unwrap().insert(vol_t7, 7);
    let reply = relay
        .forward(job_t8, 8, epoch, vol_t7, 0, &spoofed_open)
        .expect("relay forwards stamped OpenSession and returns service error frame");
    assert_eq!(
        reply, missing_reply,
        "wrong-tenant and missing-volume OpenSession replies must be byte-identical"
    );
    match decode_response(&reply) {
        Err(err) => assert_eq!(
            err.code,
            rvisor_warden_volume::wire_code::NO_SUCH_VOLUME,
            "expected NO_SUCH_VOLUME for spoofed frame, got: {err:?}"
        ),
        Ok(other) => panic!("expected NO_SUCH_VOLUME, got Ok({other:?})"),
    }
    assert_eq!(
        seen_opens.lock().unwrap().as_slice(),
        &[(vol_t7, 8), (vol_t7, 8)],
        "relay MUST overwrite sandbox-supplied tenant_id=7 with registration tenant_id=8"
    );

    // 2. Tenant 8 opens its own volume (vol_t8) cleanly.
    let open_t8 = encode_open_session_with_tenant(2, vol_t8, 0, job_t8, epoch);
    let reply_t8 = relay
        .forward(job_t8, 8, epoch, vol_t8, 0, &open_t8)
        .expect("tenant 8 opening vol_t8 must succeed");
    let t8_sid = match decode_response(&reply_t8) {
        Ok(VolumeResponse::SessionOpened { session_id, .. }) => session_id,
        other => panic!("expected SessionOpened for vol_t8, got: {other:?}"),
    };

    // 3. PollRecalls and AnnouncePause targeting vol_t7 from tenant 8 (both with session_id=0 and
    //    with tenant 8's session_id from vol_t8) MUST be rejected by the relay with Unauthorized!
    for sid in [0u64, t8_sid] {
        let poll = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: sid,
            seq: 10 + sid,
            request: VolumeRequest::PollRecalls {
                volume_id: vol_t7,
                job_id: job_t8,
            },
        })
        .encode_frame(100 + sid)
        .unwrap();
        assert!(
            matches!(
                relay.forward(job_t8, 8, epoch, vol_t7, 10 + sid, &poll),
                Err(PagerError::Unauthorized(_))
            ),
            "PollRecalls on vol_t7 without vol_t7 session (sid={sid}) must be Unauthorized"
        );

        let pause = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: sid,
            seq: 20 + sid,
            request: VolumeRequest::AnnouncePause {
                job_id: job_t8,
                until_unix_ms: 9_999_999_999,
            },
        })
        .encode_frame(200 + sid)
        .unwrap();
        assert!(
            matches!(
                relay.forward(job_t8, 8, epoch, vol_t7, 20 + sid, &pause),
                Err(PagerError::Unauthorized(_))
            ),
            "AnnouncePause on vol_t7 without vol_t7 session (sid={sid}) must be Unauthorized"
        );
    }

    // 4. Matching tenant 7 opens vol_t7 (even with placeholder tenant_id=0 in frame), and can
    //    issue Lookup, PollRecalls, and AnnouncePause with its owned session_id.
    let open_t7 = encode_open_session_with_tenant(3, vol_t7, 0, job_t7, epoch);
    let reply_t7 = relay
        .forward(job_t7, 7, epoch, vol_t7, 0, &open_t7)
        .expect("tenant 7 opening vol_t7 must succeed");
    let t7_sid = match decode_response(&reply_t7) {
        Ok(VolumeResponse::SessionOpened { session_id, .. }) => session_id,
        other => panic!("expected SessionOpened for vol_t7, got: {other:?}"),
    };
    assert_eq!(
        seen_opens.lock().unwrap().as_slice(),
        &[(vol_t7, 8), (vol_t7, 8), (vol_t8, 8), (vol_t7, 7)]
    );

    let lookup_t7 = encode_lookup(4, t7_sid, 1, "hello");
    assert!(matches!(
        decode_response(
            &relay
                .forward(job_t7, 7, epoch, vol_t7, 1, &lookup_t7)
                .unwrap()
        ),
        Ok(VolumeResponse::Attr { .. })
    ));

    let poll_t7 = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: t7_sid,
        seq: 2,
        request: VolumeRequest::PollRecalls {
            volume_id: vol_t7,
            job_id: job_t7,
        },
    })
    .encode_frame(5)
    .unwrap();
    assert!(matches!(
        decode_response(
            &relay
                .forward(job_t7, 7, epoch, vol_t7, 2, &poll_t7)
                .unwrap()
        ),
        Ok(VolumeResponse::Recalls { .. })
    ));

    let pause_t7 = VolumeMessage::Request(VolumeRequestEnvelope {
        session_id: t7_sid,
        seq: 3,
        request: VolumeRequest::AnnouncePause {
            job_id: job_t7,
            until_unix_ms: 9_999_999_999,
        },
    })
    .encode_frame(6)
    .unwrap();
    assert!(matches!(
        decode_response(
            &relay
                .forward(job_t7, 7, epoch, vol_t7, 3, &pause_t7)
                .unwrap()
        ),
        Ok(VolumeResponse::Unit)
    ));

    // 5. Legacy RVVM v1 through v5 frames are rejected cleanly by the relay (no compatibility branch).
    for legacy_ver in [1u16, 2u16, 3u16, 4u16, 5u16] {
        let mut legacy_open = open_t7.clone();
        legacy_open[4..6].copy_from_slice(&legacy_ver.to_le_bytes());
        assert!(matches!(
            relay.forward(job_t7, 7, epoch, vol_t7, 0, &legacy_open),
            Err(PagerError::UnsupportedVersion {
                found,
                min: 6,
                max: 6,
            }) if found == legacy_ver
        ));
    }
}

#[test]
fn volume_relay_boundary_checks_and_unregister_race() {
    let vol_id = 700u64;
    let job_id = JobId::new(1, 77);
    let epoch = PlacementEpoch(1);

    // 1. Boundary checks: truncated OpenSession (1 byte short of 34-byte body / 71-byte payload)
    //    and trailing bytes / concatenated second RVVM frame are rejected before touching upstream.
    let srv = MockRvvmServer::start(MockAction::Leader { session_id: 601 }, None);
    let relay = SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(srv.addr.to_string()),
        Duration::from_secs(2),
    );
    let valid_open = encode_open_session_with_tenant(1, vol_id, 7, job_id, epoch);

    // (a) Truncated OpenSession body: 33 bytes (1 byte short of the 34-byte minimum; total 71 bytes).
    let mut trunc_open = valid_open[..71].to_vec();
    let trunc_body_len = (trunc_open.len() - 20) as u32;
    trunc_open[8..12].copy_from_slice(&trunc_body_len.to_le_bytes());
    assert!(
        matches!(
            relay.forward(job_id, 7, epoch, vol_id, 0, &trunc_open),
            Err(PagerError::InvalidRequest(_))
        ),
        "truncated OpenSession (req_body.len()==33) must be rejected with InvalidRequest"
    );

    // (b) Trailing bytes and concatenated second RVVM frame in one relay payload.
    let mut with_trailing = valid_open.clone();
    with_trailing.push(0x00);
    assert!(
        matches!(
            relay.forward(job_id, 7, epoch, vol_id, 0, &with_trailing),
            Err(PagerError::InvalidRequest(_))
        ),
        "RVVM frame with trailing byte must be rejected with InvalidRequest"
    );
    let mut concatenated = valid_open.clone();
    concatenated.extend_from_slice(&valid_open);
    assert!(
        matches!(
            relay.forward(job_id, 7, epoch, vol_id, 0, &concatenated),
            Err(PagerError::InvalidRequest(_))
        ),
        "concatenated second RVVM frame in one relay payload must be rejected with InvalidRequest"
    );
    assert_eq!(
        srv.request_count(),
        0,
        "boundary-rejected frames must never reach the upstream volume server"
    );

    // (c) Previously owned session_id is refused after revoke_sandbox (unregister_sandbox).
    let open_reply = relay
        .forward(job_id, 7, epoch, vol_id, 0, &valid_open)
        .expect("valid OpenSession succeeds");
    assert!(matches!(
        decode_response(&open_reply),
        Ok(VolumeResponse::SessionOpened {
            session_id: 601,
            ..
        })
    ));
    let lookup_ok = encode_lookup(2, 601, 1, "a");
    assert!(
        relay
            .forward(job_id, 7, epoch, vol_id, 1, &lookup_ok)
            .is_ok()
    );

    relay.revoke_sandbox(job_id);
    let lookup_after_revoke = encode_lookup(3, 601, 2, "a");
    assert!(
        matches!(
            relay.forward(job_id, 7, epoch, vol_id, 2, &lookup_after_revoke),
            Err(PagerError::Unauthorized(_))
        ),
        "previously owned session_id must be refused after revoke_sandbox"
    );

    // 2. Race: revoke_sandbox (unregister_sandbox) racing an in-flight OpenSession must NOT leave
    //    a stale session-ownership entry behind when the delayed OpenSession reply arrives.
    let arrived = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let slow_srv = MockRvvmServer::start(
        MockAction::DelayedOpenSession {
            session_id: 901,
            arrived: Arc::clone(&arrived),
            release: Arc::clone(&release),
        },
        None,
    );
    let race_relay = Arc::new(SocketVolumeRelayBackend::with_timeout(
        VolumeRelayEndpoint::Tcp(slow_srv.addr.to_string()),
        Duration::from_secs(5),
    ));
    let race_relay_bg = Arc::clone(&race_relay);
    let open_for_race = valid_open.clone();
    let in_flight =
        thread::spawn(move || race_relay_bg.forward(job_id, 7, epoch, vol_id, 0, &open_for_race));

    // Wait until the mock volume server has received the OpenSession request.
    {
        let (lock, cv) = &*arrived;
        let mut seen = lock.lock().unwrap();
        while !*seen {
            seen = cv.wait(seen).unwrap();
        }
    }

    // Unregister / revoke the sandbox while OpenSession is still in-flight!
    race_relay.revoke_sandbox(job_id);

    // Now release the upstream reply so OpenSession completes.
    {
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let race_reply = in_flight
        .join()
        .expect("in-flight OpenSession thread must not panic")
        .expect("in-flight OpenSession returns upstream reply");
    assert!(matches!(
        decode_response(&race_reply),
        Ok(VolumeResponse::SessionOpened {
            session_id: 901,
            ..
        })
    ));

    // Session 901 must NOT have been inserted into SessionOwnership after revoke_sandbox!
    let stale_lookup = encode_lookup(10, 901, 1, "stale");
    assert!(
        matches!(
            race_relay.forward(job_id, 7, epoch, vol_id, 1, &stale_lookup),
            Err(PagerError::Unauthorized(_))
        ),
        "in-flight OpenSession racing revoke_sandbox must not leave a stale session entry behind"
    );
}
