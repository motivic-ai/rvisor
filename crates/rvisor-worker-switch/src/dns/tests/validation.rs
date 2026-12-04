use std::net::{IpAddr, Ipv4Addr};

use rvisor_protocol::JobId;

use crate::address::AddressConfig;
use crate::location::{MeshNames, MeshSet};
use crate::policy::EgressPolicy;

use super::super::proxy::is_valid_query_name;
use super::super::wire::*;
use super::*;

#[test]
fn dotted_wire_label_refused_in_queries_and_upstream_responses() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::allow_domains(["*.example.com"]);

    let mesh_backend = MESH_ID_BIT | 0x401;
    let asker_meshes = MeshSet::new(&[mesh_backend]).unwrap();
    let asker_names = MeshNames::validate_for(asker_meshes, &[Some("backend".into())]).unwrap();
    let sb_db = JobId::new(1, 60);
    inner_aliases.set_alias(1, 4, mesh_backend, "db", sb_db);
    upstream.add_a("api.example.com", Ipv4Addr::new(93, 184, 216, 34), 120);

    let resolve = |id| (id == sb_db).then_some((1, 4, 20, MeshSet::new(&[mesh_backend]).unwrap()));

    // 1. Four-label wire name `[db.backend][mesh][rvisor][internal]` gets FORMERR and
    // reaches neither the alias directory nor the upstream resolver.
    let q_internal_dot = build_raw_dns_query_labels(
        100,
        &[b"db.backend".as_slice(), b"mesh", b"rvisor", b"internal"],
        DNS_TYPE_AAAA,
    );
    assert!(matches!(
        DnsMessage::parse(&q_internal_dot),
        Err(DnsError::MalformedMessage(_))
    ));
    let out_internal = proxy.handle_query(
        &q_internal_dot,
        1,
        4,
        10,
        asker_meshes,
        &asker_names,
        &policy,
        1000,
        resolve,
    );
    let resp_internal = DnsMessage::parse(&out_internal.response_wire).unwrap();
    assert_eq!(resp_internal.rcode(), RCODE_FORMERR);
    assert!(!out_internal.ambiguous_alias);
    assert!(out_internal.learned_allowances.is_empty());
    assert_eq!(aliases.calls(), 0);
    assert!(upstream.observed_queries().is_empty());
    assert!(upstream.observed_edns_sizes().is_empty());

    // 2. External wire name with an embedded `.` in a label likewise gets FORMERR and
    // reaches neither the alias directory nor the upstream resolver.
    let q_ext_dot =
        build_raw_dns_query_labels(101, &[b"api.example".as_slice(), b"com"], DNS_TYPE_A);
    assert!(matches!(
        DnsMessage::parse(&q_ext_dot),
        Err(DnsError::MalformedMessage(_))
    ));
    let out_ext = proxy.handle_query(
        &q_ext_dot,
        1,
        4,
        10,
        asker_meshes,
        &asker_names,
        &policy,
        1000,
        resolve,
    );
    let resp_ext = DnsMessage::parse(&out_ext.response_wire).unwrap();
    assert_eq!(resp_ext.rcode(), RCODE_FORMERR);
    assert!(!out_ext.ambiguous_alias);
    assert!(out_ext.learned_allowances.is_empty());
    assert_eq!(aliases.calls(), 0);
    assert!(upstream.observed_queries().is_empty());
    assert!(upstream.observed_edns_sizes().is_empty());

    // 3. Upstream response whose answer owner name contains a dotted wire label must not
    // panic and takes the existing malformed-upstream-response path (SERVFAIL, no allowances).
    let bad_owner_wire = build_raw_dns_response_single_answer(
        102,
        &[b"api", b"example", b"com"],
        DNS_TYPE_A,
        &[b"api.example", b"com"],
        DNS_TYPE_A,
        &Ipv4Addr::new(93, 184, 216, 34).octets(),
    );
    assert!(matches!(
        DnsMessage::parse(&bad_owner_wire),
        Err(DnsError::MalformedMessage(_))
    ));
    let bad_owner_upstream = RawResponseUpstream {
        response: bad_owner_wire,
    };
    let proxy_bad_owner = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &bad_owner_upstream,
    };
    let q_valid = build_dns_query(102, "api.example.com", DNS_TYPE_A);
    let out_bad_owner = proxy_bad_owner.handle_query(
        &q_valid,
        1,
        4,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_bad_owner = DnsMessage::parse(&out_bad_owner.response_wire).unwrap();
    assert_eq!(resp_bad_owner.id, 102);
    assert_eq!(resp_bad_owner.rcode(), RCODE_SERVFAIL);
    assert!(resp_bad_owner.answers.is_empty());
    assert!(out_bad_owner.learned_allowances.is_empty());
    assert!(!out_bad_owner.ambiguous_alias);

    // 4. Upstream response whose CNAME target contains a dotted wire label likewise takes
    // the malformed-upstream-response path (SERVFAIL, no panic, no allowances).
    let mut bad_cname_rdata = Vec::new();
    encode_raw_labels(&mut bad_cname_rdata, &[b"cdn.example", b"com"]);
    let bad_cname_wire = build_raw_dns_response_single_answer(
        103,
        &[b"api", b"example", b"com"],
        DNS_TYPE_A,
        &[b"api", b"example", b"com"],
        DNS_TYPE_CNAME,
        &bad_cname_rdata,
    );
    assert!(matches!(
        DnsMessage::parse(&bad_cname_wire),
        Err(DnsError::MalformedMessage(_))
    ));
    let bad_cname_upstream = RawResponseUpstream {
        response: bad_cname_wire,
    };
    let proxy_bad_cname = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &bad_cname_upstream,
    };
    let q_valid_cname = build_dns_query(103, "api.example.com", DNS_TYPE_A);
    let out_bad_cname = proxy_bad_cname.handle_query(
        &q_valid_cname,
        1,
        4,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_bad_cname = DnsMessage::parse(&out_bad_cname.response_wire).unwrap();
    assert_eq!(resp_bad_cname.id, 103);
    assert_eq!(resp_bad_cname.rcode(), RCODE_SERVFAIL);
    assert!(resp_bad_cname.answers.is_empty());
    assert!(out_bad_cname.learned_allowances.is_empty());
    assert!(!out_bad_cname.ambiguous_alias);
}

