#![forbid(unsafe_code)]

//! Phase 2 Step 5 (`#687`, `#689`, `#799`) Live TCP E2E tests for `rvisor-infra-edge::attach_proxy`
//! (`AttachProxy` + `rvisor-infra-svid::AttachTicketVerifier` + `ControlStreamRouter`/`WardenControlEndpoint`).
//!
//! Test isolation:
//! - Every TCP listener binds `127.0.0.1:0`.
//! - Temp directories are unique per PID + atomic counter and cleaned up via RAII Drop guard.
//! - Every spawned subprocess is tracked and terminated/reaped via RAII Drop guard.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_edge::attach_proxy::{
    AttachHandshakeMode, AttachProxy, AttachProxyConfig, DirectAttachClient, DirectAttachError,
    EXPECTED_JOB_ID_HEADER, EXPECTED_KIND_HEADER, EXPECTED_SESSION_ID_HEADER, RAW_ATTACH_MAGIC,
    RESUME_OFFSET_HEADER, SEND_OFFSET_HEADER,
};
use rvisor_infra_edge::control_stream::{
    DEFAULT_CONTROL_PREFIX_48, DEFAULT_MAX_REPLAY_BYTES, WardenControlEndpoint, derive_control_ipv6,
};
use rvisor_infra_edge::router::{InMemoryDirectory, LookupResult, SandboxLocation};
use rvisor_infra_svid::{
    ATTACH_TICKET_HEADER, AttachTicketClaims, AttachTicketIssuer, AttachTicketKeyPair,
    AttachTicketKind, AttachTicketVerifier, MAX_ATTACH_TICKET_LEN,
};
use rvisor_protocol::{JobId, PlacementEpoch};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn register_sandbox(
    dir: &InMemoryDirectory,
    job_id: JobId,
    worker_id: u64,
    worker_addr: SocketAddr,
    epoch: PlacementEpoch,
) {
    dir.set_location(
        job_id,
        LookupResult::Found(SandboxLocation {
            job_id,
            worker_id,
            worker_addr,
            epoch,
            network_id: 100,
            region_id: 1,
        }),
    );
}

#[test]
fn happy_path_interactive_pty_and_exec_direct_attach() {
    let job_id = JobId::new(3, 1001);
    let tenant_id = 42;
    let epoch = PlacementEpoch(1);

    let key = AttachTicketKeyPair::generate(1).expect("gen key");
    let verifier = Arc::new(AttachTicketVerifier::new([key.public_key()]));
    let issuer = AttachTicketIssuer::new(key);

    let warden = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        epoch,
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start warden");

    let dir = Arc::new(InMemoryDirectory::new(64, 64));
    register_sandbox(&dir, job_id, 1, warden.local_addr(), epoch);

    let proxy = AttachProxy::start(AttachProxyConfig::default(), verifier, dir)
        .expect("start attach proxy");
    let expected_ipv6 = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, job_id);

    // 1. HTTP Upgrade mode (PTY session).
    let pty_sid: u128 = 0x1111_2222_3333_4444;
    let pty_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        tenant_id,
        epoch,
        AttachTicketKind::Pty,
        pty_sid,
        proxy.local_addr().to_string(),
        now_unix_ms(),
    );
    let pty_ticket = issuer.issue(&pty_claims).expect("issue pty ticket");

    let mut pty_client = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        pty_sid,
        pty_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    )
    .with_expected_job_id(job_id)
    .with_expected_session_id(pty_sid)
    .with_expected_kind(AttachTicketKind::Pty);

    let ack = pty_client
        .connect(proxy.local_addr())
        .expect("connect pty over HTTP upgrade");
    assert_eq!(ack.session_id, pty_sid);
    assert_eq!(ack.control_ipv6, None);
    assert_eq!(ack.epoch, None);

    pty_client.resize_pty(120, 40).expect("resize pty");
    pty_client.send_bytes(b"echo hello-pty\n").expect("send");
    let echoed = pty_client
        .recv_exact_output(b"echo hello-pty\n".len())
        .expect("recv");
    assert_eq!(echoed, b"echo hello-pty\n");
    pty_client.close(0).expect("close");
    pty_client.disconnect();

    let st = warden.session_state(pty_sid).expect("warden pty state");
    assert_eq!(st.received_stdin, b"echo hello-pty\n");
    assert_eq!(st.last_pty_size, Some((120, 40)));

    // 2. Raw Framed mode (Exec session).
    let exec_sid: u128 = 0x5555_6666_7777_8888;
    let exec_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        tenant_id,
        epoch,
        AttachTicketKind::Exec,
        exec_sid,
        proxy.local_addr().to_string(),
        now_unix_ms(),
    );
    let exec_ticket = issuer.issue(&exec_claims).expect("issue exec ticket");

    let mut exec_client = DirectAttachClient::new(
        AttachHandshakeMode::RawFramed,
        exec_sid,
        exec_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    )
    .with_expected_job_id(job_id)
    .with_expected_kind(AttachTicketKind::Exec);

    let ack2 = exec_client
        .connect(proxy.local_addr())
        .expect("connect exec over raw framed");
    assert_eq!(ack2.session_id, exec_sid);
    assert_eq!(ack2.control_ipv6, Some(expected_ipv6));
    assert_eq!(ack2.epoch, Some(epoch));

    exec_client.send_bytes(b"uname -a\n").expect("send exec");
    let echoed2 = exec_client
        .recv_exact_output(b"uname -a\n".len())
        .expect("recv exec");
    assert_eq!(echoed2, b"uname -a\n");
    exec_client.close(0).expect("close exec");
    exec_client.disconnect();

    let stats = proxy.stats();
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.rejected_invalid_ticket, 0);
    assert_eq!(stats.rejected_expired, 0);
    assert!(stats.bytes_client_to_warden > 0);
    assert!(stats.bytes_warden_to_client > 0);
}

