#![forbid(unsafe_code)]

//! End-to-end integration and black-box CLI tests for `rvisor-infra-registry` mTLS 1.3
//! (`--tls-*`) and `VolumeServiceRootSource` Raft failover + mTLS 1.3.

use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::{ServerConfig, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_blob::{BlobId, BlobSlice, BlobStore, LocalDirStore};
use rvisor_infra_registry::{
    DEFAULT_VOLUME_TLS_SERVER_NAME, RegistryMtlsClient, VolumeRootSource, VolumeServiceRootSource,
    build_registry_server_tls, build_volume_client_tls, load_svid_from_pem_files,
    parse_client_roles, parse_server_name, parse_volume_shard_endpoints,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config, extract_peer_svid,
    now_unix_secs,
};
use rvisor_infra_volume::{
    ExtentBacking, ExtentDelta, LeaseMode, ListenEndpoint, LocalWalVolumeLog,
    ManualClock as VolumeManualClock, ROOT_INODE, VOLUME_PROTO_VERSION, VolumeConfig, VolumeError,
    VolumeMessage, VolumeRequest, VolumeRequestEnvelope, VolumeResponse, VolumeServer,
    VolumeServerHandle, VolumeService, VolumeServiceConfig, WireVolumeError,
};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-east-1";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rv-reg-mtls-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create unique temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("ascii b64"));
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
    let mut cert_pem = String::new();
    for c in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", c.as_ref()));
    }
    let key_pem = encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der);
    let mut bundle_pem = String::new();
    for anchor in authority.trust_bundle_store().current().anchors() {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }

    let cert_path = dir.join(format!("{prefix}.crt.pem"));
    let key_path = dir.join(format!("{prefix}.key.pem"));
    let bundle_path = dir.join(format!("{prefix}.bundle.pem"));
    fs::write(&cert_path, cert_pem).expect("write cert pem");
    fs::write(&key_path, key_pem).expect("write key pem");
    fs::write(&bundle_path, bundle_pem).expect("write bundle pem");
    (cert_path, key_path, bundle_path)
}

fn new_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority")
}

fn make_volume_server_tls(
    authority: &TwoLoopAuthority,
    now: i64,
    cluster: &str,
    node: &str,
) -> Arc<ServerConfig> {
    let svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, cluster, node)).expect("log svid");
    let leaf = authority
        .issue_leaf(&svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue volume leaf");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));
    let policy = PeerPolicy::roles_in_region(
        TRUST_DOMAIN,
        REGION,
        [SvidRoleKind::Worker, SvidRoleKind::Api],
    );
    build_mtls_server_config(resolver, authority.trust_bundle_store(), policy)
        .expect("build volume server tls")
}

