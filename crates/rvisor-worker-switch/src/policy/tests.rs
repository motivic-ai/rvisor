use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_protocol::JobId;

use crate::address::{
    IPPROTO_ICMP, IPPROTO_TCP, TransportMeta, build_ipv4_tcp_packet, parse_ip_packet, tcp_flags,
};
use crate::crypto::{SHA256_LEN, hmac_sha256};

use super::*;

#[test]
fn cidr_from_str() {
    use std::str::FromStr;
    assert_eq!(
        IpCidr::from_str("10.1.0.0/16"),
        Ok(IpCidr::v4(Ipv4Addr::new(10, 1, 0, 0), 16))
    );
    assert_eq!(
        IpCidr::from_str("127.0.0.1"),
        Ok(IpCidr::v4(Ipv4Addr::LOCALHOST, 32))
    );
    assert_eq!(
        IpCidr::from_str("fd00::/8"),
        Ok(IpCidr::v6("fd00::".parse().unwrap(), 8))
    );
    assert!(IpCidr::from_str("10.0.0.0/33").is_err());
    assert!(IpCidr::from_str("example.com").is_err());
}

#[test]
fn post_quantum_client_hello_1byte_out_of_order_reassembly() {
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["*.example.com"]));
    let dst = Ipv4Addr::new(93, 184, 216, 34);
    let src = Ipv4Addr::new(198, 51, 100, 10);
    engine.record_learned_allowance(IpAddr::V4(dst), "api.example.com", 60_000);

    // 2,048+ byte post-quantum ClientHello
    let ch = build_tls_client_hello("api.example.com", 2000);
    assert!(ch.len() > 2048);

    // 1. Send SYN (ISN = 1000 -> base_seq = 1001)
    let syn = build_ipv4_tcp_packet(src, dst, 50000, 443, 1000, 0, tcp_flags::SYN, 65535, &[]);
    let parsed_syn = parse_ip_packet(&syn).unwrap();
    assert!(matches!(
        engine.evaluate_egress(&parsed_syn, syn, 1000),
        EgressDecision::Allow(_)
    ));

    // 2. Send first 32 bytes as 1-byte segments in reverse order (excluding byte 0),
    //    then remaining bytes in out-of-order 100-byte chunks, then byte 0 LAST!
    let mut chunks: Vec<(usize, usize)> = (1..32).rev().map(|i| (i, i + 1)).collect();
    let mut tail = Vec::new();
    let mut off = 32usize;
    while off < ch.len() {
        let end = (off + 100).min(ch.len());
        tail.push((off, end));
        off = end;
    }
    tail.reverse();
    chunks.extend(tail);

    for &(start, end) in &chunks {
        let pkt = build_ipv4_tcp_packet(
            src,
            dst,
            50000,
            443,
            1001 + start as u32,
            1,
            tcp_flags::ACK,
            65535,
            &ch[start..end],
        );
        let parsed = parse_ip_packet(&pkt).unwrap();
        assert_eq!(
            engine.evaluate_egress(&parsed, pkt, 1000),
            EgressDecision::Hold
        );
    }

    // Byte 0 arrives last -> contiguous stream completes -> SNI verified -> all packets released!
    let pkt0 = build_ipv4_tcp_packet(
        src,
        dst,
        50000,
        443,
        1001,
        1,
        tcp_flags::ACK,
        65535,
        &ch[0..1],
    );
    let parsed0 = parse_ip_packet(&pkt0).unwrap();
    match engine.evaluate_egress(&parsed0, pkt0, 1000) {
        EgressDecision::Allow(released) => assert_eq!(released.len(), chunks.len() + 1),
        other => panic!("expected Allow with all segments, got {other:?}"),
    }

    // Subsequent segment passes immediately via remembered verdict!
    let next = build_ipv4_tcp_packet(
        src,
        dst,
        50000,
        443,
        1001 + ch.len() as u32,
        1,
        tcp_flags::ACK,
        65535,
        b"application data",
    );
    let parsed_next = parse_ip_packet(&next).unwrap();
    assert!(matches!(
        engine.evaluate_egress(&parsed_next, next, 1000),
        EgressDecision::Allow(v) if v.len() == 1
    ));
}

