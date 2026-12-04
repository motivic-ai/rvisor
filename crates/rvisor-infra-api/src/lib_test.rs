use super::*;
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

#[test]
fn shutdown_wakes_blocking_accept_on_unspecified_bind() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut srv = ApiServer::start(ApiConfig::new(
        "0.0.0.0:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log),
    ))
    .expect("start api");
    let port = srv.local_addr().port();
    let started = Instant::now();
    srv.shutdown();
    assert!(started.elapsed() < Duration::from_secs(2), "shutdown hung");
    assert!(
        TcpStream::connect(("127.0.0.1", port)).is_err(),
        "listener still open"
    );
}

#[test]
fn start_rejects_rpc_tls_pem_without_rpc_listen_addr() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let cfg = ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
        .with_rpc_tls_pem(b"cert".to_vec(), b"key".to_vec());
    let err = match ApiServer::start(cfg) {
        Ok(_) => panic!("expected InvalidInput error when rpc_tls_pem set without rpc_listen"),
        Err(e) => e,
    };
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert!(
        err.to_string().contains("rpc_listen_addr"),
        "unexpected error: {err}"
    );
}

#[test]
fn effective_max_version_waiters_clamps_to_quarter_and_leaves_room_for_requests() {
    let cases = [
        (1usize, 0usize),
        (2, 0),
        (8, 2),
        (128, 32),
        (256, 64),
        (1024, 64),
    ];
    for (max_conn, expected_waiters) in cases {
        let waiters = effective_max_version_waiters(DEFAULT_MAX_VERSION_WAITERS, max_conn);
        assert_eq!(
            waiters, expected_waiters,
            "max_connections={max_conn} default cap"
        );
        let attaches = (max_conn / 2).max(1);
        if max_conn >= 2 {
            assert!(
                attaches + waiters < max_conn,
                "max_connections={max_conn}: attaches={attaches} + waiters={waiters} must leave room"
            );
        }
    }
    // Explicit higher configured cap is still bounded by max_connections / 4.
    assert_eq!(effective_max_version_waiters(500, 1024), 256);
    assert_eq!(effective_max_version_waiters(500, 1), 0);
}