/// Lightweight mock RVVM follower that speaks plaintext or real TLS 1.3 mTLS, completes the RVVM
/// handshake, and replies `NotLeader { leader_hint }` to every request.
struct MockNotLeaderFollower {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockNotLeaderFollower {
    fn start(leader_hint: Option<String>, tls: Option<Arc<ServerConfig>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock follower");
        listener.set_nonblocking(true).expect("set nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);

        let join = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let hint = leader_hint.clone();
                        let tls_cfg = tls.clone();
                        let hits_c = Arc::clone(&hits_bg);
                        conns.push(thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
                            if let Some(cfg) = tls_cfg {
                                let Ok(mut conn) = ServerConnection::new(cfg) else {
                                    return;
                                };
                                let mut s = stream;
                                while conn.is_handshaking() {
                                    match conn.complete_io(&mut s) {
                                        Ok((0, 0)) => return,
                                        Ok(_) => {}
                                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                }
                                let mut tls_stream = StreamOwned::new(conn, s);
                                serve_not_leader_loop(&mut tls_stream, hint, &hits_c);
                            } else {
                                let mut s = stream;
                                serve_not_leader_loop(&mut s, hint, &hits_c);
                            }
                        }));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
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
            hits,
            stop,
            join: Some(join),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }
}

impl Drop for MockNotLeaderFollower {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn serve_not_leader_loop<S: Read + Write>(
    stream: &mut S,
    hint: Option<String>,
    hits: &AtomicUsize,
) {
    while let Ok(Some((hdr, msg))) = VolumeMessage::read_from(stream) {
        match msg {
            VolumeMessage::Hello { .. } => {
                let ack = VolumeMessage::HelloAck {
                    negotiated_version: VOLUME_PROTO_VERSION,
                };
                if ack.write_to(stream, hdr.correlation_id).is_err() {
                    return;
                }
            }
            VolumeMessage::Request(_) => {
                hits.fetch_add(1, Ordering::Relaxed);
                let err = VolumeError::NotLeader {
                    leader_hint: hint.clone(),
                    term: LeaderTerm(7),
                };
                let resp = VolumeMessage::Response(Err(WireVolumeError::from(&err)));
                if resp.write_to(stream, hdr.correlation_id).is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

fn start_real_volume_leader(
    wal_dir: PathBuf,
    store: Arc<dyn BlobStore>,
    tls: Option<Arc<ServerConfig>>,
) -> (Arc<VolumeService>, VolumeServerHandle, String) {
    let log = Arc::new(LocalWalVolumeLog::open(wal_dir).expect("open volume wal"));
    let clock = Arc::new(VolumeManualClock::new(1_700_000_000_000));
    let svc = Arc::new(
        VolumeService::open(store, log, clock, None, VolumeServiceConfig::default())
            .expect("open VolumeService"),
    );
    let mut srv = VolumeServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".parse().unwrap()),
        Arc::clone(&svc),
    )
    .expect("bind VolumeServer");
    if let Some(cfg) = tls {
        srv = srv.with_tls_config(cfg).expect("configure volume TLS");
    }
    let handle = srv.spawn();
    let addr = handle.bound_addr().to_string();
    (svc, handle, addr)
}

fn populate_volume_with_live_roots(
    svc: &VolumeService,
    store: &LocalDirStore,
    vol_id: u64,
    payload: &[u8],
) -> (BlobId, BlobId) {
    let cfg = VolumeConfig {
        tenant_id: 77,
        ..VolumeConfig::default()
    };
    let job_id = JobId::new(1, vol_id);
    svc.execute(VolumeRequestEnvelope {
        session_id: 0,
        seq: 0,
        request: VolumeRequest::CreateVolume {
            volume_id: vol_id,
            config: cfg,
        },
    })
    .expect("create volume");
    let VolumeResponse::SessionOpened { session_id, .. } = svc
        .execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSession {
                volume_id: vol_id,
                tenant_id: 77,
                job_id,
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: Vec::new(),
            },
        })
        .expect("open session")
    else {
        panic!("expected SessionOpened");
    };
    let VolumeResponse::Attr { attr: file_attr } = svc
        .execute(VolumeRequestEnvelope {
            session_id,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "data.bin".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .expect("create file")
    else {
        panic!("expected Attr");
    };
    let VolumeResponse::LeaseGranted {
        epoch: lease_epoch, ..
    } = svc
        .execute(VolumeRequestEnvelope {
            session_id,
            seq: 2,
            request: VolumeRequest::AcquireLease {
                inode: file_attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .expect("acquire lease")
    else {
        panic!("expected LeaseGranted");
    };
    let (data_blob, _) = store.put_data(payload).expect("put data blob");
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq: 3,
        request: VolumeRequest::Publish {
            inode: file_attr.inode,
            lease_epoch,
            deltas: vec![ExtentDelta {
                file_offset: 0,
                len: payload.len() as u64,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: data_blob,
                    offset: 0,
                    len: payload.len() as u32,
                }),
            }],
            mtime_unix_ms: 1_700_000_001_000,
            expected_base_versions: None,
        },
    })
    .expect("publish extents");
    let tree_root = svc.flush_volume(vol_id).expect("flush volume");

    // Also publish a second unflushed tail blob so BOTH `root_index_blobs` and
    // `unflushed_tail_blobs` are live GC roots.
    let mut tail_payload = payload.to_vec();
    tail_payload.extend_from_slice(b"-unflushed-tail");
    let (tail_blob, _) = store.put_data(&tail_payload).expect("put tail blob");
    svc.execute(VolumeRequestEnvelope {
        session_id,
        seq: 4,
        request: VolumeRequest::Publish {
            inode: file_attr.inode,
            lease_epoch,
            deltas: vec![ExtentDelta {
                file_offset: 4096,
                len: tail_payload.len() as u64,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id: tail_blob,
                    offset: 0,
                    len: tail_payload.len() as u32,
                }),
            }],
            mtime_unix_ms: 1_700_000_002_000,
            expected_base_versions: None,
        },
    })
    .expect("publish unflushed tail");

    (tree_root, tail_blob)
}

fn wait_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if let Ok(sa) = trimmed.parse::<SocketAddr>() {
                return sa;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for addr_file {}", path.display());
}

// ---------------------------------------------------------------------------
// Test 1: PEM loading, role parsing, shard parsing, and fail-closed validation
// ---------------------------------------------------------------------------

#[test]
fn mtls_pem_loading_and_config_fail_closed() {
    let dir = TempDir::new("pem-validation");
    let now = now_unix_secs();
    let auth1 = new_authority(now);
    let auth2 = new_authority(now);

    let reg_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-0")).unwrap();
    let other_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-1")).unwrap();
    let leaf1 = auth1
        .issue_leaf(&reg_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf2 = auth1
        .issue_leaf(&other_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf_untrusted = auth2
        .issue_leaf(&reg_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();

    let (cert1, key1, bundle1) = write_svid_pems(dir.path(), "reg1", &leaf1, &auth1);
    let (_cert2, key2, _bundle2) = write_svid_pems(dir.path(), "reg2", &leaf2, &auth1);
    let (cert_bad_ca, key_bad_ca, _bundle_bad) =
        write_svid_pems(dir.path(), "badca", &leaf_untrusted, &auth2);

    // Valid load succeeds and extracts expected SvidId.
    let mat = load_svid_from_pem_files(&cert1, &key1, &bundle1, TRUST_DOMAIN).unwrap();
    assert_eq!(mat.svid_id, reg_id);

    // Mismatched private key fails closed.
    assert!(load_svid_from_pem_files(&cert1, &key2, &bundle1, TRUST_DOMAIN).is_err());
    // Wrong trust domain fails closed.
    assert!(load_svid_from_pem_files(&cert1, &key1, &bundle1, "other.domain").is_err());
    // Untrusted CA bundle fails closed.
    assert!(load_svid_from_pem_files(&cert_bad_ca, &key_bad_ca, &bundle1, TRUST_DOMAIN).is_err());

    // Role parsing & config builders fail closed on invalid input.
    assert_eq!(
        parse_client_roles("worker,API,worker").unwrap(),
        vec![SvidRoleKind::Worker, SvidRoleKind::Api]
    );
    assert!(parse_client_roles("").is_err());
    assert!(parse_client_roles("worker,").is_err());
    assert!(parse_client_roles("worker, api").is_err());
    assert!(parse_client_roles("bogus").is_err());

    assert!(
        build_registry_server_tls(
            Arc::clone(&mat.resolver),
            mat.trust_bundle.clone(),
            TRUST_DOMAIN,
            Some(REGION.into()),
            &[],
        )
        .is_err()
    );
    assert!(
        build_volume_client_tls(
            Arc::clone(&mat.resolver),
            mat.trust_bundle.clone(),
            TRUST_DOMAIN,
            REGION,
            Some(String::new()),
        )
        .is_err()
    );
    assert!(parse_server_name("").is_err());

    // Shard endpoint parsing deduplicates and rejects malformed segments.
    assert_eq!(
        parse_volume_shard_endpoints("127.0.0.1:7001,127.0.0.1:7002,127.0.0.1:7001").unwrap(),
        vec!["127.0.0.1:7001", "127.0.0.1:7002"]
    );
    for bad in [
        "",
        "127.0.0.1:7001,",
        ",127.0.0.1:7001",
        "127.0.0.1:7001, 127.0.0.1:7002",
    ] {
        assert!(parse_volume_shard_endpoints(bad).is_err(), "bad={bad:?}");
    }
}

// ---------------------------------------------------------------------------
// Test 2: VolumeServiceRootSource Raft failover, SSRF guard, multi-shard union,
//         and mTLS 1.3 enforcement
// ---------------------------------------------------------------------------

#[test]
fn volume_service_root_source_raft_failover_ssrf_and_mtls() {
    let dir = TempDir::new("vol-failover-mtls");
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let store = Arc::new(LocalDirStore::open(dir.join("blobs")).unwrap());
    let sni = parse_server_name(DEFAULT_VOLUME_TLS_SERVER_NAME).unwrap();

    // Registry's API SVID client TLS targeting `vol-shard-0`.
    let reg_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-0")).unwrap();
    let reg_leaf = authority
        .issue_leaf(&reg_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let reg_resolver = Arc::new(RotatingSvidStore::new(&reg_leaf).unwrap());
    let vol_client_tls_shard0 = build_volume_client_tls(
        Arc::clone(&reg_resolver),
        trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
        Some("vol-shard-0".into()),
    )
    .unwrap();
    let vol_client_tls_any_shard = build_volume_client_tls(
        Arc::clone(&reg_resolver),
        trust_bundle,
        TRUST_DOMAIN,
        REGION,
        None,
    )
    .unwrap();

    // Shard A: real mTLS VolumeServer leader (vol-shard-0) + 2 mock mTLS followers + 1 dead port.
    let shard_a_leader_tls = make_volume_server_tls(&authority, now, "vol-shard-0", "node-2");
    let (svc_a, _srv_a, leader_a_addr) = start_real_volume_leader(
        dir.join("wal-a"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Some(shard_a_leader_tls),
    );
    let (tree_a, tail_a) = populate_volume_with_live_roots(&svc_a, &store, 10, b"shard-a-payload");

    // Rogue unconfigured listener to verify SSRF guard ignores unconfigured `leader_hint`.
    let rogue_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let rogue_addr = rogue_listener.local_addr().unwrap();
    rogue_listener.set_nonblocking(true).unwrap();

    let follower_rogue_hint = MockNotLeaderFollower::start(
        Some(rogue_addr.to_string()),
        Some(make_volume_server_tls(
            &authority,
            now,
            "vol-shard-0",
            "node-0",
        )),
    );
    let follower_valid_hint = MockNotLeaderFollower::start(
        Some(leader_a_addr.clone()),
        Some(make_volume_server_tls(
            &authority,
            now,
            "vol-shard-0",
            "node-1",
        )),
    );

    // Closed port (bind then drop) simulating a crashed Raft member.
    let dead_addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };

    // Shard B: second independent volume shard (`vol-shard-1`) with its own roots.
    let shard_b_leader_tls = make_volume_server_tls(&authority, now, "vol-shard-1", "node-0");
    let (svc_b, _srv_b, leader_b_addr) = start_real_volume_leader(
        dir.join("wal-b"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Some(shard_b_leader_tls),
    );
    let (tree_b, tail_b) = populate_volume_with_live_roots(&svc_b, &store, 20, b"shard-b-payload");

    // 1. Multi-shard mTLS walk:
    //    Shard A = [dead, follower_rogue_hint, follower_valid_hint, real_leader_a]
    //    Shard B = [real_leader_b]
    let shard_a_spec = format!(
        "{dead_addr},{},{},{leader_a_addr}",
        follower_rogue_hint.addr, follower_valid_hint.addr
    );
    let source = VolumeServiceRootSource::new(
        vec![shard_a_spec.clone(), leader_b_addr.clone()],
        Duration::from_secs(5),
    )
    .with_tls_config(sni.clone(), vol_client_tls_any_shard);
    assert!(source.is_tls());

    let roots = source
        .live_volume_roots()
        .expect("multi-shard mTLS failover walk should succeed");
    assert!(roots.root_index_blobs.contains(&tree_a));
    assert!(roots.root_index_blobs.contains(&tree_b));
    assert!(roots.unflushed_tail_blobs.contains(&tail_a));
    assert!(roots.unflushed_tail_blobs.contains(&tail_b));

    // SSRF check: rogue unconfigured listener received ZERO connections!
    assert!(
        matches!(rogue_listener.accept(), Err(e) if e.kind() == io::ErrorKind::WouldBlock),
        "rogue unconfigured leader_hint must never be dialed"
    );
    assert_eq!(follower_rogue_hint.hits(), 1);
    assert_eq!(follower_valid_hint.hits(), 1);

    // 2. Second walk reuses cached preferred leader (followers get 0 additional hits).
    let roots2 = source
        .live_volume_roots()
        .expect("second walk should hit cached leader directly");
    assert_eq!(roots, roots2);
    assert_eq!(follower_rogue_hint.hits(), 1);
    assert_eq!(follower_valid_hint.hits(), 1);

    // 3. Exact cluster enforcement rejects `vol-shard-1` when expecting `vol-shard-0`,
    //    and succeeds against `vol-shard-0`.
    let pinned_ok = VolumeServiceRootSource::new(vec![shard_a_spec], Duration::from_secs(5))
        .with_tls_config(sni.clone(), Arc::clone(&vol_client_tls_shard0));
    let pinned_roots = pinned_ok
        .live_volume_roots()
        .expect("vol-shard-0 cluster pin must accept vol-shard-0");
    assert!(pinned_roots.root_index_blobs.contains(&tree_a));

    let pinned_wrong = VolumeServiceRootSource::new(vec![leader_b_addr], Duration::from_secs(3))
        .with_tls_config(sni.clone(), Arc::clone(&vol_client_tls_shard0));
    assert!(
        pinned_wrong.live_volume_roots().is_err(),
        "vol-shard-0 cluster pin must reject vol-shard-1 server SVID"
    );

    // 4. Plaintext VolumeServer is rejected when mTLS client is configured.
    let (_svc_plain, _srv_plain, plain_addr) = start_real_volume_leader(
        dir.join("wal-plain"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        None,
    );
    let mtls_vs_plain = VolumeServiceRootSource::new(vec![plain_addr], Duration::from_secs(3))
        .with_tls_config(sni.clone(), Arc::clone(&vol_client_tls_shard0));
    assert!(
        mtls_vs_plain.live_volume_roots().is_err(),
        "mTLS VolumeServiceRootSource must fail closed against plaintext VolumeServer"
    );

    // 5. Unix endpoint fails closed when mTLS is enabled.
    let unix_src = VolumeServiceRootSource::new(
        vec![format!("unix://{}", dir.join("vol.sock").display())],
        Duration::from_secs(3),
    )
    .with_tls_config(sni, vol_client_tls_shard0);
    assert!(
        unix_src.live_volume_roots().is_err(),
        "mTLS VolumeServiceRootSource must reject unix:// endpoints"
    );
}

// ---------------------------------------------------------------------------
// Test 3: Black-box `rvisor-infra-registry` binary end-to-end mTLS 1.3 +
//         Raft volume failover GC
// ---------------------------------------------------------------------------

#[test]
fn registry_cli_binary_mtls_and_raft_volume_gc_end_to_end() {
    let dir = TempDir::new("cli-e2e-mtls-gc");
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let blob_dir = dir.join("blobs");
    let state_dir = dir.join("state");
    let addr_file = dir.join("registry.addr");
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());

    // Start a real mTLS VolumeServer leader (vol-shard-0) + mock mTLS follower + dead port.
    let leader_tls = make_volume_server_tls(&authority, now, "vol-shard-0", "node-1");
    let (svc, _srv, leader_addr) = start_real_volume_leader(
        dir.join("vol-wal"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Some(leader_tls),
    );
    let (tree_root, tail_blob) =
        populate_volume_with_live_roots(&svc, &store, 100, b"cli-e2e-live-volume-data");

    // Put an unreferenced orphan blob in the shared blob_dir that GC MUST sweep.
    let (orphan_blob, _) = store.put_data(b"unreferenced-orphan-blob").unwrap();
    // Wait briefly so orphan_blob exceeds `--grace-ms 1`.
    thread::sleep(Duration::from_millis(20));

    let follower = MockNotLeaderFollower::start(
        Some(leader_addr.clone()),
        Some(make_volume_server_tls(
            &authority,
            now,
            "vol-shard-0",
            "node-0",
        )),
    );
    let dead_addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };

    // Write registry's own API X.509-SVID PEM files.
    let reg_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-cli-0")).unwrap();
    let reg_leaf = authority
        .issue_leaf(&reg_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let (cert_path, key_path, bundle_path) =
        write_svid_pems(dir.path(), "reg", &reg_leaf, &authority);

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--volume-addr",
            &format!("{dead_addr},{},{leader_addr}", follower.addr),
            "--freshness-ms",
            "0",
            "--max-commit-ms",
            "0",
            "--clock-slack-ms",
            "0",
            "--grace-ms",
            "1",
            "--tls-cert",
            cert_path.to_str().unwrap(),
            "--tls-key",
            key_path.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle_path.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
            "--tls-client-roles",
            "worker,api",
            "--tls-volume-cluster",
            "vol-shard-0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-registry binary");
    let _child_guard = ChildGuard(Some(child));

    let bound_addr = wait_addr_file(&addr_file, Duration::from_secs(10));
    let reg_sni = ServerName::try_from("registry.internal").unwrap();

    // 1. Authorized `Worker` client connects over mTLS 1.3 and checks `/healthz`.
    let worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w-0")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        trust_bundle.clone(),
        PeerPolicy::exact(reg_svid.clone()),
    )
    .unwrap();
    let worker_client = RegistryMtlsClient::new(
        bound_addr,
        reg_sni.clone(),
        worker_tls,
        Duration::from_secs(5),
    )
    .unwrap();

    let health = worker_client.request("GET", "/healthz", &[]).unwrap();
    assert_eq!(health.status, 200);
    assert_eq!(health.body, b"ok\n");
    let peer = extract_peer_svid(Some(health.peer_certificates())).unwrap();
    assert_eq!(peer, reg_svid);

    // 2. Unauthorized `Edge` client is rejected by `--tls-client-roles worker,api`.
    let edge_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-0")).unwrap();
    let edge_leaf = authority
        .issue_leaf(&edge_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let edge_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        trust_bundle.clone(),
        PeerPolicy::exact(reg_svid.clone()),
    )
    .unwrap();
    let edge_client = RegistryMtlsClient::new(
        bound_addr,
        reg_sni.clone(),
        edge_tls,
        Duration::from_secs(3),
    )
    .unwrap();
    assert!(
        edge_client.request("GET", "/healthz", &[]).is_err(),
        "Edge SVID must be rejected when --tls-client-roles is worker,api"
    );

    // 3. Plaintext HTTP client is rejected by mTLS listener.
    let mut plain = TcpStream::connect_timeout(&bound_addr, Duration::from_secs(2)).unwrap();
    let _ = plain.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = plain.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n");
    let mut buf = [0u8; 64];
    let n = plain.read(&mut buf).unwrap_or(0);
    assert!(
        !buf[..n].starts_with(b"HTTP/1.1 200"),
        "plaintext HTTP must not receive 200 OK from mTLS registry"
    );

    // 4a. `Worker` role is denied `POST /v1/gc/run` by per-endpoint RBAC (403 Forbidden).
    let worker_gc_resp = worker_client.request("POST", "/v1/gc/run", &[]).unwrap();
    assert_eq!(
        worker_gc_resp.status,
        403,
        "Worker must be denied POST /v1/gc/run: {}",
        String::from_utf8_lossy(&worker_gc_resp.body)
    );

    // 4b. Control-plane `Api` client triggers `POST /v1/gc/run` over mTLS 1.3:
    //     Registry queries `--volume-addr` (fails over dead -> mTLS follower -> real mTLS leader),
    //     pins both `tree_root` and `tail_blob`, and sweeps `orphan_blob`!
    let api_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "api-0")).unwrap();
    let api_leaf = authority
        .issue_leaf(&api_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let api_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        trust_bundle,
        PeerPolicy::exact(reg_svid),
    )
    .unwrap();
    let api_client =
        RegistryMtlsClient::new(bound_addr, reg_sni, api_tls, Duration::from_secs(5)).unwrap();
    let gc_resp = api_client.request("POST", "/v1/gc/run", &[]).unwrap();
    let gc_body = String::from_utf8(gc_resp.body).unwrap();
    assert_eq!(gc_resp.status, 200, "gc response body={gc_body}");
    assert!(
        gc_body.contains("\"dangling_ref_count\":0"),
        "body={gc_body}"
    );
    assert_eq!(
        follower.hits(),
        1,
        "registry CLI should have contacted follower and redirected to real mTLS leader"
    );

    assert!(
        store.head(&tree_root).unwrap().is_some(),
        "live volume tree root must survive GC"
    );
    assert!(
        store.head(&tail_blob).unwrap().is_some(),
        "live volume unflushed tail blob must survive GC"
    );
    assert!(
        store.head(&orphan_blob).unwrap().is_none(),
        "unreferenced orphan blob must be swept by GC"
    );
}

#[test]
fn cli_registry_mtls_live_pem_hot_reload_survives_bad_write_and_full_root_rotation() {
    let dir = TempDir::new("cli-live-reload");
    let now = now_unix_secs();
    let mut authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();

    let reg_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-reload")).unwrap();
    let worker_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-reload")).unwrap();
    let wrong_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-other")).unwrap();

    // Generation 1 credentials (Root G1).
    let reg_leaf_g1 = authority
        .issue_leaf(&reg_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf_g1 = authority
        .issue_leaf(&worker_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let g1_bundle = authority.trust_bundle_store().current();
    let g1_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g1).unwrap()),
        TrustBundleStore::new((*g1_bundle).clone()),
        PeerPolicy::exact(reg_svid.clone()),
    )
    .unwrap();

    let (cert_path, key_path, bundle_path) =
        write_svid_pems(dir.path(), "reg", &reg_leaf_g1, &authority);

    // Direct API checks: Duration::ZERO rejected; wrong-identity reload rejected fail-closed.
    let direct_mat =
        load_svid_from_pem_files(&cert_path, &key_path, &bundle_path, TRUST_DOMAIN).unwrap();
    assert!(
        direct_mat
            .spawn_pem_reloader(
                cert_path.clone(),
                key_path.clone(),
                bundle_path.clone(),
                Duration::ZERO,
            )
            .is_err(),
        "Duration::ZERO reload interval must fail closed"
    );
    let wrong_leaf_check = authority
        .issue_leaf(&wrong_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let (wc, wk, wb) = write_svid_pems(dir.path(), "wrong-check", &wrong_leaf_check, &authority);
    assert!(
        direct_mat.reload_from_pem_files(&wc, &wk, &wb).is_err(),
        "reload_from_pem_files must reject changed SPIFFE identity"
    );
    let blob_dir = dir.join("blobs");
    let state_dir = dir.join("state");
    let addr_file = dir.join("reg.addr");

    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--tls-cert",
            cert_path.to_str().unwrap(),
            "--tls-key",
            key_path.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle_path.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
            "--tls-reload-interval-ms",
            "25",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-registry");
    let _child = ChildGuard(Some(child));

    let bound_addr = wait_addr_file(&addr_file, Duration::from_secs(10));
    let reg_sni = parse_server_name("registry.rvisor.internal").unwrap();
    let g1_client = RegistryMtlsClient::new(
        bound_addr,
        reg_sni.clone(),
        g1_client_tls,
        Duration::from_secs(2),
    )
    .unwrap();

    // 1. G1 client succeeds before rotation.
    let resp = g1_client.request("GET", "/healthz", &[]).unwrap();
    assert_eq!(resp.status, 200);

    // 2. Corrupt key write + wrong SPIFFE identity write must fail safe (G1 stays active).
    let saved_key = fs::read(&key_path).unwrap();
    fs::write(
        &key_path,
        "-----BEGIN PRIVATE KEY-----\ncorrupt\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    assert_eq!(
        g1_client.request("GET", "/healthz", &[]).unwrap().status,
        200
    );
    fs::write(&key_path, &saved_key).unwrap();

    let wrong_leaf = authority
        .issue_leaf(&wrong_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let _ = write_svid_pems(dir.path(), "reg", &wrong_leaf, &authority);
    thread::sleep(Duration::from_millis(80));
    assert_eq!(
        g1_client.request("GET", "/healthz", &[]).unwrap().status,
        200
    );

    // 3. Full Loop 1 Root CA rotation + Loop 2 leaf renewal + G1 retirement without restart.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();
    let reg_leaf_g2 = authority
        .issue_leaf(&reg_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf_g2 = authority
        .issue_leaf(&worker_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    authority.retire_previous_root();

    let g2_bundle = authority.trust_bundle_store().current();
    assert_eq!(g2_bundle.anchors().len(), 1, "only G2 root remains");
    let g2_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g2).unwrap()),
        TrustBundleStore::new((*g2_bundle).clone()),
        PeerPolicy::exact(reg_svid),
    )
    .unwrap();
    let g2_client =
        RegistryMtlsClient::new(bound_addr, reg_sni, g2_client_tls, Duration::from_secs(2))
            .unwrap();

    let _ = write_svid_pems(dir.path(), "reg", &reg_leaf_g2, &authority);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match g2_client.request("GET", "/healthz", &[]) {
            Ok(resp) if resp.status == 200 => break,
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(30)),
            Err(e) => panic!("G2 client did not succeed after registry PEM hot-reload: {e}"),
            Ok(resp) => panic!("unexpected status {} after hot-reload", resp.status),
        }
    }

    // Retired G1 client must now be rejected.
    assert!(
        g1_client.request("GET", "/healthz", &[]).is_err(),
        "retired G1 client must be rejected after G2 trust-bundle hot-reload"
    );
}

#[cfg(unix)]
fn atomic_write_pem(path: &Path, content: &str) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
    fs::write(&tmp, content).expect("write temp pem file");
    fs::rename(&tmp, path).expect("atomic rename pem file");
}

#[cfg(unix)]
fn write_svid_pems_atomic(
    cert_path: &Path,
    key_path: &Path,
    bundle_path: &Path,
    leaf: &LeafSvid,
    authority: &TwoLoopAuthority,
) {
    let mut cert_pem = String::new();
    for c in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", c.as_ref()));
    }
    atomic_write_pem(cert_path, &cert_pem);
    atomic_write_pem(
        key_path,
        &encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
    );
    let mut bundle_pem = String::new();
    for anchor in authority.trust_bundle_store().current().anchors() {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", &anchor.raw_der));
    }
    atomic_write_pem(bundle_path, &bundle_pem);
}

