use crate::WireError;
use crate::warden::{
    MAX_MAINTENANCE_TOKEN_LEN, WardenControlMessage, WardenMaintenanceKind, WardenMaintenanceNotice,
};

#[test]
fn maintenance_notice_roundtrip_and_token_validation() {
    for (kind, reason) in [
        (WardenMaintenanceKind::Migrate, None),
        (WardenMaintenanceKind::Pause, Some("host_drain".into())),
        (
            WardenMaintenanceKind::Terminate,
            Some("quota_exhausted".into()),
        ),
        (WardenMaintenanceKind::Renumber, Some("v2-net".into())),
    ] {
        let notice = WardenMaintenanceNotice {
            id: "maint-2026-001".into(),
            kind,
            grace_ms: 15_000,
            reason,
        };
        let msg = WardenControlMessage::NotifyMaintenance(notice);
        let frame = msg.encode_frame(9).unwrap();
        let (hdr, decoded) = WardenControlMessage::decode_frame(&frame).unwrap();
        assert_eq!(hdr.correlation_id, 9);
        assert_eq!(decoded, msg);
    }

    // Ack round-trips with empty payload.
    let ack_frame = WardenControlMessage::NotifyMaintenanceAck
        .encode_frame(10)
        .unwrap();
    let (hdr, decoded) = WardenControlMessage::decode_frame(&ack_frame).unwrap();
    assert_eq!(hdr.payload_len, 0);
    assert_eq!(decoded, WardenControlMessage::NotifyMaintenanceAck);

    // Invalid IDs (empty, whitespace, control, over-length) rejected.
    for bad_id in [
        String::new(),
        "has space".into(),
        "has\ttab".into(),
        "has\nnewline".into(),
        "has\0nul".into(),
        "a".repeat(MAX_MAINTENANCE_TOKEN_LEN + 1),
    ] {
        let notice = WardenMaintenanceNotice {
            id: bad_id,
            kind: WardenMaintenanceKind::Terminate,
            grace_ms: 1000,
            reason: None,
        };
        assert_eq!(
            WardenControlMessage::NotifyMaintenance(notice).encode_frame(1),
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
        let notice = WardenMaintenanceNotice {
            id: "ok-id".into(),
            kind: WardenMaintenanceKind::Pause,
            grace_ms: 500,
            reason: Some(bad_reason),
        };
        assert_eq!(
            WardenControlMessage::NotifyMaintenance(notice).encode_frame(1),
            Err(WireError::InvalidField("maintenance.reason"))
        );
    }

    // Unknown maintenance kind rejected on decode.
    let mut frame = WardenControlMessage::NotifyMaintenance(WardenMaintenanceNotice {
        id: "id".into(),
        kind: WardenMaintenanceKind::Migrate,
        grace_ms: 10,
        reason: None,
    })
    .encode_frame(1)
    .unwrap();
    // Header(20) + id len(2) + "id"(2) -> kind byte at offset 24.
    frame[24] = 9;
    assert_eq!(
        WardenControlMessage::decode_frame(&frame),
        Err(WireError::InvalidDiscriminant {
            field: "maintenance.kind",
            value: 9,
        })
    );
}
