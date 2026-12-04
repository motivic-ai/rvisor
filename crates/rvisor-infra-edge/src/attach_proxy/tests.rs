use std::io;
use std::net::SocketAddr;

use rvisor_protocol::{JobId, PlacementEpoch};

use super::client::read_http_upgrade_response;
use super::config::{
    AttachProxyConfig, RESP_SERVER_ACK_OFFSET_HEADER, RESP_SERVER_SEND_OFFSET_HEADER,
    RESP_SESSION_ID_HEADER, SessionEpochTracker,
};
use super::handshake::parse_job_id_str;

#[test]
fn parse_job_id_and_session_tracker_bounded() {
    assert_eq!(
        parse_job_id_str(&JobId::new(7, 42).to_string()).unwrap(),
        JobId::new(7, 42)
    );
    assert!(parse_job_id_str("7:42").is_err());
    assert!(parse_job_id_str("bad").is_err());

    let mut tr = SessionEpochTracker::new(2);
    let a1: SocketAddr = "127.0.0.1:1001".parse().unwrap();
    let a2: SocketAddr = "127.0.0.1:1002".parse().unwrap();
    assert_eq!(tr.record(1, PlacementEpoch(1), a1), (false, false));
    assert_eq!(tr.record(1, PlacementEpoch(1), a1), (true, false));
    assert_eq!(tr.record(1, PlacementEpoch(2), a2), (true, true));
    assert_eq!(tr.record(2, PlacementEpoch(1), a1), (false, false));
    // Evicts session 1 because cap == 2.
    assert_eq!(tr.record(3, PlacementEpoch(1), a1), (false, false));
    assert_eq!(tr.record(1, PlacementEpoch(2), a2), (false, false));
}

#[test]
fn http_upgrade_response_parses_without_internal_headers() {
    let raw = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: rvisor-attach\r\n\
         Connection: Upgrade\r\n\
         {RESP_SESSION_ID_HEADER}: 42\r\n\
         {RESP_SERVER_ACK_OFFSET_HEADER}: 10\r\n\
         {RESP_SERVER_SEND_OFFSET_HEADER}: 20\r\n\r\n"
    );
    let mut cursor = io::Cursor::new(raw.as_bytes());
    let (ack, leftover) = read_http_upgrade_response(&mut cursor).unwrap();
    assert_eq!(ack.session_id, 42);
    assert_eq!(ack.control_ipv6, None);
    assert_eq!(ack.epoch, None);
    assert_eq!(ack.server_ack_offset, 10);
    assert_eq!(ack.server_send_offset, 20);
    assert!(leftover.is_empty());
}

#[test]
fn attach_proxy_config_debug_redacts_warden_auth_key() {
    let cfg = AttachProxyConfig {
        warden_auth_key: b"super-secret-hmac-key-999".to_vec(),
        ..AttachProxyConfig::default()
    };
    let rendered = format!("{cfg:?}");
    assert!(
        rendered.contains("warden_auth_key: \"<redacted>\""),
        "expected redacted placeholder in Debug output: {rendered}"
    );
    assert!(
        !rendered.contains("super-secret"),
        "Debug output leaked warden_auth_key: {rendered}"
    );
    assert!(
        !rendered.contains("115, 117, 112"),
        "Debug output leaked raw warden_auth_key bytes: {rendered}"
    );
}
