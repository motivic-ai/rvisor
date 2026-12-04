#![forbid(unsafe_code)]

//! End-to-end mTLS 1.3 (`rvisor-infra-svid`) integration tests for `rvisor-infra-data`:
//! - Full `RVDT` RPC coverage + pipelined bursts + graceful shutdown drain over mTLS 1.3.
//! - Plaintext client rejection without wedging or leaking connection slots.
//! - `PeerPolicy` role/region authorization, foreign CA rejection, and expired leaf rejection.
//! - Zero-downtime two-loop key rotation (Loop 2 leaf, Loop 1 intermediate CA, Loop 1 root CA).
//! - Cross-region mTLS 1.3 CRDT delta sync (`regional`) and home-region forwarding (`global`).

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls::{ClientConfig, ServerConfig};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::proto::{BinReader, BinWriter, Opcode};
use rvisor_infra_data::{
    BoundAddress, Consistency, CreateOrOpenReq, DEFAULT_DATA_SVID_SHARD, DataClient, DataError,
    DataServer, DataService, DataServiceConfig, LocalWalDataLog, LockMode, ObjectKind, StatusCode,
    SystemClock,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, PeerPolicy,
    RotatingSvidStore, SvidClientCertVerifier, SvidId, SvidRole, SvidRoleKind,
    SvidServerCertVerifier, TwoLoopAuthority, build_mtls_client_config,
    build_mtls_client_config_with_verifier, build_mtls_server_config,
    build_mtls_server_config_with_verifier, now_unix_secs,
};

const TRUST_DOMAIN: &str = "rvisor.test";

fn in_memory_service() -> Arc<DataService> {
    Arc::new(DataService::in_memory())
}

