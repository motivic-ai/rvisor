use super::*;

#[test]
fn ipv6_sandbox_address_is_bijective_and_separate_from_control() {
    let cfg = AddressConfig::default();
    assert!(cfg.validate().is_ok());

    let id = JobId::new(0x1234, 0x0102_0304_0506_0708);
    let priv_ip = cfg.sandbox_ipv6(id);
    let ctrl_ip = cfg.control_ipv6(id);

    assert_ne!(priv_ip, ctrl_ip);
    assert_eq!(cfg.decode_sandbox_ipv6(priv_ip), Some(id));
    assert_eq!(cfg.decode_control_ipv6(priv_ip), None);
    assert_eq!(cfg.decode_control_ipv6(ctrl_ip), Some(id));
    assert_eq!(cfg.decode_sandbox_ipv6(ctrl_ip), None);
    assert!(cfg.is_control_ipv6(ctrl_ip));
    assert!(!cfg.is_control_ipv6(priv_ip));

    let edge_ip = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    assert!(cfg.is_edge_ingress_ipv6(edge_ip));
    assert!(!cfg.is_edge_ingress_ipv6(priv_ip));
    assert!(!cfg.is_edge_ingress_ipv6(ctrl_ip));
    assert!(!cfg.is_edge_ingress_ipv6(cfg.dns_ipv6));

    let mut dup_priv = cfg.clone();
    dup_priv.edge_ingress_prefix = dup_priv.private_prefix;
    assert!(dup_priv.validate().is_err());

    let mut dup_ctrl = cfg.clone();
    dup_ctrl.edge_ingress_prefix = dup_ctrl.control_prefix;
    assert!(dup_ctrl.validate().is_err());

    let mut dns_in_edge = cfg.clone();
    dns_in_edge.dns_ipv6 = edge_ip;
    assert!(dns_in_edge.validate().is_err());

    let mut edge_over_dns = cfg.clone();
    edge_over_dns.edge_ingress_prefix = [0xfd, 0x00, 0x72, 0x76, 0x00, 0x02];
    assert!(edge_over_dns.validate().is_err());
}

#[test]
fn internal_name_round_trip() {
    let id = JobId::new(7, 987_654_321);
    let fqdn = format_sandbox_internal_name(id);
    assert_eq!(fqdn, "7-987654321.rvisor.internal");
    let label = fqdn.strip_suffix(".rvisor.internal").unwrap();
    assert_eq!(parse_job_id_label(label), Some(id));
    assert_eq!(parse_job_id_label("not-a-num"), None);
}

#[test]
fn tcp_packet_checksum_verification() {
    let pkt4 = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(203, 0, 113, 2),
        12345,
        443,
        1000,
        2000,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        b"hello world",
    );
    assert!(verify_ipv4_header_checksum(&pkt4));
    assert!(verify_tcp_checksum(&pkt4));

    let cfg = AddressConfig::default();
    let pkt6 = build_ipv6_tcp_packet(
        cfg.sandbox_ipv6(JobId::new(1, 1)),
        cfg.sandbox_ipv6(JobId::new(1, 2)),
        5000,
        8080,
        42,
        99,
        tcp_flags::ACK,
        32768,
        b"ipv6 payload",
    );
    assert!(verify_tcp_checksum(&pkt6));
}

#[test]
fn address_config_validate_rejects_overlapping_prefixes() {
    let base = AddressConfig::default();

    let mut priv_eq_ctrl = base.clone();
    priv_eq_ctrl.control_prefix = priv_eq_ctrl.private_prefix;
    assert!(priv_eq_ctrl.validate().is_err());

    let mut priv_eq_edge = base.clone();
    priv_eq_edge.edge_ingress_prefix = priv_eq_edge.private_prefix;
    assert!(priv_eq_edge.validate().is_err());

    let mut ctrl_eq_edge = base.clone();
    ctrl_eq_edge.edge_ingress_prefix = ctrl_eq_edge.control_prefix;
    assert!(ctrl_eq_edge.validate().is_err());
}

#[test]
fn parse_ipv6_prefix48_valid_and_malformed_inputs() {
    assert_eq!(
        parse_ipv6_prefix48("fd00:7276:0003::/48").unwrap(),
        [0xfd, 0x00, 0x72, 0x76, 0x00, 0x03]
    );
    assert_eq!(
        parse_ipv6_prefix48("fd00:7276:0003::1").unwrap(),
        [0xfd, 0x00, 0x72, 0x76, 0x00, 0x03]
    );

    for bad in [
        "",
        "not-an-ip",
        "192.168.0.1",
        "fd00:7276:0003::/64",
        "fd00:7276:0003::/48/48",
        "fd00::1::2/48",
    ] {
        assert!(
            parse_ipv6_prefix48(bad).is_err(),
            "expected error for `{bad}`"
        );
    }
}

#[test]
fn parse_job_id_label_boundaries_and_invalid_inputs() {
    assert_eq!(parse_job_id_label("0-0"), Some(JobId::new(0, 0)));
    assert_eq!(
        parse_job_id_label("65535-18446744073709551615"),
        Some(JobId::new(u16::MAX, u64::MAX))
    );

    for bad in [
        "",
        "-",
        "1-",
        "-1",
        "12345",
        "65536-1",
        "1-18446744073709551616",
        "0x1-0x2",
        "dead-beef",
        "-1-2",
        "1-2-3",
    ] {
        assert_eq!(parse_job_id_label(bad), None, "expected None for `{bad}`");
    }
}

#[test]
fn checksum_verifiers_detect_header_and_payload_corruption() {
    let pkt4 = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 1),
        Ipv4Addr::new(203, 0, 113, 2),
        12345,
        443,
        1000,
        2000,
        tcp_flags::ACK | tcp_flags::PSH,
        65535,
        b"checksum-test-v4",
    );

    // Corrupt IPv4 TTL byte -> header checksum fails, TCP checksum still passes.
    let mut bad_v4_hdr = pkt4.clone();
    bad_v4_hdr[8] ^= 0x01;
    assert!(!verify_ipv4_header_checksum(&bad_v4_hdr));

    // Corrupt IPv4 TCP payload byte -> IPv4 header checksum passes, TCP checksum fails.
    let mut bad_v4_tcp = pkt4.clone();
    let last = bad_v4_tcp.len() - 1;
    bad_v4_tcp[last] ^= 0x80;
    assert!(verify_ipv4_header_checksum(&bad_v4_tcp));
    assert!(!verify_tcp_checksum(&bad_v4_tcp));

    // Truncated packet returns false without panicking.
    assert!(!verify_ipv4_header_checksum(&pkt4[..10]));
    assert!(!verify_tcp_checksum(&pkt4[..10]));

    let cfg = AddressConfig::default();
    let pkt6 = build_ipv6_tcp_packet(
        cfg.sandbox_ipv6(JobId::new(1, 1)),
        cfg.sandbox_ipv6(JobId::new(1, 2)),
        5000,
        8080,
        42,
        99,
        tcp_flags::ACK,
        32768,
        b"checksum-test-v6",
    );

    // Corrupt IPv6 TCP payload -> fails.
    let mut bad_v6_payload = pkt6.clone();
    let last6 = bad_v6_payload.len() - 1;
    bad_v6_payload[last6] ^= 0x01;
    assert!(!verify_tcp_checksum(&bad_v6_payload));

    // Corrupt IPv6 source address (pseudo-header) -> fails.
    let mut bad_v6_src = pkt6.clone();
    bad_v6_src[23] ^= 0x01;
    assert!(!verify_tcp_checksum(&bad_v6_src));
}
