use std::net::{Ipv4Addr, Ipv6Addr};

use super::*;
use crate::packet::{
    ICMP_CODE_FRAG_NEEDED, ICMP_DEST_UNREACHABLE, ICMP_ECHO_REPLY, ICMP_ECHO_REQUEST,
    IPPROTO_IPV6_FRAG, IPPROTO_TCP, IPPROTO_UDP, build_ipv4_icmp_echo, build_ipv4_icmp_error,
    build_ipv4_packet, build_ipv4_tcp_packet, build_ipv4_udp_packet, build_ipv6_packet,
};
use crate::router::InMemoryDirectory;

#[test]
fn outbound_shared_ipv4_tcp_udp_icmp_ownership() {
    let dir = InMemoryDirectory::new(1024, 64);
    let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
    let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    dir.set_port_block(pub_ip, 0, LookupResult::Found(job_a)); // 1024..1088
    dir.set_port_block(pub_ip, 1, LookupResult::Found(job_b)); // 1088..1152

    // TCP: owned vs foreign vs unallocated port vs unallocated IP.
    let tcp_ok = build_ipv4_tcp_packet(pub_ip, remote_ip, 1025, 8080, 1, 0, 0x02, &[]);
    assert!(validate_outbound_egress_ownership(
        job_a, &tcp_ok, &dir, None
    ));

    let tcp_foreign = build_ipv4_tcp_packet(pub_ip, remote_ip, 1090, 8080, 1, 0, 0x02, &[]);
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &tcp_foreign,
        &dir,
        None
    ));

    let tcp_unalloc = build_ipv4_tcp_packet(pub_ip, remote_ip, 1400, 8080, 1, 0, 0x02, &[]);
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &tcp_unalloc,
        &dir,
        None
    ));

    let tcp_unalloc_ip = build_ipv4_tcp_packet(
        Ipv4Addr::new(198, 51, 100, 99),
        remote_ip,
        1025,
        8080,
        1,
        0,
        0x02,
        &[],
    );
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &tcp_unalloc_ip,
        &dir,
        None
    ));

    // UDP: owned vs foreign vs unallocated.
    let udp_ok = build_ipv4_udp_packet(pub_ip, remote_ip, 1030, 53, b"dns");
    assert!(validate_outbound_egress_ownership(
        job_a, &udp_ok, &dir, None
    ));

    let udp_foreign = build_ipv4_udp_packet(pub_ip, remote_ip, 1095, 53, b"dns");
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &udp_foreign,
        &dir,
        None
    ));

    let udp_unalloc = build_ipv4_udp_packet(pub_ip, remote_ip, 1500, 53, b"dns");
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &udp_unalloc,
        &dir,
        None
    ));

    // ICMP Echo Request & Reply: owned vs foreign vs unallocated.
    let icmp_req_ok = build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REQUEST, 1040, 1, b"ping");
    assert!(validate_outbound_egress_ownership(
        job_a,
        &icmp_req_ok,
        &dir,
        None
    ));

    let icmp_rep_ok = build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REPLY, 1040, 1, b"pong");
    assert!(validate_outbound_egress_ownership(
        job_a,
        &icmp_rep_ok,
        &dir,
        None
    ));

    let icmp_foreign = build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REQUEST, 1100, 1, b"ping");
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &icmp_foreign,
        &dir,
        None
    ));

    let icmp_unalloc = build_ipv4_icmp_echo(pub_ip, remote_ip, ICMP_ECHO_REQUEST, 1600, 1, b"ping");
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &icmp_unalloc,
        &dir,
        None
    ));
}

