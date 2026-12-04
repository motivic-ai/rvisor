use super::*;

#[test]
fn row_codec_round_trip_and_redacted_debug() {
    let suite = Tls13CipherSuite::Aes256GcmSha384;
    let csec = SecretBuf::from_slice(&[0xAB; 48]);
    let ssec = SecretBuf::from_slice(&[0xCD; 48]);
    let mut st = SerializableTls13State::from_traffic_secrets(suite, &csec, &ssec, 17, 42);
    st.key_update_generation = 3;

    let dbg = format!("{st:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("abab"));
    assert!(!dbg.contains("cdcd"));

    let compact = st.encode_compact(SnapshotKind::Transient);
    assert_eq!(compact.len(), COMPACT_ROW_BYTES);
    let dec_c = SerializableTls13State::decode_compact(&compact).unwrap();
    assert_eq!(dec_c.read_seq, 17);
    assert_eq!(dec_c.write_seq, 42);
    assert_eq!(dec_c.key_update_generation, 3);
    assert_eq!(dec_c.rx_key, st.rx_key);
    assert_eq!(dec_c.tx_iv, st.tx_iv);

    let full = st.encode_full(SnapshotKind::Transient);
    assert_eq!(full.len(), FULL_ROW_BYTES);
    let dec_f = SerializableTls13State::decode_full(&full).unwrap();
    assert_eq!(dec_f.rx_key, st.rx_key);
    assert_eq!(dec_f.tx_key, st.tx_key);
    assert_eq!(dec_f.read_seq, 17);
    assert_eq!(dec_f.write_seq, 42);

    // Durable encoding zeroes secrets and marks Reset.
    let dur_f = st.encode_full(SnapshotKind::Durable);
    assert_eq!(dur_f[1], TlsConnStatus::Reset as u8);
    assert!(dur_f[2..].iter().all(|&b| b == 0));

    let dur_c = st.encode_compact(SnapshotKind::Durable);
    assert_eq!(dur_c[1], TlsConnStatus::Reset as u8);
    assert!(dur_c[2..].iter().all(|&b| b == 0));
}
