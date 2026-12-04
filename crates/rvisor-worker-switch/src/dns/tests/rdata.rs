use crate::address::AddressConfig;
use crate::location::{MeshNames, MeshSet};
use crate::policy::EgressPolicy;

use super::super::wire::*;
use super::*;

#[test]
fn compressed_rdata_names_relayed_intact_across_record_types() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let policy = EgressPolicy::allow_domains(["*.in-addr.arpa", "*.example.com"]);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };

    // 1. PTR answer whose RDATA is a pure compression pointer to an earlier name in the message
    //    (RFC 2317 CNAME -> PTR chain where Answer 1's expanded owner shifts Answer 2's pointer target).
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4101u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len(); // 12
        encode_raw_labels(&mut wire, &[b"1", b"2", b"0", b"192", b"in-addr", b"arpa"]);
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: CNAME with compressed owner `0xc0 0x0c`
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        let mut cname_target = Vec::new();
        encode_raw_labels(&mut cname_target, &[b"1", b"rev", b"example", b"com"]);
        wire.extend_from_slice(&(cname_target.len() as u16).to_be_bytes());
        let cname_target_off = wire.len();
        let rev_off = cname_target_off + 2; // `[3]rev[7]example[3]com[0]`
        wire.extend_from_slice(&cname_target);

        // Answer 2: PTR whose RDATA is a pure 2-byte compression pointer to `rev_off`
        wire.extend_from_slice(&(0xc000u16 | cname_target_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&(0xc000u16 | rev_off as u16).to_be_bytes());

        let up = strict_parse_dns_message(&wire).expect("valid compressed PTR upstream wire");
        assert!(up.saw_compression_pointer);
        assert_eq!(
            up.answers[1].rdata_names,
            vec![wire_labels(&[b"rev", b"example", b"com"])]
        );

        upstream.add_raw_response("1.2.0.192.in-addr.arpa", DNS_TYPE_PTR, wire);
        let q = build_dns_query(0x4101, "1.2.0.192.in-addr.arpa", DNS_TYPE_PTR);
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
        let reply = strict_parse_dns_message(&out.response_wire)
            .expect("sandbox PTR reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(reply.flags & 0x000f, RCODE_NOERROR);
        assert_eq!(reply.answers.len(), 2);
        assert_eq!(reply.answers[0].name, "1.2.0.192.in-addr.arpa");
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b"1", b"rev", b"example", b"com"])]
        );
        assert_eq!(reply.answers[1].name, "1.rev.example.com");
        assert_eq!(
            reply.answers[1].rdata_names,
            vec![wire_labels(&[b"rev", b"example", b"com"])]
        );
    }

    // 2. MX answer with compressed exchanges (including one pointing into an earlier MX RDATA).
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4102u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"mail", b"example", b"com"]);
        let example_off = qname_off + 5; // `[7]example[3]com[0]`
        wire.extend_from_slice(&DNS_TYPE_MX.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: MX pref 10 -> `mx1` + ptr(example.com)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_MX.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&300u32.to_be_bytes());
        wire.extend_from_slice(&8u16.to_be_bytes()); // 2 pref + 4 `[3]mx1` + 2 ptr
        wire.extend_from_slice(&10u16.to_be_bytes());
        let mx1_off = wire.len();
        wire.push(3);
        wire.extend_from_slice(b"mx1");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());

        // Answer 2: MX pref 20 -> `backup` + ptr(mx1.example.com)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_MX.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&300u32.to_be_bytes());
        wire.extend_from_slice(&11u16.to_be_bytes()); // 2 pref + 7 `[6]backup` + 2 ptr
        wire.extend_from_slice(&20u16.to_be_bytes());
        wire.push(6);
        wire.extend_from_slice(b"backup");
        wire.extend_from_slice(&(0xc000u16 | mx1_off as u16).to_be_bytes());

        let up = strict_parse_dns_message(&wire).expect("valid compressed MX upstream wire");
        assert!(up.saw_compression_pointer);
        assert_eq!(
            up.answers[0].rdata_names,
            vec![wire_labels(&[b"mx1", b"example", b"com"])]
        );
        assert_eq!(
            up.answers[1].rdata_names,
            vec![wire_labels(&[b"backup", b"mx1", b"example", b"com"])]
        );

        upstream.add_raw_response("mail.example.com", DNS_TYPE_MX, wire);
        let q = build_dns_query(0x4102, "mail.example.com", DNS_TYPE_MX);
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
        let reply = strict_parse_dns_message(&out.response_wire)
            .expect("sandbox MX reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(reply.answers.len(), 2);
        assert_eq!(&reply.answers[0].rdata_raw[..2], &10u16.to_be_bytes());
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b"mx1", b"example", b"com"])]
        );
        assert_eq!(&reply.answers[1].rdata_raw[..2], &20u16.to_be_bytes());
        assert_eq!(
            reply.answers[1].rdata_names,
            vec![wire_labels(&[b"backup", b"mx1", b"example", b"com"])]
        );
    }

    // 3. NS answer with compressed nameservers (second pointing into first RDATA).
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4103u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"sub", b"example", b"com"]);
        let example_off = qname_off + 4;
        wire.extend_from_slice(&DNS_TYPE_NS.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: NS -> `ns1.dns` + ptr(example.com)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_NS.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&600u32.to_be_bytes());
        wire.extend_from_slice(&10u16.to_be_bytes());
        wire.push(3);
        wire.extend_from_slice(b"ns1");
        let dns_off = wire.len();
        wire.push(3);
        wire.extend_from_slice(b"dns");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());

        // Answer 2: NS -> `ns2` + ptr(dns.example.com inside Answer 1 RDATA)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_NS.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&600u32.to_be_bytes());
        wire.extend_from_slice(&6u16.to_be_bytes());
        wire.push(3);
        wire.extend_from_slice(b"ns2");
        wire.extend_from_slice(&(0xc000u16 | dns_off as u16).to_be_bytes());

        let up = strict_parse_dns_message(&wire).expect("valid compressed NS upstream wire");
        assert!(up.saw_compression_pointer);
        assert_eq!(
            up.answers[0].rdata_names,
            vec![wire_labels(&[b"ns1", b"dns", b"example", b"com"])]
        );
        assert_eq!(
            up.answers[1].rdata_names,
            vec![wire_labels(&[b"ns2", b"dns", b"example", b"com"])]
        );

        upstream.add_raw_response("sub.example.com", DNS_TYPE_NS, wire);
        let q = build_dns_query(0x4103, "sub.example.com", DNS_TYPE_NS);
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
        let reply = strict_parse_dns_message(&out.response_wire)
            .expect("sandbox NS reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b"ns1", b"dns", b"example", b"com"])]
        );
        assert_eq!(
            reply.answers[1].rdata_names,
            vec![wire_labels(&[b"ns2", b"dns", b"example", b"com"])]
        );
    }

    // 4. Negative answer (NXDOMAIN) with a compressed SOA in the authority section
    //    (RNAME points into MNAME's domain suffix, followed by 20 timer bytes).
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4104u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NXDOMAIN).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
        wire.extend_from_slice(&1u16.to_be_bytes()); // NSCOUNT=1
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"missing", b"example", b"com"]);
        let example_off = qname_off + 8; // `[7]example[3]com[0]`
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Authority 1: owner `example.com` (ptr), SOA
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_SOA.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&900u32.to_be_bytes());
        let rdlen_pos = wire.len();
        wire.extend_from_slice(&0u16.to_be_bytes());
        let rdata_start = wire.len();
        // MNAME: `ns1.auth` + ptr(example.com)
        wire.push(3);
        wire.extend_from_slice(b"ns1");
        let auth_off = wire.len();
        wire.push(4);
        wire.extend_from_slice(b"auth");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        // RNAME: `hostmaster` + ptr(auth.example.com inside MNAME)
        wire.push(10);
        wire.extend_from_slice(b"hostmaster");
        wire.extend_from_slice(&(0xc000u16 | auth_off as u16).to_be_bytes());
        // 20-byte SOA timers
        let mut timers = [0u8; 20];
        timers[0..4].copy_from_slice(&2_026_120_101u32.to_be_bytes());
        timers[4..8].copy_from_slice(&3600u32.to_be_bytes());
        timers[8..12].copy_from_slice(&600u32.to_be_bytes());
        timers[12..16].copy_from_slice(&86400u32.to_be_bytes());
        timers[16..20].copy_from_slice(&300u32.to_be_bytes());
        wire.extend_from_slice(&timers);
        let rdlen = (wire.len() - rdata_start) as u16;
        wire[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());

        let up = strict_parse_dns_message(&wire).expect("valid compressed SOA upstream wire");
        assert!(up.saw_compression_pointer);
        assert_eq!(
            up.authorities[0].rdata_names,
            vec![
                wire_labels(&[b"ns1", b"auth", b"example", b"com"]),
                wire_labels(&[b"hostmaster", b"auth", b"example", b"com"]),
            ]
        );

        upstream.add_raw_response("missing.example.com", DNS_TYPE_A, wire);
        let q = build_dns_query(0x4104, "missing.example.com", DNS_TYPE_A);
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
        let reply = strict_parse_dns_message(&out.response_wire)
            .expect("sandbox NXDOMAIN+SOA reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(reply.flags & 0x000f, RCODE_NXDOMAIN);
        assert!(reply.answers.is_empty());
        assert_eq!(reply.authorities.len(), 1);
        assert_eq!(reply.authorities[0].name, "example.com");
        assert_eq!(
            reply.authorities[0].rdata_names,
            vec![
                wire_labels(&[b"ns1", b"auth", b"example", b"com"]),
                wire_labels(&[b"hostmaster", b"auth", b"example", b"com"]),
            ]
        );
        let tail = &reply.authorities[0].rdata_raw;
        assert_eq!(&tail[tail.len() - 20..], &timers);
    }

    // 5. SRV answer with compressed targets (second pointing into first RDATA).
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4105u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"_http", b"_tcp", b"example", b"com"]);
        let example_off = qname_off + 6 + 5; // `[7]example[3]com[0]`
        wire.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: SRV (10, 5, 443) -> `web1.svc` + ptr(example.com)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&120u32.to_be_bytes());
        wire.extend_from_slice(&17u16.to_be_bytes()); // 6 + 5 + 4 + 2
        wire.extend_from_slice(&10u16.to_be_bytes());
        wire.extend_from_slice(&5u16.to_be_bytes());
        wire.extend_from_slice(&443u16.to_be_bytes());
        wire.push(4);
        wire.extend_from_slice(b"web1");
        let svc_off = wire.len();
        wire.push(3);
        wire.extend_from_slice(b"svc");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());

        // Answer 2: SRV (20, 10, 8443) -> `web2` + ptr(svc.example.com inside Answer 1 RDATA)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&120u32.to_be_bytes());
        wire.extend_from_slice(&13u16.to_be_bytes()); // 6 + 5 + 2
        wire.extend_from_slice(&20u16.to_be_bytes());
        wire.extend_from_slice(&10u16.to_be_bytes());
        wire.extend_from_slice(&8443u16.to_be_bytes());
        wire.push(4);
        wire.extend_from_slice(b"web2");
        wire.extend_from_slice(&(0xc000u16 | svc_off as u16).to_be_bytes());

        let up = strict_parse_dns_message(&wire).expect("valid compressed SRV upstream wire");
        assert!(up.saw_compression_pointer);
        assert_eq!(
            up.answers[0].rdata_names,
            vec![wire_labels(&[b"web1", b"svc", b"example", b"com"])]
        );
        assert_eq!(
            up.answers[1].rdata_names,
            vec![wire_labels(&[b"web2", b"svc", b"example", b"com"])]
        );

        upstream.add_raw_response("_http._tcp.example.com", DNS_TYPE_SRV, wire);
        let q = build_dns_query(0x4105, "_http._tcp.example.com", DNS_TYPE_SRV);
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
        let reply = strict_parse_dns_message(&out.response_wire)
            .expect("sandbox SRV reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(&reply.answers[0].rdata_raw[..6], &[0, 10, 0, 5, 0x01, 0xbb]);
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b"web1", b"svc", b"example", b"com"])]
        );
        assert_eq!(
            &reply.answers[1].rdata_raw[..6],
            &[0, 20, 0, 10, 0x20, 0xfb]
        );
        assert_eq!(
            reply.answers[1].rdata_names,
            vec![wire_labels(&[b"web2", b"svc", b"example", b"com"])]
        );
    }

    // 6. Combined response: compressed DNAME + HTTPS with ECH + oversized OPT (4096) + non-IN (CH) PTR
    //    verifies existing ECH stripping and OPT clamping still operate alongside RDATA expansion.
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4106u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&2u16.to_be_bytes()); // ANCOUNT=2 (DNAME + CH PTR)
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes()); // ARCOUNT=2 (HTTPS with ECH + OPT 4096)

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"alias", b"example", b"com"]);
        let example_off = qname_off + 6;
        wire.extend_from_slice(&DNS_TYPE_DNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: DNAME `target` + ptr(example.com)
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_DNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&9u16.to_be_bytes());
        let target_off = wire.len();
        wire.push(6);
        wire.extend_from_slice(b"target");
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());

        // Answer 2: non-IN (CH) PTR pointing into Answer 1's RDATA
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&3u16.to_be_bytes()); // CH
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&2u16.to_be_bytes());
        wire.extend_from_slice(&(0xc000u16 | target_off as u16).to_be_bytes());

        // Additional 1: HTTPS with ECH (must be stripped) + ALPN (must survive)
        let https_rdata = build_svcb_rdata(
            1,
            ".",
            &[(1, b"\x02h2"), (SVC_PARAM_KEY_ECH, b"secret-ech-payload")],
        );
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_HTTPS.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&(https_rdata.len() as u16).to_be_bytes());
        wire.extend_from_slice(&https_rdata);

        // Additional 2: OPT with 4096 payload size (must be clamped to 1232)
        wire.push(0);
        wire.extend_from_slice(&DNS_TYPE_OPT.to_be_bytes());
        wire.extend_from_slice(&4096u16.to_be_bytes());
        wire.extend_from_slice(&0u32.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        upstream.add_raw_response("alias.example.com", DNS_TYPE_DNAME, wire);
        let q = build_dns_query(0x4106, "alias.example.com", DNS_TYPE_DNAME);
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
        let reply = strict_parse_dns_message(&out.response_wire)
            .expect("combined reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b"target", b"example", b"com"])]
        );
        assert_eq!(reply.answers[1].rclass, 3);
        assert_eq!(
            reply.answers[1].rdata_names,
            vec![wire_labels(&[b"target", b"example", b"com"])]
        );
        assert_eq!(reply.additional.len(), 2);
        assert_eq!(reply.additional[0].rtype, DNS_TYPE_HTTPS);
        assert!(!svcb_rdata_has_ech(&reply.additional[0].rdata_raw));
        assert_eq!(reply.additional[1].rtype, DNS_TYPE_OPT);
        assert_eq!(reply.additional[1].rclass, EDNS0_UDP_PAYLOAD_SIZE);
    }
}

