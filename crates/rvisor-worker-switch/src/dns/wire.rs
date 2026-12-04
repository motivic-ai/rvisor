use crate::policy::normalize_domain;

use super::{
    DNS_CLASS_IN, DNS_HEADER_LEN, DNS_TYPE_AFSDB, DNS_TYPE_CNAME, DNS_TYPE_DNAME, DNS_TYPE_KX,
    DNS_TYPE_MB, DNS_TYPE_MD, DNS_TYPE_MF, DNS_TYPE_MG, DNS_TYPE_MINFO, DNS_TYPE_MR, DNS_TYPE_MX,
    DNS_TYPE_NS, DNS_TYPE_PTR, DNS_TYPE_PX, DNS_TYPE_RP, DNS_TYPE_RT, DNS_TYPE_SOA, DNS_TYPE_SRV,
    DnsError, MAX_DNS_DOTTED_NAME_LEN, MAX_DNS_POINTER_JUMPS, MAX_DNS_WIRE_NAME_LEN,
    SVC_PARAM_KEY_ECH,
};

// ============================================================================
// RFC 1035 / RFC 6891 / RFC 9460 DNS Wire Representation
// ============================================================================

/// Parsed DNS Question section entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DnsQuestion {
    pub name: String,
    pub qtype: u16,
    pub qclass: u16,
}

/// Parsed DNS Resource Record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DnsRecord {
    pub name: String,
    pub rtype: u16,
    pub rclass: u16,
    pub ttl: u32,
    pub rdata: Vec<u8>,
}

/// Parsed RFC 1035 DNS message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DnsMessage {
    pub id: u16,
    pub flags: u16,
    pub questions: Vec<DnsQuestion>,
    pub answers: Vec<DnsRecord>,
    pub authorities: Vec<DnsRecord>,
    pub additional: Vec<DnsRecord>,
}

impl DnsMessage {
    /// Parse a wire DNS message (resolving compression pointers cleanly).
    pub fn parse(buf: &[u8]) -> Result<Self, DnsError> {
        if buf.len() < 12 {
            return Err(DnsError::MalformedMessage("header shorter than 12 bytes"));
        }
        let id = u16::from_be_bytes([buf[0], buf[1]]);
        let flags = u16::from_be_bytes([buf[2], buf[3]]);
        let qdcount = u16::from_be_bytes([buf[4], buf[5]]) as usize;
        let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
        let nscount = u16::from_be_bytes([buf[8], buf[9]]) as usize;
        let arcount = u16::from_be_bytes([buf[10], buf[11]]) as usize;

        let mut cur = 12usize;
        let mut questions = Vec::with_capacity(qdcount.min(16));
        for _ in 0..qdcount {
            let name = decode_dns_name(buf, &mut cur)?;
            if buf.len().saturating_sub(cur) < 4 {
                return Err(DnsError::MalformedMessage("truncated question"));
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

        let answers = parse_rr_section(buf, &mut cur, ancount)?;
        let authorities = parse_rr_section(buf, &mut cur, nscount)?;
        let additional = parse_rr_section(buf, &mut cur, arcount)?;

        Ok(Self {
            id,
            flags,
            questions,
            answers,
            authorities,
            additional,
        })
    }

    /// Encode this DNS message into uncompressed RFC 1035 wire bytes.
    ///
    /// Every question and RR name must satisfy the preconditions of [`encode_dns_name`], and
    /// every RR's `rdata` must fit in 16 bits (`<= 65535` bytes).
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.flags.to_be_bytes());
        out.extend_from_slice(&(self.questions.len() as u16).to_be_bytes());
        out.extend_from_slice(&(self.answers.len() as u16).to_be_bytes());
        out.extend_from_slice(&(self.authorities.len() as u16).to_be_bytes());
        out.extend_from_slice(&(self.additional.len() as u16).to_be_bytes());

        for q in &self.questions {
            encode_dns_name(&mut out, &q.name);
            out.extend_from_slice(&q.qtype.to_be_bytes());
            out.extend_from_slice(&q.qclass.to_be_bytes());
        }
        for rr in &self.answers {
            encode_rr(&mut out, rr);
        }
        for rr in &self.authorities {
            encode_rr(&mut out, rr);
        }
        for rr in &self.additional {
            encode_rr(&mut out, rr);
        }
        out
    }

