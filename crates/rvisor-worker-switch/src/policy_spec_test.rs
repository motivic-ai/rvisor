use super::*;
use crate::policy::DomainPattern;

fn sample_spec() -> NetPolicySpec {
    NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: true,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
            CidrRule::deny(IpCidr::v4(Ipv4Addr::new(198, 51, 100, 7), 32))
                .with_proto(CidrProto::Udp)
                .with_ports(PortRange { lo: 53, hi: 53 }),
            CidrRule::allow(IpCidr::v6("2001:db8::".parse().unwrap(), 32))
                .with_proto(CidrProto::Icmp),
            CidrRule::deny(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0))
                .with_proto(CidrProto::Any)
                .with_ports(PortRange { lo: 8000, hi: 8080 }),
        ],
        domain_rules: vec![
            (RuleAction::Allow, "api.example.com".to_owned()),
            (RuleAction::Deny, "*.bad-1.example.com".to_owned()),
        ],
    }
}

#[test]
fn round_trip_canonical_bytes_and_wire_layout() {
    let spec = sample_spec();
    let bytes = spec.encode().unwrap();
    let decoded = NetPolicySpec::decode(&bytes).unwrap();
    assert_eq!(decoded, spec);
    assert_eq!(decoded.encode().unwrap(), bytes);

    // Verify exact header bytes: magic, LE version=1, default_action=1 (deny), flags=1,
    // cidr_count=4, domain_count=2.
    assert_eq!(&bytes[0..4], b"RVNP");
    assert_eq!(&bytes[4..6], &1u16.to_le_bytes());
    assert_eq!(bytes[6], 1);
    assert_eq!(bytes[7], 1);
    assert_eq!(&bytes[8..10], &4u16.to_le_bytes());
    assert_eq!(&bytes[10..12], &2u16.to_le_bytes());

    // First CIDR rule: v4 203.0.113.0/24 tcp allow 443..=443
    assert_eq!(bytes[12], 4);
    assert_eq!(&bytes[13..17], &[203, 0, 113, 0]);
    assert_eq!(bytes[17], 24);
    assert_eq!(bytes[18], 1); // tcp
    assert_eq!(bytes[19], 0); // allow
    assert_eq!(&bytes[20..22], &443u16.to_le_bytes());
    assert_eq!(&bytes[22..24], &443u16.to_le_bytes());

    // Also round-trip default_action=Allow and flags=0 with empty rules.
    let minimal = NetPolicySpec {
        default_action: RuleAction::Allow,
        allow_http_host_on_port_80: false,
        cidr_rules: Vec::new(),
        domain_rules: Vec::new(),
    };
    let min_bytes = minimal.encode().unwrap();
    assert_eq!(min_bytes, [b'R', b'V', b'N', b'P', 1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(NetPolicySpec::decode(&min_bytes).unwrap(), minimal);
}

#[test]
fn reject_short_input_magic_version_flags_and_trailing_bytes() {
    let valid = sample_spec().encode().unwrap();

    assert_eq!(
        NetPolicySpec::decode(&[]),
        Err(NetPolicySpecError::TooShort)
    );
    assert_eq!(
        NetPolicySpec::decode(&valid[..11]),
        Err(NetPolicySpecError::TooShort)
    );
    assert_eq!(
        NetPolicySpec::decode(&valid[..valid.len() - 1]),
        Err(NetPolicySpecError::TooShort)
    );

    let mut bad_magic = valid.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        NetPolicySpec::decode(&bad_magic),
        Err(NetPolicySpecError::InvalidMagic)
    );

    let mut bad_ver = valid.clone();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(
        NetPolicySpec::decode(&bad_ver),
        Err(NetPolicySpecError::UnsupportedVersion(2))
    );
    bad_ver[4..6].copy_from_slice(&0u16.to_le_bytes());
    assert_eq!(
        NetPolicySpec::decode(&bad_ver),
        Err(NetPolicySpecError::UnsupportedVersion(0))
    );

    let mut bad_flags = valid.clone();
    bad_flags[7] = 0x02;
    assert_eq!(
        NetPolicySpec::decode(&bad_flags),
        Err(NetPolicySpecError::ReservedFlagsSet(0x02))
    );
    bad_flags[7] = 0x81;
    assert_eq!(
        NetPolicySpec::decode(&bad_flags),
        Err(NetPolicySpecError::ReservedFlagsSet(0x81))
    );

    let mut trailing = valid.clone();
    trailing.push(0);
    assert_eq!(
        NetPolicySpec::decode(&trailing),
        Err(NetPolicySpecError::TrailingBytes(1))
    );
}

#[test]
fn reject_unknown_enum_bytes() {
    let base = NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![CidrRule::allow(IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8))],
        domain_rules: vec![(RuleAction::Deny, "example.com".to_owned())],
    }
    .encode()
    .unwrap();

    let mut bad_default = base.clone();
    bad_default[6] = 2;
    assert_eq!(
        NetPolicySpec::decode(&bad_default),
        Err(NetPolicySpecError::InvalidAction(2))
    );

    let mut bad_family = base.clone();
    bad_family[12] = 5;
    assert_eq!(
        NetPolicySpec::decode(&bad_family),
        Err(NetPolicySpecError::InvalidAddressFamily(5))
    );

    let mut bad_proto = base.clone();
    bad_proto[18] = 4;
    assert_eq!(
        NetPolicySpec::decode(&bad_proto),
        Err(NetPolicySpecError::InvalidProto(4))
    );

    let mut bad_cidr_action = base.clone();
    bad_cidr_action[19] = 9;
    assert_eq!(
        NetPolicySpec::decode(&bad_cidr_action),
        Err(NetPolicySpecError::InvalidAction(9))
    );

    // Domain rule starts at 12 + 12 = 24.
    let mut bad_dom_action = base.clone();
    bad_dom_action[24] = 3;
    assert_eq!(
        NetPolicySpec::decode(&bad_dom_action),
        Err(NetPolicySpecError::InvalidAction(3))
    );
}

