use super::*;

#[test]
fn ipv4_fragment_reassembly_and_timeout() {
    let mut reasm = Ipv4Reassembler::default();
    let src = IpAddrBytes::v4(10, 0, 0, 1);
    let dst = IpAddrBytes::v4(10, 0, 0, 2);

    // Fragment 2 arrives first (offset 16, MF=0, len=10).
    let mut f2 = vec![0u8; 20 + 10];
    write_ipv4_header(
        &mut f2,
        &src,
        &dst,
        IP_PROTO_UDP,
        30,
        42,
        false,
        64,
        0,
        ChecksumMode::Software,
    );
    f2[6..8].copy_from_slice(&2u16.to_be_bytes()); // offset 16 bytes (2 * 8)
    f2[10..12].copy_from_slice(&[0, 0]);
    let c2 = ipv4_header_checksum(&f2[..20]);
    f2[10..12].copy_from_slice(&c2.to_be_bytes());
    f2[20..30].copy_from_slice(&[0xB2; 10]);

    let p2 = parse_ip_packet(&f2, ChecksumMode::Software).unwrap();
    assert!(reasm.insert(&f2, &p2, 1000).is_none());
    assert_eq!(reasm.active_contexts(), 1);

    // Fragment 1 arrives second (offset 0, MF=1, len=16).
    let mut f1 = vec![0u8; 20 + 16];
    write_ipv4_header(
        &mut f1,
        &src,
        &dst,
        IP_PROTO_UDP,
        36,
        42,
        false,
        64,
        0,
        ChecksumMode::Software,
    );
    f1[6..8].copy_from_slice(&IPV4_FLAG_MF.to_be_bytes());
    f1[10..12].copy_from_slice(&[0, 0]);
    let c1 = ipv4_header_checksum(&f1[..20]);
    f1[10..12].copy_from_slice(&c1.to_be_bytes());
    f1[20..36].copy_from_slice(&[0xA1; 16]);

    let p1 = parse_ip_packet(&f1, ChecksumMode::Software).unwrap();
    let complete = reasm.insert(&f1, &p1, 2000).expect("should reassemble");
    assert_eq!(reasm.active_contexts(), 0);
    assert_eq!(reasm.buffered_bytes(), 0);

    let parsed = parse_ip_packet(&complete, ChecksumMode::Software).unwrap();
    assert!(!parsed.more_fragments);
    assert_eq!(parsed.frag_offset_bytes, 0);
    assert_eq!(parsed.payload.len(), 26);
    assert_eq!(&parsed.payload[..16], &[0xA1; 16]);
    assert_eq!(&parsed.payload[16..], &[0xB2; 10]);

    // Test timeout eviction.
    assert!(reasm.insert(&f2, &p2, 10_000).is_none());
    assert_eq!(reasm.expire(10_000 + DEFAULT_FRAG_TIMEOUT_US), 1);
    assert_eq!(reasm.active_contexts(), 0);
    assert_eq!(reasm.buffered_bytes(), 0);
}

#[test]
fn ipv4_fragment_rejects_hdr_plus_payload_over_65535_and_caps_frag_count() {
    let mut reasm = Ipv4Reassembler::default();
    let src = IpAddrBytes::v4(10, 0, 0, 1);
    let dst = IpAddrBytes::v4(10, 0, 0, 2);

    // Build a final fragment whose frag_end = 65_520 (<= 65_535) so hdr_len (20) + frag_end = 65_540 > 65_535.
    let frag_off_units: u16 = 8189; // 8189 * 8 = 65_512
    let payload_len = 8usize; // frag_end = 65_520 -> 20 + 65_520 = 65_540 > 65_535
    let mut oversize = vec![0u8; 20 + payload_len];
    write_ipv4_header(
        &mut oversize,
        &src,
        &dst,
        IP_PROTO_UDP,
        20 + payload_len,
        99,
        false,
        64,
        0,
        ChecksumMode::Software,
    );
    oversize[6..8].copy_from_slice(&frag_off_units.to_be_bytes());
    oversize[10..12].copy_from_slice(&[0, 0]);
    let c = ipv4_header_checksum(&oversize[..20]);
    oversize[10..12].copy_from_slice(&c.to_be_bytes());
    let p_over = parse_ip_packet(&oversize, ChecksumMode::Software).unwrap();
    assert!(reasm.insert(&oversize, &p_over, 1000).is_none());
    assert_eq!(
        reasm.active_contexts(),
        0,
        "oversized hdr_len + frag_end > 65535 fragment must be rejected before creating context"
    );

    // Cap fragment count per packet at MAX_FRAGS_PER_PACKET and account for first_hdr.len().
    let mut reasm2 = Ipv4Reassembler::default();
    for i in 0..(MAX_FRAGS_PER_PACKET + 10) {
        let mut frag = vec![0u8; 20 + 8];
        write_ipv4_header(
            &mut frag,
            &src,
            &dst,
            IP_PROTO_UDP,
            28,
            77,
            false,
            64,
            0,
            ChecksumMode::Software,
        );
        let flags_off = IPV4_FLAG_MF | (i as u16);
        frag[6..8].copy_from_slice(&flags_off.to_be_bytes());
        frag[10..12].copy_from_slice(&[0, 0]);
        let cs = ipv4_header_checksum(&frag[..20]);
        frag[10..12].copy_from_slice(&cs.to_be_bytes());
        let parsed = parse_ip_packet(&frag, ChecksumMode::Software).unwrap();
        assert!(reasm2.insert(&frag, &parsed, 1000).is_none());
    }
    assert_eq!(reasm2.active_contexts(), 1);
    // Buffered bytes must equal 20 (first_hdr) + MAX_FRAGS_PER_PACKET * 8 (payloads).
    assert_eq!(reasm2.buffered_bytes(), 20 + MAX_FRAGS_PER_PACKET * 8);
}