    /// Return the 4-bit response code (`RCODE`).
    pub const fn rcode(&self) -> u16 {
        self.flags & 0x000f
    }
}

/// Fixed wire layout of a DNS RR type whose RDATA carries domain names that a sender may have
/// compressed under RFC 1035 §3.3 / RFC 3597 §4:
/// `prefix_bytes` raw bytes, followed by `name_count` domain names, followed by `suffix_bytes`
/// raw bytes, with no trailing bytes.
#[derive(Copy, Clone, Debug)]
pub(super) struct RdataNameLayout {
    pub(super) rtype: u16,
    pub(super) prefix_bytes: usize,
    pub(super) name_count: u8,
    pub(super) suffix_bytes: usize,
}

/// Record types whose RDATA domain names are expanded at parse time.
///
/// Covers every RFC 1035 §3.3 and RFC 3597 §4 record type whose RDATA follows a fixed
/// `[prefix][names...][suffix]` layout:
/// - RFC 1035 §3.3: `NS` (2), `MD` (3), `MF` (4), `CNAME` (5), `SOA` (6), `MB` (7), `MG` (8),
///   `MR` (9), `PTR` (12), `MINFO` (14), `MX` (15).
/// - RFC 3597 §4 / RFC 2782 / RFC 6672: `RP` (17), `AFSDB` (18), `RT` (21), `PX` (26),
///   `SRV` (33), `KX` (36), `DNAME` (39).
///
/// Record types needing variable-length per-type parsers (`SIG` 24, `NXT` 30, `NAPTR` 35, `A6` 38)
/// and unknown/newer types (where RFC 3597 §4 forbids compression, including `SVCB` 64 / `HTTPS` 65)
/// stay raw.
///
/// Applied regardless of `rclass`: these types are class-independent (RFC 1035 §3.3) or share the
/// same wire layout across classes, so expanding for all classes avoids dangling compression
/// pointers in non-`IN` answer records and preserves exact `parse(encode(parse(bytes)))` round-trip.
///
/// `CNAME` targets are expanded through the dotted-string decoder (ASCII-lowercased, rejecting `.`
/// and non-UTF-8 labels) so allowance learning follows them as dotted names, whereas every other
/// type in this table copies wire labels verbatim (preserving `.`, arbitrary octets, and original
/// case).
pub(super) const RDATA_NAME_LAYOUTS: &[RdataNameLayout] = &[
    RdataNameLayout {
        rtype: DNS_TYPE_NS,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MD,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MF,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_CNAME,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_SOA,
        prefix_bytes: 0,
        name_count: 2,
        suffix_bytes: 20,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MB,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MG,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MR,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_PTR,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MINFO,
        prefix_bytes: 0,
        name_count: 2,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_MX,
        prefix_bytes: 2,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_RP,
        prefix_bytes: 0,
        name_count: 2,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_AFSDB,
        prefix_bytes: 2,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_RT,
        prefix_bytes: 2,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_PX,
        prefix_bytes: 2,
        name_count: 2,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_SRV,
        prefix_bytes: 6,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_KX,
        prefix_bytes: 2,
        name_count: 1,
        suffix_bytes: 0,
    },
    RdataNameLayout {
        rtype: DNS_TYPE_DNAME,
        prefix_bytes: 0,
        name_count: 1,
        suffix_bytes: 0,
    },
];

pub(super) fn rdata_name_layout(rtype: u16) -> Option<RdataNameLayout> {
    RDATA_NAME_LAYOUTS
        .iter()
        .copied()
        .find(|layout| layout.rtype == rtype)
}

