use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;

use ring::hmac;
use rvisor_protocol::{JobId, PlacementEpoch};

use crate::location::{LocationEntry, MESH_ID_BIT, MeshNames, MeshSet};
use crate::policy::{EgressPolicy, ExportedSandboxState, seal_sandbox_state};

use super::wire::{
    ENVELOPE_HEADER_LEN, HMAC_TAG_LEN, MAX_STATE_TOKEN_LEN, MSG_PHASE1_PREPARE, MSG_PHASE2_COMMIT,
    WireReader, decode_commit_body, decode_prepare_body, open_envelope, read_location_entries,
    read_mesh_names, read_mesh_set, write_bytes, write_egress_policy, write_job_id,
    write_location_entries, write_mesh_names, write_mesh_set,
};
use super::{SWITCH_UPGRADE_MAGIC, SwitchUpgradeError, UpgradePeerPolicy, verify_peer_cred};

#[test]
fn verify_peer_cred_same_uid_and_exact_uid() {
    let (a, _b) = UnixStream::pair().unwrap();
    let uid = rustix::process::getuid().as_raw();

    let cred = verify_peer_cred(a.as_fd(), UpgradePeerPolicy::SameUid).unwrap();
    assert_eq!(cred.uid, uid);

    let cred_exact = verify_peer_cred(a.as_fd(), UpgradePeerPolicy::ExactUid(uid)).unwrap();
    assert_eq!(cred_exact.uid, uid);

    let wrong_uid = uid.wrapping_add(1);
    let err = verify_peer_cred(a.as_fd(), UpgradePeerPolicy::ExactUid(wrong_uid)).unwrap_err();
    assert!(matches!(
        err,
        SwitchUpgradeError::UnauthorizedPeer {
            expected_uid,
            ..
        } if expected_uid == wrong_uid
    ));
}

#[test]
fn mesh_set_wire_roundtrip_and_malformed_rejection() {
    let m1 = MESH_ID_BIT | 11;
    let m2 = MESH_ID_BIT | 22;
    let set = MeshSet::new(&[m2, m1]).unwrap();

    let mut buf = Vec::new();
    write_mesh_set(&mut buf, set);
    assert_eq!(buf.len(), 1 + 2 * 8);
    assert_eq!(buf[0], 2);

    let mut r = WireReader::new(&buf);
    let decoded = read_mesh_set(&mut r).unwrap();
    r.finish().unwrap();
    assert_eq!(decoded, set);

    // Empty round-trip
    let mut empty_buf = Vec::new();
    write_mesh_set(&mut empty_buf, MeshSet::EMPTY);
    assert_eq!(empty_buf, vec![0]);
    let mut r_empty = WireReader::new(&empty_buf);
    assert_eq!(read_mesh_set(&mut r_empty).unwrap(), MeshSet::EMPTY);
    r_empty.finish().unwrap();

    // Count above bound (5) rejected.
    let mut too_many = vec![5u8];
    for i in 0..5u64 {
        too_many.extend_from_slice(&(MESH_ID_BIT | i).to_le_bytes());
    }
    let mut r_many = WireReader::new(&too_many);
    assert!(matches!(
        read_mesh_set(&mut r_many),
        Err(SwitchUpgradeError::InvalidWire(_))
    ));

    // Duplicate rejected.
    let mut dup = vec![2u8];
    dup.extend_from_slice(&m1.to_le_bytes());
    dup.extend_from_slice(&m1.to_le_bytes());
    let mut r_dup = WireReader::new(&dup);
    assert!(matches!(
        read_mesh_set(&mut r_dup),
        Err(SwitchUpgradeError::InvalidWire(_))
    ));

    // ID without MESH_ID_BIT rejected.
    let mut no_bit = vec![1u8];
    no_bit.extend_from_slice(&42u64.to_le_bytes());
    let mut r_no_bit = WireReader::new(&no_bit);
    assert!(matches!(
        read_mesh_set(&mut r_no_bit),
        Err(SwitchUpgradeError::InvalidWire(_))
    ));

    // Truncated rejected.
    let mut r_trunc = WireReader::new(&buf[..buf.len() - 1]);
    assert!(matches!(
        read_mesh_set(&mut r_trunc),
        Err(SwitchUpgradeError::InvalidWire(_))
    ));
}

