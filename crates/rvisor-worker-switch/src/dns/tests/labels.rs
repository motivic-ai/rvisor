use std::net::{IpAddr, Ipv4Addr};

use crate::address::AddressConfig;
use crate::location::{MeshNames, MeshSet};
use crate::policy::EgressPolicy;

use super::super::wire::*;
use super::*;

#[test]
fn cname_target_with_whitespace_first_label_relayed_and_learned_exact() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);
    let exact_ip = Ipv4Addr::new(198, 51, 100, 71);
    let decoy_ip = Ipv4Addr::new(198, 51, 100, 72);

    // Case 1: CNAME target `[" "][target][cdn][net]` (whitespace-only first label, compressed
    //         suffix pointing to `cdn.net` in an earlier/shared label) with an IN A owned by
    //         the exact name AND a decoy IN A owned by the trimmed name `target.cdn.net`.
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4301u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&3u16.to_be_bytes()); // ANCOUNT=3
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"good", b"example", b"com"]);
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Answer 1: good.example.com IN CNAME `[" "][target][cdn][net]`
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        let mut cname_target = Vec::new();
        encode_raw_labels(&mut cname_target, &[b" ", b"target", b"cdn", b"net"]);
        wire.extend_from_slice(&(cname_target.len() as u16).to_be_bytes());
        let cname_target_off = wire.len();
        let trimmed_off = cname_target_off + 2; // `[6]target[3]cdn[3]net[0]`
        wire.extend_from_slice(&cname_target);

        // Answer 2: exact target `[" "][target][cdn][net]` (compressed ptr) -> exact_ip
        wire.extend_from_slice(&(0xc000u16 | cname_target_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&exact_ip.octets());

        // Answer 3: trimmed decoy `target.cdn.net` (compressed ptr) -> decoy_ip
        wire.extend_from_slice(&(0xc000u16 | trimmed_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&decoy_ip.octets());

        let upstream = MockUpstreamResolver::new();
        upstream.add_raw_response("good.example.com", DNS_TYPE_A, wire);
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(0x4301, "good.example.com", DNS_TYPE_A);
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
            .expect("whitespace CNAME reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(reply.flags & 0x000f, RCODE_NOERROR);
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b" ", b"target", b"cdn", b"net"])]
        );
        assert_eq!(
            reply.answers[0].rdata_raw,
            b"\x01 \x06target\x03cdn\x03net\x00".as_slice()
        );
        assert_eq!(reply.answers[1].name, " .target.cdn.net");
        assert_eq!(reply.answers[2].name, "target.cdn.net");

        // Only exact_ip (matching `" .target.cdn.net"`) is learned, NOT decoy_ip!
        assert_eq!(out.learned_allowances.len(), 1);
        assert_eq!(out.learned_allowances[0].dst_ip, IpAddr::V4(exact_ip));
        assert_eq!(out.learned_allowances[0].domain, "good.example.com");
    }

    // Case 2: CNAME target `[" target"][cdn][net]` (leading space inside first label)
    //         relayed verbatim; only exact target's A record is learned, not `target.cdn.net`.
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4302u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&3u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"good", b"example", b"com"]);
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_CNAME.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        let mut cname_target = Vec::new();
        encode_raw_labels(&mut cname_target, &[b" target", b"cdn", b"net"]);
        wire.extend_from_slice(&(cname_target.len() as u16).to_be_bytes());
        let cname_target_off = wire.len();
        wire.extend_from_slice(&cname_target);

        // Answer 2: exact `" target.cdn.net"` -> exact_ip
        wire.extend_from_slice(&(0xc000u16 | cname_target_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&exact_ip.octets());

        // Answer 3: trimmed decoy `"target.cdn.net"` -> decoy_ip
        encode_raw_labels(&mut wire, &[b"target", b"cdn", b"net"]);
        wire.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&4u16.to_be_bytes());
        wire.extend_from_slice(&decoy_ip.octets());

        let upstream = MockUpstreamResolver::new();
        upstream.add_raw_response("good.example.com", DNS_TYPE_A, wire);
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(0x4302, "good.example.com", DNS_TYPE_A);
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
            .expect("leading-space CNAME reply must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![wire_labels(&[b" target", b"cdn", b"net"])]
        );
        assert_eq!(out.learned_allowances.len(), 1);
        assert_eq!(out.learned_allowances[0].dst_ip, IpAddr::V4(exact_ip));
    }
}

