#![forbid(unsafe_code)]

//! End-to-end black-box CLI tests for `rvisor-worker-pager --peer-listen` and
//! `--peer-addr-file` over both plaintext TCP and `rvisor-infra-svid` mTLS 1.3.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rustls_pki_types::ServerName;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_client_config, now_unix_secs,
};
use rvisor_worker_pager::peer::{PeerStreamClient, PeerTransferToken};
use rvisor_worker_pager::{PagerError, build_peer_stream_mtls_configs, load_svid_from_pem_files};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-east-1";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rv-pager-peer-cli-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create unique temp dir");
        Self(dir)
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
    bundle_ders: &[Vec<u8>],
) -> (PathBuf, PathBuf, PathBuf) {
    let cert_path = dir.join(format!("{prefix}.crt.pem"));
    let key_path = dir.join(format!("{prefix}.key.pem"));
    let bundle_path = dir.join(format!("{prefix}.bundle.pem"));

    let mut cert_pem = String::new();
    for cert in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    fs::write(&cert_path, cert_pem).expect("write cert pem");
    fs::write(
        &key_path,
        encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
    )
    .expect("write key pem");

    let mut bundle_pem = String::new();
    for anchor in bundle_ders {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", anchor));
    }
    fs::write(&bundle_path, bundle_pem).expect("write bundle pem");
    (cert_path, key_path, bundle_path)
}

fn wait_socket_addr_file(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for addr file {}",
            path.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cli_peer_listen_validates_args_and_serves_plaintext() {
    let tmp = TempDir::new("plaintext");
    let cache_dir = tmp.join("cache");
    let peer_addr_file = tmp.join("peer.addr");

    // --peer-addr-file without --peer-listen fails closed.
    let bad_missing = Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--peer-addr-file",
            peer_addr_file.to_str().unwrap(),
        ])
        .output()
        .expect("run pager with --peer-addr-file only");
    assert!(
        !bad_missing.status.success(),
        "--peer-addr-file without --peer-listen must fail"
    );

    // Invalid --peer-listen address fails closed.
    let bad_addr = Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--peer-listen",
            "not-a-socket-addr",
        ])
        .output()
        .expect("run pager with invalid --peer-listen");
    assert!(
        !bad_addr.status.success(),
        "invalid --peer-listen must fail"
    );

    // Valid plaintext --peer-listen + --peer-addr-file accepts RVPM requests.
    let _daemon = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
            .args([
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--peer-listen",
                "127.0.0.1:0",
                "--peer-addr-file",
                peer_addr_file.to_str().unwrap(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn plaintext pager with --peer-listen"),
    ));
    let peer_addr = wait_socket_addr_file(&peer_addr_file);

    let client = PeerStreamClient::new(peer_addr).with_timeout(Duration::from_secs(5));
    let err = client
        .release(7, "unknown-transfer", &PeerTransferToken::new([0x11; 32]))
        .expect_err("unknown transfer key must return Unauthorized (no existence oracle)");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected structured RVPM Unauthorized on plaintext --peer-listen, got {err:?}"
    );
}