#[test]
fn whitespace_and_empty_labels_cannot_bypass_domain_policy() {
    use crate::policy::DomainRule;

    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    let evil_ip = Ipv4Addr::new(198, 51, 100, 66);
    let good_ip = Ipv4Addr::new(198, 51, 100, 10);
    upstream.add_a("evil.example.com", evil_ip, 60);
    upstream.add_a("good.example.com", good_ip, 60);
    let sb_api = JobId::new(1, 77);
    inner_aliases.set_alias(1, 0, 10, "api", sb_api);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy {
        domain_rules: vec![
            DomainRule::deny("evil.example.com"),
            DomainRule::allow("*.example.com"),
        ],
        ..EgressPolicy::deny_all()
    };
    let resolve = |id| (id == sb_api).then_some((1, 0, 10, MeshSet::EMPTY));

    // Whitespace-only, control-char, and dotted wire labels are refused with FORMERR;
    // upstream is never asked and nothing is learned.
    let formerr_cases: &[(&str, &[&[u8]])] = &[
        ("leading_space", &[b" ", b"evil", b"example", b"com"]),
        ("leading_tab", &[b"\t", b"evil", b"example", b"com"]),
        ("trailing_space", &[b"evil", b"example", b"com", b" "]),
        (
            "leading_nbsp",
            &["\u{00a0}".as_bytes(), b"evil", b"example", b"com"],
        ),
        (
            "trailing_nbsp",
            &[b"evil", b"example", b"com", "\u{00a0}".as_bytes()],
        ),
        ("middle_space", &[b"evil", b" ", b"example", b"com"]),
        (
            "trailing_space_on_allowed",
            &[b"good", b"example", b"com", b" "],
        ),
        ("nul_in_label", &[b"evil\0", b"example", b"com"]),
        ("dot_in_label", &[b"evil.", b"example", b"com"]),
        // Internal names go through the same refusal before resolve_internal.
        (
            "internal_leading_space",
            &[b" ", b"api", b"rvisor", b"internal"],
        ),
        (
            "internal_trailing_space",
            &[b"api", b"rvisor", b"internal", b" "],
        ),
    ];

    for (i, &(label, raw_labels)) in formerr_cases.iter().enumerate() {
        let txid = 100 + i as u16;
        let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_A);
        let out = proxy.handle_query(
            &q,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(
            resp.rcode(),
            RCODE_FORMERR,
            "{label} must be refused with FORMERR"
        );
        assert!(resp.answers.is_empty(), "{label} must return no answers");
        assert!(
            out.learned_allowances.is_empty(),
            "{label} must learn nothing"
        );
        assert!(!out.ambiguous_alias);
    }

    // RFC 1035 wire format cannot encode an empty label in the middle because 0x00 terminates
    // the name; inserting a 0x00 byte between `evil` and `example.com` terminates at `evil`,
    // which is still refused (RCODE_REFUSED), asks upstream nothing, and learns nothing.
    let q_middle_zero =
        build_raw_dns_query_labels(199, &[b"evil", b"", b"example", b"com"], DNS_TYPE_A);
    let out_middle_zero = proxy.handle_query(
        &q_middle_zero,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    let resp_middle_zero = DnsMessage::parse(&out_middle_zero.response_wire).unwrap();
    assert_eq!(resp_middle_zero.rcode(), RCODE_REFUSED);
    assert!(out_middle_zero.learned_allowances.is_empty());

    assert_eq!(
        aliases.calls(),
        0,
        "refused internal queries must not consult the alias directory"
    );
    assert!(
        upstream.observed_queries().is_empty(),
        "refused queries must never reach upstream"
    );
    assert!(upstream.observed_query_wires().is_empty());

    // Allowed `[good][example][com]` is forwarded and upstream sees those exact three labels.
    let q_good = build_raw_dns_query_labels(200, &[b"good", b"example", b"com"], DNS_TYPE_A);
    let out_good = proxy.handle_query(
        &q_good,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    let resp_good = DnsMessage::parse(&out_good.response_wire).unwrap();
    assert_eq!(resp_good.rcode(), RCODE_NOERROR);
    assert_eq!(resp_good.answers.len(), 1);
    assert_eq!(resp_good.answers[0].rdata, good_ip.octets());
    assert_eq!(out_good.learned_allowances.len(), 1);
    assert_eq!(out_good.learned_allowances[0].dst_ip, IpAddr::V4(good_ip));
    assert_eq!(out_good.learned_allowances[0].domain, "good.example.com");

    assert_eq!(
        upstream.observed_queries(),
        vec![("good.example.com".to_owned(), DNS_TYPE_A)]
    );
    let wires = upstream.observed_query_wires();
    assert_eq!(wires.len(), 1);
    let (wire_labels, after_name) = read_raw_wire_labels(&wires[0], 12);
    assert_eq!(
        wire_labels,
        vec![b"good".to_vec(), b"example".to_vec(), b"com".to_vec()]
    );
    assert_eq!(
        u16::from_be_bytes([wires[0][after_name], wires[0][after_name + 1]]),
        DNS_TYPE_A
    );
    assert_eq!(
        u16::from_be_bytes([wires[0][after_name + 2], wires[0][after_name + 3]]),
        DNS_CLASS_IN
    );
}

#[test]
fn question_count_must_be_exactly_one() {
    use crate::policy::DomainRule;

    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    upstream.add_a("good.example.com", Ipv4Addr::new(198, 51, 100, 10), 60);
    upstream.add_a("evil.example.com", Ipv4Addr::new(198, 51, 100, 66), 60);
    let sb_api = JobId::new(1, 88);
    inner_aliases.set_alias(1, 0, 10, "api", sb_api);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy {
        domain_rules: vec![
            DomainRule::deny("evil.example.com"),
            DomainRule::allow("*.example.com"),
        ],
        ..EgressPolicy::deny_all()
    };
    let resolve = |id| (id == sb_api).then_some((1, 0, 10, MeshSet::EMPTY));

    let cases: &[(&str, u16, Vec<DnsQuestion>)] = &[
        (
            "two_questions_allowed_then_denied",
            301,
            vec![
                DnsQuestion {
                    name: "good.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
                DnsQuestion {
                    name: "evil.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
            ],
        ),
        (
            "two_questions_denied_then_allowed",
            302,
            vec![
                DnsQuestion {
                    name: "evil.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
                DnsQuestion {
                    name: "good.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
            ],
        ),
        (
            "two_questions_internal_first",
            303,
            vec![
                DnsQuestion {
                    name: "api.rvisor.internal".into(),
                    qtype: DNS_TYPE_AAAA,
                    qclass: DNS_CLASS_IN,
                },
                DnsQuestion {
                    name: "evil.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
            ],
        ),
        ("zero_questions", 304, Vec::new()),
    ];

    for (label, txid, questions) in cases {
        let msg = DnsMessage {
            id: *txid,
            flags: 0x0100,
            questions: questions.clone(),
            answers: Vec::new(),
            authorities: Vec::new(),
            additional: Vec::new(),
        };
        let out = proxy.handle_query(
            &msg.encode(),
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, *txid, "{label}: txid mismatch");
        assert_eq!(resp.rcode(), RCODE_FORMERR, "{label}: expected FORMERR");
        assert!(resp.questions.is_empty(), "{label}: expected no questions");
        assert!(resp.answers.is_empty(), "{label}: expected no answers");
        assert!(
            out.learned_allowances.is_empty(),
            "{label}: expected no learned allowances"
        );
        assert!(!out.ambiguous_alias);
    }

    assert_eq!(aliases.calls(), 0);
    assert!(upstream.observed_queries().is_empty());
    assert!(upstream.observed_query_wires().is_empty());
}

#[test]
fn qr_and_non_query_opcodes_are_refused() {
    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    upstream.add_a("good.example.com", Ipv4Addr::new(198, 51, 100, 10), 60);
    let sb_api = JobId::new(1, 90);
    inner_aliases.set_alias(1, 0, 10, "api", sb_api);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let resolve = |id| (id == sb_api).then_some((1, 0, 10, MeshSet::EMPTY));

    // QR == 1 (external, internal, and QR == 1 combined with non-zero opcode) -> FORMERR,
    // echoing id and no question.
    for (label, txid, flags, name, qtype) in [
        (
            "qr1_external",
            700u16,
            0x8100u16,
            "good.example.com",
            DNS_TYPE_A,
        ),
        (
            "qr1_internal",
            701,
            0x8100,
            "api.rvisor.internal",
            DNS_TYPE_AAAA,
        ),
        (
            "qr1_with_notify_opcode",
            702,
            0x8000 | (4 << 11),
            "good.example.com",
            DNS_TYPE_A,
        ),
    ] {
        let wire = DnsMessage {
            id: txid,
            flags,
            questions: vec![DnsQuestion {
                name: name.into(),
                qtype,
                qclass: DNS_CLASS_IN,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additional: Vec::new(),
        }
        .encode();
        let out = proxy.handle_query(
            &wire,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, txid, "{label}: id mismatch");
        assert_eq!(resp.rcode(), RCODE_FORMERR, "{label}: expected FORMERR");
        assert!(
            resp.questions.is_empty(),
            "{label}: expected no echoed question"
        );
        assert!(resp.answers.is_empty(), "{label}: expected no answers");
        assert!(
            out.learned_allowances.is_empty(),
            "{label}: must learn nothing"
        );
        assert!(!out.ambiguous_alias);
    }

    // Opcodes 1 (IQUERY), 2 (STATUS), 4 (NOTIFY), 5 (UPDATE) with QR == 0 -> NOTIMP,
    // echoing id and no question, for both allowed external and internal names.
    for (idx, opcode) in [1u16, 2, 4, 5].into_iter().enumerate() {
        for (kind, name, qtype, id_off) in [
            ("external", "good.example.com", DNS_TYPE_A, 0u16),
            ("internal", "api.rvisor.internal", DNS_TYPE_AAAA, 100),
        ] {
            let txid = 710 + id_off + idx as u16;
            let wire = DnsMessage {
                id: txid,
                flags: (opcode << 11) | 0x0100,
                questions: vec![DnsQuestion {
                    name: name.into(),
                    qtype,
                    qclass: DNS_CLASS_IN,
                }],
                answers: Vec::new(),
                authorities: Vec::new(),
                additional: Vec::new(),
            }
            .encode();
            let out = proxy.handle_query(
                &wire,
                1,
                0,
                10,
                MeshSet::EMPTY,
                &MeshNames::EMPTY,
                &policy,
                1000,
                resolve,
            );
            let resp = DnsMessage::parse(&out.response_wire).unwrap();
            assert_eq!(resp.id, txid, "opcode {opcode} {kind}: id mismatch");
            assert_eq!(
                resp.rcode(),
                RCODE_NOTIMP,
                "opcode {opcode} {kind}: expected NOTIMP"
            );
            assert!(
                resp.questions.is_empty(),
                "opcode {opcode} {kind}: expected no echoed question"
            );
            assert!(
                resp.answers.is_empty(),
                "opcode {opcode} {kind}: expected no answers"
            );
            assert!(
                out.learned_allowances.is_empty(),
                "opcode {opcode} {kind}: must learn nothing"
            );
            assert!(!out.ambiguous_alias);
        }
    }

    assert_eq!(aliases.calls(), 0);
    assert!(upstream.observed_queries().is_empty());
    assert!(upstream.observed_query_wires().is_empty());
}

#[test]
fn non_in_query_classes_are_refused() {
    const DNS_CLASS_CH: u16 = 3;
    const DNS_CLASS_HS: u16 = 4;
    const DNS_CLASS_NONE: u16 = 254;
    const DNS_CLASS_ANY: u16 = 255;
    const DNS_TYPE_TXT: u16 = 16;

    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    upstream.add_a("good.example.com", Ipv4Addr::new(198, 51, 100, 10), 60);
    upstream.add_record(
        "version.bind",
        DNS_TYPE_TXT,
        DnsRecord {
            name: "version.bind".into(),
            rtype: DNS_TYPE_TXT,
            rclass: DNS_CLASS_CH,
            ttl: 60,
            rdata: b"\x059.9.9".to_vec(),
        },
    );
    let sb_api = JobId::new(1, 91);
    inner_aliases.set_alias(1, 0, 10, "api", sb_api);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let allow_all = EgressPolicy {
        default_action: crate::policy::RuleAction::Allow,
        ..EgressPolicy::deny_all()
    };
    let resolve = |id| (id == sb_api).then_some((1, 0, 10, MeshSet::EMPTY));

    let cases = [
        (
            "version_bind_ch_txt",
            800u16,
            "version.bind",
            DNS_TYPE_TXT,
            DNS_CLASS_CH,
        ),
        (
            "external_hs",
            801,
            "good.example.com",
            DNS_TYPE_A,
            DNS_CLASS_HS,
        ),
        (
            "external_any",
            802,
            "good.example.com",
            DNS_TYPE_A,
            DNS_CLASS_ANY,
        ),
        (
            "external_none",
            803,
            "good.example.com",
            DNS_TYPE_A,
            DNS_CLASS_NONE,
        ),
        (
            "internal_ch",
            804,
            "api.rvisor.internal",
            DNS_TYPE_AAAA,
            DNS_CLASS_CH,
        ),
        (
            "internal_hs",
            805,
            "api.rvisor.internal",
            DNS_TYPE_AAAA,
            DNS_CLASS_HS,
        ),
        (
            "internal_any",
            806,
            "api.rvisor.internal",
            DNS_TYPE_AAAA,
            DNS_CLASS_ANY,
        ),
        (
            "internal_none",
            807,
            "api.rvisor.internal",
            DNS_TYPE_AAAA,
            DNS_CLASS_NONE,
        ),
    ];

    for (label, txid, name, qtype, qclass) in cases {
        let expected_q = DnsQuestion {
            name: name.into(),
            qtype,
            qclass,
        };
        let wire = DnsMessage {
            id: txid,
            flags: 0x0100,
            questions: vec![expected_q.clone()],
            answers: Vec::new(),
            authorities: Vec::new(),
            additional: Vec::new(),
        }
        .encode();
        let out = proxy.handle_query(
            &wire,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &allow_all,
            1000,
            resolve,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, txid, "{label}: id mismatch");
        assert_eq!(resp.rcode(), RCODE_REFUSED, "{label}: expected REFUSED");
        assert_eq!(
            resp.questions,
            vec![expected_q],
            "{label}: question must be echoed"
        );
        assert!(resp.answers.is_empty(), "{label}: expected no answers");
        assert!(
            out.learned_allowances.is_empty(),
            "{label}: must learn nothing"
        );
        assert!(!out.ambiguous_alias);
    }

    // A name that is refused is refused first: nothing invalid is echoed back.
    let wire = DnsMessage {
        id: 808,
        flags: 0x0100,
        questions: vec![DnsQuestion {
            name: "caf\u{e9}.example.com".into(),
            qtype: DNS_TYPE_A,
            qclass: DNS_CLASS_CH,
        }],
        answers: Vec::new(),
        authorities: Vec::new(),
        additional: Vec::new(),
    }
    .encode();
    let out = proxy.handle_query(
        &wire,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &allow_all,
        1000,
        resolve,
    );
    let resp = DnsMessage::parse(&out.response_wire).unwrap();
    assert_eq!(resp.rcode(), RCODE_FORMERR);
    assert!(resp.questions.is_empty());

    assert_eq!(aliases.calls(), 0);
    assert!(upstream.observed_queries().is_empty());
    assert!(upstream.observed_query_wires().is_empty());
}

#[test]
fn non_ascii_labels_refused_while_punycode_service_and_wildcard_forwarded() {
    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    let ip_puny = Ipv4Addr::new(198, 51, 100, 31);
    let ip_dmarc = Ipv4Addr::new(198, 51, 100, 32);
    let ip_wild = Ipv4Addr::new(198, 51, 100, 33);
    upstream.add_a("xn--caf-dma.example.com", ip_puny, 60);
    upstream.add_a("_dmarc.example.com", ip_dmarc, 60);
    upstream.add_a("*.example.com", ip_wild, 60);
    upstream.add_a("café.example.com", Ipv4Addr::new(198, 51, 100, 34), 60);
    let sb_utf8 = JobId::new(1, 92);
    inner_aliases.set_alias(1, 0, 10, "café", sb_utf8);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let resolve = |id| (id == sb_utf8).then_some((1, 0, 10, MeshSet::EMPTY));

    // Valid UTF-8 non-ASCII / invisible / DEL labels -> refused by is_valid_query_name (FORMERR, echoing id).
    let valid_utf8_refused: &[(&str, u16, &[&[u8]])] = &[
        (
            "raw_utf8_cafe",
            850,
            &["café".as_bytes(), b"example", b"com"],
        ),
        (
            "zwsp_u200b",
            851,
            &["evil\u{200b}".as_bytes(), b"example", b"com"],
        ),
        ("ascii_del_0x7f", 852, &[b"evil\x7f", b"example", b"com"]),
        (
            "internal_raw_utf8",
            853,
            &["café".as_bytes(), b"rvisor", b"internal"],
        ),
    ];
    for &(label, txid, raw_labels) in valid_utf8_refused {
        let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_A);
        let out = proxy.handle_query(
            &q,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, txid, "{label}: id mismatch");
        assert_eq!(resp.rcode(), RCODE_FORMERR, "{label}: expected FORMERR");
        assert!(
            resp.questions.is_empty(),
            "{label}: expected no echoed question"
        );
        assert!(resp.answers.is_empty());
        assert!(out.learned_allowances.is_empty());
    }

    // Byte 0x80 is invalid UTF-8 -> refused at DnsMessage::parse / decode_dns_name (FORMERR, id=0).
    let q_invalid_utf8 =
        build_raw_dns_query_labels(854, &[b"evil\x80", b"example", b"com"], DNS_TYPE_A);
    assert!(matches!(
        DnsMessage::parse(&q_invalid_utf8),
        Err(DnsError::MalformedMessage(_))
    ));
    let out_invalid_utf8 = proxy.handle_query(
        &q_invalid_utf8,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    let resp_invalid_utf8 = DnsMessage::parse(&out_invalid_utf8.response_wire).unwrap();
    assert_eq!(resp_invalid_utf8.id, 0);
    assert_eq!(resp_invalid_utf8.rcode(), RCODE_FORMERR);
    assert!(resp_invalid_utf8.questions.is_empty());
    assert!(out_invalid_utf8.learned_allowances.is_empty());

    assert_eq!(aliases.calls(), 0);
    assert!(upstream.observed_queries().is_empty());
    assert!(upstream.observed_query_wires().is_empty());

    // Printable ASCII labels (punycode, underscore service, wildcard) stay forwarded lower-cased.
    struct AllowedCase<'a> {
        label: &'a str,
        txid: u16,
        raw_labels: &'a [&'a [u8]],
        expected_labels: &'a [&'a [u8]],
        expected_ip: Ipv4Addr,
    }
    let allowed_cases = [
        AllowedCase {
            label: "punycode",
            txid: 860,
            raw_labels: &[b"XN--CAF-DMA", b"Example", b"Com"],
            expected_labels: &[b"xn--caf-dma", b"example", b"com"],
            expected_ip: ip_puny,
        },
        AllowedCase {
            label: "service_underscore",
            txid: 861,
            raw_labels: &[b"_DMARC", b"Example", b"Com"],
            expected_labels: &[b"_dmarc", b"example", b"com"],
            expected_ip: ip_dmarc,
        },
        AllowedCase {
            label: "wildcard_label",
            txid: 862,
            raw_labels: &[b"*", b"Example", b"Com"],
            expected_labels: &[b"*", b"example", b"com"],
            expected_ip: ip_wild,
        },
    ];
    for (idx, case) in allowed_cases.iter().enumerate() {
        let q = build_raw_dns_query_labels(case.txid, case.raw_labels, DNS_TYPE_A);
        let out = proxy.handle_query(
            &q,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, case.txid, "{}: id mismatch", case.label);
        assert_eq!(
            resp.rcode(),
            RCODE_NOERROR,
            "{}: expected NOERROR",
            case.label
        );
        assert_eq!(resp.answers[0].rdata, case.expected_ip.octets());
        assert_eq!(out.learned_allowances.len(), 1);
        let wires = upstream.observed_query_wires();
        assert_eq!(wires.len(), idx + 1);
        let (wire_labels, _) = read_raw_wire_labels(&wires[idx], 12);
        let expected_vecs: Vec<Vec<u8>> = case.expected_labels.iter().map(|s| s.to_vec()).collect();
        assert_eq!(
            wire_labels, expected_vecs,
            "{}: forwarded wire labels mismatch",
            case.label
        );
    }
}

#[test]
fn wire_name_length_cap_enforced_for_queries_and_upstream_answers() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let allow_all = EgressPolicy {
        default_action: crate::policy::RuleAction::Allow,
        ..EgressPolicy::deny_all()
    };

    let l63_a = [b'a'; 63];
    let l63_b = [b'b'; 63];
    let l63_c = [b'c'; 63];
    let l61_d = [b'd'; 61];
    let l62_d = [b'd'; 62];
    let l63_d = [b'd'; 63];
    let l63_e = [b'e'; 63];

    // 1. Exactly 255 wire octets (64 + 64 + 64 + 62 + 1 = 255; decoded dotted = 253 bytes):
    //    forwarded with identical labels.
    let labels_255: &[&[u8]] = &[&l63_a, &l63_b, &l63_c, &l61_d];
    let q_255 = build_raw_dns_query_labels(900, labels_255, DNS_TYPE_A);
    let out_255 = proxy.handle_query(
        &q_255,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &allow_all,
        1000,
        |_| None,
    );
    let resp_255 = DnsMessage::parse(&out_255.response_wire).unwrap();
    assert_eq!(resp_255.id, 900);
    assert_eq!(resp_255.rcode(), RCODE_NXDOMAIN);
    let wires = upstream.observed_query_wires();
    assert_eq!(wires.len(), 1);
    let (wire_labels, after_name) = read_raw_wire_labels(&wires[0], 12);
    assert_eq!(after_name - 12, 255);
    assert_eq!(
        wire_labels,
        vec![
            l63_a.to_vec(),
            l63_b.to_vec(),
            l63_c.to_vec(),
            l61_d.to_vec()
        ]
    );

    // 2. 256 wire octets (64 + 64 + 64 + 63 + 1 = 256; decoded dotted = 254 bytes) and
    //    five-label 321-octet name (5 * 64 + 1 = 321): refused with FORMERR, nothing forwarded.
    let dotted_254 = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(62)
    );
    assert_eq!(dotted_254.len(), 254);
    assert!(!is_valid_query_name(&dotted_254, &dotted_254));

    for (label, txid, raw_labels) in [
        (
            "256_wire_octets",
            901u16,
            &[&l63_a[..], &l63_b, &l63_c, &l62_d][..],
        ),
        (
            "321_wire_octets_five_labels",
            902,
            &[&l63_a[..], &l63_b, &l63_c, &l63_d, &l63_e][..],
        ),
    ] {
        let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_A);
        assert!(
            matches!(DnsMessage::parse(&q), Err(DnsError::MalformedMessage(_))),
            "{label}: decode_dns_name must reject > 255 wire octets"
        );
        let out = proxy.handle_query(
            &q,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &allow_all,
            1000,
            |_| None,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.rcode(), RCODE_FORMERR, "{label}: expected FORMERR");
        assert!(resp.answers.is_empty());
        assert!(out.learned_allowances.is_empty());
    }
    assert_eq!(upstream.observed_query_wires().len(), 1);

    // 3. Upstream answer whose owner name exceeds 255 wire octets via compression pointers:
    //    fails DnsMessage::parse -> existing malformed-answer handling (SERVFAIL, nothing learned, no panic).
    let mut overlong_resp = Vec::with_capacity(512);
    overlong_resp.extend_from_slice(&903u16.to_be_bytes());
    overlong_resp.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
    overlong_resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    overlong_resp.extend_from_slice(&3u16.to_be_bytes()); // ANCOUNT=3
    overlong_resp.extend_from_slice(&0u16.to_be_bytes());
    overlong_resp.extend_from_slice(&0u16.to_be_bytes());
    // Question: good.example.com IN A
    encode_raw_labels(&mut overlong_resp, &[b"good", b"example", b"com"]);
    overlong_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    overlong_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    // Answer 1: valid A record for good.example.com (must NOT be learned once Answer 3 fails parse)
    encode_raw_labels(&mut overlong_resp, &[b"good", b"example", b"com"]);
    overlong_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    overlong_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    overlong_resp.extend_from_slice(&60u32.to_be_bytes());
    overlong_resp.extend_from_slice(&4u16.to_be_bytes());
    overlong_resp.extend_from_slice(&[198, 51, 100, 10]);
    // Answer 2: valid 193-wire-octet owner name (`[63]a[63]b[63]c[0]`) at `anchor_off`
    let anchor_off = overlong_resp.len();
    encode_raw_labels(&mut overlong_resp, &[&l63_a, &l63_b, &l63_c]);
    overlong_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    overlong_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    overlong_resp.extend_from_slice(&60u32.to_be_bytes());
    overlong_resp.extend_from_slice(&4u16.to_be_bytes());
    overlong_resp.extend_from_slice(&[198, 51, 100, 11]);
    // Answer 3: `[63]d` + compression pointer to `anchor_off` -> expands to 257 wire octets (> 255)
    overlong_resp.push(63);
    overlong_resp.extend_from_slice(&l63_d);
    let ptr = 0xc000u16 | (anchor_off as u16);
    overlong_resp.extend_from_slice(&ptr.to_be_bytes());
    overlong_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    overlong_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    overlong_resp.extend_from_slice(&60u32.to_be_bytes());
    overlong_resp.extend_from_slice(&4u16.to_be_bytes());
    overlong_resp.extend_from_slice(&[198, 51, 100, 12]);

    assert!(matches!(
        DnsMessage::parse(&overlong_resp),
        Err(DnsError::MalformedMessage(_))
    ));

    let bad_upstream = RawResponseUpstream {
        response: overlong_resp,
    };
    let proxy_bad = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &bad_upstream,
    };
    let q_good = build_dns_query(903, "good.example.com", DNS_TYPE_A);
    let out_overlong = proxy_bad.handle_query(
        &q_good,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &allow_all,
        1000,
        |_| None,
    );
    let resp_overlong = DnsMessage::parse(&out_overlong.response_wire).unwrap();
    assert_eq!(resp_overlong.id, 903);
    assert_eq!(resp_overlong.rcode(), RCODE_SERVFAIL);
    assert_eq!(
        resp_overlong.questions,
        vec![DnsQuestion {
            name: "good.example.com".into(),
            qtype: DNS_TYPE_A,
            qclass: DNS_CLASS_IN,
        }]
    );
    assert!(resp_overlong.answers.is_empty());
    assert!(out_overlong.learned_allowances.is_empty());
    assert!(!out_overlong.ambiguous_alias);
}

#[test]
fn allowance_learning_rejects_whitespace_owners_and_non_in_records() {
    const DNS_CLASS_CH: u16 = 3;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let q = build_dns_query(960, "good.example.com", DNS_TYPE_A);

    // 1. Answer with IN A records owned by `[" good"][example][com]` and
    //    `[good][example][com][" "]` and none owned by `good.example.com`: nothing learned.
    let mut ws_resp = Vec::with_capacity(160);
    ws_resp.extend_from_slice(&960u16.to_be_bytes());
    ws_resp.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
    ws_resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    ws_resp.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
    ws_resp.extend_from_slice(&0u16.to_be_bytes());
    ws_resp.extend_from_slice(&0u16.to_be_bytes());
    encode_raw_labels(&mut ws_resp, &[b"good", b"example", b"com"]);
    ws_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    ws_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    // Owner `[" good"][example][com]`
    encode_raw_labels(&mut ws_resp, &[b" good", b"example", b"com"]);
    ws_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    ws_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    ws_resp.extend_from_slice(&60u32.to_be_bytes());
    ws_resp.extend_from_slice(&4u16.to_be_bytes());
    ws_resp.extend_from_slice(&[198, 51, 100, 21]);
    // Owner `[good][example][com][" "]`
    encode_raw_labels(&mut ws_resp, &[b"good", b"example", b"com", b" "]);
    ws_resp.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
    ws_resp.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    ws_resp.extend_from_slice(&60u32.to_be_bytes());
    ws_resp.extend_from_slice(&4u16.to_be_bytes());
    ws_resp.extend_from_slice(&[198, 51, 100, 22]);

    let ws_upstream = RawResponseUpstream { response: ws_resp };
    let proxy_ws = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &ws_upstream,
    };
    let out_ws = proxy_ws.handle_query(
        &q,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_ws = DnsMessage::parse(&out_ws.response_wire).unwrap();
    assert_eq!(resp_ws.rcode(), RCODE_NOERROR);
    assert!(
        out_ws.learned_allowances.is_empty(),
        "whitespace-padded answer owners must not learn allowances"
    );

    // 2. Answer with a class CH A record for the asked name: nothing learned.
    let ch_a_upstream = RawResponseUpstream {
        response: DnsMessage {
            id: 960,
            flags: 0x8180 | RCODE_NOERROR,
            questions: vec![DnsQuestion {
                name: "good.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: DNS_CLASS_IN,
            }],
            answers: vec![DnsRecord {
                name: "good.example.com".into(),
                rtype: DNS_TYPE_A,
                rclass: DNS_CLASS_CH,
                ttl: 60,
                rdata: Ipv4Addr::new(198, 51, 100, 23).octets().to_vec(),
            }],
            authorities: Vec::new(),
            additional: Vec::new(),
        }
        .encode(),
    };
    let proxy_ch_a = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &ch_a_upstream,
    };
    let out_ch_a = proxy_ch_a.handle_query(
        &q,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_ch_a = DnsMessage::parse(&out_ch_a.response_wire).unwrap();
    assert_eq!(resp_ch_a.rcode(), RCODE_NOERROR);
    assert!(
        out_ch_a.learned_allowances.is_empty(),
        "non-IN A record must not learn allowances"
    );

    // 3. Answer with a class CH CNAME for the asked name pointing to an IN A record: nothing learned.
    let mut cname_rdata = Vec::new();
    encode_dns_name(&mut cname_rdata, "target.cdn.net");
    let ch_cname_upstream = RawResponseUpstream {
        response: DnsMessage {
            id: 960,
            flags: 0x8180 | RCODE_NOERROR,
            questions: vec![DnsQuestion {
                name: "good.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: DNS_CLASS_IN,
            }],
            answers: vec![
                DnsRecord {
                    name: "good.example.com".into(),
                    rtype: DNS_TYPE_CNAME,
                    rclass: DNS_CLASS_CH,
                    ttl: 60,
                    rdata: cname_rdata,
                },
                DnsRecord {
                    name: "target.cdn.net".into(),
                    rtype: DNS_TYPE_A,
                    rclass: DNS_CLASS_IN,
                    ttl: 60,
                    rdata: Ipv4Addr::new(198, 51, 100, 24).octets().to_vec(),
                },
            ],
            authorities: Vec::new(),
            additional: Vec::new(),
        }
        .encode(),
    };
    let proxy_ch_cname = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &ch_cname_upstream,
    };
    let out_ch_cname = proxy_ch_cname.handle_query(
        &q,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_ch_cname = DnsMessage::parse(&out_ch_cname.response_wire).unwrap();
    assert_eq!(resp_ch_cname.rcode(), RCODE_NOERROR);
    assert!(
        out_ch_cname.learned_allowances.is_empty(),
        "non-IN CNAME must not extend valid_owners"
    );
}
