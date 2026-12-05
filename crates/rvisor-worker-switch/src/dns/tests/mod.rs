use std::collections::HashSet;

use rvisor_protocol::{JobId, ProjectId};

use super::*;

mod compression;
mod labels;
mod mesh;
mod proxy;
mod rdata;
mod validation;

fn assert_same_negative_dns_reply(
    actual_name: &str,
    actual_wire: &[u8],
    unknown_name: &str,
    unknown_wire: &[u8],
) {
    let actual_msg = DnsMessage::parse(actual_wire).unwrap();
    let unknown_msg = DnsMessage::parse(unknown_wire).unwrap();
    assert_eq!(unknown_msg.rcode(), RCODE_NXDOMAIN);
    assert!(unknown_msg.answers.is_empty());
    assert!(unknown_msg.authorities.is_empty());
    assert!(unknown_msg.additional.is_empty());

    assert_eq!(actual_msg.rcode(), unknown_msg.rcode());
    assert_eq!(actual_msg.flags, unknown_msg.flags);
    assert_eq!(actual_msg.answers, unknown_msg.answers);
    assert_eq!(actual_msg.authorities, unknown_msg.authorities);
    assert_eq!(actual_msg.additional, unknown_msg.additional);

    let mut encoded_actual = Vec::new();
    encode_dns_name(&mut encoded_actual, actual_name);
    let mut encoded_unknown = Vec::new();
    encode_dns_name(&mut encoded_unknown, unknown_name);

    assert_eq!(&actual_wire[2..12], &unknown_wire[2..12]);
    assert_eq!(
        &actual_wire[12..12 + encoded_actual.len()],
        encoded_actual.as_slice()
    );
    assert_eq!(
        &unknown_wire[12..12 + encoded_unknown.len()],
        encoded_unknown.as_slice()
    );
    assert_eq!(
        &actual_wire[12 + encoded_actual.len()..],
        &unknown_wire[12 + encoded_unknown.len()..]
    );
}