#[test]
fn open_envelope_rejects_version_2() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&2u16.to_le_bytes());
    wire.push(MSG_PHASE1_PREPARE);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(2)));
}

#[test]
fn open_envelope_rejects_version_3() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&3u16.to_le_bytes());
    wire.push(MSG_PHASE1_PREPARE);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(3)));
}

#[test]
fn open_envelope_rejects_version_4() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&4u16.to_le_bytes());
    wire.push(MSG_PHASE1_PREPARE);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(4)));
}

#[test]
fn open_envelope_rejects_version_5() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&5u16.to_le_bytes());
    wire.push(MSG_PHASE1_PREPARE);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(5)));
}

#[test]
fn open_envelope_rejects_version_6() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&6u16.to_le_bytes());
    wire.push(MSG_PHASE1_PREPARE);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(6)));
}

#[test]
fn open_envelope_rejects_version_8() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&8u16.to_le_bytes());
    wire.push(MSG_PHASE1_PREPARE);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE1_PREPARE, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(8)));
}

#[test]
fn open_envelope_rejects_version_9() {
    let key = [0x44; 32];
    let mut wire = Vec::with_capacity(ENVELOPE_HEADER_LEN + HMAC_TAG_LEN);
    wire.extend_from_slice(&SWITCH_UPGRADE_MAGIC);
    wire.extend_from_slice(&9u16.to_le_bytes());
    wire.push(MSG_PHASE2_COMMIT);
    wire.push(0);
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag = hmac::sign(&hmac_key, &wire);
    wire.extend_from_slice(tag.as_ref());

    let err = open_envelope(&wire, MSG_PHASE2_COMMIT, &key).unwrap_err();
    assert!(matches!(err, SwitchUpgradeError::UnsupportedVersion(9)));
}