#[test]
fn fail_closed_rejects_invalid_expired_tampered_unknown_and_oversized_tickets() {
    let job_id = JobId::new(4, 2002);
    let other_job = JobId::new(4, 9999);
    let epoch = PlacementEpoch(1);

    let trusted_key = AttachTicketKeyPair::generate(10).expect("gen trusted key");
    let untrusted_key = AttachTicketKeyPair::generate(99).expect("gen untrusted key");
    let verifier = Arc::new(AttachTicketVerifier::new([trusted_key.public_key()]));
    let issuer = AttachTicketIssuer::new(trusted_key);
    let untrusted_issuer = AttachTicketIssuer::new(untrusted_key);

    // Canary TCP listener acting as warden: MUST receive ZERO connections!
    let canary_listener = TcpListener::bind("127.0.0.1:0").expect("bind canary");
    canary_listener.set_nonblocking(true).unwrap();
    let canary_addr = canary_listener.local_addr().unwrap();

    let dir = Arc::new(InMemoryDirectory::new(64, 64));
    register_sandbox(&dir, job_id, 1, canary_addr, epoch);

    let proxy = AttachProxy::start(AttachProxyConfig::default(), verifier, dir)
        .expect("start attach proxy");
    let now = now_unix_ms();

    // 1. Expired ticket -> 401 + rejected_expired += 1
    let mut expired_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        1,
        epoch,
        AttachTicketKind::Pty,
        101,
        proxy.local_addr().to_string(),
        now.saturating_sub(120_000),
    );
    expired_claims.exp_unix_ms = now.saturating_sub(5_000);
    let expired_ticket = issuer.issue(&expired_claims).expect("issue expired");
    let mut c_exp = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        101,
        expired_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let err = c_exp.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 401, .. }),
        "expected 401 for expired ticket, got {err:?}"
    );

    // 2. Tampered signature -> 401 + rejected_invalid_ticket += 1
    let valid_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        1,
        epoch,
        AttachTicketKind::Pty,
        102,
        proxy.local_addr().to_string(),
        now,
    );
    let valid_ticket = issuer.issue(&valid_claims).expect("issue valid");
    let mut tampered_bytes = valid_ticket.as_bytes().to_vec();
    let last = tampered_bytes.len() - 1;
    tampered_bytes[last] = if tampered_bytes[last] == b'A' {
        b'B'
    } else {
        b'A'
    };
    let tampered_ticket = String::from_utf8(tampered_bytes).unwrap();
    let mut c_tampered = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        102,
        tampered_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let err = c_tampered.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 401, .. }),
        "expected 401 for tampered ticket, got {err:?}"
    );

    // 3. Unknown key id -> 401
    let unknown_ticket = untrusted_issuer
        .issue(&valid_claims)
        .expect("issue with unknown kid");
    let mut c_unknown = DirectAttachClient::new(
        AttachHandshakeMode::RawFramed,
        102,
        unknown_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let err = c_unknown.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 401, .. }),
        "expected 401 for unknown kid, got {err:?}"
    );

    // 4. Mismatched job_id -> 403
    let mut c_bad_job = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        102,
        valid_ticket.clone(),
        DEFAULT_MAX_REPLAY_BYTES,
    )
    .with_expected_job_id(other_job);
    let err = c_bad_job.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 403, .. }),
        "expected 403 for mismatched job_id, got {err:?}"
    );

    // 5. Mismatched session_id -> 403
    let mut c_bad_sid = DirectAttachClient::new(
        AttachHandshakeMode::RawFramed,
        999,
        valid_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    )
    .with_expected_session_id(999);
    let err = c_bad_sid.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 403, .. }),
        "expected 403 for mismatched session_id, got {err:?}"
    );

    // 6. Oversized ticket header (> MAX_ATTACH_TICKET_LEN) -> 413
    let huge_ticket = "A".repeat(MAX_ATTACH_TICKET_LEN + 64);
    let mut c_huge_http = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        103,
        huge_ticket.clone(),
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let err = c_huge_http.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 413, .. }),
        "expected 413 for oversized HTTP ticket, got {err:?}"
    );

    let mut c_huge_raw = DirectAttachClient::new(
        AttachHandshakeMode::RawFramed,
        103,
        huge_ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let err = c_huge_raw.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(err, DirectAttachError::Rejected { code: 413, .. }),
        "expected 413 for oversized raw ticket, got {err:?}"
    );

    // 7. Malformed HTTP request missing ticket header -> 400
    {
        let mut raw_sock = TcpStream::connect(proxy.local_addr()).unwrap();
        raw_sock
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        raw_sock
            .write_all(b"GET /attach HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        let mut reader = BufReader::new(raw_sock);
        reader.read_line(&mut resp).unwrap();
        assert!(
            resp.contains("400"),
            "expected 400 missing header, got {resp}"
        );
    }

    // Verify canary warden received ZERO connections!
    assert!(
        matches!(
            canary_listener.accept(),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
        ),
        "rejected tickets must never reach the warden control endpoint"
    );

    let stats = proxy.stats();
    assert_eq!(stats.accepted, 0);
    assert_eq!(stats.rejected_expired, 1);
    assert_eq!(stats.rejected_invalid_ticket, 7);
}