#[test]
fn reject_counts_and_total_length_over_bound() {
    let rule = CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24));
    let too_many_cidrs = NetPolicySpec {
        cidr_rules: vec![rule; MAX_NET_POLICY_CIDR_RULES + 1],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        too_many_cidrs.encode(),
        Err(NetPolicySpecError::TooManyCidrRules {
            count: MAX_NET_POLICY_CIDR_RULES + 1,
            max: MAX_NET_POLICY_CIDR_RULES,
        })
    );

    let mut wire_cidrs = NetPolicySpec::default().encode().unwrap();
    wire_cidrs[8..10].copy_from_slice(&((MAX_NET_POLICY_CIDR_RULES + 1) as u16).to_le_bytes());
    assert_eq!(
        NetPolicySpec::decode(&wire_cidrs),
        Err(NetPolicySpecError::TooManyCidrRules {
            count: MAX_NET_POLICY_CIDR_RULES + 1,
            max: MAX_NET_POLICY_CIDR_RULES,
        })
    );

    let too_many_domains = NetPolicySpec {
        domain_rules: vec![
            (RuleAction::Allow, "a.example.com".to_owned());
            MAX_NET_POLICY_DOMAIN_RULES + 1
        ],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        too_many_domains.encode(),
        Err(NetPolicySpecError::TooManyDomainRules {
            count: MAX_NET_POLICY_DOMAIN_RULES + 1,
            max: MAX_NET_POLICY_DOMAIN_RULES,
        })
    );

    let mut wire_domains = NetPolicySpec::default().encode().unwrap();
    wire_domains[10..12].copy_from_slice(&((MAX_NET_POLICY_DOMAIN_RULES + 1) as u16).to_le_bytes());
    assert_eq!(
        NetPolicySpec::decode(&wire_domains),
        Err(NetPolicySpecError::TooManyDomainRules {
            count: MAX_NET_POLICY_DOMAIN_RULES + 1,
            max: MAX_NET_POLICY_DOMAIN_RULES,
        })
    );

    // Total length over MAX_NET_POLICY_SPEC_BYTES (8192) despite valid rule counts:
    // 40 rules * (2 + 220) = 8800 bytes + 12 header = 8812 bytes.
    let long_dom = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(28));
    assert_eq!(long_dom.len(), 220);
    let over_size = NetPolicySpec {
        domain_rules: vec![(RuleAction::Allow, long_dom); 40],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        over_size.encode(),
        Err(NetPolicySpecError::TooLong {
            len: 12 + 40 * 222,
            max: MAX_NET_POLICY_SPEC_BYTES,
        })
    );

    let raw_over = vec![0u8; MAX_NET_POLICY_SPEC_BYTES + 1];
    assert_eq!(
        NetPolicySpec::decode(&raw_over),
        Err(NetPolicySpecError::TooLong {
            len: MAX_NET_POLICY_SPEC_BYTES + 1,
            max: MAX_NET_POLICY_SPEC_BYTES,
        })
    );

    // Exactly MAX_NET_POLICY_SPEC_BYTES is accepted!
    // Header (12) + 32 domain rules of 253 bytes (32 * 255 = 8160) + 1 domain rule of 18 bytes (20) = 8192.
    let max_dom = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(61));
    assert_eq!(max_dom.len(), MAX_NET_POLICY_DOMAIN_LEN);
    let mut exact_rules = vec![(RuleAction::Allow, max_dom); 32];
    exact_rules.push((RuleAction::Allow, "b".repeat(18)));
    let exact = NetPolicySpec {
        domain_rules: exact_rules,
        ..NetPolicySpec::default()
    };
    let encoded = exact.encode().unwrap();
    assert_eq!(encoded.len(), MAX_NET_POLICY_SPEC_BYTES);
    assert_eq!(NetPolicySpec::decode(&encoded).unwrap(), exact);
}

