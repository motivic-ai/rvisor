use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::RwLock;
use std::time::Duration;

use rvisor_protocol::JobId;

use crate::address::AddressConfig;
use crate::location::{MeshNames, MeshSet};
use crate::policy::{EgressPolicy, normalize_domain};

use super::super::wire::*;
use super::*;

#[test]
fn external_dns_strips_ech_clamps_edns0_and_learns_allowance() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let ip = Ipv4Addr::new(93, 184, 216, 34);
    upstream.add_a("api.example.com", ip, 120);

    // Add HTTPS (type 65) record with ALPN (key=1), ECH (key=5), and IPv4Hint (key=4)
    let https_rdata = build_svcb_rdata(
        1,
        ".",
        &[
            (1, b"\x02h2"),
            (4, &ip.octets()),
            (5, b"fake-ech-config-bytes-should-be-stripped"),
        ],
    );
    assert!(svcb_rdata_has_ech(&https_rdata));
    upstream.add_record(
        "api.example.com",
        DNS_TYPE_HTTPS,
        DnsRecord {
            name: "api.example.com".into(),
            rtype: DNS_TYPE_HTTPS,
            rclass: DNS_CLASS_IN,
            ttl: 120,
            rdata: https_rdata,
        },
    );

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::allow_domains(["*.example.com"]);

    // Query HTTPS record -> ECH param (key=5) must be stripped while ALPN/IPv4Hint survive!
    let q_https = build_dns_query(10, "api.example.com", DNS_TYPE_HTTPS);
    let out_https = proxy.handle_query(
        &q_https,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_https = DnsMessage::parse(&out_https.response_wire).unwrap();
    assert_eq!(resp_https.answers.len(), 1);
    assert!(!svcb_rdata_has_ech(&resp_https.answers[0].rdata));

    // Query A record -> learns (93.184.216.34, "api.example.com", expiry) and advertises EDNS0 1232!
    let q_a = build_dns_query(11, "api.example.com", DNS_TYPE_A);
    let out_a = proxy.handle_query(
        &q_a,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    assert_eq!(out_a.learned_allowances.len(), 1);
    assert_eq!(out_a.learned_allowances[0].dst_ip, IpAddr::V4(ip));
    assert_eq!(out_a.learned_allowances[0].domain, "api.example.com");
    assert_eq!(out_a.learned_allowances[0].expires_at_ms, 121_000);
    assert!(
        upstream
            .observed_edns_sizes()
            .iter()
            .all(|&sz| sz == EDNS0_UDP_PAYLOAD_SIZE)
    );
}

#[test]
fn parse_resolv_conf_extracts_unique_nameservers() {
    let sample = "\
# comment
search example.internal
nameserver 1.1.1.1
nameserver 8.8.8.8 # inline comment
nameserver 1.1.1.1 ; duplicate
nameserver 2606:4700:4700::1111
nameserver fe80::1%eth0
nameserver not-an-ip
options timeout:2 attempts:2
";
    let addrs = parse_resolv_conf(sample);
    assert_eq!(
        addrs,
        vec![
            "1.1.1.1:53".parse::<SocketAddr>().unwrap(),
            "8.8.8.8:53".parse::<SocketAddr>().unwrap(),
            "[2606:4700:4700::1111]:53".parse::<SocketAddr>().unwrap(),
        ]
    );
}

#[test]
fn system_upstream_resolver_forwards_over_udp_with_fallback() {
    // Bind a silent UDP socket (simulates dead primary) and a responding UDP socket.
    let dead = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead.local_addr().unwrap();

    let live = UdpSocket::bind("127.0.0.1:0").unwrap();
    let live_addr = live.local_addr().unwrap();
    let responder = std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        let (n, peer) = live.recv_from(&mut buf).unwrap();
        let req = DnsMessage::parse(&buf[..n]).unwrap();
        let q = req.questions[0].clone();
        let resp = DnsMessage {
            id: req.id,
            flags: 0x8180 | RCODE_NOERROR,
            questions: vec![q.clone()],
            answers: vec![DnsRecord {
                name: q.name,
                rtype: DNS_TYPE_A,
                rclass: DNS_CLASS_IN,
                ttl: 60,
                rdata: Ipv4Addr::new(93, 184, 216, 34).octets().to_vec(),
            }],
            authorities: Vec::new(),
            additional: Vec::new(),
        };
        live.send_to(&resp.encode(), peer).unwrap();
    });

    let resolver =
        SystemUpstreamResolver::new(vec![dead_addr, live_addr], Duration::from_millis(150));
    let query = build_dns_query(42, "example.com", DNS_TYPE_A);
    let raw = resolver.resolve(&query, "example.com", DNS_TYPE_A).unwrap();
    let parsed = DnsMessage::parse(&raw).unwrap();
    assert_eq!(parsed.id, 42);
    assert_eq!(parsed.rcode(), RCODE_NOERROR);
    assert_eq!(parsed.answers.len(), 1);
    assert_eq!(parsed.answers[0].rdata, [93, 184, 216, 34]);
    responder.join().unwrap();
    drop(dead);
}