#[test]
fn outbound_shared_ipv4_rejects_fragments_malformed_and_unknown_protocols() {
    let dir = InMemoryDirectory::new(1024, 64);
    let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
    let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
    let job_a = JobId::new(1, 1);

    dir.set_port_block(pub_ip, 0, LookupResult::Found(job_a)); // 1024..1088

    // IPv4 first fragment (MF=1, offset=0) with owned source port MUST be rejected on shared egress.
    let mut udp_hdr = Vec::new();
    udp_hdr.extend_from_slice(&1025u16.to_be_bytes());
    udp_hdr.extend_from_slice(&8080u16.to_be_bytes());
    udp_hdr.extend_from_slice(&32u16.to_be_bytes());
    udp_hdr.extend_from_slice(&0u16.to_be_bytes());
    let first_frag = build_ipv4_packet(pub_ip, remote_ip, IPPROTO_UDP, 0x1234, true, 0, &udp_hdr);
    assert!(
        !validate_outbound_egress_ownership(job_a, &first_frag, &dir, None),
        "IPv4 first fragment (MF=1, offset=0) must be rejected on shared egress"
    );

    // IPv4 non-first fragment (offset > 0) MUST be rejected on shared egress.
    let non_first_frag = build_ipv4_packet(
        pub_ip,
        remote_ip,
        IPPROTO_UDP,
        0x1234,
        false,
        185,
        &[0xaa; 32],
    );
    assert!(
        !validate_outbound_egress_ownership(job_a, &non_first_frag, &dir, None),
        "IPv4 non-first fragment (offset > 0) must be rejected on shared egress"
    );

    // Unknown IPv4 protocol (e.g. GRE = 47) MUST be rejected on shared egress.
    let unknown_proto = build_ipv4_packet(pub_ip, remote_ip, 47, 0x0001, false, 0, &[0u8; 16]);
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &unknown_proto,
        &dir,
        None
    ));

    // ICMP Error MUST be rejected on shared egress.
    let inner = build_ipv4_tcp_packet(pub_ip, remote_ip, 1025, 80, 1, 0, 0x02, &[]);
    let icmp_err = build_ipv4_icmp_error(
        pub_ip,
        remote_ip,
        ICMP_DEST_UNREACHABLE,
        ICMP_CODE_FRAG_NEEDED,
        1400,
        &inner,
    );
    assert!(!validate_outbound_egress_ownership(
        job_a, &icmp_err, &dir, None
    ));

    // Truncated / malformed packets MUST be rejected.
    assert!(!validate_outbound_egress_ownership(job_a, &[], &dir, None));
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &[0x45, 0x00, 0x00],
        &dir,
        None
    ));
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &[0x35; 20], // invalid IP version 3
        &dir,
        None
    ));
    // Truncated IPv4 TCP (only 2 bytes of L4 header).
    let trunc_tcp = build_ipv4_packet(pub_ip, remote_ip, IPPROTO_TCP, 1, false, 0, &[0x04, 0x01]);
    assert!(!validate_outbound_egress_ownership(
        job_a, &trunc_tcp, &dir, None
    ));
    // Truncated IPv6 header (< 40 bytes).
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &[0x60; 20],
        &dir,
        Some(&dir)
    ));
}

#[test]
fn outbound_dedicated_ipv4_owner_accepted_and_cross_tenant_spoof_rejected() {
    let dir = InMemoryDirectory::new(1024, 64);
    let ded_ip_a = Ipv4Addr::new(203, 0, 113, 10);
    let ded_ip_b = Ipv4Addr::new(203, 0, 113, 20);
    let remote_ip = Ipv4Addr::new(198, 51, 100, 1);
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    dir.set_dedicated_ip(IpAddr::V4(ded_ip_a), LookupResult::Found(job_a));
    dir.set_dedicated_ip(IpAddr::V4(ded_ip_b), LookupResult::Found(job_b));

    // Owner job_a sending from its own dedicated IPv4 (any port, even fragmented) -> ACCEPTED.
    let ok_pkt = build_ipv4_tcp_packet(ded_ip_a, remote_ip, 443, 50000, 1, 0, 0x10, &[]);
    assert!(validate_outbound_egress_ownership(
        job_a,
        &ok_pkt,
        &dir,
        Some(&dir)
    ));
    let ok_frag = build_ipv4_packet(ded_ip_a, remote_ip, IPPROTO_UDP, 7, true, 0, &[0u8; 16]);
    assert!(validate_outbound_egress_ownership(
        job_a,
        &ok_frag,
        &dir,
        Some(&dir)
    ));

    // Cross-tenant spoofing: job_a sending with job_b's dedicated IPv4 -> REJECTED!
    let spoof_pkt = build_ipv4_tcp_packet(ded_ip_b, remote_ip, 443, 50000, 1, 0, 0x10, &[]);
    assert!(
        !validate_outbound_egress_ownership(job_a, &spoof_pkt, &dir, Some(&dir)),
        "cross-tenant dedicated IPv4 spoofing must be rejected"
    );

    // Without dedicated_ip_lookup, dedicated IPv4 is not in shared port blocks -> REJECTED.
    assert!(!validate_outbound_egress_ownership(
        job_a, &ok_pkt, &dir, None
    ));
}