#[test]
fn fin_and_rst_evict_decided_flows_and_prevent_max_flows_exhaustion() {
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["api.example.com"]))
        .with_max_flows(4);
    let src = Ipv4Addr::new(198, 51, 100, 10);
    let dst = Ipv4Addr::new(93, 184, 216, 34);
    engine.record_learned_allowance(IpAddr::V4(dst), "api.example.com", 60_000);
    let allowed_ch = build_tls_client_hello("api.example.com", 0);
    let denied_ch = build_tls_client_hello("evil.example.com", 0);

    // Run 20 sequential connections (5x max_flows), alternating FIN and RST and
    // alternating Allowed and Denied flows. None may leak into `flows`.
    for i in 0..20u16 {
        let sport = 40_000 + i;
        let syn = build_ipv4_tcp_packet(src, dst, sport, 443, 1000, 0, tcp_flags::SYN, 65535, &[]);
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&syn).unwrap(), syn, 1000),
            EgressDecision::Allow(_)
        ));

        let is_allowed = i % 2 == 0;
        let ch = if is_allowed { &allowed_ch } else { &denied_ch };
        let data = build_ipv4_tcp_packet(src, dst, sport, 443, 1001, 1, tcp_flags::ACK, 65535, ch);
        let dec = engine.evaluate_egress(&parse_ip_packet(&data).unwrap(), data, 1000);
        if is_allowed {
            assert!(matches!(dec, EgressDecision::Allow(_)));
        } else {
            assert_eq!(
                dec,
                EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
            );
        }
        assert_eq!(engine.flow_count(), 1);

        let close_flag = if (i / 2) % 2 == 0 {
            tcp_flags::FIN | tcp_flags::ACK
        } else {
            tcp_flags::RST
        };
        let close = build_ipv4_tcp_packet(
            src,
            dst,
            sport,
            443,
            1001 + ch.len() as u32,
            1,
            close_flag,
            65535,
            &[],
        );
        let close_dec = engine.evaluate_egress(&parse_ip_packet(&close).unwrap(), close, 1000);
        if is_allowed {
            // Closing FIN/RST for an Allowed flow is forwarded and evicts the flow.
            assert!(matches!(close_dec, EgressDecision::Allow(v) if v.len() == 1));
        } else {
            // Closing FIN/RST for a Denied flow is still dropped, but cleans up the entry.
            assert_eq!(
                close_dec,
                EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
            );
        }
        assert_eq!(engine.flow_count(), 0, "flow {i} leaked after close");
    }
}

#[test]
fn port_reuse_with_new_syn_reinspects_sni_and_blocks_disallowed_domain() {
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["api.example.com"]));
    let src = Ipv4Addr::new(198, 51, 100, 10);
    let shared_cdn_ip = Ipv4Addr::new(93, 184, 216, 34);
    let sport = 55_123u16;
    engine.record_learned_allowance(IpAddr::V4(shared_cdn_ip), "api.example.com", 60_000);

    // 1. First connection on (src, sport) -> (shared_cdn_ip, 443) to allowed domain.
    let syn1 = build_ipv4_tcp_packet(
        src,
        shared_cdn_ip,
        sport,
        443,
        10_000,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&syn1).unwrap(), syn1, 1000),
        EgressDecision::Allow(_)
    ));
    let ch1 = build_tls_client_hello("api.example.com", 0);
    let pkt1 = build_ipv4_tcp_packet(
        src,
        shared_cdn_ip,
        sport,
        443,
        10_001,
        1,
        tcp_flags::ACK,
        65535,
        &ch1,
    );
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&pkt1).unwrap(), pkt1, 1000),
        EgressDecision::Allow(_)
    ));

    // 2. Reuse the EXACT same 4-tuple with a new SYN (even without an intervening FIN/RST!)
    //    and send a ClientHello for a disallowed domain on the same shared CDN IP.
    let syn2 = build_ipv4_tcp_packet(
        src,
        shared_cdn_ip,
        sport,
        443,
        90_000,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&syn2).unwrap(), syn2, 2000),
        EgressDecision::Allow(_)
    ));
    let evil_ch = build_tls_client_hello("evil.example.com", 0);
    let pkt2 = build_ipv4_tcp_packet(
        src,
        shared_cdn_ip,
        sport,
        443,
        90_001,
        1,
        tcp_flags::ACK,
        65535,
        &evil_ch,
    );
    assert_eq!(
        engine.evaluate_egress(&parse_ip_packet(&pkt2).unwrap(), pkt2, 2000),
        EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch),
        "reused 4-tuple must re-inspect SNI and deny disallowed domain"
    );
}