#[test]
fn upstream_query_is_rebuilt_dropping_sandbox_records_and_extra_flags() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let good_ip = Ipv4Addr::new(198, 51, 100, 10);
    upstream.add_a("good.example.com", good_ip, 60);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::allow_domains(["*.example.com"]);

    let spoof_answer = DnsRecord {
        name: "spoof.example.com".into(),
        rtype: DNS_TYPE_A,
        rclass: DNS_CLASS_IN,
        ttl: 300,
        rdata: Ipv4Addr::new(198, 51, 100, 99).octets().to_vec(),
    };
    let spoof_authority = DnsRecord {
        name: "example.com".into(),
        rtype: 2, // NS
        rclass: DNS_CLASS_IN,
        ttl: 300,
        rdata: {
            let mut r = Vec::new();
            encode_dns_name(&mut r, "ns1.example.com");
            r
        },
    };
    let spoof_additional = DnsRecord {
        name: "extra.example.com".into(),
        rtype: DNS_TYPE_A,
        rclass: DNS_CLASS_IN,
        ttl: 300,
        rdata: Ipv4Addr::new(198, 51, 100, 88).octets().to_vec(),
    };
    let sandbox_opt = DnsRecord {
        name: String::new(),
        rtype: DNS_TYPE_OPT,
        rclass: 4096,
        ttl: 0x0000_8000, // DO=1
        rdata: b"\x00\x0a\x00\x04test".to_vec(),
    };

    // Case 1: RD=1 plus garbage non-QR/non-Opcode flags, answer, authority, non-OPT
    // additional, and bloated OPT. (QR == 1 and non-QUERY opcodes are refused before rebuild.)
    let bloated_with_opt = DnsMessage {
        id: 0x4242,
        flags: 0x07FF, // QR=0, Opcode=0, AA=1, TC=1, RD=1, RA=1, Z=1, AD=1, CD=1, RCODE=15
        questions: vec![DnsQuestion {
            name: "good.example.com".into(),
            qtype: DNS_TYPE_A,
            qclass: DNS_CLASS_IN,
        }],
        answers: vec![spoof_answer.clone()],
        authorities: vec![spoof_authority.clone()],
        additional: vec![spoof_additional.clone(), sandbox_opt],
    };
    let out1 = proxy.handle_query(
        &bloated_with_opt.encode(),
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp1 = DnsMessage::parse(&out1.response_wire).unwrap();
    assert_eq!(resp1.rcode(), RCODE_NOERROR);
    assert_eq!(resp1.answers[0].rdata, good_ip.octets());

    // Case 2: RD=0 plus garbage non-QR/non-Opcode flags, answer, authority, non-OPT
    // additional, and NO OPT.
    let bloated_without_opt = DnsMessage {
        id: 0x4243,
        flags: 0x06FF, // QR=0, Opcode=0, RD=0, all other bits 1
        questions: vec![DnsQuestion {
            name: "good.example.com".into(),
            qtype: DNS_TYPE_A,
            qclass: DNS_CLASS_IN,
        }],
        answers: vec![spoof_answer],
        authorities: vec![spoof_authority],
        additional: vec![spoof_additional],
    };
    let out2 = proxy.handle_query(
        &bloated_without_opt.encode(),
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    assert_eq!(
        DnsMessage::parse(&out2.response_wire).unwrap().rcode(),
        RCODE_NOERROR
    );

    let wires = upstream.observed_query_wires();
    assert_eq!(wires.len(), 2);
    // Expected wire length: 12 (header) + 18 (`[4]good[7]example[3]com[0]`) + 4 (qtype+qclass)
    // + 11 (root OPT RR: 1 name + 2 type + 2 class + 4 ttl + 2 rdlen) = 45 bytes.
    const EXPECTED_LEN: usize = 12 + 18 + 4 + 11;

    for (wire, expected_id, expected_flags) in [
        (&wires[0], 0x4242u16, 0x0100u16),
        (&wires[1], 0x4243u16, 0x0000u16),
    ] {
        assert_eq!(wire.len(), EXPECTED_LEN);
        assert_eq!(u16::from_be_bytes([wire[0], wire[1]]), expected_id);
        assert_eq!(u16::from_be_bytes([wire[2], wire[3]]), expected_flags);
        assert_eq!(u16::from_be_bytes([wire[4], wire[5]]), 1); // QDCOUNT
        assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), 0); // ANCOUNT
        assert_eq!(u16::from_be_bytes([wire[8], wire[9]]), 0); // NSCOUNT
        assert_eq!(u16::from_be_bytes([wire[10], wire[11]]), 1); // ARCOUNT (OPT only)

        let parsed = DnsMessage::parse(wire).unwrap();
        assert_eq!(parsed.questions.len(), 1);
        assert_eq!(parsed.questions[0].name, "good.example.com");
        assert_eq!(parsed.questions[0].qtype, DNS_TYPE_A);
        assert_eq!(parsed.questions[0].qclass, DNS_CLASS_IN);
        assert!(parsed.answers.is_empty());
        assert!(parsed.authorities.is_empty());
        assert_eq!(parsed.additional.len(), 1);
        assert_eq!(parsed.additional[0].name, "");
        assert_eq!(parsed.additional[0].rtype, DNS_TYPE_OPT);
        assert_eq!(parsed.additional[0].rclass, EDNS0_UDP_PAYLOAD_SIZE);
        assert_eq!(parsed.additional[0].ttl, 0);
        assert!(parsed.additional[0].rdata.is_empty());
    }
}

