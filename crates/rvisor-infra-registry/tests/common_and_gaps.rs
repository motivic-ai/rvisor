#![forbid(unsafe_code)]

//! Coverage tests for `rvisor-infra-registry` Wave 2A:
//! 1. Unix `SIGTERM` graceful shutdown (exit 0) + durable state reload across restart.
//! 2. Subprocess S3 authentication against `MockS3Server` via `--s3-credentials-file`.
//! 3. Fail-closed rejection of crafted v1 and v2 `registry.state` headers and atomic unified v3
//!    reload.
//! 4. Canonical 66-hex `BlobId` input acceptance across `/v1/templates`, `/v1/builds`, and
//!    `/v1/snapshots`.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobId, BlobStore, IndexEnvelope, IndexKind, LocalDirStore, MockS3Server, S3Config,
    S3Credentials, S3Store, format_blob_id_hex, format_key, hash_data, hash_index,
};
use rvisor_infra_registry::{
    FAMILY_STATE_FILE_NAME, GarbageCollector, GcConfig, HttpRequest, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, ManifestRegistry, ManualClock, RegistryError, RegistryHttpHandler,
    STATE_FILE_NAME, STATE_MAGIC, open_unified_registries,
};
use tempfile::TempDir;

fn tempdir(label: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-reg-gaps-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    #[cfg(unix)]
    fn id(&self) -> u32 {
        self.0.as_ref().expect("child running").id()
    }

    #[cfg(unix)]
    fn wait_exit_within(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.0.as_mut().expect("child running");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.0 = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for rvisor-infra-registry to exit"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_addr_file(addr_file: &Path, child: &mut ChildGuard) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(raw) = fs::read_to_string(addr_file) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && let Ok(addr) = trimmed.parse::<SocketAddr>()
            {
                return addr;
            }
        }
        if let Some(c) = child.0.as_mut()
            && let Ok(Some(status)) = c.try_wait()
        {
            panic!("rvisor-infra-registry exited early with {status} before writing addr file");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for addr file {}",
            addr_file.display()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn http_request(addr: SocketAddr, method: &str, target: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let text = String::from_utf8(raw).expect("UTF-8 HTTP response");
    let (head, resp_body) = text
        .split_once("\r\n\r\n")
        .expect("HTTP response header/body separator");
    let status = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");
    (status, resp_body.to_owned())
}

fn index_blob(seed: u8) -> BlobId {
    let env = IndexEnvelope::new(IndexKind::Manifest, Vec::new(), vec![seed; 16]);
    hash_index(&env.encode().expect("encode envelope"))
}

#[cfg(unix)]
#[test]
fn subprocess_sigterm_exits_zero_and_persists_state() {
    let dir = tempdir("sigterm");
    let blob_dir = dir.path().join("blobs");
    let state_dir = dir.path().join("state");
    let addr_file_1 = dir.path().join("reg1.addr");
    let addr_file_2 = dir.path().join("reg2.addr");
    fs::create_dir_all(&blob_dir).expect("create blob dir");
    fs::create_dir_all(&state_dir).expect("create state dir");

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let mut proc1 = ChildGuard::new(
        Command::new(bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().expect("blob_dir"),
                "--state-dir",
                state_dir.to_str().expect("state_dir"),
                "--addr-file",
                addr_file_1.to_str().expect("addr_file_1"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-registry #1"),
    );

    let addr1 = wait_for_addr_file(&addr_file_1, &mut proc1);
    let tpl_manifest = index_blob(0x11);
    let snap_manifest = index_blob(0x22);
    let build_index = index_blob(0x33);

    let tpl_key = format_key(&tpl_manifest).expect("tpl key");
    let snap_key = format_key(&snap_manifest).expect("snap key");
    let build_key = format_key(&build_index).expect("build key");

    let (st, body) = http_request(
        addr1,
        "POST",
        "/v1/templates/sigterm-tpl",
        &format!(r#"{{"manifest":"{tpl_key}","schema_epoch":3}}"#),
    );
    assert_eq!(st, 200, "register template failed: {body}");

    let (st, body) = http_request(
        addr1,
        "POST",
        "/v1/snapshots/sigterm-snap",
        &format!(r#"{{"manifest":"{snap_key}","tenant_id":77}}"#),
    );
    assert_eq!(st, 200, "register snapshot failed: {body}");

    let (st, body) = http_request(
        addr1,
        "POST",
        "/v1/builds/1.2.3",
        &format!(
            r#"{{"build_index":"{build_key}","min_schema_epoch":1,"max_schema_epoch":5,"active":true}}"#
        ),
    );
    assert_eq!(st, 200, "register build failed: {body}");

    // Send SIGTERM and assert graceful exit code 0.
    let kill_status = Command::new("kill")
        .args(["-TERM", &proc1.id().to_string()])
        .status()
        .expect("invoke kill -TERM");
    assert!(kill_status.success(), "kill -TERM failed: {kill_status}");
    let exit_status = proc1.wait_exit_within(Duration::from_secs(10));
    assert!(
        exit_status.success(),
        "expected clean exit 0 on SIGTERM, got {exit_status}"
    );

    // Restart against the same state_dir and verify all registered state survived.
    let mut proc2 = ChildGuard::new(
        Command::new(bin)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().expect("blob_dir"),
                "--state-dir",
                state_dir.to_str().expect("state_dir"),
                "--addr-file",
                addr_file_2.to_str().expect("addr_file_2"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-registry #2"),
    );

    let addr2 = wait_for_addr_file(&addr_file_2, &mut proc2);
    let (st, body) = http_request(addr2, "GET", "/v1/templates/sigterm-tpl", "");
    assert_eq!(st, 200, "GET template after restart failed: {body}");
    assert!(body.contains(&tpl_key), "missing template manifest: {body}");

    let (st, body) = http_request(addr2, "GET", "/v1/snapshots/sigterm-snap", "");
    assert_eq!(st, 200, "GET snapshot after restart failed: {body}");
    assert!(
        body.contains(&snap_key),
        "missing snapshot manifest: {body}"
    );

    let (st, body) = http_request(addr2, "GET", "/v1/builds/1.2.3", "");
    assert_eq!(st, 200, "GET build after restart failed: {body}");
    assert!(body.contains(&build_key), "missing build index: {body}");
}

#[test]
fn subprocess_s3_credentials_file_authenticates_against_mock_s3() {
    let dir = tempdir("s3-creds");
    let state_dir = dir.path().join("state");
    let addr_file = dir.path().join("reg-s3.addr");
    let creds_file = dir.path().join("s3.creds");
    fs::create_dir_all(&state_dir).expect("create state dir");

    let access_key = "AKIA_REGISTRY_FILE_AUTH";
    let secret_key = "SECRET_REGISTRY_FILE_AUTH_VALUE";
    let bucket = "registry-creds-file-bucket";
    let region = "us-east-1";

    let server = MockS3Server::start().expect("start MockS3Server");
    server.create_bucket(bucket, true);
    server.set_require_auth(true);
    server.add_credentials(S3Credentials::new(access_key, secret_key));

    // Seed one blob in MockS3Server so GC scans a real object over authenticated S3.
    let mut cfg = S3Config::new(server.endpoint(), region, bucket, access_key, secret_key);
    cfg.versioned = true;
    let s3_store = S3Store::new(cfg).expect("create S3Store");
    let seeded_payload = b"seeded-s3-blob-for-creds-file-test";
    let seeded_id = hash_data(seeded_payload);
    s3_store
        .put(&seeded_id, seeded_payload)
        .expect("put seeded blob to MockS3Server");

    fs::write(
        &creds_file,
        format!(
            "# S3 credentials\nAWS_ACCESS_KEY_ID={access_key}\nAWS_SECRET_ACCESS_KEY={secret_key}\n"
        ),
    )
    .expect("write credentials file");

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let mut proc = ChildGuard::new(
        Command::new(bin)
            .env_remove("AWS_ACCESS_KEY_ID")
            .env_remove("AWS_SECRET_ACCESS_KEY")
            .env_remove("AWS_SESSION_TOKEN")
            .args([
                "--listen",
                "127.0.0.1:0",
                "--s3-endpoint",
                &server.endpoint(),
                "--s3-bucket",
                bucket,
                "--s3-region",
                region,
                "--s3-credentials-file",
                creds_file.to_str().expect("creds_file"),
                "--state-dir",
                state_dir.to_str().expect("state_dir"),
                "--addr-file",
                addr_file.to_str().expect("addr_file"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-registry with --s3-credentials-file"),
    );

    let addr = wait_for_addr_file(&addr_file, &mut proc);
    let (st, body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(st, 200, "authenticated S3 GC run failed: {body}");
    assert!(
        body.contains("\"scanned_count\":1"),
        "expected S3 GC to scan 1 seeded blob, got: {body}"
    );
}

#[test]
fn v1_and_v2_registry_state_rejected_fail_closed_and_v3_unified_reloads_atomically() {
    let dir = tempdir("state-v1-v2-v3");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    // Craft checksum-valid v1 and v2 registry.state files and verify fail-closed rejection.
    for (unsupported_ver, empty_sections) in [(1u16, 5usize), (2u16, 6usize)] {
        let ver_dir = dir.path().join(format!("v{unsupported_ver}"));
        fs::create_dir_all(&ver_dir).expect("create version dir");

        let mut body = Vec::new();
        body.extend_from_slice(&STATE_MAGIC);
        body.extend_from_slice(&unsupported_ver.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes()); // flags
        body.extend_from_slice(&1u64.to_le_bytes()); // next_reservation_id
        for _ in 0..empty_sections {
            body.extend_from_slice(&0u32.to_le_bytes()); // empty sections
        }
        let checksum = hash_data(&body).digest;
        body.extend_from_slice(&checksum);
        fs::write(ver_dir.join(STATE_FILE_NAME), &body).expect("write legacy state");

        let expected_msg = format!("unsupported state format version {unsupported_ver}");
        match ManifestRegistry::open_with_clock(&ver_dir, clock.clone()) {
            Err(RegistryError::StateFormat(msg)) => {
                assert!(
                    msg.contains(&expected_msg),
                    "unexpected v{unsupported_ver} error message: {msg}"
                );
            }
            other => panic!(
                "expected StateFormat error for v{unsupported_ver} registry.state, got {other:?}"
            ),
        }
        match open_unified_registries(&ver_dir, clock.clone()) {
            Err(RegistryError::StateFormat(msg)) => {
                assert!(
                    msg.contains(&expected_msg),
                    "unexpected unified v{unsupported_ver} error message: {msg}"
                );
            }
            other => panic!(
                "expected StateFormat error for unified v{unsupported_ver} state, got {other:?}"
            ),
        }
    }

    // Unified v3 registry.state persists and atomically reloads manifests and families.
    let v3_dir = dir.path().join("v3");
    let tpl_manifest = index_blob(0x41);
    let base_img = index_blob(0x42);
    let fam_snap = index_blob(0x43);

    let fam_id = {
        let (manifests, families) =
            open_unified_registries(&v3_dir, clock.clone()).expect("open unified v3");
        manifests
            .register_template("unified-tpl", tpl_manifest, 4)
            .expect("register template");
        let fid = families
            .try_create_family(Some(base_img))
            .expect("create family");
        families
            .register_pinned_snapshot(fam_snap, Some(fid), 4096)
            .expect("register family snapshot");
        fid
    };

    assert!(v3_dir.join(STATE_FILE_NAME).exists());
    assert!(
        !v3_dir.join(FAMILY_STATE_FILE_NAME).exists(),
        "unified v3 state must embed family state in registry.state"
    );

    let (reloaded_manifests, reloaded_families) =
        open_unified_registries(&v3_dir, clock).expect("reopen unified v3");
    let tpl = reloaded_manifests
        .get_template("unified-tpl")
        .expect("reloaded template");
    assert_eq!(tpl.current_manifest, tpl_manifest);
    assert_eq!(tpl.schema_epoch, 4);

    let fam = reloaded_families
        .get_family(fam_id)
        .expect("reloaded family");
    assert_eq!(fam.base_image, Some(base_img));
    assert!(reloaded_families.get_snapshot_lease(&fam_snap).is_some());
}

#[test]
fn http_accepts_canonical_66_hex_blob_ids_on_templates_builds_and_snapshots() {
    let dir = tempdir("hex66-http");
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let blob_store =
        Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blob store"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            blob_store,
            Arc::new(InMemoryLiveRootSource::default()),
            Arc::new(InMemoryVolumeRootSource::default()),
            clock,
        )
        .expect("create GC"),
    );
    let handler = RegistryHttpHandler::new(registry, gc);

    let req = |method: &str, path: &str, body: &str| HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: None,
        headers: Vec::new(),
        body: body.as_bytes().to_vec(),
        peer_role: None,
    };

    let tpl_v1 = index_blob(0x51);
    let tpl_v2 = index_blob(0x52);
    let build_idx = index_blob(0x53);
    let snap_manifest = index_blob(0x54);
    let data_blob = hash_data(b"not-an-index-blob");

    let tpl_v1_hex = format_blob_id_hex(&tpl_v1);
    let tpl_v2_hex_upper = format_blob_id_hex(&tpl_v2).to_uppercase();
    let build_idx_hex = format_blob_id_hex(&build_idx);
    let snap_hex = format_blob_id_hex(&snap_manifest);
    let data_hex = format_blob_id_hex(&data_blob);

    // 1. POST /v1/templates/<name> with 66-hex BlobId
    let resp = handler.handle(&req(
        "POST",
        "/v1/templates/hex-tpl",
        &format!(r#"{{"manifest":"{tpl_v1_hex}","schema_epoch":1}}"#),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&format_key(&tpl_v1).expect("tpl v1 key")));

    // 2. POST /v1/templates/<name>/upgrade with uppercase 66-hex BlobId
    let resp = handler.handle(&req(
        "POST",
        "/v1/templates/hex-tpl/upgrade",
        &format!(r#"{{"manifest":"{tpl_v2_hex_upper}","schema_epoch":2}}"#),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&format_key(&tpl_v2).expect("tpl v2 key")));

    // 3. POST /v1/builds/<version> with 66-hex BlobId
    let resp = handler.handle(&req(
        "POST",
        "/v1/builds/2.0.0",
        &format!(
            r#"{{"build_index":"{build_idx_hex}","min_schema_epoch":1,"max_schema_epoch":2,"active":true}}"#
        ),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&format_key(&build_idx).expect("build idx key")));

    // 4. POST /v1/snapshots/<id> with 66-hex BlobId
    let resp = handler.handle(&req(
        "POST",
        "/v1/snapshots/hex-snap",
        &format!(r#"{{"manifest":"{snap_hex}","tenant_id":42}}"#),
    ));
    assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
    let body = String::from_utf8(resp.body).expect("utf8");
    assert!(body.contains(&format_key(&snap_manifest).expect("snap key")));

    // 5. Data-class 66-hex must still be rejected on template and build endpoints.
    let resp = handler.handle(&req(
        "POST",
        "/v1/templates/bad-data-tpl",
        &format!(r#"{{"manifest":"{data_hex}","schema_epoch":1}}"#),
    ));
    assert_eq!(resp.status, 400);

    let resp = handler.handle(&req(
        "POST",
        "/v1/builds/2.0.1",
        &format!(r#"{{"build_index":"{data_hex}","min_schema_epoch":1,"max_schema_epoch":2}}"#),
    ));
    assert_eq!(resp.status, 400);
}
