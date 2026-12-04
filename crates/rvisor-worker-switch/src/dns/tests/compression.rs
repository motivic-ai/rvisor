use std::collections::{HashMap, HashSet};

use crate::address::AddressConfig;
use crate::location::{MeshNames, MeshSet};
use crate::policy::EgressPolicy;

use super::super::wire::*;
use super::*;

fn split_uncompressed_wire_labels(buf: &[u8], cur: &mut usize) -> Vec<Vec<u8>> {
    let mut labels = Vec::new();
    loop {
        let len = buf[*cur] as usize;
        *cur += 1;
        if len == 0 {
            break;
        }
        assert_eq!(len & 0xc0, 0, "expected uncompressed wire label");
        labels.push(buf[*cur..*cur + len].to_vec());
        *cur += len;
    }
    labels
}

fn write_compressed_wire_labels(
    out: &mut Vec<u8>,
    labels: &[Vec<u8>],
    suffix_offsets: &mut HashMap<Vec<u8>, usize>,
    ptrs_emitted: &mut usize,
) {
    if labels.is_empty() {
        out.push(0);
        return;
    }
    let mut local_new: Vec<(Vec<u8>, usize)> = Vec::new();
    let mut compressed = false;
    for i in 0..labels.len() {
        let mut key = Vec::new();
        for lbl in &labels[i..] {
            key.push(lbl.len() as u8);
            for &b in lbl {
                key.push(b.to_ascii_lowercase());
            }
        }
        key.push(0);
        if let Some(&target_off) = suffix_offsets.get(&key) {
            out.extend_from_slice(&(0xc000u16 | target_off as u16).to_be_bytes());
            *ptrs_emitted += 1;
            compressed = true;
            break;
        }
        if out.len() <= 0x3fff {
            local_new.push((key, out.len()));
        }
        out.push(labels[i].len() as u8);
        out.extend_from_slice(&labels[i]);
    }
    if !compressed {
        out.push(0);
    }
    for (key, off) in local_new {
        suffix_offsets.entry(key).or_insert(off);
    }
}

fn dotted_to_label_vecs(name: &str) -> Vec<Vec<u8>> {
    if name.is_empty() {
        Vec::new()
    } else {
        name.split('.').map(|s| s.as_bytes().to_vec()).collect()
    }
}

fn encode_dns_message_compressed(msg: &DnsMessage) -> (Vec<u8>, HashMap<u16, usize>) {
    let mut out = Vec::with_capacity(256);
    let mut suffix_offsets: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut owner_ptrs = 0usize;
    let mut per_type_rdata_ptrs: HashMap<u16, usize> = HashMap::new();

    out.extend_from_slice(&msg.id.to_be_bytes());
    out.extend_from_slice(&msg.flags.to_be_bytes());
    out.extend_from_slice(&(msg.questions.len() as u16).to_be_bytes());
    out.extend_from_slice(&(msg.answers.len() as u16).to_be_bytes());
    out.extend_from_slice(&(msg.authorities.len() as u16).to_be_bytes());
    out.extend_from_slice(&(msg.additional.len() as u16).to_be_bytes());

    for q in &msg.questions {
        let labels = dotted_to_label_vecs(&q.name);
        write_compressed_wire_labels(&mut out, &labels, &mut suffix_offsets, &mut owner_ptrs);
        out.extend_from_slice(&q.qtype.to_be_bytes());
        out.extend_from_slice(&q.qclass.to_be_bytes());
    }

    for rr in msg
        .answers
        .iter()
        .chain(msg.authorities.iter())
        .chain(msg.additional.iter())
    {
        let owner_labels = dotted_to_label_vecs(&rr.name);
        write_compressed_wire_labels(
            &mut out,
            &owner_labels,
            &mut suffix_offsets,
            &mut owner_ptrs,
        );
        out.extend_from_slice(&rr.rtype.to_be_bytes());
        out.extend_from_slice(&rr.rclass.to_be_bytes());
        out.extend_from_slice(&rr.ttl.to_be_bytes());
        let rdlen_pos = out.len();
        out.extend_from_slice(&0u16.to_be_bytes());
        let rdata_start = out.len();

        if let Some((prefix_bytes, name_count, suffix_bytes)) = strict_rdata_layout(rr.rtype) {
            let mut cur = 0usize;
            out.extend_from_slice(&rr.rdata[..prefix_bytes]);
            cur += prefix_bytes;
            let ptr_counter = per_type_rdata_ptrs.entry(rr.rtype).or_insert(0);
            for _ in 0..name_count {
                let labels = split_uncompressed_wire_labels(&rr.rdata, &mut cur);
                write_compressed_wire_labels(&mut out, &labels, &mut suffix_offsets, ptr_counter);
            }
            out.extend_from_slice(&rr.rdata[cur..cur + suffix_bytes]);
            assert_eq!(cur + suffix_bytes, rr.rdata.len());
        } else {
            out.extend_from_slice(&rr.rdata);
        }

        let rdlen = (out.len() - rdata_start) as u16;
        out[rdlen_pos..rdlen_pos + 2].copy_from_slice(&rdlen.to_be_bytes());
    }

    (out, per_type_rdata_ptrs)
}

