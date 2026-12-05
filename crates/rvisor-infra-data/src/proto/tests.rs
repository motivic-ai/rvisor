use rvisor_protocol::{
    DATA_GRANT_EPHEMERAL_KINDS_MASK, DATA_GRANT_KIND_RANGE, is_valid_data_object_kind,
};

use super::{DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_GRANT, ObjectKind, Opcode, RawFrameHeader};

#[test]
fn grant_present_and_forwarded_reject_flag_grant() {
    for opcode in [Opcode::GrantPresent, Opcode::GrantPresentForwarded] {
        let raw = RawFrameHeader {
            magic: DATA_FRAME_MAGIC,
            version: DATA_PROTO_VERSION,
            flags: FLAG_GRANT,
            opcode: opcode as u16,
            status: 0,
            stream_id: 1,
            payload_len: 0,
        };
        let err = raw.validate(false).unwrap_err();
        assert!(
            matches!(err, crate::error::DataError::InvalidFrame(_)),
            "{opcode:?}: {err:?}"
        );
    }
}

#[test]
fn data_grant_kind_range_matches_object_kind() {
    let all_kinds = [
        ObjectKind::Ring,
        ObjectKind::Queue,
        ObjectKind::Dict,
        ObjectKind::Counter,
        ObjectKind::Lock,
        ObjectKind::RLock,
        ObjectKind::RWLock,
        ObjectKind::Future,
    ];
    for kind in all_kinds {
        let wire = match kind {
            ObjectKind::Ring => 1,
            ObjectKind::Queue => 2,
            ObjectKind::Dict => 3,
            ObjectKind::Counter => 4,
            ObjectKind::Lock => 5,
            ObjectKind::RLock => 6,
            ObjectKind::RWLock => 7,
            ObjectKind::Future => 8,
        };
        assert_eq!(kind as u8, wire);
        assert!(DATA_GRANT_KIND_RANGE.contains(&wire));
    }

    for raw in 0u8..=u8::MAX {
        let in_proto = ObjectKind::from_u8(raw).is_some();
        assert_eq!(
            DATA_GRANT_KIND_RANGE.contains(&raw),
            in_proto,
            "DATA_GRANT_KIND_RANGE out of sync with ObjectKind for wire value {raw}"
        );
        assert_eq!(
            is_valid_data_object_kind(raw),
            in_proto,
            "is_valid_data_object_kind out of sync with ObjectKind for wire value {raw}"
        );
        if raw < 16 {
            let in_mask = (DATA_GRANT_EPHEMERAL_KINDS_MASK & (1u16 << raw)) != 0;
            assert_eq!(
                in_mask, in_proto,
                "DATA_GRANT_EPHEMERAL_KINDS_MASK out of sync with ObjectKind for wire value {raw}"
            );
        }
    }
}
