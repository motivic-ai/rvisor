use super::*;

#[test]
fn rvtn_key_material_push_roundtrip_and_redacted_debug() {
    let tx = [0x11u8; 32];
    let rx = [0x22u8; 32];
    let key = RvtnKeyMaterial::new(7, 42, 99, tx, rx);

    let dbg = format!("{key:?}");
    assert!(dbg.contains("[REDACTED]"));
    assert!(!dbg.contains("17, 17, 17"));

    let mut frame = [0u8; RVTN_PUSH_FRAME_LEN];
    key.encode_push_into(&mut frame);
    let decoded = RvtnKeyMaterial::decode_push(&frame).unwrap();
    assert_eq!(decoded, key);
    assert_eq!(decoded.tx_key(), &tx);
    assert_eq!(decoded.rx_key(), &rx);

    let mut bad_magic = frame;
    bad_magic[0] = b'X';
    assert!(RvtnKeyMaterial::decode_push(&bad_magic).is_err());

    let mut bad_ver = frame;
    bad_ver[4] = 99;
    assert!(RvtnKeyMaterial::decode_push(&bad_ver).is_err());

    let mut bad_type = frame;
    bad_type[5] = 99;
    assert!(RvtnKeyMaterial::decode_push(&bad_type).is_err());
}

#[test]
fn zeroize_bytes_wipes_buffer() {
    let mut buf = [0xaau8; 32];
    zeroize_bytes(&mut buf);
    assert_eq!(buf, [0u8; 32]);
}
