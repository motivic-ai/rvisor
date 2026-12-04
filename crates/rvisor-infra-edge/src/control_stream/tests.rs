use std::io::{self, Read};
use std::net::TcpStream;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::router::{LocationLookup, LookupResult, SandboxLocation};

use super::*;

struct StaticLocation {
    job_id: JobId,
    loc: SandboxLocation,
}

impl LocationLookup for StaticLocation {
    fn lookup_location(&self, job_id: JobId) -> LookupResult<SandboxLocation> {
        if job_id == self.job_id {
            LookupResult::Found(self.loc.clone())
        } else {
            LookupResult::NotFound
        }
    }
}

fn wait_for_active(router: &ControlStreamRouter, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if router.active_connections() == expected {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        router.active_connections(),
        expected,
        "timed out waiting for active_connections == {expected}"
    );
}

#[test]
fn control_ipv6_derivation_roundtrips() {
    let sid = JobId::new(17, 0x0102_0304_0506_0708);
    let addr = derive_control_ipv6(DEFAULT_CONTROL_PREFIX_48, sid);
    assert_eq!(
        extract_sandbox_from_control_ipv6(DEFAULT_CONTROL_PREFIX_48, addr),
        Some(sid)
    );
    let wrong_prefix = [0xfd, 0x00, 0x00, 0x00, 0x00, 0x00];
    assert_eq!(extract_sandbox_from_control_ipv6(wrong_prefix, addr), None);
}

#[test]
fn resumable_byte_stream_deduplicates_and_replays_exact_offsets() {
    let mut s = ResumableByteStream::new(99, 64);
    assert_eq!(s.enqueue_outbound(b"hello "), 0);
    assert_eq!(s.enqueue_outbound(b"world!"), 6);
    assert_eq!(s.replay_from(0).unwrap(), b"hello world!");
    s.apply_peer_ack(6);
    assert_eq!(s.replay_from(6).unwrap(), b"world!");
    assert!(matches!(
        s.replay_from(3),
        Err(ControlStreamError::ReplayWindowExceeded { .. })
    ));

    // Inbound partial overlap & duplicate suppression
    assert_eq!(s.receive_inbound(0, b"abcd").unwrap(), b"abcd");
    assert_eq!(s.receive_inbound(0, b"abcd").unwrap(), b""); // pure dup
    assert_eq!(s.receive_inbound(2, b"cdef").unwrap(), b"ef"); // partial overlap
    assert_eq!(s.recv_next_offset(), 6);
}

#[test]
fn control_router_config_debug_redacts_auth_key() {
    let secret = b"super-secret-control-key-987654321".to_vec();
    let cfg = ControlRouterConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
        auth_key: secret.clone(),
        connect_timeout: Duration::from_secs(2),
    };
    let rendered = format!("{cfg:?}");
    assert!(
        rendered.contains("<redacted>"),
        "expected <redacted> in Debug output: {rendered}"
    );
    let secret_debug = format!("{secret:?}");
    assert!(
        !rendered.contains(&secret_debug),
        "Debug output leaked raw auth_key bytes: {rendered}"
    );
    assert!(
        !rendered.contains("super-secret-control-key"),
        "Debug output leaked auth_key plaintext: {rendered}"
    );
}

#[test]
fn control_stream_router_shutdown_terminates_idle_connections() {
    let job_id = JobId::new(1, 42);
    let auth_key = b"idle-shutdown-test-key".to_vec();

    let mut warden = WardenControlEndpoint::start(
        "127.0.0.1:0".parse().unwrap(),
        DEFAULT_CONTROL_PREFIX_48,
        PlacementEpoch(1),
        DEFAULT_MAX_REPLAY_BYTES,
        true,
    )
    .unwrap();

    let loc = Arc::new(StaticLocation {
        job_id,
        loc: SandboxLocation {
            job_id,
            worker_id: 1,
            worker_addr: warden.local_addr(),
            epoch: PlacementEpoch(1),
            network_id: 1,
            region_id: 1,
        },
    });

    let mut router = ControlStreamRouter::start(
        ControlRouterConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            auth_key: auth_key.clone(),
            connect_timeout: Duration::from_secs(2),
        },
        loc,
    )
    .unwrap();

    // 1. Idle pre-handshake TCP client (connected, never sends Open).
    let _idle_raw = TcpStream::connect(router.local_addr()).unwrap();

    // 2. Idle established relayed session (Open/OpenAck complete, then quiet).
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let token = ControlAuthToken::sign(
        &auth_key,
        0xCAFE_BABE,
        job_id,
        7,
        now_ms + 60_000,
        ControlStreamKind::Exec,
    );
    let mut client = ResumableControlClient::new(token, DEFAULT_MAX_REPLAY_BYTES);
    client.connect(router.local_addr()).unwrap();

    wait_for_active(&router, 2, Duration::from_secs(2));

    let started = Instant::now();
    router.shutdown();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown() took too long with idle connections: {elapsed:?}"
    );
    assert_eq!(router.active_connections(), 0);

    let warden_started = Instant::now();
    warden.shutdown();
    assert!(
        warden_started.elapsed() < Duration::from_secs(2),
        "warden.shutdown() took too long"
    );
}

#[test]
fn control_stream_router_enforces_max_connections() {
    let job_id = JobId::new(2, 99);
    let loc = Arc::new(StaticLocation {
        job_id,
        loc: SandboxLocation {
            job_id,
            worker_id: 1,
            worker_addr: "127.0.0.1:1".parse().unwrap(),
            epoch: PlacementEpoch(1),
            network_id: 1,
            region_id: 1,
        },
    });

    let mut router = ControlStreamRouter::start_with_max_connections(
        ControlRouterConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            control_prefix_48: DEFAULT_CONTROL_PREFIX_48,
            auth_key: b"cap-test-key".to_vec(),
            connect_timeout: Duration::from_secs(2),
        },
        loc,
        2,
    )
    .unwrap();

    let c1 = TcpStream::connect(router.local_addr()).unwrap();
    let c2 = TcpStream::connect(router.local_addr()).unwrap();
    wait_for_active(&router, 2, Duration::from_secs(2));

    // Third connection exceeds max_connections=2 and must be rejected/closed immediately.
    let mut c3 = TcpStream::connect(router.local_addr()).unwrap();
    c3.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    let mut buf = [0u8; 16];
    match c3.read(&mut buf) {
        Ok(0) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
            ) => {}
        other => panic!("expected rejected excess connection to close cleanly, got {other:?}"),
    }
    assert!(router.active_connections() <= 2);

    drop(c1);
    drop(c2);
    wait_for_active(&router, 0, Duration::from_secs(2));
    router.shutdown();
}