#[cfg(unix)]
fn send_sighup(child: &Child) {
    let status = Command::new("kill")
        .args(["-HUP", &child.id().to_string()])
        .status()
        .expect("invoke kill -HUP");
    assert!(status.success(), "kill -HUP failed: {status}");
}

#[cfg(unix)]
fn wait_stderr_occurrences(stderr_path: &Path, needle: &str, min_count: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let content = fs::read_to_string(stderr_path).unwrap_or_default();
        if content.matches(needle).count() >= min_count {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {min_count} occurrence(s) of {needle:?} in {}; stderr:\n{content}",
            stderr_path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[test]
fn cli_registry_mtls_sighup_rotation_inbound_and_outbound_volume() {
    let dir = TempDir::new("cli-sighup-rot");
    let now = now_unix_secs();
    let mut authority = new_authority(now);

    let blob_dir = dir.join("blobs");
    let state_dir = dir.join("state");
    let addr_file = dir.join("reg.addr");
    let stderr_file = dir.join("reg.stderr");
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());

    let reg_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-sighup")).unwrap();
    let worker_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "api-sighup")).unwrap();
    let vol_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-sighup", "node-1")).unwrap();
    let wrong_svid =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api(REGION, "registry-wrong")).unwrap();

    // Generation 1 credentials for volume server, registry, and worker client.
    let vol_leaf_g1 = authority
        .issue_leaf(&vol_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let (vol_cert, vol_key, vol_bundle) =
        write_svid_pems(dir.path(), "vol", &vol_leaf_g1, &authority);
    let vol_mat = rvisor_infra_volume::load_svid_from_pem_files(
        &vol_cert,
        &vol_key,
        &vol_bundle,
        TRUST_DOMAIN,
    )
    .expect("load volume SVID material");
    let vol_server_tls = rvisor_infra_volume::VolumeRaftMtlsConfig::new(
        Arc::clone(&vol_mat.resolver),
        vol_mat.trust_bundle.clone(),
        TRUST_DOMAIN,
        REGION,
    )
    .with_cluster("vol-sighup")
    .build_rvvm_server_tls([SvidRoleKind::Api, SvidRoleKind::Worker])
    .expect("build volume server TLS");
    let (svc, _srv, vol_addr) = start_real_volume_leader(
        dir.join("vol-wal"),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Some(vol_server_tls),
    );
    let (tree_root, tail_blob) =
        populate_volume_with_live_roots(&svc, &store, 200, b"sighup-live-volume-data");
    let (orphan_g1, _) = store.put_data(b"sighup-orphan-g1").unwrap();
    thread::sleep(Duration::from_millis(20));

    let reg_leaf_g1 = authority
        .issue_leaf(&reg_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf_g1 = authority
        .issue_leaf(&worker_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let g1_bundle = authority.trust_bundle_store().current();
    let g1_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g1).unwrap()),
        TrustBundleStore::new((*g1_bundle).clone()),
        PeerPolicy::exact(reg_svid.clone()),
    )
    .unwrap();
    let (cert_path, key_path, bundle_path) =
        write_svid_pems(dir.path(), "reg", &reg_leaf_g1, &authority);

    let stderr_handle = fs::File::create(&stderr_file).expect("create stderr file");
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--volume-addr",
            &vol_addr,
            "--freshness-ms",
            "0",
            "--max-commit-ms",
            "0",
            "--clock-slack-ms",
            "0",
            "--grace-ms",
            "1",
            "--tls-cert",
            cert_path.to_str().unwrap(),
            "--tls-key",
            key_path.to_str().unwrap(),
            "--tls-trust-bundle",
            bundle_path.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
            "--tls-client-roles",
            "worker,api",
            "--tls-volume-cluster",
            "vol-sighup",
            "--tls-reload-interval-ms",
            "0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_handle))
        .spawn()
        .expect("spawn rvisor-infra-registry with --tls-reload-interval-ms 0");
    let mut child_guard = ChildGuard(Some(child));

    let bound_addr = wait_addr_file(&addr_file, Duration::from_secs(10));
    let reg_sni = parse_server_name("registry.rvisor.internal").unwrap();
    let g1_client = RegistryMtlsClient::new(
        bound_addr,
        reg_sni.clone(),
        g1_client_tls,
        Duration::from_secs(5),
    )
    .unwrap();

    // 1. G1 inbound HTTPS + outbound volume GC walk both succeed.
    assert_eq!(
        g1_client.request("GET", "/healthz", &[]).unwrap().status,
        200
    );
    let gc1 = g1_client.request("POST", "/v1/gc/run", &[]).unwrap();
    assert_eq!(gc1.status, 200);
    assert!(store.head(&tree_root).unwrap().is_some());
    assert!(store.head(&tail_blob).unwrap().is_some());
    assert!(store.head(&orphan_g1).unwrap().is_none());

    // 2. Rotate Root CA + issue G2 leaves + retire G1 root.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();
    let vol_leaf_g2 = authority
        .issue_leaf(&vol_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let reg_leaf_g2 = authority
        .issue_leaf(&reg_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_leaf_g2 = authority
        .issue_leaf(&worker_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    authority.retire_previous_root();

    let g2_bundle = authority.trust_bundle_store().current();
    assert_eq!(g2_bundle.anchors().len(), 1, "only G2 root remains");

    // Hot-reload volume server to G2-only, then atomically replace registry PEMs and SIGHUP.
    write_svid_pems_atomic(&vol_cert, &vol_key, &vol_bundle, &vol_leaf_g2, &authority);
    vol_mat
        .reload_from_pem_files(&vol_cert, &vol_key, &vol_bundle)
        .expect("reload volume server to G2");
    write_svid_pems_atomic(
        &cert_path,
        &key_path,
        &bundle_path,
        &reg_leaf_g2,
        &authority,
    );

    send_sighup(child_guard.0.as_ref().expect("registry child"));
    wait_stderr_occurrences(
        &stderr_file,
        "reloaded SVID PEM on SIGHUP",
        1,
        Duration::from_secs(5),
    );
    assert!(
        child_guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "registry must stay alive after SIGHUP"
    );

    let g2_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf_g2).unwrap()),
        TrustBundleStore::new((*g2_bundle).clone()),
        PeerPolicy::exact(reg_svid),
    )
    .unwrap();
    let g2_client =
        RegistryMtlsClient::new(bound_addr, reg_sni, g2_client_tls, Duration::from_secs(5))
            .unwrap();

    // Put a second orphan blob and verify G2 inbound HTTPS + G2 outbound volume GC walk succeed!
    let (orphan_g2, _) = store.put_data(b"sighup-orphan-g2").unwrap();
    thread::sleep(Duration::from_millis(20));

    assert_eq!(
        g2_client.request("GET", "/healthz", &[]).unwrap().status,
        200
    );
    let gc2 = g2_client.request("POST", "/v1/gc/run", &[]).unwrap();
    assert_eq!(
        gc2.status,
        200,
        "G2 outbound volume GC must succeed after SIGHUP: {}",
        String::from_utf8_lossy(&gc2.body)
    );
    assert!(store.head(&tree_root).unwrap().is_some());
    assert!(store.head(&tail_blob).unwrap().is_some());
    assert!(store.head(&orphan_g2).unwrap().is_none());

    // Retired G1 client must now be rejected.
    assert!(
        g1_client.request("GET", "/healthz", &[]).is_err(),
        "retired G1 client must be rejected after SIGHUP rotation to G2"
    );

    // 3. Corrupt PEM + SIGHUP -> stays alive, logs failure, keeps G2 active.
    let saved_g2_key = fs::read_to_string(&key_path).unwrap();
    atomic_write_pem(
        &key_path,
        "-----BEGIN PRIVATE KEY-----\ncorrupt-key\n-----END PRIVATE KEY-----\n",
    );
    send_sighup(child_guard.0.as_ref().expect("registry child"));
    wait_stderr_occurrences(
        &stderr_file,
        "SIGHUP SVID PEM reload failed",
        1,
        Duration::from_secs(5),
    );
    assert!(
        child_guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "registry must stay alive after corrupt PEM SIGHUP"
    );
    assert_eq!(
        g2_client.request("GET", "/healthz", &[]).unwrap().status,
        200
    );
    assert_eq!(
        g2_client.request("POST", "/v1/gc/run", &[]).unwrap().status,
        200
    );
    atomic_write_pem(&key_path, &saved_g2_key);

    // 4. Valid G2-signed PEM with WRONG SPIFFE ID + SIGHUP -> rejected, keeps G2 active.
    let wrong_leaf_g2 = authority
        .issue_leaf(&wrong_svid, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    write_svid_pems_atomic(
        &cert_path,
        &key_path,
        &bundle_path,
        &wrong_leaf_g2,
        &authority,
    );
    send_sighup(child_guard.0.as_ref().expect("registry child"));
    wait_stderr_occurrences(
        &stderr_file,
        "SIGHUP SVID PEM reload failed",
        2,
        Duration::from_secs(5),
    );
    assert!(
        child_guard
            .0
            .as_mut()
            .expect("child")
            .try_wait()
            .expect("try_wait")
            .is_none(),
        "registry must stay alive after wrong-SPIFFE-ID SIGHUP"
    );
    assert_eq!(
        g2_client.request("GET", "/healthz", &[]).unwrap().status,
        200
    );
    assert_eq!(
        g2_client.request("POST", "/v1/gc/run", &[]).unwrap().status,
        200
    );
}