pub(super) fn expand_rr_rdata(
    buf: &[u8],
    rtype: u16,
    rdata_start: usize,
    rdlen: usize,
) -> Result<Vec<u8>, DnsError> {
    let rdata_end = rdata_start + rdlen;
    let Some(layout) = rdata_name_layout(rtype) else {
        return Ok(buf[rdata_start..rdata_end].to_vec());
    };

    if rdlen < layout.prefix_bytes {
        return Err(DnsError::MalformedMessage("truncated RR rdata"));
    }

    let mut expanded = Vec::with_capacity(rdlen);
    let mut rdata_cur = rdata_start;
    if layout.prefix_bytes > 0 {
        expanded.extend_from_slice(&buf[rdata_cur..rdata_cur + layout.prefix_bytes]);
        rdata_cur += layout.prefix_bytes;
    }

    for _ in 0..layout.name_count {
        if rtype == DNS_TYPE_CNAME {
            let name = decode_dns_name_bounded(buf, &mut rdata_cur, rdata_end, DNS_HEADER_LEN)?;
            encode_dns_name(&mut expanded, &name);
        } else {
            expand_wire_name_bounded(
                buf,
                &mut rdata_cur,
                rdata_end,
                DNS_HEADER_LEN,
                &mut expanded,
            )?;
        }
    }

    let remaining = rdata_end.saturating_sub(rdata_cur);
    if remaining < layout.suffix_bytes {
        return Err(DnsError::MalformedMessage("truncated RR rdata"));
    }
    if remaining > layout.suffix_bytes {
        return Err(DnsError::MalformedMessage("trailing bytes in RR rdata"));
    }
    if layout.suffix_bytes > 0 {
        expanded.extend_from_slice(&buf[rdata_cur..rdata_end]);
    }

    if expanded.len() > u16::MAX as usize {
        return Err(DnsError::MalformedMessage(
            "expanded RR rdata exceeds 65535 bytes",
        ));
    }

    Ok(expanded)
}

pub(super) fn parse_rr_section(
    buf: &[u8],
    cur: &mut usize,
    count: usize,
) -> Result<Vec<DnsRecord>, DnsError> {
    let mut out = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let name = decode_dns_name(buf, cur)?;
        if buf.len().saturating_sub(*cur) < 10 {
            return Err(DnsError::MalformedMessage("truncated RR header"));
        }
        let rtype = u16::from_be_bytes([buf[*cur], buf[*cur + 1]]);
        let rclass = u16::from_be_bytes([buf[*cur + 2], buf[*cur + 3]]);
        let ttl = u32::from_be_bytes([buf[*cur + 4], buf[*cur + 5], buf[*cur + 6], buf[*cur + 7]]);
        let rdlen = u16::from_be_bytes([buf[*cur + 8], buf[*cur + 9]]) as usize;
        *cur += 10;
        if buf.len().saturating_sub(*cur) < rdlen {
            return Err(DnsError::MalformedMessage("truncated RR rdata"));
        }
        let rdata_start = *cur;
        // Expand domain-name compression pointers in RDATA for name-bearing RR types while
        // the original message buffer is available, so re-encoding without compression never
        // produces dangling pointers.
        let rdata = expand_rr_rdata(buf, rtype, rdata_start, rdlen)?;
        *cur += rdlen;
        out.push(DnsRecord {
            name,
            rtype,
            rclass,
            ttl,
            rdata,
        });
    }
    Ok(out)
}