fn in_memory_service_with_config(cfg: DataServiceConfig) -> Arc<DataService> {
    Arc::new(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open in-memory DataService"),
    )
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(sa) => *sa,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

fn new_authority() -> TwoLoopAuthority {
    let now = now_unix_secs();
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_resolver(authority: &TwoLoopAuthority, role: &SvidRole) -> Arc<RotatingSvidStore> {
    let now = now_unix_secs();
    let svid_id = SvidId::from_role(authority.trust_domain(), role).expect("valid SvidId");
    let leaf = authority
        .issue_leaf(&svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID");
    Arc::new(RotatingSvidStore::new(&leaf).expect("RotatingSvidStore::new"))
}

fn make_server_cfg(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
    policy: PeerPolicy,
) -> (Arc<RotatingSvidStore>, Arc<ServerConfig>) {
    let resolver = issue_resolver(authority, role);
    let cfg = build_mtls_server_config(
        Arc::clone(&resolver),
        authority.trust_bundle_store(),
        policy,
    )
    .expect("build_mtls_server_config");
    (resolver, cfg)
}

fn make_client_cfg(
    authority: &TwoLoopAuthority,
    role: &SvidRole,
    policy: PeerPolicy,
) -> (Arc<RotatingSvidStore>, Arc<ClientConfig>) {
    let resolver = issue_resolver(authority, role);
    let cfg = build_mtls_client_config(
        Arc::clone(&resolver),
        authority.trust_bundle_store(),
        policy,
    )
    .expect("build_mtls_client_config");
    (resolver, cfg)
}

/// Helper for TLS 1.3 rejection tests: in TLS 1.3, server-side client-certificate rejection
/// arrives after the client's second flight, so either `connect_tcp_tls_default_name` fails
/// immediately or the first RPC (`hello`) observes the fatal TLS alert / EOF.
fn assert_mtls_rejected(addr: SocketAddr, client_cfg: Arc<ClientConfig>, label: &str) {
    match DataClient::connect_tcp_tls_default_name(addr, client_cfg) {
        Err(_) => {}
        Ok(mut client) => {
            let _ = client.set_timeouts(Some(Duration::from_secs(2)), Some(Duration::from_secs(2)));
            let res = client.hello("should-be-rejected");
            assert!(
                res.is_err(),
                "{label}: expected mTLS connection or first RPC to fail, got Ok({res:?})"
            );
        }
    }
}

#[test]
fn mtls_full_rpc_pipelining_and_graceful_shutdown_drain() {
    let authority = new_authority();
    let server_role = SvidRole::log("us-west", "data", "node-1");
    let client_role = SvidRole::worker("us-west", "worker-1");

    let (_srv_res, server_cfg) = make_server_cfg(
        &authority,
        &server_role,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Worker]),
    );
    let (_cli_res, client_cfg) = make_client_cfg(
        &authority,
        &client_role,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Log]),
    );

    let svc = in_memory_service();
    let server = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), server_cfg)
        .expect("bind_tcp_tls");
    let addr = tcp_addr(server.bound_addr());
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let server_thread = thread::spawn(move || server.serve_until(stop_bg));

    let mut client = DataClient::connect_tcp_tls_with_host(addr, client_cfg, "data.us-west.local")
        .expect("connect_tcp_tls_with_host");

    // 1. Hello + Ping
    let hello = client.hello("mtls-test-client").expect("hello");
    assert_eq!(hello.region_name, "local");
    let (echo, _ts) = client.ping(0xDEAD_BEEF).expect("ping");
    assert_eq!(echo, 0xDEAD_BEEF);

    // 2. DictPut / DictGet
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns-mtls",
            "dict-1",
        ))
        .expect("create dict");
    client
        .dict_put(dict.object_id, &[("k1", "v1"), ("k2", "v2")], false)
        .expect("dict_put");
    let items = client
        .dict_get(dict.object_id, &["k1", "k2", "missing"], false)
        .expect("dict_get");
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"v1".as_slice())
    );
    assert_eq!(
        items[1].as_ref().map(|v| v.value.as_slice()),
        Some(b"v2".as_slice())
    );
    assert!(items[2].is_none());

    // 3. CounterAdd / CounterGet
    let counter = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "ns-mtls",
            "cnt-1",
        ))
        .expect("create counter");
    assert_eq!(
        client
            .counter_add(counter.object_id, 42, false)
            .expect("counter_add"),
        42
    );
    assert_eq!(
        client
            .counter_get(counter.object_id, false)
            .expect("counter_get"),
        42
    );

    // 4. RingAppend / RingFetch
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "ns-mtls",
            "ring-1",
        ))
        .expect("create ring");
    let app = client
        .ring_append_batch(ring.object_id, &["alpha", "beta"], false)
        .expect("ring_append_batch");
    assert_eq!(app.first_seq, 0);
    assert_eq!(app.last_seq, 1);
    let fetched = client
        .ring_fetch(ring.object_id, "r1", 0, 10, 64 * 1024, 0)
        .expect("ring_fetch");
    assert_eq!(fetched.items.len(), 2);
    assert_eq!(fetched.items[0].payload, b"alpha");
    assert_eq!(fetched.items[1].payload, b"beta");

    // 5. LockAcquire / LockRelease
    let lock = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "ns-mtls",
            "lock-1",
        ))
        .expect("create lock");
    let acq = client
        .lock_acquire(lock.object_id, "holder-1", LockMode::Exclusive, 5_000, 0)
        .expect("lock_acquire");
    assert!(acq.fencing_token > 0);
    assert_eq!(
        client
            .lock_release(lock.object_id, "holder-1", acq.fencing_token)
            .expect("lock_release"),
        0
    );

    // 6. Pipelined burst over mTLS 1.3 (validates B1 complete-frame-gated flush without deadlock)
    const PIPELINE_N: usize = 64;
    for i in 0..PIPELINE_N {
        let msg = format!("pipe-msg-{i:04}");
        client
            .ring_append_batch_pipelined(ring.object_id, &[msg.as_str()], false)
            .expect("ring_append_batch_pipelined");
    }
    client.flush().expect("flush pipelined burst");
    let mut last_seq = app.last_seq;
    for _ in 0..PIPELINE_N {
        let r = client.recv_ring_append().expect("recv_ring_append");
        assert_eq!(r.first_seq, last_seq + 1);
        last_seq = r.last_seq;
    }
    assert_eq!(last_seq, app.last_seq + PIPELINE_N as u64);

    // 7. Graceful shutdown drain over mTLS 1.3
    stop.store(true, Ordering::SeqCst);
    let drain_res = client.ping(99);
    assert!(
        matches!(drain_res, Err(DataError::Draining(_))),
        "expected Draining shutdown notice over mTLS, got {drain_res:?}"
    );
    // Subsequent call on drained client returns Draining immediately.
    assert!(matches!(client.ping(100), Err(DataError::Draining(_))));
    drop(client);

    server_thread
        .join()
        .expect("join server thread")
        .expect("server serve_until Ok");
}