#[test]
fn malformed_rdata_under_each_layout_returns_servfail_and_learns_nothing() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let q = build_dns_query(0x4200, "good.example.com", DNS_TYPE_A);

    // Helper that builds an upstream reply containing:
    // - Question: good.example.com IN A (id = 0x4200)
    // - Answer 1: valid IN A `good.example.com -> 198.51.100.50` (must NOT be learned)
    // - Answer 2: record of `rtype` whose RDATA is built by `build_bad_rdata(rdata_start_off)`
    //   followed optionally by a trailing valid RR (to prove parser never reads past `rdata_end`).
    let make_reply =
        |rtype: u16, build_bad_rdata: &dyn Fn(usize) -> Vec<u8>, append_rr3: bool| -> Vec<u8> {
            let mut wire = Vec::new();
            wire.extend_from_slice(&0x4200u16.to_be_bytes());
            wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
            wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
            let ancount: u16 = if append_rr3 { 3 } else { 2 };
            wire.extend_from_slice(&ancount.to_be_bytes());
            wire.extend_from_slice(&0u16.to_be_bytes());
            wire.extend_from_slice(&0u16.to_be_bytes());

            // Question: good.example.com IN A
            encode_raw_labels(&mut wire, &[b"good", b"example", b"com"]);
            wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
            wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

            // Answer 1: valid A record
            wire.extend_from_slice(&0xc00cu16.to_be_bytes());
            wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
            wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
            wire.extend_from_slice(&60u32.to_be_bytes());
            wire.extend_from_slice(&4u16.to_be_bytes());
            wire.extend_from_slice(&[198, 51, 100, 50]);

            // Answer 2: malformed RDATA of `rtype`
            wire.extend_from_slice(&0xc00cu16.to_be_bytes());
            wire.extend_from_slice(&rtype.to_be_bytes());
            wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
            wire.extend_from_slice(&60u32.to_be_bytes());
            let rdlen_pos = wire.len();
            wire.extend_from_slice(&0u16.to_be_bytes());
            let rdata_start = wire.len();
            let bad = build_bad_rdata(rdata_start);
            wire[rdlen_pos..rdlen_pos + 2].copy_from_slice(&(bad.len() as u16).to_be_bytes());
            wire.extend_from_slice(&bad);

            if append_rr3 {
                // Valid RR3 with a non-root owner name `[1]z[0]` so a truncated RDATA that
                // overruns `rdata_end` or a forward pointer landing on RR3's owner would parse
                // a valid name if bounds or backward-only checks were missing.
                wire.extend_from_slice(&[1, b'z', 0]);
                wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
                wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
                wire.extend_from_slice(&60u32.to_be_bytes());
                wire.extend_from_slice(&4u16.to_be_bytes());
                wire.extend_from_slice(&[198, 51, 100, 51]);
            }
            wire
        };

    let assert_servfail = |label: &str, wire: Vec<u8>| {
        assert!(
            matches!(DnsMessage::parse(&wire), Err(DnsError::MalformedMessage(_))),
            "{label}: DnsMessage::parse must fail"
        );
        let upstream = RawResponseUpstream { response: wire };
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
        let resp = DnsMessage::parse(&out.response_wire)
            .unwrap_or_else(|e| panic!("{label}: SERVFAIL reply must parse: {e}"));
        assert_eq!(resp.id, 0x4200, "{label}");
        assert_eq!(resp.rcode(), RCODE_SERVFAIL, "{label}");
        assert_eq!(resp.questions.len(), 1, "{label}");
        assert_eq!(resp.questions[0].name, "good.example.com", "{label}");
        assert!(resp.answers.is_empty(), "{label}");
        assert!(resp.authorities.is_empty(), "{label}");
        assert!(resp.additional.is_empty(), "{label}");
        assert!(
            out.learned_allowances.is_empty(),
            "{label}: nothing may be learned from a malformed answer"
        );
    };

    // Cover every distinct layout shape in RDATA_NAME_LAYOUTS:
    // (0,1,0): NS, CNAME, PTR, DNAME
    // (0,2,20): SOA
    // (0,2,0): MINFO, RP
    // (2,1,0): MX, AFSDB, RT, KX
    // (2,2,0): PX
    // (6,1,0): SRV
    let representatives: &[(u16, &str, usize, u8, usize)] = &[
        (DNS_TYPE_NS, "NS", 0, 1, 0),
        (DNS_TYPE_CNAME, "CNAME", 0, 1, 0),
        (DNS_TYPE_PTR, "PTR", 0, 1, 0),
        (DNS_TYPE_DNAME, "DNAME", 0, 1, 0),
        (DNS_TYPE_SOA, "SOA", 0, 2, 20),
        (DNS_TYPE_MINFO, "MINFO", 0, 2, 0),
        (DNS_TYPE_RP, "RP", 0, 2, 0),
        (DNS_TYPE_MX, "MX", 2, 1, 0),
        (DNS_TYPE_PX, "PX", 2, 2, 0),
        (DNS_TYPE_SRV, "SRV", 6, 1, 0),
        (DNS_TYPE_KX, "KX", 2, 1, 0),
    ];

    for &(rtype, name, prefix, name_count, suffix) in representatives {
        // (a) Truncated prefix (when prefix > 0)
        if prefix > 0 {
            let wire = make_reply(rtype, &|_| vec![0u8; prefix - 1], true);
            assert_servfail(&format!("{name}/truncated_prefix"), wire);
        }

        // (b) Truncated name (incomplete label inside rdata, even with RR3 following!)
        let wire = make_reply(
            rtype,
            &|_| {
                let mut v = vec![0u8; prefix];
                v.extend_from_slice(&[4, b'a', b'b']); // claims 4 bytes, only 2 present
                v
            },
            true,
        );
        assert_servfail(&format!("{name}/truncated_name_with_following_rr"), wire);

        // (c) Truncated 1-byte compression pointer at end of rdata (with RR3 following)
        let wire = make_reply(
            rtype,
            &|_| {
                let mut v = vec![0u8; prefix];
                v.push(0xc0);
                v
            },
            true,
        );
        assert_servfail(&format!("{name}/truncated_pointer_with_following_rr"), wire);

        // (d) Missing second name or truncated suffix
        if name_count == 2 {
            let wire = make_reply(
                rtype,
                &|_| {
                    let mut v = vec![0u8; prefix];
                    v.extend_from_slice(&[1, b'a', 0]); // only 1 name
                    v
                },
                true,
            );
            assert_servfail(&format!("{name}/missing_second_name"), wire);
        }
        if suffix > 0 {
            let wire = make_reply(
                rtype,
                &|_| {
                    let mut v = vec![0u8; prefix];
                    for _ in 0..name_count {
                        v.extend_from_slice(&[1, b'a', 0]);
                    }
                    v.extend_from_slice(&vec![0u8; suffix - 1]);
                    v
                },
                true,
            );
            assert_servfail(&format!("{name}/truncated_suffix"), wire);
        }

        // (e) Trailing byte after the last field (uncompressed)
        let wire = make_reply(
            rtype,
            &|_| {
                let mut v = vec![0u8; prefix];
                for _ in 0..name_count {
                    v.extend_from_slice(&[1, b'a', 0]);
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                v.push(0x00); // extra trailing byte
                v
            },
            false,
        );
        assert_servfail(&format!("{name}/trailing_byte_uncompressed"), wire);

        // (f) Trailing byte after a compressed name
        let wire = make_reply(
            rtype,
            &|_| {
                let mut v = vec![0u8; prefix];
                for _ in 0..name_count {
                    v.extend_from_slice(&0xc00cu16.to_be_bytes());
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                v.push(0x42);
                v
            },
            false,
        );
        assert_servfail(&format!("{name}/trailing_byte_compressed"), wire);

        // (g) Pointer past end of packet
        let wire = make_reply(
            rtype,
            &|_| {
                let mut v = vec![0u8; prefix];
                v.extend_from_slice(&0xc3ffu16.to_be_bytes());
                for _ in 1..name_count {
                    v.extend_from_slice(&[1, b'b', 0]);
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                v
            },
            false,
        );
        assert_servfail(&format!("{name}/pointer_past_end"), wire);

        // (h) Pointer into the 12-byte header (offset 0)
        let wire = make_reply(
            rtype,
            &|_| {
                let mut v = vec![0u8; prefix];
                v.extend_from_slice(&0xc000u16.to_be_bytes());
                for _ in 1..name_count {
                    v.extend_from_slice(&[1, b'b', 0]);
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                v
            },
            false,
        );
        assert_servfail(&format!("{name}/pointer_into_header"), wire);

        // (i) Self-pointer loop (points directly to itself)
        let wire = make_reply(
            rtype,
            &|rdata_start| {
                let mut v = vec![0u8; prefix];
                let ptr_off = rdata_start + v.len();
                v.extend_from_slice(&(0xc000u16 | ptr_off as u16).to_be_bytes());
                for _ in 1..name_count {
                    v.extend_from_slice(&[1, b'b', 0]);
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                v
            },
            false,
        );
        assert_servfail(&format!("{name}/self_pointer_loop"), wire);

        // (j) Backward loop into an earlier label of the same name (`[1]a` + ptr to `[1]a`)
        let wire = make_reply(
            rtype,
            &|rdata_start| {
                let mut v = vec![0u8; prefix];
                let label_off = rdata_start + v.len();
                v.extend_from_slice(&[1, b'a']);
                v.extend_from_slice(&(0xc000u16 | label_off as u16).to_be_bytes());
                for _ in 1..name_count {
                    v.extend_from_slice(&[1, b'b', 0]);
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                v
            },
            false,
        );
        assert_servfail(&format!("{name}/same_name_label_loop"), wire);

        // (k) Forward pointer into a later record (RR3's owner name `[1]z[0]`), with exact
        //     RDLENGTH so the message would parse cleanly if forward pointers were followed.
        let wire = make_reply(
            rtype,
            &|rdata_start| {
                let mut v = vec![0u8; prefix];
                let expected_rdlen = prefix + 2 + 3 * (name_count as usize - 1) + suffix;
                let rr3_owner_off = rdata_start + expected_rdlen;
                v.extend_from_slice(&(0xc000u16 | rr3_owner_off as u16).to_be_bytes());
                for _ in 1..name_count {
                    v.extend_from_slice(&[1, b'b', 0]);
                }
                v.extend_from_slice(&vec![0u8; suffix]);
                assert_eq!(v.len(), expected_rdlen);
                v
            },
            true,
        );
        assert_servfail(&format!("{name}/forward_pointer"), wire);

        // (k2) For 2-name layouts, forward pointer from name 1 to name 2 inside the same
        //      RDATA (also exact RDLENGTH, target < inline_end).
        if name_count == 2 {
            let wire = make_reply(
                rtype,
                &|rdata_start| {
                    let mut v = vec![0u8; prefix];
                    let name2_off = rdata_start + prefix + 2;
                    v.extend_from_slice(&(0xc000u16 | name2_off as u16).to_be_bytes());
                    v.extend_from_slice(&[1, b'b', 0]);
                    v.extend_from_slice(&vec![0u8; suffix]);
                    v
                },
                false,
            );
            assert_servfail(&format!("{name}/forward_pointer_within_rdata"), wire);
        }
    }

    // (l) Expanded RDATA name exceeding 255 wire octets via compression pointer -> SERVFAIL.
    {
        let l63_a = [b'a'; 63];
        let l63_b = [b'b'; 63];
        let l63_c = [b'c'; 63];
        let l63_d = [b'd'; 63];
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4200u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&3u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        encode_raw_labels(&mut wire, &[b"good", b"example", b"com"]);
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        // Answer 1: valid A
        wire.extend_from_slice(&0xc00cu16.to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&[198, 51, 100, 50]);
        // Answer 2: valid 193-octet owner name (`[63]a[63]b[63]c[0]`)
        let anchor_off = wire.len();
        encode_raw_labels(&mut wire, &[&l63_a, &l63_b, &l63_c]);
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&[198, 51, 100, 51]);
        // Answer 3: PTR whose RDATA is `[63]d` + ptr(anchor_off) -> 257 wire octets (> 255)
        wire.extend_from_slice(&0xc00cu16.to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&66u16.to_be_bytes());
        wire.push(63);
        wire.extend_from_slice(&l63_d);
        wire.extend_from_slice(&(0xc000u16 | anchor_off as u16).to_be_bytes());
        assert_servfail("PTR/expanded_name_over_255_octets", wire);
    }

    // (m) Malformed covered RDATA on the query path (inside a sandbox query's additional
    //     section) fails DnsMessage::parse -> FORMERR with id=0 and no question echoed,
    //     and nothing is forwarded upstream.
    {
        let mut bad_query = Vec::new();
        bad_query.extend_from_slice(&0x4201u16.to_be_bytes());
        bad_query.extend_from_slice(&0x0100u16.to_be_bytes());
        bad_query.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        bad_query.extend_from_slice(&0u16.to_be_bytes());
        bad_query.extend_from_slice(&0u16.to_be_bytes());
        bad_query.extend_from_slice(&1u16.to_be_bytes()); // ARCOUNT=1
        encode_raw_labels(&mut bad_query, &[b"good", b"example", b"com"]);
        bad_query.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        bad_query.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        // Additional: PTR with trailing byte
        bad_query.extend_from_slice(&0xc00cu16.to_be_bytes());
        bad_query.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        bad_query.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        bad_query.extend_from_slice(&0u32.to_be_bytes());
        bad_query.extend_from_slice(&4u16.to_be_bytes());
        bad_query.extend_from_slice(&[1, b'a', 0, 0x99]);

        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let out = proxy.handle_query(
            &bad_query,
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
        assert_eq!(resp.id, 0);
        assert_eq!(resp.rcode(), RCODE_FORMERR);
        assert!(resp.questions.is_empty());
        assert!(upstream.observed_queries().is_empty());
    }
}