#[test]
fn upstream_answer_question_mismatch_returns_servfail_and_learns_nothing() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let ip = Ipv4Addr::new(198, 51, 100, 10);
    let q = build_dns_query(500, "good.example.com", DNS_TYPE_A);

    let good_answer = DnsRecord {
        name: "good.example.com".into(),
        rtype: DNS_TYPE_A,
        rclass: DNS_CLASS_IN,
        ttl: 60,
        rdata: ip.octets().to_vec(),
    };

    // Every mismatched echoed question section must yield SERVFAIL and learn nothing.
    let bad_responses: &[(&str, Vec<DnsQuestion>)] = &[
        (
            "different_name",
            vec![DnsQuestion {
                name: "other.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: DNS_CLASS_IN,
            }],
        ),
        (
            "different_type",
            vec![DnsQuestion {
                name: "good.example.com".into(),
                qtype: DNS_TYPE_AAAA,
                qclass: DNS_CLASS_IN,
            }],
        ),
        (
            "different_class",
            vec![DnsQuestion {
                name: "good.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: 3, // CH
            }],
        ),
        ("zero_questions", Vec::new()),
        (
            "two_questions",
            vec![
                DnsQuestion {
                    name: "good.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
                DnsQuestion {
                    name: "other.example.com".into(),
                    qtype: DNS_TYPE_A,
                    qclass: DNS_CLASS_IN,
                },
            ],
        ),
    ];

    for (label, questions) in bad_responses {
        let upstream = RawResponseUpstream {
            response: DnsMessage {
                id: 500,
                flags: 0x8180 | RCODE_NOERROR,
                questions: questions.clone(),
                answers: vec![good_answer.clone()],
                authorities: Vec::new(),
                additional: Vec::new(),
            }
            .encode(),
        };
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let out = proxy.handle_query(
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
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, 500, "{label}: txid mismatch");
        assert_eq!(resp.rcode(), RCODE_SERVFAIL, "{label}: expected SERVFAIL");
        assert!(resp.answers.is_empty(), "{label}: expected no answers");
        assert!(
            out.learned_allowances.is_empty(),
            "{label}: must learn nothing"
        );
    }

    // Mixed-case echoed question name on the wire matches case-insensitively.
    let mixed_case_resp_wire = build_raw_dns_response_single_answer(
        500,
        &[b"GoOd", b"ExAmPlE", b"CoM"],
        DNS_TYPE_A,
        &[b"GoOd", b"ExAmPlE", b"CoM"],
        DNS_TYPE_A,
        &ip.octets(),
    );
    let mixed_upstream = RawResponseUpstream {
        response: mixed_case_resp_wire,
    };
    let proxy_mixed = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &mixed_upstream,
    };
    let out_mixed = proxy_mixed.handle_query(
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
    let resp_mixed = DnsMessage::parse(&out_mixed.response_wire).unwrap();
    assert_eq!(resp_mixed.rcode(), RCODE_NOERROR);
    assert_eq!(out_mixed.learned_allowances.len(), 1);
    assert_eq!(out_mixed.learned_allowances[0].dst_ip, IpAddr::V4(ip));
    assert_eq!(out_mixed.learned_allowances[0].domain, "good.example.com");

    // Upstream answers containing spaces in DNS-SD owner names must continue to parse.
    let dnssd_upstream = RawResponseUpstream {
        response: DnsMessage {
            id: 500,
            flags: 0x8180 | RCODE_NOERROR,
            questions: vec![DnsQuestion {
                name: "good.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: DNS_CLASS_IN,
            }],
            answers: vec![good_answer],
            authorities: Vec::new(),
            additional: vec![DnsRecord {
                name: "My Printer._ipp._tcp.example.com".into(),
                rtype: 16, // TXT
                rclass: DNS_CLASS_IN,
                ttl: 60,
                rdata: b"\x04txtv".to_vec(),
            }],
        }
        .encode(),
    };
    let proxy_dnssd = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &dnssd_upstream,
    };
    let out_dnssd = proxy_dnssd.handle_query(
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
    let resp_dnssd = DnsMessage::parse(&out_dnssd.response_wire).unwrap();
    assert_eq!(resp_dnssd.rcode(), RCODE_NOERROR);
    assert_eq!(resp_dnssd.additional.len(), 1);
    assert_eq!(
        resp_dnssd.additional[0].name,
        "my printer._ipp._tcp.example.com"
    );
}