#[test]
fn idle_half_open_flows_are_evicted_when_at_max_flows() {
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["api.example.com"]))
        .with_max_flows(4);
    let src = Ipv4Addr::new(198, 51, 100, 10);
    let dst = Ipv4Addr::new(93, 184, 216, 34);
    engine.record_learned_allowance(IpAddr::V4(dst), "api.example.com", 500_000);

    // Fill the table with 4 half-open SYNs at t = 1_000 that never finish.
    for i in 0..4u16 {
        let syn = build_ipv4_tcp_packet(
            src,
            dst,
            30_000 + i,
            443,
            1000,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&syn).unwrap(), syn, 1_000),
            EgressDecision::Allow(_)
        ));
    }
    assert_eq!(engine.flow_count(), 4);

    // After the inspecting idle timeout (> 30s), a new connection evicts the stale
    // half-open flows and succeeds.
    let syn_new = build_ipv4_tcp_packet(src, dst, 30_100, 443, 5000, 0, tcp_flags::SYN, 65535, &[]);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&syn_new).unwrap(), syn_new, 40_000),
        EgressDecision::Allow(_)
    ));
    let ch = build_tls_client_hello("api.example.com", 0);
    let data = build_ipv4_tcp_packet(src, dst, 30_100, 443, 5001, 1, tcp_flags::ACK, 65535, &ch);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&data).unwrap(), data, 40_000),
        EgressDecision::Allow(_)
    ));
    assert_eq!(engine.flow_count(), 1);
}

