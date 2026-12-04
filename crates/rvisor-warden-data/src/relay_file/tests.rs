use std::sync::RwLock;

use rvisor_protocol::JobId;
use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_GRANT, FLAG_RESPONSE, FLAG_STREAM_END,
    FRAME_HEADER_LEN, KNOWN_FLAGS_MASK, OP_PING, STATUS_OK,
};

use super::super::client::WardenDataClient;
use super::MAX_TRACKED_ENTRIES;
use super::conn::ParsedHeader;
use super::dispatch::{is_pure_read_opcode, validate_upstream_reply};
use super::registry::{LocalObjectKind, ObjectRegistry, TrackedObjectSpec, open_reserved_object};
use super::wire::validate_guest_request_header;

#[test]
fn the_warden_and_the_relay_agree_on_which_opcodes_are_reads() {
    for opcode in 0..=u16::MAX {
        assert_eq!(
            is_pure_read_opcode(opcode),
            rvisor_worker_data::upstream::is_pure_read_opcode(opcode),
            "opcode {opcode:#06x}"
        );
    }
}

#[test]
fn object_slots_are_reserved_before_create_and_retained_for_unknown_outcomes() {
    let mut objects = ObjectRegistry::new();
    for n in 1..MAX_TRACKED_ENTRIES {
        objects
            .by_key
            .insert((LocalObjectKind::Ring, n.to_string()), n as u64);
    }
    let last = (LocalObjectKind::Queue, "last".to_owned());
    let next = (LocalObjectKind::Queue, "next".to_owned());
    assert!(objects.reserve_create(&last));
    assert!(objects.reserve_create(&last));
    objects.failed_create(&last, false);
    assert!(!objects.reserve_create(&next));
    objects.failed_create(&last, false);
    assert!(objects.reserve_create(&next));
    objects.failed_create(&next, true);
    assert!(!objects.reserve_create(&last));
    assert!(objects.reserve_create(&next));
    let spec = TrackedObjectSpec {
        kind: next.0,
        canonical_key: next.1.clone(),
        capacity: 8,
        default_visibility_ms: 1,
    };
    assert!(objects.record_object(42, spec).1);
    assert!(objects.pending.is_empty());
    assert!(objects.reserve_create(&next));
    assert!(!objects.reserve_create(&last));

    let daemon = rvisor_worker_data::WorkerDataDaemon::new(Default::default()).unwrap();
    let handle = daemon.start_in_process();
    let (warden, worker) =
        rvisor_ring::RingPair::create(rvisor_worker_data::default_data_ring_pair_config()).unwrap();
    handle.attach_endpoint(worker).unwrap();
    let mut client = WardenDataClient::connect_endpoint(warden, JobId::new(0, 42)).unwrap();
    let new_ring = TrackedObjectSpec {
        kind: LocalObjectKind::Ring,
        canonical_key: "new-ring".into(),
        capacity: 1,
        default_visibility_ms: 0,
    };
    let result = open_reserved_object(&RwLock::new(objects), &mut client, new_ring).unwrap();
    assert_eq!(
        handle.stats().local_rings,
        0,
        "no create was sent to the daemon"
    );
    assert!(result.is_none());
    client.close();
    handle.shutdown();
}

#[test]
fn validate_upstream_reply_accepts_flag_grant_and_rejects_unknown_flags() {
    assert_eq!(KNOWN_FLAGS_MASK, 0x003F);

    let req = ParsedHeader {
        raw_hdr: [0u8; FRAME_HEADER_LEN],
        flags: FLAG_GRANT,
        opcode: OP_PING,
        stream_id: 9,
    };
    let make_reply = |flags: u16| -> Vec<u8> {
        let mut hdr = vec![0u8; FRAME_HEADER_LEN];
        hdr[0..4].copy_from_slice(&DATA_FRAME_MAGIC);
        hdr[4..6].copy_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
        hdr[6..8].copy_from_slice(&flags.to_le_bytes());
        hdr[8..10].copy_from_slice(&OP_PING.to_le_bytes());
        hdr[10..12].copy_from_slice(&STATUS_OK.to_le_bytes());
        hdr[12..20].copy_from_slice(&9u64.to_le_bytes());
        hdr
    };

    assert!(validate_upstream_reply(
        req,
        &make_reply(FLAG_RESPONSE | FLAG_STREAM_END | FLAG_GRANT)
    ));
    for unknown_bit in [0x0040u16, 0x8000u16] {
        assert!(
            !validate_upstream_reply(
                req,
                &make_reply(FLAG_RESPONSE | FLAG_STREAM_END | unknown_bit)
            ),
            "unknown flag bit {unknown_bit:#06x} must be rejected"
        );
    }
}

#[test]
fn guest_request_with_flag_grant_is_rejected_with_invalid_frame() {
    assert!(validate_guest_request_header(DATA_PROTO_VERSION, 0, STATUS_OK).is_none());
    let err = validate_guest_request_header(DATA_PROTO_VERSION, FLAG_GRANT, STATUS_OK)
        .expect("guest request with FLAG_GRANT must be rejected");
    assert!(err.contains("FLAG_GRANT"), "unexpected error: {err}");
    for unknown_bit in [0x0040u16, 0x8000u16] {
        let err = validate_guest_request_header(DATA_PROTO_VERSION, unknown_bit, STATUS_OK)
            .expect("unknown flag bit must be rejected");
        assert!(
            err.contains("unknown RVDT frame flags"),
            "unexpected error for {unknown_bit:#06x}: {err}"
        );
    }
}
