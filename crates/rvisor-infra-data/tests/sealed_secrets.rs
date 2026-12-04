#![forbid(unsafe_code)]

//! End-to-end integration tests for at-rest `Dict` envelope encryption (`OBJ_FLAG_ENCRYPTED`),
//! `DictScan` preview redaction, fail-closed validation, `SecretRecord` persistence, and 3-node
//! Raft CLI key rotation (`SIGHUP`) + snapshot compaction + leader failover (`#2896`, `#1555`).

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, LocalDirStore, MemoryStore};
use rvisor_common::hex;
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, DataServer, DataService, DataServiceConfig,
    DictTxWrite, DurabilityMode, ENVELOPE_OVERHEAD, KeyRing, ListenEndpoint, LocalWalDataLog,
    OBJ_FLAG_ENCRYPTED, ObjectKind, SecretMountMode, SecretRecord, SystemClock,
};

const BIN: &str = env!("CARGO_BIN_EXE_rvisor-infra-data");

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-data-sealed-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn key_bytes(seed: u8) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8).wrapping_mul(31);
    }
    out
}

fn write_key_file(path: &Path, contents: &str) {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, contents).expect("write temp key file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
    }
    fs::rename(&tmp, path).expect("atomic rename key file");
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Recursively scan every file under `root` and assert none of `needles` appear in plaintext.
fn assert_no_plaintext_on_disk(root: &Path, needles: &[&[u8]]) -> usize {
    let mut files_scanned = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let bytes = fs::read(&path).unwrap_or_default();
                files_scanned += 1;
                for &needle in needles {
                    assert!(
                        !contains_subslice(&bytes, needle),
                        "plaintext secret {:?} leaked on disk in {}",
                        String::from_utf8_lossy(needle),
                        path.display()
                    );
                }
            }
        }
    }
    files_scanned
}

fn encrypted_dict_req(namespace: &str, name: &str) -> CreateOrOpenReq {
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, namespace, name);
    req.obj_flags = OBJ_FLAG_ENCRYPTED;
    req.durable_default = true;
    req
}

