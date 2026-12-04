use rvisor_blob::hash_data;

use super::*;

#[test]
fn presence_record_bitmap_and_roundtrip() {
    let id = hash_data(b"presence test");
    let unit = 256 * 1024;
    // 3 full units + 1 partial unit (1000 bytes)
    let total = 3 * u64::from(unit) + 1000;
    let file_dev = 0x1122_3344_5566_7788;
    let file_ino = 0x99aa_bbcc_ddee_ff01;
    let mut rec = PresenceRecord::new(id, unit, total, file_dev, file_ino).unwrap();
    assert_eq!(rec.unit_count, 4);
    assert_eq!(rec.file_dev, file_dev);
    assert_eq!(rec.file_ino, file_ino);
    assert_eq!(rec.committed_bytes(), 0);

    assert!(rec.set_present(0));
    assert!(!rec.set_present(0));
    assert!(rec.set_present(3));
    assert!(rec.is_present(0));
    assert!(!rec.is_present(1));
    assert!(!rec.is_present(2));
    assert!(rec.is_present(3));
    assert_eq!(rec.present_unit_count(), 2);
    assert_eq!(rec.committed_bytes(), u64::from(unit) + 1000);

    let encoded = rec.encode();
    assert_eq!(
        encoded.len(),
        PRESENCE_HEADER_LEN + 1 + PRESENCE_CHECKSUM_LEN
    );
    let decoded = PresenceRecord::decode(&encoded).unwrap();
    assert_eq!(decoded, rec);
    assert_eq!((decoded.file_dev, decoded.file_ino), (file_dev, file_ino));

    // Corrupt a bitmap byte -> checksum failure
    let mut corrupt = encoded.clone();
    corrupt[PRESENCE_HEADER_LEN] ^= 0x01;
    assert!(PresenceRecord::decode(&corrupt).is_err());

    // Corrupt a byte in file_dev / file_ino -> checksum failure
    let mut corrupt_ino = encoded;
    corrupt_ino[72] ^= 0x01;
    assert!(PresenceRecord::decode(&corrupt_ino).is_err());
}

#[test]
fn presence_record_rejects_earlier_versions_and_truncated_buffers() {
    let id = hash_data(b"presence version test");
    let rec = PresenceRecord::new(id, 256 * 1024, 512 * 1024, 7, 42).unwrap();

    for old_version in [1u16, 2u16] {
        let err = PresenceRecord::decode(&rec.encode_as(old_version)).unwrap_err();
        assert!(
            matches!(
                err,
                PagerError::UnsupportedVersion {
                    found,
                    min: PRESENCE_VERSION,
                    max: PRESENCE_VERSION,
                } if found == old_version
            ),
            "expected UnsupportedVersion for v{old_version}, got {err:?}"
        );
    }

    // A v2-sized buffer (64-byte header + 1-byte bitmap + 4-byte CRC) is rejected as too short.
    let truncated = vec![0u8; 64 + 1 + PRESENCE_CHECKSUM_LEN];
    assert!(PresenceRecord::decode(&truncated).is_err());
}

#[test]
fn blob_filename_roundtrip() {
    let id = hash_data(b"abc");
    let stem = format_blob_filename(&id).unwrap();
    assert!(stem.starts_with("d-"));
    assert_eq!(stem.len(), 66);
    assert_eq!(parse_blob_filename(&stem), Some(id));
    assert_eq!(parse_blob_filename("x-notvalid"), None);
}
