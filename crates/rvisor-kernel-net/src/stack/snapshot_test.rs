use super::*;
use crate::addr::JobId;
use crate::stack::NetStack;

fn sample_encoded_rvns() -> Vec<u8> {
    let stack = NetStack::new_default(JobId::new(1, 42));
    stack.snapshot_transient().encode()
}

#[test]
fn rvns_encode_decode_round_trip() {
    let encoded = sample_encoded_rvns();
    assert_eq!(&encoded[0..4], &NET_STACK_SNAPSHOT_MAGIC);
    let decoded = NetStackSnapshot::decode(&encoded).expect("valid RVNS decode");
    assert_eq!(decoded.mode, SnapshotMode::Transient);
    assert!(!decoded.transient_secrets_stripped);
    assert_eq!(decoded.encode(), encoded);
}

#[test]
fn rvns_decode_rejects_malformed_inputs() {
    let valid = sample_encoded_rvns();

    // Empty and truncated headers / bodies.
    assert!(matches!(
        NetStackSnapshot::decode(&[]),
        Err(SnapshotError::UnexpectedEof)
    ));
    assert!(matches!(
        NetStackSnapshot::decode(&valid[..3]),
        Err(SnapshotError::UnexpectedEof)
    ));
    assert!(matches!(
        NetStackSnapshot::decode(&valid[..12]),
        Err(SnapshotError::UnexpectedEof)
    ));
    assert!(matches!(
        NetStackSnapshot::decode(&valid[..valid.len() - 1]),
        Err(SnapshotError::UnexpectedEof)
    ));

    // Bad magic.
    let mut bad_magic = valid.clone();
    bad_magic[0..4].copy_from_slice(b"XXXX");
    assert!(matches!(
        NetStackSnapshot::decode(&bad_magic),
        Err(SnapshotError::BadMagic)
    ));

    // Unsupported version.
    let mut bad_ver = valid.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        NetStackSnapshot::decode(&bad_ver),
        Err(SnapshotError::UnsupportedVersion(99))
    ));

    // Invalid SnapshotMode tag (byte 6).
    let mut bad_mode = valid.clone();
    bad_mode[6] = 2;
    assert!(matches!(
        NetStackSnapshot::decode(&bad_mode),
        Err(SnapshotError::InvalidData(_))
    ));

    // Invalid bool tag for transient_secrets_stripped (byte 7).
    let mut bad_bool = valid.clone();
    bad_bool[7] = 2;
    assert!(matches!(
        NetStackSnapshot::decode(&bad_bool),
        Err(SnapshotError::InvalidData(_))
    ));

    // Invalid NetSchemaVersion tag (byte 8).
    let mut bad_schema = valid.clone();
    bad_schema[8] = 99;
    assert!(matches!(
        NetStackSnapshot::decode(&bad_schema),
        Err(SnapshotError::InvalidData(_))
    ));

    // Excessive length field (iface payload len at offset 26..30).
    let mut huge_len = valid.clone();
    huge_len[26..30].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        NetStackSnapshot::decode(&huge_len),
        Err(SnapshotError::UnexpectedEof)
    ));

    // Trailing bytes.
    let mut trailing = valid.clone();
    trailing.push(0xAA);
    assert!(matches!(
        NetStackSnapshot::decode(&trailing),
        Err(SnapshotError::InvalidData(_))
    ));
}
