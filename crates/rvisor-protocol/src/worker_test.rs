use super::*;
use crate::warden::{MAX_MAINTENANCE_TOKEN_LEN, WardenMaintenanceKind, WardenMaintenanceNotice};

#[test]
fn maintenance_notice_request_and_response_roundtrip() {
    let req = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(3, 42),
        attempt: Attempt(2),
        epoch: PlacementEpoch(9),
        notice: WardenMaintenanceNotice {
            id: "quota-42-2".into(),
            kind: WardenMaintenanceKind::Terminate,
            grace_ms: 5_000,
            reason: Some("quota_exhausted".into()),
        },
    });
    let frame = req.encode_frame(77).expect("encode maintenance req");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode maintenance req");
    assert_eq!(hdr.correlation_id, 77);
    assert_eq!(hdr.msg_type, WorkerMessage::MSG_MAINTENANCE_NOTICE_REQ);
    assert_eq!(decoded, req);

    // Also verify `reason: None` roundtrips cleanly.
    let req_no_reason = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 7),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: WardenMaintenanceNotice {
            id: "maint-1".into(),
            kind: WardenMaintenanceKind::Migrate,
            grace_ms: 0,
            reason: None,
        },
    });
    let frame = req_no_reason
        .encode_frame(88)
        .expect("encode maintenance req without reason");
    let (_, decoded) = WorkerMessage::decode_frame(&frame).expect("decode req without reason");
    assert_eq!(decoded, req_no_reason);

    for status in [
        MaintenanceNoticeStatus::Delivered,
        MaintenanceNoticeStatus::NotFound,
        MaintenanceNoticeStatus::Failed,
    ] {
        let resp = WorkerMessage::MaintenanceNoticeResponse(MaintenanceNoticeResponse {
            job_id: JobId::new(3, 42),
            status,
        });
        let frame = resp.encode_frame(99).expect("encode maintenance resp");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode maintenance resp");
        assert_eq!(hdr.correlation_id, 99);
        assert_eq!(hdr.msg_type, WorkerMessage::MSG_MAINTENANCE_NOTICE_RESP);
        assert_eq!(decoded, resp);
    }
}

#[test]
fn maintenance_notice_rejects_malformed_frames() {
    // Whitespace or empty id rejected on encode.
    let bad_id = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: WardenMaintenanceNotice {
            id: "bad id".into(),
            kind: WardenMaintenanceKind::Terminate,
            grace_ms: 1_000,
            reason: Some("quota_exhausted".into()),
        },
    });
    assert_eq!(
        bad_id.encode_frame(1),
        Err(WireError::InvalidField("maintenance.id"))
    );

    // Overlong reason rejected on encode.
    let overlong_reason = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: WardenMaintenanceNotice {
            id: "ok".into(),
            kind: WardenMaintenanceKind::Terminate,
            grace_ms: 1_000,
            reason: Some("x".repeat(MAX_MAINTENANCE_TOKEN_LEN + 1)),
        },
    });
    assert_eq!(
        overlong_reason.encode_frame(1),
        Err(WireError::InvalidField("maintenance.reason"))
    );

    // Unknown MaintenanceNoticeStatus discriminant rejected on decode.
    let resp = WorkerMessage::MaintenanceNoticeResponse(MaintenanceNoticeResponse {
        job_id: JobId::new(1, 1),
        status: MaintenanceNoticeStatus::Delivered,
    });
    let mut bad_status_frame = resp.encode_frame(5).unwrap();
    let last = bad_status_frame.len() - 1;
    bad_status_frame[last] = 9;
    assert_eq!(
        WorkerMessage::decode_frame(&bad_status_frame),
        Err(WireError::InvalidDiscriminant {
            field: "maintenance_notice_response.status",
            value: 9,
        })
    );

    // Truncated request payload rejected on decode.
    let valid_req = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: WardenMaintenanceNotice {
            id: "ok".into(),
            kind: WardenMaintenanceKind::Terminate,
            grace_ms: 500,
            reason: Some("quota_exhausted".into()),
        },
    });
    let frame = valid_req.encode_frame(1).unwrap();
    assert!(matches!(
        WorkerMessage::decode_frame(&frame[..frame.len() - 3]),
        Err(WireError::BufferTooShort { .. })
    ));

    // Trailing bytes rejected on decode.
    let mut payload = frame[FrameHeader::WIRE_LEN..].to_vec();
    payload.push(0xFF);
    assert_eq!(
        WorkerMessage::decode_payload(
            PROTOCOL_VERSION,
            WorkerMessage::MSG_MAINTENANCE_NOTICE_REQ,
            &payload
        ),
        Err(WireError::TrailingBytes(1))
    );
}