#[test]
fn property_compressed_rdata_round_trip_and_no_pointers_in_reply() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com"]);

    let mut rng: u64 = 0x5eed_cafe_1234_5678;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let owner_name_pool: &[&str] = &[
        "",
        "example.com",
        "api.example.com",
        "mail.example.com",
        "ns1.example.com",
        "ns2.example.com",
        "sub.api.example.com",
        "deep.sub.api.example.com",
        "svc.cdn.net",
        "edge.svc.cdn.net",
        " .spaced.example.com",
        "My Host.example.com",
        "ApI.ExAmPlE.CoM",
    ];

    // Extra raw wire label sequences (containing literal `.`, non-UTF-8 bytes, and mixed
    // case) generated inside non-CNAME RDATA only, never in owner names or CNAME targets.
    let raw_rdata_name_pool: &[&[&[u8]]] = &[
        &[b"first.last", b"example", b"com"],
        &[b"My Printer.v2", b"svc", b"cdn", b"net"],
        &[b"raw\xfflabel", b"example", b"com"],
        &[b"bin\x80\xfe", b"api", b"example", b"com"],
        &[b"Ops.Admin\xff", b"ExAmPlE", b"CoM"],
    ];

    // All 18 covered types plus raw types (A, AAAA, TXT, unknown type 65001).
    let covered_types: Vec<u16> = RDATA_NAME_LAYOUTS.iter().map(|l| l.rtype).collect();
    let mut per_type_rdata_ptrs: HashMap<u16, usize> = HashMap::new();
    let mut covered_type_hits: HashSet<u16> = HashSet::new();
    let mut dotted_rdata_labels_seen = 0usize;
    let mut non_utf8_rdata_labels_seen = 0usize;

    for iter in 0..500u16 {
        let pick_owner = |next_u64: &mut dyn FnMut() -> u64| -> String {
            let idx = (next_u64() as usize) % owner_name_pool.len();
            owner_name_pool[idx].to_owned()
        };

        let mut make_rr = |next_u64: &mut dyn FnMut() -> u64| -> DnsRecord {
            let owner = pick_owner(next_u64);
            let ttl = (next_u64() as u32) % 3600;
            let rclass = if next_u64().is_multiple_of(8) {
                3
            } else {
                DNS_CLASS_IN
            };
            let roll = next_u64() % 24;
            if (roll as usize) < covered_types.len() {
                let rtype = covered_types[roll as usize];
                covered_type_hits.insert(rtype);
                let layout = rdata_name_layout(rtype).unwrap();
                let mut rdata = Vec::new();
                for _ in 0..layout.prefix_bytes {
                    rdata.push((next_u64() & 0xff) as u8);
                }
                for _ in 0..layout.name_count {
                    if rtype != DNS_TYPE_CNAME && next_u64().is_multiple_of(3) {
                        let idx = (next_u64() as usize) % raw_rdata_name_pool.len();
                        let labels = raw_rdata_name_pool[idx];
                        if labels.iter().any(|l| l.contains(&b'.')) {
                            dotted_rdata_labels_seen += 1;
                        }
                        if labels.iter().any(|l| core::str::from_utf8(l).is_err()) {
                            non_utf8_rdata_labels_seen += 1;
                        }
                        encode_raw_labels(&mut rdata, labels);
                    } else {
                        let target = pick_owner(next_u64);
                        encode_dns_name(&mut rdata, &target);
                    }
                }
                for _ in 0..layout.suffix_bytes {
                    rdata.push((next_u64() & 0xff) as u8);
                }
                DnsRecord {
                    name: owner,
                    rtype,
                    rclass,
                    ttl,
                    rdata,
                }
            } else {
                match roll % 4 {
                    0 => DnsRecord {
                        name: owner,
                        rtype: DNS_TYPE_A,
                        rclass,
                        ttl,
                        rdata: vec![198, 51, 100, (next_u64() & 0xff) as u8],
                    },
                    1 => DnsRecord {
                        name: owner,
                        rtype: DNS_TYPE_AAAA,
                        rclass,
                        ttl,
                        rdata: vec![
                            0x20,
                            0x01,
                            0x0d,
                            0xb8,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            (next_u64() & 0xff) as u8,
                        ],
                    },
                    2 => DnsRecord {
                        name: owner,
                        rtype: 16, // TXT (raw)
                        rclass,
                        ttl,
                        rdata: vec![4, b't', b'e', b's', b't'],
                    },
                    _ => DnsRecord {
                        name: owner,
                        rtype: 65001, // unknown type (RFC 3597: stays raw)
                        rclass,
                        ttl,
                        rdata: vec![0xc0, 0x0c, 0xde, 0xad],
                    },
                }
            }
        };

        let qtype = covered_types[(next_u64() as usize) % covered_types.len()];
        let rcode = if next_u64().is_multiple_of(5) {
            RCODE_NXDOMAIN
        } else {
            RCODE_NOERROR
        };
        let an_n = ((next_u64() % 4) + 1) as usize;
        let ns_n = (next_u64() % 3) as usize;
        let ar_n = (next_u64() % 3) as usize;

        let mut answers = Vec::with_capacity(an_n);
        for _ in 0..an_n {
            answers.push(make_rr(&mut next_u64));
        }
        let mut authorities = Vec::with_capacity(ns_n);
        for _ in 0..ns_n {
            authorities.push(make_rr(&mut next_u64));
        }
        let mut additional = Vec::with_capacity(ar_n);
        for _ in 0..ar_n {
            additional.push(make_rr(&mut next_u64));
        }

        let id = 0x5000u16.wrapping_add(iter);
        let msg = DnsMessage {
            id,
            flags: 0x8180 | rcode,
            questions: vec![DnsQuestion {
                name: "api.example.com".into(),
                qtype,
                qclass: DNS_CLASS_IN,
            }],
            answers,
            authorities,
            additional,
        };

        let (compressed_wire, iter_ptrs) = encode_dns_message_compressed(&msg);
        for (rtype, count) in iter_ptrs {
            *per_type_rdata_ptrs.entry(rtype).or_insert(0) += count;
        }

        let strict_up = strict_parse_dns_message(&compressed_wire)
            .unwrap_or_else(|e| panic!("iter {iter}: compressed upstream invalid: {e}"));

        // Round-trip invariant: parse(encode(parse(bytes))) == parse(bytes),
        // and encode() never emits a compression pointer.
        let parsed1 = DnsMessage::parse(&compressed_wire)
            .unwrap_or_else(|e| panic!("iter {iter}: parse failed: {e}"));
        let reencoded = parsed1.encode();
        let parsed2 = DnsMessage::parse(&reencoded)
            .unwrap_or_else(|e| panic!("iter {iter}: re-parse failed: {e}"));
        assert_eq!(parsed2, parsed1, "iter {iter}: round-trip mismatch");

        let strict_re = strict_parse_dns_message(&reencoded)
            .unwrap_or_else(|e| panic!("iter {iter}: strict parse of reencoded failed: {e}"));
        assert!(
            !strict_re.saw_compression_pointer,
            "iter {iter}: encode() emitted a compression pointer"
        );

        // Through DnsProxy::handle_query -> sandbox reply has no compression pointers,
        // preserves CNAME targets lowercased, and preserves every other covered RDATA name
        // verbatim byte-for-byte (including `.`, non-UTF-8 bytes, and original case).
        let upstream = MockUpstreamResolver::new();
        upstream.add_raw_response("api.example.com", qtype, compressed_wire);
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let q = build_dns_query(id, "api.example.com", qtype);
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
        let strict_reply = strict_parse_dns_message(&out.response_wire)
            .unwrap_or_else(|e| panic!("iter {iter}: proxy reply failed strict parse: {e}"));
        assert!(
            !strict_reply.saw_compression_pointer,
            "iter {iter}: proxy reply contained a compression pointer"
        );
        assert_eq!(strict_reply.id, strict_up.id);
        assert_eq!(strict_reply.flags, strict_up.flags);
        assert_eq!(strict_reply.questions, strict_up.questions);
        let expected_from_up = |rrs: &[StrictParsedRr]| -> Vec<(String, u16, u16, Vec<Vec<u8>>)> {
            rrs.iter()
                .map(|r| {
                    let names = if r.rtype == DNS_TYPE_CNAME {
                        r.rdata_names
                            .iter()
                            .map(|w| ascii_lowercase_wire_name(w))
                            .collect()
                    } else {
                        r.rdata_names.clone()
                    };
                    (r.name.clone(), r.rtype, r.rclass, names)
                })
                .collect()
        };
        let actual_from_reply = |rrs: &[StrictParsedRr]| -> Vec<(String, u16, u16, Vec<Vec<u8>>)> {
            rrs.iter()
                .map(|r| (r.name.clone(), r.rtype, r.rclass, r.rdata_names.clone()))
                .collect()
        };
        assert_eq!(
            actual_from_reply(&strict_reply.answers),
            expected_from_up(&strict_up.answers),
            "iter {iter}: answers mismatch"
        );
        assert_eq!(
            actual_from_reply(&strict_reply.authorities),
            expected_from_up(&strict_up.authorities),
            "iter {iter}: authorities mismatch"
        );
        assert_eq!(
            actual_from_reply(&strict_reply.additional),
            expected_from_up(&strict_up.additional),
            "iter {iter}: additional mismatch"
        );
    }

    let total_rdata_ptrs: usize = per_type_rdata_ptrs.values().sum();
    assert!(
        total_rdata_ptrs > 500,
        "expected hundreds of compressed RDATA pointers, got {total_rdata_ptrs}"
    );
    assert_eq!(
        covered_type_hits.len(),
        RDATA_NAME_LAYOUTS.len(),
        "every covered RR type must be exercised"
    );
    for layout in RDATA_NAME_LAYOUTS {
        let count = per_type_rdata_ptrs.get(&layout.rtype).copied().unwrap_or(0);
        assert!(
            count > 0,
            "covered RR type {} must emit at least one RDATA compression pointer",
            layout.rtype
        );
    }
    assert!(
        dotted_rdata_labels_seen > 0,
        "property generator must produce dotted labels in RDATA"
    );
    assert!(
        non_utf8_rdata_labels_seen > 0,
        "property generator must produce non-UTF-8 labels in RDATA"
    );
}