#[test]
fn reject_invalid_cidr_prefix_non_canonical_and_ports() {
    // IPv4 prefix > 32
    let bad_v4_prefix = NetPolicySpec {
        cidr_rules: vec![CidrRule::allow(IpCidr::v4(Ipv4Addr::UNSPECIFIED, 33))],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        bad_v4_prefix.encode(),
        Err(NetPolicySpecError::InvalidPrefixLen {
            prefix_len: 33,
            max: 32,
        })
    );

    // IPv6 prefix > 128
    let bad_v6_prefix = NetPolicySpec {
        cidr_rules: vec![CidrRule::allow(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 129))],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        bad_v6_prefix.encode(),
        Err(NetPolicySpecError::InvalidPrefixLen {
            prefix_len: 129,
            max: 128,
        })
    );

    // Non-canonical IPv4 and IPv6 CIDRs (both /0 and mid-prefix)
    for cidr in [
        IpCidr::v4(Ipv4Addr::new(0, 0, 0, 1), 0),
        IpCidr::v4(Ipv4Addr::new(203, 0, 113, 1), 24),
        IpCidr::v6("::1".parse().unwrap(), 0),
        IpCidr::v6("2001:db8::1".parse().unwrap(), 64),
    ] {
        let spec = NetPolicySpec {
            cidr_rules: vec![CidrRule::allow(cidr)],
            ..NetPolicySpec::default()
        };
        assert_eq!(spec.encode(), Err(NetPolicySpecError::NonCanonicalCidr));
    }

    // Decode checks the exact same CIDR rejections on raw wire bytes.
    let base_v4 = NetPolicySpec {
        cidr_rules: vec![CidrRule::allow(IpCidr::v4(
            Ipv4Addr::new(203, 0, 113, 0),
            24,
        ))],
        ..NetPolicySpec::default()
    }
    .encode()
    .unwrap();

    let mut wire_bad_prefix = base_v4.clone();
    wire_bad_prefix[17] = 33;
    assert_eq!(
        NetPolicySpec::decode(&wire_bad_prefix),
        Err(NetPolicySpecError::InvalidPrefixLen {
            prefix_len: 33,
            max: 32,
        })
    );

    let mut wire_non_canon = base_v4.clone();
    wire_non_canon[16] = 1; // 203.0.113.1/24
    assert_eq!(
        NetPolicySpec::decode(&wire_non_canon),
        Err(NetPolicySpecError::NonCanonicalCidr)
    );

    // port_lo > port_hi
    let bad_ports = NetPolicySpec {
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 444, hi: 443 }),
        ],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        bad_ports.encode(),
        Err(NetPolicySpecError::InvalidPortRange { lo: 444, hi: 443 })
    );
    let mut wire_bad_ports = base_v4.clone();
    wire_bad_ports[20..22].copy_from_slice(&444u16.to_le_bytes());
    wire_bad_ports[22..24].copy_from_slice(&443u16.to_le_bytes());
    assert_eq!(
        NetPolicySpec::decode(&wire_bad_ports),
        Err(NetPolicySpecError::InvalidPortRange { lo: 444, hi: 443 })
    );

    // Non-ALL ports with ICMP
    let bad_icmp = NetPolicySpec {
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Icmp)
                .with_ports(PortRange { lo: 80, hi: 80 }),
        ],
        ..NetPolicySpec::default()
    };
    assert_eq!(
        bad_icmp.encode(),
        Err(NetPolicySpecError::PortsNotAllowedForIcmp)
    );
    let mut wire_bad_icmp = base_v4;
    wire_bad_icmp[18] = 3; // icmp
    wire_bad_icmp[20..22].copy_from_slice(&80u16.to_le_bytes());
    wire_bad_icmp[22..24].copy_from_slice(&80u16.to_le_bytes());
    assert_eq!(
        NetPolicySpec::decode(&wire_bad_icmp),
        Err(NetPolicySpecError::PortsNotAllowedForIcmp)
    );
}

