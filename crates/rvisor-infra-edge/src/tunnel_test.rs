use super::*;

#[test]
fn intra_region_mac_key_fixed_vector() {
    let tunnel_key = std::array::from_fn(|i| i as u8);
    assert_eq!(
        intra_region_mac_key(&tunnel_key),
        [
            0xbe, 0x8c, 0x3c, 0xbf, 0x86, 0x30, 0x33, 0xdb, 0x51, 0x64, 0x9b, 0x1f, 0xc8, 0x91,
            0xa1, 0x36, 0x4b, 0x13, 0x57, 0x52, 0x27, 0x81, 0xd5, 0xf1, 0x67, 0xfb, 0x63, 0xf1,
            0x9f, 0x45, 0xac, 0xfb
        ]
    );
}

#[test]
fn intra_region_mac_key_matches_switch_and_separates_primitives() {
    for tunnel_key in [[0; 32], [0x42; 32], [0xff; 32]] {
        let mac_key = intra_region_mac_key(&tunnel_key);
        assert_eq!(
            mac_key,
            rvisor_worker_switch::intra_region_mac_key(&tunnel_key)
        );
        assert_ne!(mac_key, tunnel_key);
        assert_ne!(
            mac_key,
            rvisor_worker_switch::derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens")
        );
    }
}

#[test]
fn tunnel_header_v2_only_and_moved_roundtrip() {
    assert!(!is_supported_tunnel_version(0));
    assert!(!is_supported_tunnel_version(1));
    assert!(is_supported_tunnel_version(2));
    assert!(!is_supported_tunnel_version(3));

    let hdr = TunnelHeader::data(
        JobId::new(7, 42),
        999,
        PlacementEpoch(12),
        1,
        2,
        TunnelFlags::EGRESS_RETURN,
        128,
    );
    let raw = hdr.encode().unwrap();
    assert_eq!(raw.len(), 48);
    assert_eq!(TunnelHeader::decode(&raw).unwrap(), hdr);

    // Version 1 is rejected (pre-1.0 single-version RVTN v2).
    let mut hdr_v1 = hdr;
    hdr_v1.version = 1;
    assert_eq!(hdr_v1.encode(), Err(WireError::UnsupportedVersion(1)));
    let mut raw_v1 = raw;
    raw_v1[4] = 1;
    assert_eq!(
        TunnelHeader::decode(&raw_v1),
        Err(WireError::UnsupportedVersion(1))
    );

    let moved = MovedPayload {
        new_worker_id: 55,
        new_epoch: PlacementEpoch(13),
        new_region_id: 2,
        new_worker_addr: "127.0.0.1:45678".parse().unwrap(),
    };
    let frame = encode_moved_frame(JobId::new(7, 42), 999, 1, 2, &moved).unwrap();
    let dec_hdr = TunnelHeader::decode(&frame).unwrap();
    assert_eq!(dec_hdr.msg_type, TunnelMessageType::Moved);
    let dec_moved = MovedPayload::decode(&frame[TunnelHeader::WIRE_LEN..]).unwrap();
    assert_eq!(dec_moved, moved);
}

#[test]
fn intra_region_hmac_roundtrip_and_tamper_rejection() {
    let key = [0x99u8; 32];
    let hdr = TunnelHeader::data(
        JobId::new(2, 10),
        77,
        PlacementEpoch(4),
        1,
        1,
        TunnelFlags::EGRESS_RETURN,
        0,
    );
    let payload = b"intra-region-authenticated-ip-packet";
    let mut out = Vec::new();
    encode_intra_region_frame_into(&hdr, payload, Some(&key), &mut out).unwrap();
    assert_eq!(
        out.len(),
        TunnelHeader::WIRE_LEN + payload.len() + HMAC_TRAILER_LEN
    );

    let (dec_hdr, dec_body) = decode_intra_region_frame(&out, Some(&key)).unwrap();
    assert!(dec_hdr.flags.contains(TunnelFlags::AUTHENTICATED));
    assert_eq!(dec_body, payload);

    // Flip 1 header bit -> HMAC failure
    let mut bad_hdr = out.clone();
    bad_hdr[24] ^= 0x01;
    assert_eq!(
        decode_intra_region_frame(&bad_hdr, Some(&key)),
        Err(IntraRegionFrameError::AuthenticationFailed)
    );
}

#[test]
fn hairpin_aead_roundtrip_and_tamper_rejection() {
    let key = crate::crypto::derive_relay_subkey(&[0x42; 32], 1, 2, 9, &[23; 16]);
    let hdr = TunnelHeader::data(
        JobId::new(3, 1001),
        77,
        PlacementEpoch(5),
        1,
        2,
        TunnelFlags::HAIRPIN_RETURN,
        0,
    );
    let payload = b"raw-ipv4-packet-payload-bytes";
    let mut sealed = seal_hairpin_frame(
        &hdr,
        &key,
        RelayEnvelopePrefix {
            key_id: 9,
            sender: [23; 16],
            seq: 12345,
        },
        payload,
    )
    .unwrap();
    assert_eq!(
        sealed.len(),
        TunnelHeader::WIRE_LEN + AEAD_ENVELOPE_OVERHEAD + payload.len()
    );

    assert_eq!(&sealed[48..50], &9u16.to_le_bytes());
    assert_eq!(&sealed[50..66], &[23; 16]);
    assert_eq!(&sealed[66..74], &12345u64.to_le_bytes());
    let (meta, opened) = open_hairpin_frame(&sealed, &key).unwrap();
    assert_eq!(
        meta.prefix().nonce(),
        [0, 0, 0, 0, 0x39, 0x30, 0, 0, 0, 0, 0, 0]
    );
    assert_eq!(meta.header.job_id, JobId::new(3, 1001));
    assert!(meta.header.flags.contains(TunnelFlags::ENCRYPTED));
    assert_eq!(meta.key_id, 9);
    assert_eq!(meta.seq, 12345);
    assert_eq!(opened, payload);

    // Tamper AAD (epoch byte) -> rejected
    sealed[32] ^= 0x01;
    assert!(matches!(
        open_hairpin_frame(&sealed, &key),
        Err(HairpinError::Crypto(CryptoError::AuthenticationFailed))
    ));
}
