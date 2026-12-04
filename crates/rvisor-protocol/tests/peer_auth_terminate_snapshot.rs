#![forbid(unsafe_code)]

use rvisor_protocol::peer_auth::{PEER_AUTH_DOMAIN, PEER_AUTH_LEN};
use rvisor_protocol::{
    AuthenticatedSnapshotRequest, AuthenticatedTerminateRequest, DEFAULT_FRAME_VERSION, JobId,
    LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, SnapshotMode, SnapshotParts,
    SnapshotRequest, TerminateRequest, WireError, WorkerMessage,
};

fn sample_terminate() -> TerminateRequest {
    TerminateRequest {
        leader_term: LeaderTerm(4),
        lease_term: LeaseTerm(9),
        job_id: JobId::new(3, 77),
        epoch: PlacementEpoch(2),
        grace_ms: 500,
    }
}

fn sample_snapshot() -> SnapshotRequest {
    SnapshotRequest {
        leader_term: LeaderTerm(4),
        lease_term: LeaseTerm(9),
        job_id: JobId::new(3, 77),
        epoch: PlacementEpoch(2),
        mode: SnapshotMode::Stop,
        parts: SnapshotParts::FS_AND_MEMORY,
    }
}

#[test]
fn authenticated_terminate_roundtrip_and_strict_length() {
    let auth = [0xAB; PEER_AUTH_LEN];
    let msg = WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
        req: sample_terminate(),
        auth,
    });

    for old_ver in 1u16..PROTOCOL_VERSION {
        assert_eq!(
            msg.encode_frame_with_version(old_ver, 42),
            Err(WireError::UnsupportedVersion(old_ver))
        );
    }

    for version in [DEFAULT_FRAME_VERSION, PROTOCOL_VERSION] {
        let frame = msg.encode_frame_with_version(version, 42).unwrap();
        assert_eq!(&frame[frame.len() - PEER_AUTH_LEN..], &auth);
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.version, version);
        assert_eq!(hdr.correlation_id, 42);
        assert_eq!(decoded, msg);

        // Truncated payload must fail with BufferTooShort.
        let payload = &frame[rvisor_protocol::FrameHeader::WIRE_LEN..];
        let truncated =
            WorkerMessage::decode_payload(version, hdr.msg_type, &payload[..payload.len() - 1]);
        assert!(matches!(truncated, Err(WireError::BufferTooShort { .. })));

        // Extra trailing byte must fail with TrailingBytes.
        let mut with_trailing = payload.to_vec();
        with_trailing.push(0);
        let extra = WorkerMessage::decode_payload(version, hdr.msg_type, &with_trailing);
        assert_eq!(extra, Err(WireError::TrailingBytes(1)));
    }
}

#[test]
fn authenticated_snapshot_roundtrip_version_gate_and_strict_length() {
    let auth = [0xCD; PEER_AUTH_LEN];
    let msg = WorkerMessage::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
        req: sample_snapshot(),
        auth,
    });

    for old_ver in 1u16..PROTOCOL_VERSION {
        assert_eq!(
            msg.encode_frame_with_version(old_ver, 1),
            Err(WireError::UnsupportedVersion(old_ver))
        );
    }

    for version in [DEFAULT_FRAME_VERSION, PROTOCOL_VERSION] {
        let frame = msg.encode_frame_with_version(version, 99).unwrap();
        assert_eq!(&frame[frame.len() - PEER_AUTH_LEN..], &auth);
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.version, version);
        assert_eq!(hdr.correlation_id, 99);
        assert_eq!(decoded, msg);

        // Decoding under any version below 5 must be rejected.
        let payload = &frame[rvisor_protocol::FrameHeader::WIRE_LEN..];
        for old_ver in 1u16..PROTOCOL_VERSION {
            assert_eq!(
                WorkerMessage::decode_payload(old_ver, hdr.msg_type, payload),
                Err(WireError::UnsupportedVersion(old_ver))
            );
        }

        // Truncated payload must fail with BufferTooShort.
        let truncated =
            WorkerMessage::decode_payload(version, hdr.msg_type, &payload[..payload.len() - 1]);
        assert!(matches!(truncated, Err(WireError::BufferTooShort { .. })));

        // Extra trailing byte must fail with TrailingBytes.
        let mut with_trailing = payload.to_vec();
        with_trailing.push(0);
        let extra = WorkerMessage::decode_payload(version, hdr.msg_type, &with_trailing);
        assert_eq!(extra, Err(WireError::TrailingBytes(1)));
    }
}

#[test]
fn peer_auth_input_covers_fields_and_domain_separates_terminate_and_snapshot() {
    let mut plain_term = WorkerMessage::TerminateRequest(sample_terminate());
    assert_eq!(plain_term.peer_auth(), None);
    assert_eq!(plain_term.peer_auth_input(), None);
    assert!(!plain_term.set_peer_auth([1; PEER_AUTH_LEN]));

    let mut plain_snap = WorkerMessage::SnapshotRequest(sample_snapshot());
    assert_eq!(plain_snap.peer_auth(), None);
    assert_eq!(plain_snap.peer_auth_input(), None);
    assert!(!plain_snap.set_peer_auth([1; PEER_AUTH_LEN]));

    let mut auth_term =
        WorkerMessage::AuthenticatedTerminateRequest(AuthenticatedTerminateRequest {
            req: sample_terminate(),
            auth: [0x11; PEER_AUTH_LEN],
        });
    assert_eq!(auth_term.peer_auth(), Some([0x11; PEER_AUTH_LEN]));
    let term_input = auth_term.peer_auth_input().unwrap();
    assert!(term_input.starts_with(PEER_AUTH_DOMAIN));

    // Changing auth tag must not change peer_auth_input.
    assert!(auth_term.set_peer_auth([0x22; PEER_AUTH_LEN]));
    assert_eq!(auth_term.peer_auth(), Some([0x22; PEER_AUTH_LEN]));
    assert_eq!(auth_term.peer_auth_input().unwrap(), term_input);

    // Changing request fields must change peer_auth_input.
    let mut term_other_grace = auth_term.clone();
    if let WorkerMessage::AuthenticatedTerminateRequest(m) = &mut term_other_grace {
        m.req.grace_ms = 501;
    }
    assert_ne!(term_other_grace.peer_auth_input().unwrap(), term_input);

    let mut auth_snap = WorkerMessage::AuthenticatedSnapshotRequest(AuthenticatedSnapshotRequest {
        req: sample_snapshot(),
        auth: [0x33; PEER_AUTH_LEN],
    });
    assert_eq!(auth_snap.peer_auth(), Some([0x33; PEER_AUTH_LEN]));
    let snap_input = auth_snap.peer_auth_input().unwrap();
    assert!(snap_input.starts_with(PEER_AUTH_DOMAIN));

    assert!(auth_snap.set_peer_auth([0x44; PEER_AUTH_LEN]));
    assert_eq!(auth_snap.peer_auth_input().unwrap(), snap_input);

    // Distinct msg_type prefixes between AuthenticatedTerminateRequest and AuthenticatedSnapshotRequest.
    assert_ne!(
        &term_input[PEER_AUTH_DOMAIN.len()..PEER_AUTH_DOMAIN.len() + 2],
        &snap_input[PEER_AUTH_DOMAIN.len()..PEER_AUTH_DOMAIN.len() + 2]
    );

    let mut snap_other_mode = auth_snap.clone();
    if let WorkerMessage::AuthenticatedSnapshotRequest(m) = &mut snap_other_mode {
        m.req.mode = SnapshotMode::Fork;
    }
    assert_ne!(snap_other_mode.peer_auth_input().unwrap(), snap_input);
}
