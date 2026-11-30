#![forbid(unsafe_code)]

//! End-to-end TLS 1.3 mTLS X.509-SVID integration tests for `rvisor-worker-pager` (`RVPM`).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use rustls_pki_types::ServerName;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config,
    build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::JobId;
use rvisor_ring::MemfdRegion;
use rvisor_worker_pager::peer::{
    DirtyExtentRange, PeerRegistry, PeerStreamClient, PeerStreamConfig, PeerStreamServer,
    PeerTransferToken,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west-2";
const TIMEOUT: Duration = Duration::from_secs(5);

fn ephemeral_loopback() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
}

fn server_name() -> ServerName<'static> {
    ServerName::try_from("pager.rvisor.internal").expect("valid server name")
}

fn new_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn fill_pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(seed as usize)) & 0xFF) as u8)
        .collect()
}

fn register_memfd_pattern(
    registry: &PeerRegistry,
    tenant_id: u64,
    key: &str,
    token: PeerTransferToken,
    data: &[u8],
) {
    let memfd = MemfdRegion::create("peer-src-mtls", data.len()).expect("create source memfd");
    memfd.write_at(0, data).expect("write source memfd");
    let fd = memfd.try_clone_fd().expect("clone source memfd");
    registry
        .serve_remote(
            JobId::new(1, 100),
            tenant_id,
            key.to_owned(),
            token,
            fd,
            data.len() as u64,
        )
        .expect("serve_remote");
}

#[test]
fn peer_stream_mtls_pull_and_release_roundtrip() {
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let src_worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-src"))
        .expect("src worker SVID");
    let dst_worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-dst"))
        .expect("dst worker SVID");

    let src_leaf = authority
        .issue_leaf(&src_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("src leaf");
    let dst_leaf = authority
        .issue_leaf(&dst_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("dst leaf");

    let src_store = Arc::new(RotatingSvidStore::new(&src_leaf).expect("src store"));
    let dst_store = Arc::new(RotatingSvidStore::new(&dst_leaf).expect("dst store"));

    let worker_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]);
    let server_tls =
        build_mtls_server_config(src_store, trust_bundle.clone(), worker_policy.clone())
            .expect("server tls");
    let client_tls =
        build_mtls_client_config(dst_store, trust_bundle, worker_policy).expect("client tls");

    // Multi-chunk (> 256 KiB) payload: 700 KiB total.
    let total_len = 700 * 1024;
    let payload = fill_pattern(total_len, 0x5A);
    let token = PeerTransferToken::new([0x42; 32]);
    let registry = Arc::new(PeerRegistry::new());
    register_memfd_pattern(&registry, 9, "xfer-mtls-multi", token, &payload);

    let server = PeerStreamServer::bind_with_config(
        ephemeral_loopback(),
        Arc::clone(&registry),
        PeerStreamConfig {
            io_timeout: TIMEOUT,
            ..PeerStreamConfig::default()
        }
        .with_tls_config(server_tls),
    )
    .expect("bind mTLS PeerStreamServer");

    let client = PeerStreamClient::new(server.local_addr())
        .with_timeout(TIMEOUT)
        .with_tls_config(server_name(), client_tls);

    // Pull two ranges: one > 256 KiB (400 KiB) and one tail extent (128 KiB).
    let ranges = [
        DirtyExtentRange::new(0, 0, 400 * 1024),
        DirtyExtentRange::new(500 * 1024, 500 * 1024, 128 * 1024),
    ];
    let dst = MemfdRegion::create("peer-dst-mtls", total_len).expect("create dst memfd");
    let stats = client
        .pull_ranges_into_memfd(9, "xfer-mtls-multi", &token, &ranges, &dst)
        .expect("mTLS pull_ranges_into_memfd");
    assert_eq!(stats.ranges_transferred, 2);
    assert_eq!(stats.bytes_transferred, (400 + 128) * 1024);

    let mut got_first = vec![0u8; 400 * 1024];
    dst.read_at_private_into(0, &mut got_first)
        .expect("read first range");
    assert_eq!(got_first, payload[..400 * 1024]);

    let mut got_second = vec![0u8; 128 * 1024];
    dst.read_at_private_into(500 * 1024, &mut got_second)
        .expect("read second range");
    assert_eq!(got_second, payload[500 * 1024..628 * 1024]);

    // Release transfer over mTLS and verify it is removed from registry.
    client
        .release(9, "xfer-mtls-multi", &token)
        .expect("mTLS release");
    assert!(registry.is_empty());

    drop(server);
}