#[test]
fn property_forwarded_query_wire_name_equals_policy_name() {
    // Fixed-seed xorshift64 PRNG (no external dependency).
    struct Rng(u64);
    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn gen_range(&mut self, upper: usize) -> usize {
            (self.next_u64() as usize) % upper
        }
    }

    // Recording upstream that captures every forwarded query wire + (qname, qtype) and
    // returns a valid minimal NXDOMAIN echoing the wire question.
    struct CaptureUpstream {
        seen: RwLock<Vec<(Vec<u8>, String, u16)>>,
    }
    impl UpstreamResolver for CaptureUpstream {
        fn resolve(&self, query_wire: &[u8], qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
            self.seen
                .write()
                .unwrap()
                .push((query_wire.to_vec(), qname.to_owned(), qtype));
            let req = DnsMessage::parse(query_wire)?;
            let resp = DnsMessage {
                id: req.id,
                flags: 0x8180 | RCODE_NXDOMAIN,
                questions: req.questions,
                answers: Vec::new(),
                authorities: Vec::new(),
                additional: Vec::new(),
            };
            Ok(resp.encode())
        }
    }

    // Small alphabet covering: lowercase & uppercase ASCII letters, digits, `-`, `_`, space,
    // tab, Unicode NBSP, `.` (already refused by decode_dns_name), non-ASCII two-byte UTF-8
    // characters (`é`, `Ä`), and NUL (`\0`).
    let alphabet: &[&[u8]] = &[
        b"a",
        b"z",
        b"A",
        b"Z",
        b"0",
        b"9",
        b"-",
        b"_",
        b" ",
        b"\t",
        "\u{00a0}".as_bytes(),
        b".",
        "é".as_bytes(),
        "Ä".as_bytes(),
        b"\0",
    ];

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = CaptureUpstream {
        seen: RwLock::new(Vec::new()),
    };
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    // Allow all external queries so every syntactically accepted name reaches upstream and
    // has its policy name compared against the actual upstream wire labels.
    let allow_all = EgressPolicy {
        default_action: crate::policy::RuleAction::Allow,
        ..EgressPolicy::deny_all()
    };

    let mut rng = Rng(0x5EED_CAFE_BABE_1234);
    let mut refused_count = 0usize;
    let mut forwarded_count = 0usize;
    let mut non_ascii_refused_count = 0usize;
    let mut non_empty_forwarded_count = 0usize;

    for iter in 0..4000usize {
        upstream.seen.write().unwrap().clear();

        // Generate 0..=4 labels; each non-empty label has 1..=6 tokens (<= 63 bytes).
        let label_count = rng.gen_range(5);
        let mut owned_labels: Vec<Vec<u8>> = Vec::with_capacity(label_count);
        for _ in 0..label_count {
            let tok_count = 1 + rng.gen_range(6);
            let mut buf = Vec::new();
            for _ in 0..tok_count {
                // Bias slightly toward valid hostname tokens + non-ASCII on half the
                // iterations so refused (including non-ASCII) and forwarded branches all get
                // large sample counts.
                let idx = if iter % 2 == 0 {
                    rng.gen_range(alphabet.len())
                } else {
                    // Letters, digits, `-`, `_`, and two-byte non-ASCII (`é`, `Ä`)
                    const VALID_IDXS: &[usize] = &[0, 1, 2, 3, 4, 5, 6, 7, 12, 13];
                    VALID_IDXS[rng.gen_range(VALID_IDXS.len())]
                };
                let tok = alphabet[idx];
                if buf.len() + tok.len() <= 63 {
                    buf.extend_from_slice(tok);
                }
            }
            owned_labels.push(buf);
        }
        let has_non_ascii = owned_labels
            .iter()
            .any(|l| l.iter().any(|&b| !b.is_ascii()));
        let has_non_printable_ascii = owned_labels
            .iter()
            .any(|l| l.iter().any(|&b| !(0x21..=0x7e).contains(&b)));
        let raw_refs: Vec<&[u8]> = owned_labels.iter().map(|v| v.as_slice()).collect();
        let q = build_raw_dns_query_labels(iter as u16, &raw_refs, DNS_TYPE_A);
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
        let seen = upstream.seen.read().unwrap().clone();

        if resp.rcode() == RCODE_FORMERR {
            assert!(
                seen.is_empty(),
                "iter {iter}: refused query must not reach upstream"
            );
            refused_count += 1;
            if has_non_ascii {
                non_ascii_refused_count += 1;
            }
        } else {
            assert!(
                !has_non_ascii,
                "iter {iter}: non-ASCII query must be refused, not forwarded"
            );
            assert!(
                !has_non_printable_ascii,
                "iter {iter}: non-printable-ASCII query must be refused, not forwarded"
            );
            assert_eq!(
                seen.len(),
                1,
                "iter {iter}: accepted query must forward exactly once"
            );
            let (ref wire, ref policy_qname, qtype) = seen[0];
            assert_eq!(qtype, DNS_TYPE_A);
            assert_eq!(u16::from_be_bytes([wire[4], wire[5]]), 1); // QDCOUNT=1
            assert_eq!(u16::from_be_bytes([wire[6], wire[7]]), 0); // ANCOUNT=0
            assert_eq!(u16::from_be_bytes([wire[8], wire[9]]), 0); // NSCOUNT=0
            assert_eq!(u16::from_be_bytes([wire[10], wire[11]]), 1); // ARCOUNT=1 (OPT)

            let (wire_labels, after_name) = read_raw_wire_labels(wire, 12);
            let wire_name_len = after_name - 12;
            assert!(
                wire_name_len <= MAX_DNS_WIRE_NAME_LEN,
                "iter {iter}: forwarded wire name exceeds 255 octets ({wire_name_len})"
            );
            let upstream_joined = wire_labels
                .iter()
                .map(|l| {
                    assert!(!l.is_empty() && l.len() <= 63);
                    assert!(
                        l.iter().all(|&b| (0x21..=0x7e).contains(&b)),
                        "iter {iter}: forwarded label has non-printable-ASCII byte: {l:?}"
                    );
                    assert!(!l.contains(&b'.'));
                    core::str::from_utf8(l).expect("upstream wire label UTF-8")
                })
                .collect::<Vec<_>>()
                .join(".");
            assert!(
                upstream_joined.len() <= MAX_DNS_DOTTED_NAME_LEN,
                "iter {iter}: forwarded dotted name exceeds 253 bytes"
            );

            // The name the policy checked (lower-cased) MUST equal the labels sent upstream
            // joined by `.`, AND must equal the original wire labels ASCII-lowercased.
            assert_eq!(
                normalize_domain(policy_qname),
                upstream_joined,
                "iter {iter}: policy name != upstream wire name"
            );
            assert_eq!(
                policy_qname.to_ascii_lowercase(),
                upstream_joined.to_ascii_lowercase(),
                "iter {iter}: lowercased policy name != lowercased upstream wire name"
            );
            let orig_joined = owned_labels
                .iter()
                .map(|l| core::str::from_utf8(l).unwrap().to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(".");
            assert_eq!(
                orig_joined, upstream_joined,
                "iter {iter}: upstream labels differ from original sandbox wire labels"
            );
            forwarded_count += 1;
            if !wire_labels.is_empty() {
                non_empty_forwarded_count += 1;
            }
        }
    }

    assert!(
        refused_count > 500,
        "expected > 500 refused queries, got {refused_count}"
    );
    assert!(
        forwarded_count > 500,
        "expected > 500 forwarded queries, got {forwarded_count}"
    );
    assert!(
        non_ascii_refused_count > 0,
        "expected non-zero refused non-ASCII queries, got {non_ascii_refused_count}"
    );
    assert!(
        non_empty_forwarded_count > 0,
        "expected non-zero non-empty forwarded queries, got {non_empty_forwarded_count}"
    );
}