#[test]
fn rdata_names_with_dotted_non_utf8_and_mixed_case_labels_relayed_intact() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);

    // 1. Negative answers (NXDOMAIN and NODATA) whose authority SOA has:
    //    - MNAME = `NS1.Example.COM` (mixed case, preserved verbatim)
    //    - RNAME = `[10]first.last` (ONE label containing `.`, RFC 1035 §8) followed by
    //      `example.com`, both compressed and uncompressed, plus 20 timer bytes.
    let mut timers = [0u8; 20];
    timers[0..4].copy_from_slice(&2_026_120_101u32.to_be_bytes());
    timers[4..8].copy_from_slice(&3600u32.to_be_bytes());
    timers[8..12].copy_from_slice(&600u32.to_be_bytes());
    timers[12..16].copy_from_slice(&86400u32.to_be_bytes());
    timers[16..20].copy_from_slice(&300u32.to_be_bytes());

    for (label, rcode, qname, qtype, compressed) in [
        (
            "nxdomain_compressed",
            RCODE_NXDOMAIN,
            "missing.example.com",
            DNS_TYPE_A,
            true,
        ),
        (
            "nxdomain_uncompressed",
            RCODE_NXDOMAIN,
            "missing.example.com",
            DNS_TYPE_A,
            false,
        ),
        (
            "nodata_compressed",
            RCODE_NOERROR,
            "v4only.example.com",
            DNS_TYPE_AAAA,
            true,
        ),
        (
            "nodata_uncompressed",
            RCODE_NOERROR,
            "v4only.example.com",
            DNS_TYPE_AAAA,
            false,
        ),
    ] {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4401u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | rcode).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        wire.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0
        wire.extend_from_slice(&1u16.to_be_bytes()); // NSCOUNT=1
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_dns_name(&mut wire, qname);
        let first_label_len = qname.split('.').next().unwrap().len();
        let example_off = qname_off + 1 + first_label_len;
        wire.extend_from_slice(&qtype.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        // Authority 1: SOA for example.com
        if compressed {
            wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        } else {
            encode_raw_labels(&mut wire, &[b"example", b"com"]);
        }
        wire.extend_from_slice(&DNS_TYPE_SOA.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&300u32.to_be_bytes());
        let rdlen_pos = wire.len();
        wire.extend_from_slice(&0u16.to_be_bytes());
        let rstart = wire.len();

        // Build exact expected uncompressed SOA RDATA for what upstream sent.
        // Note: in the compressed variant the pointer points to lowercase `example.com` in
        // QNAME, whereas in the uncompressed variant we test mixed-case `NS1.Example.COM`
        // directly.
        let mut expected_soa_rdata = Vec::new();
        if compressed {
            wire.push(3);
            wire.extend_from_slice(b"NS1");
            wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
            wire.push(10);
            wire.extend_from_slice(b"first.last");
            wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());

            encode_raw_labels(&mut expected_soa_rdata, &[b"NS1", b"example", b"com"]);
            encode_raw_labels(
                &mut expected_soa_rdata,
                &[b"first.last", b"example", b"com"],
            );
        } else {
            encode_raw_labels(&mut wire, &[b"NS1", b"Example", b"COM"]);
            encode_raw_labels(&mut wire, &[b"first.last", b"example", b"com"]);

            encode_raw_labels(&mut expected_soa_rdata, &[b"NS1", b"Example", b"COM"]);
            encode_raw_labels(
                &mut expected_soa_rdata,
                &[b"first.last", b"example", b"com"],
            );
        }
        wire.extend_from_slice(&timers);
        expected_soa_rdata.extend_from_slice(&timers);
        let rdlen = (wire.len() - rstart) as u16;
        wire[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());

        let up = strict_parse_dns_message(&wire)
            .unwrap_or_else(|e| panic!("{label}: upstream wire must parse strictly: {e}"));
        assert_eq!(up.saw_compression_pointer, compressed, "{label}");

        let upstream = RawResponseUpstream { response: wire };
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(0x4401, qname, qtype);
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
            .unwrap_or_else(|e| panic!("{label}: sandbox reply must parse strictly: {e}"));
        assert!(!reply.saw_compression_pointer, "{label}");
        assert_eq!(reply.id, 0x4401, "{label}");
        assert_eq!(reply.flags & 0x000f, rcode, "{label}");
        assert!(reply.answers.is_empty(), "{label}");
        assert_eq!(reply.authorities.len(), 1, "{label}");
        assert_eq!(reply.authorities[0].name, "example.com", "{label}");
        assert_eq!(
            reply.authorities[0].rdata_raw, expected_soa_rdata,
            "{label}: SOA RDATA must match upstream uncompressed bytes verbatim"
        );
        assert_eq!(
            reply.authorities[0].rdata_names, up.authorities[0].rdata_names,
            "{label}"
        );
    }

    // 2. PTR whose RDATA has a label with `.` and a label with a non-UTF-8 byte (0xff),
    //    followed by a compressed suffix pointing into QNAME.
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4402u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"_ipp", b"_tcp", b"example", b"com"]);
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&120u32.to_be_bytes());
        let rdlen_pos = wire.len();
        wire.extend_from_slice(&0u16.to_be_bytes());
        let rstart = wire.len();
        let dotted_label = b"My Printer.v2";
        let non_utf8_label = b"raw\xfflabel";
        wire.push(dotted_label.len() as u8);
        wire.extend_from_slice(dotted_label);
        wire.push(non_utf8_label.len() as u8);
        wire.extend_from_slice(non_utf8_label);
        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        let rdlen = (wire.len() - rstart) as u16;
        wire[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());

        let expected_ptr_wire = wire_labels(&[
            dotted_label,
            non_utf8_label,
            b"_ipp",
            b"_tcp",
            b"example",
            b"com",
        ]);

        let upstream = RawResponseUpstream { response: wire };
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(0x4402, "_ipp._tcp.example.com", DNS_TYPE_PTR);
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
            .expect("PTR with dotted and non-UTF-8 labels must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(reply.flags & 0x000f, RCODE_NOERROR);
        assert_eq!(reply.answers.len(), 1);
        assert_eq!(reply.answers[0].rdata_raw, expected_ptr_wire);
        assert_eq!(reply.answers[0].rdata_names, vec![expected_ptr_wire]);
    }

    // 3. RP record (RFC 1183 §2.2: mbox-dname + txt-dname) with dotted mailbox local-part,
    //    non-UTF-8 byte, mixed case, and compression pointers into QNAME.
    {
        let mut wire = Vec::new();
        wire.extend_from_slice(&0x4403u16.to_be_bytes());
        wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&1u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());

        let qname_off = wire.len();
        encode_raw_labels(&mut wire, &[b"host", b"example", b"com"]);
        let example_off = qname_off + 5;
        wire.extend_from_slice(&DNS_TYPE_RP.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        wire.extend_from_slice(&(0xc000u16 | qname_off as u16).to_be_bytes());
        wire.extend_from_slice(&DNS_TYPE_RP.to_be_bytes());
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&300u32.to_be_bytes());
        let rdlen_pos = wire.len();
        wire.extend_from_slice(&0u16.to_be_bytes());
        let rstart = wire.len();
        // mbox-dname: `[9]ops.admin` + ptr(example.com)
        let mbox_label = b"ops.admin";
        wire.push(mbox_label.len() as u8);
        wire.extend_from_slice(mbox_label);
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        // txt-dname: `[9]Info.TXT\xff` + ptr(example.com)
        let txt_label = b"Info.TXT\xff";
        wire.push(txt_label.len() as u8);
        wire.extend_from_slice(txt_label);
        wire.extend_from_slice(&(0xc000u16 | example_off as u16).to_be_bytes());
        let rdlen = (wire.len() - rstart) as u16;
        wire[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());

        let expected_mbox = wire_labels(&[mbox_label, b"example", b"com"]);
        let expected_txt = wire_labels(&[txt_label, b"example", b"com"]);
        let mut expected_rp_rdata = Vec::new();
        expected_rp_rdata.extend_from_slice(&expected_mbox);
        expected_rp_rdata.extend_from_slice(&expected_txt);

        let upstream = RawResponseUpstream { response: wire };
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(0x4403, "host.example.com", DNS_TYPE_RP);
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
            .expect("RP with dotted and non-UTF-8 labels must parse strictly");
        assert!(!reply.saw_compression_pointer);
        assert_eq!(reply.flags & 0x000f, RCODE_NOERROR);
        assert_eq!(reply.answers.len(), 1);
        assert_eq!(reply.answers[0].rdata_raw, expected_rp_rdata);
        assert_eq!(
            reply.answers[0].rdata_names,
            vec![expected_mbox, expected_txt]
        );
    }

    // 4. Documented CNAME asymmetry: CNAME still uses the dotted-string decoder, so a
    //    non-UTF-8 CNAME target returns SERVFAIL while a mixed-case CNAME is lower-cased.
    {
        let mut bad_cname_rdata = Vec::new();
        encode_raw_labels(
            &mut bad_cname_rdata,
            &[b"raw\xfftarget", b"example", b"com"],
        );
        let bad_wire = build_raw_dns_response_single_answer(
            0x4404,
            &[b"api", b"example", b"com"],
            DNS_TYPE_A,
            &[b"api", b"example", b"com"],
            DNS_TYPE_CNAME,
            &bad_cname_rdata,
        );
        assert!(matches!(
            DnsMessage::parse(&bad_wire),
            Err(DnsError::MalformedMessage(_))
        ));
        let upstream = RawResponseUpstream { response: bad_wire };
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(0x4404, "api.example.com", DNS_TYPE_A);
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
        assert_eq!(resp.id, 0x4404);
        assert_eq!(resp.rcode(), RCODE_SERVFAIL);
        assert!(out.learned_allowances.is_empty());

        let mut mixed_cname_rdata = Vec::new();
        encode_raw_labels(
            &mut mixed_cname_rdata,
            &[b"Target", b"CDN", b"Example", b"COM"],
        );
        let mixed_wire = build_raw_dns_response_single_answer(
            0x4405,
            &[b"api", b"example", b"com"],
            DNS_TYPE_A,
            &[b"api", b"example", b"com"],
            DNS_TYPE_CNAME,
            &mixed_cname_rdata,
        );
        let upstream_mixed = RawResponseUpstream {
            response: mixed_wire,
        };
        let proxy_mixed = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream_mixed,
        };
        let q_mixed = build_dns_query(0x4405, "api.example.com", DNS_TYPE_A);
        let out_mixed = proxy_mixed.handle_query(
            &q_mixed,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            |_| None,
        );
        let reply_mixed = strict_parse_dns_message(&out_mixed.response_wire)
            .expect("mixed-case CNAME reply must parse strictly");
        assert!(!reply_mixed.saw_compression_pointer);
        assert_eq!(
            reply_mixed.answers[0].rdata_names,
            vec![wire_labels(&[b"target", b"cdn", b"example", b"com"])]
        );
    }
}
