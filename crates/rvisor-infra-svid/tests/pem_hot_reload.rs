#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rustls::SignatureScheme;
use rustls::client::ResolvesClientCert;
use rustls::sign::CertifiedKey;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpAcceptor,
    MtlsTcpConnector, ParsedCert, PeerPolicy, PemReloadOutcome, PemSvidError, PemSvidReloader,
    RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_client_config, build_mtls_server_config, load_svid_from_pem_files,
    load_svid_from_pem_files_at, now_unix_secs, write_svid_pem_files,
};

static TMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-svid-pem-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn paths(&self, trust_domain: &str) -> SvidPemPaths {
        SvidPemPaths::new(
            self.path.join("svid.crt.pem"),
            self.path.join("svid.key.pem"),
            self.path.join("trust-bundle.pem"),
            trust_domain,
        )
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn handshake_and_get_server_leaf_serial(
    acceptor: &MtlsTcpAcceptor,
    connector: &MtlsTcpConnector,
) -> (SvidId, SvidId, Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let acceptor = acceptor.clone();

    let server_thread = thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accept tcp");
        let mut tls = acceptor.accept(tcp).expect("server mTLS handshake");
        let client_svid = tls.peer_svid().clone();
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).expect("server read ping");
        assert_eq!(&buf, b"ping");
        tls.write_all(b"pong").expect("server write pong");
        tls.flush().expect("server flush");
        client_svid
    });

    let mut client_tls = connector
        .connect(addr, "rvisor-test.internal")
        .expect("client mTLS handshake");
    let server_svid = client_tls.peer_svid().clone();
    client_tls.write_all(b"ping").expect("client write ping");
    client_tls.flush().expect("client flush");
    let mut reply = [0u8; 4];
    client_tls.read_exact(&mut reply).expect("client read pong");
    assert_eq!(&reply, b"pong");

    let (client_conn, _sock) = client_tls.into_inner();
    let peer_certs = client_conn
        .peer_certificates()
        .expect("server peer certificates");
    let parsed_server_leaf =
        ParsedCert::from_der(peer_certs[0].as_ref()).expect("parse presented server leaf");
    let server_serial = parsed_server_leaf.serial;

    let client_svid = server_thread.join().expect("join server thread");
    (server_svid, client_svid, server_serial)
}