#[test]
fn mesh_names_wire_roundtrip_and_malformed_rejection() {
    let m1 = MESH_ID_BIT | 11;
    let m2 = MESH_ID_BIT | 22;
    let set = MeshSet::new(&[m1, m2]).unwrap();
    let names = MeshNames::validate_for(set, &[Some("backend".into()), None]).unwrap();

    let mut buf = Vec::new();
    write_mesh_names(&mut buf, set, &names).unwrap();
    // No count byte: slot 0 = (tag=1, len=7, "backend"), slot 1 = (tag=0).
    assert_eq!(buf, b"\x01\x07backend\x00");
    let mut r = WireReader::new(&buf);
    let decoded = read_mesh_names(&mut r, set).unwrap();
    r.finish().unwrap();
    assert_eq!(decoded, names);

    // Empty round-trip: 0 mesh ids -> 0 bytes written and read.
    let mut empty_buf = Vec::new();
    write_mesh_names(&mut empty_buf, MeshSet::EMPTY, &MeshNames::EMPTY).unwrap();
    assert!(empty_buf.is_empty());
    let mut r_empty = WireReader::new(&empty_buf);
    assert_eq!(
        read_mesh_names(&mut r_empty, MeshSet::EMPTY).unwrap(),
        MeshNames::EMPTY
    );
    r_empty.finish().unwrap();

    // Too few entries (only 1 entry for 2 mesh ids) is a truncated record.
    let mut r_short = WireReader::new(&[0u8]);
    assert!(matches!(
        read_mesh_names(&mut r_short, set),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("truncated")
    ));

    // Trailing bytes after the last entry are caught by WireReader::finish.
    let mut r_trailing = WireReader::new(&[0u8, 0u8, 0u8]);
    assert_eq!(
        read_mesh_names(&mut r_trailing, set).unwrap(),
        MeshNames::EMPTY
    );
    assert!(matches!(
        r_trailing.finish(),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("trailing bytes")
    ));

    // Non-canonical (uppercase) wire name rejected.
    for non_canon in [b"Alpha".as_slice(), b"BACKEND", b"backEnd-1"] {
        let mut raw = vec![1u8, non_canon.len() as u8];
        raw.extend_from_slice(non_canon);
        raw.push(0u8);
        let mut r_upper = WireReader::new(&raw);
        assert!(
            matches!(
                read_mesh_names(&mut r_upper, set),
                Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("canonical")
            ),
            "expected canonical InvalidWire for {non_canon:?}"
        );
    }

    // Invalid presence tag rejected.
    let mut r_tag = WireReader::new(&[2u8, 0u8]);
    assert!(matches!(
        read_mesh_names(&mut r_tag, set),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("presence tag")
    ));

    // Empty name (tag=1, len=0) rejected.
    let mut r_empty_name = WireReader::new(&[1u8, 0u8, 0u8]);
    assert!(matches!(
        read_mesh_names(&mut r_empty_name, set),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("out of bounds")
    ));

    // 64-byte name rejected.
    let mut over63 = vec![1u8, 64u8];
    over63.extend_from_slice(&[b'a'; 64]);
    over63.push(0u8);
    let mut r_over63 = WireReader::new(&over63);
    assert!(matches!(
        read_mesh_names(&mut r_over63, set),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("out of bounds")
    ));

    // Bad label (leading hyphen, dot, non-ASCII) rejected.
    for bad in [b"-bad".as_slice(), b"a.b", "caf\u{00e9}".as_bytes()] {
        let mut raw = vec![1u8, bad.len() as u8];
        raw.extend_from_slice(bad);
        raw.push(0u8);
        let mut r_bad = WireReader::new(&raw);
        assert!(
            matches!(
                read_mesh_names(&mut r_bad, set),
                Err(SwitchUpgradeError::InvalidWire(_))
            ),
            "expected InvalidWire for bad wire name {bad:?}"
        );
    }

    // Duplicate name rejected.
    let mut dup = vec![1u8, 4u8];
    dup.extend_from_slice(b"same");
    dup.push(1u8);
    dup.push(4u8);
    dup.extend_from_slice(b"same");
    let mut r_dup = WireReader::new(&dup);
    assert!(matches!(
        read_mesh_names(&mut r_dup, set),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("duplicate")
    ));

    // Truncated mid-record rejected.
    let mut r_trunc = WireReader::new(&buf[..buf.len() - 1]);
    assert!(matches!(
        read_mesh_names(&mut r_trunc, set),
        Err(SwitchUpgradeError::InvalidWire(msg)) if msg.contains("truncated")
    ));
}

#[test]
fn decode_prepare_body_validates_tunnel_socket_flag() {
    let key = [0x44; 32];
    for (flag, expected) in [(0u8, false), (1u8, true)] {
        let mut body = vec![flag];
        body.extend_from_slice(&0u32.to_le_bytes()); // sandbox_count
        body.extend_from_slice(&0u32.to_le_bytes()); // location_count
        let decoded = decode_prepare_body(&body, &key).unwrap();
        assert_eq!(decoded.has_tunnel_socket, expected);
        assert!(decoded.sandboxes.is_empty());
        assert!(decoded.location_entries.is_empty());
    }

    for bad_flag in [2u8, 0x7f, 0xff] {
        let mut body = vec![bad_flag];
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        let err = decode_prepare_body(&body, &key)
            .err()
            .expect("invalid tunnel socket flag must fail");
        assert!(
            matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("has_tunnel_socket")),
            "expected InvalidWire for flag={bad_flag}, got {err:?}"
        );
    }
}

#[test]
fn location_entries_wire_roundtrip_preserves_mesh_ids() {
    let meshes = MeshSet::new(&[MESH_ID_BIT | 5, MESH_ID_BIT | 9]).unwrap();
    let entry = LocationEntry {
        job_id: JobId::new(3, 77),
        worker_id: 12,
        worker_addr: "127.0.0.1:45000".parse().unwrap(),
        region_id: 2,
        epoch: PlacementEpoch(4),
        tenant_id: 42,
        environment_id: 17,
        network_id: 55,
        mesh_ids: meshes,
    };
    let mut buf = Vec::new();
    write_location_entries(&mut buf, &[(entry, 9_500)]).unwrap();
    let mut r = WireReader::new(&buf);
    let decoded = read_location_entries(&mut r).unwrap();
    r.finish().unwrap();
    assert_eq!(decoded, vec![(entry, 9_500)]);

    // LocationEntry with MESH_ID_BIT set on its home network_id must be rejected.
    let mut bad_entry = entry;
    bad_entry.network_id = MESH_ID_BIT | 55;
    let mut bad_buf = Vec::new();
    write_location_entries(&mut bad_buf, &[(bad_entry, 9_500)]).unwrap();
    let mut r_bad = WireReader::new(&bad_buf);
    assert!(matches!(
        read_location_entries(&mut r_bad),
        Err(SwitchUpgradeError::InvalidWire(_))
    ));
}