#[test]
fn cli_peer_listen_enforces_svid_mtls_worker_policy() {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let bundle_store = auth.trust_bundle_store();
    let bundle_ders: Vec<Vec<u8>> = bundle_store
        .current()
        .anchors()
        .iter()
        .map(|a| a.raw_der.clone())
        .collect();

    let server_worker_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                TRUST_DOMAIN,
                &SvidRole::Worker {
                    region: REGION.into(),
                    id: "worker-src".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue server worker leaf");
    let client_worker_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                TRUST_DOMAIN,
                &SvidRole::Worker {
                    region: REGION.into(),
                    id: "worker-dst".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue client worker leaf");
    let wrong_role_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                TRUST_DOMAIN,
                &SvidRole::Api {
                    region: REGION.into(),
                    id: "api-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue wrong-role api leaf");
    let wrong_region_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                TRUST_DOMAIN,
                &SvidRole::Worker {
                    region: "eu-west-1".into(),
                    id: "worker-eu".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue wrong-region worker leaf");

    let tmp = TempDir::new("mtls");
    let cache_dir = tmp.join("cache");
    let peer_addr_file = tmp.join("peer.addr");
    let pem_dir = tmp.join("pems");
    fs::create_dir_all(&pem_dir).unwrap();
    let (cert_pem, key_pem, bundle_pem) =
        write_svid_pems(&pem_dir, "pager", &server_worker_leaf, &bundle_ders);

    let _daemon = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
            .args([
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--peer-listen",
                "127.0.0.1:0",
                "--peer-addr-file",
                peer_addr_file.to_str().unwrap(),
                "--tls-cert",
                cert_pem.to_str().unwrap(),
                "--tls-key",
                key_pem.to_str().unwrap(),
                "--tls-trust-bundle",
                bundle_pem.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mTLS pager with --peer-listen"),
    ));
    let peer_addr = wait_socket_addr_file(&peer_addr_file);

    // 1. Authorized Worker SVID in matching (trust_domain, region) completes TLS 1.3 + RVPM.
    let worker_resolver = Arc::new(RotatingSvidStore::new(&client_worker_leaf).unwrap());
    let (_, worker_client_tls) =
        build_peer_stream_mtls_configs(worker_resolver, bundle_store.clone(), TRUST_DOMAIN, REGION)
            .expect("build worker peer mTLS client config");
    let sni = ServerName::try_from("pager-peer.rvisor.internal").unwrap();
    let ok_client = PeerStreamClient::new(peer_addr)
        .with_timeout(Duration::from_secs(5))
        .with_tls_config(sni.clone(), worker_client_tls);
    let err = ok_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x22; 32]))
        .expect_err("authorized worker reaches RVPM handler and gets Unauthorized for unknown key");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected structured RVPM Unauthorized over mTLS, got {err:?}"
    );

    // 2. Wrong role (Api SVID in same region) must be rejected during TLS 1.3 handshake.
    let api_resolver = Arc::new(RotatingSvidStore::new(&wrong_role_leaf).unwrap());
    let api_client_tls = build_mtls_client_config(
        api_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]),
    )
    .expect("build api client tls");
    let bad_role_client = PeerStreamClient::new(peer_addr)
        .with_timeout(Duration::from_secs(5))
        .with_tls_config(sni.clone(), api_client_tls);
    let err = bad_role_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x22; 32]))
        .expect_err("wrong-role SVID must be rejected");
    assert!(
        matches!(err, PagerError::Io(_)),
        "wrong-role SVID must fail TLS handshake with Io error before RVPM handler, got {err:?}"
    );

    // 3. Wrong region (Worker SVID in eu-west-1) must be rejected during TLS 1.3 handshake.
    let eu_resolver = Arc::new(RotatingSvidStore::new(&wrong_region_leaf).unwrap());
    let eu_client_tls = build_mtls_client_config(
        eu_resolver,
        bundle_store,
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]),
    )
    .expect("build eu client tls");
    let bad_region_client = PeerStreamClient::new(peer_addr)
        .with_timeout(Duration::from_secs(5))
        .with_tls_config(sni, eu_client_tls);
    let err = bad_region_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x22; 32]))
        .expect_err("wrong-region SVID must be rejected");
    assert!(
        matches!(err, PagerError::Io(_)),
        "wrong-region SVID must fail TLS handshake with Io error before RVPM handler, got {err:?}"
    );

    // 4. Plaintext client against mTLS --peer-listen must fail before reaching RVPM handler.
    let plain_client = PeerStreamClient::new(peer_addr).with_timeout(Duration::from_secs(5));
    let err = plain_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x22; 32]))
        .expect_err("plaintext client against mTLS peer server must fail");
    assert!(
        matches!(err, PagerError::Io(_)),
        "plaintext client must fail TLS handshake with Io error before RVPM handler, got {err:?}"
    );
}

