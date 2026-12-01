#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, MtlsTcpAcceptor,
    MtlsTcpConnector, ParsedCert, PeerPolicy, PemSvidReloader, SvidId, SvidPemPaths, SvidRole,
    SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    load_svid_from_pem_files, now_unix_secs, spawn_sighup_reloader_with_hook, write_svid_pem_files,
};

static TMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-svid-sighup-{prefix}-{}-{seq}",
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn handshake_server_leaf_serial(
    acceptor: &MtlsTcpAcceptor,
    connector: &MtlsTcpConnector,
) -> Vec<u8> {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let acceptor = acceptor.clone();

    let server_thread = thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accept tcp");
        let mut tls = acceptor.accept(tcp).expect("server mTLS handshake");
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).expect("server read");
        assert_eq!(&buf, b"ping");
        tls.write_all(b"pong").expect("server write");
        tls.flush().expect("server flush");
    });

    let mut client_tls = connector
        .connect(addr, "rvisor-sighup.internal")
        .expect("client mTLS handshake");
    client_tls.write_all(b"ping").expect("client write");
    client_tls.flush().expect("client flush");
    let mut reply = [0u8; 4];
    client_tls.read_exact(&mut reply).expect("client read");
    assert_eq!(&reply, b"pong");

    let (client_conn, _sock) = client_tls.into_inner();
    let peer_certs = client_conn
        .peer_certificates()
        .expect("server peer certificates");
    let serial = ParsedCert::from_der(peer_certs[0].as_ref())
        .expect("parse presented server leaf")
        .serial;
    server_thread.join().expect("join server thread");
    serial
}

/// Isolated integration test binary containing only this SIGHUP test so raising `SIGHUP` to our
/// own process cannot interfere with any other test.
#[test]
fn sighup_triggers_live_pem_hot_reload_and_preserves_state_on_failure() {
    let td = "rvisor.sighup";
    let now = now_unix_secs();
    let ca = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");

    let server_id = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).expect("server id");
    let client_id =
        SvidId::from_role(td, &SvidRole::worker("us-west", "worker-1")).expect("client id");

    let server_leaf_1 = ca
        .issue_leaf(&server_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 1");
    let client_leaf = ca
        .issue_leaf(&client_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("client leaf");
    let bundle = ca.trust_bundle_store().current();

    let serial_1 = ParsedCert::from_der(server_leaf_1.cert_chain_der[0].as_ref())
        .expect("parse leaf 1")
        .serial;

    let server_dir = TempDir::new("srv");
    let client_dir = TempDir::new("cli");
    let server_paths = server_dir.paths(td);
    let client_paths = client_dir.paths(td);
    write_svid_pem_files(&server_paths, &server_leaf_1, &bundle).expect("write server 1");
    write_svid_pem_files(&client_paths, &client_leaf, &bundle).expect("write client");

    let loaded_server = load_svid_from_pem_files(&server_paths).expect("load server");
    let loaded_client = load_svid_from_pem_files(&client_paths).expect("load client");

    let reloader = PemSvidReloader::from_loaded(server_paths.clone(), &loaded_server)
        .with_expected_role(SvidRoleKind::Api);

    let server_cfg = build_mtls_server_config(
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
        PeerPolicy::roles_in_region(td, "us-west", [SvidRoleKind::Worker]),
    )
    .expect("server cfg");
    let client_cfg = build_mtls_client_config(
        Arc::clone(&loaded_client.resolver),
        loaded_client.trust_bundle.clone(),
        PeerPolicy::roles_in_region(td, "us-west", [SvidRoleKind::Api]),
    )
    .expect("client cfg");

    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let connector = MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(Duration::from_secs(5))
        .with_handshake_timeout(Duration::from_secs(5));

    // Register SIGHUP reloader BEFORE raising SIGHUP.
    let (tx, rx) = mpsc::channel::<Result<SvidId, String>>();
    let handle = spawn_sighup_reloader_with_hook(reloader.clone(), move |res| {
        let mapped = res.cloned().map_err(|e| e.to_string());
        let _ = tx.send(mapped);
    })
    .expect("spawn sighup reloader");

    // 1. Baseline handshake presents serial_1.
    assert_eq!(
        handshake_server_leaf_serial(&acceptor, &connector),
        serial_1
    );

    // 2. Write corrupt PEM and send SIGHUP -> reload fails, previous leaf stays active.
    fs::write(&server_paths.cert_chain, b"corrupt pem\n").expect("write corrupt pem");
    signal_hook::low_level::raise(signal_hook::consts::SIGHUP).expect("raise SIGHUP #1");

    let event_1 = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive SIGHUP #1 event");
    assert!(event_1.is_err(), "expected failed reload on corrupt PEM");
    assert_eq!(reloader.reloads_failed(), 1);
    assert_eq!(reloader.reloads_succeeded(), 0);
    assert_eq!(
        handshake_server_leaf_serial(&acceptor, &connector),
        serial_1
    );

    // 3. Write fresh rotated leaf #2 and send SIGHUP -> reload succeeds, live listener serves serial_2.
    let server_leaf_2 = ca
        .issue_leaf(&server_id, now - 15, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 2");
    let serial_2 = ParsedCert::from_der(server_leaf_2.cert_chain_der[0].as_ref())
        .expect("parse leaf 2")
        .serial;
    assert_ne!(serial_1, serial_2);

    write_svid_pem_files(&server_paths, &server_leaf_2, &bundle).expect("write server 2");
    signal_hook::low_level::raise(signal_hook::consts::SIGHUP).expect("raise SIGHUP #2");

    let event_2 = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("receive SIGHUP #2 event");
    assert_eq!(event_2.expect("expected ok reload"), server_id);
    assert_eq!(reloader.reloads_succeeded(), 1);
    assert_eq!(reloader.reloads_failed(), 1);
    assert_eq!(
        handshake_server_leaf_serial(&acceptor, &connector),
        serial_2
    );

    // 4. Explicit stop / RAII drop exits immediately without hanging.
    handle.stop();
}