#[test]
fn edge_reconnect_resumes_exact_byte_offset_with_live_key_rotation() {
    let job_id = JobId::new(5, 3003);
    let session_id: u128 = 0xaaaa_bbbb_cccc_dddd;
    let epoch = PlacementEpoch(1);

    let key1 = AttachTicketKeyPair::generate(1).expect("gen key1");
    let key2 = AttachTicketKeyPair::generate(2).expect("gen key2");
    let verifier = Arc::new(AttachTicketVerifier::new([key1.public_key()]));
    let issuer = AttachTicketIssuer::new(key1);

    let warden = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        epoch,
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start warden");

    let dir = Arc::new(InMemoryDirectory::new(64, 64));
    register_sandbox(&dir, job_id, 1, warden.local_addr(), epoch);

    let proxy = AttachProxy::start(AttachProxyConfig::default(), verifier, dir)
        .expect("start attach proxy");

    let ticket1 = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            7,
            epoch,
            AttachTicketKind::Pty,
            session_id,
            proxy.local_addr().to_string(),
            now_unix_ms(),
        ))
        .expect("issue ticket1");

    let mut client = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        session_id,
        ticket1,
        DEFAULT_MAX_REPLAY_BYTES,
    );
    client.connect(proxy.local_addr()).expect("initial connect");

    // Exchange first chunk.
    let part1 = b"chunk-1:alpha-beta-";
    client.send_bytes(part1).expect("send part1");
    let mut full_received = client.recv_exact_output(part1.len()).expect("recv part1");
    assert_eq!(full_received, part1);
    assert_eq!(client.recv_offset(), part1.len() as u64);

    // Client disconnects mid-stream!
    client.disconnect();

    // While disconnected, warden keeps emitting stdout/PTY bytes AND client buffers stdin bytes.
    let offline_server_bytes = b"[offline-warden-output-12345]";
    warden
        .enqueue_server_output(session_id, offline_server_bytes)
        .expect("enqueue offline output");

    let offline_client_bytes = b"chunk-2:gamma-delta!";
    client
        .send_bytes(offline_client_bytes)
        .expect("buffer offline client bytes");

    // Perform live zero-downtime key rotation on issuer + proxy before reconnecting!
    proxy.add_ticket_key(key2.public_key());
    issuer.rotate_key(key2);
    assert!(proxy.remove_ticket_key(1));

    let ticket2 = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            7,
            epoch,
            AttachTicketKind::Pty,
            session_id,
            proxy.local_addr().to_string(),
            now_unix_ms(),
        ))
        .expect("issue ticket2 with rotated kid=2");

    client.set_ticket(ticket2);
    client
        .connect(proxy.local_addr())
        .expect("reconnect with rotated key");

    // Client must receive exact unacknowledged offline server bytes + echoed offline client bytes
    // with ZERO lost and ZERO duplicated bytes!
    let expected_after_reconnect_len = offline_server_bytes.len() + offline_client_bytes.len();
    let resumed_bytes = client
        .recv_exact_output(expected_after_reconnect_len)
        .expect("recv resumed bytes");
    full_received.extend_from_slice(&resumed_bytes);

    let mut expected_total = Vec::new();
    expected_total.extend_from_slice(part1);
    expected_total.extend_from_slice(offline_server_bytes);
    expected_total.extend_from_slice(offline_client_bytes);
    assert_eq!(
        full_received, expected_total,
        "zero lost and zero duplicated bytes across edge reconnect"
    );

    let st = warden.session_state(session_id).expect("warden state");
    let mut expected_stdin = Vec::new();
    expected_stdin.extend_from_slice(part1);
    expected_stdin.extend_from_slice(offline_client_bytes);
    assert_eq!(st.received_stdin, expected_stdin);

    let stats = proxy.stats();
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.resumed_sessions, 1);
    assert_eq!(stats.move_cutovers, 0);
}

