#![forbid(unsafe_code)]

//! M8 (U5/U6) integration tests for:
//! 1. Protocol version `N` / `N-1` negotiation across `RVPG` (pager IPC) and `RVPM` (peer stream).
//! 2. Pager live-restart + worker side-by-side (`AF_UNIX` / `SCM_RIGHTS`) pin continuity.
//! 3. `WardenBuildFetcher` end-to-end over `PagerClientBlobStore` with key rotation,
//!    anti-downgrade guard, tamper rejection, and atomic executable install.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rvisor_blob::split::{
    WardenBuildMetadata, WardenBuildSigner, WardenBuildTrustStore, package_signed_warden_build,
};
use rvisor_blob::{BlobStore, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_protocol::{JobId, PlacementEpoch, TenantId};
use rvisor_ring::{MemfdRegion, RingPair, recv_all_fds, send_all_fds};
use rvisor_worker_pager::peer::{
    DirtyExtentRange, PEER_STREAM_MAGIC, PEER_STREAM_VERSION, PeerRegistry, PeerStreamClient,
    PeerStreamServer, PeerTransferToken,
};
use rvisor_worker_pager::{
    BuildFetchPolicy, ErrorCode, MIN_PAGER_PROTO_VERSION, PAGER_PROTO_VERSION, PagerAdminClient,
    PagerBlobStore, PagerClient, PagerClientBlobStore, PagerConfig, PagerDaemon, PagerError,
    PagerRequest, PagerResponse, WardenBuildFetcher, decode_request, decode_response,
    default_pager_ring_config, encode_request, format_blob_filename, negotiate_version,
    negotiate_version_range,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvpg-m8-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_all_from_file(file: &File, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, 0).expect("read_exact_at");
    buf
}

// =============================================================================
// 1. RVPG Protocol Version N / N-1 Negotiation & Live Daemon Compatibility
// =============================================================================

#[test]
fn rvpg_protocol_version_negotiation_and_live_daemon_rejection() {
    // Document current version window (N=2, N-1=1) and verify negotiation helpers.
    assert_eq!(MIN_PAGER_PROTO_VERSION, 1);
    assert_eq!(PAGER_PROTO_VERSION, 2);
    assert_eq!(negotiate_version(1, 1).unwrap(), 1);
    assert_eq!(negotiate_version(1, 2).unwrap(), 2);
    assert_eq!(negotiate_version(2, 3).unwrap(), 2);
    assert_eq!(negotiate_version_range(1, 2, 1, 1).unwrap(), 1);
    assert_eq!(negotiate_version_range(1, 2, 1, 2).unwrap(), 2);

    assert!(matches!(
        negotiate_version(0, 0),
        Err(PagerError::UnsupportedVersion {
            found: 0,
            min: 1,
            max: 2
        })
    ));
    assert!(matches!(
        negotiate_version(PAGER_PROTO_VERSION + 1, PAGER_PROTO_VERSION + 2),
        Err(PagerError::UnsupportedVersion { .. })
    ));
    assert!(matches!(
        negotiate_version(2, 1),
        Err(PagerError::InvalidRequest(_))
    ));

    // Frame codec rejects version 0, version N+1, and trailing bytes.
    let job = JobId::new(8, 1);
    let mut valid_hello = encode_request(
        PAGER_PROTO_VERSION,
        1,
        &PagerRequest::Hello {
            min_version: MIN_PAGER_PROTO_VERSION,
            max_version: PAGER_PROTO_VERSION,
            job_id: job,
        },
    )
    .expect("encode valid hello");

    let mut v0_frame = valid_hello.clone();
    v0_frame[4..6].copy_from_slice(&0u16.to_le_bytes());
    assert!(matches!(
        decode_request(&v0_frame),
        Err(PagerError::UnsupportedVersion { found: 0, .. })
    ));

    let mut v_future_frame = valid_hello.clone();
    v_future_frame[4..6].copy_from_slice(&(PAGER_PROTO_VERSION + 1).to_le_bytes());
    assert!(matches!(
        decode_request(&v_future_frame),
        Err(PagerError::UnsupportedVersion { found, .. }) if found == PAGER_PROTO_VERSION + 1
    ));

    valid_hello.push(0xAA);
    assert!(matches!(
        decode_request(&valid_hello),
        Err(PagerError::Protocol(_))
    ));

    // Live PagerDaemon test: unsupported future (N+1) and ancient (0) handshakes are cleanly
    // rejected while keeping the daemon healthy for subsequent valid N clients.
    let tmp = TempDir::new("rvpg-compat");
    let backing = Arc::new(LocalDirStore::open(tmp.0.join("store")).expect("open store"));
    let (blob_id, _) = backing.put_data(&vec![0x5Au8; 4096]).expect("put data");
    let store: Arc<dyn PagerBlobStore> = backing;

    let mut cfg = PagerConfig::new(tmp.0.join("cache"));
    cfg.fetch_unit_bytes = 64 * 1024;
    let daemon = PagerDaemon::new(cfg, store).expect("new daemon");
    let sock = tmp.0.join("pager.sock");
    let admin_sock = tmp.0.join("admin.sock");
    daemon.bind_unix(&sock).expect("bind unix");
    daemon.bind_admin_unix(&admin_sock).expect("bind admin");

    let mut admin = PagerAdminClient::connect(&admin_sock).expect("connect admin");
    admin
        .register_sandbox(job, 1, PlacementEpoch(1), &[])
        .expect("register job");

    for (min_v, max_v) in [
        (0u16, 0u16),
        (PAGER_PROTO_VERSION + 1, PAGER_PROTO_VERSION + 2),
    ] {
        let stream = UnixStream::connect(&sock).expect("connect raw unix");
        let mut ep =
            RingPair::send_to_peer(&stream, default_pager_ring_config()).expect("ring pair");
        let frame = encode_request(
            PAGER_PROTO_VERSION,
            7,
            &PagerRequest::Hello {
                min_version: min_v,
                max_version: max_v,
                job_id: job,
            },
        )
        .expect("encode hello");
        ep.send_blocking(&frame, Some(Duration::from_secs(5)))
            .expect("send bad hello");

        let mut rx = Vec::new();
        ep.recv_blocking(&mut rx, Some(Duration::from_secs(5)))
            .expect("recv error reply");
        let decoded = decode_response(&rx).expect("decode error reply");
        assert_eq!(decoded.req_id, 7);
        assert!(
            matches!(
                decoded.response,
                PagerResponse::Error {
                    code: ErrorCode::UnsupportedVersion,
                    ..
                }
            ),
            "expected UnsupportedVersion for [{min_v}..={max_v}], got {:?}",
            decoded.response
        );
    }

    // Subsequent valid N=2 client connects and resolves cleanly.
    let mut client = PagerClient::connect_unix(job, &sock).expect("valid client connect");
    assert_eq!(client.negotiated_version(), PAGER_PROTO_VERSION);
    let resolved = client.resolve_blob(blob_id, 0, 4096).expect("resolve blob");
    assert_eq!(read_all_from_file(&resolved.file, 4096), vec![0x5Au8; 4096]);

    // N-1 (v1) client connects to the v2 daemon, negotiates v1, and resolves normally.
    let v1_stream = UnixStream::connect(&sock).expect("connect v1 unix");
    let mut v1_ep =
        RingPair::send_to_peer(&v1_stream, default_pager_ring_config()).expect("v1 ring pair");
    let v1_hello = encode_request(
        1,
        1,
        &PagerRequest::Hello {
            min_version: 1,
            max_version: 1,
            job_id: job,
        },
    )
    .expect("encode v1 hello");
    v1_ep
        .send_blocking(&v1_hello, Some(Duration::from_secs(5)))
        .expect("send v1 hello");
    let mut rx = Vec::new();
    v1_ep
        .recv_blocking(&mut rx, Some(Duration::from_secs(5)))
        .expect("recv v1 hello ack");
    let ack = decode_response(&rx).expect("decode v1 hello ack");
    assert_eq!(ack.version, 1);
    assert_eq!(
        ack.response,
        PagerResponse::HelloAck {
            negotiated_version: 1
        }
    );
    let v1_resolve = encode_request(
        1,
        2,
        &PagerRequest::ResolveBlob {
            blob_id,
            offset: 0,
            len: 4096,
        },
    )
    .expect("encode v1 resolve");
    v1_ep
        .send_blocking(&v1_resolve, Some(Duration::from_secs(5)))
        .expect("send v1 resolve");
    rx.clear();
    v1_ep
        .recv_blocking(&mut rx, Some(Duration::from_secs(5)))
        .expect("recv v1 resolve");
    let res = decode_response(&rx).expect("decode v1 resolve");
    assert_eq!(res.version, 1);
    assert!(matches!(res.response, PagerResponse::Resolved { .. }));
    let (_tag, fds) = v1_ep.recv_all_fds(8, 1).expect("recv v1 resolve fd");
    assert_eq!(fds.len(), 1);
}

// =============================================================================
// 2. RVPM Protocol Version N / N-1 Negotiation & Live PeerStreamServer Test
// =============================================================================

#[test]
fn rvpm_protocol_version_compat_and_server_resilience() {
    assert_eq!(PEER_STREAM_VERSION, 1);

    let tenant: TenantId = 77;
    let job = JobId::new(8, 2);
    let key = "m8-rvpm-compat";
    let token = PeerTransferToken::new([0x3Cu8; 32]);
    let page = vec![0xA5u8; 4096];

    let src = MemfdRegion::create("rvpm-src", 4096).expect("src memfd");
    src.write_at(0, &page).expect("write src");

    let registry = Arc::new(PeerRegistry::new());
    registry
        .serve_remote(
            job,
            tenant,
            key.to_owned(),
            token,
            src.try_clone_fd().expect("clone src fd"),
            4096,
        )
        .expect("serve_remote");

    let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let server = PeerStreamServer::bind(addr, Arc::clone(&registry)).expect("bind peer server");
    let server_addr = server.local_addr();

    // Send raw RVPM headers with version 0, version N+1, and unsupported flags -> clean error.
    for (version, flags, expected_code) in [
        (0u16, 0u16, ErrorCode::UnsupportedVersion),
        (PEER_STREAM_VERSION + 1, 0u16, ErrorCode::UnsupportedVersion),
        (PEER_STREAM_VERSION, 0x0001u16, ErrorCode::InvalidRequest),
    ] {
        let mut s = TcpStream::connect(server_addr).expect("connect raw tcp");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut hdr = Vec::with_capacity(10);
        hdr.extend_from_slice(&PEER_STREAM_MAGIC);
        hdr.extend_from_slice(&version.to_le_bytes());
        hdr.extend_from_slice(&1u16.to_le_bytes()); // OP_PULL_RANGES
        hdr.extend_from_slice(&flags.to_le_bytes());
        s.write_all(&hdr).expect("write raw header");

        let mut resp_hdr = [0u8; 8];
        s.read_exact(&mut resp_hdr).expect("read error header");
        assert_eq!(&resp_hdr[0..4], &PEER_STREAM_MAGIC);
        let resp_ver = u16::from_le_bytes([resp_hdr[4], resp_hdr[5]]);
        assert_eq!(resp_ver, PEER_STREAM_VERSION);
        let status = u16::from_le_bytes([resp_hdr[6], resp_hdr[7]]);
        assert_eq!(
            status, expected_code as u16,
            "unexpected status for version={version} flags={flags:#x}"
        );
    }

    // Subsequent valid N=1 PeerStreamClient pull succeeds cleanly.
    let dst = MemfdRegion::create("rvpm-dst", 4096).expect("dst memfd");
    let client = PeerStreamClient::new(server_addr);
    let stats = client
        .pull_ranges_into_memfd(
            tenant,
            key,
            &token,
            &[DirtyExtentRange::same_offset(0, 4096)],
            &dst,
        )
        .expect("valid rvpm pull");
    assert_eq!(stats.bytes_transferred, 4096);
    assert_eq!(dst.read_at_private(0, 4096).expect("read dst"), page);
}

// =============================================================================
// 3. Pager Live-Restart + Worker Side-by-Side (AF_UNIX / SCM_RIGHTS) Continuity
// =============================================================================

#[test]
fn pager_restart_and_scm_rights_pin_continuity_under_eviction_pressure() {
    const BLOB_LEN: usize = 64 * 1024;
    const UNIT: usize = 64 * 1024;
    // Tight budget: exactly 3 blobs (192 KiB). Job A pins 2 blobs (128 KiB), leaving only 1 slot
    // (64 KiB) for Job B's eviction pressure.
    const BUDGET: u64 = 3 * BLOB_LEN as u64;

    let tmp = TempDir::new("restart-scm-rights");
    let cache_dir = tmp.0.join("cache");
    let sock = tmp.0.join("pager.sock");
    let admin_sock = tmp.0.join("admin.sock");

    let backing = Arc::new(LocalDirStore::open(tmp.0.join("store")).expect("open store"));
    let data_a1 = vec![0x11u8; BLOB_LEN];
    let data_a2 = vec![0x22u8; BLOB_LEN];
    let data_a3 = vec![0x33u8; BLOB_LEN];
    let data_b1 = vec![0xB1u8; BLOB_LEN];
    let data_b2 = vec![0xB2u8; BLOB_LEN];
    let data_b3 = vec![0xB3u8; BLOB_LEN];

    let (blob_a1, _) = backing.put_data(&data_a1).unwrap();
    let (blob_a2, _) = backing.put_data(&data_a2).unwrap();
    let (blob_a3, _) = backing.put_data(&data_a3).unwrap();
    let (blob_b1, _) = backing.put_data(&data_b1).unwrap();
    let (blob_b2, _) = backing.put_data(&data_b2).unwrap();
    let (blob_b3, _) = backing.put_data(&data_b3).unwrap();

    let job_a = JobId::new(8, 100);
    let job_b = JobId::new(8, 200);

    let make_daemon = || {
        let mut cfg = PagerConfig::new(&cache_dir);
        cfg.max_cache_bytes = BUDGET;
        cfg.max_job_bytes = Some(u64::MAX);
        cfg.fetch_unit_bytes = UNIT;
        cfg.boot_id_override = Some("m8-continuity-boot-1".to_owned());
        let daemon = PagerDaemon::new(cfg, Arc::clone(&backing) as Arc<dyn PagerBlobStore>)
            .expect("start pager daemon");
        daemon.bind_unix(&sock).expect("bind unix");
        daemon.bind_admin_unix(&admin_sock).expect("bind admin");
        daemon
    };

    // --- Phase 1: Start PagerDaemon #1, register Job A, resolve and pin working set ---
    let daemon1 = make_daemon();
    let mut admin1 = PagerAdminClient::connect(&admin_sock).expect("connect admin #1");
    admin1
        .register_sandbox(job_a, 1, PlacementEpoch(1), &[])
        .expect("register job A on daemon #1");

    let mut client_a = PagerClient::connect_unix(job_a, &sock).expect("connect job A #1");
    let res_a1 = client_a.resolve_blob(blob_a1, 0, BLOB_LEN as u64).unwrap();
    let res_a2 = client_a.resolve_blob(blob_a2, 0, BLOB_LEN as u64).unwrap();
    let orig_ino_a1 = res_a1.file.metadata().unwrap().ino();
    let orig_ino_a2 = res_a2.file.metadata().unwrap().ino();
    assert_eq!(read_all_from_file(&res_a1.file, BLOB_LEN), data_a1);
    assert_eq!(read_all_from_file(&res_a2.file, BLOB_LEN), data_a2);

    // --- Phase 2: Worker side-by-side upgrade transfers mapped blob FDs via SCM_RIGHTS ---
    let (old_worker_sock, new_worker_sock) = UnixStream::pair().expect("unix socketpair");
    let tag = b"job-a-fds";
    send_all_fds(
        &old_worker_sock,
        tag,
        &[res_a1.file.as_fd(), res_a2.file.as_fd()],
    )
    .expect("send_all_fds over AF_UNIX");
    let (recv_tag, transferred_fds) = recv_all_fds(&new_worker_sock, 64, 2).expect("recv_all_fds");
    assert_eq!(recv_tag.as_slice(), tag);
    assert_eq!(transferred_fds.len(), 2);

    // Drop old worker's File handles so only the new worker holds the transferred FDs.
    drop(res_a1);
    drop(res_a2);
    let mut transferred_iter = transferred_fds.into_iter();
    let new_worker_a1 = File::from(transferred_iter.next().unwrap());
    let new_worker_a2 = File::from(transferred_iter.next().unwrap());
    assert_eq!(new_worker_a1.metadata().unwrap().ino(), orig_ino_a1);
    assert_eq!(new_worker_a2.metadata().unwrap().ino(), orig_ino_a2);

    // --- Phase 3: Stop PagerDaemon #1 and verify transferred FDs stay readable during downtime ---
    drop(admin1);
    daemon1.shutdown();
    drop(daemon1);

    assert_eq!(read_all_from_file(&new_worker_a1, BLOB_LEN), data_a1);
    assert_eq!(read_all_from_file(&new_worker_a2, BLOB_LEN), data_a2);

    // --- Phase 4: Start PagerDaemon #2 on SAME cache_dir + sockets ---
    let daemon2 = make_daemon();

    // Transferred FDs remain readable with identical bytes after PagerDaemon #2 starts.
    assert_eq!(read_all_from_file(&new_worker_a1, BLOB_LEN), data_a1);
    assert_eq!(read_all_from_file(&new_worker_a2, BLOB_LEN), data_a2);

    let mut admin2 = PagerAdminClient::connect(&admin_sock).expect("connect admin #2");
    admin2
        .register_sandbox(job_a, 1, PlacementEpoch(2), &[])
        .expect("re-register job A on daemon #2");
    admin2
        .register_sandbox(job_b, 2, PlacementEpoch(1), &[])
        .expect("register job B on daemon #2");

    // Reconnect Job A and redeclare its pins on PagerDaemon #2.
    client_a
        .reconnect_and_redeclare()
        .expect("reconnect_and_redeclare job A");
    assert!(client_a.held_pins().contains(&blob_a1));
    assert!(client_a.held_pins().contains(&blob_a2));

    // --- Phase 5: Push eviction pressure from Job B on PagerDaemon #2 ---
    let mut client_b = PagerClient::connect_unix(job_b, &sock).expect("connect job B #2");
    for (bid, expected) in [
        (blob_b1, &data_b1),
        (blob_b2, &data_b2),
        (blob_b3, &data_b3),
    ] {
        let r = client_b.resolve_blob(bid, 0, BLOB_LEN as u64).unwrap();
        assert_eq!(read_all_from_file(&r.file, BLOB_LEN), *expected);
        client_b.unpin_blob(bid).unwrap();
    }

    let stats = admin2.cache_stats().expect("stats after pressure");
    assert!(
        stats.evictions >= 2,
        "expected unpinned Job B blobs to evict under tight budget, got {stats:?}"
    );
    assert!(
        stats.accounted_bytes <= BUDGET,
        "accounted_bytes {} exceeded budget {BUDGET}",
        stats.accounted_bytes
    );

    // Verify Job A's re-declared pins survived eviction with exact same inode and nlink > 0!
    for (bid, held_file, expected_ino, expected_data) in [
        (blob_a1, &new_worker_a1, orig_ino_a1, &data_a1),
        (blob_a2, &new_worker_a2, orig_ino_a2, &data_a2),
    ] {
        let cache_path = cache_dir
            .join("blobs")
            .join(format_blob_filename(&bid).unwrap());
        let path_meta = fs::metadata(&cache_path).expect("pinned blob file must still exist");
        let fd_meta = held_file.metadata().unwrap();
        assert!(fd_meta.nlink() > 0, "pinned blob was unlinked");
        assert_eq!(path_meta.ino(), expected_ino, "pinned blob inode changed");
        assert_eq!(read_all_from_file(held_file, BLOB_LEN), *expected_data);
    }

    // Verify new faults for Job A resolve cleanly with zero interruption!
    let res_a3 = client_a.resolve_blob(blob_a3, 0, BLOB_LEN as u64).unwrap();
    assert_eq!(read_all_from_file(&res_a3.file, BLOB_LEN), data_a3);

    daemon2.shutdown();
}

// =============================================================================
// 4. WardenBuildFetcher End-to-End over PagerClientBlobStore
// =============================================================================

#[test]
fn warden_build_fetcher_over_pager_client_blob_store_key_rotation_and_atomic_install() {
    let tmp = TempDir::new("build-fetch-e2e");
    let backing = Arc::new(LocalDirStore::open(tmp.0.join("store")).expect("open store"));

    let signer_v1 = WardenBuildSigner::generate("key-v1").unwrap();
    let signer_v2 = WardenBuildSigner::generate("key-v2").unwrap();
    let rogue_signer = WardenBuildSigner::generate("rogue").unwrap();

    // Multi-chunk signed binaries (200 KiB across 4 x 64 KiB chunks).
    let bin_v1: Vec<u8> = (0..200 * 1024)
        .map(|i| ((i * 7 + 1) & 0xff) as u8)
        .collect();
    let bin_v2: Vec<u8> = (0..200 * 1024)
        .map(|i| ((i * 13 + 2) & 0xff) as u8)
        .collect();
    let bin_v3_revoked: Vec<u8> = (0..16 * 1024)
        .map(|i| ((i * 19 + 3) & 0xff) as u8)
        .collect();

    let (v1_id, _) = package_signed_warden_build(
        backing.as_ref(),
        &bin_v1,
        WardenBuildMetadata {
            build_version: "v1".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 1,
        },
        64 * 1024,
        &signer_v1,
    )
    .unwrap();

    let (v2_id, mut tampered_v2_manifest) = package_signed_warden_build(
        backing.as_ref(),
        &bin_v2,
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        64 * 1024,
        &signer_v2,
    )
    .unwrap();

    let (v3_revoked_id, _) = package_signed_warden_build(
        backing.as_ref(),
        &bin_v3_revoked,
        WardenBuildMetadata {
            build_version: "v3".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 2,
            max_schema_epoch: 3,
        },
        64 * 1024,
        &signer_v1,
    )
    .unwrap();

    let (rogue_id, _) = package_signed_warden_build(
        backing.as_ref(),
        b"rogue-warden-payload",
        WardenBuildMetadata {
            build_version: "v2".into(),
            target_arch: "x86_64".into(),
            min_schema_epoch: 1,
            max_schema_epoch: 2,
        },
        64 * 1024,
        &rogue_signer,
    )
    .unwrap();

    // Tampered manifest (signature invalidated).
    tampered_v2_manifest.binary_sha256[0] ^= 0x01;
    let tampered_refs: Vec<_> = tampered_v2_manifest
        .chunks
        .iter()
        .map(|s| s.blob_id)
        .collect();
    let (tampered_id, _) = backing
        .put_index(&IndexEnvelope::new(
            IndexKind::BuildIndex,
            tampered_refs,
            tampered_v2_manifest.encode().unwrap(),
        ))
        .unwrap();

    // Start real PagerDaemon + PagerClientBlobStore.
    let mut cfg = PagerConfig::new(tmp.0.join("cache"));
    cfg.fetch_unit_bytes = 64 * 1024;
    let daemon = PagerDaemon::new(cfg, Arc::clone(&backing) as Arc<dyn PagerBlobStore>)
        .expect("start daemon");
    let sock = tmp.0.join("pager.sock");
    let admin_sock = tmp.0.join("admin.sock");
    daemon.bind_unix(&sock).unwrap();
    daemon.bind_admin_unix(&admin_sock).unwrap();

    let job = JobId::new(8, 300);
    let mut admin = PagerAdminClient::connect(&admin_sock).unwrap();
    admin
        .register_sandbox(job, 1, PlacementEpoch(1), &[])
        .unwrap();

    let client = PagerClient::connect_unix(job, &sock).unwrap();
    let pager_store = PagerClientBlobStore::new(client);

    // Initial trust store trusts key-v1 only.
    let mut trust = WardenBuildTrustStore::new();
    trust
        .add_key(signer_v1.key_id(), signer_v1.public_key())
        .unwrap();
    let fetcher = WardenBuildFetcher::new(pager_store, Arc::new(trust.clone()));

    let install_dir = tmp.0.join("bin");
    let dest_path = install_dir.join("rvisor-warden");

    // 1. Install signed v1 atomically.
    let m1 = fetcher
        .install_verified_binary(
            v1_id,
            &dest_path,
            &BuildFetchPolicy::new().with_expected_arch("x86_64"),
        )
        .expect("install v1");
    assert_eq!(m1.build_version, "v1");
    assert_eq!(fs::read(&dest_path).unwrap(), bin_v1);
    assert_eq!(
        fs::metadata(&dest_path).unwrap().permissions().mode() & 0o777,
        0o755
    );

    // 2. Rotate key: add key-v2, revoke key-v1.
    trust
        .add_key(signer_v2.key_id(), signer_v2.public_key())
        .unwrap();
    assert!(trust.revoke_key("key-v1"));
    fetcher.rotate_trust_store(Arc::new(trust.clone()));

    // 3. Upgrade v1 -> v2 signed by key-v2.
    let m2 = fetcher
        .install_verified_binary(
            v2_id,
            &dest_path,
            &BuildFetchPolicy::new()
                .with_current_version("v1")
                .with_expected_arch("x86_64"),
        )
        .expect("upgrade to v2");
    assert_eq!(m2.build_version, "v2");
    assert_eq!(fs::read(&dest_path).unwrap(), bin_v2);

    // 4. Reject tampered manifest, rogue key, revoked key-v1, wrong arch, and downgrade.
    assert!(
        fetcher
            .install_verified_binary(tampered_id, &dest_path, &BuildFetchPolicy::new())
            .is_err()
    );
    assert!(
        fetcher
            .install_verified_binary(rogue_id, &dest_path, &BuildFetchPolicy::new())
            .is_err()
    );
    assert!(
        fetcher
            .install_verified_binary(v3_revoked_id, &dest_path, &BuildFetchPolicy::new())
            .is_err()
    );
    assert!(
        fetcher
            .install_verified_binary(
                v2_id,
                &dest_path,
                &BuildFetchPolicy::new().with_expected_arch("aarch64"),
            )
            .is_err()
    );

    // Re-trust key-v1 temporarily to verify the monotonic downgrade guard independently of revocation.
    trust
        .add_key(signer_v1.key_id(), signer_v1.public_key())
        .unwrap();
    fetcher.rotate_trust_store(Arc::new(trust));

    let downgrade_err = fetcher
        .install_verified_binary(
            v1_id,
            &dest_path,
            &BuildFetchPolicy::new().with_current_version("v2"),
        )
        .expect_err("downgrade without allow_rollback must fail");
    assert!(
        matches!(downgrade_err, PagerError::VerificationFailed(_)),
        "expected VerificationFailed on downgrade, got {downgrade_err:?}"
    );
    // Installed binary must remain untouched (still v2) with zero leftover temp files!
    assert_eq!(fs::read(&dest_path).unwrap(), bin_v2);
    let entries: Vec<_> = fs::read_dir(&install_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["rvisor-warden".to_owned()]);

    // Explicit rollback flag allows reverting to v1 when signed by a trusted key.
    let m_rb = fetcher
        .install_verified_binary(
            v1_id,
            &dest_path,
            &BuildFetchPolicy::new()
                .with_current_version("v2")
                .with_allow_rollback(true),
        )
        .expect("explicit rollback to v1");
    assert_eq!(m_rb.build_version, "v1");
    assert_eq!(fs::read(&dest_path).unwrap(), bin_v1);

    daemon.shutdown();
}
