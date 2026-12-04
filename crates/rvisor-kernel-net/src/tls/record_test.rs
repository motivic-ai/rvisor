use super::*;

#[test]
fn standby_guard_blocks_io_until_commit() {
    let suite = Tls13CipherSuite::Aes128GcmSha256;
    let sec = SecretBuf::from_slice(&[0x55; 32]);
    let st = SerializableTls13State::from_traffic_secrets(suite, &sec, &sec, 5, 9);

    let mut layer = Tls13RecordLayer::from_state_standby(st).unwrap();
    assert!(layer.is_standby());
    assert!(!layer.is_aead_expanded());
    assert_eq!(
        layer.encrypt_app_data(b"forbidden"),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(
        layer.initiate_key_update(KeyUpdateRequest::UpdateNotRequested),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(
        layer.try_decrypt_next(),
        Err(RecordLayerError::StandbyNotCommitted)
    );
    assert_eq!(layer.write_seq(), 9);
    assert_eq!(layer.read_seq(), 5);
    assert!(!layer.is_aead_expanded());

    layer.commit_standby();
    assert!(!layer.is_standby());
    let wire = layer.encrypt_app_data(b"allowed-after-commit").unwrap();
    assert!(layer.is_aead_expanded());
    assert_eq!(layer.write_seq(), 10);
    assert!(!wire.is_empty());
}
