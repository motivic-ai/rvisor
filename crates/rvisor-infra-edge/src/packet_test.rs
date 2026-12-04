use super::*;

#[test]
fn parses_tcp_icmp_echo_and_icmp_error_quoted_header() {
    let public_ip = Ipv4Addr::new(198, 51, 100, 10);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 5);
    let router_ip = Ipv4Addr::new(203, 0, 113, 1);

    let outbound_tcp = build_ipv4_tcp_packet(public_ip, remote_ip, 2048, 443, 1, 0, 0x02, b"hi");
    let icmp_frag_needed = build_ipv4_icmp_error(
        router_ip,
        public_ip,
        ICMP_DEST_UNREACHABLE,
        ICMP_CODE_FRAG_NEEDED,
        1400,
        &outbound_tcp,
    );

    let parsed = parse_ip_packet(&icmp_frag_needed).unwrap();
    assert_eq!(
        parsed,
        ParsedPacket::Ipv4 {
            src_ip: router_ip,
            dst_ip: public_ip,
            is_fragmented: false,
            transport: Ipv4TransportInfo::IcmpError {
                icmp_type: ICMP_DEST_UNREACHABLE,
                icmp_code: ICMP_CODE_FRAG_NEEDED,
                next_hop_mtu: 1400,
                inner_src_ip: public_ip,
                inner_dst_ip: remote_ip,
                inner_protocol: IPPROTO_TCP,
                inner_source_port_or_id: 2048,
            },
        }
    );

    let echo_reply = build_ipv4_icmp_echo(remote_ip, public_ip, ICMP_ECHO_REPLY, 2055, 1, b"ping");
    assert_eq!(
        parse_ip_packet(&echo_reply).unwrap(),
        ParsedPacket::Ipv4 {
            src_ip: remote_ip,
            dst_ip: public_ip,
            is_fragmented: false,
            transport: Ipv4TransportInfo::IcmpEcho {
                icmp_type: ICMP_ECHO_REPLY,
                icmp_code: 0,
                id: 2055,
            },
        }
    );
}

#[test]
fn identifies_non_first_ipv4_fragment() {
    let pkt = build_ipv4_packet(
        Ipv4Addr::new(203, 0, 113, 9),
        Ipv4Addr::new(198, 51, 100, 10),
        IPPROTO_UDP,
        0x1234,
        false,
        185,
        &[0xaa; 64],
    );
    assert!(matches!(
        parse_ip_packet(&pkt).unwrap(),
        ParsedPacket::Ipv4 {
            is_fragmented: true,
            transport: Ipv4TransportInfo::NonFirstFragment {
                protocol: IPPROTO_UDP,
                fragment_offset: 185,
            },
            ..
        }
    ));
}

#[test]
fn rejects_truncated_headers_and_bad_ip_versions() {
    assert_eq!(parse_ip_packet(&[]), Err(PacketParseError::TooShort));
    assert_eq!(
        parse_ip_packet(&[0x45; 19]),
        Err(PacketParseError::TooShort)
    );
    assert_eq!(
        parse_ip_packet(&[0x60; 39]),
        Err(PacketParseError::TooShort)
    );

    for bad_ver in [0u8, 3, 5, 7, 15] {
        let mut pkt = [0u8; 40];
        pkt[0] = bad_ver << 4;
        assert_eq!(
            parse_ip_packet(&pkt),
            Err(PacketParseError::InvalidVersion(bad_ver))
        );
    }
}

#[test]
fn rejects_invalid_ipv4_ihl_total_length_and_ipv6_payload_length() {
    // IPv4 ihl < 5 (ihl = 4 -> 16 bytes)
    let mut bad_ihl = [0u8; 20];
    bad_ihl[0] = 0x44;
    bad_ihl[2..4].copy_from_slice(&20u16.to_be_bytes());
    assert_eq!(parse_ip_packet(&bad_ihl), Err(PacketParseError::InvalidIhl));

    // IPv4 ihl > pkt.len() (ihl = 6 -> 24 bytes, pkt is 20 bytes)
    let mut short_ihl = [0u8; 20];
    short_ihl[0] = 0x46;
    short_ihl[2..4].copy_from_slice(&24u16.to_be_bytes());
    assert_eq!(
        parse_ip_packet(&short_ihl),
        Err(PacketParseError::InvalidIhl)
    );

    // IPv4 total_len < ihl * 4
    let mut small_total = [0u8; 24];
    small_total[0] = 0x46; // ihl = 24
    small_total[2..4].copy_from_slice(&20u16.to_be_bytes());
    assert_eq!(
        parse_ip_packet(&small_total),
        Err(PacketParseError::InvalidTotalLength)
    );

    // IPv4 total_len > pkt.len()
    let mut huge_total = [0u8; 20];
    huge_total[0] = 0x45;
    huge_total[2..4].copy_from_slice(&100u16.to_be_bytes());
    assert_eq!(
        parse_ip_packet(&huge_total),
        Err(PacketParseError::InvalidTotalLength)
    );

    // IPv6 payload_len mismatch (claims 32 bytes payload, only 10 bytes present)
    let mut bad_v6 = vec![0u8; 50];
    bad_v6[0] = 0x60;
    bad_v6[4..6].copy_from_slice(&32u16.to_be_bytes());
    assert_eq!(
        parse_ip_packet(&bad_v6),
        Err(PacketParseError::InvalidTotalLength)
    );
}