#[test]
fn encode_dns_name_exact_and_decode_round_trip_property() {
    // 1. Explicit edge cases: single-space label, whitespace-padded label, 63-byte label,
    //    root `""`, and 253-byte name (255 wire octets).
    let mut wire = Vec::new();
    encode_dns_name(&mut wire, " ");
    assert_eq!(wire, vec![1, b' ', 0]);
    let mut cur = 0;
    assert_eq!(decode_dns_name(&wire, &mut cur).unwrap(), " ");
    assert_eq!(cur, wire.len());

    wire.clear();
    encode_dns_name(&mut wire, " .evil.example.com");
    assert_eq!(wire, b"\x01 \x04evil\x07example\x03com\x00".as_slice());
    cur = 0;
    assert_eq!(
        decode_dns_name(&wire, &mut cur).unwrap(),
        " .evil.example.com"
    );

    wire.clear();
    encode_dns_name(&mut wire, " host .example.com");
    assert_eq!(wire, b"\x06 host \x07example\x03com\x00".as_slice());
    cur = 0;
    assert_eq!(
        decode_dns_name(&wire, &mut cur).unwrap(),
        " host .example.com"
    );

    let label63 = "a".repeat(63);
    wire.clear();
    encode_dns_name(&mut wire, &label63);
    assert_eq!(wire.len(), 65);
    assert_eq!(wire[0], 63);
    assert_eq!(&wire[1..64], label63.as_bytes());
    assert_eq!(wire[64], 0);
    cur = 0;
    assert_eq!(decode_dns_name(&wire, &mut cur).unwrap(), label63);

    wire.clear();
    encode_dns_name(&mut wire, "");
    assert_eq!(wire, vec![0]);
    cur = 0;
    assert_eq!(decode_dns_name(&wire, &mut cur).unwrap(), "");

    let name253 = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    assert_eq!(name253.len(), 253);
    wire.clear();
    encode_dns_name(&mut wire, &name253);
    assert_eq!(wire.len(), 255);
    cur = 0;
    assert_eq!(decode_dns_name(&wire, &mut cur).unwrap(), name253);
    assert_eq!(cur, 255);

    // 2. Property test over generated label sets covering all ASCII bytes 0x00..=0x7f
    //    except '.' (0x2e), plus UTF-8 multi-byte labels:
    //    - Every wire encoding that `decode_dns_name` accepts satisfies
    //      `decode(encode(decoded)) == decoded` and `encode(decoded)` matches exact raw labels
    //      (with ASCII lowercased).
    //    - Every lowercase label set satisfies `decode(encode(name)) == name`.
    let mut rng: u64 = 0x1234_5678_9abc_def0;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    // Allowed ASCII bytes: 0x00..=0x7f excluding b'.' (0x2e)
    let ascii_no_dot: Vec<u8> = (0x00u8..=0x7fu8).filter(|&b| b != b'.').collect();
    let mut seen_bytes: [bool; 128] = [false; 128];

    for iter in 0..1000usize {
        let label_count = if iter == 0 {
            0
        } else {
            ((next_u64() % 8) + 1) as usize
        };
        let mut raw_wire = Vec::new();
        let mut expected_lower_labels: Vec<String> = Vec::new();
        let mut wire_len = 0usize;

        for _ in 0..label_count {
            // Remaining wire budget excluding 1 byte for terminating 0x00 and 1 byte for len.
            let max_l = MAX_DNS_WIRE_NAME_LEN.saturating_sub(wire_len + 2).min(63);
            if max_l == 0 {
                break;
            }
            let l = match next_u64() % 10 {
                0 => 1,
                1 => max_l,
                _ => ((next_u64() as usize) % max_l) + 1,
            };
            let mut label_bytes = Vec::with_capacity(l);
            if next_u64().is_multiple_of(16) && l >= 2 {
                // Mix in valid UTF-8 multi-byte codepoints (é = C3 A9, NBSP = C2 A0).
                let utf8_sample = if next_u64().is_multiple_of(2) {
                    "é"
                } else {
                    "\u{00a0}"
                };
                label_bytes.extend_from_slice(utf8_sample.as_bytes());
            } else {
                for _ in 0..l {
                    let b = ascii_no_dot[(next_u64() as usize) % ascii_no_dot.len()];
                    seen_bytes[b as usize] = true;
                    label_bytes.push(b);
                }
            }
            raw_wire.push(label_bytes.len() as u8);
            raw_wire.extend_from_slice(&label_bytes);
            wire_len += 1 + label_bytes.len();
            let s = core::str::from_utf8(&label_bytes)
                .unwrap()
                .to_ascii_lowercase();
            expected_lower_labels.push(s);
        }
        raw_wire.push(0);

        let mut c1 = 0usize;
        let decoded = decode_dns_name(&raw_wire, &mut c1)
            .unwrap_or_else(|e| panic!("iter {iter}: decode_dns_name failed: {e}"));
        assert_eq!(c1, raw_wire.len());
        assert_eq!(decoded, expected_lower_labels.join("."));

        let mut reencoded = Vec::new();
        encode_dns_name(&mut reencoded, &decoded);

        // Re-encoded wire must equal exact lowercased labels, byte for byte.
        let mut expected_wire = Vec::new();
        for lbl in &expected_lower_labels {
            expected_wire.push(lbl.len() as u8);
            expected_wire.extend_from_slice(lbl.as_bytes());
        }
        expected_wire.push(0);
        assert_eq!(
            reencoded, expected_wire,
            "iter {iter}: encode_dns_name mismatch"
        );

        let mut c2 = 0usize;
        let decoded2 = decode_dns_name(&reencoded, &mut c2)
            .unwrap_or_else(|e| panic!("iter {iter}: second decode failed: {e}"));
        assert_eq!(c2, reencoded.len());
        assert_eq!(
            decoded2, decoded,
            "iter {iter}: decode(encode(name)) != name"
        );
    }

    // Verify every byte 0x00..=0x7f except b'.' was actually exercised.
    for b in 0x00u8..=0x7fu8 {
        if b == b'.' {
            assert!(!seen_bytes[b as usize]);
        } else {
            assert!(seen_bytes[b as usize], "byte 0x{b:02x} was not exercised");
        }
    }
}