#[test]
fn valid_pem_load_and_mtls_handshake() {
    let td = "rvisor.test";
    let now = now_unix_secs();
    let ca = TwoLoopAuthority::new(
        td,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");

    let server_id = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).expect("server id");
    let client_id =
        SvidId::from_role(td, &SvidRole::worker("us-west", "worker-1")).expect("client id");
    let server_leaf = ca
        .issue_leaf(&server_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let client_leaf = ca
        .issue_leaf(&client_id, now - 30, DEFAULT_LEAF_TTL_SECS)
        .expect("issue client leaf");
    let bundle = ca.trust_bundle_store().current();

    let server_dir = TempDir::new("srv-valid");
    let client_dir = TempDir::new("cli-valid");
    let server_paths = server_dir.paths(td);
    let client_paths = client_dir.paths(td);
    write_svid_pem_files(&server_paths, &server_leaf, &bundle).expect("write server pem");
    write_svid_pem_files(&client_paths, &client_leaf, &bundle).expect("write client pem");

    let loaded_server = load_svid_from_pem_files(&server_paths).expect("load server pem");
    let loaded_client = load_svid_from_pem_files(&client_paths).expect("load client pem");
    assert_eq!(loaded_server.svid_id, server_id);
    assert_eq!(loaded_client.svid_id, client_id);

    let server_cfg = build_mtls_server_config(
        Arc::clone(&loaded_server.resolver),
        loaded_server.trust_bundle.clone(),
        PeerPolicy::roles_in_region(td, "us-west", [SvidRoleKind::Worker]),
    )
    .expect("server tls cfg");
    let client_cfg = build_mtls_client_config(
        Arc::clone(&loaded_client.resolver),
        loaded_client.trust_bundle.clone(),
        PeerPolicy::roles_in_region(td, "us-west", [SvidRoleKind::Api]),
    )
    .expect("client tls cfg");

    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let connector = MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(Duration::from_secs(5))
        .with_handshake_timeout(Duration::from_secs(5));

    let (observed_server_id, observed_client_id, serial) =
        handshake_and_get_server_leaf_serial(&acceptor, &connector);
    assert_eq!(observed_server_id, server_id);
    assert_eq!(observed_client_id, client_id);
    let expected_serial = ParsedCert::from_der(server_leaf.cert_chain_der[0].as_ref())
        .expect("parse server leaf")
        .serial;
    assert_eq!(serial, expected_serial);
}

#[test]
fn fail_closed_rejections() {
    let td = "rvisor.test";
    let now = 1_750_000_000i64;
    let now_u64 = now as u64;
    let ca = TwoLoopAuthority::new(
        td,
        now - 100,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");
    let other_ca = TwoLoopAuthority::new(
        td,
        now - 100,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init untrusted CA");

    let id_a = SvidId::from_role(td, &SvidRole::scheduler("us-east", "sched-1")).expect("id_a");
    let id_b = SvidId::from_role(td, &SvidRole::worker("us-east", "worker-1")).expect("id_b");
    let leaf_a = ca
        .issue_leaf(&id_a, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_a");
    let leaf_b = ca
        .issue_leaf(&id_b, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_b");
    let bundle = ca.trust_bundle_store().current();
    let other_bundle = other_ca.trust_bundle_store().current();

    // 1. Invalid config (empty paths or empty trust domain)
    let empty_paths = SvidPemPaths::new("", "k", "b", td);
    assert!(matches!(
        load_svid_from_pem_files_at(&empty_paths, now_u64),
        Err(PemSvidError::InvalidConfig(_))
    ));
    let empty_td = SvidPemPaths::new("c", "k", "b", "");
    assert!(matches!(
        load_svid_from_pem_files_at(&empty_td, now_u64),
        Err(PemSvidError::InvalidConfig(_))
    ));

    // 2. Missing file
    let dir = TempDir::new("rejections");
    let missing = dir.paths(td);
    assert!(matches!(
        load_svid_from_pem_files_at(&missing, now_u64),
        Err(PemSvidError::Io { .. })
    ));

    // 3. Empty cert chain
    let paths = dir.paths(td);
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("write valid");
    fs::write(&paths.cert_chain, b"not a pem block\n").expect("overwrite empty cert chain");
    assert!(matches!(
        load_svid_from_pem_files_at(&paths, now_u64),
        Err(PemSvidError::InvalidPem { .. })
    ));

    // 4. Mismatched private key and leaf cert
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("restore valid");
    fs::write(&paths.private_key, leaf_b.private_key_pem()).expect("write mismatched key");
    assert!(matches!(
        load_svid_from_pem_files_at(&paths, now_u64),
        Err(PemSvidError::KeyCertMismatch { .. })
    ));

    // 5. Wrong trust domain
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("restore valid");
    let wrong_td_paths = SvidPemPaths::new(
        &paths.cert_chain,
        &paths.private_key,
        &paths.trust_bundle,
        "other.domain",
    );
    assert!(matches!(
        load_svid_from_pem_files_at(&wrong_td_paths, now_u64),
        Err(PemSvidError::TrustDomainMismatch { .. })
    ));

    // 6. Untrusted root CA
    write_svid_pem_files(&paths, &leaf_a, &other_bundle).expect("write untrusted bundle");
    assert!(matches!(
        load_svid_from_pem_files_at(&paths, now_u64),
        Err(PemSvidError::ChainVerificationFailed(_))
    ));

    // 7. Expired leaf (and not-yet-valid leaf)
    write_svid_pem_files(&paths, &leaf_a, &bundle).expect("restore valid");
    let after_expiry = (leaf_a.not_after_unix_secs + 1) as u64;
    assert!(matches!(
        load_svid_from_pem_files_at(&paths, after_expiry),
        Err(PemSvidError::ChainVerificationFailed(_))
    ));
    let before_valid = (leaf_a.not_before_unix_secs - 1) as u64;
    assert!(matches!(
        load_svid_from_pem_files_at(&paths, before_valid),
        Err(PemSvidError::ChainVerificationFailed(_))
    ));

    // 8. Wrong expected role on reload
    let loaded = load_svid_from_pem_files_at(&paths, now_u64).expect("load valid");
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded)
        .with_expected_role(SvidRoleKind::Scheduler);
    write_svid_pem_files(&paths, &leaf_b, &bundle).expect("write worker leaf");
    let err = reloader
        .reload_now_at(now_u64)
        .expect_err("expected role mismatch must fail");
    assert!(matches!(err, PemSvidError::ReloadFailed(_)));
    assert_eq!(reloader.reloads_failed(), 1);
    assert_eq!(reloader.reloads_succeeded(), 0);
    assert_eq!(reloader.resolver().current_svid_id(), id_a);
}

#[test]
fn atomic_reload_preserves_state_on_corrupt_pem_and_rotates_leaf_and_root() {
    let td = "rvisor.test";
    let now = now_unix_secs();
    let mut ca = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");

    let server_id =
        SvidId::from_role(td, &SvidRole::log("us-west", "main", "node-1")).expect("srv");
    let client_id = SvidId::from_role(td, &SvidRole::scheduler("us-west", "sched-1")).expect("cli");

    let server_leaf_1 = ca
        .issue_leaf(&server_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 1");
    let client_leaf_1 = ca
        .issue_leaf(&client_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("client leaf 1");
    let bundle_1 = ca.trust_bundle_store().current();
    let serial_1 = ParsedCert::from_der(server_leaf_1.cert_chain_der[0].as_ref())
        .expect("parse leaf 1")
        .serial;

    let server_dir = TempDir::new("srv-rot");
    let client_dir = TempDir::new("cli-rot");
    let server_paths = server_dir.paths(td);
    let client_paths = client_dir.paths(td);
    write_svid_pem_files(&server_paths, &server_leaf_1, &bundle_1).expect("write server 1");
    write_svid_pem_files(&client_paths, &client_leaf_1, &bundle_1).expect("write client 1");

    let loaded_server = load_svid_from_pem_files(&server_paths).expect("load server 1");
    let loaded_client = load_svid_from_pem_files(&client_paths).expect("load client 1");

    let server_reloader = PemSvidReloader::from_loaded(server_paths.clone(), &loaded_server)
        .with_expected_role(SvidRoleKind::Log);
    let client_reloader = PemSvidReloader::from_loaded(client_paths.clone(), &loaded_client)
        .with_expected_role(SvidRoleKind::Scheduler);

    let server_cfg = build_mtls_server_config(
        Arc::clone(server_reloader.resolver()),
        server_reloader.trust_bundle().clone(),
        PeerPolicy::roles_in_region(td, "us-west", [SvidRoleKind::Scheduler]),
    )
    .expect("server cfg");
    let client_cfg = build_mtls_client_config(
        Arc::clone(client_reloader.resolver()),
        client_reloader.trust_bundle().clone(),
        PeerPolicy::roles_in_region(td, "us-west", [SvidRoleKind::Log]),
    )
    .expect("client cfg");

    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let connector = MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(Duration::from_secs(5))
        .with_handshake_timeout(Duration::from_secs(5));

    // Baseline handshake presents serial_1.
    let (_, _, observed_serial_1) = handshake_and_get_server_leaf_serial(&acceptor, &connector);
    assert_eq!(observed_serial_1, serial_1);

    // Write corrupt/truncated PEM to server disk -> reload fails, stores untouched, handshake still works!
    fs::write(
        &server_paths.cert_chain,
        b"-----BEGIN CERTIFICATE-----\ntruncated!!!",
    )
    .expect("write corrupt pem");
    let err = server_reloader
        .reload_now()
        .expect_err("corrupt PEM must fail reload");
    assert!(matches!(err, PemSvidError::InvalidPem { .. }));
    assert_eq!(server_reloader.reloads_failed(), 1);
    assert_eq!(server_reloader.reloads_succeeded(), 0);

    let (_, _, still_serial_1) = handshake_and_get_server_leaf_serial(&acceptor, &connector);
    assert_eq!(still_serial_1, serial_1);

    // Rotate Root CA (adding root #2 to overlapping trust bundle) + issue fresh server leaf #2.
    ca.rotate_root(
        now - 30,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("rotate root");
    let bundle_overlap = ca.trust_bundle_store().current();
    assert_eq!(bundle_overlap.anchors().len(), 2);

    let server_leaf_2 = ca
        .issue_leaf(&server_id, now - 15, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 2");
    let serial_2 = ParsedCert::from_der(server_leaf_2.cert_chain_der[0].as_ref())
        .expect("parse leaf 2")
        .serial;
    assert_ne!(serial_1, serial_2);

    // Update both server (new leaf under root #2 + overlap bundle) and client (old leaf under root #1 + overlap bundle).
    write_svid_pem_files(&server_paths, &server_leaf_2, &bundle_overlap).expect("write server 2");
    write_svid_pem_files(&client_paths, &client_leaf_1, &bundle_overlap)
        .expect("write client overlap");

    let reloaded_srv_id = server_reloader
        .reload_now()
        .expect("server reload succeeds");
    assert_eq!(reloaded_srv_id, server_id);
    assert_eq!(server_reloader.reloads_succeeded(), 1);
    assert_eq!(server_reloader.reloads_failed(), 1);
    assert_eq!(server_reloader.trust_bundle().current().anchors().len(), 2);

    let reloaded_cli_id = client_reloader
        .reload_now()
        .expect("client reload succeeds");
    assert_eq!(reloaded_cli_id, client_id);
    assert_eq!(client_reloader.reloads_succeeded(), 1);
    assert_eq!(client_reloader.trust_bundle().current().anchors().len(), 2);

    // Subsequent handshake succeeds across overlapping roots and presents serial_2!
    let (srv_id_after, cli_id_after, observed_serial_2) =
        handshake_and_get_server_leaf_serial(&acceptor, &connector);
    assert_eq!(srv_id_after, server_id);
    assert_eq!(cli_id_after, client_id);
    assert_eq!(observed_serial_2, serial_2);

    // Ensure temp dir exists and contains no leftover temp files.
    let entries: Vec<String> = fs::read_dir(server_dir.path())
        .expect("read server temp dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries.iter().all(|name| !name.contains(".tmp.")),
        "unexpected temp files left behind: {entries:?}"
    );
}

fn active_certified_key(resolver: &RotatingSvidStore) -> Arc<CertifiedKey> {
    ResolvesClientCert::resolve(resolver, &[], &[SignatureScheme::ED25519])
        .expect("resolver must return active Ed25519 CertifiedKey")
}

#[test]
fn concurrent_reloads_keep_leaf_and_bundle_from_same_generation() {
    let td = "rvisor.test";
    let now = now_unix_secs();
    let now_u64 = now as u64;

    // Two distinct CAs under the same trust domain so a leaf from CA A only verifies against
    // bundle A and a leaf from CA B only verifies against bundle B.
    let ca_a = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA A");
    let ca_b = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA B");

    let id_a = SvidId::from_role(td, &SvidRole::api("us-west", "api-a")).expect("id_a");
    let id_b = SvidId::from_role(td, &SvidRole::api("us-west", "api-b")).expect("id_b");
    let leaf_a = ca_a
        .issue_leaf(&id_a, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_a");
    let leaf_b = ca_b
        .issue_leaf(&id_b, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_b");
    let bundle_a = ca_a.trust_bundle_store().current();
    let bundle_b = ca_b.trust_bundle_store().current();
    let root_serial_a = bundle_a.anchors()[0].serial.clone();
    let root_serial_b = bundle_b.anchors()[0].serial.clone();
    assert_ne!(root_serial_a, root_serial_b);

    let dir = TempDir::new("concurrent");
    let paths = dir.paths(td);
    write_svid_pem_files(&paths, &leaf_a, &bundle_a).expect("write initial gen A");
    let loaded = load_svid_from_pem_files_at(&paths, now_u64).expect("load initial gen A");

    let in_flight = Arc::new(AtomicUsize::new(0));
    let in_flight_check = Arc::clone(&in_flight);
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded).with_validator(
        move |_leaf, _bundle| {
            let active = in_flight_check.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                active, 0,
                "concurrent reload entered validator simultaneously"
            );
            thread::yield_now();
            in_flight_check.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        },
    );

    let stop_writer = Arc::new(AtomicBool::new(false));
    let writer_stop = Arc::clone(&stop_writer);
    let writer_paths = paths.clone();
    let writer_leaf_a = leaf_a.clone();
    let writer_leaf_b = leaf_b.clone();
    let writer_bundle_a = Arc::clone(&bundle_a);
    let writer_bundle_b = Arc::clone(&bundle_b);
    let writer = thread::spawn(move || {
        let mut use_b = true;
        while !writer_stop.load(Ordering::Relaxed) {
            if use_b {
                write_svid_pem_files(&writer_paths, &writer_leaf_b, &writer_bundle_b)
                    .expect("write gen B");
            } else {
                write_svid_pem_files(&writer_paths, &writer_leaf_a, &writer_bundle_a)
                    .expect("write gen A");
            }
            use_b = !use_b;
            thread::yield_now();
        }
    });

    const ROUNDS: usize = 80;
    let start_barrier = Arc::new(Barrier::new(2));
    let end_barrier = Arc::new(Barrier::new(2));
    let check_barrier = Arc::new(Barrier::new(2));

    fn assert_coherent(
        r: &PemSvidReloader,
        now: i64,
        id_a: &SvidId,
        id_b: &SvidId,
        root_serial_a: &[u8],
        root_serial_b: &[u8],
    ) {
        let ck = active_certified_key(r.resolver());
        let active_id = r.resolver().current_svid_id();
        let bundle = r.trust_bundle().current();
        assert_eq!(bundle.anchors().len(), 1);
        let anchor_serial = bundle.anchors()[0].serial.as_slice();

        let intermediates: Vec<&[u8]> = ck.cert[1..].iter().map(|c| c.as_ref()).collect();
        let verified_id = bundle
            .verify_leaf_chain(ck.cert[0].as_ref(), &intermediates, now)
            .expect("active leaf and active trust bundle must come from the same CA generation");
        assert_eq!(verified_id, active_id);

        if active_id == *id_a {
            assert_eq!(anchor_serial, root_serial_a);
        } else if active_id == *id_b {
            assert_eq!(anchor_serial, root_serial_b);
        } else {
            panic!("unexpected active SVID id {active_id}");
        }
    }

    let r1 = reloader.clone();
    let sb1 = Arc::clone(&start_barrier);
    let eb1 = Arc::clone(&end_barrier);
    let cb1 = Arc::clone(&check_barrier);
    let id_a_t1 = id_a.clone();
    let id_b_t1 = id_b.clone();
    let rs_a_t1 = root_serial_a.clone();
    let rs_b_t1 = root_serial_b.clone();
    let t1 = thread::spawn(move || {
        for round in 0..ROUNDS {
            sb1.wait();
            if round % 2 == 0 {
                let _ = r1.reload_now_at(now_u64);
            } else {
                let _ = r1.reload_if_changed_at(now_u64);
            }
            eb1.wait();
            assert_coherent(&r1, now, &id_a_t1, &id_b_t1, &rs_a_t1, &rs_b_t1);
            cb1.wait();
        }
    });

    let r2 = reloader.clone();
    let sb2 = Arc::clone(&start_barrier);
    let eb2 = Arc::clone(&end_barrier);
    let cb2 = Arc::clone(&check_barrier);
    let t2 = thread::spawn(move || {
        for round in 0..ROUNDS {
            sb2.wait();
            if round % 2 == 0 {
                let _ = r2.reload_if_changed_at(now_u64);
            } else {
                let _ = r2.reload_now_at(now_u64);
            }
            eb2.wait();
            cb2.wait();
        }
    });

    t1.join().expect("join reloader thread 1");
    t2.join().expect("join reloader thread 2");
    stop_writer.store(true, Ordering::Relaxed);
    writer.join().expect("join writer thread");

    assert_coherent(&reloader, now, &id_a, &id_b, &root_serial_a, &root_serial_b);
    assert!(
        reloader.reloads_succeeded() > 0,
        "expected at least one successful reload across concurrent rounds"
    );
}

#[test]
fn change_aware_reload_skips_unchanged_and_preserves_state_on_failure() {
    let td = "rvisor.test";
    let now = 1_750_000_000i64;
    let now_u64 = now as u64;

    let mut ca = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");
    let other_td_ca = TwoLoopAuthority::new(
        "other.domain",
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init other domain CA");

    let id = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).expect("id");
    let leaf_1 = ca
        .issue_leaf(&id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_1");
    let leaf_other_key = ca
        .issue_leaf(&id, now - 55, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_other_key");
    let bundle_1 = ca.trust_bundle_store().current();

    let dir = TempDir::new("change-aware");
    let paths = dir.paths(td);
    write_svid_pem_files(&paths, &leaf_1, &bundle_1).expect("write initial files");

    let loaded = load_svid_from_pem_files_at(&paths, now_u64).expect("initial load");
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded);

    // 1. Unchanged files report Unchanged and do not swap either store.
    let bundle_ptr_0 = reloader.trust_bundle().current();
    let ck_ptr_0 = active_certified_key(reloader.resolver());
    let outcome = reloader
        .reload_if_changed_at(now_u64)
        .expect("unchanged reload_if_changed");
    assert_eq!(outcome, PemReloadOutcome::Unchanged);
    assert!(Arc::ptr_eq(
        &bundle_ptr_0,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_ptr_0,
        &active_certified_key(reloader.resolver())
    ));
    assert_eq!(reloader.reloads_succeeded(), 0);
    assert_eq!(reloader.reloads_failed(), 0);

    // 2a. Changing only the trust bundle file swaps.
    ca.rotate_root(
        now - 30,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("rotate root");
    let bundle_overlap = ca.trust_bundle_store().current();
    assert_eq!(bundle_overlap.anchors().len(), 2);
    fs::write(&paths.trust_bundle, bundle_overlap.to_pem()).expect("update trust_bundle only");

    let outcome = reloader
        .reload_if_changed_at(now_u64)
        .expect("swap on trust_bundle change");
    assert_eq!(outcome, PemReloadOutcome::Swapped(id.clone()));
    let bundle_ptr_1 = reloader.trust_bundle().current();
    let ck_ptr_1 = active_certified_key(reloader.resolver());
    assert!(!Arc::ptr_eq(&bundle_ptr_0, &bundle_ptr_1));
    assert!(!Arc::ptr_eq(&ck_ptr_0, &ck_ptr_1));
    assert_eq!(bundle_ptr_1.anchors().len(), 2);
    assert_eq!(reloader.reloads_succeeded(), 1);
    assert_eq!(
        reloader
            .reload_if_changed_at(now_u64)
            .expect("now unchanged"),
        PemReloadOutcome::Unchanged
    );

    // 2b. Changing only the cert chain file swaps.
    let mut cert_bytes = fs::read(&paths.cert_chain).expect("read cert_chain");
    cert_bytes.push(b'\n');
    fs::write(&paths.cert_chain, &cert_bytes).expect("update cert_chain only");

    let outcome = reloader
        .reload_if_changed_at(now_u64)
        .expect("swap on cert_chain change");
    assert_eq!(outcome, PemReloadOutcome::Swapped(id.clone()));
    let bundle_ptr_2 = reloader.trust_bundle().current();
    let ck_ptr_2 = active_certified_key(reloader.resolver());
    assert!(!Arc::ptr_eq(&bundle_ptr_1, &bundle_ptr_2));
    assert!(!Arc::ptr_eq(&ck_ptr_1, &ck_ptr_2));
    assert_eq!(reloader.reloads_succeeded(), 2);
    assert_eq!(
        reloader
            .reload_if_changed_at(now_u64)
            .expect("now unchanged"),
        PemReloadOutcome::Unchanged
    );

    // 2c. Changing only the private key file swaps.
    let mut key_bytes = fs::read(&paths.private_key).expect("read private_key");
    key_bytes.push(b'\n');
    fs::write(&paths.private_key, &key_bytes).expect("update private_key only");

    let outcome = reloader
        .reload_if_changed_at(now_u64)
        .expect("swap on private_key change");
    assert_eq!(outcome, PemReloadOutcome::Swapped(id.clone()));
    let bundle_ptr_3 = reloader.trust_bundle().current();
    let ck_ptr_3 = active_certified_key(reloader.resolver());
    assert!(!Arc::ptr_eq(&bundle_ptr_2, &bundle_ptr_3));
    assert!(!Arc::ptr_eq(&ck_ptr_2, &ck_ptr_3));
    assert_eq!(reloader.reloads_succeeded(), 3);

    // 2d. Unconditional reload_now updates the remembered digest.
    let leaf_2 = ca
        .issue_leaf(&id, now - 20, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_2");
    write_svid_pem_files(&paths, &leaf_2, &bundle_overlap).expect("write leaf_2");
    let reloaded_id = reloader.reload_now_at(now_u64).expect("reload_now leaf_2");
    assert_eq!(reloaded_id, id);
    let bundle_ptr_4 = reloader.trust_bundle().current();
    let ck_ptr_4 = active_certified_key(reloader.resolver());
    assert_eq!(reloader.reloads_succeeded(), 4);
    assert_eq!(
        reloader
            .reload_if_changed_at(now_u64)
            .expect("unchanged after reload_now"),
        PemReloadOutcome::Unchanged
    );
    assert!(Arc::ptr_eq(
        &bundle_ptr_4,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_ptr_4,
        &active_certified_key(reloader.resolver())
    ));

    // 3. Failed loads (corrupt key, mismatched key, wrong trust domain) leave stores and
    // remembered state untouched.
    fs::write(&paths.private_key, b"corrupt key bytes\n").expect("write corrupt key");
    assert!(matches!(
        reloader.reload_if_changed_at(now_u64),
        Err(PemSvidError::InvalidKey { .. })
    ));
    assert!(Arc::ptr_eq(
        &bundle_ptr_4,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_ptr_4,
        &active_certified_key(reloader.resolver())
    ));

    fs::write(&paths.private_key, leaf_other_key.private_key_pem()).expect("write mismatched key");
    assert!(matches!(
        reloader.reload_if_changed_at(now_u64),
        Err(PemSvidError::KeyCertMismatch { .. })
    ));
    assert!(Arc::ptr_eq(
        &bundle_ptr_4,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_ptr_4,
        &active_certified_key(reloader.resolver())
    ));

    let other_td_id =
        SvidId::from_role("other.domain", &SvidRole::api("us-west", "api-1")).expect("other td id");
    let other_td_leaf = other_td_ca
        .issue_leaf(&other_td_id, now - 15, DEFAULT_LEAF_TTL_SECS)
        .expect("other td leaf");
    let other_td_bundle = other_td_ca.trust_bundle_store().current();
    write_svid_pem_files(&paths, &other_td_leaf, &other_td_bundle).expect("write wrong td files");
    assert!(matches!(
        reloader.reload_if_changed_at(now_u64),
        Err(PemSvidError::TrustDomainMismatch { .. })
    ));
    assert!(Arc::ptr_eq(
        &bundle_ptr_4,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_ptr_4,
        &active_certified_key(reloader.resolver())
    ));
    assert_eq!(reloader.reloads_failed(), 3);
    assert_eq!(reloader.reloads_succeeded(), 4);

    // Restoring exact previous valid files reports Unchanged (remembered state was preserved).
    write_svid_pem_files(&paths, &leaf_2, &bundle_overlap).expect("restore leaf_2");
    assert_eq!(
        reloader
            .reload_if_changed_at(now_u64)
            .expect("restored files match remembered state"),
        PemReloadOutcome::Unchanged
    );
    assert!(Arc::ptr_eq(
        &bundle_ptr_4,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_ptr_4,
        &active_certified_key(reloader.resolver())
    ));

    // Fixing to a new valid leaf after failure swaps cleanly.
    fs::write(&paths.private_key, b"corrupt again\n").expect("corrupt again");
    assert!(reloader.reload_if_changed_at(now_u64).is_err());
    let leaf_3 = ca
        .issue_leaf(&id, now - 10, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_3");
    let serial_3 = ParsedCert::from_der(leaf_3.cert_chain_der[0].as_ref())
        .expect("parse leaf_3")
        .serial;
    write_svid_pem_files(&paths, &leaf_3, &bundle_overlap).expect("write fixed leaf_3");

    let outcome = reloader
        .reload_if_changed_at(now_u64)
        .expect("fixed files swap");
    assert_eq!(outcome, PemReloadOutcome::Swapped(id));
    assert!(!Arc::ptr_eq(
        &bundle_ptr_4,
        &reloader.trust_bundle().current()
    ));
    let ck_ptr_5 = active_certified_key(reloader.resolver());
    assert!(!Arc::ptr_eq(&ck_ptr_4, &ck_ptr_5));
    let active_serial = ParsedCert::from_der(ck_ptr_5.cert[0].as_ref())
        .expect("parse active leaf")
        .serial;
    assert_eq!(active_serial, serial_3);
    assert_eq!(reloader.reloads_succeeded(), 5);
}

#[test]
fn validation_callback_inspects_new_leaf_and_can_refuse_reload() {
    let td = "rvisor.test";
    let now = 1_750_000_000i64;
    let now_u64 = now as u64;

    let mut ca = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");

    let api_id = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).expect("api id");
    let worker_id =
        SvidId::from_role(td, &SvidRole::worker("us-west", "worker-1")).expect("worker id");

    let leaf_1 = ca
        .issue_leaf(&api_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_1");
    let serial_1 = ParsedCert::from_der(leaf_1.cert_chain_der[0].as_ref())
        .expect("parse leaf_1")
        .serial;
    let bundle_1 = ca.trust_bundle_store().current();

    let dir = TempDir::new("validator");
    let paths = dir.paths(td);
    write_svid_pem_files(&paths, &leaf_1, &bundle_1).expect("write leaf_1");
    let loaded = load_svid_from_pem_files_at(&paths, now_u64).expect("load leaf_1");

    let allow = Arc::new(AtomicBool::new(false));
    let seen_serials = Arc::new(Mutex::new(Vec::<(Vec<u8>, usize)>::new()));
    let allow_cb = Arc::clone(&allow);
    let seen_cb = Arc::clone(&seen_serials);

    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded)
        .with_expected_role(SvidRoleKind::Api)
        .with_validator(move |leaf, bundle| {
            let serial = ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
                .expect("parse candidate leaf")
                .serial;
            seen_cb
                .lock()
                .expect("lock seen")
                .push((serial, bundle.anchors().len()));
            if allow_cb.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err("policy refused candidate leaf".to_owned())
            }
        });

    // 1. with_expected_role runs BEFORE the validation callback.
    let worker_leaf = ca
        .issue_leaf(&worker_id, now - 40, DEFAULT_LEAF_TTL_SECS)
        .expect("worker leaf");
    write_svid_pem_files(&paths, &worker_leaf, &bundle_1).expect("write worker leaf");
    let role_err = reloader
        .reload_now_at(now_u64)
        .expect_err("wrong role must fail");
    assert!(matches!(role_err, PemSvidError::ReloadFailed(_)));
    assert!(
        seen_serials.lock().expect("lock seen").is_empty(),
        "with_expected_role must reject before validator callback runs"
    );

    // 2. Refusing callback leaves both stores untouched and surfaces its message.
    ca.rotate_root(
        now - 30,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("rotate root");
    let bundle_2 = ca.trust_bundle_store().current();
    let leaf_2 = ca
        .issue_leaf(&api_id, now - 20, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_2");
    let serial_2 = ParsedCert::from_der(leaf_2.cert_chain_der[0].as_ref())
        .expect("parse leaf_2")
        .serial;
    assert_ne!(serial_1, serial_2);
    write_svid_pem_files(&paths, &leaf_2, &bundle_2).expect("write leaf_2 + bundle_2");

    let bundle_before = reloader.trust_bundle().current();
    let ck_before = active_certified_key(reloader.resolver());
    let err = reloader
        .reload_if_changed_at(now_u64)
        .expect_err("refusing callback must fail reload");
    match err {
        PemSvidError::ReloadFailed(msg) => {
            assert!(
                msg.contains("policy refused candidate leaf"),
                "unexpected refusal message: {msg}"
            );
        }
        other => panic!("expected ReloadFailed, got {other:?}"),
    }
    assert!(Arc::ptr_eq(
        &bundle_before,
        &reloader.trust_bundle().current()
    ));
    assert!(Arc::ptr_eq(
        &ck_before,
        &active_certified_key(reloader.resolver())
    ));
    assert_eq!(reloader.reloads_succeeded(), 0);
    assert_eq!(reloader.reloads_failed(), 2);

    // Callback received the NEW leaf and NEW bundle, not the old ones.
    {
        let seen = seen_serials.lock().expect("lock seen");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0], (serial_2.clone(), 2));
    }

    // 3. Accepting callback swaps both stores (and remembered digest was not poisoned by refusal).
    allow.store(true, Ordering::SeqCst);
    let outcome = reloader
        .reload_if_changed_at(now_u64)
        .expect("accepting callback must swap");
    assert_eq!(outcome, PemReloadOutcome::Swapped(api_id));
    assert!(!Arc::ptr_eq(
        &bundle_before,
        &reloader.trust_bundle().current()
    ));
    let ck_after = active_certified_key(reloader.resolver());
    assert!(!Arc::ptr_eq(&ck_before, &ck_after));
    let active_serial = ParsedCert::from_der(ck_after.cert[0].as_ref())
        .expect("parse active leaf")
        .serial;
    assert_eq!(active_serial, serial_2);
    assert_eq!(reloader.trust_bundle().current().anchors().len(), 2);
    assert_eq!(reloader.reloads_succeeded(), 1);

    let seen = seen_serials.lock().expect("lock seen");
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], (serial_2, 2));
}