#[test]
fn mtls_rejects_plaintext_without_leaking_connection_slots() {
    let authority = new_authority();
    let server_role = SvidRole::log("us-west", "data", "node-1");
    let client_role = SvidRole::worker("us-west", "worker-1");

    let (_srv_res, server_cfg) = make_server_cfg(
        &authority,
        &server_role,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );
    let (_cli_res, client_cfg) = make_client_cfg(
        &authority,
        &client_role,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );

    let svc = in_memory_service();
    // Small max_connections=2 so any leaked connection slot immediately wedges the server.
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, server_cfg)
        .expect("bind_tcp_tls")
        .with_max_connections(2)
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    // 1. Send 5 plaintext DataClient connections and 3 raw garbage TCP connections.
    for i in 0..5 {
        let mut plain = DataClient::connect_tcp(addr).expect("raw tcp connect");
        let _ = plain.set_timeouts(Some(Duration::from_secs(2)), Some(Duration::from_secs(2)));
        let res = plain.hello(&format!("plain-{i}"));
        assert!(
            res.is_err(),
            "plaintext client {i} must be rejected by mTLS server"
        );
    }
    for _ in 0..3 {
        let mut raw = TcpStream::connect(addr).expect("raw tcp connect");
        let _ = raw.set_write_timeout(Some(Duration::from_secs(1)));
        let _ = raw.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let _ = raw.flush();
    }

    // Brief yield so rejected handler threads finish dropping their ConnSlotGuard.
    thread::sleep(Duration::from_millis(50));

    // 2. Two simultaneous mTLS clients must succeed, proving 0 slots were leaked.
    let mut c1 = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
        .expect("mTLS client 1 after plaintext attempts");
    let mut c2 = DataClient::connect_tcp_tls_default_name(addr, client_cfg)
        .expect("mTLS client 2 after plaintext attempts");
    assert_eq!(c1.ping(1).expect("c1 ping").0, 1);
    assert_eq!(c2.ping(2).expect("c2 ping").0, 2);

    drop(c1);
    drop(c2);
    handle.shutdown();
}

