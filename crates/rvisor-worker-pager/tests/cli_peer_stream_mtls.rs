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

    // Retired G1 client must now be rejected with Io error before RVPM handler.
    let err = g1_client
        .release(42, "unknown-transfer", &PeerTransferToken::new([0x33; 32]))
        .expect_err("retired G1 client must be rejected after G2 trust-bundle hot-reload");
    assert!(
        matches!(err, PagerError::Io(_)),
        "expected TLS Io rejection for retired G1 client, got {err:?}"
    );
}

#[cfg(unix)]
mod sighup_tests {
    use super::*;
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread::JoinHandle;

    use rustls::{ServerConfig, ServerConnection, StreamOwned};
    use rvisor_infra_svid::build_mtls_server_config;
    use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};
    use rvisor_warden_volume::{
        VolumeFrameHeader, VolumeMessage, VolumeRequest, VolumeRequestEnvelope, VolumeResponse,
        WireVolumeError,
    };
    use rvisor_worker_pager::{PagerAdminClient, PagerClient};

    fn atomic_write_pem(path: &Path, content: &str) {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp-{}-{seq}", std::process::id()));
        fs::write(&tmp, content).expect("write temp pem file");
        fs::rename(&tmp, path).expect("atomic rename pem file");
    }

    fn write_svid_pems_atomic(
        cert_path: &Path,
        key_path: &Path,
        bundle_path: &Path,
        leaf: &LeafSvid,
        bundle_ders: &[Vec<u8>],
    ) {
        let mut cert_pem = String::new();
        for cert in &leaf.cert_chain_der {
            cert_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
        }
        atomic_write_pem(cert_path, &cert_pem);
        atomic_write_pem(
            key_path,
            &encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
        );
        let mut bundle_pem = String::new();
        for anchor in bundle_ders {
            bundle_pem.push_str(&encode_pem("CERTIFICATE", anchor));
        }
        atomic_write_pem(bundle_path, &bundle_pem);
    }

    fn send_sighup(child: &Child) {
        let status = Command::new("kill")
            .args(["-HUP", &child.id().to_string()])
            .status()
            .expect("invoke kill -HUP");
        assert!(status.success(), "kill -HUP failed: {status}");
    }

    fn wait_stderr_occurrences(
        stderr_path: &Path,
        needle: &str,
        min_count: usize,
        timeout: Duration,
    ) {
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

    struct MockMtlsVolumeServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handshakes: Arc<AtomicU64>,
        join: Option<JoinHandle<()>>,
    }

    impl MockMtlsVolumeServer {
        fn start(tls_cfg: Arc<ServerConfig>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock volume listener");
            let addr = listener.local_addr().expect("mock volume local_addr");
            listener.set_nonblocking(true).expect("set nonblocking");
            let stop = Arc::new(AtomicBool::new(false));
            let handshakes = Arc::new(AtomicU64::new(0));
            let stop_bg = Arc::clone(&stop);
            let handshakes_bg = Arc::clone(&handshakes);
            let join = thread::spawn(move || {
                while !stop_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut tcp, _)) => {
                            let _ = tcp.set_nonblocking(false);
                            let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
                            let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));
                            let cfg = Arc::clone(&tls_cfg);
                            let stop_conn = Arc::clone(&stop_bg);
                            let handshakes_conn = Arc::clone(&handshakes_bg);
                            thread::spawn(move || {
                                let Ok(mut conn) = ServerConnection::new(cfg) else {
                                    return;
                                };
                                while conn.is_handshaking() {
                                    if stop_conn.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    match conn.complete_io(&mut tcp) {
                                        Ok(_) => {}
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                ErrorKind::WouldBlock
                                                    | ErrorKind::TimedOut
                                                    | ErrorKind::Interrupted
                                            ) =>
                                        {
                                            continue;
                                        }
                                        Err(_) => return,
                                    }
                                }
                                handshakes_conn.fetch_add(1, Ordering::Release);
                                let mut stream = StreamOwned::new(conn, tcp);
                                // Serve a single request per connection and close cleanly so every
                                // subsequent volume relay RPC forces a fresh mTLS handshake against
                                // the current server & client SVID credentials.
                                while !stop_conn.load(Ordering::Relaxed) {
                                    let mut hdr_buf = [0u8; VolumeFrameHeader::WIRE_LEN];
                                    match stream.read_exact(&mut hdr_buf) {
                                        Ok(()) => {}
                                        Err(e)
                                            if matches!(
                                                e.kind(),
                                                ErrorKind::WouldBlock | ErrorKind::TimedOut
                                            ) =>
                                        {
                                            continue;
                                        }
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
                                    let reply = match msg {
                                        VolumeMessage::Hello { max_version, .. } => {
                                            VolumeMessage::HelloAck {
                                                negotiated_version: max_version,
                                            }
                                        }
                                        VolumeMessage::Request(VolumeRequestEnvelope {
                                            request: VolumeRequest::OpenSession { .. },
                                            ..
                                        }) => VolumeMessage::Response(Ok(
                                            VolumeResponse::SessionOpened {
                                                session_id: 42,
                                                leader_term: LeaderTerm(1),
                                                revoked_leases: Vec::new(),
                                            },
                                        )),
                                        other => VolumeMessage::Response(Err(WireVolumeError {
                                            code: 20,
                                            message: format!("unexpected request: {other:?}"),
                                        })),
                                    };
                                    let encoded = reply
                                        .encode_frame(hdr.correlation_id)
                                        .expect("encode reply");
                                    if stream.write_all(&encoded).is_err()
                                        || stream.flush().is_err()
                                    {
                                        return;
                                    }
                                    stream.conn.send_close_notify();
                                    let _ = stream.conn.complete_io(&mut stream.sock);
                                    return;
                                }
                            });
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                stop,
                handshakes,
                join: Some(join),
            }
        }

        fn handshakes(&self) -> u64 {
            self.handshakes.load(Ordering::Acquire)
        }
    }

    impl Drop for MockMtlsVolumeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }

    fn wait_path_exists(path: &Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {}",
                path.display()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn encode_open_session_frame(seq: u64, volume_id: u64, job_id: JobId) -> Vec<u8> {
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq,
            request: VolumeRequest::OpenSession {
                volume_id,
                tenant_id: 0,
                job_id,
                placement_epoch: PlacementEpoch(1),
                client_instance: 0,
                held_leases: Vec::new(),
            },
        })
        .encode_frame(seq)
        .expect("encode OpenSession")
    }

    #[test]
    fn cli_pager_mtls_sighup_rotation_peer_and_volume_relay() {
        let dir = TempDir::new("sighup");
        let now = now_unix_secs();
        let mut authority = TwoLoopAuthority::new(
            TRUST_DOMAIN,
            now,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .expect("bootstrap authority");

        let pager_svid =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "pager-sighup")).unwrap();
        let peer_cli_svid =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "peer-cli-sighup")).unwrap();
        let vol_svid =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-sighup", "node-1"))
                .unwrap();
        let wrong_svid =
            SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "pager-wrong")).unwrap();

        // Generation 1 credentials.
        let pager_leaf_g1 = authority
            .issue_leaf(&pager_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let peer_cli_leaf_g1 = authority
            .issue_leaf(&peer_cli_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let vol_leaf_g1 = authority
            .issue_leaf(&vol_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let g1_bundle = authority.trust_bundle_store().current();
        let g1_bundle_ders: Vec<Vec<u8>> = g1_bundle
            .anchors()
            .iter()
            .map(|a| a.raw_der.clone())
            .collect();

        // Start in-process mTLS RVVM server backed by hot-swappable G1 -> G2 stores.
        let vol_resolver = Arc::new(RotatingSvidStore::new(&vol_leaf_g1).unwrap());
        let vol_trust_bundle = TrustBundleStore::new((*g1_bundle).clone());
        let vol_server_tls = build_mtls_server_config(
            Arc::clone(&vol_resolver),
            vol_trust_bundle.clone(),
            PeerPolicy::exact(pager_svid.clone()),
        )
        .expect("build mock volume server TLS");
        let vol_srv = MockMtlsVolumeServer::start(vol_server_tls);

        let (cert_pem, key_pem, bundle_pem) =
            write_svid_pems(&dir.0, "pager", &pager_leaf_g1, &g1_bundle_ders);

        let cache_dir = dir.join("c");
        let sock_path = dir.join("p.sock");
        let admin_sock = dir.join("a.sock");
        let peer_addr_file = dir.join("peer.addr");
        let stderr_file = dir.join("pager.stderr");

        let stderr_handle = fs::File::create(&stderr_file).expect("create stderr file");
        let mut pager_guard = ChildGuard(Some(
            Command::new(env!("CARGO_BIN_EXE_rvisor-worker-pager"))
                .args([
                    "--cache-dir",
                    cache_dir.to_str().unwrap(),
                    "--socket",
                    sock_path.to_str().unwrap(),
                    "--admin-socket",
                    admin_sock.to_str().unwrap(),
                    "--peer-listen",
                    "127.0.0.1:0",
                    "--peer-addr-file",
                    peer_addr_file.to_str().unwrap(),
                    "--volume-addr",
                    &vol_srv.addr.to_string(),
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
                    "--tls-volume-cluster",
                    "vol-sighup",
                    "--tls-reload-interval-ms",
                    "0",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(stderr_handle))
                .spawn()
                .expect("spawn mTLS pager with --tls-reload-interval-ms 0"),
        ));

        let peer_addr = wait_socket_addr_file(&peer_addr_file);
        wait_path_exists(&sock_path, Duration::from_secs(10));
        wait_path_exists(&admin_sock, Duration::from_secs(10));

        // Register a sandbox allowed to access volume 77 and connect a PagerClient.
        let job_id = JobId::new(1, 77);
        let mut admin = PagerAdminClient::connect(&admin_sock).expect("connect admin");
        admin
            .register_sandbox(job_id, 1, PlacementEpoch(1), &[77])
            .expect("register sandbox");
        let mut pager_cli =
            PagerClient::connect_unix(job_id, &sock_path).expect("connect pager unix");

        let sni = ServerName::try_from("pager-peer.rvisor.internal").unwrap();
        let g1_peer_tls = build_mtls_client_config(
            Arc::new(RotatingSvidStore::new(&peer_cli_leaf_g1).unwrap()),
            TrustBundleStore::new((*g1_bundle).clone()),
            PeerPolicy::exact(pager_svid.clone()),
        )
        .expect("build G1 peer client TLS");
        let g1_peer_client = PeerStreamClient::new(peer_addr)
            .with_timeout(Duration::from_secs(2))
            .with_tls_config(sni.clone(), g1_peer_tls);

        // 1. G1 inbound PeerStreamServer + outbound SocketVolumeRelayBackend both work.
        assert!(matches!(
            g1_peer_client.release(42, "unknown", &PeerTransferToken::new([0x44; 32])),
            Err(PagerError::Unauthorized(_))
        ));
        let open_reply_g1 = pager_cli
            .volume_relay_call(77, 1, &encode_open_session_frame(1, 77, job_id))
            .expect("G1 outbound volume relay must succeed");
        let (_, msg_g1) = VolumeMessage::decode_frame(&open_reply_g1).expect("decode G1 reply");
        assert!(matches!(
            msg_g1,
            VolumeMessage::Response(Ok(VolumeResponse::SessionOpened { session_id: 42, .. }))
        ));
        assert_eq!(
            vol_srv.handshakes(),
            1,
            "initial G1 volume relay RPC must complete 1 mTLS handshake"
        );

        // 2. Rotate Root CA + issue G2 leaves + retire G1 root.
        authority
            .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
            .unwrap();
        let pager_leaf_g2 = authority
            .issue_leaf(&pager_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let peer_cli_leaf_g2 = authority
            .issue_leaf(&peer_cli_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let vol_leaf_g2 = authority
            .issue_leaf(&vol_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        authority.retire_previous_root();

        let g2_bundle = authority.trust_bundle_store().current();
        assert_eq!(g2_bundle.anchors().len(), 1, "only G2 root remains");
        let g2_bundle_ders: Vec<Vec<u8>> = g2_bundle
            .anchors()
            .iter()
            .map(|a| a.raw_der.clone())
            .collect();

        // Switch mock volume server to G2-only, atomically write pager G2 PEMs, send SIGHUP.
        vol_trust_bundle.update((*g2_bundle).clone());
        vol_resolver.update(&vol_leaf_g2).unwrap();
        write_svid_pems_atomic(
            &cert_pem,
            &key_pem,
            &bundle_pem,
            &pager_leaf_g2,
            &g2_bundle_ders,
        );

        send_sighup(pager_guard.0.as_ref().expect("pager child"));
        wait_stderr_occurrences(
            &stderr_file,
            "reloaded SVID PEM on SIGHUP",
            1,
            Duration::from_secs(5),
        );
        assert!(
            pager_guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
                .is_none(),
            "pager must stay alive after SIGHUP"
        );

        let g2_peer_tls = build_mtls_client_config(
            Arc::new(RotatingSvidStore::new(&peer_cli_leaf_g2).unwrap()),
            TrustBundleStore::new((*g2_bundle).clone()),
            PeerPolicy::exact(pager_svid),
        )
        .expect("build G2 peer client TLS");
        let g2_peer_client = PeerStreamClient::new(peer_addr)
            .with_timeout(Duration::from_secs(2))
            .with_tls_config(sni, g2_peer_tls);

        // Both inbound PeerStreamServer and outbound SocketVolumeRelayBackend switch to G2!
        assert!(matches!(
            g2_peer_client.release(42, "unknown", &PeerTransferToken::new([0x44; 32])),
            Err(PagerError::Unauthorized(_))
        ));
        assert!(
            matches!(
                g1_peer_client.release(42, "unknown", &PeerTransferToken::new([0x44; 32])),
                Err(PagerError::Io(_))
            ),
            "retired G1 peer client must be rejected after SIGHUP rotation to G2"
        );

        let hello_frame = |corr_id: u64| -> Vec<u8> {
            VolumeMessage::Hello {
                min_version: 2,
                max_version: 2,
            }
            .encode_frame(corr_id)
            .expect("encode Hello frame")
        };

        let hello_reply_g2 = pager_cli
            .volume_relay_call(77, 2, &hello_frame(2))
            .expect("G2 outbound volume relay must succeed after SIGHUP");
        let (_, msg_g2) = VolumeMessage::decode_frame(&hello_reply_g2).expect("decode G2 reply");
        assert!(matches!(
            msg_g2,
            VolumeMessage::HelloAck {
                negotiated_version: 2
            }
        ));
        assert_eq!(
            vol_srv.handshakes(),
            2,
            "post-SIGHUP volume relay RPC must complete a fresh G2 mTLS handshake"
        );

        // 3. Corrupt PEM + SIGHUP -> stays alive, logs failure, keeps G2 active.
        let saved_g2_key = fs::read_to_string(&key_pem).unwrap();
        atomic_write_pem(
            &key_pem,
            "-----BEGIN PRIVATE KEY-----\ncorrupt-key\n-----END PRIVATE KEY-----\n",
        );
        send_sighup(pager_guard.0.as_ref().expect("pager child"));
        wait_stderr_occurrences(
            &stderr_file,
            "SIGHUP SVID PEM reload failed",
            1,
            Duration::from_secs(5),
        );
        assert!(
            pager_guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
                .is_none(),
            "pager must stay alive after corrupt PEM SIGHUP"
        );
        assert!(matches!(
            g2_peer_client.release(42, "unknown", &PeerTransferToken::new([0x44; 32])),
            Err(PagerError::Unauthorized(_))
        ));
        assert!(
            pager_cli.volume_relay_call(77, 3, &hello_frame(3)).is_ok(),
            "outbound G2 volume relay must keep working after corrupt PEM SIGHUP"
        );
        assert_eq!(
            vol_srv.handshakes(),
            3,
            "volume relay RPC after corrupt PEM SIGHUP must complete a fresh G2 mTLS handshake"
        );
        atomic_write_pem(&key_pem, &saved_g2_key);

        // 4. Valid G2-signed PEM with WRONG SPIFFE ID + SIGHUP -> rejected, keeps G2 active.
        let wrong_leaf_g2 = authority
            .issue_leaf(&wrong_svid, now, DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        write_svid_pems_atomic(
            &cert_pem,
            &key_pem,
            &bundle_pem,
            &wrong_leaf_g2,
            &g2_bundle_ders,
        );
        send_sighup(pager_guard.0.as_ref().expect("pager child"));
        wait_stderr_occurrences(
            &stderr_file,
            "SIGHUP SVID PEM reload failed",
            2,
            Duration::from_secs(5),
        );
        assert!(
            pager_guard
                .0
                .as_mut()
                .expect("child")
                .try_wait()
                .expect("try_wait")
                .is_none(),
            "pager must stay alive after wrong-SPIFFE-ID SIGHUP"
        );
        assert!(matches!(
            g2_peer_client.release(42, "unknown", &PeerTransferToken::new([0x44; 32])),
            Err(PagerError::Unauthorized(_))
        ));
        assert!(
            pager_cli.volume_relay_call(77, 4, &hello_frame(4)).is_ok(),
            "outbound G2 volume relay must keep working after wrong-SPIFFE-ID SIGHUP"
        );
        assert_eq!(
            vol_srv.handshakes(),
            4,
            "volume relay RPC after wrong-SPIFFE-ID SIGHUP must complete a fresh G2 mTLS handshake"
        );
    }
}