#[test]
fn live_sandbox_move_cutover_resumes_exact_offset_and_rejects_stale_epoch() {
    let job_id = JobId::new(6, 4004);
    let session_id: u128 = 0xdead_beef_cafe_babe;
    let epoch1 = PlacementEpoch(1);
    let epoch2 = PlacementEpoch(2);

    let key = AttachTicketKeyPair::generate(1).expect("gen key");
    let verifier = Arc::new(AttachTicketVerifier::new([key.public_key()]));
    let issuer = AttachTicketIssuer::new(key);

    let mut warden_a = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        epoch1,
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start warden A");
    let warden_b = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        epoch2,
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start warden B");

    let dir = Arc::new(InMemoryDirectory::new(64, 64));
    register_sandbox(&dir, job_id, 1, warden_a.local_addr(), epoch1);

    let proxy = AttachProxy::start(AttachProxyConfig::default(), verifier, dir.clone())
        .expect("start attach proxy");

    let ticket_e1 = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            9,
            epoch1,
            AttachTicketKind::Exec,
            session_id,
            proxy.local_addr().to_string(),
            now_unix_ms(),
        ))
        .expect("issue epoch1 ticket");

    let mut client = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        session_id,
        ticket_e1.clone(),
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let ack1 = client
        .connect(proxy.local_addr())
        .expect("connect on epoch 1");
    assert_eq!(ack1.session_id, session_id);
    assert_eq!(ack1.epoch, None);

    let pre_move = b"before-move-stream-data|";
    client.send_bytes(pre_move).expect("send pre_move");
    let mut full_received = client
        .recv_exact_output(pre_move.len())
        .expect("recv pre_move");
    assert_eq!(full_received, pre_move);

    // Live sandbox move: disconnect, migrate session state A -> B, advance placement to epoch 2.
    client.disconnect();
    let migrated_state = warden_a
        .export_session(session_id)
        .expect("export session from warden A");
    warden_a.shutdown();

    warden_b.import_session(migrated_state);
    let during_move_output = b"[emitted-on-warden-B-during-cutover]";
    warden_b
        .enqueue_server_output(session_id, during_move_output)
        .expect("enqueue output on warden B");

    register_sandbox(&dir, job_id, 2, warden_b.local_addr(), epoch2);

    // Stale epoch-1 ticket MUST be rejected fail-closed with 409 Conflict!
    client.set_ticket(ticket_e1);
    let stale_err = client.connect(proxy.local_addr()).unwrap_err();
    assert!(
        matches!(stale_err, DirectAttachError::Rejected { code: 409, .. }),
        "expected 409 for stale epoch ticket, got {stale_err:?}"
    );

    // Buffer new client input before reconnecting with epoch-2 ticket.
    let post_move = b"after-move-stream-data!";
    client
        .send_bytes(post_move)
        .expect("buffer post_move bytes");

    let ticket_e2 = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            9,
            epoch2,
            AttachTicketKind::Exec,
            session_id,
            proxy.local_addr().to_string(),
            now_unix_ms(),
        ))
        .expect("issue epoch2 ticket");
    client.set_ticket(ticket_e2);

    let ack2 = client
        .connect(proxy.local_addr())
        .expect("reconnect on epoch 2");
    assert_eq!(ack2.session_id, session_id);
    assert_eq!(ack2.epoch, None);
    assert_eq!(ack2.control_ipv6, None);

    let resumed = client
        .recv_exact_output(during_move_output.len() + post_move.len())
        .expect("recv resumed bytes from warden B");
    full_received.extend_from_slice(&resumed);

    let mut expected_total = Vec::new();
    expected_total.extend_from_slice(pre_move);
    expected_total.extend_from_slice(during_move_output);
    expected_total.extend_from_slice(post_move);
    assert_eq!(
        full_received, expected_total,
        "zero lost and zero duplicated bytes across live sandbox move"
    );

    let st_b = warden_b
        .session_state(session_id)
        .expect("warden B session state");
    let mut expected_stdin = Vec::new();
    expected_stdin.extend_from_slice(pre_move);
    expected_stdin.extend_from_slice(post_move);
    assert_eq!(st_b.received_stdin, expected_stdin);

    let stats = proxy.stats();
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.rejected_stale_epoch, 1);
    assert_eq!(stats.resumed_sessions, 1);
    assert_eq!(stats.move_cutovers, 1);
}