#[test]
fn mtls_enforces_peer_policy_foreign_ca_and_expiration() {
    let authority = new_authority();
    let foreign_authority = new_authority();
    let now = now_unix_secs();

    let server_role = SvidRole::log("us-west", "data", "node-1");
    let allowed_client_role = SvidRole::worker("us-west", "worker-ok");
    let wrong_role_client = SvidRole::edge("us-west", "edge-nope");
    let wrong_region_client = SvidRole::worker("eu-west", "worker-eu");

    let (_srv_res, server_cfg) = make_server_cfg(
        &authority,
        &server_role,
        PeerPolicy::roles_in_region(
            TRUST_DOMAIN,
            "us-west",
            [SvidRoleKind::Worker, SvidRoleKind::Log],
        ),
    );

    let svc = in_memory_service();
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, server_cfg)
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    // 1. Authorized client succeeds.
    let (_ok_res, ok_client_cfg) = make_client_cfg(
        &authority,
        &allowed_client_role,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Log]),
    );
    let mut ok_client =
        DataClient::connect_tcp_tls_default_name(addr, ok_client_cfg).expect("authorized client");
    assert_eq!(ok_client.ping(7).expect("ok ping").0, 7);
    drop(ok_client);

    // 2. Disallowed SvidRoleKind rejected by server PeerPolicy.
    let (_wr_res, wrong_role_cfg) = make_client_cfg(
        &authority,
        &wrong_role_client,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );
    assert_mtls_rejected(addr, wrong_role_cfg, "disallowed SvidRoleKind");

    // 3. Wrong region rejected by server PeerPolicy.
    let (_wreg_res, wrong_region_cfg) = make_client_cfg(
        &authority,
        &wrong_region_client,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );
    assert_mtls_rejected(addr, wrong_region_cfg, "wrong region");

    // 4. Client signed by untrusted foreign CA rejected.
    let (_for_res, foreign_cfg) = {
        let resolver = issue_resolver(&foreign_authority, &allowed_client_role);
        // Client trusts server's authority so handshake reaches server client-cert verification.
        let cfg = build_mtls_client_config(
            Arc::clone(&resolver),
            authority.trust_bundle_store(),
            PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
        )
        .expect("foreign client cfg");
        (resolver, cfg)
    };
    assert_mtls_rejected(addr, foreign_cfg, "untrusted foreign CA");

    // 5. Client with strict PeerPolicy rejects server with unexpected role.
    let (_strict_res, strict_client_cfg) = make_client_cfg(
        &authority,
        &allowed_client_role,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Api]),
    );
    assert_mtls_rejected(addr, strict_client_cfg, "client rejects server role");

    handle.shutdown();

    // 6. Expired leaf SVID rejected (both server-side verifier and client-side verifier).
    let future_clock = now + DEFAULT_LEAF_TTL_SECS + 120;
    let srv_res = issue_resolver(&authority, &server_role);
    let expired_srv_verifier = Arc::new(
        SvidClientCertVerifier::new(
            authority.trust_bundle_store(),
            PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
        )
        .with_time_override(future_clock),
    );
    let expired_srv_cfg = build_mtls_server_config_with_verifier(srv_res, expired_srv_verifier)
        .expect("server cfg with future clock");
    let exp_handle = DataServer::bind_tcp_tls("127.0.0.1:0", in_memory_service(), expired_srv_cfg)
        .expect("bind_tcp_tls")
        .spawn();
    let exp_addr = tcp_addr(exp_handle.bound_addr());

    let cli_res = issue_resolver(&authority, &allowed_client_role);
    let normal_cli_cfg = build_mtls_client_config(
        Arc::clone(&cli_res),
        authority.trust_bundle_store(),
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .expect("normal client cfg");
    assert_mtls_rejected(
        exp_addr,
        normal_cli_cfg,
        "server rejects expired client leaf",
    );
    exp_handle.shutdown();

    // Client-side expiration check against a server leaf past its notAfter.
    let (_s2_res, normal_srv_cfg) = make_server_cfg(
        &authority,
        &server_role,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );
    let normal_handle =
        DataServer::bind_tcp_tls("127.0.0.1:0", in_memory_service(), normal_srv_cfg)
            .expect("bind_tcp_tls")
            .spawn();
    let normal_addr = tcp_addr(normal_handle.bound_addr());

    let expired_cli_verifier = Arc::new(
        SvidServerCertVerifier::new(
            authority.trust_bundle_store(),
            PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
        )
        .with_time_override(future_clock),
    );
    let expired_cli_cfg = build_mtls_client_config_with_verifier(cli_res, expired_cli_verifier)
        .expect("client cfg with future clock");
    assert_mtls_rejected(
        normal_addr,
        expired_cli_cfg,
        "client rejects expired server leaf",
    );
    normal_handle.shutdown();
}