#[test]
fn decode_prepare_body_rejects_duplicate_sandbox_id() {
    let key = [0x44; 32];
    let job_id = JobId::new(1, 7);
    let policy = EgressPolicy::deny_all();
    let token = seal_sandbox_state(
        &ExportedSandboxState {
            job_id,
            tenant_id: 7,
            network_id: 55,
            policy_digest: policy.digest(),
            learned_allowances: Vec::new(),
            flow_verdicts: Vec::new(),
        },
        &key,
        0,
    );

    let mut body = vec![0u8]; // has_tunnel_socket = false
    body.extend_from_slice(&2u32.to_le_bytes()); // sandbox_count = 2
    for registration_gen in [1u64, 2u64] {
        write_job_id(&mut body, job_id);
        body.extend_from_slice(&registration_gen.to_le_bytes());
        body.extend_from_slice(&7u64.to_le_bytes()); // tenant_id
        body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
        body.extend_from_slice(&55u64.to_le_bytes()); // network_id
        write_mesh_set(&mut body, MeshSet::EMPTY);
        write_mesh_names(&mut body, MeshSet::EMPTY, &MeshNames::EMPTY).unwrap();
        body.extend_from_slice(&1u64.to_le_bytes()); // epoch
        body.extend_from_slice(&10_000u64.to_le_bytes()); // remaining_lease_ms
        body.extend_from_slice(&0u32.to_le_bytes()); // egress_blocks
        body.extend_from_slice(&0u32.to_le_bytes()); // dedicated_ingress_ips
        write_egress_policy(&mut body, &policy).unwrap();
        for _ in 0..4 {
            body.extend_from_slice(&0u64.to_le_bytes()); // rate_limits
        }
        write_bytes(&mut body, &token, MAX_STATE_TOKEN_LEN).unwrap();
        body.push(1u8); // has_shm_nic
    }
    body.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0

    let err = decode_prepare_body(&body, &key)
        .err()
        .expect("duplicate job_id in prepare must fail");
    assert!(
        matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("duplicate")),
        "expected duplicate InvalidWire, got {err:?}"
    );
}

#[test]
fn decode_commit_body_rejects_duplicate_sandbox_id() {
    let job_id = JobId::new(1, 7);
    let mut body = Vec::new();
    body.extend_from_slice(&2u32.to_le_bytes()); // sandbox_count = 2
    for registration_gen in [1u64, 2u64] {
        write_job_id(&mut body, job_id);
        body.extend_from_slice(&registration_gen.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes()); // environment_id
        write_mesh_set(&mut body, MeshSet::EMPTY);
        write_mesh_names(&mut body, MeshSet::EMPTY, &MeshNames::EMPTY).unwrap();
        body.extend_from_slice(&10_000u64.to_le_bytes()); // remaining_lease_ms
        write_bytes(&mut body, &[], MAX_STATE_TOKEN_LEN).unwrap();
        body.push(1u8); // has shm_cursors
        body.extend_from_slice(&1u64.to_le_bytes()); // next_seq
        body.extend_from_slice(&0u64.to_le_bytes()); // drained_up_to
    }
    body.extend_from_slice(&0u32.to_le_bytes()); // location_count = 0

    let err = decode_commit_body(&body)
        .err()
        .expect("duplicate job_id in commit must fail");
    assert!(
        matches!(err, SwitchUpgradeError::InvalidWire(msg) if msg.contains("duplicate")),
        "expected duplicate InvalidWire, got {err:?}"
    );
}