pub(super) fn encode_rr(out: &mut Vec<u8>, rr: &DnsRecord) {
    encode_dns_name(out, &rr.name);
    out.extend_from_slice(&rr.rtype.to_be_bytes());
    out.extend_from_slice(&rr.rclass.to_be_bytes());
    out.extend_from_slice(&rr.ttl.to_be_bytes());
    debug_assert!(
        rr.rdata.len() <= u16::MAX as usize,
        "DNS RR rdata exceeds 65535 bytes (got {})",
        rr.rdata.len()
    );
    out.extend_from_slice(&(rr.rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(&rr.rdata);
}

pub(super) fn walk_dns_name_bounded<F>(
    buf: &[u8],
    cur: &mut usize,
    inline_end: usize,
    min_ptr: usize,
    mut on_label: F,
) -> Result<(), DnsError>
where
    F: FnMut(&[u8]) -> Result<(), DnsError>,
{
    let mut pos = *cur;
    let mut read_end = inline_end;
    let mut limit = *cur;
    let mut jumped = false;
    let mut jumps = 0usize;
    let mut wire_len = 0usize;

    loop {
        if pos >= read_end {
            return Err(DnsError::MalformedMessage(
                "name extends past end of packet",
            ));
        }
        let len = buf[pos];
        if len == 0 {
            wire_len += 1;
            if wire_len > MAX_DNS_WIRE_NAME_LEN {
                return Err(DnsError::MalformedMessage(
                    "DNS name exceeds 255 wire octets",
                ));
            }
            if !jumped {
                *cur = pos + 1;
            }
            break;
        }
        if (len & 0xc0) == 0xc0 {
            if pos + 1 >= read_end {
                return Err(DnsError::MalformedMessage("truncated compression pointer"));
            }
            let ptr = (((len & 0x3f) as usize) << 8) | (buf[pos + 1] as usize);
            if !jumped {
                *cur = pos + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > MAX_DNS_POINTER_JUMPS || ptr < min_ptr || ptr >= limit || ptr >= buf.len() {
                return Err(DnsError::MalformedMessage("invalid compression pointer"));
            }
            read_end = limit;
            limit = ptr;
            pos = ptr;
            continue;
        }
        if (len & 0xc0) != 0 {
            return Err(DnsError::MalformedMessage("unsupported DNS label type"));
        }
        let l = len as usize;
        wire_len += 1 + l;
        // Reserve 1 octet for the terminating root label (0x00) per RFC 1035 §2.3.4.
        if wire_len + 1 > MAX_DNS_WIRE_NAME_LEN {
            return Err(DnsError::MalformedMessage(
                "DNS name exceeds 255 wire octets",
            ));
        }
        pos += 1;
        if pos + l > read_end {
            return Err(DnsError::MalformedMessage(
                "label extends past end of packet",
            ));
        }
        on_label(&buf[pos..pos + l])?;
        pos += l;
    }

    Ok(())
}

pub(super) fn decode_dns_name(buf: &[u8], cur: &mut usize) -> Result<String, DnsError> {
    decode_dns_name_bounded(buf, cur, buf.len(), DNS_HEADER_LEN)
}

pub(super) fn decode_dns_name_bounded(
    buf: &[u8],
    cur: &mut usize,
    inline_end: usize,
    min_ptr: usize,
) -> Result<String, DnsError> {
    let mut labels: Vec<String> = Vec::new();
    walk_dns_name_bounded(buf, cur, inline_end, min_ptr, |raw_label| {
        if raw_label.contains(&b'.') {
            return Err(DnsError::MalformedMessage("DNS label contains '.'"));
        }
        let label = core::str::from_utf8(raw_label)
            .map_err(|_| DnsError::MalformedMessage("non-UTF8 DNS label"))?;
        labels.push(label.to_ascii_lowercase());
        Ok(())
    })?;
    Ok(labels.join("."))
}

pub(super) fn expand_wire_name_bounded(
    buf: &[u8],
    cur: &mut usize,
    inline_end: usize,
    min_ptr: usize,
    out: &mut Vec<u8>,
) -> Result<(), DnsError> {
    walk_dns_name_bounded(buf, cur, inline_end, min_ptr, |raw_label| {
        out.push(raw_label.len() as u8);
        out.extend_from_slice(raw_label);
        Ok(())
    })?;
    out.push(0);
    Ok(())
}

/// Encode a dotted domain name into uncompressed RFC 1035 wire labels.
///
/// The root name is `""` and encodes as a single zero octet (`0x00`).
///
/// # Preconditions
///
/// `name` must be `""` (root) or a `.`-separated sequence of non-empty labels each at most 63
/// bytes long, with total length at most 253 bytes (255 wire octets including length octets and
/// the terminating root octet). Labels are encoded verbatim: no whitespace trimming, trailing-dot
/// stripping, empty-label skipping, or truncation is performed.
pub fn encode_dns_name(out: &mut Vec<u8>, name: &str) {
    if !name.is_empty() {
        debug_assert!(
            name.len() <= MAX_DNS_DOTTED_NAME_LEN,
            "DNS name exceeds {MAX_DNS_DOTTED_NAME_LEN} bytes (got {}): {name:?}",
            name.len()
        );
        for label in name.split('.') {
            let bytes = label.as_bytes();
            debug_assert!(
                !bytes.is_empty() && bytes.len() <= 63,
                "DNS label length must be 1..=63 bytes (got {} in {name:?})",
                bytes.len()
            );
            out.push(bytes.len() as u8);
            out.extend_from_slice(bytes);
        }
    }
    out.push(0);
}

/// Build an RFC 9460 `SVCB` / `HTTPS` RDATA payload from priority, target name,
/// and `(SvcParamKey, value)` pairs.
///
/// A `target` of `"."` (RFC 9460 root TargetName) or `""` encodes the root label (`0x00`);
/// a single trailing `.` is stripped before calling [`encode_dns_name`]. Otherwise `target`
/// must satisfy the preconditions of [`encode_dns_name`].
pub fn build_svcb_rdata(priority: u16, target: &str, params: &[(u16, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&priority.to_be_bytes());
    let target = target.strip_suffix('.').unwrap_or(target);
    encode_dns_name(&mut out, target);
    for &(key, val) in params {
        out.extend_from_slice(&key.to_be_bytes());
        out.extend_from_slice(&(val.len() as u16).to_be_bytes());
        out.extend_from_slice(val);
    }
    out
}

/// Strip `SvcParamKey == 5` (ECH) from an RFC 9460 `SVCB` (64) or `HTTPS` (65)
/// record's RDATA. Returns `None` if RDATA is malformed (fail-closed).
pub fn strip_ech_from_svcb_rdata(rdata: &[u8]) -> Option<Vec<u8>> {
    if rdata.len() < 3 {
        return None;
    }
    let priority = u16::from_be_bytes([rdata[0], rdata[1]]);
    let mut cur = 2usize;
    // RFC 9460 §2.2: TargetName MUST be uncompressed wire format.
    while cur < rdata.len() {
        let len = rdata[cur];
        cur += 1;
        if len == 0 {
            break;
        }
        if (len & 0xc0) != 0 {
            return None;
        }
        cur = cur.checked_add(len as usize)?;
        if cur > rdata.len() {
            return None;
        }
    }
    if cur > rdata.len() {
        return None;
    }

    let mut out = Vec::with_capacity(rdata.len());
    out.extend_from_slice(&rdata[..cur]);

    // AliasMode (priority == 0) carries no SvcParams.
    if priority == 0 {
        return if cur == rdata.len() { Some(out) } else { None };
    }

    while cur < rdata.len() {
        if rdata.len() - cur < 4 {
            return None;
        }
        let key = u16::from_be_bytes([rdata[cur], rdata[cur + 1]]);
        let vlen = u16::from_be_bytes([rdata[cur + 2], rdata[cur + 3]]) as usize;
        cur += 4;
        if rdata.len() - cur < vlen {
            return None;
        }
        if key != SVC_PARAM_KEY_ECH {
            out.extend_from_slice(&key.to_be_bytes());
            out.extend_from_slice(&(vlen as u16).to_be_bytes());
            out.extend_from_slice(&rdata[cur..cur + vlen]);
        }
        cur += vlen;
    }

    Some(out)
}

/// Check whether an RFC 9460 `SVCB` / `HTTPS` RDATA buffer contains an ECH (`key == 5`) SvcParam.
pub fn svcb_rdata_has_ech(rdata: &[u8]) -> bool {
    if rdata.len() < 3 {
        return false;
    }
    let mut cur = 2usize;
    while cur < rdata.len() {
        let len = rdata[cur];
        cur += 1;
        if len == 0 {
            break;
        }
        if (len & 0xc0) != 0 || cur + (len as usize) > rdata.len() {
            return false;
        }
        cur += len as usize;
    }
    while cur + 4 <= rdata.len() {
        let key = u16::from_be_bytes([rdata[cur], rdata[cur + 1]]);
        let vlen = u16::from_be_bytes([rdata[cur + 2], rdata[cur + 3]]) as usize;
        cur += 4;
        if cur + vlen > rdata.len() {
            return false;
        }
        if key == SVC_PARAM_KEY_ECH {
            return true;
        }
        cur += vlen;
    }
    false
}

/// Build a standard DNS query wire packet.
///
/// `qname` is normalized with [`normalize_domain`] (trimmed, trailing dots stripped, ASCII
/// lower-cased); the normalized name must satisfy the preconditions of [`encode_dns_name`].
pub fn build_dns_query(id: u16, qname: &str, qtype: u16) -> Vec<u8> {
    let msg = DnsMessage {
        id,
        flags: 0x0100, // RD=1
        questions: vec![DnsQuestion {
            name: normalize_domain(qname),
            qtype,
            qclass: DNS_CLASS_IN,
        }],
        answers: Vec::new(),
        authorities: Vec::new(),
        additional: Vec::new(),
    };
    msg.encode()
}