#[test]
fn first_flight_buffer_bounds_overlapping_and_duplicate_segments() {
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["api.example.com"]));
    let src = Ipv4Addr::new(198, 51, 100, 10);
    let dst = Ipv4Addr::new(93, 184, 216, 34);
    engine.record_learned_allowance(IpAddr::V4(dst), "api.example.com", 60_000);

    let flow_key = FlowKey {
        src_ip: IpAddr::V4(src),
        dst_ip: IpAddr::V4(dst),
        src_port: 51_000,
        dst_port: 443,
    };

    // Case A: Repeated identical out-of-order segments at seq = ISN + 2 (missing byte 0).
    // Duplicates are deduplicated (buffered packets stays at 1) and fail closed once
    // duplicate budget is exceeded.
    let syn = build_ipv4_tcp_packet(src, dst, 51_000, 443, 1000, 0, tcp_flags::SYN, 65535, &[]);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&syn).unwrap(), syn, 1000),
        EgressDecision::Allow(_)
    ));

    let payload = vec![0x41u8; 1024];
    let mut denied_at = None;
    for attempt in 0..(MAX_FIRST_FLIGHT_PACKETS + 10) {
        let pkt = build_ipv4_tcp_packet(
            src,
            dst,
            51_000,
            443,
            1002, // ISN + 2: leaves byte 0 missing so inspection stays Held
            1,
            tcp_flags::ACK,
            65535,
            &payload,
        );
        let dec = engine.evaluate_egress(&parse_ip_packet(&pkt).unwrap(), pkt, 1000);
        if let Some((pkts, raw_bytes)) = engine.inspecting_buffer_stats(&flow_key) {
            assert_eq!(pkts, 1, "identical retransmissions must be deduplicated");
            assert!(raw_bytes <= MAX_FIRST_FLIGHT_RAW_BYTES);
        }
        if dec == EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch) {
            denied_at = Some(attempt);
            break;
        }
        assert_eq!(dec, EgressDecision::Hold);
    }
    assert!(
        denied_at.is_some(),
        "repeated duplicate flood must fail closed once limit is exceeded"
    );

    // Case B: Sliding overlapping 1 KiB segments starting at ISN + 2, ISN + 3, ...
    // Each adds 1 new byte of payload while carrying 1 KiB+ of raw packet bytes.
    // Must stay strictly bounded by MAX_FIRST_FLIGHT_RAW_BYTES and fail closed.
    let flow_key_b = FlowKey {
        src_port: 51_001,
        ..flow_key
    };
    let syn_b = build_ipv4_tcp_packet(src, dst, 51_001, 443, 2000, 0, tcp_flags::SYN, 65535, &[]);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&syn_b).unwrap(), syn_b, 1000),
        EgressDecision::Allow(_)
    ));

    let mut denied_b = false;
    for step in 0..64u32 {
        let pkt = build_ipv4_tcp_packet(
            src,
            dst,
            51_001,
            443,
            2002 + step,
            1,
            tcp_flags::ACK,
            65535,
            &payload,
        );
        let dec = engine.evaluate_egress(&parse_ip_packet(&pkt).unwrap(), pkt, 1000);
        if let Some((pkts, raw_bytes)) = engine.inspecting_buffer_stats(&flow_key_b) {
            assert!(pkts <= MAX_FIRST_FLIGHT_PACKETS);
            assert!(raw_bytes <= MAX_FIRST_FLIGHT_RAW_BYTES);
        }
        if dec == EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch) {
            denied_b = true;
            break;
        }
        assert_eq!(dec, EgressDecision::Hold);
    }
    assert!(
        denied_b,
        "sliding overlapping segments must fail closed once raw-byte cap is exceeded"
    );
}

#[test]
fn learned_allowances_prune_expired_and_enforce_max_bound() {
    let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["*.example.com"]));
    let src = Ipv4Addr::new(198, 51, 100, 10);

    // Insert MAX_LEARNED_ALLOWANCES + 500 distinct IPs with staggered expiries.
    for i in 0..(MAX_LEARNED_ALLOWANCES + 500) {
        let ip = IpAddr::V4(Ipv4Addr::new(
            203,
            0,
            ((i >> 8) & 0xff) as u8,
            (i & 0xff) as u8,
        ));
        // Avoid 203.0.0.0/8 collision with special ranges (203.0.x.x is public).
        engine.record_learned_allowance(ip, &format!("h{i}.example.com"), 10_000 + i as u64);
        assert!(
            engine.learned_count() <= MAX_LEARNED_ALLOWANCES,
            "learned_count exceeded bound at i={i}: {}",
            engine.learned_count()
        );
    }
    assert_eq!(engine.learned_count(), MAX_LEARNED_ALLOWANCES);

    // Advance engine clock via evaluate_egress past all recorded expiries, then
    // trigger pruning by inserting one fresh allowance.
    let probe_dst = Ipv4Addr::new(198, 51, 100, 99);
    let syn = build_ipv4_tcp_packet(
        src,
        probe_dst,
        45_000,
        443,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    assert_eq!(
        engine.evaluate_egress(&parse_ip_packet(&syn).unwrap(), syn, 100_000),
        EgressDecision::Deny(PolicyDropReason::UnlearnedDomainIp)
    );

    // Inserting a new entry at capacity prunes all expired entries first.
    engine.record_learned_allowance(IpAddr::V4(probe_dst), "fresh.example.com", 200_000);
    assert_eq!(engine.learned_count(), 1);
    let active = engine.active_allowances(100_000);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].dst_ip, IpAddr::V4(probe_dst));
    assert_eq!(active[0].domain, "fresh.example.com");
}