#[test]
fn cli_pager_peer_listen_mtls_live_pem_hot_reload_survives_bad_write_and_root_rotation() {
    let dir = TempDir::new("mtls-live-reload");
    let now = now_unix_secs();
    let mut authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority");

    let server_worker_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-reload-srv")).unwrap();
    let client_worker_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-reload-cli")).unwrap();
    let wrong_worker_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-other")).unwrap();

    // Generation 1 credentials (Root G1).
    let srv_leaf_g1 = authority
        .issue_leaf(&server_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let cli_leaf_g1 = authority
        .issue_leaf(&client_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let g1_bundle = authority.trust_bundle_store().current();
    let g1_bundle_ders: Vec<Vec<u8>> = g1_bundle
        .anchors()
        .iter()
        .map(|a| a.raw_der.clone())
        .collect();
    let g1_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&cli_leaf_g1).unwrap()),
        TrustBundleStore::new((*g1_bundle).clone()),
        PeerPolicy::exact(server_worker_id.clone()),
    )
    .expect("build G1 client TLS");

    let (cert_pem, key_pem, bundle_pem) =
        write_svid_pems(&dir.0, "pager", &srv_leaf_g1, &g1_bundle_ders);

    // Direct API checks: Duration::ZERO rejected; wrong-identity reload rejected fail-closed.
    let direct_mat =
        load_svid_from_pem_files(&cert_pem, &key_pem, &bundle_pem, TRUST_DOMAIN).unwrap();
    assert!(
        direct_mat
            .spawn_pem_reloader(
                cert_pem.clone(),
                key_pem.clone(),
                bundle_pem.clone(),
                Duration::ZERO,
            )
            .is_err(),
        "Duration::ZERO reload interval must fail closed"
    );
    let wrong_leaf_check = authority
        .issue_leaf(&wrong_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let (wc, wk, wb) = write_svid_pems(&dir.0, "wrong-check", &wrong_leaf_check, &g1_bundle_ders);
    assert!(
        direct_mat.reload_from_pem_files(&wc, &wk, &wb).is_err(),
        "reload_from_pem_files must reject changed SPIFFE identity"
    );
    let cache_dir = dir.join("cache");
    let peer_addr_file = dir.join("peer.addr");

    // Partial TLS (--tls-reload-interval-ms alone) must fail closed.
    let bad_status = Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
        .args([
            "--cache-dir",
            cache_dir.to_str().unwrap(),
            "--tls-reload-interval-ms",
            "50",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run pager with partial tls");
    assert!(
        !bad_status.success(),
        "--tls-reload-interval-ms without required --tls-* flags must fail closed"
    );

    let _pager = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
            .args([
                "--cache-dir",
                cache_dir.to_str().unwrap(),
                "--peer-listen",
                "127.0.0.1:0",
                "--peer-addr-file",
                peer_addr_file.to_str().unwrap(),
                "--tls-cert",
                cert_pem.to_str().unwrap(),
                "--tls-key",
                key_pem.to_str().unwrap(),
                "--tls-trust-bundle",
                bundle_pem.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
                "--tls-reload-interval-ms",
                "25",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mTLS pager with --peer-listen and hot-reload"),
    ));
    let peer_addr = wait_socket_addr_file(&peer_addr_file);
    let sni = ServerName::try_from("pager-peer.rvisor.internal").unwrap();

    let g1_client = PeerStreamClient::new(peer_addr)
        .with_timeout(Duration::from_secs(2))
        .with_tls_config(sni.clone(), g1_client_tls);

    // 1. G1 client completes TLS 1.3 handshake and reaches RVPM handler (structured Unauthorized).
    let err = g1_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x33; 32]))
        .expect_err("unknown transfer returns structured Unauthorized");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected structured Unauthorized under G1, got {err:?}"
    );

    // 2. Corrupt key write + wrong SPIFFE identity write must fail safe (G1 stays active).
    let saved_key = fs::read(&key_pem).unwrap();
    fs::write(
        &key_pem,
        "-----BEGIN PRIVATE KEY-----\ncorrupt\n-----END PRIVATE KEY-----\n",
    )
    .unwrap();
    thread::sleep(Duration::from_millis(80));
    let err = g1_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x33; 32]))
        .expect_err("G1 stays active after corrupt key write");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected structured Unauthorized after corrupt write, got {err:?}"
    );
    fs::write(&key_pem, &saved_key).unwrap();

    let wrong_leaf = authority
        .issue_leaf(&wrong_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let _ = write_svid_pems(&dir.0, "pager", &wrong_leaf, &g1_bundle_ders);
    thread::sleep(Duration::from_millis(80));
    let err = g1_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x33; 32]))
        .expect_err("G1 stays active after wrong SPIFFE ID write");
    assert!(
        matches!(err, PagerError::Unauthorized(_)),
        "expected structured Unauthorized after wrong identity write, got {err:?}"
    );

    // 3. Full Loop 1 Root CA rotation + Loop 2 leaf renewal + G1 retirement without restart.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();
    let srv_leaf_g2 = authority
        .issue_leaf(&server_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let cli_leaf_g2 = authority
        .issue_leaf(&client_worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    authority.retire_previous_root();

    let g2_bundle = authority.trust_bundle_store().current();
    assert_eq!(g2_bundle.anchors().len(), 1, "only G2 root remains");
    let g2_bundle_ders: Vec<Vec<u8>> = g2_bundle
        .anchors()
        .iter()
        .map(|a| a.raw_der.clone())
        .collect();
    let g2_client_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&cli_leaf_g2).unwrap()),
        TrustBundleStore::new((*g2_bundle).clone()),
        PeerPolicy::exact(server_worker_id),
    )
    .expect("build G2 client TLS");
    let g2_client = PeerStreamClient::new(peer_addr)
        .with_timeout(Duration::from_secs(2))
        .with_tls_config(sni, g2_client_tls);

    let _ = write_svid_pems(&dir.0, "pager", &srv_leaf_g2, &g2_bundle_ders);

    // Poll until the running pager hot-reloads G2 (reaches RVPM Unauthorized instead of Io error).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match g2_client.release(42, "unknown-transfer", &PeerTransferToken::new([0x33; 32])) {
            Err(PagerError::Unauthorized(_)) => break,
            _ if Instant::now() < deadline => thread::sleep(Duration::from_millis(30)),
            other => panic!("G2 client did not reach RVPM handler after hot-reload: {other:?}"),
        }
    }

    // Retired G1 client must now fail TLS 1.3 handshake with Io error before RVPM handler.
    let err = g1_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x33; 32]))
        .expect_err("retired G1 client must be rejected after G2 trust-bundle hot-reload");
    assert!(
        matches!(err, PagerError::Io(_)),
        "expected TLS Io rejection for retired G1 client, got {err:?}"
    );
}