#[test]
fn cli_attach_proxy_subprocess_smoke_test() {
    let job_id = JobId::new(2, 777);
    let session_id: u128 = 0x0123_4567_89ab_cdef;
    let epoch = PlacementEpoch(3);

    let key = AttachTicketKeyPair::generate(7).expect("gen cli key");
    let pubkey_hex = encode_hex(&key.public_key().public_key);
    let issuer = AttachTicketIssuer::new(key);

    let tmp = TempDirGuard::new("attach-proxy-cli");
    let key_file = tmp.path().join("ticket_kid7.hex");
    std::fs::write(&key_file, &pubkey_hex).expect("write pubkey file");

    let warden = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        epoch,
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start warden");

    let route_arg = format!("{}={}@{}", job_id, warden.local_addr(), epoch.0);
    let key_arg = format!("7:{}", key_file.display());

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-edge"))
            .args([
                "attach-proxy",
                "--listen",
                "127.0.0.1:0",
                "--ticket-pubkey-file",
                &key_arg,
                "--route",
                &route_arg,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-edge attach-proxy"),
    );

    let mut ready_line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut ready_line)
        .expect("read ready line");
    assert!(
        ready_line.contains("attach-proxy ready"),
        "unexpected ready line: {ready_line:?}"
    );
    let proxy_addr: SocketAddr = ready_line
        .split_whitespace()
        .find_map(|w| w.strip_prefix("listen="))
        .unwrap_or_else(|| panic!("missing listen= in {ready_line:?}"))
        .parse()
        .expect("parse listen addr");

    // 1. Invalid ticket must be rejected by the CLI subprocess.
    {
        let mut sock = TcpStream::connect_timeout(&proxy_addr, Duration::from_secs(2)).unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let req = format!(
            "GET /attach HTTP/1.1\r\nHost: cli\r\n{ATTACH_TICKET_HEADER}: invalid-token\r\n\r\n"
        );
        sock.write_all(req.as_bytes()).unwrap();
        let mut status = String::new();
        BufReader::new(sock).read_line(&mut status).unwrap();
        assert!(status.contains("401"), "expected 401, got {status:?}");
    }

    // 2. Valid signed ticket connects and exchanges bidirectional bytes through the CLI subprocess.
    let ticket = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            11,
            epoch,
            AttachTicketKind::Pty,
            session_id,
            proxy_addr.to_string(),
            now_unix_ms(),
        ))
        .expect("issue ticket");

    let mut client = DirectAttachClient::new(
        AttachHandshakeMode::HttpUpgrade,
        session_id,
        ticket,
        DEFAULT_MAX_REPLAY_BYTES,
    );
    let ack = client.connect(proxy_addr).expect("connect to cli proxy");
    assert_eq!(ack.session_id, session_id);
    assert_eq!(ack.epoch, None);

    client.send_bytes(b"cli-smoke-ping\n").expect("send");
    let got = client
        .recv_exact_output(b"cli-smoke-ping\n".len())
        .expect("recv");
    assert_eq!(got, b"cli-smoke-ping\n");
    client.close(0).expect("close");
    client.disconnect();
    // ChildGuard drops here, killing and reaping the subprocess cleanly.
}