#[test]
fn mtls_zero_downtime_two_loop_key_rotation_live_server() {
    let mut authority = new_authority();
    let now = now_unix_secs();

    let server_role = SvidRole::log("us-west", "data", "node-rot");
    let client_role = SvidRole::worker("us-west", "worker-rot");
    let server_svid = SvidId::from_role(TRUST_DOMAIN, &server_role).expect("server SvidId");
    let client_svid = SvidId::from_role(TRUST_DOMAIN, &client_role).expect("client SvidId");

    let (server_resolver, server_cfg) = make_server_cfg(
        &authority,
        &server_role,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );
    let (client_resolver, client_cfg) = make_client_cfg(
        &authority,
        &client_role,
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    );

    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", in_memory_service(), server_cfg)
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    // Keep an existing connection open across all rotations.
    let mut long_lived = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
        .expect("initial connection");
    assert_eq!(long_lived.ping(1).expect("ping 1").0, 1);

    // 1. Loop-2 leaf rotation on both server and client without restarting DataServer.
    let new_srv_leaf = authority
        .issue_leaf(&server_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("new server leaf");
    let new_cli_leaf = authority
        .issue_leaf(&client_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("new client leaf");
    server_resolver
        .update(&new_srv_leaf)
        .expect("rotate server leaf");
    client_resolver
        .update(&new_cli_leaf)
        .expect("rotate client leaf");

    // Existing connection keeps working; new connection authenticates with rotated leaves.
    assert_eq!(long_lived.ping(2).expect("ping 2 after leaf rotation").0, 2);
    let mut after_leaf_rot =
        DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
            .expect("connect after Loop-2 rotation");
    assert_eq!(after_leaf_rot.ping(3).expect("ping 3").0, 3);
    drop(after_leaf_rot);

    // 2. Loop-1 intermediate CA rotation with overlap window + retirement.
    let old_inter_cli_leaf = authority
        .issue_leaf(&client_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("old-inter client leaf");
    let old_inter_cli_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&old_inter_cli_leaf).expect("store")),
        authority.trust_bundle_store(),
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .expect("old-inter client cfg");

    authority
        .rotate_intermediate(now, DEFAULT_INTERMEDIATE_TTL_SECS)
        .expect("rotate_intermediate");

    // Update server + new client to leaves signed by the new intermediate.
    let new_inter_srv_leaf = authority
        .issue_leaf(&server_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("new-inter server leaf");
    let new_inter_cli_leaf = authority
        .issue_leaf(&client_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("new-inter client leaf");
    server_resolver
        .update(&new_inter_srv_leaf)
        .expect("update server to new intermediate");
    client_resolver
        .update(&new_inter_cli_leaf)
        .expect("update client to new intermediate");

    // During overlap, both old-intermediate and new-intermediate clients succeed.
    let mut c_old = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&old_inter_cli_cfg))
        .expect("old-intermediate client during overlap");
    assert_eq!(c_old.ping(10).expect("ping old-inter").0, 10);
    drop(c_old);

    let mut c_new = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
        .expect("new-intermediate client during overlap");
    assert_eq!(c_new.ping(11).expect("ping new-inter").0, 11);
    drop(c_new);

    // After retiring previous intermediate, old-intermediate client is rejected while new succeeds.
    authority.retire_previous_intermediate();
    assert_mtls_rejected(
        addr,
        old_inter_cli_cfg,
        "retired intermediate CA leaf must be rejected",
    );
    let mut c_new2 = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
        .expect("new-intermediate client after retirement");
    assert_eq!(c_new2.ping(12).expect("ping 12").0, 12);
    drop(c_new2);

    // 3. Loop-1 Root CA rotation with overlap window + retirement.
    let old_root_cli_leaf = authority
        .issue_leaf(&client_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("old-root client leaf");
    let old_root_cli_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&old_root_cli_leaf).expect("store")),
        authority.trust_bundle_store(),
        PeerPolicy::any_in_trust_domain(TRUST_DOMAIN),
    )
    .expect("old-root client cfg");

    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .expect("rotate_root");

    let new_root_srv_leaf = authority
        .issue_leaf(&server_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("new-root server leaf");
    let new_root_cli_leaf = authority
        .issue_leaf(&client_svid, now, DEFAULT_LEAF_TTL_SECS)
        .expect("new-root client leaf");
    server_resolver
        .update(&new_root_srv_leaf)
        .expect("update server to new root");
    client_resolver
        .update(&new_root_cli_leaf)
        .expect("update client to new root");

    // Overlap: both old-root and new-root leaves authenticate cleanly.
    let mut c_old_root =
        DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&old_root_cli_cfg))
            .expect("old-root client during overlap");
    assert_eq!(c_old_root.ping(20).expect("ping old-root").0, 20);
    drop(c_old_root);

    let mut c_new_root = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
        .expect("new-root client during overlap");
    assert_eq!(c_new_root.ping(21).expect("ping new-root").0, 21);
    drop(c_new_root);

    // Retire old root: old-root leaf rejected, new-root leaf and existing connection keep working.
    authority.retire_previous_root();
    assert_mtls_rejected(
        addr,
        old_root_cli_cfg,
        "retired root CA leaf must be rejected",
    );
    let mut c_new_root2 = DataClient::connect_tcp_tls_default_name(addr, client_cfg)
        .expect("new-root client after root retirement");
    assert_eq!(c_new_root2.ping(22).expect("ping 22").0, 22);
    assert_eq!(
        long_lived
            .ping(23)
            .expect("long-lived connection still works")
            .0,
        23
    );

    drop(c_new_root2);
    drop(long_lived);
    handle.shutdown();
}