#[test]
fn sealed_state_token_round_trip_and_tamper_rejection() {
    let policy = EgressPolicy::allow_domains(["api.example.com"]);
    let state = ExportedSandboxState {
        job_id: JobId::new(1, 99),
        tenant_id: 7,
        network_id: 42,
        policy_digest: policy.digest(),
        learned_allowances: vec![LearnedAllowance {
            dst_ip: IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            domain: "api.example.com".into(),
            expires_at_ms: 99_999,
        }],
        flow_verdicts: vec![ExportedFlowVerdict {
            flow: FlowKey {
                src_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
                dst_ip: IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                src_port: 12345,
                dst_port: 443,
            },
            verdict: ExportedVerdict::Allowed {
                domain: "api.example.com".into(),
            },
        }],
    };

    let secret = [0xABu8; 32];
    let mut at_seal = state.clone();
    let mut expired = state.learned_allowances[0].clone();
    expired.expires_at_ms = 99_980;
    at_seal.learned_allowances.push(expired);
    let token = seal_sandbox_state(&at_seal, &secret, 99_990);
    let unsealed =
        unseal_sandbox_state(&token, state.job_id, 42, &policy.digest(), &secret, 100).unwrap();
    let mut expected = state.clone();
    expected.learned_allowances[0].expires_at_ms = 109;
    assert_eq!(unsealed, expected);

    // Sealing at zero writes the absolute expiry used in v2. Authenticate the v2 header.
    let mut previous = seal_sandbox_state(&state, &secret, 0);
    previous.truncate(previous.len() - SHA256_LEN);
    previous[4..6].copy_from_slice(&2u16.to_le_bytes());
    previous.extend_from_slice(&hmac_sha256(&secret, &previous));
    assert_eq!(
        unseal_sandbox_state(&previous, state.job_id, 42, &policy.digest(), &secret, 100),
        Err(StateTokenError::UnsupportedVersion(2))
    );

    // Tampered byte fails MAC check
    let mut forged = token.clone();
    forged[12] ^= 0x01;
    assert_eq!(
        unseal_sandbox_state(&forged, state.job_id, 42, &policy.digest(), &secret, 0),
        Err(StateTokenError::InvalidMac)
    );

    // Replay under a different sandbox ID fails identity check
    assert_eq!(
        unseal_sandbox_state(&token, JobId::new(1, 100), 42, &policy.digest(), &secret, 0),
        Err(StateTokenError::IdentityMismatch)
    );

    // Token sealed under one CIDR port range is refused under another
    let cidr = IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24);
    let mut p_443 = EgressPolicy::deny_all();
    p_443
        .cidr_rules
        .push(CidrRule::allow(cidr).with_ports(PortRange { lo: 443, hi: 443 }));
    let p_all = EgressPolicy::allow_cidrs([cidr]);
    let mut port_state = state.clone();
    port_state.policy_digest = p_443.digest();
    let port_token = seal_sandbox_state(&port_state, &secret, 0);
    assert_eq!(
        unseal_sandbox_state(
            &port_token,
            port_state.job_id,
            42,
            &p_443.digest(),
            &secret,
            0
        ),
        Ok(port_state)
    );
    assert_eq!(
        unseal_sandbox_state(&port_token, state.job_id, 42, &p_all.digest(), &secret, 0),
        Err(StateTokenError::PolicyMismatch)
    );
}