#[test]
fn existing_dns_proxy_behaviours_preserved() {
    use crate::location::MESH_ID_BIT;
    use crate::policy::DomainRule;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let api_ip = Ipv4Addr::new(93, 184, 216, 34);
    let cdn_ip = Ipv4Addr::new(198, 51, 100, 77);
    let unrelated_ip = Ipv4Addr::new(198, 51, 100, 99);
    upstream.add_a("api.example.com", api_ip, 120);
    upstream.add_a("evil.example.com", Ipv4Addr::new(198, 51, 100, 66), 120);

    // HTTPS + SVCB with ECH param (key=5) alongside ALPN (key=1) and IPv4Hint (key=4).
    let svcb_rdata = build_svcb_rdata(
        1,
        ".",
        &[
            (1, b"\x02h2"),
            (4, &api_ip.octets()),
            (5, b"ech-config-to-strip"),
        ],
    );
    assert!(svcb_rdata_has_ech(&svcb_rdata));
    upstream.add_record(
        "api.example.com",
        DNS_TYPE_HTTPS,
        DnsRecord {
            name: "api.example.com".into(),
            rtype: DNS_TYPE_HTTPS,
            rclass: DNS_CLASS_IN,
            ttl: 120,
            rdata: svcb_rdata.clone(),
        },
    );
    upstream.add_record(
        "api.example.com",
        DNS_TYPE_SVCB,
        DnsRecord {
            name: "api.example.com".into(),
            rtype: DNS_TYPE_SVCB,
            rclass: DNS_CLASS_IN,
            ttl: 120,
            rdata: svcb_rdata,
        },
    );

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

    // 1. Mixed-case names: policy is case-insensitive, and names are forwarded lower-cased
    //    (matching pre-existing `decode_dns_name` ASCII-lowercasing).
    let q_mixed_allowed =
        build_raw_dns_query_labels(601, &[b"ApI", b"ExAmPlE", b"CoM"], DNS_TYPE_A);
    let out_mixed = proxy.handle_query(
        &q_mixed_allowed,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    assert_eq!(
        DnsMessage::parse(&out_mixed.response_wire).unwrap().rcode(),
        RCODE_NOERROR
    );
    assert_eq!(out_mixed.learned_allowances.len(), 1);
    assert_eq!(out_mixed.learned_allowances[0].domain, "api.example.com");
    assert_eq!(out_mixed.learned_allowances[0].dst_ip, IpAddr::V4(api_ip));
    let wire_mixed = upstream.observed_query_wires().pop().unwrap();
    let (mixed_labels, _) = read_raw_wire_labels(&wire_mixed, 12);
    assert_eq!(
        mixed_labels,
        vec![b"api".to_vec(), b"example".to_vec(), b"com".to_vec()]
    );

    let q_mixed_denied =
        build_raw_dns_query_labels(602, &[b"EvIl", b"ExAmPlE", b"CoM"], DNS_TYPE_A);
    let out_mixed_denied = proxy.handle_query(
        &q_mixed_denied,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    assert_eq!(
        DnsMessage::parse(&out_mixed_denied.response_wire)
            .unwrap()
            .rcode(),
        RCODE_REFUSED
    );

    // 2. Trailing root label (`0x00`) works normally; bare root query `[0x00]` is refused by
    //    domain allowlist and forwarded as `[0x00]` under default-allow.
    let q_root = build_raw_dns_query_labels(603, &[], DNS_TYPE_A);
    let out_root_denied = proxy.handle_query(
        &q_root,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    assert_eq!(
        DnsMessage::parse(&out_root_denied.response_wire)
            .unwrap()
            .rcode(),
        RCODE_REFUSED
    );
    let allow_all = EgressPolicy {
        default_action: crate::policy::RuleAction::Allow,
        ..EgressPolicy::deny_all()
    };
    let out_root_allowed = proxy.handle_query(
        &q_root,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &allow_all,
        1000,
        |_| None,
    );
    assert_eq!(
        DnsMessage::parse(&out_root_allowed.response_wire)
            .unwrap()
            .rcode(),
        RCODE_NXDOMAIN
    );
    let wire_root = upstream.observed_query_wires().pop().unwrap();
    let (root_labels, _) = read_raw_wire_labels(&wire_root, 12);
    assert!(root_labels.is_empty());

    // 3. ECH stripping on HTTPS and SVCB.
    for (txid, qtype) in [(604u16, DNS_TYPE_HTTPS), (605, DNS_TYPE_SVCB)] {
        let q = build_dns_query(txid, "api.example.com", qtype);
        let out = proxy.handle_query(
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
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(resp.answers.len(), 1);
        assert!(!svcb_rdata_has_ech(&resp.answers[0].rdata));
    }

    // 4. EDNS0 clamp on both request (4096 -> 1232) and response (4096 -> 1232), plus
    //    allowance learning through a multi-hop CNAME chain (ignoring unrelated A records).
    let mut cname1 = Vec::new();
    encode_dns_name(&mut cname1, "edge.cdn.net");
    let mut cname2 = Vec::new();
    encode_dns_name(&mut cname2, "final.cdn.net");
    let cname_resp_upstream = RawResponseUpstream {
        response: DnsMessage {
            id: 606,
            flags: 0x8180 | RCODE_NOERROR,
            questions: vec![DnsQuestion {
                name: "app.example.com".into(),
                qtype: DNS_TYPE_A,
                qclass: DNS_CLASS_IN,
            }],
            answers: vec![
                DnsRecord {
                    name: "app.example.com".into(),
                    rtype: DNS_TYPE_CNAME,
                    rclass: DNS_CLASS_IN,
                    ttl: 60,
                    rdata: cname1,
                },
                DnsRecord {
                    name: "edge.cdn.net".into(),
                    rtype: DNS_TYPE_CNAME,
                    rclass: DNS_CLASS_IN,
                    ttl: 60,
                    rdata: cname2,
                },
                DnsRecord {
                    name: "final.cdn.net".into(),
                    rtype: DNS_TYPE_A,
                    rclass: DNS_CLASS_IN,
                    ttl: 90,
                    rdata: cdn_ip.octets().to_vec(),
                },
                DnsRecord {
                    name: "unrelated.evil.net".into(),
                    rtype: DNS_TYPE_A,
                    rclass: DNS_CLASS_IN,
                    ttl: 90,
                    rdata: unrelated_ip.octets().to_vec(),
                },
            ],
            authorities: Vec::new(),
            additional: vec![DnsRecord {
                name: String::new(),
                rtype: DNS_TYPE_OPT,
                rclass: 4096,
                ttl: 0,
                rdata: Vec::new(),
            }],
        }
        .encode(),
    };
    let proxy_cname = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &cname_resp_upstream,
    };
    let q_cname = DnsMessage {
        id: 606,
        flags: 0x0100,
        questions: vec![DnsQuestion {
            name: "app.example.com".into(),
            qtype: DNS_TYPE_A,
            qclass: DNS_CLASS_IN,
        }],
        answers: Vec::new(),
        authorities: Vec::new(),
        additional: vec![DnsRecord {
            name: String::new(),
            rtype: DNS_TYPE_OPT,
            rclass: 4096,
            ttl: 0x0000_8000,
            rdata: Vec::new(),
        }],
    };
    let out_cname = proxy_cname.handle_query(
        &q_cname.encode(),
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        |_| None,
    );
    let resp_cname = DnsMessage::parse(&out_cname.response_wire).unwrap();
    assert_eq!(resp_cname.rcode(), RCODE_NOERROR);
    assert_eq!(resp_cname.additional.len(), 1);
    assert_eq!(resp_cname.additional[0].rclass, EDNS0_UDP_PAYLOAD_SIZE);
    assert_eq!(out_cname.learned_allowances.len(), 1);
    assert_eq!(out_cname.learned_allowances[0].dst_ip, IpAddr::V4(cdn_ip));
    assert_eq!(out_cname.learned_allowances[0].domain, "app.example.com");
    assert_eq!(out_cname.learned_allowances[0].expires_at_ms, 91_000);

    // 5. Internal names of #1818: short alias, ambiguous short alias, qualified mesh name,
    //    and reserved `mesh` alias.
    let mesh_a = MESH_ID_BIT | 0x501;
    let mesh_b = MESH_ID_BIT | 0x502;
    let meshes = MeshSet::new(&[mesh_a, mesh_b]).unwrap();
    let mesh_names =
        MeshNames::validate_for(meshes, &[Some("alpha".into()), Some("beta".into())]).unwrap();
    let sb_a = JobId::new(1, 701);
    let sb_b = JobId::new(1, 702);
    aliases.set_alias(1, 0, mesh_a, "db", sb_a);
    aliases.set_alias(1, 0, mesh_b, "db", sb_b);
    aliases.set_alias(1, 0, mesh_a, "only-a", sb_a);
    aliases.set_alias(1, 0, mesh_a, "mesh", sb_a);
    let resolve = |id| {
        if id == sb_a {
            Some((1, 0, 20, MeshSet::new(&[mesh_a]).unwrap()))
        } else if id == sb_b {
            Some((1, 0, 21, MeshSet::new(&[mesh_b]).unwrap()))
        } else {
            None
        }
    };

    let out_short = proxy.handle_query(
        &build_dns_query(610, "only-a.rvisor.internal", DNS_TYPE_AAAA),
        1,
        0,
        10,
        meshes,
        &mesh_names,
        &policy,
        1000,
        resolve,
    );
    assert!(!out_short.ambiguous_alias);
    assert_eq!(
        DnsMessage::parse(&out_short.response_wire).unwrap().answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_a).octets()
    );

    let out_ambig = proxy.handle_query(
        &build_dns_query(611, "db.rvisor.internal", DNS_TYPE_AAAA),
        1,
        0,
        10,
        meshes,
        &mesh_names,
        &policy,
        1000,
        resolve,
    );
    assert!(out_ambig.ambiguous_alias);
    assert_eq!(
        DnsMessage::parse(&out_ambig.response_wire).unwrap().rcode(),
        RCODE_NXDOMAIN
    );

    let out_qual = proxy.handle_query(
        &build_dns_query(612, "db.alpha.mesh.rvisor.internal", DNS_TYPE_AAAA),
        1,
        0,
        10,
        meshes,
        &mesh_names,
        &policy,
        1000,
        resolve,
    );
    assert!(!out_qual.ambiguous_alias);
    assert_eq!(
        DnsMessage::parse(&out_qual.response_wire).unwrap().answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_a).octets()
    );

    let out_reserved = proxy.handle_query(
        &build_dns_query(613, "mesh.alpha.mesh.rvisor.internal", DNS_TYPE_AAAA),
        1,
        0,
        10,
        meshes,
        &mesh_names,
        &policy,
        1000,
        resolve,
    );
    assert!(!out_reserved.ambiguous_alias);
    assert_eq!(
        DnsMessage::parse(&out_reserved.response_wire)
            .unwrap()
            .rcode(),
        RCODE_NXDOMAIN
    );
}

#[test]
fn upstream_answer_id_or_qr_mismatch_returns_servfail_and_learns_nothing() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let ip = Ipv4Addr::new(198, 51, 100, 44);
    let q = build_dns_query(950, "good.example.com", DNS_TYPE_A);

    let good_q = DnsQuestion {
        name: "good.example.com".into(),
        qtype: DNS_TYPE_A,
        qclass: DNS_CLASS_IN,
    };
    let good_answer = DnsRecord {
        name: "good.example.com".into(),
        rtype: DNS_TYPE_A,
        rclass: DNS_CLASS_IN,
        ttl: 60,
        rdata: ip.octets().to_vec(),
    };

    for (label, resp_id, resp_flags) in [
        ("wrong_id", 951u16, 0x8180 | RCODE_NOERROR),
        ("qr_zero_reflected_query", 950, 0x0100),
    ] {
        let upstream = RawResponseUpstream {
            response: DnsMessage {
                id: resp_id,
                flags: resp_flags,
                questions: vec![good_q.clone()],
                answers: vec![good_answer.clone()],
                authorities: Vec::new(),
                additional: Vec::new(),
            }
            .encode(),
        };
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let out = proxy.handle_query(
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
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, 950, "{label}: response must echo query id");
        assert_eq!(resp.rcode(), RCODE_SERVFAIL, "{label}: expected SERVFAIL");
        assert!(resp.answers.is_empty(), "{label}: expected no answers");
        assert!(
            out.learned_allowances.is_empty(),
            "{label}: must learn nothing"
        );
    }

    // Verify MockUpstreamResolver echoes the wire id it was given for each query.
    let mock = MockUpstreamResolver::new();
    mock.add_a("good.example.com", ip, 60);
    let proxy_mock = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &mock,
    };
    for txid in [0x1111u16, 0x2222u16] {
        let out = proxy_mock.handle_query(
            &build_dns_query(txid, "good.example.com", DNS_TYPE_A),
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            |_| None,
        );
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.id, txid);
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(out.learned_allowances.len(), 1);
    }
}