#[test]
fn mtls_cross_region_crdt_sync_and_global_forwarding() {
    let authority = new_authority();

    let role_us = SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "us-node-1");
    let role_eu = SvidRole::log("eu-west", DEFAULT_DATA_SVID_SHARD, "eu-node-1");
    let role_ap = SvidRole::log("ap-south", DEFAULT_DATA_SVID_SHARD, "ap-node-1");
    let role_client_us = SvidRole::worker("us-west", "worker-us");
    let role_client_eu = SvidRole::worker("eu-west", "worker-eu");

    let svid_us = SvidId::from_role(TRUST_DOMAIN, &role_us).expect("svid_us");
    let svid_eu = SvidId::from_role(TRUST_DOMAIN, &role_eu).expect("svid_eu");
    let svid_client_us = SvidId::from_role(TRUST_DOMAIN, &role_client_us).expect("svid_client_us");
    let svid_client_eu = SvidId::from_role(TRUST_DOMAIN, &role_client_eu).expect("svid_client_eu");

    // Server A (us-west) allows only us-west/eu-west data nodes and local workers — NOT ap-south!
    let (_srv_us_res, srv_us_cfg) = make_server_cfg(
        &authority,
        &role_us,
        PeerPolicy::exact_set([svid_us.clone(), svid_eu.clone(), svid_client_us]),
    );
    let (_srv_eu_res, srv_eu_cfg) = make_server_cfg(
        &authority,
        &role_eu,
        PeerPolicy::exact_set([svid_us.clone(), svid_eu.clone(), svid_client_eu]),
    );

    // Outbound peer TLS configs for us-west, eu-west, and unauthorized ap-south.
    let (_peer_us_res, peer_us_cfg) = make_client_cfg(
        &authority,
        &role_us,
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    );
    let (_peer_eu_res, peer_eu_cfg) = make_client_cfg(
        &authority,
        &role_eu,
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    );
    let (_peer_ap_res, peer_ap_cfg) = make_client_cfg(
        &authority,
        &role_ap,
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Log]),
    );

    let (_cli_us_res, cli_us_cfg) =
        make_client_cfg(&authority, &role_client_us, PeerPolicy::exact(svid_us));
    let (_cli_eu_res, cli_eu_cfg) =
        make_client_cfg(&authority, &role_client_eu, PeerPolicy::exact(svid_eu));

    // Start us-west first so eu-west knows its bound address.
    // To wire bidirectional remote_regions cleanly, pre-bind both TCP listeners?
    // Even simpler: start us-west, then start eu-west pointing to us-west, or bind two
    // DataServices where us-west syncs to eu-west too. Actually, we can reserve eu-west's
    // address or bind DataServer::bind_tcp_tls for both first? No, DataService is passed into
    // DataServer::bind_tcp_tls. For bidirectional sync we only need eu-west -> us-west and
    // we can test both directions by checking eu-west syncing to us-west AND global forwarding
    // from eu-west to us-west! Even better: test eu-west -> us-west CRDT sync + global forward,
    // and verify ap-south -> us-west is rejected by PeerPolicy!
    let svc_us = in_memory_service_with_config(DataServiceConfig {
        region_name: "us-west".into(),
        region_id: 1,
        peer_tls_config: Some(peer_us_cfg),
        ..DataServiceConfig::default()
    });
    let srv_us = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc_us), srv_us_cfg)
        .expect("bind us-west")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr_us = tcp_addr(srv_us.bound_addr());

    let mut eu_remotes = HashMap::new();
    eu_remotes.insert("us-west".into(), addr_us.to_string());
    let svc_eu = in_memory_service_with_config(DataServiceConfig {
        region_name: "eu-west".into(),
        region_id: 2,
        remote_regions: eu_remotes,
        peer_tls_config: Some(peer_eu_cfg),
        ..DataServiceConfig::default()
    });
    let srv_eu = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc_eu), srv_eu_cfg)
        .expect("bind eu-west")
        .with_tls_peer_identity(TRUST_DOMAIN, DEFAULT_DATA_SVID_SHARD)
        .spawn();
    let addr_eu = tcp_addr(srv_eu.bound_addr());

    let mut c_us =
        DataClient::connect_tcp_tls_default_name(addr_us, cli_us_cfg).expect("connect us-west");
    let mut c_eu =
        DataClient::connect_tcp_tls_default_name(addr_eu, cli_eu_cfg).expect("connect eu-west");

    // 1. Regional Dict CRDT delta sync over mTLS 1.3 (eu-west -> us-west)
    let mut req_dict = CreateOrOpenReq::named(ObjectKind::Dict, "xreg", "shared-dict");
    req_dict.consistency = Consistency::Regional;
    let d_us = c_us.create_or_open(&req_dict).expect("create dict us");
    let d_eu = c_eu.create_or_open(&req_dict).expect("create dict eu");

    c_us.dict_put(d_us.object_id, &[("us-key", "from-us")], false)
        .expect("put us");
    c_eu.dict_put(d_eu.object_id, &[("eu-key", "from-eu")], false)
        .expect("put eu");

    svc_eu.sync_cross_region_once();

    let got_us = c_us
        .dict_get(d_us.object_id, &["us-key", "eu-key"], false)
        .expect("get us");
    assert_eq!(
        got_us[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"from-us".as_slice())
    );
    assert_eq!(
        got_us[1].as_ref().map(|v| v.value.as_slice()),
        Some(b"from-eu".as_slice())
    );

    // 2. Regional Counter CRDT delta sync over mTLS 1.3 (eu-west -> us-west)
    let mut req_cnt = CreateOrOpenReq::named(ObjectKind::Counter, "xreg", "shared-cnt");
    req_cnt.consistency = Consistency::Regional;
    let cnt_us = c_us.create_or_open(&req_cnt).expect("create cnt us");
    let cnt_eu = c_eu.create_or_open(&req_cnt).expect("create cnt eu");

    c_us.counter_add(cnt_us.object_id, 10, false)
        .expect("add us");
    c_eu.counter_add(cnt_eu.object_id, 25, false)
        .expect("add eu");
    c_eu.counter_add(cnt_eu.object_id, -3, false)
        .expect("sub eu");

    svc_eu.sync_cross_region_once();
    assert_eq!(
        c_us.counter_get(cnt_us.object_id, false).expect("cnt us"),
        32
    );

    // 3. Global Dict homed in us-west, written and read via eu-west over mTLS 1.3 forwarding
    let mut req_global = CreateOrOpenReq::named(ObjectKind::Dict, "xreg", "global-dict");
    req_global.consistency = Consistency::Global;
    req_global.home_region = "us-west".into();
    let g_us = c_us.create_or_open(&req_global).expect("create global us");
    let g_eu = c_eu.create_or_open(&req_global).expect("create global eu");

    c_eu.dict_put(g_eu.object_id, &[("forwarded", "over-mtls")], false)
        .expect("global dict_put forwarded over mTLS");
    let got_on_home = c_us
        .dict_get(g_us.object_id, &["forwarded"], false)
        .expect("get on home");
    assert_eq!(
        got_on_home[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"over-mtls".as_slice())
    );
    let got_via_eu = c_eu
        .dict_get(g_eu.object_id, &["forwarded"], false)
        .expect("global dict_get forwarded over mTLS");
    assert_eq!(
        got_via_eu[0].as_ref().map(|v| v.value.as_slice()),
        Some(b"over-mtls".as_slice())
    );

    // 4. Unauthorized peer region (ap-south) attempting global forward to us-west is rejected.
    let mut ap_remotes = HashMap::new();
    ap_remotes.insert("us-west".into(), addr_us.to_string());
    let svc_ap = in_memory_service_with_config(DataServiceConfig {
        region_name: "ap-south".into(),
        region_id: 3,
        remote_regions: ap_remotes,
        peer_tls_config: Some(peer_ap_cfg),
        ..DataServiceConfig::default()
    });
    let srv_ap = DataServer::bind(
        rvisor_infra_data::ListenEndpoint::Tcp("127.0.0.1:0".into()),
        Arc::clone(&svc_ap),
    )
    .expect("bind ap-south")
    .spawn();
    let mut c_ap = DataClient::connect(srv_ap.bound_addr()).expect("connect ap-south");
    let unauth_res = c_ap.create_or_open(&req_global);
    assert!(
        unauth_res.is_err(),
        "unauthorized ap-south region must be rejected by us-west mTLS PeerPolicy, got {unauth_res:?}"
    );

    drop(c_ap);
    drop(c_eu);
    drop(c_us);
    srv_ap.shutdown();
    srv_eu.shutdown();
    srv_us.shutdown();
}