fn build_ipv4_icmp_echo(src: Ipv4Addr, dst: Ipv4Addr, echo_id: u16) -> Vec<u8> {
    let mut pkt = vec![0x45, 0, 0, 28, 0, 0, 0, 0, 64, IPPROTO_ICMP, 0, 0];
    pkt.extend_from_slice(&src.octets());
    pkt.extend_from_slice(&dst.octets());
    let [id_hi, id_lo] = echo_id.to_be_bytes();
    pkt.extend_from_slice(&[8, 0, 0, 0, id_hi, id_lo, 0, 1]);
    let ip_sum = crate::address::ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&ip_sum.to_be_bytes());
    let icmp_sum = crate::address::internet_checksum(&pkt[20..]);
    pkt[22..24].copy_from_slice(&icmp_sum.to_be_bytes());
    pkt
}

fn refragment_ipv4(mut pkt: Vec<u8>, len: usize, more: bool, offset: usize) -> Vec<u8> {
    pkt.truncate(len);
    pkt[2..4].copy_from_slice(&(len as u16).to_be_bytes());
    let field = (u16::from(more) << 13) | (offset / 8) as u16;
    pkt[6..8].copy_from_slice(&field.to_be_bytes());
    pkt[10..12].copy_from_slice(&[0, 0]);
    let sum = crate::address::ipv4_header_checksum(&pkt[..20]);
    pkt[10..12].copy_from_slice(&sum.to_be_bytes());
    pkt
}

