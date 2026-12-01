#![forbid(unsafe_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpAcceptor,
    MtlsTcpConnector, ParsedCert, PeerPolicy, PemSvidError, PemSvidReloader, SvidId, SvidPemPaths,
    SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    load_svid_from_pem_files, load_svid_from_pem_files_at, now_unix_secs, write_svid_pem_files,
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
