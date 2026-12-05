use std::io::{Cursor, Write};
use std::net::Shutdown;

use rvisor_guest::agent::{
    AgentConfig, AgentError, CONTROL_ERR_MALFORMED_FRAME, CONTROL_ERR_PAYLOAD_TOO_LARGE,
    CONTROL_ERR_UNEXPECTED_MESSAGE, serve,
};
use rvisor_protocol::{FrameHeader, MAX_EXEC_TIMEOUT_MS, PROTOCOL_VERSION, RuntimeControlMessage};

use crate::harness::{
    AgentSession, LONG_TIMEOUT_MS, exited, require_sh, send_default_frame, sh_exec,
};

#[test]
fn max_concurrent_execs_zero_is_rejected() {
    let cfg = AgentConfig {
        max_concurrent_execs: 0,
        ..AgentConfig::default()
    };
    let res = serve(Cursor::new(Vec::new()), Vec::new(), cfg);
    assert!(
        matches!(res, Err(AgentError::InvalidConfig(_))),
        "expected InvalidConfig, got {res:?}"
    );
}

#[test]
fn hello_negotiation_second_hello_and_unsupported_messages() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);
    assert_eq!(ver, PROTOCOL_VERSION);

    // Second Hello re-negotiates as the warden does and keeps the session open.
    assert_eq!(session.handshake(2), PROTOCOL_VERSION);

    // Unsupported version ranges return UNEXPECTED_MESSAGE and keep the session open.
    for (corr, (min_v, max_v)) in [(3, (1, 2)), (4, (99, 100)), (5, (3, 2))] {
        send_default_frame(
            session.client(),
            corr,
            &RuntimeControlMessage::Hello {
                min_protocol_version: min_v,
                max_protocol_version: max_v,
            },
        );
        assert_eq!(
            session.recv_error_code(corr),
            CONTROL_ERR_UNEXPECTED_MESSAGE
        );
    }

    // Known message not supported by the Vivid agent gets UNEXPECTED_MESSAGE and keeps open.
    session.send(ver, 6, &RuntimeControlMessage::QueryStatus);
    assert_eq!(session.recv_error_code(6), CONTROL_ERR_UNEXPECTED_MESSAGE);

    // Unknown msg_type with intact frame boundaries gets MALFORMED_FRAME (matching warden) and keeps open.
    let mut raw = FrameHeader {
        version: ver,
        msg_type: 999,
        payload_len: 3,
        correlation_id: 7,
    }
    .encode()
    .to_vec();
    raw.extend_from_slice(&[1, 2, 3]);
    session.send_raw(&raw);
    assert_eq!(session.recv_error_code(7), CONTROL_ERR_MALFORMED_FRAME);

    // Session is still healthy after all of the above.
    assert_eq!(
        session.exec(ver, 8, sh_exec("printf ok", LONG_TIMEOUT_MS)),
        exited(0, b"ok", b"")
    );
    assert!(session.close_and_join().is_ok());
}

#[test]
fn messages_before_hello_match_warden() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());

    // Unsupported control message before Hello returns UNEXPECTED_MESSAGE and keeps open.
    send_default_frame(session.client(), 10, &RuntimeControlMessage::QueryStatus);
    assert_eq!(session.recv_error_code(10), CONTROL_ERR_UNEXPECTED_MESSAGE);

    // Valid v3 Exec before Hello runs and keeps session open, matching warden where Hello is optional.
    assert_eq!(
        session.exec(
            PROTOCOL_VERSION,
            11,
            sh_exec("printf pre-hello", LONG_TIMEOUT_MS),
        ),
        exited(0, b"pre-hello", b"")
    );

    // Hello after prior messages still negotiates cleanly.
    assert_eq!(session.handshake(12), PROTOCOL_VERSION);
    assert!(session.close_and_join().is_ok());
}

