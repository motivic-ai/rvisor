use super::*;
use crate::tls::crypto::SecretBuf;

#[test]
fn conn_table_lazy_restore_expands_only_on_first_packet() {
    let suite = Tls13CipherSuite::Aes128GcmSha256;
    let mut table = TlsConnTable::with_capacity(8);
    let mut ids = Vec::new();
    for i in 0..8u8 {
        let sec = SecretBuf::from_slice(&[i + 1; 32]);
        let st = SerializableTls13State::from_traffic_secrets(suite, &sec, &sec, 0, 0);
        ids.push(table.insert_state(st, false).unwrap());
    }

    let snap = table.snapshot_full(SnapshotKind::Transient);
    let mut restored = TlsConnTable::restore_full_lazy(&snap, true).unwrap();
    assert_eq!(restored.len(), 8);
    assert_eq!(restored.expanded_cipher_count(), 0);
    assert_eq!(
        restored.encrypt_app_data(ids[0], b"nope"),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(restored.expanded_cipher_count(), 0);

    restored.commit_standby_all();
    let wire = restored.encrypt_app_data(ids[3], b"hello").unwrap();
    assert_eq!(restored.expanded_cipher_count(), 1);
    restored.push_rx_ciphertext(ids[3], &wire).unwrap();
    assert_eq!(
        restored.try_decrypt_next(ids[3]).unwrap(),
        Some(DecryptedRecord::ApplicationData(b"hello".to_vec()))
    );
    assert_eq!(restored.expanded_cipher_count(), 1);
}

fn build_two_conn_tls_table() -> (TlsConnTable, [TlsConnId; 2]) {
    let suite = Tls13CipherSuite::Aes128GcmSha256;
    let mut table = TlsConnTable::with_capacity(4);
    let s0 = SerializableTls13State::from_traffic_secrets(
        suite,
        &SecretBuf::from_slice(&[0x11; 32]),
        &SecretBuf::from_slice(&[0x22; 32]),
        3,
        7,
    );
    let s1 = SerializableTls13State::from_traffic_secrets(
        suite,
        &SecretBuf::from_slice(&[0x33; 32]),
        &SecretBuf::from_slice(&[0x44; 32]),
        11,
        19,
    );
    let id0 = table.insert_state(s0, false).unwrap();
    let id1 = table.insert_state(s1, false).unwrap();
    // Push a partial TLS record header as leftover RX ciphertext on id1.
    table.push_rx_ciphertext(id1, &[0x17, 0x03, 0x03]).unwrap();
    (table, [id0, id1])
}

#[test]
fn tls_table_snapshot_full_and_compact_round_trip() {
    let (table, ids) = build_two_conn_tls_table();

    // Full ("RVTF") round-trip.
    let full = table.snapshot_full(SnapshotKind::Transient);
    let full_bytes = full.encode();
    assert_eq!(&full_bytes[0..4], &TLS_TABLE_FULL_MAGIC);
    let full_dec = TlsTableSnapshotFull::decode(&full_bytes).unwrap();
    assert_eq!(full_dec.kind, SnapshotKind::Transient);
    assert_eq!(full_dec.entries.len(), 2);
    assert_eq!(full_dec.entries[1].2, vec![0x17, 0x03, 0x03]);
    let restored_full = TlsConnTable::restore_full_lazy(&full_dec, false).unwrap();
    assert_eq!(restored_full.len(), 2);
    assert_eq!(restored_full.get_state(ids[0]).unwrap().write_seq, 7);
    assert_eq!(restored_full.get_state(ids[1]).unwrap().read_seq, 11);

    // Compact ("RVTC") round-trip.
    let compact = table.snapshot_compact(SnapshotKind::Transient);
    let compact_bytes = compact.encode();
    assert_eq!(&compact_bytes[0..4], &TLS_TABLE_COMPACT_MAGIC);
    let compact_dec = TlsTableSnapshotCompact::decode(&compact_bytes).unwrap();
    assert_eq!(compact_dec.kind, SnapshotKind::Transient);
    assert_eq!(compact_dec.entries.len(), 2);
    assert_eq!(compact_dec.entries[1].2, vec![0x17, 0x03, 0x03]);
    let restored_compact = TlsConnTable::restore_compact_lazy(&compact_dec, false).unwrap();
    assert_eq!(restored_compact.len(), 2);
    assert_eq!(restored_compact.get_state(ids[0]).unwrap().write_seq, 7);
    assert_eq!(restored_compact.get_state(ids[1]).unwrap().read_seq, 11);
}

fn assert_tls_table_malformed_rejected<const N: usize, T>(
    valid: &[u8],
    other_magic: [u8; 4],
    decode: fn(&[u8]) -> Result<T, RecordLayerError>,
) {
    // Empty & short header (< 11 bytes).
    assert_eq!(decode(&[]).err(), Some(RecordLayerError::CorruptSnapshot));
    assert_eq!(
        decode(&valid[..10]).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );

    // Bad magic & cross-magic ("RVTF" <-> "RVTC").
    let mut bad_magic = valid.to_vec();
    bad_magic[0..4].copy_from_slice(b"XXXX");
    assert_eq!(
        decode(&bad_magic).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );
    let mut cross_magic = valid.to_vec();
    cross_magic[0..4].copy_from_slice(&other_magic);
    assert_eq!(
        decode(&cross_magic).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );

    // Bad version (0 and 2).
    for bad_ver in [0u16, 2u16] {
        let mut buf = valid.to_vec();
        buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        assert_eq!(decode(&buf).err(), Some(RecordLayerError::CorruptSnapshot));
    }

    // Invalid SnapshotKind tag.
    let mut bad_kind = valid.to_vec();
    bad_kind[6] = 2;
    assert_eq!(
        decode(&bad_kind).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );

    // Excessive count (> MAX_RESTORE_SLOT_INDEX and u32::MAX).
    for bad_count in [(MAX_RESTORE_SLOT_INDEX + 1) as u32, u32::MAX] {
        let mut buf = valid.to_vec();
        buf[7..11].copy_from_slice(&bad_count.to_le_bytes());
        assert_eq!(decode(&buf).err(), Some(RecordLayerError::CorruptSnapshot));
    }

    // Mid-loop truncation: entry 0 decoded, entry 1 truncated before full row.
    let entry0_end = 11 + 4 + N + 4;
    assert_eq!(
        decode(&valid[..entry0_end + 8]).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );

    // Out-of-bounds leftover_len on entry 1 (after row bytes are copied into WipeRow).
    let mut bad_leftover = valid.to_vec();
    let entry1_leftover_len_off = entry0_end + 4 + N;
    bad_leftover[entry1_leftover_len_off..entry1_leftover_len_off + 4]
        .copy_from_slice(&1024u32.to_le_bytes());
    assert_eq!(
        decode(&bad_leftover).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );

    // Trailing bytes after valid payload.
    let mut trailing = valid.to_vec();
    trailing.push(0xFF);
    assert_eq!(
        decode(&trailing).err(),
        Some(RecordLayerError::CorruptSnapshot)
    );
}

#[test]
fn rvtf_and_rvtc_decode_reject_malformed_payloads() {
    let (table, _) = build_two_conn_tls_table();
    let full_bytes = table.snapshot_full(SnapshotKind::Transient).encode();
    let compact_bytes = table.snapshot_compact(SnapshotKind::Transient).encode();

    assert_tls_table_malformed_rejected::<FULL_ROW_BYTES, _>(
        &full_bytes,
        TLS_TABLE_COMPACT_MAGIC,
        TlsTableSnapshotFull::decode,
    );
    assert_tls_table_malformed_rejected::<COMPACT_ROW_BYTES, _>(
        &compact_bytes,
        TLS_TABLE_FULL_MAGIC,
        TlsTableSnapshotCompact::decode,
    );
}