#[test]
fn rejects_duplicate_rvisor_headers_and_bare_crlf_with_400() {
    let job_id = JobId::new(8, 5005);
    let epoch = PlacementEpoch(1);

    let key = AttachTicketKeyPair::generate(1).expect("gen key");
    let verifier = Arc::new(AttachTicketVerifier::new([key.public_key()]));
    let issuer = AttachTicketIssuer::new(key);

    // Canary warden listener: MUST receive ZERO connections.
    let canary_listener = TcpListener::bind("127.0.0.1:0").expect("bind canary");
    canary_listener.set_nonblocking(true).unwrap();
    let canary_addr = canary_listener.local_addr().unwrap();

    let dir = Arc::new(InMemoryDirectory::new(64, 64));
    register_sandbox(&dir, job_id, 1, canary_addr, epoch);

    let proxy = AttachProxy::start(AttachProxyConfig::default(), verifier, dir)
        .expect("start attach proxy");

    let valid_ticket = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            1,
            epoch,
            AttachTicketKind::Pty,
            42,
            proxy.local_addr().to_string(),
            now_unix_ms(),
        ))
        .expect("issue valid ticket");

    let send_raw_http = |raw_req: &str| -> String {
        let mut sock = TcpStream::connect(proxy.local_addr()).expect("connect");
        sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        sock.write_all(raw_req.as_bytes()).expect("write");
        let mut status = String::new();
        BufReader::new(sock)
            .read_line(&mut status)
            .expect("read status");
        status
    };

    // 1. Duplicate X-Rvisor-Attach-Ticket header -> 400.
    let dup_ticket = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\r\n"
    );
    let resp = send_raw_http(&dup_ticket);
    assert!(
        resp.contains("400"),
        "expected 400 for duplicate ticket header, got {resp:?}"
    );

    // 2. Duplicate X-Rvisor-Resume-Offset -> 400.
    let dup_resume = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\
         {RESUME_OFFSET_HEADER}: 0\r\n\
         {RESUME_OFFSET_HEADER}: 10\r\n\r\n"
    );
    let resp = send_raw_http(&dup_resume);
    assert!(
        resp.contains("400"),
        "expected 400 for duplicate resume offset header, got {resp:?}"
    );

    // 3. Duplicate X-Rvisor-Send-Offset -> 400.
    let dup_send = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\
         {SEND_OFFSET_HEADER}: 0\r\n\
         {SEND_OFFSET_HEADER}: 5\r\n\r\n"
    );
    let resp = send_raw_http(&dup_send);
    assert!(
        resp.contains("400"),
        "expected 400 for duplicate send offset header, got {resp:?}"
    );

    // 4. Duplicate X-Rvisor-Job-Id -> 400.
    let dup_job = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\
         {EXPECTED_JOB_ID_HEADER}: job-00400000000004wd job-000g00000000001a job-zzzg000000000000\r\n\
         {EXPECTED_JOB_ID_HEADER}: job-00400000000004wd job-000g00000000001a job-zzzg000000000000\r\n\r\n"
    );
    let resp = send_raw_http(&dup_job);
    assert!(
        resp.contains("400"),
        "expected 400 for duplicate job_id header, got {resp:?}"
    );

    // 5. Duplicate X-Rvisor-Session-Id -> 400.
    let dup_sid = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\
         {EXPECTED_SESSION_ID_HEADER}: 42\r\n\
         {EXPECTED_SESSION_ID_HEADER}: 42\r\n\r\n"
    );
    let resp = send_raw_http(&dup_sid);
    assert!(
        resp.contains("400"),
        "expected 400 for duplicate session_id header, got {resp:?}"
    );

    // 6. Duplicate X-Rvisor-Kind -> 400.
    let dup_kind = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\
         {EXPECTED_KIND_HEADER}: pty\r\n\
         {EXPECTED_KIND_HEADER}: exec\r\n\r\n"
    );
    let resp = send_raw_http(&dup_kind);
    assert!(
        resp.contains("400"),
        "expected 400 for duplicate kind header, got {resp:?}"
    );

    // 7. Bare LF smuggling inside a header line -> 400.
    let bare_lf_header = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\nX-Smuggled: 1\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\r\n"
    );
    let resp = send_raw_http(&bare_lf_header);
    assert!(
        resp.contains("400"),
        "expected 400 for bare LF in header line, got {resp:?}"
    );

    // 8. Bare CR smuggling inside a header line -> 400.
    let bare_cr_header = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: x\rX-Smuggled: 1\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\r\n"
    );
    let resp = send_raw_http(&bare_cr_header);
    assert!(
        resp.contains("400"),
        "expected 400 for bare CR in header line, got {resp:?}"
    );

    // 9. Bare LF in request line -> 400.
    let bare_lf_req_line = format!(
        "GET /attach HTTP/1.1\nHost: x\r\n\
         {ATTACH_TICKET_HEADER}: {valid_ticket}\r\n\r\n"
    );
    let resp = send_raw_http(&bare_lf_req_line);
    assert!(
        resp.contains("400"),
        "expected 400 for bare LF in request line, got {resp:?}"
    );

    assert!(
        matches!(
            canary_listener.accept(),
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
        ),
        "malformed requests must never reach the warden control endpoint"
    );

    let stats = proxy.stats();
    assert_eq!(stats.accepted, 0);
    assert_eq!(stats.rejected_invalid_ticket, 9);
}