#[test]
fn rejects_truncated_or_malformed_icmpv4_quoted_headers() {
    let src = Ipv4Addr::new(203, 0, 113, 1);
    let dst = Ipv4Addr::new(198, 51, 100, 10);

    // Truncated ICMP header (< 8 bytes)
    let short_icmp = build_ipv4_packet(src, dst, IPPROTO_ICMP, 1, false, 0, &[3, 4, 0, 0]);
    assert_eq!(
        parse_ip_packet(&short_icmp),
        Err(PacketParseError::TruncatedTransport)
    );

    // Quoted IPv4 header < 20 bytes
    let trunc_quote = build_ipv4_icmp_error(src, dst, ICMP_DEST_UNREACHABLE, 3, 0, &[0x45; 12]);
    assert_eq!(
        parse_ip_packet(&trunc_quote),
        Err(PacketParseError::InvalidQuotedIcmpHeader)
    );

    // Quoted header with non-IPv4 version
    let bad_ver_quote = build_ipv4_icmp_error(src, dst, ICMP_DEST_UNREACHABLE, 3, 0, &[0x60; 28]);
    assert_eq!(
        parse_ip_packet(&bad_ver_quote),
        Err(PacketParseError::InvalidQuotedIcmpHeader)
    );

    // Quoted IPv4 header with ihl < 5 or missing 8 bytes of inner L4
    let mut bad_inner_ihl = [0u8; 28];
    bad_inner_ihl[0] = 0x44;
    let pkt_bad_ihl = build_ipv4_icmp_error(src, dst, ICMP_DEST_UNREACHABLE, 3, 0, &bad_inner_ihl);
    assert_eq!(
        parse_ip_packet(&pkt_bad_ihl),
        Err(PacketParseError::InvalidQuotedIcmpHeader)
    );

    let short_inner_l4 = build_ipv4_icmp_error(src, dst, ICMP_DEST_UNREACHABLE, 3, 0, &[0x45; 24]);
    assert_eq!(
        parse_ip_packet(&short_inner_l4),
        Err(PacketParseError::InvalidQuotedIcmpHeader)
    );

    // Quoted IPv4 with unsupported inner protocol (GRE = 47)
    let mut gre_inner = [0u8; 28];
    gre_inner[0] = 0x45;
    gre_inner[9] = 47;
    let pkt_gre = build_ipv4_icmp_error(src, dst, ICMP_TIME_EXCEEDED, 0, 0, &gre_inner);
    assert_eq!(
        parse_ip_packet(&pkt_gre),
        Err(PacketParseError::InvalidQuotedIcmpHeader)
    );
}

#[test]
fn is_edge_ingress_reply_edge_cases() {
    // Pure TCP SYN (0x02) is a new connection, NOT a reply.
    assert!(!Ipv6TransportInfo::Tcp { flags: 0x02 }.is_edge_ingress_reply());
    // TCP SYN+ACK (0x12), ACK (0x10), RST (0x04), FIN+ACK (0x11) are valid replies.
    assert!(Ipv6TransportInfo::Tcp { flags: 0x12 }.is_edge_ingress_reply());
    assert!(Ipv6TransportInfo::Tcp { flags: 0x10 }.is_edge_ingress_reply());
    assert!(Ipv6TransportInfo::Tcp { flags: 0x04 }.is_edge_ingress_reply());
    assert!(Ipv6TransportInfo::Tcp { flags: 0x11 }.is_edge_ingress_reply());

    // ICMPv6 errors (types 1..=4) only accepted when quoting a matching request.
    for t in 1..=4u8 {
        assert!(
            Ipv6TransportInfo::Icmpv6 {
                icmp_type: t,
                quotes_request: true,
            }
            .is_edge_ingress_reply()
        );
        assert!(
            !Ipv6TransportInfo::Icmpv6 {
                icmp_type: t,
                quotes_request: false,
            }
            .is_edge_ingress_reply()
        );
    }
    // Non-error ICMPv6 types (0, 5, 128 Echo Request, 129 Echo Reply) are rejected.
    for t in [0u8, 5, 128, 129] {
        assert!(
            !Ipv6TransportInfo::Icmpv6 {
                icmp_type: t,
                quotes_request: true,
            }
            .is_edge_ingress_reply()
        );
    }
    assert!(!Ipv6TransportInfo::Other.is_edge_ingress_reply());

    // End-to-end IPv6 parsing: TCP with invalid data offset (< 5) falls back to Other.
    let src: Ipv6Addr = "fd00:7276:0::1".parse().unwrap();
    let dst: Ipv6Addr = "fd00:7276:3::1".parse().unwrap();
    let mut bad_tcp = [0u8; 20];
    bad_tcp[12] = 0x30; // data offset = 3 (12 bytes < 20)
    bad_tcp[13] = 0x12;
    let pkt = build_ipv6_packet(src, dst, IPPROTO_TCP, &bad_tcp);
    assert!(matches!(
        parse_ip_packet(&pkt).unwrap(),
        ParsedPacket::Ipv6 {
            transport: Ipv6TransportInfo::Other,
            ..
        }
    ));
}