/// Regression test for the TLS 1.3 B1 flush-before-block gap:
/// A `>= 256 KiB` response bypasses `BufferedConn::wbuf` and writes directly into `rustls`,
/// which can leave ciphertext buffered inside `ServerConnection` (`wants_write() == true`)
/// while `wbuf` is empty. When immediately followed in the same pipelined burst by a blocking
/// op (`RingFetch` with `wait_ms = 5_000`), the server MUST flush the large TLS response
/// before parking on `RingFetch` so the client receives it promptly and can unblock the ring
/// without deadlocking.
#[test]
fn mtls_pipelined_large_response_flushes_before_blocking_op() {
    let authority = new_authority();
    let server_role = SvidRole::log("us-west", "data", "node-pipe");
    let client_role = SvidRole::worker("us-west", "worker-pipe");

    let (_srv_res, server_cfg) = make_server_cfg(
        &authority,
        &server_role,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Worker]),
    );
    let (_cli_res, client_cfg) = make_client_cfg(
        &authority,
        &client_role,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, "us-west", [SvidRoleKind::Log]),
    );

    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", in_memory_service(), server_cfg)
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());

    let mut client = DataClient::connect_tcp_tls_default_name(addr, Arc::clone(&client_cfg))
        .expect("connect mTLS client");
    let mut waker = DataClient::connect_tcp_tls_default_name(addr, client_cfg)
        .expect("connect mTLS waker client");

    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "ns-pipe",
            "big-dict",
        ))
        .expect("create dict");
    let ring = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "ns-pipe",
            "wait-ring",
        ))
        .expect("create ring");

    // 384 KiB value (> 256 KiB IO_BUF_CAPACITY) forces BufferedConn::write's large-write bypass.
    let big_value = vec![0x5Au8; 384 * 1024];
    client
        .dict_put(
            dict.object_id,
            &[(b"big".as_slice(), big_value.as_slice())],
            false,
        )
        .expect("dict_put 384 KiB");

    // Build pipelined burst: [DictGet("big"), RingFetch(wait_ms = 5_000)].
    let mut get_req = BinWriter::with_capacity(64);
    get_req.write_u64(dict.object_id);
    get_req.write_u32(1);
    get_req.write_bytes(b"big");

    let mut fetch_req = BinWriter::with_capacity(64);
    fetch_req.write_u64(ring.object_id);
    fetch_req.write_str("pipe-reader");
    fetch_req.write_u64(0);
    fetch_req.write_u32(10);
    fetch_req.write_u32(64 * 1024);
    fetch_req.write_u32(5_000);

    let started = Instant::now();
    let s1 = client
        .send_pipelined(Opcode::DictGet, 0, get_req.as_slice())
        .expect("send_pipelined DictGet");
    let s2 = client
        .send_pipelined(Opcode::RingFetch, 0, fetch_req.as_slice())
        .expect("send_pipelined RingFetch");
    client.flush().expect("flush pipelined burst");

    // Response 1 (384 KiB DictGet) MUST arrive promptly BEFORE RingFetch's 5s wait_ms expires!
    let (h1, p1) = client.recv_raw().expect("recv DictGet response");
    let elapsed_r1 = started.elapsed();
    assert_eq!(h1.stream_id, s1);
    assert_eq!(h1.status, StatusCode::Ok);
    assert!(
        elapsed_r1 < Duration::from_millis(1_500),
        "large pipelined mTLS response stalled behind blocking RingFetch: elapsed={elapsed_r1:?}"
    );
    let mut r1 = BinReader::new(&p1);
    assert_eq!(r1.read_u32().expect("count"), 1);
    assert!(r1.read_bool_u8("present").expect("present"));
    let _ver = r1.read_u64().expect("version");
    let got_val = r1.read_bytes_vec().expect("value");
    r1.finish().expect("finish r1");
    assert_eq!(got_val.len(), big_value.len());
    assert_eq!(got_val, big_value);

    // Now unblock the parked RingFetch from a second mTLS client and verify it wakes cleanly.
    waker
        .ring_append_batch(ring.object_id, &["unblock-ring"], false)
        .expect("wake ring");

    let (h2, p2) = client.recv_raw().expect("recv RingFetch response");
    assert_eq!(h2.stream_id, s2);
    assert_eq!(h2.status, StatusCode::Ok);
    let mut r2 = BinReader::new(&p2);
    let _next_seq = r2.read_u64().expect("next_seq");
    let _tail_seq = r2.read_u64().expect("tail_seq");
    assert_eq!(r2.read_u32().expect("item count"), 1);
    let _seq = r2.read_u64().expect("seq");
    let item_payload = r2.read_bytes_vec().expect("payload");
    r2.finish().expect("finish r2");
    assert_eq!(item_payload, b"unblock-ring");

    drop(waker);
    drop(client);
    handle.shutdown();
}