#[test]
fn reject_invalid_domain_patterns_on_encode_and_decode() {
    let check_both = |pattern: &str, expected: NetPolicySpecError| {
        let spec = NetPolicySpec {
            domain_rules: vec![(RuleAction::Allow, pattern.to_owned())],
            ..NetPolicySpec::default()
        };
        assert_eq!(spec.encode(), Err(expected), "encode `{pattern}`");

        let raw = pattern.as_bytes();
        if let Ok(len_u8) = u8::try_from(raw.len()) {
            let mut wire = NetPolicySpec::default().encode().unwrap();
            wire[10..12].copy_from_slice(&1u16.to_le_bytes());
            wire.push(0); // Allow
            wire.push(len_u8);
            wire.extend_from_slice(raw);
            assert_eq!(
                NetPolicySpec::decode(&wire),
                Err(expected),
                "decode `{pattern}`"
            );
        }
    };

    check_both("", NetPolicySpecError::EmptyDomainPattern);
    check_both(
        &"a".repeat(254),
        NetPolicySpecError::DomainPatternTooLong {
            len: 254,
            max: MAX_NET_POLICY_DOMAIN_LEN,
        },
    );
    check_both("éxample.com", NetPolicySpecError::NonAsciiDomainPattern);
    check_both(
        "Api.example.com",
        NetPolicySpecError::UppercaseDomainPattern,
    );
    check_both("*.Example.com", NetPolicySpecError::UppercaseDomainPattern);

    let label_64 = "a".repeat(64);
    let label_64_sub = format!("{label_64}.example.com");
    for invalid in [
        ".example.com",
        "example.com.",
        "api..example.com",
        "*.",
        "*..example.com",
        "*",
        "*.*.example.com",
        "a.*.example.com",
        "foo*.example.com",
        "a_b.example.com",
        "a/b.example.com",
        "a b.example.com",
        "example.com:443",
        "-example.com",
        "example-.com",
        "api.-bad.example.com",
        "api.bad-.example.com",
        "*.-example.com",
        "*.example-.com",
        "-.example.com",
        label_64.as_str(),
        label_64_sub.as_str(),
    ] {
        check_both(invalid, NetPolicySpecError::InvalidDomainPattern);
    }
}

#[test]
fn reject_domain_rules_with_default_allow() {
    // The engine denies every destination no domain rule allows, so a default of
    // allow next to domain rules would be silently ignored.
    let mut spec = NetPolicySpec {
        default_action: RuleAction::Deny,
        domain_rules: vec![(RuleAction::Deny, "tracker.example.com".to_owned())],
        ..NetPolicySpec::default()
    };
    let mut bytes = spec.encode().unwrap();
    spec.default_action = RuleAction::Allow;
    assert_eq!(
        spec.encode(),
        Err(NetPolicySpecError::DomainRulesRequireDefaultDeny)
    );
    bytes[6] = 0;
    assert_eq!(
        NetPolicySpec::decode(&bytes),
        Err(NetPolicySpecError::DomainRulesRequireDefaultDeny)
    );
}

#[test]
fn compile_enforces_metadata_guard_and_empty_peer_networks() {
    let spec = NetPolicySpec {
        default_action: RuleAction::Deny,
        allow_http_host_on_port_80: false,
        cidr_rules: vec![
            CidrRule::allow(IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0)),
            CidrRule::deny(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 7), 32))
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        ],
        domain_rules: vec![
            (RuleAction::Allow, "api.example.com".to_owned()),
            (RuleAction::Deny, "*.corp.internal".to_owned()),
        ],
    };

    let bytes = spec.encode().unwrap();
    let compiled = decode_and_compile(&bytes).unwrap();
    assert_eq!(compiled, spec.compile());
    assert_eq!(compiled.default_action, RuleAction::Deny);
    assert!(!compiled.allow_http_host_on_port_80);
    assert!(compiled.block_metadata_and_local);
    assert_eq!(compiled.cidr_rules, spec.cidr_rules);
    assert_eq!(
        compiled.domain_rules,
        vec![
            DomainRule {
                pattern: DomainPattern::Exact("api.example.com".to_owned()),
                action: RuleAction::Allow,
            },
            DomainRule {
                pattern: DomainPattern::Wildcard("corp.internal".to_owned()),
                action: RuleAction::Deny,
            },
        ]
    );
}