#[test]
fn port_range_matching_and_non_all_never_matches_icmp() {
    assert!(PortRange::ALL.is_all());
    assert!(PortRange::ALL.contains(0));
    assert!(PortRange::ALL.contains(u16::MAX));
    let https = PortRange { lo: 443, hi: 443 };
    assert!(!https.is_all());
    assert!(https.contains(443));
    assert!(!https.contains(80));

    let mut policy = EgressPolicy::deny_all();
    policy.cidr_rules.push(
        CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
            .with_proto(CidrProto::Any)
            .with_ports(PortRange { lo: 443, hi: 444 }),
    );
    let mut engine = SandboxPolicyEngine::new(policy);

    let src = Ipv4Addr::new(198, 51, 100, 1);
    let dst = Ipv4Addr::new(203, 0, 113, 9);

    let tcp_443 = build_ipv4_tcp_packet(src, dst, 40000, 443, 1, 0, tcp_flags::SYN, 65535, &[]);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&tcp_443).unwrap(), tcp_443, 0),
        EgressDecision::Allow(_)
    ));

    let udp_444 = crate::address::build_ipv4_udp_packet(src, dst, 40001, 444, b"hi");
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&udp_444).unwrap(), udp_444, 0),
        EgressDecision::Allow(_)
    ));

    let tcp_80 = build_ipv4_tcp_packet(src, dst, 40002, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
    assert_eq!(
        engine.evaluate_egress(&parse_ip_packet(&tcp_80).unwrap(), tcp_80, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );

    let icmp = build_ipv4_icmp_echo(src, dst, 443);
    assert_eq!(crate::address::internet_checksum(&icmp[20..]), 0);
    let parsed_icmp = parse_ip_packet(&icmp).unwrap();
    assert_eq!(
        parsed_icmp.transport,
        TransportMeta::Icmp {
            icmp_type: 8,
            icmp_code: 0,
            echo_id: Some(443),
        }
    );
    assert_eq!(
        engine.evaluate_egress(&parsed_icmp, icmp, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );
}

#[test]
fn port_range_deny_fails_closed_on_unreadable_l4() {
    let policy = EgressPolicy {
        default_action: RuleAction::Allow,
        cidr_rules: vec![
            CidrRule::deny(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 22, hi: 22 }),
            CidrRule::deny(IpCidr::v6("2001:db8::".parse().unwrap(), 32))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 22, hi: 22 }),
        ],
        ..EgressPolicy::deny_all()
    };
    let mut engine = SandboxPolicyEngine::new(policy);

    let src4 = Ipv4Addr::new(198, 51, 100, 1);
    let dst4 = Ipv4Addr::new(203, 0, 113, 7);
    let src6: Ipv6Addr = "2001:db8:1::1".parse().unwrap();
    let dst6: Ipv6Addr = "2001:db8::7".parse().unwrap();

    // IPv4 tiny first fragment (MF set, 8 bytes of TCP header < 20 bytes) -> Denied.
    let whole = build_ipv4_tcp_packet(src4, dst4, 40_000, 22, 1, 0, tcp_flags::SYN, 65535, &[]);
    let tiny_first = refragment_ipv4(whole.clone(), 28, true, 0);
    let parsed_first = parse_ip_packet(&tiny_first).unwrap();
    assert_eq!(parsed_first.transport, TransportMeta::Other);
    assert_eq!(
        engine.evaluate_egress(&parsed_first, tiny_first, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );

    // IPv4 non-first fragment (fragment offset != 0, protocol TCP) -> Denied.
    let mut second = whole[..20].to_vec();
    second.extend_from_slice(&whole[28..40]);
    let non_first = refragment_ipv4(second, 32, false, 8);
    let parsed_second = parse_ip_packet(&non_first).unwrap();
    assert!(parsed_second.is_non_first_fragment);
    assert_eq!(parsed_second.transport, TransportMeta::Other);
    assert_eq!(
        engine.evaluate_egress(&parsed_second, non_first, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );

    // IPv6 packet with an 8-byte Hop-by-Hop header before TCP -> Denied.
    let mut hop = crate::address::build_ipv6_tcp_packet(
        src6,
        dst6,
        40_001,
        22,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let payload_len = u16::from_be_bytes([hop[4], hop[5]]) + 8;
    hop[4..6].copy_from_slice(&payload_len.to_be_bytes());
    hop[6] = 0; // Hop-by-Hop Options
    hop.splice(40..40, [IPPROTO_TCP, 0, 1, 4, 0, 0, 0, 0]);
    let parsed_hop = parse_ip_packet(&hop).unwrap();
    assert!(parsed_hop.is_v6);
    assert_eq!(parsed_hop.transport, TransportMeta::Other);
    assert_eq!(
        engine.evaluate_egress(&parsed_hop, hop, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );

    // Unfragmented TCP SYN to port 23 -> Allowed.
    let tcp_23 = build_ipv4_tcp_packet(src4, dst4, 40_002, 23, 1, 0, tcp_flags::SYN, 65535, &[]);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&tcp_23).unwrap(), tcp_23, 0),
        EgressDecision::Allow(_)
    ));
    let tcp6_23 = crate::address::build_ipv6_tcp_packet(
        src6,
        dst6,
        40_002,
        23,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&tcp6_23).unwrap(), tcp6_23, 0),
        EgressDecision::Allow(_)
    ));

    // Unfragmented UDP to port 22 -> Allowed (rule is tcp-only).
    let udp_22 = crate::address::build_ipv4_udp_packet(src4, dst4, 40_003, 22, b"hi");
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&udp_22).unwrap(), udp_22, 0),
        EgressDecision::Allow(_)
    ));
    let udp6_22 = crate::address::build_ipv6_udp_packet(src6, dst6, 40_003, 22, b"hi");
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&udp6_22).unwrap(), udp6_22, 0),
        EgressDecision::Allow(_)
    ));

    // ICMP echo -> Allowed.
    let icmp = build_ipv4_icmp_echo(src4, dst4, 22);
    assert!(matches!(
        engine.evaluate_egress(&parse_ip_packet(&icmp).unwrap(), icmp, 0),
        EgressDecision::Allow(_)
    ));
}