#[test]
fn single_node_durable_wal_and_blob_spill_zero_plaintext_on_disk() {
    let dir = temp_dir("single-node");
    let state_dir = dir.path().join("state");
    let blob_dir = dir.path().join("blobs");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&blob_dir).unwrap();

    let ring = Arc::new(RwLock::new(
        KeyRing::single(1, key_bytes(11)).expect("keyring"),
    ));

    let small_needle = b"SMALL_SECRET_PLAINTEXT_TOKEN_ALPHA_9991";
    let cas_needle = b"CAS_ROTATED_SECRET_PLAINTEXT_BETA_8882";
    let tx_needle = b"TX_COMMITTED_SECRET_PLAINTEXT_GAMMA_7773";
    let large_marker = b"LARGE_SPILLED_SECRET_MARKER_DELTA_6664";
    let mut large_secret = Vec::with_capacity(80 * 1024);
    while large_secret.len() < 80 * 1024 {
        large_secret.extend_from_slice(large_marker);
    }

    // Boot #1: write inline + spilled (>64 KiB) secrets, CAS, TX, delete.
    {
        let log = Arc::new(
            LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
                .expect("open WAL"),
        );
        let blobs: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("blobs"));
        let cfg = DataServiceConfig {
            encryption_key_ring: Some(Arc::clone(&ring)),
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::open(cfg, log, blobs, Arc::new(SystemClock::new())).expect("open service"),
        );
        svc.start_serving().expect("start_serving");
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind")
            .spawn();
        let mut client = DataClient::connect(server.bound_addr()).expect("connect");

        let resp = client
            .create_or_open(&encrypted_dict_req("rvisor", "rvisor.secrets"))
            .expect("create encrypted dict");
        assert!(resp.created);
        let oid = resp.object_id;

        // Put small inline + >64 KiB spilled secrets.
        client
            .dict_put(
                oid,
                &[
                    (b"small".as_slice(), small_needle.as_slice()),
                    (b"large".as_slice(), large_secret.as_slice()),
                    (
                        b"ephemeral_del".as_slice(),
                        b"DELETE_ME_SECRET_5555".as_slice(),
                    ),
                ],
                true,
            )
            .expect("dict_put");

        let got = client
            .dict_get(oid, &["small", "large", "missing"], false)
            .expect("dict_get");
        assert_eq!(got[0].as_ref().unwrap().value, small_needle);
        assert_eq!(got[1].as_ref().unwrap().value, large_secret);
        assert!(got[2].is_none());

        // CAS mismatch must return unsealed plaintext current value.
        let mismatch = client
            .dict_cas(
                oid,
                b"small",
                Some(b"wrong-expected"),
                Some(cas_needle),
                true,
            )
            .expect("dict_cas mismatch");
        assert!(!mismatch.swapped);
        assert_eq!(mismatch.current.as_deref(), Some(small_needle.as_slice()));

        // CAS match swaps to new sealed value.
        let matched = client
            .dict_cas(oid, b"small", Some(small_needle), Some(cas_needle), true)
            .expect("dict_cas match");
        assert!(matched.swapped);
        assert_eq!(matched.current.as_deref(), Some(cas_needle.as_slice()));

        // TX with version read-check + put + delete.
        let small_ver = client
            .dict_get(oid, &["small"], false)
            .expect("get small ver")[0]
            .as_ref()
            .unwrap()
            .version;
        let (committed, _) = client
            .dict_tx(
                oid,
                &[("small", small_ver)],
                &[
                    DictTxWrite::Put {
                        key: b"tx_key".to_vec(),
                        value: tx_needle.to_vec(),
                    },
                    DictTxWrite::Delete {
                        key: b"ephemeral_del".to_vec(),
                    },
                ],
                true,
            )
            .expect("dict_tx");
        assert!(committed);

        drop(client);
        drop(server);
    }

    // Verify zero plaintext bytes anywhere in state_dir or blob_dir!
    let needles: &[&[u8]] = &[
        small_needle,
        cas_needle,
        tx_needle,
        large_marker,
        b"DELETE_ME_SECRET_5555",
    ];
    let state_files = assert_no_plaintext_on_disk(&state_dir, needles);
    let blob_files = assert_no_plaintext_on_disk(&blob_dir, needles);
    assert!(state_files > 0, "expected WAL files in state_dir");
    assert!(blob_files > 0, "expected spilled blob files in blob_dir");

    // Boot #2: reopen after restart and verify every surviving secret decrypts cleanly.
    {
        let log = Arc::new(
            LocalWalDataLog::open(&state_dir, DurabilityMode::WalFdatasyncGroupCommit)
                .expect("reopen WAL"),
        );
        let blobs: Arc<dyn BlobStore> = Arc::new(LocalDirStore::open(&blob_dir).expect("blobs"));
        let cfg = DataServiceConfig {
            encryption_key_ring: Some(Arc::clone(&ring)),
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::open(cfg, log, blobs, Arc::new(SystemClock::new()))
                .expect("reopen service"),
        );
        svc.start_serving().expect("start_serving");
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind")
            .spawn();
        let mut client = DataClient::connect(server.bound_addr()).expect("connect");

        let reopened = client
            .create_or_open(&encrypted_dict_req("rvisor", "rvisor.secrets"))
            .expect("reopen encrypted dict");
        assert!(!reopened.created);
        let oid = reopened.object_id;

        let got = client
            .dict_get(oid, &["small", "large", "tx_key", "ephemeral_del"], false)
            .expect("dict_get after restart");
        assert_eq!(got[0].as_ref().unwrap().value, cas_needle);
        assert_eq!(got[1].as_ref().unwrap().value, large_secret);
        assert_eq!(got[2].as_ref().unwrap().value, tx_needle);
        assert!(got[3].is_none());
    }
}