#[test]
fn query_with_forward_or_header_pointer_qname_returns_formerr_without_upstream() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["*.example.com", "a"]);

    // 1. Sandbox query whose QNAME is a forward pointer (0xc0 0x12) pointing to a valid
    //    owner name in an additional record right after the question. If forward pointers
    //    were followed, this would parse cleanly as a query for `good.example.com`.
    {
        let mut query = Vec::new();
        query.extend_from_slice(&0x4501u16.to_be_bytes());
        query.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
        query.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        query.extend_from_slice(&0u16.to_be_bytes());
        query.extend_from_slice(&0u16.to_be_bytes());
        query.extend_from_slice(&1u16.to_be_bytes()); // ARCOUNT=1
        // Question at offset 12: QNAME is 2-byte pointer to offset 18 (Additional 1's owner).
        let target_off = 12usize + 2 + 4;
        assert_eq!(target_off, 18);
        query.extend_from_slice(&(0xc000u16 | target_off as u16).to_be_bytes());
        query.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        query.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        assert_eq!(query.len(), target_off);
        // Additional 1: valid TXT record owned by `good.example.com`
        encode_raw_labels(&mut query, &[b"good", b"example", b"com"]);
        query.extend_from_slice(&16u16.to_be_bytes()); // TXT
        query.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        query.extend_from_slice(&0u32.to_be_bytes());
        query.extend_from_slice(&0u16.to_be_bytes());

        assert!(matches!(
            DnsMessage::parse(&query),
            Err(DnsError::MalformedMessage(_))
        ));
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let out = proxy.handle_query(
            &query,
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

    // 2. Sandbox query whose QNAME is a pointer into the 12-byte header (0xc0 0x00).
    //    Header bytes 0..3 are `[1, b'a', 0]` (id = 0x0161, flags = 0x0000), so offset 0
    //    would decode as the valid domain name `"a"` if header pointers were followed.
    {
        let mut query = Vec::new();
        query.extend_from_slice(&[1, b'a']); // id = 0x0161 -> label [1]a
        query.extend_from_slice(&0x0000u16.to_be_bytes()); // flags -> terminating [0]
        query.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
        query.extend_from_slice(&0u16.to_be_bytes());
        query.extend_from_slice(&0u16.to_be_bytes());
        query.extend_from_slice(&0u16.to_be_bytes());
        // Question at offset 12: QNAME points to offset 0 inside the header.
        query.extend_from_slice(&0xc000u16.to_be_bytes());
        query.extend_from_slice(&DNS_TYPE_A.to_be_bytes());
        query.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

        assert!(matches!(
            DnsMessage::parse(&query),
            Err(DnsError::MalformedMessage(_))
        ));
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let out = proxy.handle_query(
            &query,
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

#[test]
fn compression_chain_of_100_single_label_pointers_parses_and_relays() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let policy = EgressPolicy::allow_domains(["z"]);

    // Build a valid DNS reply containing a chain of 100 single-label names each ending in a
    // backward pointer to the previous one (100 jumps, 101 labels, 203 wire octets <= 255):
    // - Question: base single-label name `[1]z[0]` (offset 12)
    // - Answer 1..=100: TXT RRs whose owner is `[1]<ch>` + ptr(prev_owner)
    // - Answer 101: PTR RR whose RDATA is a pointer to Answer 100's owner (101 jumps ->
    //   exercises `expand_wire_name_bounded` as well as `decode_dns_name_bounded`).
    let mut wire = Vec::new();
    wire.extend_from_slice(&0x4601u16.to_be_bytes());
    wire.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
    wire.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    wire.extend_from_slice(&101u16.to_be_bytes()); // ANCOUNT=101
    wire.extend_from_slice(&0u16.to_be_bytes());
    wire.extend_from_slice(&0u16.to_be_bytes());

    let mut prev_off = wire.len(); // 12
    wire.extend_from_slice(&[1, b'z', 0]);
    wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
    wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

    let mut expected_labels_rev: Vec<u8> = vec![b'z'];
    for i in 0..100usize {
        let ch = b'a' + (i % 26) as u8;
        expected_labels_rev.push(ch);
        let owner_off = wire.len();
        wire.push(1);
        wire.push(ch);
        wire.extend_from_slice(&(0xc000u16 | prev_off as u16).to_be_bytes());
        prev_off = owner_off;
        wire.extend_from_slice(&16u16.to_be_bytes()); // TXT
        wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        wire.extend_from_slice(&60u32.to_be_bytes());
        wire.extend_from_slice(&0u16.to_be_bytes());
    }
    // Answer 101: PTR owned by `z` whose RDATA points to Answer 100's owner (101 jumps total).
    wire.extend_from_slice(&0xc00cu16.to_be_bytes());
    wire.extend_from_slice(&DNS_TYPE_PTR.to_be_bytes());
    wire.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    wire.extend_from_slice(&60u32.to_be_bytes());
    wire.extend_from_slice(&2u16.to_be_bytes());
    wire.extend_from_slice(&(0xc000u16 | prev_off as u16).to_be_bytes());

    let expected_labels: Vec<[u8; 1]> = expected_labels_rev.iter().rev().map(|&b| [b]).collect();
    let expected_dotted = expected_labels
        .iter()
        .map(|b| core::str::from_utf8(b).unwrap())
        .collect::<Vec<_>>()
        .join(".");
    let expected_wire: Vec<u8> = {
        let refs: Vec<&[u8]> = expected_labels.iter().map(|b| b.as_slice()).collect();
        wire_labels(&refs)
    };
    assert_eq!(expected_wire.len(), 203);

    let parsed = DnsMessage::parse(&wire).expect("100-jump chain must parse");
    assert_eq!(parsed.answers.len(), 101);
    assert_eq!(parsed.answers[99].name, expected_dotted);
    assert_eq!(parsed.answers[100].rdata, expected_wire);

    let up_strict = strict_parse_dns_message(&wire).expect("strict parse of 100-jump chain");
    assert!(up_strict.saw_compression_pointer);
    assert_eq!(up_strict.answers[99].name, expected_dotted);
    assert_eq!(
        up_strict.answers[100].rdata_names,
        vec![expected_wire.clone()]
    );

    let upstream = RawResponseUpstream { response: wire };
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let q = build_dns_query(0x4601, "z", DNS_TYPE_PTR);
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
        .expect("uncompressed reply for 100-jump chain must parse strictly");
    assert!(!reply.saw_compression_pointer);
    assert_eq!(reply.flags & 0x000f, RCODE_NOERROR);
    assert_eq!(reply.answers[99].name, expected_dotted);
    assert_eq!(reply.answers[100].rdata_raw, expected_wire);
    assert_eq!(reply.answers[100].rdata_names, vec![expected_wire]);

    // Also check the exact MAX_DNS_POINTER_JUMPS boundary (127 succeeds, 128 fails).
    let mut chain_buf = vec![0u8; DNS_HEADER_LEN];
    let mut last_off = chain_buf.len(); // 12: bare root octet `[0]`
    chain_buf.push(0);
    for _ in 0..MAX_DNS_POINTER_JUMPS {
        let off = chain_buf.len();
        chain_buf.extend_from_slice(&(0xc000u16 | last_off as u16).to_be_bytes());
        last_off = off;
    }
    let off_127 = last_off;
    let off_128 = chain_buf.len();
    chain_buf.extend_from_slice(&(0xc000u16 | off_127 as u16).to_be_bytes());

    let mut cur = off_127;
    assert_eq!(decode_dns_name(&chain_buf, &mut cur).unwrap(), "");
    let mut raw_out = Vec::new();
    let mut cur_raw = off_127;
    expand_wire_name_bounded(
        &chain_buf,
        &mut cur_raw,
        chain_buf.len(),
        DNS_HEADER_LEN,
        &mut raw_out,
    )
    .unwrap();
    assert_eq!(raw_out, vec![0]);

    let mut cur_over = off_128;
    assert!(matches!(
        decode_dns_name(&chain_buf, &mut cur_over),
        Err(DnsError::MalformedMessage("invalid compression pointer"))
    ));
    let mut cur_raw_over = off_128;
    let mut raw_over = Vec::new();
    assert!(matches!(
        expand_wire_name_bounded(
            &chain_buf,
            &mut cur_raw_over,
            chain_buf.len(),
            DNS_HEADER_LEN,
            &mut raw_over,
        ),
        Err(DnsError::MalformedMessage("invalid compression pointer"))
    ));
}