#[test]
fn invalid_exec_payload_replies_and_keeps_session_open() {
    if !require_sh() {
        return;
    }

    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(1);

    // 1. Exec with argc == 0 (fails RuntimeExec::decode with InvalidField).
    let empty_argv_payload = [0u8, 0u8];
    let mut raw1 = FrameHeader {
        version: ver,
        msg_type: 115,
        payload_len: empty_argv_payload.len() as u32,
        correlation_id: 20,
    }
    .encode()
    .to_vec();
    raw1.extend_from_slice(&empty_argv_payload);
    session.send_raw(&raw1);
    assert_eq!(session.recv_error_code(20), CONTROL_ERR_MALFORMED_FRAME);

    // 2. Valid Exec bytes plus trailing garbage bytes (fails decode with TrailingBytes).
    let mut valid_frame = RuntimeControlMessage::Exec(sh_exec("true", LONG_TIMEOUT_MS))
        .encode_frame_with_version(ver, 21)
        .unwrap();
    let orig_len = u32::from_le_bytes(valid_frame[8..12].try_into().unwrap());
    valid_frame[8..12].copy_from_slice(&(orig_len + 2).to_le_bytes());
    valid_frame.extend_from_slice(&[0xAA, 0xBB]);
    session.send_raw(&valid_frame);
    assert_eq!(session.recv_error_code(21), CONTROL_ERR_MALFORMED_FRAME);

    // 3. Exec with timeout_ms == 0 or timeout_ms > MAX_EXEC_TIMEOUT_MS (fails RuntimeExec::decode).
    for (corr, bad_timeout) in [(22u64, 0u64), (23u64, MAX_EXEC_TIMEOUT_MS + 1)] {
        let mut frame = RuntimeControlMessage::Exec(sh_exec("true", LONG_TIMEOUT_MS))
            .encode_frame_with_version(ver, corr)
            .unwrap();
        let start = frame.len() - 8;
        frame[start..].copy_from_slice(&bad_timeout.to_le_bytes());
        session.send_raw(&frame);
        assert_eq!(session.recv_error_code(corr), CONTROL_ERR_MALFORMED_FRAME);
    }

    // 4. Valid Exec on the same session succeeds.
    assert_eq!(
        session.exec(ver, 24, sh_exec("printf recovered", LONG_TIMEOUT_MS)),
        exited(0, b"recovered", b"")
    );
    assert!(session.close_and_join().is_ok());
}

#[test]
fn exec_framed_below_the_protocol_version_is_refused_and_closes() {
    let mut session = AgentSession::start(AgentConfig::default());
    session.handshake(1);

    // No version below `PROTOCOL_VERSION` exists any more: an Exec header at the previous one
    // is refused before a payload is read, so framing is lost and the session ends.
    session.send_raw(
        &FrameHeader {
            version: PROTOCOL_VERSION - 1,
            msg_type: 115,
            payload_len: 0,
            correlation_id: 40,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(40), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();
}

#[test]
fn oversized_frame_replies_payload_too_large_and_closes() {
    // 1. Exceeds configured max_frame_payload_len.
    let cfg = AgentConfig {
        max_frame_payload_len: 64,
        ..AgentConfig::default()
    };
    let mut session = AgentSession::start(cfg);
    let ver = session.handshake(30);
    session.send_raw(
        &FrameHeader {
            version: ver,
            msg_type: 115,
            payload_len: 128,
            correlation_id: 31,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(31), CONTROL_ERR_PAYLOAD_TOO_LARGE);
    session.expect_eof_and_malformed();

    // 2. Exceeds protocol MAX_FRAME_PAYLOAD_LEN (u32::MAX), rejected without allocating.
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(32);
    session.send_raw(
        &FrameHeader {
            version: ver,
            msg_type: 115,
            payload_len: u32::MAX,
            correlation_id: 33,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(33), CONTROL_ERR_PAYLOAD_TOO_LARGE);
    session.expect_eof_and_malformed();
}

#[test]
fn stream_ending_mid_frame_and_bad_headers() {
    // 1. Bad magic bytes -> MALFORMED_FRAME (corr_id 0) and close.
    let mut session = AgentSession::start(AgentConfig::default());
    session.send_raw(&[0u8; FrameHeader::WIRE_LEN]);
    assert_eq!(session.recv_error_code(0), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();

    // 2. Unsupported header version -> MALFORMED_FRAME preserving corr_id and close.
    let mut session = AgentSession::start(AgentConfig::default());
    session.send_raw(
        &FrameHeader {
            version: PROTOCOL_VERSION + 42,
            msg_type: 104,
            payload_len: 0,
            correlation_id: 55,
        }
        .encode(),
    );
    assert_eq!(session.recv_error_code(55), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();

    // 3. Stream ends mid-header -> MALFORMED_FRAME (corr_id 0) and close.
    let mut session = AgentSession::start(AgentConfig::default());
    session.client().write_all(b"RVSP\x02\x00\x64").unwrap();
    session.client().shutdown(Shutdown::Write).unwrap();
    assert_eq!(session.recv_error_code(0), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();

    // 4. Stream ends mid-payload -> MALFORMED_FRAME preserving corr_id and close.
    let mut session = AgentSession::start(AgentConfig::default());
    let ver = session.handshake(60);
    let hdr = FrameHeader {
        version: ver,
        msg_type: 115,
        payload_len: 16,
        correlation_id: 61,
    };
    session.client().write_all(&hdr.encode()).unwrap();
    session.client().write_all(&[1, 2, 3, 4]).unwrap();
    session.client().shutdown(Shutdown::Write).unwrap();
    assert_eq!(session.recv_error_code(61), CONTROL_ERR_MALFORMED_FRAME);
    session.expect_eof_and_malformed();
}