#[test]
fn dict_scan_redacts_previews_on_encrypted_dict() {
    let ring = Arc::new(RwLock::new(
        KeyRing::single(1, key_bytes(22)).expect("keyring"),
    ));
    let cfg = DataServiceConfig {
        encryption_key_ring: Some(ring),
        ..DataServiceConfig::default()
    };
    let svc = Arc::new(
        DataService::open(
            cfg,
            Arc::new(LocalWalDataLog::in_memory()),
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open"),
    );
    svc.start_serving().expect("start_serving");
    let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind")
        .spawn();
    let mut client = DataClient::connect(server.bound_addr()).expect("connect");

    let oid = client
        .create_or_open(&encrypted_dict_req("rvisor", "rvisor.secrets"))
        .expect("create")
        .object_id;

    let inline_val = b"TOP_SECRET_INLINE_VALUE";
    let spilled_val = vec![b'S'; 70 * 1024];
    client
        .dict_put(
            oid,
            &[
                (b"k1_inline".as_slice(), inline_val.as_slice()),
                (b"k2_spilled".as_slice(), spilled_val.as_slice()),
            ],
            false,
        )
        .expect("dict_put");

    let scan = client
        .dict_scan(oid, b"", None, 100, 256, false)
        .expect("dict_scan");
    assert!(scan.done);
    assert_eq!(scan.live_len, 2);
    assert_eq!(scan.entries.len(), 2);

    assert_eq!(scan.entries[0].key, b"k1_inline");
    assert_eq!(
        scan.entries[0].value_len as usize,
        inline_val.len() + ENVELOPE_OVERHEAD
    );
    assert!(
        scan.entries[0].preview.is_empty(),
        "encrypted dict_scan must redact inline preview"
    );

    assert_eq!(scan.entries[1].key, b"k2_spilled");
    assert_eq!(
        scan.entries[1].value_len as usize,
        spilled_val.len() + ENVELOPE_OVERHEAD
    );
    assert!(
        scan.entries[1].preview.is_empty(),
        "encrypted dict_scan must redact spilled preview"
    );
}

#[test]
fn fail_closed_without_keyring_and_mismatched_flags() {
    // 1. Server WITHOUT encryption key ring must refuse OBJ_FLAG_ENCRYPTED.
    {
        let svc = Arc::new(DataService::in_memory());
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind")
            .spawn();
        let mut client = DataClient::connect(server.bound_addr()).expect("connect");
        let err = client
            .create_or_open(&encrypted_dict_req("rvisor", "secrets"))
            .unwrap_err();
        assert!(
            matches!(err, DataError::InvalidArgument(_)),
            "expected InvalidArgument without keyring, got {err:?}"
        );
    }

    // 2. Server WITH encryption key ring enforces kind and reopen flag matching.
    {
        let ring = Arc::new(RwLock::new(
            KeyRing::single(1, key_bytes(33)).expect("keyring"),
        ));
        let cfg = DataServiceConfig {
            encryption_key_ring: Some(ring),
            ..DataServiceConfig::default()
        };
        let svc = Arc::new(
            DataService::open(
                cfg,
                Arc::new(LocalWalDataLog::in_memory()),
                Arc::new(MemoryStore::new()),
                Arc::new(SystemClock::new()),
            )
            .expect("open"),
        );
        svc.start_serving().expect("start_serving");
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
            .expect("bind")
            .spawn();
        let mut client = DataClient::connect(server.bound_addr()).expect("connect");

        // Refused on non-Dict kinds.
        for kind in [ObjectKind::Queue, ObjectKind::Ring, ObjectKind::Counter] {
            let mut req = CreateOrOpenReq::named(kind, "rvisor", "bad-kind");
            req.obj_flags = OBJ_FLAG_ENCRYPTED;
            let err = client.create_or_open(&req).unwrap_err();
            assert!(
                matches!(err, DataError::InvalidArgument(_)),
                "expected InvalidArgument for {kind:?}, got {err:?}"
            );
        }

        // Unknown flag bit refused.
        let mut bad_flag = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor", "bad-flag");
        bad_flag.obj_flags = 0x8000_0000;
        assert!(matches!(
            client.create_or_open(&bad_flag),
            Err(DataError::InvalidArgument(_))
        ));

        // Create encrypted dict, then attempt to reopen without OBJ_FLAG_ENCRYPTED -> refused.
        client
            .create_or_open(&encrypted_dict_req("rvisor", "enc-only"))
            .expect("create encrypted");
        let plain_reopen = CreateOrOpenReq::named(ObjectKind::Dict, "rvisor", "enc-only");
        assert!(matches!(
            client.create_or_open(&plain_reopen),
            Err(DataError::InvalidArgument(_))
        ));

        // Create plaintext dict, then attempt to reopen WITH OBJ_FLAG_ENCRYPTED -> refused.
        client
            .create_or_open(&CreateOrOpenReq::named(
                ObjectKind::Dict,
                "rvisor",
                "plain-only",
            ))
            .expect("create plaintext");
        assert!(matches!(
            client.create_or_open(&encrypted_dict_req("rvisor", "plain-only")),
            Err(DataError::InvalidArgument(_))
        ));
    }
}

/// RAII child process guard: kills and reaps the tracked child PID on drop.
struct ChildGuard {
    child: Child,
    exit: Option<ExitStatus>,
    stderr_path: PathBuf,
}

impl ChildGuard {
    fn spawn(mut cmd: Command, stderr_path: PathBuf) -> Self {
        let log = fs::File::create(&stderr_path).expect("create stderr log file");
        let child = cmd
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn rvisor-infra-data");
        Self {
            child,
            exit: None,
            stderr_path,
        }
    }

    #[cfg(unix)]
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn try_exited(&mut self) -> Option<ExitStatus> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().expect("try_wait");
        }
        self.exit
    }

    fn kill_and_wait(&mut self) {
        if self.try_exited().is_none() {
            let _ = self.child.kill();
            self.exit = self.child.wait().ok();
        }
    }

    #[cfg(unix)]
    fn send_sighup(&self) {
        let status = Command::new("kill")
            .arg("-HUP")
            .arg(self.pid().to_string())
            .status()
            .expect("send SIGHUP to tracked child pid");
        assert!(
            status.success(),
            "kill -HUP {} failed: {status}",
            self.pid()
        );
    }

    fn stderr_contents(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn wait_addr_file(path: &Path, timeout: Duration, procs: &mut [ChildGuard]) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(path) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.parse::<SocketAddr>().unwrap_or_else(|e| {
                    panic!("invalid addr '{trimmed}' in {}: {e}", path.display())
                });
            }
        }
        for (idx, p) in procs.iter_mut().enumerate() {
            if let Some(status) = p.try_exited() {
                panic!(
                    "child process {idx} exited prematurely ({status}) while waiting for {}:\n{}",
                    path.display(),
                    p.stderr_contents()
                );
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for addr file {}", path.display());
}

fn connect_leader(
    addrs: &[SocketAddr],
    skip_idx: Option<usize>,
    timeout: Duration,
) -> (usize, DataClient) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        for (idx, &addr) in addrs.iter().enumerate() {
            if skip_idx == Some(idx) {
                continue;
            }
            if let Ok(mut client) = DataClient::connect_tcp(addr)
                && matches!(
                    client.open_object("rvisor", "__leader_probe__", Some(ObjectKind::Dict)),
                    Ok(_) | Err(DataError::NotFound(_))
                )
            {
                return (idx, client);
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for Raft leader among {addrs:?}");
}

#[test]
fn raft_3node_cli_key_rotation_compaction_and_failover() {
    let dir = temp_dir("raft-3node");
    let key_file = dir.path().join("master.keys");
    let k1_hex = hex::encode_lower(&key_bytes(101));
    write_key_file(&key_file, &format!("1:{k1_hex}\n"));

    let mut client_addr_files = Vec::with_capacity(3);
    let mut raft_addr_files = Vec::with_capacity(3);
    let mut state_dirs = Vec::with_capacity(3);
    for id in 1..=3u64 {
        client_addr_files.push(dir.path().join(format!("node-{id}.client.addr")));
        raft_addr_files.push(dir.path().join(format!("node-{id}.raft.addr")));
        state_dirs.push(dir.path().join(format!("state-{id}")));
    }

    let mut procs = Vec::with_capacity(3);
    for idx in 0..3usize {
        let id = (idx + 1) as u64;
        let mut cmd = Command::new(BIN);
        cmd.arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--addr-file")
            .arg(&client_addr_files[idx])
            .arg("--state-dir")
            .arg(&state_dirs[idx])
            .arg("--encryption-key-file")
            .arg(&key_file)
            .arg("--raft-node-id")
            .arg(id.to_string())
            .arg("--raft-listen")
            .arg("127.0.0.1:0")
            .arg("--raft-addr-file")
            .arg(&raft_addr_files[idx])
            .arg("--raft-compact-bytes")
            .arg("4096");
        for peer_idx in 0..3usize {
            if peer_idx == idx {
                continue;
            }
            let peer_id = (peer_idx + 1) as u64;
            cmd.arg("--raft-peer").arg(format!(
                "{peer_id}=@{},@{}",
                raft_addr_files[peer_idx].display(),
                client_addr_files[peer_idx].display()
            ));
        }
        let stderr_path = dir.path().join(format!("node-{id}.stderr.log"));
        procs.push(ChildGuard::spawn(cmd, stderr_path));
    }

    let mut client_addrs = Vec::with_capacity(3);
    for path in &client_addr_files {
        client_addrs.push(wait_addr_file(path, Duration::from_secs(20), &mut procs));
    }

    let (leader_idx, mut client) = connect_leader(&client_addrs, None, Duration::from_secs(20));

    let oid = client
        .create_or_open(&encrypted_dict_req("rvisor", "rvisor.secrets"))
        .expect("create rvisor.secrets")
        .object_id;

    let secret_v1_marker = b"RAFT_SECRET_V1_KEY1_PLAINTEXT_OPENAI_KEY";
    let rec_v1 = SecretRecord {
        secret_id: "sec_v1".into(),
        tenant_id: 42,
        name: "OPENAI_API_KEY".into(),
        mode: SecretMountMode::Egress,
        allow_hosts: vec!["api.openai.com".into()],
        substitute_headers: true,
        substitute_body: false,
        value: secret_v1_marker.to_vec(),
        version: 1,
        created_at_unix_ms: 1_700_000_000_000,
        updated_at_unix_ms: 1_700_000_000_000,
    };
    let rec_v1_bytes = rec_v1.encode().expect("encode rec_v1");

    // Write rec_v1 plus padding secrets (> 4 KiB total) to trigger Raft log compaction & snapshots.
    let pad_marker = b"RAFT_PADDING_SECRET_SHOULD_NEVER_BE_PLAINTEXT";
    let mut pad_val = Vec::with_capacity(2048);
    while pad_val.len() < 2048 {
        pad_val.extend_from_slice(pad_marker);
    }
    client
        .dict_put(oid, &[(b"tenant:42:OPENAI_API_KEY", &rec_v1_bytes)], true)
        .expect("put rec_v1");
    for i in 0..8u32 {
        let k = format!("tenant:42:PAD_{i}");
        client
            .dict_put(oid, &[(k.as_bytes(), pad_val.as_slice())], true)
            .expect("put pad secret");
    }

    // Give background Raft compaction a moment to snapshot, then scan ALL 3 nodes' state dirs.
    thread::sleep(Duration::from_millis(300));
    let needles: &[&[u8]] = &[secret_v1_marker, pad_marker];
    for (idx, sd) in state_dirs.iter().enumerate() {
        let scanned = assert_no_plaintext_on_disk(sd, needles);
        assert!(scanned > 0, "expected persisted files in node {}", idx + 1);
    }

    // Hot-rotate key ring to primary=2 (keeping key 1) via SIGHUP on Unix.
    let secret_v2_marker = b"RAFT_SECRET_V2_KEY2_PLAINTEXT_ANTHROPIC_KEY";
    let rec_v2 = SecretRecord {
        secret_id: "sec_v2".into(),
        tenant_id: 42,
        name: "ANTHROPIC_API_KEY".into(),
        mode: SecretMountMode::Env,
        allow_hosts: Vec::new(),
        substitute_headers: false,
        substitute_body: false,
        value: secret_v2_marker.to_vec(),
        version: 1,
        created_at_unix_ms: 1_700_000_001_000,
        updated_at_unix_ms: 1_700_000_001_000,
    };
    let rec_v2_bytes = rec_v2.encode().expect("encode rec_v2");

    #[cfg(unix)]
    {
        let k2_hex = hex::encode_lower(&key_bytes(202));
        write_key_file(&key_file, &format!("primary:2\n1:{k1_hex}\n2:{k2_hex}\n"));
        for p in &procs {
            p.send_sighup();
        }
        // Wait for all 3 nodes to log the SIGHUP reload of primary_key_id=2.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if procs
                .iter()
                .all(|p| p.stderr_contents().contains("primary_key_id=2"))
            {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        for (idx, p) in procs.iter().enumerate() {
            assert!(
                p.stderr_contents().contains("primary_key_id=2"),
                "node {} did not reload key ring on SIGHUP:\n{}",
                idx + 1,
                p.stderr_contents()
            );
        }
    }

    // Write rec_v2 (sealed under key 2 on Unix) and read back both rec_v1 and rec_v2.
    client
        .dict_put(
            oid,
            &[(b"tenant:42:ANTHROPIC_API_KEY", &rec_v2_bytes)],
            true,
        )
        .expect("put rec_v2");

    let got = client
        .dict_get(
            oid,
            &["tenant:42:OPENAI_API_KEY", "tenant:42:ANTHROPIC_API_KEY"],
            false,
        )
        .expect("dict_get both secrets");
    assert_eq!(
        SecretRecord::decode(&got[0].as_ref().unwrap().value).expect("decode v1"),
        rec_v1
    );
    assert_eq!(
        SecretRecord::decode(&got[1].as_ref().unwrap().value).expect("decode v2"),
        rec_v2
    );

    // Kill the leader, wait for a follower to take over, and verify both secrets still read!
    drop(client);
    procs[leader_idx].kill_and_wait();

    let (_new_leader_idx, mut new_client) =
        connect_leader(&client_addrs, Some(leader_idx), Duration::from_secs(20));
    let reopened = new_client
        .create_or_open(&encrypted_dict_req("rvisor", "rvisor.secrets"))
        .expect("reopen on new leader");
    let got_after_failover = new_client
        .dict_get(
            reopened.object_id,
            &["tenant:42:OPENAI_API_KEY", "tenant:42:ANTHROPIC_API_KEY"],
            false,
        )
        .expect("dict_get after leader failover");
    assert_eq!(
        SecretRecord::decode(&got_after_failover[0].as_ref().unwrap().value)
            .expect("decode v1 after failover"),
        rec_v1
    );
    assert_eq!(
        SecretRecord::decode(&got_after_failover[1].as_ref().unwrap().value)
            .expect("decode v2 after failover"),
        rec_v2
    );

    // Final disk audit across all 3 nodes including rec_v2.
    let all_needles: &[&[u8]] = &[secret_v1_marker, secret_v2_marker, pad_marker];
    for sd in &state_dirs {
        assert_no_plaintext_on_disk(sd, all_needles);
    }
}