fn build_raw_dns_query_labels(id: u16, raw_labels: &[&[u8]], qtype: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    for label in raw_labels {
        out.push(label.len() as u8);
        out.extend_from_slice(label);
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    out
}

fn encode_raw_labels(out: &mut Vec<u8>, raw_labels: &[&[u8]]) {
    for label in raw_labels {
        out.push(label.len() as u8);
        out.extend_from_slice(label);
    }
    out.push(0);
}

fn build_raw_dns_response_single_answer(
    id: u16,
    q_labels: &[&[u8]],
    qtype: u16,
    ans_owner_labels: &[&[u8]],
    ans_rtype: u16,
    ans_rdata: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(0x8180u16 | RCODE_NOERROR).to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    out.extend_from_slice(&1u16.to_be_bytes()); // ANCOUNT=1
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    encode_raw_labels(&mut out, q_labels);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    encode_raw_labels(&mut out, ans_owner_labels);
    out.extend_from_slice(&ans_rtype.to_be_bytes());
    out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    out.extend_from_slice(&60u32.to_be_bytes()); // TTL
    out.extend_from_slice(&(ans_rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(ans_rdata);
    out
}

struct RawResponseUpstream {
    response: Vec<u8>,
}

impl UpstreamResolver for RawResponseUpstream {
    fn resolve(&self, _query_wire: &[u8], _qname: &str, _qtype: u16) -> Result<Vec<u8>, DnsError> {
        Ok(self.response.clone())
    }
}

/// Independently read raw wire labels from a DNS message starting at `offset` (without using
/// `decode_dns_name` or `encode_dns_name`). Returns `(labels, next_offset)`.
fn read_raw_wire_labels(wire: &[u8], mut off: usize) -> (Vec<Vec<u8>>, usize) {
    let mut labels = Vec::new();
    loop {
        assert!(off < wire.len(), "wire name truncated");
        let len = wire[off];
        off += 1;
        if len == 0 {
            break;
        }
        assert_eq!(len & 0xc0, 0, "unexpected pointer or extended label");
        let l = len as usize;
        assert!(off + l <= wire.len(), "wire label truncated");
        labels.push(wire[off..off + l].to_vec());
        off += l;
    }
    (labels, off)
}

#[derive(Debug, Eq, PartialEq)]
struct StrictParsedRr {
    name: String,
    rtype: u16,
    rclass: u16,
    ttl: u32,
    rdata_raw: Vec<u8>,
    /// Uncompressed RFC 1035 wire encodings (`[len][bytes...]...[0]`) of each domain name
    /// inside this RR's RDATA, preserving `.`, arbitrary octets, and original case.
    rdata_names: Vec<Vec<u8>>,
}

#[derive(Debug, Eq, PartialEq)]
struct StrictParsedMessage {
    id: u16,
    flags: u16,
    questions: Vec<DnsQuestion>,
    answers: Vec<StrictParsedRr>,
    authorities: Vec<StrictParsedRr>,
    additional: Vec<StrictParsedRr>,
    saw_compression_pointer: bool,
}

fn wire_labels(labels: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_raw_labels(&mut out, labels);
    out
}

fn ascii_lowercase_wire_name(wire: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(wire.len());
    let mut cur = 0usize;
    while cur < wire.len() {
        let len = wire[cur] as usize;
        out.push(wire[cur]);
        cur += 1;
        if len == 0 {
            break;
        }
        for &b in &wire[cur..cur + len] {
            out.push(b.to_ascii_lowercase());
        }
        cur += len;
    }
    out
}

fn strict_rdata_layout(rtype: u16) -> Option<(usize, u8, usize)> {
    match rtype {
        2 | 3 | 4 | 5 | 7 | 8 | 9 | 12 | 39 => Some((0, 1, 0)),
        6 => Some((0, 2, 20)),
        14 | 17 => Some((0, 2, 0)),
        15 | 18 | 21 | 36 => Some((2, 1, 0)),
        26 => Some((2, 2, 0)),
        33 => Some((6, 1, 0)),
        _ => None,
    }
}

fn strict_parse_wire_name(
    buf: &[u8],
    cur: &mut usize,
    inline_end: usize,
    valid_label_offsets: &mut HashSet<usize>,
    saw_ptr: &mut bool,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut local_offsets = Vec::new();
    let mut pos = *cur;
    let mut read_end = inline_end;
    let mut limit = *cur;
    let mut jumped = false;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;

    loop {
        if pos >= read_end {
            return Err(format!("name extends past bound {read_end} at {pos}"));
        }
        let len = buf[pos];
        if len == 0 {
            wire_len += 1;
            if wire_len > MAX_DNS_WIRE_NAME_LEN {
                return Err("name exceeds 255 wire octets".into());
            }
            if !jumped {
                local_offsets.push(pos);
                *cur = pos + 1;
            }
            out.push(0);
            break;
        }
        if (len & 0xc0) == 0xc0 {
            *saw_ptr = true;
            if pos + 1 >= read_end {
                return Err(format!("truncated pointer at {pos}"));
            }
            let ptr = (((len & 0x3f) as usize) << 8) | (buf[pos + 1] as usize);
            if !jumped {
                *cur = pos + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > MAX_DNS_POINTER_JUMPS {
                return Err("too many pointer jumps".into());
            }
            if ptr >= limit {
                return Err(format!(
                    "pointer 0x{ptr:04x} is not strictly before limit 0x{limit:04x}"
                ));
            }
            if !valid_label_offsets.contains(&ptr) {
                let byte_at = buf.get(ptr).copied();
                return Err(format!(
                    "dangling pointer 0x{ptr:04x} (byte at target: {byte_at:?}) does not land on an earlier label boundary"
                ));
            }
            read_end = limit;
            limit = ptr;
            pos = ptr;
            continue;
        }
        if (len & 0xc0) != 0 {
            return Err(format!("reserved label byte 0x{len:02x} at {pos}"));
        }
        let l = len as usize;
        wire_len += 1 + l;
        if wire_len + 1 > MAX_DNS_WIRE_NAME_LEN {
            return Err("name exceeds 255 wire octets".into());
        }
        if !jumped {
            local_offsets.push(pos);
        }
        pos += 1;
        if pos + l > read_end {
            return Err(format!("label at {pos} len {l} extends past {read_end}"));
        }
        out.push(len);
        out.extend_from_slice(&buf[pos..pos + l]);
        pos += l;
    }

    valid_label_offsets.extend(local_offsets);
    Ok(out)
}

fn strict_parse_name(
    buf: &[u8],
    cur: &mut usize,
    inline_end: usize,
    valid_label_offsets: &mut HashSet<usize>,
    saw_ptr: &mut bool,
) -> Result<String, String> {
    let wire = strict_parse_wire_name(buf, cur, inline_end, valid_label_offsets, saw_ptr)?;
    let mut labels = Vec::new();
    let mut i = 0usize;
    while i < wire.len() {
        let l = wire[i] as usize;
        i += 1;
        if l == 0 {
            break;
        }
        let raw = &wire[i..i + l];
        if raw.contains(&b'.') {
            return Err("label contains '.'".into());
        }
        let s = core::str::from_utf8(raw).map_err(|_| "non-UTF8 label".to_owned())?;
        labels.push(s.to_ascii_lowercase());
        i += l;
    }
    Ok(labels.join("."))
}

fn strict_parse_dns_message(buf: &[u8]) -> Result<StrictParsedMessage, String> {
    if buf.len() < 12 {
        return Err("header shorter than 12 bytes".into());
    }
    let id = u16::from_be_bytes([buf[0], buf[1]]);
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let nscount = u16::from_be_bytes([buf[8], buf[9]]) as usize;
    let arcount = u16::from_be_bytes([buf[10], buf[11]]) as usize;

    let mut cur = 12usize;
    let mut valid_offsets = HashSet::new();
    let mut saw_ptr = false;

    let mut questions = Vec::with_capacity(qdcount);
    for _ in 0..qdcount {
        let name = strict_parse_name(buf, &mut cur, buf.len(), &mut valid_offsets, &mut saw_ptr)?;
        if buf.len().saturating_sub(cur) < 4 {
            return Err("truncated question".into());
        }
        let qtype = u16::from_be_bytes([buf[cur], buf[cur + 1]]);
        let qclass = u16::from_be_bytes([buf[cur + 2], buf[cur + 3]]);
        cur += 4;
        questions.push(DnsQuestion {
            name,
            qtype,
            qclass,
        });
    }

    let parse_section = |count: usize,
                         cur: &mut usize,
                         valid_offsets: &mut HashSet<usize>,
                         saw_ptr: &mut bool|
     -> Result<Vec<StrictParsedRr>, String> {
        let mut rrs = Vec::with_capacity(count);
        for _ in 0..count {
            let name = strict_parse_name(buf, cur, buf.len(), valid_offsets, saw_ptr)?;
            if buf.len().saturating_sub(*cur) < 10 {
                return Err("truncated RR header".into());
            }
            let rtype = u16::from_be_bytes([buf[*cur], buf[*cur + 1]]);
            let rclass = u16::from_be_bytes([buf[*cur + 2], buf[*cur + 3]]);
            let ttl =
                u32::from_be_bytes([buf[*cur + 4], buf[*cur + 5], buf[*cur + 6], buf[*cur + 7]]);
            let rdlen = u16::from_be_bytes([buf[*cur + 8], buf[*cur + 9]]) as usize;
            *cur += 10;
            if buf.len().saturating_sub(*cur) < rdlen {
                return Err("truncated RR rdata".into());
            }
            let rdata_start = *cur;
            let rdata_end = rdata_start + rdlen;
            let rdata_raw = buf[rdata_start..rdata_end].to_vec();
            let mut rdata_names = Vec::new();
            if let Some((prefix, name_count, suffix)) = strict_rdata_layout(rtype) {
                if rdlen < prefix {
                    return Err(format!("type {rtype} rdata shorter than prefix {prefix}"));
                }
                let mut rcur = rdata_start + prefix;
                for _ in 0..name_count {
                    let n =
                        strict_parse_wire_name(buf, &mut rcur, rdata_end, valid_offsets, saw_ptr)?;
                    rdata_names.push(n);
                }
                if rdata_end.saturating_sub(rcur) != suffix {
                    return Err(format!(
                        "type {rtype} rdata suffix mismatch: remaining {}, expected {suffix}",
                        rdata_end.saturating_sub(rcur)
                    ));
                }
            }
            *cur = rdata_end;
            rrs.push(StrictParsedRr {
                name,
                rtype,
                rclass,
                ttl,
                rdata_raw,
                rdata_names,
            });
        }
        Ok(rrs)
    };

    let answers = parse_section(ancount, &mut cur, &mut valid_offsets, &mut saw_ptr)?;
    let authorities = parse_section(nscount, &mut cur, &mut valid_offsets, &mut saw_ptr)?;
    let additional = parse_section(arcount, &mut cur, &mut valid_offsets, &mut saw_ptr)?;
    if cur != buf.len() {
        return Err(format!(
            "trailing {} bytes after additional section",
            buf.len() - cur
        ));
    }
    Ok(StrictParsedMessage {
        id,
        flags,
        questions,
        answers,
        authorities,
        additional,
        saw_compression_pointer: saw_ptr,
    })
}

struct CountingAliasDirectory<'a> {
    inner: &'a InMemoryAliasDirectory,
    calls: std::sync::atomic::AtomicUsize,
}

impl<'a> CountingAliasDirectory<'a> {
    fn new(inner: &'a InMemoryAliasDirectory) -> Self {
        Self {
            inner,
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn reset(&self) {
        self.calls.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

impl AliasDirectory for CountingAliasDirectory<'_> {
    fn resolve_alias(
        &self,
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> Option<JobId> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner
            .resolve_alias(tenant_id, environment_id, network_id, alias)
    }
}
