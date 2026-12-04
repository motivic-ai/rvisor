use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_GRANT, FRAME_HEADER_LEN, KNOWN_FLAGS_MASK, OP_PING,
    STATUS_INVALID_FRAME,
};

use super::*;

fn make_ping_request(flags: u16) -> Vec<u8> {
    let mut frame = vec![0u8; FRAME_HEADER_LEN];
    frame[0..4].copy_from_slice(&DATA_FRAME_MAGIC);
    frame[4..6].copy_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    frame[6..8].copy_from_slice(&flags.to_le_bytes());
    frame[8..10].copy_from_slice(&OP_PING.to_le_bytes());
    frame[12..20].copy_from_slice(&1u64.to_le_bytes());
    frame
}

#[test]
fn check_upstream_request_rejects_flag_grant_and_unknown_flags() {
    assert_eq!(KNOWN_FLAGS_MASK, 0x003F);
    let scope = ScopeState::new(DataScope::new("tenant-a"));

    assert!(
        UpstreamFrameFilter::check_upstream_request(&scope, &make_ping_request(0)).is_ok(),
        "valid guest request flags must be accepted"
    );

    for rejected_bit in [FLAG_GRANT, 0x0040u16, 0x8000u16] {
        let err_frame =
            UpstreamFrameFilter::check_upstream_request(&scope, &make_ping_request(rejected_bit))
                .expect_err("FLAG_GRANT and unknown flag bits must be rejected on guest requests");
        let status = u16::from_le_bytes([err_frame[10], err_frame[11]]);
        assert_eq!(
            status, STATUS_INVALID_FRAME,
            "flag bit {rejected_bit:#06x} must return STATUS_INVALID_FRAME"
        );
    }
}