#[test]
fn outbound_ipv6_requires_matching_dedicated_owner() {
    let dir = InMemoryDirectory::new(1024, 64);
    let v6_a: Ipv6Addr = "2001:db8:1::a".parse().unwrap();
    let v6_b: Ipv6Addr = "2001:db8:1::b".parse().unwrap();
    let v6_unowned: Ipv6Addr = "2001:db8:1::ff".parse().unwrap();
    let v6_remote: Ipv6Addr = "2001:db8:2::1".parse().unwrap();
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    dir.set_dedicated_ip(IpAddr::V6(v6_a), LookupResult::Found(job_a));
    dir.set_dedicated_ip(IpAddr::V6(v6_b), LookupResult::Found(job_b));

    let pkt_a = build_ipv6_packet(v6_a, v6_remote, IPPROTO_TCP, &[0u8; 20]);
    let pkt_b = build_ipv6_packet(v6_b, v6_remote, IPPROTO_TCP, &[0u8; 20]);
    let pkt_unowned = build_ipv6_packet(v6_unowned, v6_remote, IPPROTO_TCP, &[0u8; 20]);

    // IPv6 with no dedicated lookup -> REJECTED.
    assert!(
        !validate_outbound_egress_ownership(job_a, &pkt_a, &dir, None),
        "IPv6 without dedicated_ip_lookup must be rejected"
    );

    // IPv6 with unowned address -> REJECTED.
    assert!(
        !validate_outbound_egress_ownership(job_a, &pkt_unowned, &dir, Some(&dir)),
        "IPv6 with unowned source must be rejected"
    );

    // IPv6 with foreign dedicated owner -> REJECTED.
    assert!(
        !validate_outbound_egress_ownership(job_a, &pkt_b, &dir, Some(&dir)),
        "IPv6 with foreign dedicated owner must be rejected"
    );

    // IPv6 with matching sender_job_id dedicated owner -> ACCEPTED.
    assert!(validate_outbound_egress_ownership(
        job_a,
        &pkt_a,
        &dir,
        Some(&dir)
    ));
}

#[test]
fn outbound_egress_icmp_error_foreign_port_ipv4_options_and_ipv6_ext_headers() {
    let dir = InMemoryDirectory::new(1024, 64);
    let pub_ip = Ipv4Addr::new(198, 51, 100, 10);
    let remote_ip = Ipv4Addr::new(203, 0, 113, 5);
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);

    dir.set_port_block(pub_ip, 0, LookupResult::Found(job_a)); // 1024..1088
    dir.set_port_block(pub_ip, 1, LookupResult::Found(job_b)); // 1088..1152

    // 1. ICMP error packet referencing a foreign port (owned by job_b) MUST be rejected for job_a.
    let foreign_inner = build_ipv4_udp_packet(pub_ip, remote_ip, 1090, 53, b"dns");
    let icmp_err_foreign = build_ipv4_icmp_error(
        pub_ip,
        remote_ip,
        ICMP_DEST_UNREACHABLE,
        3,
        0,
        &foreign_inner,
    );
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &icmp_err_foreign,
        &dir,
        Some(&dir)
    ));

    // 2. IPv4 packet with IP options (ihl = 6 -> 24-byte header): owned port accepted, foreign rejected.
    let build_ipv4_with_opts = |src_port: u16| {
        let mut pkt = vec![0u8; 24 + 8];
        pkt[0] = 0x46; // version 4, ihl 6 (24 bytes)
        pkt[2..4].copy_from_slice(&(32u16).to_be_bytes());
        pkt[8] = 64;
        pkt[9] = IPPROTO_UDP;
        pkt[12..16].copy_from_slice(&pub_ip.octets());
        pkt[16..20].copy_from_slice(&remote_ip.octets());
        // 4 bytes of NOP options at [20..24]
        pkt[20..24].copy_from_slice(&[1, 1, 1, 1]);
        // UDP header starts at offset 24
        pkt[24..26].copy_from_slice(&src_port.to_be_bytes());
        pkt[26..28].copy_from_slice(&443u16.to_be_bytes());
        pkt[28..30].copy_from_slice(&8u16.to_be_bytes());
        pkt
    };
    assert!(validate_outbound_egress_ownership(
        job_a,
        &build_ipv4_with_opts(1030),
        &dir,
        None
    ));
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &build_ipv4_with_opts(1090),
        &dir,
        None
    ));

    // 3. IPv6 with extension headers (Fragment header = 44, Hop-by-Hop = 0):
    //    spoofed source rejected, owned dedicated IPv6 accepted.
    let v6_a: Ipv6Addr = "2001:db8:1::a".parse().unwrap();
    let v6_b: Ipv6Addr = "2001:db8:1::b".parse().unwrap();
    let v6_remote: Ipv6Addr = "2001:db8:2::1".parse().unwrap();
    dir.set_dedicated_ip(IpAddr::V6(v6_a), LookupResult::Found(job_a));
    dir.set_dedicated_ip(IpAddr::V6(v6_b), LookupResult::Found(job_b));

    let v6_frag_spoof = build_ipv6_packet(v6_b, v6_remote, IPPROTO_IPV6_FRAG, &[0u8; 24]);
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &v6_frag_spoof,
        &dir,
        Some(&dir)
    ));
    let v6_hbh_spoof = build_ipv6_packet(v6_b, v6_remote, 0, &[0u8; 24]);
    assert!(!validate_outbound_egress_ownership(
        job_a,
        &v6_hbh_spoof,
        &dir,
        Some(&dir)
    ));
    let v6_frag_owned = build_ipv6_packet(v6_a, v6_remote, IPPROTO_IPV6_FRAG, &[0u8; 24]);
    assert!(validate_outbound_egress_ownership(
        job_a,
        &v6_frag_owned,
        &dir,
        Some(&dir)
    ));
}
