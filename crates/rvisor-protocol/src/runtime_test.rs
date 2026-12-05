use crate::WireError;
use crate::runtime::{
    MAX_MAINTENANCE_TOKEN_LEN, RuntimeControlMessage, RuntimeMaintenanceKind,
    RuntimeMaintenanceNotice,
};

#[test]
fn maintenance_notice_roundtrip_and_token_validation() {
    for (kind, reason) in [
        (RuntimeMaintenanceKind::Migrate, None),
        (RuntimeMaintenanceKind::Pause, Some("host_drain".into())),
        (
            RuntimeMaintenanceKind::Terminate,
            Some("quota_exhausted".into()),
        ),
        (RuntimeMaintenanceKind::Renumber, Some("v2-net".into())),
    ] {
        let notice = RuntimeMaintenanceNotice {
            id: "maint-2026-001".into(),
            kind,
            grace_ms: 15_000,
            reason,
        };
        let msg = RuntimeControlMessage::NotifyMaintenance(notice);
        let frame = msg.encode_frame(9).unwrap();
        let (hdr, decoded) = RuntimeControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, 9);
        assert_eq!(decoded, msg);
    }

    // Ack round-trips with empty payload.
    let ack_frame = RuntimeControlMessage::NotifyMaintenanceAck
        .encode_frame(10)
        .unwrap();
    let (hdr, decoded) = RuntimeControlMessage::decode_frame(&ack_frame).unwrap();
    assert_eq!(hdr.payload_len, 0);
    assert_eq!(decoded, RuntimeControlMessage::NotifyMaintenanceAck);

    // Invalid IDs (empty, whitespace, control, over-length) rejected.
    for bad_id in [
        String::new(),
        "has space".into(),
        "has\ttab".into(),
        "has\nnewline".into(),
        "has\0nul".into(),
        "a".repeat(MAX_MAINTENANCE_TOKEN_LEN + 1),
    ] {
        let notice = RuntimeMaintenanceNotice {
            id: bad_id,
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 1000,
            reason: None,
        };
        assert_eq!(
            RuntimeControlMessage::NotifyMaintenance(notice).encode_frame(1),
            Err(WireError::InvalidField("maintenance.id"))
        );
    }

    // Invalid reason tokens rejected.
    for bad_reason in [
        String::new(),
        "two tokens".into(),
        "bad\x1bseq".into(),
        "r".repeat(MAX_MAINTENANCE_TOKEN_LEN + 1),
    ] {
        let notice = RuntimeMaintenanceNotice {
            id: "ok-id".into(),
            kind: RuntimeMaintenanceKind::Pause,
            grace_ms: 500,
            reason: Some(bad_reason),
        };
        assert_eq!(
            RuntimeControlMessage::NotifyMaintenance(notice).encode_frame(1),
            Err(WireError::InvalidField("maintenance.reason"))
        );
    }

    // Unknown maintenance kind rejected on decode.
    let mut frame = RuntimeControlMessage::NotifyMaintenance(RuntimeMaintenanceNotice {
        id: "id".into(),
        kind: RuntimeMaintenanceKind::Migrate,
        grace_ms: 10,
        reason: None,
    })
    .encode_frame(1)
    .unwrap();
    // Header(20) + id len(2) + "id"(2) -> kind byte at offset 24.
    frame[24] = 9;
    assert_eq!(
        RuntimeControlMessage::decode_frame(&frame),
        Err(WireError::InvalidDiscriminant {
            field: "maintenance.kind",
            value: 9,
        })
    );
}