#[test]
fn proto_scoped_rules_fail_closed_behind_ipv6_extension_headers() {
    let net = IpCidr::v6("2001:db8::".parse().unwrap(), 32);
    let src: Ipv6Addr = "2001:db8:1::1".parse().unwrap();
    let dst: Ipv6Addr = "2001:db8::7".parse().unwrap();
    let hop_by_hop_tcp = || {
        let mut pkt = crate::address::build_ipv6_tcp_packet(
            src,
            dst,
            40_001,
            443,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        let payload_len = u16::from_be_bytes([pkt[4], pkt[5]]) + 8;
        pkt[4..6].copy_from_slice(&payload_len.to_be_bytes());
        pkt[6] = 0;
        pkt.splice(40..40, [IPPROTO_TCP, 0, 1, 4, 0, 0, 0, 0]);
        pkt
    };

    let mut deny_tcp = SandboxPolicyEngine::new(EgressPolicy {
        default_action: RuleAction::Allow,
        cidr_rules: vec![CidrRule::deny(net).with_proto(CidrProto::Tcp)],
        ..EgressPolicy::deny_all()
    });
    let pkt = hop_by_hop_tcp();
    assert_eq!(
        deny_tcp.evaluate_egress(&parse_ip_packet(&pkt).unwrap(), pkt, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );
    let udp = crate::address::build_ipv6_udp_packet(src, dst, 40_002, 443, b"hi");
    assert!(matches!(
        deny_tcp.evaluate_egress(&parse_ip_packet(&udp).unwrap(), udp, 0),
        EgressDecision::Allow(_)
    ));

    let mut allow_tcp = SandboxPolicyEngine::new(EgressPolicy {
        cidr_rules: vec![CidrRule::allow(net).with_proto(CidrProto::Tcp)],
        ..EgressPolicy::deny_all()
    });
    let pkt = hop_by_hop_tcp();
    assert_eq!(
        allow_tcp.evaluate_egress(&parse_ip_packet(&pkt).unwrap(), pkt, 0),
        EgressDecision::Deny(PolicyDropReason::CidrDenied)
    );
}

#[test]
fn digest_distinguishes_cidr_rule_fields() {
    let cidr_a = IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24);
    let cidr_b = IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 25);
    let base_rule = CidrRule::allow(cidr_a)
        .with_proto(CidrProto::Tcp)
        .with_ports(PortRange { lo: 443, hi: 443 });

    let with_rule = |rule: CidrRule| {
        let mut p = EgressPolicy::deny_all();
        p.cidr_rules.push(rule);
        p
    };

    let base = with_rule(base_rule);
    assert_eq!(base.digest(), with_rule(base_rule).digest());

    let all_ports = with_rule(base_rule.with_ports(PortRange::ALL));
    assert_eq!(
        all_ports.digest(),
        with_rule(base_rule.with_ports(PortRange::ALL)).digest()
    );

    // Differing only in port range
    let diff_port = with_rule(base_rule.with_ports(PortRange { lo: 80, hi: 80 }));
    let diff_port_hi = with_rule(base_rule.with_ports(PortRange { lo: 443, hi: 444 }));
    assert_ne!(base.digest(), all_ports.digest());
    assert_ne!(base.digest(), diff_port.digest());
    assert_ne!(base.digest(), diff_port_hi.digest());

    // Differing only in protocol
    let diff_proto = with_rule(base_rule.with_proto(CidrProto::Udp));
    assert_ne!(base.digest(), diff_proto.digest());

    // Differing only in action
    let diff_action = with_rule(
        CidrRule::deny(cidr_a)
            .with_proto(CidrProto::Tcp)
            .with_ports(PortRange { lo: 443, hi: 443 }),
    );
    assert_ne!(base.digest(), diff_action.digest());

    // Differing only in CIDR
    let diff_cidr = with_rule(
        CidrRule::allow(cidr_b)
            .with_proto(CidrProto::Tcp)
            .with_ports(PortRange { lo: 443, hi: 443 }),
    );
    assert_ne!(base.digest(), diff_cidr.digest());
}