#[test]
fn peer_stream_mtls_rejects_unauthorized_peer_untrusted_ca_and_plaintext() {
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let src_worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-src"))
        .expect("src worker SVID");
    let dst_worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-dst"))
        .expect("dst worker SVID");
    let edge_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-1")).expect("edge SVID");

    let src_leaf = authority
        .issue_leaf(&src_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("src leaf");
    let dst_leaf = authority
        .issue_leaf(&dst_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("dst leaf");
    let edge_leaf = authority
        .issue_leaf(&edge_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("edge leaf");

    let src_store = Arc::new(RotatingSvidStore::new(&src_leaf).expect("src store"));
    let dst_store = Arc::new(RotatingSvidStore::new(&dst_leaf).expect("dst store"));
    let edge_store = Arc::new(RotatingSvidStore::new(&edge_leaf).expect("edge store"));

    let worker_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]);
    let server_tls =
        build_mtls_server_config(src_store, trust_bundle.clone(), worker_policy.clone())
            .expect("server tls");
    let ok_client_tls =
        build_mtls_client_config(dst_store, trust_bundle.clone(), worker_policy.clone())
            .expect("ok client tls");
    let edge_client_tls =
        build_mtls_client_config(edge_store, trust_bundle.clone(), worker_policy.clone())
            .expect("edge client tls");

    // Client signed by a separate untrusted CA.
    let rogue_authority = new_authority(now);
    let rogue_leaf = rogue_authority
        .issue_leaf(&dst_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("rogue leaf");
    let rogue_store = Arc::new(RotatingSvidStore::new(&rogue_leaf).expect("rogue store"));
    let rogue_client_tls = build_mtls_client_config(rogue_store, trust_bundle, worker_policy)
        .expect("rogue client tls");

    let payload = fill_pattern(64 * 1024, 0x33);
    let token = PeerTransferToken::new([0x77; 32]);
    let registry = Arc::new(PeerRegistry::new());
    register_memfd_pattern(&registry, 11, "xfer-reject", token, &payload);

    let server = PeerStreamServer::bind_with_config(
        ephemeral_loopback(),
        Arc::clone(&registry),
        PeerStreamConfig {
            io_timeout: TIMEOUT,
            ..PeerStreamConfig::default()
        }
        .with_tls_config(server_tls),
    )
    .expect("bind mTLS PeerStreamServer");

    let ranges = [DirtyExtentRange::same_offset(0, payload.len() as u64)];
    let dst = MemfdRegion::create("peer-dst-reject", payload.len()).expect("dst memfd");

    // (a) Unauthorized SvidRole (Edge) must fail.
    let edge_client = PeerStreamClient::new(server.local_addr())
        .with_timeout(TIMEOUT)
        .with_tls_config(server_name(), edge_client_tls);
    assert!(
        edge_client
            .pull_ranges_into_memfd(11, "xfer-reject", &token, &ranges, &dst)
            .is_err(),
        "unauthorized Edge SVID must be rejected"
    );

    // (b) Untrusted CA client must fail.
    let rogue_client = PeerStreamClient::new(server.local_addr())
        .with_timeout(TIMEOUT)
        .with_tls_config(server_name(), rogue_client_tls);
    assert!(
        rogue_client
            .pull_ranges_into_memfd(11, "xfer-reject", &token, &ranges, &dst)
            .is_err(),
        "untrusted CA client must be rejected"
    );

    // (c) Plaintext PeerStreamClient against mTLS server must fail cleanly without wedging.
    let plain_client = PeerStreamClient::new(server.local_addr()).with_timeout(TIMEOUT);
    assert!(
        plain_client
            .pull_ranges_into_memfd(11, "xfer-reject", &token, &ranges, &dst)
            .is_err(),
        "plaintext client against mTLS server must fail"
    );

    // Subsequent authorized mTLS pull must still succeed cleanly.
    let ok_client = PeerStreamClient::new(server.local_addr())
        .with_timeout(TIMEOUT)
        .with_tls_config(server_name(), ok_client_tls);
    let stats = ok_client
        .pull_ranges_into_memfd(11, "xfer-reject", &token, &ranges, &dst)
        .expect("authorized pull after rejections");
    assert_eq!(stats.bytes_transferred, payload.len() as u64);

    let mut got = vec![0u8; payload.len()];
    dst.read_at_private_into(0, &mut got).expect("read dst");
    assert_eq!(got, payload);

    drop(server);
}

#[test]
fn peer_stream_mtls_zero_downtime_leaf_and_ca_rotation() {
    let now = now_unix_secs();
    let mut authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let src_worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-src"))
        .expect("src worker SVID");
    let dst_worker_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-dst"))
        .expect("dst worker SVID");

    let src_leaf_1 = authority
        .issue_leaf(&src_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("src leaf 1");
    let dst_leaf_1 = authority
        .issue_leaf(&dst_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("dst leaf 1");

    let src_store = Arc::new(RotatingSvidStore::new(&src_leaf_1).expect("src store"));
    let dst_store = Arc::new(RotatingSvidStore::new(&dst_leaf_1).expect("dst store"));
    let stale_old_ca_store =
        Arc::new(RotatingSvidStore::new(&dst_leaf_1).expect("stale client store"));

    let worker_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]);
    let server_tls = build_mtls_server_config(
        Arc::clone(&src_store),
        trust_bundle.clone(),
        worker_policy.clone(),
    )
    .expect("server tls");
    let client_tls = build_mtls_client_config(
        Arc::clone(&dst_store),
        trust_bundle.clone(),
        worker_policy.clone(),
    )
    .expect("client tls");
    let stale_client_tls =
        build_mtls_client_config(stale_old_ca_store, trust_bundle, worker_policy)
            .expect("stale client tls");

    let payload = fill_pattern(300 * 1024, 0x9E);
    let token = PeerTransferToken::new([0xA5; 32]);
    let registry = Arc::new(PeerRegistry::new());
    register_memfd_pattern(&registry, 21, "xfer-rot", token, &payload);

    let server = PeerStreamServer::bind_with_config(
        ephemeral_loopback(),
        Arc::clone(&registry),
        PeerStreamConfig {
            io_timeout: TIMEOUT,
            ..PeerStreamConfig::default()
        }
        .with_tls_config(server_tls),
    )
    .expect("bind mTLS PeerStreamServer");

    let client = PeerStreamClient::new(server.local_addr())
        .with_timeout(TIMEOUT)
        .with_tls_config(server_name(), client_tls);
    let stale_client = PeerStreamClient::new(server.local_addr())
        .with_timeout(TIMEOUT)
        .with_tls_config(server_name(), stale_client_tls);

    let ranges = [DirtyExtentRange::same_offset(0, payload.len() as u64)];
    let dst = MemfdRegion::create("peer-dst-rot", payload.len()).expect("dst memfd");

    // 1. Initial transfer before rotation.
    client
        .pull_ranges_into_memfd(21, "xfer-rot", &token, &ranges, &dst)
        .expect("initial mTLS pull");

    // 2. Loop-2 leaf rotation on live PeerStreamServer without restart.
    let src_leaf_2 = authority
        .issue_leaf(&src_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("src leaf 2");
    let dst_leaf_2 = authority
        .issue_leaf(&dst_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("dst leaf 2");
    src_store.update(&src_leaf_2).expect("rotate server leaf");
    dst_store.update(&dst_leaf_2).expect("rotate client leaf");

    client
        .pull_ranges_into_memfd(21, "xfer-rot", &token, &ranges, &dst)
        .expect("post-leaf-rotation mTLS pull");

    // 3. Loop-1 CA rotation: add new Root+Intermediate CA, issue new leaves, then retire old CA.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .expect("rotate root CA");
    let src_leaf_3 = authority
        .issue_leaf(&src_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("src leaf 3");
    let dst_leaf_3 = authority
        .issue_leaf(&dst_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("dst leaf 3");
    src_store
        .update(&src_leaf_3)
        .expect("update server leaf to new CA");
    dst_store
        .update(&dst_leaf_3)
        .expect("update client leaf to new CA");

    // During overlap window, both new-CA and old-CA clients succeed.
    client
        .pull_ranges_into_memfd(21, "xfer-rot", &token, &ranges, &dst)
        .expect("overlap new-CA pull");
    stale_client
        .pull_ranges_into_memfd(21, "xfer-rot", &token, &ranges, &dst)
        .expect("overlap old-CA pull");

    // Cut over by retiring old Root CA without restarting PeerStreamServer.
    authority.retire_previous_root();

    // New-CA client continues to succeed and matches exact bytes.
    let stats = client
        .pull_ranges_into_memfd(21, "xfer-rot", &token, &ranges, &dst)
        .expect("post-retire new-CA pull");
    assert_eq!(stats.bytes_transferred, payload.len() as u64);
    let mut got = vec![0u8; payload.len()];
    dst.read_at_private_into(0, &mut got).expect("read dst");
    assert_eq!(got, payload);

    // Cut-over old-CA client must now be rejected.
    assert!(
        stale_client
            .pull_ranges_into_memfd(21, "xfer-rot", &token, &ranges, &dst)
            .is_err(),
        "old-CA client must be rejected after retiring old CA"
    );

    client.release(21, "xfer-rot", &token).expect("release");
    assert!(registry.is_empty());

    drop(server);
}