#[test]
fn slowloris_trickle_aborted_within_total_handshake_timeout() {
    let key = AttachTicketKeyPair::generate(1).expect("gen key");
    let verifier = Arc::new(AttachTicketVerifier::new([key.public_key()]));
    let dir = Arc::new(InMemoryDirectory::new(64, 64));

    let handshake_timeout = Duration::from_millis(250);
    let cfg = AttachProxyConfig {
        handshake_timeout,
        ..AttachProxyConfig::default()
    };
    let proxy = AttachProxy::start(cfg, verifier, dir).expect("start attach proxy");

    let mut sock = TcpStream::connect(proxy.local_addr()).expect("connect");
    sock.set_nodelay(true).unwrap();
    sock.set_nonblocking(true).unwrap();

    // Trickle 1 byte every 25ms (well below RELAY_POLL_SLICE = 100ms) so a per-read
    // timeout would never fire; the single total handshake_timeout must abort us.
    let payload = b"GET /attach HTTP/1.1\r\nHost: slowloris\r\nX-Pad: ";
    let started = Instant::now();
    let mut closed = false;
    let mut probe = [0u8; 64];

    for i in 0..80 {
        let byte = if i < payload.len() { payload[i] } else { b'a' };
        if sock.write_all(&[byte]).is_err() {
            closed = true;
            break;
        }
        match sock.read(&mut probe) {
            Ok(0) => {
                closed = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => {
                closed = true;
                break;
            }
            Ok(_) => {}
        }
        if started.elapsed() > Duration::from_secs(2) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let elapsed = started.elapsed();
    assert!(
        closed,
        "slowloris trickle should be aborted by total handshake_timeout, elapsed={elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1200),
        "slowloris trickle was not aborted promptly within total handshake_timeout ({handshake_timeout:?}): elapsed={elapsed:?}"
    );
    assert_eq!(proxy.stats().accepted, 0);
}

#[test]
fn shutdown_returns_promptly_while_client_mid_handshake() {
    let key = AttachTicketKeyPair::generate(1).expect("gen key");
    let verifier = Arc::new(AttachTicketVerifier::new([key.public_key()]));
    let dir = Arc::new(InMemoryDirectory::new(64, 64));

    // Use a long handshake_timeout (10s) so any bug that blocks on handshake_timeout
    // during shutdown() will clearly fail the promptness assertion.
    let cfg = AttachProxyConfig {
        handshake_timeout: Duration::from_secs(10),
        ..AttachProxyConfig::default()
    };
    let mut proxy = AttachProxy::start(cfg, verifier, dir).expect("start attach proxy");

    // Client 1: stalled mid-HTTP-handshake.
    let mut http_stalled = TcpStream::connect(proxy.local_addr()).expect("connect http");
    http_stalled
        .write_all(b"GET /attach HTTP/1.1\r\nHost: stalled\r\n")
        .expect("write partial http");

    // Client 2: stalled mid-raw-RVAT-handshake.
    let mut raw_stalled = TcpStream::connect(proxy.local_addr()).expect("connect raw");
    let mut partial_raw = Vec::from(RAW_ATTACH_MAGIC);
    partial_raw.extend_from_slice(&[1, 0]);
    raw_stalled
        .write_all(&partial_raw)
        .expect("write partial raw");

    // Give both session threads a moment to enter read_handshake.
    std::thread::sleep(Duration::from_millis(50));

    let t0 = Instant::now();
    proxy.shutdown();
    let elapsed = t0.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "AttachProxy::shutdown() blocked for {elapsed:?} while clients were mid-handshake (handshake_timeout=10s)"
    );
    drop(http_stalled);
    drop(raw_stalled);
}

#[test]
fn http_upgrade_101_omits_internal_control_and_epoch_headers() {
    let key = AttachTicketKeyPair::generate(1).expect("gen key");
    let issuer = AttachTicketIssuer::new(key.clone());
    let verifier = Arc::new(AttachTicketVerifier::new([key.public_key()]));

    let job_id = JobId::new(4, 9001);
    let epoch = PlacementEpoch(7);
    let session_id: u128 = 0xaaaa_bbbb_cccc_dddd;

    let warden = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        epoch,
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .expect("start warden");

    let dir = Arc::new(InMemoryDirectory::new(64, 64));
    register_sandbox(&dir, job_id, 1, warden.local_addr(), epoch);

    let proxy = AttachProxy::start(AttachProxyConfig::default(), verifier, dir)
        .expect("start attach proxy");

    let ticket = issuer
        .issue(&AttachTicketClaims::with_default_ttl(
            job_id,
            1,
            epoch,
            AttachTicketKind::Pty,
            session_id,
            proxy.local_addr().to_string(),
            now_unix_ms(),
        ))
        .expect("issue ticket");

    let mut sock = TcpStream::connect(proxy.local_addr()).expect("connect");
    let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
    let req = format!(
        "GET /attach HTTP/1.1\r\n\
         Host: {}\r\n\
         Upgrade: rvisor-attach\r\n\
         Connection: Upgrade\r\n\
         {ATTACH_TICKET_HEADER}: {ticket}\r\n\r\n",
        proxy.local_addr()
    );
    sock.write_all(req.as_bytes()).expect("write request");

    let mut buf = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let n = sock.read(&mut chunk).expect("read response");
        assert!(n > 0, "unexpected EOF before 101 headers complete");
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("header terminator");
    let headers = std::str::from_utf8(&buf[..header_end]).expect("utf8 headers");
    assert!(
        headers.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
        "expected 101 response, got: {headers}"
    );
    let lower = headers.to_ascii_lowercase();
    assert!(
        !lower.contains("x-rvisor-control-ipv6"),
        "101 response leaked X-Rvisor-Control-Ipv6: {headers}"
    );
    assert!(
        !lower.contains("x-rvisor-placement-epoch"),
        "101 response leaked X-Rvisor-Placement-Epoch: {headers}"
    );
}
