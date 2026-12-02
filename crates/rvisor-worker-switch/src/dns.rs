//! Switch DNS proxy (UDP/53 & TCP/53) supporting:
//! - Deterministic `<shard>-<seq>.rvisor.internal` and tenant-scoped `<alias>.rvisor.internal`
//!   resolution to `AAAA` records (with cross-tenant isolation),
//! - External domain resolution via pluggable [`UpstreamResolver`],
//! - Advertising small EDNS0 UDP payload size (`1232` bytes),
//! - Stripping Encrypted ClientHello (`SvcParamKey == 5`) from `HTTPS` (type 65) and
//!   `SVCB` (type 64) records,
//! - Learning `(dst_ip, domain, expiry)` allowances into the sandbox's [`SandboxPolicyEngine`].

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::RwLock;
use std::time::Duration;

use rvisor_protocol::{JobId, TenantId};

use crate::address::{
    AddressConfig, INTERNAL_DNS_SUFFIX, TransportMeta, build_ipv4_tcp_packet,
    build_ipv4_udp_packet, build_ipv6_tcp_packet, build_ipv6_udp_packet, parse_job_id_label,
    tcp_flags,
};
use crate::location::{MeshNames, MeshSet};
use crate::policy::{EgressPolicy, LearnedAllowance, normalize_domain};

/// DNS RR type A (IPv4 address).
pub const DNS_TYPE_A: u16 = 1;
/// DNS RR type CNAME.
pub const DNS_TYPE_CNAME: u16 = 5;
/// DNS RR type AAAA (IPv6 address).
pub const DNS_TYPE_AAAA: u16 = 28;
/// DNS RR type OPT (EDNS0, RFC 6891).
pub const DNS_TYPE_OPT: u16 = 41;
/// DNS RR type SVCB (RFC 9460).
pub const DNS_TYPE_SVCB: u16 = 64;
/// DNS RR type HTTPS (RFC 9460).
pub const DNS_TYPE_HTTPS: u16 = 65;
/// DNS QTYPE ANY.
pub const DNS_TYPE_ANY: u16 = 255;

/// DNS class IN (Internet).
pub const DNS_CLASS_IN: u16 = 1;

/// RFC 9460 SvcParamKey for Encrypted ClientHello (`ech`).
pub const SVC_PARAM_KEY_ECH: u16 = 5;

/// Small EDNS0 UDP payload size advertised to upstreams to avoid fragmented UDP replies.
pub const EDNS0_UDP_PAYLOAD_SIZE: u16 = 1232;

/// DNS response codes.
pub const RCODE_NOERROR: u16 = 0;
pub const RCODE_FORMERR: u16 = 1;
pub const RCODE_SERVFAIL: u16 = 2;
pub const RCODE_NXDOMAIN: u16 = 3;
pub const RCODE_REFUSED: u16 = 5;

const MIN_LEARNED_TTL_SECS: u64 = 30;
const MAX_LEARNED_TTL_SECS: u64 = 3600;

/// Errors returned by DNS wire parsing or upstream resolution.
#[derive(Debug)]
pub enum DnsError {
    MalformedMessage(&'static str),
    UpstreamFailure(String),
}

impl core::fmt::Display for DnsError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MalformedMessage(msg) => write!(f, "malformed DNS message: {msg}"),
            Self::UpstreamFailure(msg) => write!(f, "upstream DNS resolution failed: {msg}"),
        }
    }
}

impl std::error::Error for DnsError {}

// ============================================================================
// AliasDirectory & UpstreamResolver Traits
// ============================================================================

/// Tenant-, environment-, and network/mesh-scoped alias directory resolving
/// `<alias>.rvisor.internal` to a [`JobId`].
pub trait AliasDirectory: Send + Sync {
    /// Resolve `alias` (normalized lowercase, without `.rvisor.internal`) within
    /// `(tenant_id, environment_id, network_id)`.
    fn resolve_alias(
        &self,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> Option<JobId>;
}

/// Thread-safe in-memory [`AliasDirectory`] implementation.
#[derive(Default)]
pub struct InMemoryAliasDirectory {
    aliases: RwLock<HashMap<(TenantId, u32, u64, String), JobId>>,
}

impl InMemoryAliasDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or overwrite an alias within `(tenant_id, environment_id, network_id)`.
    pub fn set_alias(
        &self,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
        target: JobId,
    ) {
        self.aliases.write().unwrap().insert(
            (
                tenant_id,
                environment_id,
                network_id,
                normalize_domain(alias),
            ),
            target,
        );
    }

    /// Remove an alias.
    pub fn remove_alias(
        &self,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> Option<JobId> {
        self.aliases.write().unwrap().remove(&(
            tenant_id,
            environment_id,
            network_id,
            normalize_domain(alias),
        ))
    }
}

impl AliasDirectory for InMemoryAliasDirectory {
    fn resolve_alias(
        &self,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
    ) -> Option<JobId> {
        self.aliases
            .read()
            .unwrap()
            .get(&(
                tenant_id,
                environment_id,
                network_id,
                normalize_domain(alias),
            ))
            .copied()
    }
}

/// Pluggable upstream DNS resolver invoked for allowed external domains.
pub trait UpstreamResolver: Send + Sync {
    /// Forward a sanitized DNS query (carrying EDNS0 UDP payload size [`EDNS0_UDP_PAYLOAD_SIZE`])
    /// and return the raw wire DNS response.
    fn resolve(&self, query_wire: &[u8], qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError>;
}

/// Real UDP upstream DNS resolver forwarding queries to a configured DNS server.
pub struct UdpUpstreamResolver {
    upstream: SocketAddr,
    timeout: Duration,
}

impl UdpUpstreamResolver {
    pub fn new(upstream: SocketAddr, timeout: Duration) -> Self {
        Self { upstream, timeout }
    }
}

impl UpstreamResolver for UdpUpstreamResolver {
    fn resolve(&self, query_wire: &[u8], _qname: &str, _qtype: u16) -> Result<Vec<u8>, DnsError> {
        let bind_addr: SocketAddr = if self.upstream.is_ipv4() {
            "0.0.0.0:0".parse().unwrap()
        } else {
            "[::]:0".parse().unwrap()
        };
        let sock = UdpSocket::bind(bind_addr)
            .map_err(|e| DnsError::UpstreamFailure(format!("bind failed: {e}")))?;
        sock.set_read_timeout(Some(self.timeout))
            .map_err(|e| DnsError::UpstreamFailure(format!("timeout failed: {e}")))?;
        sock.send_to(query_wire, self.upstream)
            .map_err(|e| DnsError::UpstreamFailure(format!("send failed: {e}")))?;
        let deadline = std::time::Instant::now() + self.timeout;
        let expected_txid = (query_wire.len() >= 2).then(|| [query_wire[0], query_wire[1]]);
        let mut buf = vec![0u8; 4096];
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(DnsError::UpstreamFailure(
                    "recv timed out waiting for matching DNS reply".into(),
                ));
            }
            sock.set_read_timeout(Some(remaining))
                .map_err(|e| DnsError::UpstreamFailure(format!("timeout failed: {e}")))?;
            let (n, peer) = sock
                .recv_from(&mut buf)
                .map_err(|e| DnsError::UpstreamFailure(format!("recv failed: {e}")))?;
            if peer != self.upstream {
                continue;
            }
            if let Some(txid) = expected_txid
                && (n < 2 || buf[..2] != txid)
            {
                continue;
            }
            buf.truncate(n);
            return Ok(buf);
        }
    }
}

/// Parse `nameserver` entries from a `/etc/resolv.conf`-formatted string into
/// UDP port 53 [`SocketAddr`]s, preserving order and deduplicating entries.
/// Unscoped IPv6 link-local addresses (`fe80::/10`) are skipped because
/// `SocketAddr` cannot carry an interface scope ID via `IpAddr::parse`.
pub fn parse_resolv_conf(contents: &str) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.split(['#', ';']).next().unwrap_or("").trim();
        let mut parts = line.split_whitespace();
        if parts.next() != Some("nameserver") {
            continue;
        }
        let Some(addr_str) = parts.next() else {
            continue;
        };
        let ip_str = addr_str.split('%').next().unwrap_or(addr_str);
        if let Ok(ip) = ip_str.parse::<IpAddr>() {
            if matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local()) {
                continue;
            }
            let sock = SocketAddr::new(ip, 53);
            if !out.contains(&sock) {
                out.push(sock);
            }
        }
    }
    out
}

/// Upstream DNS resolver that forwards wire queries to the host's configured
/// `/etc/resolv.conf` nameservers in order over UDP/53.
pub struct SystemUpstreamResolver {
    upstreams: Vec<SocketAddr>,
    timeout: Duration,
}

impl SystemUpstreamResolver {
    pub fn new(upstreams: Vec<SocketAddr>, timeout: Duration) -> Self {
        Self { upstreams, timeout }
    }

    /// Read `/etc/resolv.conf` and build a resolver targeting its `nameserver` entries.
    pub fn from_resolv_conf(timeout: Duration) -> std::io::Result<Self> {
        let contents = std::fs::read_to_string("/etc/resolv.conf")?;
        let upstreams = parse_resolv_conf(&contents);
        if upstreams.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no nameserver entries in /etc/resolv.conf",
            ));
        }
        Ok(Self { upstreams, timeout })
    }

    pub fn upstreams(&self) -> &[SocketAddr] {
        &self.upstreams
    }
}

impl UpstreamResolver for SystemUpstreamResolver {
    fn resolve(&self, query_wire: &[u8], qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
        let mut last_err = None;
        for &ns in &self.upstreams {
            match UdpUpstreamResolver::new(ns, self.timeout).resolve(query_wire, qname, qtype) {
                Ok(resp) => return Ok(resp),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            DnsError::UpstreamFailure("no upstream DNS nameservers configured".into())
        }))
    }
}

/// Configurable in-memory upstream resolver for deterministic unit and acceptance tests.
///
/// Records every incoming query's EDNS0 UDP payload size so tests can assert small EDNS0 payload size compliance.
#[derive(Default)]
pub struct MockUpstreamResolver {
    records: RwLock<HashMap<(String, u16), Vec<DnsRecord>>>,
    observed_edns_sizes: RwLock<Vec<u16>>,
    observed_queries: RwLock<Vec<(String, u16)>>,
}

impl MockUpstreamResolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an `A` record for `domain`.
    pub fn add_a(&self, domain: &str, ip: Ipv4Addr, ttl: u32) {
        let norm = normalize_domain(domain);
        let rec = DnsRecord {
            name: norm.clone(),
            rtype: DNS_TYPE_A,
            rclass: DNS_CLASS_IN,
            ttl,
            rdata: ip.octets().to_vec(),
        };
        self.records
            .write()
            .unwrap()
            .entry((norm, DNS_TYPE_A))
            .or_default()
            .push(rec);
    }

    /// Add an `AAAA` record for `domain`.
    pub fn add_aaaa(&self, domain: &str, ip: Ipv6Addr, ttl: u32) {
        let norm = normalize_domain(domain);
        let rec = DnsRecord {
            name: norm.clone(),
            rtype: DNS_TYPE_AAAA,
            rclass: DNS_CLASS_IN,
            ttl,
            rdata: ip.octets().to_vec(),
        };
        self.records
            .write()
            .unwrap()
            .entry((norm, DNS_TYPE_AAAA))
            .or_default()
            .push(rec);
    }

    /// Add an arbitrary raw [`DnsRecord`] (e.g. `HTTPS` type 65 or `SVCB` type 64 with ECH).
    pub fn add_record(&self, qname: &str, qtype: u16, record: DnsRecord) {
        let norm = normalize_domain(qname);
        self.records
            .write()
            .unwrap()
            .entry((norm, qtype))
            .or_default()
            .push(record);
    }

    /// Return all EDNS0 UDP payload sizes advertised by queries received so far.
    pub fn observed_edns_sizes(&self) -> Vec<u16> {
        self.observed_edns_sizes.read().unwrap().clone()
    }

    /// Return all `(qname, qtype)` queries received so far.
    pub fn observed_queries(&self) -> Vec<(String, u16)> {
        self.observed_queries.read().unwrap().clone()
    }
}

impl UpstreamResolver for MockUpstreamResolver {
    fn resolve(&self, query_wire: &[u8], qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
        self.observed_queries
            .write()
            .unwrap()
            .push((qname.to_owned(), qtype));
        let req = DnsMessage::parse(query_wire)?;
        if let Some(opt) = req.additional.iter().find(|r| r.rtype == DNS_TYPE_OPT) {
            self.observed_edns_sizes.write().unwrap().push(opt.rclass);
        }

        let norm = normalize_domain(qname);
        let map = self.records.read().unwrap();
        let mut answers = map.get(&(norm.clone(), qtype)).cloned().unwrap_or_default();

        // Also check if an A/AAAA query has any matching records; if none for exact qtype,
        // check if the domain exists under any type (NOERROR NODATA vs NXDOMAIN).
        let domain_exists = !answers.is_empty() || map.keys().any(|(d, _)| d == &norm);
        let rcode = if domain_exists {
            RCODE_NOERROR
        } else {
            RCODE_NXDOMAIN
        };

        // Include any HTTPS/SVCB records configured for the domain in additional if querying A,
        // or return them directly in answers when querying HTTPS/SVCB.
        let mut additional = Vec::new();
        if qtype != DNS_TYPE_HTTPS
            && let Some(https_rrs) = map.get(&(norm.clone(), DNS_TYPE_HTTPS))
        {
            additional.extend(https_rrs.iter().cloned());
        }
        if qtype != DNS_TYPE_SVCB
            && let Some(svcb_rrs) = map.get(&(norm.clone(), DNS_TYPE_SVCB))
        {
            additional.extend(svcb_rrs.iter().cloned());
        }
        if answers.is_empty() && qtype == DNS_TYPE_ANY {
            for ((d, _), rrs) in map.iter() {
                if d == &norm {
                    answers.extend(rrs.iter().cloned());
                }
            }
        }

        let resp = DnsMessage {
            id: req.id,
            flags: 0x8180 | rcode, // QR=1, RD=1, RA=1
            questions: req.questions,
            answers,
            authorities: Vec::new(),
            additional,
        };
        Ok(resp.encode())
    }
}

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

fn parse_rr_section(buf: &[u8], cur: &mut usize, count: usize) -> Result<Vec<DnsRecord>, DnsError> {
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
        let rdata_slice = &buf[rdata_start..rdata_start + rdlen];
        // Expand CNAME compression pointers while original buffer is available so
        // re-encoding without compression never produces dangling pointers.
        let rdata = if rtype == DNS_TYPE_CNAME {
            let mut cname_cur = rdata_start;
            let target = decode_dns_name(buf, &mut cname_cur)?;
            let mut expanded = Vec::new();
            encode_dns_name(&mut expanded, &target);
            expanded
        } else {
            rdata_slice.to_vec()
        };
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

fn encode_rr(out: &mut Vec<u8>, rr: &DnsRecord) {
    encode_dns_name(out, &rr.name);
    out.extend_from_slice(&rr.rtype.to_be_bytes());
    out.extend_from_slice(&rr.rclass.to_be_bytes());
    out.extend_from_slice(&rr.ttl.to_be_bytes());
    out.extend_from_slice(&(rr.rdata.len() as u16).to_be_bytes());
    out.extend_from_slice(&rr.rdata);
}

fn decode_dns_name(buf: &[u8], cur: &mut usize) -> Result<String, DnsError> {
    let mut labels: Vec<String> = Vec::new();
    let mut pos = *cur;
    let mut jumped = false;
    let mut jumps = 0usize;

    loop {
        if pos >= buf.len() {
            return Err(DnsError::MalformedMessage(
                "name extends past end of packet",
            ));
        }
        let len = buf[pos];
        if len == 0 {
            if !jumped {
                *cur = pos + 1;
            }
            break;
        }
        if (len & 0xc0) == 0xc0 {
            if pos + 1 >= buf.len() {
                return Err(DnsError::MalformedMessage("truncated compression pointer"));
            }
            let ptr = (((len & 0x3f) as usize) << 8) | (buf[pos + 1] as usize);
            if !jumped {
                *cur = pos + 2;
                jumped = true;
            }
            jumps += 1;
            if jumps > 32 || ptr >= buf.len() {
                return Err(DnsError::MalformedMessage("invalid compression pointer"));
            }
            pos = ptr;
            continue;
        }
        if (len & 0xc0) != 0 {
            return Err(DnsError::MalformedMessage("unsupported DNS label type"));
        }
        let l = len as usize;
        pos += 1;
        if pos + l > buf.len() {
            return Err(DnsError::MalformedMessage(
                "label extends past end of packet",
            ));
        }
        let raw_label = &buf[pos..pos + l];
        if raw_label.contains(&b'.') {
            return Err(DnsError::MalformedMessage("DNS label contains '.'"));
        }
        let label = core::str::from_utf8(raw_label)
            .map_err(|_| DnsError::MalformedMessage("non-UTF8 DNS label"))?;
        labels.push(label.to_ascii_lowercase());
        pos += l;
    }

    Ok(labels.join("."))
}

/// Encode a dotted domain name into uncompressed RFC 1035 wire labels.
pub fn encode_dns_name(out: &mut Vec<u8>, name: &str) {
    let trimmed = name.trim().trim_end_matches('.');
    if !trimmed.is_empty() {
        for label in trimmed.split('.') {
            if label.is_empty() {
                continue;
            }
            let bytes = label.as_bytes();
            let len = bytes.len().min(63);
            out.push(len as u8);
            out.extend_from_slice(&bytes[..len]);
        }
    }
    out.push(0);
}

/// Build an RFC 9460 `SVCB` / `HTTPS` RDATA payload from priority, target name,
/// and `(SvcParamKey, value)` pairs.
pub fn build_svcb_rdata(priority: u16, target: &str, params: &[(u16, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&priority.to_be_bytes());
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

// ============================================================================
// Switch DNS Proxy Engine
// ============================================================================

/// Result of handling one sandbox DNS query through [`DnsProxy`].
#[derive(Clone, Debug)]
pub struct DnsProxyOutcome {
    /// Raw DNS response wire bytes to return to the sandbox.
    pub response_wire: Vec<u8>,
    /// Newly learned `(dst_ip, domain, expires_at_ms)` allowances to install in the sandbox.
    pub learned_allowances: Vec<LearnedAllowance>,
    /// `true` when an internal short alias (`<alias>.rvisor.internal`) matched different
    /// reachable jobs across the asker's home network and meshes and was therefore answered
    /// with `NXDOMAIN`.
    pub ambiguous_alias: bool,
}

enum InternalLookup {
    Resolved(JobId),
    NotFound,
    AmbiguousAlias,
}

/// Switch-side DNS proxy handling internal `.rvisor.internal` resolution,
/// external domain filtering, EDNS0 clamping, ECH stripping, and allowance learning.
pub struct DnsProxy<'a> {
    pub address_config: &'a AddressConfig,
    pub aliases: &'a dyn AliasDirectory,
    pub upstream: &'a dyn UpstreamResolver,
}

impl<'a> DnsProxy<'a> {
    /// Resolve an internal `.rvisor.internal` name (given the prefix before `.rvisor.internal`,
    /// already normalized to lowercase).
    #[allow(clippy::too_many_arguments)]
    fn resolve_internal<F>(
        &self,
        rest: &str,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        resolve_sandbox_network: &F,
    ) -> InternalLookup
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
    {
        if rest.is_empty() {
            return InternalLookup::NotFound;
        }

        // 1a. Qualified mesh name: `<alias>.<mesh>.mesh.rvisor.internal`.
        // Exactly two non-empty labels before `.mesh`, `<alias>` must not parse as a job-id
        // label or be the reserved label `mesh`, and `<mesh>` is looked up among the asker's
        // own membership names only.
        if let Some(prefix) = rest.strip_suffix(".mesh") {
            let mut parts = prefix.split('.');
            let (Some(alias), Some(mesh_name), None) = (parts.next(), parts.next(), parts.next())
            else {
                return InternalLookup::NotFound;
            };
            if alias.is_empty()
                || mesh_name.is_empty()
                || alias == "mesh"
                || parse_job_id_label(alias).is_some()
            {
                return InternalLookup::NotFound;
            }
            let Some(mesh_id) = mesh_names.find_mesh_id(mesh_ids, mesh_name) else {
                return InternalLookup::NotFound;
            };
            let target = self
                .aliases
                .resolve_alias(tenant_id, environment_id, mesh_id, alias)
                .filter(|&id| {
                    matches!(
                        resolve_sandbox_network(id),
                        Some((dst_tenant, dst_env, _, dst_meshes))
                            if dst_tenant == tenant_id
                                && dst_env == environment_id
                                && dst_meshes.contains(mesh_id)
                    )
                });
            return match target {
                Some(id) => InternalLookup::Resolved(id),
                None => InternalLookup::NotFound,
            };
        }

        // Reject multi-label internal names that are not `<alias>.<mesh>.mesh.rvisor.internal`.
        if rest.contains('.') {
            return InternalLookup::NotFound;
        }

        // 1b. Job-id label: `<shard>-<seq>.rvisor.internal`.
        if let Some(id) = parse_job_id_label(rest) {
            return match resolve_sandbox_network(id) {
                Some((dst_tenant, dst_env, dst_net, dst_meshes))
                    if dst_net == network_id
                        || policy.allows_cross_network(dst_net)
                        || (dst_tenant == tenant_id
                            && dst_env == environment_id
                            && mesh_ids.first_shared(&dst_meshes).is_some()) =>
                {
                    InternalLookup::Resolved(id)
                }
                _ => InternalLookup::NotFound,
            };
        }

        // 1c. Short alias: `<alias>.rvisor.internal`.
        // `mesh` is a reserved label and may not be used as an alias.
        if rest == "mesh" {
            return InternalLookup::NotFound;
        }
        // Collect candidates across the home network and every mesh the asker holds, each
        // filtered by its existing reachability rule. Answer only if all hits name one job;
        // if they name different jobs, answer NXDOMAIN and report ambiguity.
        let mut candidate: Option<JobId> = self
            .aliases
            .resolve_alias(tenant_id, environment_id, network_id, rest)
            .filter(|&id| {
                matches!(
                    resolve_sandbox_network(id),
                    Some((dst_tenant, dst_env, dst_net, _))
                        if dst_tenant == tenant_id
                            && dst_env == environment_id
                            && dst_net == network_id
                )
            });

        for mesh_id in mesh_ids.iter() {
            let hit = self
                .aliases
                .resolve_alias(tenant_id, environment_id, mesh_id, rest)
                .filter(|&id| {
                    matches!(
                        resolve_sandbox_network(id),
                        Some((dst_tenant, dst_env, _, dst_meshes))
                            if dst_tenant == tenant_id
                                && dst_env == environment_id
                                && dst_meshes.contains(mesh_id)
                    )
                });
            if let Some(id) = hit {
                match candidate {
                    None => candidate = Some(id),
                    Some(prev) if prev == id => {}
                    Some(_) => return InternalLookup::AmbiguousAlias,
                }
            }
        }

        match candidate {
            Some(id) => InternalLookup::Resolved(id),
            None => InternalLookup::NotFound,
        }
    }

    /// Process a raw DNS query wire message on behalf of a sandbox.
    ///
    /// `resolve_sandbox_network` maps an internal `JobId` to its
    /// `(tenant_id, environment_id, network_id, mesh_ids)` so neither
    /// `<shard>-<seq>.rvisor.internal`, `<alias>.<mesh>.mesh.rvisor.internal`, nor
    /// `<alias>.rvisor.internal` resolves to a target the asker could not reach by the rule
    /// that granted the name.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_query<F>(
        &self,
        query_wire: &[u8],
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        resolve_sandbox_network: F,
    ) -> DnsProxyOutcome
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
    {
        let Ok(mut req) = DnsMessage::parse(query_wire) else {
            return DnsProxyOutcome {
                response_wire: build_error_response(0, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        };

        let Some(question) = req.questions.first().cloned() else {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        };

        let qname = normalize_domain(&question.name);

        // 1. Internal `.rvisor.internal` resolution.
        let suffix_dot = format!(".{INTERNAL_DNS_SUFFIX}");
        if let Some(rest) = qname.strip_suffix(&suffix_dot) {
            let lookup = self.resolve_internal(
                rest,
                tenant_id,
                environment_id,
                network_id,
                mesh_ids,
                mesh_names,
                policy,
                &resolve_sandbox_network,
            );

            return match lookup {
                InternalLookup::Resolved(id) => {
                    let ip6 = self.address_config.sandbox_ipv6(id);
                    let mut answers = Vec::new();
                    if question.qtype == DNS_TYPE_AAAA || question.qtype == DNS_TYPE_ANY {
                        answers.push(DnsRecord {
                            name: qname.clone(),
                            rtype: DNS_TYPE_AAAA,
                            rclass: DNS_CLASS_IN,
                            ttl: 60,
                            rdata: ip6.octets().to_vec(),
                        });
                    }
                    let resp = DnsMessage {
                        id: req.id,
                        flags: 0x8580 | RCODE_NOERROR, // QR=1, AA=1, RD=1, RA=1
                        questions: vec![question],
                        answers,
                        authorities: Vec::new(),
                        additional: Vec::new(),
                    };
                    DnsProxyOutcome {
                        response_wire: resp.encode(),
                        learned_allowances: Vec::new(),
                        ambiguous_alias: false,
                    }
                }
                InternalLookup::NotFound | InternalLookup::AmbiguousAlias => DnsProxyOutcome {
                    response_wire: build_error_response(req.id, Some(question), RCODE_NXDOMAIN),
                    learned_allowances: Vec::new(),
                    ambiguous_alias: matches!(lookup, InternalLookup::AmbiguousAlias),
                },
            };
        }

        // 2. External domain policy check.
        let has_domain_rules = !policy.domain_rules.is_empty();
        if has_domain_rules && !policy.is_domain_allowed(&qname) {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_REFUSED),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }
        if !has_domain_rules
            && policy.cidr_rules.is_empty()
            && policy.default_action == crate::policy::RuleAction::Deny
        {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_REFUSED),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // 3. Clamp/insert EDNS0 OPT record advertising small UDP payload size (1232 bytes).
        req.additional.retain(|rr| rr.rtype != DNS_TYPE_OPT);
        req.additional.push(DnsRecord {
            name: String::new(),
            rtype: DNS_TYPE_OPT,
            rclass: EDNS0_UDP_PAYLOAD_SIZE,
            ttl: 0,
            rdata: Vec::new(),
        });
        let upstream_query = req.encode();

        // 4. Resolve via pluggable upstream.
        let raw_resp = match self
            .upstream
            .resolve(&upstream_query, &qname, question.qtype)
        {
            Ok(bytes) => bytes,
            Err(_) => {
                return DnsProxyOutcome {
                    response_wire: build_error_response(req.id, Some(question), RCODE_SERVFAIL),
                    learned_allowances: Vec::new(),
                    ambiguous_alias: false,
                };
            }
        };

        let Ok(mut resp) = DnsMessage::parse(&raw_resp) else {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_SERVFAIL),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        };

        // 5. Sanitize HTTPS (65) & SVCB (64) records by stripping ECH (SvcParamKey == 5).
        sanitize_rr_list(&mut resp.answers);
        sanitize_rr_list(&mut resp.authorities);
        sanitize_rr_list(&mut resp.additional);

        // Clamp any OPT record in the response to EDNS0_UDP_PAYLOAD_SIZE as well.
        for rr in &mut resp.additional {
            if rr.rtype == DNS_TYPE_OPT && rr.rclass > EDNS0_UDP_PAYLOAD_SIZE {
                rr.rclass = EDNS0_UDP_PAYLOAD_SIZE;
            }
        }

        // 6. Learn (dst_ip, domain, expiry) allowances from Answer A/AAAA records (following CNAMEs).
        let learned_allowances = extract_learned_allowances(&qname, &resp.answers, now_ms);

        DnsProxyOutcome {
            response_wire: resp.encode(),
            learned_allowances,
            ambiguous_alias: false,
        }
    }
}

fn sanitize_rr_list(rrs: &mut Vec<DnsRecord>) {
    let mut out = Vec::with_capacity(rrs.len());
    for mut rr in rrs.drain(..) {
        if rr.rtype == DNS_TYPE_HTTPS || rr.rtype == DNS_TYPE_SVCB {
            if let Some(clean_rdata) = strip_ech_from_svcb_rdata(&rr.rdata) {
                rr.rdata = clean_rdata;
                out.push(rr);
            }
            // Malformed HTTPS/SVCB record is dropped (fail closed).
        } else {
            out.push(rr);
        }
    }
    *rrs = out;
}

fn extract_learned_allowances(
    qname: &str,
    answers: &[DnsRecord],
    now_ms: u64,
) -> Vec<LearnedAllowance> {
    // Follow CNAME chain starting from qname.
    let mut valid_owners: HashSet<String> = HashSet::new();
    valid_owners.insert(normalize_domain(qname));

    let mut changed = true;
    while changed {
        changed = false;
        for rr in answers {
            if rr.rtype == DNS_TYPE_CNAME && valid_owners.contains(&normalize_domain(&rr.name)) {
                let mut cur = 0usize;
                if let Ok(target) = decode_dns_name(&rr.rdata, &mut cur) {
                    let norm_t = normalize_domain(&target);
                    if valid_owners.insert(norm_t) {
                        changed = true;
                    }
                }
            }
        }
    }

    let mut learned = Vec::new();
    for rr in answers {
        if !valid_owners.contains(&normalize_domain(&rr.name)) {
            continue;
        }
        let ip = match rr.rtype {
            DNS_TYPE_A if rr.rdata.len() == 4 => IpAddr::V4(Ipv4Addr::new(
                rr.rdata[0],
                rr.rdata[1],
                rr.rdata[2],
                rr.rdata[3],
            )),
            DNS_TYPE_AAAA if rr.rdata.len() == 16 => {
                let octets: [u8; 16] = rr.rdata.as_slice().try_into().unwrap();
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            _ => continue,
        };
        let ttl_secs = (rr.ttl as u64).clamp(MIN_LEARNED_TTL_SECS, MAX_LEARNED_TTL_SECS);
        learned.push(LearnedAllowance {
            dst_ip: ip,
            domain: normalize_domain(qname),
            expires_at_ms: now_ms.saturating_add(ttl_secs * 1000),
        });
    }
    learned
}

fn build_error_response(id: u16, question: Option<DnsQuestion>, rcode: u16) -> Vec<u8> {
    let msg = DnsMessage {
        id,
        flags: 0x8180 | (rcode & 0x000f),
        questions: question.into_iter().collect(),
        answers: Vec::new(),
        authorities: Vec::new(),
        additional: Vec::new(),
    };
    msg.encode()
}

// ============================================================================
// UDP/53 & TCP/53 Packet-Level DNS Responder (in-switch)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct TcpDnsKey {
    client_ip: IpAddr,
    server_ip: IpAddr,
    client_port: u16,
}

struct TcpDnsSession {
    server_seq: u32,
    client_next_seq: u32,
    rx_buf: Vec<u8>,
}

/// Result of processing one inbound TCP/53 packet through [`TcpDnsTable`].
#[derive(Clone, Debug, Default)]
pub struct TcpDnsOutcome {
    /// Response IP packets to enqueue back to the sandbox.
    pub replies: Vec<Vec<u8>>,
    /// Newly learned `(dst_ip, domain, expires_at_ms)` allowances.
    pub learned_allowances: Vec<LearnedAllowance>,
    /// Number of queries in this packet that hit an ambiguous internal short alias.
    pub ambiguous_aliases: u64,
}

/// Lightweight per-sandbox TCP/53 responder so guests using TCP DNS (RFC 1035 §4.2.2
/// 2-byte length-prefixed queries) talk directly to the switch's [`DnsProxy`].
#[derive(Default)]
pub struct TcpDnsTable {
    sessions: HashMap<TcpDnsKey, TcpDnsSession>,
    next_isn: u32,
}

impl TcpDnsTable {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            next_isn: 0x1000_0000,
        }
    }

    /// Handle one inbound TCP/53 IP packet from a sandbox and return response IP packet(s),
    /// newly learned allowances, and ambiguous-alias query count.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_tcp_packet<F>(
        &mut self,
        parsed: &crate::address::ParsedIpPacket,
        raw_pkt: &[u8],
        proxy: &DnsProxy<'_>,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        resolve_sandbox_network: F,
    ) -> TcpDnsOutcome
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
    {
        let TransportMeta::Tcp {
            src_port,
            dst_port: 53,
            seq,
            flags,
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            return TcpDnsOutcome::default();
        };

        let key = TcpDnsKey {
            client_ip: parsed.src_ip,
            server_ip: parsed.dst_ip,
            client_port: src_port,
        };

        if (flags & tcp_flags::RST) != 0 {
            self.sessions.remove(&key);
            return TcpDnsOutcome::default();
        }

        if (flags & tcp_flags::SYN) != 0 {
            let isn = self.next_isn;
            self.next_isn = self.next_isn.wrapping_add(64_000);
            let client_next = seq.wrapping_add(1);
            self.sessions.insert(
                key,
                TcpDnsSession {
                    server_seq: isn.wrapping_add(1),
                    client_next_seq: client_next,
                    rx_buf: Vec::new(),
                },
            );
            let syn_ack = build_tcp_reply(
                parsed.dst_ip,
                parsed.src_ip,
                53,
                src_port,
                isn,
                client_next,
                tcp_flags::SYN | tcp_flags::ACK,
                &[],
            );
            return TcpDnsOutcome {
                replies: vec![syn_ack],
                learned_allowances: Vec::new(),
                ambiguous_aliases: 0,
            };
        }

        let Some(sess) = self.sessions.get_mut(&key) else {
            return TcpDnsOutcome::default();
        };

        let mut replies = Vec::new();
        let mut all_learned = Vec::new();
        let mut ambiguous_aliases = 0u64;

        if payload_len > 0 {
            let data = &raw_pkt[payload_offset..payload_offset + payload_len];
            // Accept in-order bytes (simple stream append for switch-local TCP/53)
            if seq == sess.client_next_seq && sess.rx_buf.len() + data.len() <= 8192 {
                sess.rx_buf.extend_from_slice(data);
                sess.client_next_seq = sess.client_next_seq.wrapping_add(data.len() as u32);
            }

            // Process all complete 2-byte length-prefixed DNS messages.
            while sess.rx_buf.len() >= 2 {
                let msg_len = u16::from_be_bytes([sess.rx_buf[0], sess.rx_buf[1]]) as usize;
                if sess.rx_buf.len() < 2 + msg_len {
                    break;
                }
                let query_wire = sess.rx_buf[2..2 + msg_len].to_vec();
                sess.rx_buf.drain(..2 + msg_len);

                let outcome = proxy.handle_query(
                    &query_wire,
                    tenant_id,
                    environment_id,
                    network_id,
                    mesh_ids,
                    mesh_names,
                    policy,
                    now_ms,
                    &resolve_sandbox_network,
                );
                all_learned.extend(outcome.learned_allowances);
                ambiguous_aliases += u64::from(outcome.ambiguous_alias);

                let mut tcp_payload = Vec::with_capacity(2 + outcome.response_wire.len());
                tcp_payload.extend_from_slice(&(outcome.response_wire.len() as u16).to_be_bytes());
                tcp_payload.extend_from_slice(&outcome.response_wire);

                let pkt = build_tcp_reply(
                    parsed.dst_ip,
                    parsed.src_ip,
                    53,
                    src_port,
                    sess.server_seq,
                    sess.client_next_seq,
                    tcp_flags::ACK | tcp_flags::PSH,
                    &tcp_payload,
                );
                sess.server_seq = sess.server_seq.wrapping_add(tcp_payload.len() as u32);
                replies.push(pkt);
            }
        }

        if (flags & tcp_flags::FIN) != 0 {
            sess.client_next_seq = sess.client_next_seq.wrapping_add(1);
            let fin_ack = build_tcp_reply(
                parsed.dst_ip,
                parsed.src_ip,
                53,
                src_port,
                sess.server_seq,
                sess.client_next_seq,
                tcp_flags::FIN | tcp_flags::ACK,
                &[],
            );
            replies.push(fin_ack);
            self.sessions.remove(&key);
        }

        TcpDnsOutcome {
            replies,
            learned_allowances: all_learned,
            ambiguous_aliases,
        }
    }
}

/// Build an IPv4 or IPv6 UDP reply packet swapping `(dst_ip, 53)` -> `(src_ip, src_port)`.
pub fn build_udp_dns_reply(
    server_ip: IpAddr,
    client_ip: IpAddr,
    client_port: u16,
    dns_response: &[u8],
) -> Option<Vec<u8>> {
    match (server_ip, client_ip) {
        (IpAddr::V4(s), IpAddr::V4(c)) => {
            Some(build_ipv4_udp_packet(s, c, 53, client_port, dns_response))
        }
        (IpAddr::V6(s), IpAddr::V6(c)) => {
            Some(build_ipv6_udp_packet(s, c, 53, client_port, dns_response))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tcp_reply(
    src_ip: IpAddr,
    dst_ip: IpAddr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    match (src_ip, dst_ip) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            build_ipv4_tcp_packet(s, d, src_port, dst_port, seq, ack, flags, 65535, payload)
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            build_ipv6_tcp_packet(s, d, src_port, dst_port, seq, ack, flags, 65535, payload)
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn internal_job_id_and_alias_resolution_enforces_tenant_isolation() {
        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let sb_a = JobId::new(2, 42);
        let sb_b = JobId::new(2, 99);
        aliases.set_alias(1, 0, 10, "api", sb_a);
        aliases.set_alias(2, 0, 20, "api", sb_b);

        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();
        let resolve = |id| {
            if id == sb_a {
                Some((1, 0, 10, MeshSet::EMPTY))
            } else if id == sb_b {
                Some((2, 0, 20, MeshSet::EMPTY))
            } else {
                None
            }
        };

        // Tenant 1 resolves its own alias "api.rvisor.internal" -> sb_a's IPv6!
        let q = build_dns_query(1, "api.rvisor.internal", DNS_TYPE_AAAA);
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
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert!(!out.ambiguous_alias);
        assert_eq!(resp.answers.len(), 1);
        assert_eq!(resp.answers[0].rdata, addr_cfg.sandbox_ipv6(sb_a).octets());

        // Tenant 1 resolves sb_b by ID -> different network -> NXDOMAIN (no oracle)!
        let q_cross = build_dns_query(2, "2-99.rvisor.internal", DNS_TYPE_AAAA);
        let out_cross = proxy.handle_query(
            &q_cross,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let resp_cross = DnsMessage::parse(&out_cross.response_wire).unwrap();
        assert_eq!(resp_cross.rcode(), RCODE_NXDOMAIN);
        assert!(!out_cross.ambiguous_alias);
        assert!(resp_cross.answers.is_empty());
    }

    #[test]
    fn internal_dns_resolves_shared_mesh_job_id_and_alias_precedence() {
        use crate::location::MESH_ID_BIT;

        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let mesh_a = MESH_ID_BIT | 1;
        let mesh_b = MESH_ID_BIT | 2;
        let sb_home = JobId::new(1, 10);
        let sb_ma = JobId::new(1, 20);
        let sb_mb = JobId::new(1, 30);

        aliases.set_alias(1, 0, 10, "svc", sb_home);
        aliases.set_alias(1, 0, mesh_a, "svc", sb_ma);
        aliases.set_alias(1, 0, mesh_a, "mesh-svc", sb_ma);
        aliases.set_alias(1, 0, mesh_b, "mesh-svc", sb_mb);

        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();
        let meshes_ab = MeshSet::new(&[mesh_a, mesh_b]).unwrap();
        let names_ab =
            MeshNames::validate_for(meshes_ab, &[Some("alpha".into()), Some("beta".into())])
                .unwrap();
        let meshes_ba = MeshSet::new(&[mesh_b, mesh_a]).unwrap();
        let names_ba =
            MeshNames::validate_for(meshes_ba, &[Some("beta".into()), Some("alpha".into())])
                .unwrap();
        let resolve = |id| {
            if id == sb_home {
                Some((1, 0, 10, MeshSet::EMPTY))
            } else if id == sb_ma {
                Some((1, 0, 20, MeshSet::new(&[mesh_a]).unwrap()))
            } else if id == sb_mb {
                Some((1, 0, 99, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        };

        let unknown_name = "unknown.rvisor.internal";
        let q_unknown = build_dns_query(4, unknown_name, DNS_TYPE_AAAA);
        let out_unknown = proxy.handle_query(
            &q_unknown, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve,
        );
        let resp_unknown = DnsMessage::parse(&out_unknown.response_wire).unwrap();
        assert_eq!(resp_unknown.rcode(), RCODE_NXDOMAIN);
        assert!(resp_unknown.answers.is_empty());
        assert!(!out_unknown.ambiguous_alias);

        // Home network alias and mesh alias naming different jobs -> ambiguous NXDOMAIN
        // (byte-identical to unknown name), while qualified mesh name answers the mesh target.
        let q = build_dns_query(1, "svc.rvisor.internal", DNS_TYPE_AAAA);
        let out = proxy.handle_query(&q, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve);
        assert!(out.ambiguous_alias);
        assert_same_negative_dns_reply(
            "svc.rvisor.internal",
            &out.response_wire,
            unknown_name,
            &out_unknown.response_wire,
        );
        let q_svc_alpha = build_dns_query(11, "svc.alpha.mesh.rvisor.internal", DNS_TYPE_AAAA);
        let out_svc_alpha = proxy.handle_query(
            &q_svc_alpha,
            1,
            0,
            10,
            meshes_ab,
            &names_ab,
            &policy,
            1000,
            resolve,
        );
        assert!(!out_svc_alpha.ambiguous_alias);
        let resp_svc_alpha = DnsMessage::parse(&out_svc_alpha.response_wire).unwrap();
        assert_eq!(resp_svc_alpha.rcode(), RCODE_NOERROR);
        assert_eq!(
            resp_svc_alpha.answers[0].rdata,
            addr_cfg.sandbox_ipv6(sb_ma).octets()
        );

        // Same alias in two meshes naming different jobs -> ambiguous NXDOMAIN regardless of
        // mesh declaration order; qualified names disambiguate each target.
        let q_m = build_dns_query(2, "mesh-svc.rvisor.internal", DNS_TYPE_AAAA);
        let out_ab =
            proxy.handle_query(&q_m, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve);
        assert!(out_ab.ambiguous_alias);
        assert_same_negative_dns_reply(
            "mesh-svc.rvisor.internal",
            &out_ab.response_wire,
            unknown_name,
            &out_unknown.response_wire,
        );

        let out_ba =
            proxy.handle_query(&q_m, 1, 0, 10, meshes_ba, &names_ba, &policy, 1000, resolve);
        assert!(out_ba.ambiguous_alias);
        assert_same_negative_dns_reply(
            "mesh-svc.rvisor.internal",
            &out_ba.response_wire,
            unknown_name,
            &out_unknown.response_wire,
        );

        let q_m_alpha = build_dns_query(12, "mesh-svc.alpha.mesh.rvisor.internal", DNS_TYPE_AAAA);
        let out_m_alpha = proxy.handle_query(
            &q_m_alpha, 1, 0, 10, meshes_ba, &names_ba, &policy, 1000, resolve,
        );
        assert!(!out_m_alpha.ambiguous_alias);
        let resp_m_alpha = DnsMessage::parse(&out_m_alpha.response_wire).unwrap();
        assert_eq!(resp_m_alpha.rcode(), RCODE_NOERROR);
        assert_eq!(
            resp_m_alpha.answers[0].rdata,
            addr_cfg.sandbox_ipv6(sb_ma).octets()
        );

        let q_m_beta = build_dns_query(13, "mesh-svc.beta.mesh.rvisor.internal", DNS_TYPE_AAAA);
        let out_m_beta = proxy.handle_query(
            &q_m_beta, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve,
        );
        assert!(!out_m_beta.ambiguous_alias);
        let resp_m_beta = DnsMessage::parse(&out_m_beta.response_wire).unwrap();
        assert_eq!(resp_m_beta.rcode(), RCODE_NOERROR);
        assert_eq!(
            resp_m_beta.answers[0].rdata,
            addr_cfg.sandbox_ipv6(sb_mb).octets()
        );

        // Non-member gets NXDOMAIN (not ambiguous) for both short and qualified mesh aliases.
        let out_none = proxy.handle_query(
            &q_m,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert!(!out_none.ambiguous_alias);
        assert_eq!(
            DnsMessage::parse(&out_none.response_wire).unwrap().rcode(),
            RCODE_NXDOMAIN
        );
        let out_none_qual = proxy.handle_query(
            &q_m_alpha,
            1,
            0,
            10,
            MeshSet::EMPTY,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert!(!out_none_qual.ambiguous_alias);
        assert_same_negative_dns_reply(
            "mesh-svc.alpha.mesh.rvisor.internal",
            &out_none_qual.response_wire,
            unknown_name,
            &out_unknown.response_wire,
        );

        // Job-id resolves across different home networks when a mesh is shared in the same tenant
        // and environment.
        let q_id = build_dns_query(3, "1-30.rvisor.internal", DNS_TYPE_AAAA);
        let out_id = proxy.handle_query(
            &q_id, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve,
        );
        assert!(!out_id.ambiguous_alias);
        let resp_id = DnsMessage::parse(&out_id.response_wire).unwrap();
        assert_eq!(resp_id.rcode(), RCODE_NOERROR);
        assert_eq!(
            resp_id.answers[0].rdata,
            addr_cfg.sandbox_ipv6(sb_mb).octets()
        );

        // Same mesh id in another tenant gets the same negative answer as an unknown name.
        let out_other_tenant =
            proxy.handle_query(&q_id, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, |id| {
                if id == sb_mb {
                    Some((2, 0, 99, MeshSet::new(&[mesh_b]).unwrap()))
                } else {
                    None
                }
            });
        assert!(!out_other_tenant.ambiguous_alias);
        let resp_other_tenant = DnsMessage::parse(&out_other_tenant.response_wire).unwrap();
        assert_eq!(resp_other_tenant.rcode(), resp_unknown.rcode());
        assert_eq!(resp_other_tenant.answers.len(), resp_unknown.answers.len());

        // Same tenant and mesh id in another environment also gets NXDOMAIN.
        let out_other_env =
            proxy.handle_query(&q_id, 1, 1, 10, meshes_ab, &names_ab, &policy, 1000, |id| {
                if id == sb_mb {
                    Some((1, 2, 99, MeshSet::new(&[mesh_b]).unwrap()))
                } else {
                    None
                }
            });
        assert!(!out_other_env.ambiguous_alias);
        let resp_other_env = DnsMessage::parse(&out_other_env.response_wire).unwrap();
        assert_eq!(resp_other_env.rcode(), resp_unknown.rcode());
        assert_eq!(resp_other_env.answers.len(), resp_unknown.answers.len());

        // Mesh alias registered under another tenant is not resolved by tenant 1.
        aliases.set_alias(2, 0, mesh_b, "other-tenant-svc", sb_mb);
        let q_other_alias = build_dns_query(5, "other-tenant-svc.rvisor.internal", DNS_TYPE_AAAA);
        let out_other_alias = proxy.handle_query(
            &q_other_alias,
            1,
            0,
            10,
            meshes_ab,
            &names_ab,
            &policy,
            1000,
            |id| {
                if id == sb_mb {
                    Some((2, 0, 99, MeshSet::new(&[mesh_b]).unwrap()))
                } else {
                    None
                }
            },
        );
        assert!(!out_other_alias.ambiguous_alias);
        let resp_other_alias = DnsMessage::parse(&out_other_alias.response_wire).unwrap();
        assert_eq!(resp_other_alias.rcode(), resp_unknown.rcode());
        assert_eq!(resp_other_alias.answers.len(), resp_unknown.answers.len());

        // Mesh alias registered under environment 2 is not resolved by an asker in environment 1.
        aliases.set_alias(1, 2, mesh_b, "other-env-svc", sb_mb);
        let q_other_env_alias = build_dns_query(6, "other-env-svc.rvisor.internal", DNS_TYPE_AAAA);
        let out_other_env_alias = proxy.handle_query(
            &q_other_env_alias,
            1,
            1,
            10,
            meshes_ab,
            &names_ab,
            &policy,
            1000,
            |id| {
                if id == sb_mb {
                    Some((1, 2, 99, MeshSet::new(&[mesh_b]).unwrap()))
                } else {
                    None
                }
            },
        );
        assert!(!out_other_env_alias.ambiguous_alias);
        let resp_other_env_alias = DnsMessage::parse(&out_other_env_alias.response_wire).unwrap();
        assert_eq!(resp_other_env_alias.rcode(), resp_unknown.rcode());
        assert_eq!(
            resp_other_env_alias.answers.len(),
            resp_unknown.answers.len()
        );
    }

    #[test]
    fn mesh_alias_validates_target_tenant_env_and_exact_mesh_with_fallback() {
        use crate::location::MESH_ID_BIT;

        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();

        let mesh_1 = MESH_ID_BIT | 0x10;
        let mesh_2 = MESH_ID_BIT | 0x20;
        let meshes_12 = MeshSet::new(&[mesh_1, mesh_2]).unwrap();
        let set_m1 = MeshSet::new(&[mesh_1]).unwrap();
        let set_m2 = MeshSet::new(&[mesh_2]).unwrap();

        let target_removed = JobId::new(3, 1);
        let target_other_shared_mesh = JobId::new(3, 2);
        let target_wrong_tenant = JobId::new(3, 3);
        let target_wrong_env = JobId::new(3, 4);
        let target_gone = JobId::new(3, 5);
        let target_m2_live = JobId::new(3, 6);

        aliases.set_alias(1, 7, mesh_1, "removed", target_removed);
        aliases.set_alias(1, 7, mesh_1, "only-m2", target_other_shared_mesh);
        aliases.set_alias(1, 7, mesh_1, "wrong-tenant", target_wrong_tenant);
        aliases.set_alias(1, 7, mesh_1, "wrong-env", target_wrong_env);
        aliases.set_alias(1, 7, mesh_1, "gone", target_gone);
        // Same alias in M1 (stale target not in M1) and M2 (live target in M2): falls through to M2.
        aliases.set_alias(1, 7, mesh_1, "fallback", target_other_shared_mesh);
        aliases.set_alias(1, 7, mesh_2, "fallback", target_m2_live);

        let resolve = |id| {
            if id == target_removed {
                Some((1, 7, 20, MeshSet::EMPTY))
            } else if id == target_other_shared_mesh {
                // Target shares mesh_2 with the asker, NOT mesh_1 where the alias lives.
                Some((1, 7, 21, set_m2))
            } else if id == target_wrong_tenant {
                Some((2, 7, 22, set_m1))
            } else if id == target_wrong_env {
                Some((1, 8, 23, set_m1))
            } else if id == target_m2_live {
                Some((1, 7, 24, set_m2))
            } else {
                None
            }
        };

        let unknown_name = "does-not-exist.rvisor.internal";
        let unknown_out = proxy.handle_query(
            &build_dns_query(1, unknown_name, DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );

        // Target left mesh_1 -> byte-identical negative reply.
        let removed_name = "removed.rvisor.internal";
        let removed_out = proxy.handle_query(
            &build_dns_query(2, removed_name, DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert_same_negative_dns_reply(
            removed_name,
            &removed_out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );

        // Target belongs to another shared mesh (mesh_2) but NOT mesh_1 -> byte-identical negative.
        let only_m2_name = "only-m2.rvisor.internal";
        let only_m2_out = proxy.handle_query(
            &build_dns_query(3, only_m2_name, DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert_same_negative_dns_reply(
            only_m2_name,
            &only_m2_out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );

        // Target has wrong tenant -> byte-identical negative.
        let wrong_tenant_name = "wrong-tenant.rvisor.internal";
        let wrong_tenant_out = proxy.handle_query(
            &build_dns_query(4, wrong_tenant_name, DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert_same_negative_dns_reply(
            wrong_tenant_name,
            &wrong_tenant_out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );

        // Target has wrong environment -> byte-identical negative.
        let wrong_env_name = "wrong-env.rvisor.internal";
        let wrong_env_out = proxy.handle_query(
            &build_dns_query(5, wrong_env_name, DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert_same_negative_dns_reply(
            wrong_env_name,
            &wrong_env_out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );

        // Target unknown to resolve_sandbox_network (gone) -> byte-identical negative.
        let gone_name = "gone.rvisor.internal";
        let gone_out = proxy.handle_query(
            &build_dns_query(6, gone_name, DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert_same_negative_dns_reply(
            gone_name,
            &gone_out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );

        // Non-qualifying hit in mesh_1 falls through to qualifying hit in mesh_2.
        let fallback_out = proxy.handle_query(
            &build_dns_query(7, "fallback.rvisor.internal", DNS_TYPE_AAAA),
            1,
            7,
            10,
            meshes_12,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert!(!fallback_out.ambiguous_alias);
        let fallback_resp = DnsMessage::parse(&fallback_out.response_wire).unwrap();
        assert_eq!(fallback_resp.rcode(), RCODE_NOERROR);
        assert_eq!(fallback_resp.answers.len(), 1);
        assert_eq!(
            fallback_resp.answers[0].rdata,
            addr_cfg.sandbox_ipv6(target_m2_live).octets()
        );
    }

    #[test]
    fn home_network_alias_validates_target_network_tenant_env_and_presence() {
        use crate::location::MESH_ID_BIT;

        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();

        let mesh_1 = MESH_ID_BIT | 0x30;
        let set_m1 = MeshSet::new(&[mesh_1]).unwrap();

        let target_ok = JobId::new(4, 1);
        let target_wrong_net = JobId::new(4, 2);
        let target_wrong_tenant = JobId::new(4, 3);
        let target_wrong_env = JobId::new(4, 4);
        let target_gone = JobId::new(4, 5);
        let target_mesh_fallback = JobId::new(4, 6);

        aliases.set_alias(1, 5, 10, "ok", target_ok);
        aliases.set_alias(1, 5, 10, "wrong-net", target_wrong_net);
        aliases.set_alias(1, 5, 10, "wrong-tenant", target_wrong_tenant);
        aliases.set_alias(1, 5, 10, "wrong-env", target_wrong_env);
        aliases.set_alias(1, 5, 10, "gone", target_gone);
        // Stale home-network alias falls through to qualifying mesh alias.
        aliases.set_alias(1, 5, 10, "home-stale-mesh-live", target_wrong_net);
        aliases.set_alias(1, 5, mesh_1, "home-stale-mesh-live", target_mesh_fallback);

        let resolve = |id| {
            if id == target_ok {
                Some((1, 5, 10, MeshSet::EMPTY))
            } else if id == target_wrong_net {
                Some((1, 5, 20, MeshSet::EMPTY))
            } else if id == target_wrong_tenant {
                Some((2, 5, 10, MeshSet::EMPTY))
            } else if id == target_wrong_env {
                Some((1, 6, 10, MeshSet::EMPTY))
            } else if id == target_mesh_fallback {
                Some((1, 5, 99, set_m1))
            } else {
                None
            }
        };

        let unknown_name = "does-not-exist.rvisor.internal";
        let unknown_out = proxy.handle_query(
            &build_dns_query(10, unknown_name, DNS_TYPE_AAAA),
            1,
            5,
            10,
            set_m1,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );

        // Matching (tenant, env, network_id) resolves positively.
        let ok_out = proxy.handle_query(
            &build_dns_query(11, "ok.rvisor.internal", DNS_TYPE_AAAA),
            1,
            5,
            10,
            set_m1,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        let ok_resp = DnsMessage::parse(&ok_out.response_wire).unwrap();
        assert_eq!(ok_resp.rcode(), RCODE_NOERROR);
        assert_eq!(ok_resp.answers.len(), 1);
        assert_eq!(
            ok_resp.answers[0].rdata,
            addr_cfg.sandbox_ipv6(target_ok).octets()
        );

        // Wrong home network, wrong tenant, wrong environment, or missing job -> byte-identical negative.
        for (txid, name) in [
            (12u16, "wrong-net.rvisor.internal"),
            (13, "wrong-tenant.rvisor.internal"),
            (14, "wrong-env.rvisor.internal"),
            (15, "gone.rvisor.internal"),
        ] {
            let out = proxy.handle_query(
                &build_dns_query(txid, name, DNS_TYPE_AAAA),
                1,
                5,
                10,
                set_m1,
                &MeshNames::EMPTY,
                &policy,
                1000,
                resolve,
            );
            assert_same_negative_dns_reply(
                name,
                &out.response_wire,
                unknown_name,
                &unknown_out.response_wire,
            );
        }

        // Non-qualifying home-network alias falls through to qualifying mesh alias.
        let fallthrough_out = proxy.handle_query(
            &build_dns_query(16, "home-stale-mesh-live.rvisor.internal", DNS_TYPE_AAAA),
            1,
            5,
            10,
            set_m1,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert!(!fallthrough_out.ambiguous_alias);
        let fallthrough_resp = DnsMessage::parse(&fallthrough_out.response_wire).unwrap();
        assert_eq!(fallthrough_resp.rcode(), RCODE_NOERROR);
        assert_eq!(fallthrough_resp.answers.len(), 1);
        assert_eq!(
            fallthrough_resp.answers[0].rdata,
            addr_cfg.sandbox_ipv6(target_mesh_fallback).octets()
        );
    }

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

    #[test]
    fn qualified_mesh_dns_resolution_and_refusals() {
        use crate::location::MESH_ID_BIT;

        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();

        let mesh_a = MESH_ID_BIT | 0x101;
        let mesh_b = MESH_ID_BIT | 0x102;
        let mesh_unnamed = MESH_ID_BIT | 0x103;
        let asker_meshes = MeshSet::new(&[mesh_a, mesh_b, mesh_unnamed]).unwrap();
        let asker_names = MeshNames::validate_for(
            asker_meshes,
            &[Some("Backend".into()), Some("cache".into()), None],
        )
        .unwrap();

        let sb_a = JobId::new(1, 30);
        let sb_b = JobId::new(1, 31);
        let sb_unnamed = JobId::new(1, 32);
        let sb_wrong_tenant = JobId::new(1, 33);
        let sb_wrong_env = JobId::new(1, 34);
        let sb_not_member = JobId::new(1, 35);

        aliases.set_alias(1, 4, mesh_a, "db", sb_a);
        aliases.set_alias(1, 4, mesh_b, "only-cache", sb_b);
        aliases.set_alias(1, 4, mesh_unnamed, "bare", sb_unnamed);
        // Even if a job-id-like string were stored in the directory, qualified lookup refuses it.
        aliases.set_alias(1, 4, mesh_a, "1-30", sb_a);
        aliases.set_alias(1, 4, mesh_a, "wrong-tenant", sb_wrong_tenant);
        aliases.set_alias(1, 4, mesh_a, "wrong-env", sb_wrong_env);
        aliases.set_alias(1, 4, mesh_a, "left-mesh", sb_not_member);

        let resolve = |id| {
            if id == sb_a {
                Some((1, 4, 20, MeshSet::new(&[mesh_a]).unwrap()))
            } else if id == sb_b {
                Some((1, 4, 21, MeshSet::new(&[mesh_b]).unwrap()))
            } else if id == sb_unnamed {
                Some((1, 4, 22, MeshSet::new(&[mesh_unnamed]).unwrap()))
            } else if id == sb_wrong_tenant {
                Some((2, 4, 23, MeshSet::new(&[mesh_a]).unwrap()))
            } else if id == sb_wrong_env {
                Some((1, 9, 24, MeshSet::new(&[mesh_a]).unwrap()))
            } else if id == sb_not_member {
                Some((1, 4, 25, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        };

        // Valid qualified name resolves, including raw uppercase/mixed-case wire labels.
        for (txid, raw_labels) in [
            (
                1u16,
                &[
                    b"db".as_slice(),
                    b"backend",
                    b"mesh",
                    b"rvisor",
                    b"internal",
                ][..],
            ),
            (
                2,
                &[
                    b"DB".as_slice(),
                    b"BACKEND",
                    b"MESH",
                    b"RVISOR",
                    b"INTERNAL",
                ][..],
            ),
            (
                3,
                &[
                    b"Db".as_slice(),
                    b"BaCkEnD",
                    b"MeSh",
                    b"RvIsOr",
                    b"InTeRnAl",
                ][..],
            ),
        ] {
            let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_AAAA);
            let out = proxy.handle_query(
                &q,
                1,
                4,
                10,
                asker_meshes,
                &asker_names,
                &policy,
                1000,
                resolve,
            );
            assert!(!out.ambiguous_alias);
            let resp = DnsMessage::parse(&out.response_wire).unwrap();
            assert_eq!(resp.rcode(), RCODE_NOERROR);
            assert_eq!(resp.answers.len(), 1);
            assert_eq!(resp.answers[0].rdata, addr_cfg.sandbox_ipv6(sb_a).octets());
        }

        // Unnamed membership resolves by short alias, has no qualified form.
        let q_bare = build_dns_query(4, "bare.rvisor.internal", DNS_TYPE_AAAA);
        let out_bare = proxy.handle_query(
            &q_bare,
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert_eq!(
            DnsMessage::parse(&out_bare.response_wire).unwrap().answers[0].rdata,
            addr_cfg.sandbox_ipv6(sb_unnamed).octets()
        );

        let unknown_name = "no-such-name.rvisor.internal";
        let unknown_out = proxy.handle_query(
            &build_dns_query(10, unknown_name, DNS_TYPE_AAAA),
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(!unknown_out.ambiguous_alias);

        // Every malformed / unauthorized qualified name produces the exact same NXDOMAIN bytes.
        let refused_names = [
            "db.other-mesh.mesh.rvisor.internal",
            "only-cache.backend.mesh.rvisor.internal",
            "unknown.backend.mesh.rvisor.internal",
            "wrong-tenant.backend.mesh.rvisor.internal",
            "wrong-env.backend.mesh.rvisor.internal",
            "left-mesh.backend.mesh.rvisor.internal",
            "1-30.backend.mesh.rvisor.internal",
            "backend.mesh.rvisor.internal",
            "a.db.backend.mesh.rvisor.internal",
            "db.backend.rvisor.internal",
        ];
        for (idx, name) in refused_names.iter().enumerate() {
            let q = build_dns_query(20 + idx as u16, name, DNS_TYPE_AAAA);
            let out = proxy.handle_query(
                &q,
                1,
                4,
                10,
                asker_meshes,
                &asker_names,
                &policy,
                1000,
                resolve,
            );
            assert!(
                !out.ambiguous_alias,
                "qualified refusal must not set ambiguous_alias: {name}"
            );
            assert_same_negative_dns_reply(
                name,
                &out.response_wire,
                unknown_name,
                &unknown_out.response_wire,
            );
        }

        // Raw wire labels containing literal `.` bytes fail `decode_dns_name` with FORMERR.
        for (txid, raw_labels) in [
            (
                40u16,
                &[b".backend".as_slice(), b"mesh", b"rvisor", b"internal"][..],
            ),
            (
                41,
                &[b"db.".as_slice(), b"mesh", b"rvisor", b"internal"][..],
            ),
            (42, &[b".".as_slice(), b"mesh", b"rvisor", b"internal"][..]),
        ] {
            let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_AAAA);
            let out = proxy.handle_query(
                &q,
                1,
                4,
                10,
                asker_meshes,
                &asker_names,
                &policy,
                1000,
                resolve,
            );
            assert!(!out.ambiguous_alias);
            let resp = DnsMessage::parse(&out.response_wire).unwrap();
            assert_eq!(resp.rcode(), RCODE_FORMERR);
            assert!(resp.answers.is_empty());
        }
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
            tenant_id: TenantId,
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

    #[test]
    fn reserved_mesh_alias_is_refused_in_short_and_qualified_forms() {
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
        let policy = EgressPolicy::deny_all();

        let mesh_backend = MESH_ID_BIT | 0x301;
        let mesh_named_mesh = MESH_ID_BIT | 0x302;
        let asker_meshes = MeshSet::new(&[mesh_backend, mesh_named_mesh]).unwrap();
        let asker_names =
            MeshNames::validate_for(asker_meshes, &[Some("backend".into()), Some("mesh".into())])
                .unwrap();

        let sb_home = JobId::new(1, 50);
        let sb_backend = JobId::new(1, 51);
        let sb_mesh = JobId::new(1, 52);

        // Register literal alias "mesh" in home network and both meshes, plus normal aliases.
        inner_aliases.set_alias(1, 4, 10, "mesh", sb_home);
        inner_aliases.set_alias(1, 4, mesh_backend, "mesh", sb_backend);
        inner_aliases.set_alias(1, 4, mesh_named_mesh, "mesh", sb_mesh);
        inner_aliases.set_alias(1, 4, 10, "home-svc", sb_home);
        inner_aliases.set_alias(1, 4, mesh_backend, "db", sb_backend);
        inner_aliases.set_alias(1, 4, mesh_named_mesh, "other", sb_mesh);

        let resolve = |id| {
            if id == sb_home {
                Some((1, 4, 10, MeshSet::EMPTY))
            } else if id == sb_backend {
                Some((1, 4, 20, MeshSet::new(&[mesh_backend]).unwrap()))
            } else if id == sb_mesh {
                Some((1, 4, 21, MeshSet::new(&[mesh_named_mesh]).unwrap()))
            } else {
                None
            }
        };

        let unknown_name = "no-such-name.rvisor.internal";
        let unknown_out = proxy.handle_query(
            &build_dns_query(1, unknown_name, DNS_TYPE_AAAA),
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(!unknown_out.ambiguous_alias);

        // Reserved label `mesh` is refused before consulting the alias directory,
        // returning byte-identical NXDOMAIN with ambiguous_alias == false.
        aliases.reset();
        for (idx, name) in [
            "mesh.rvisor.internal",
            "mesh.backend.mesh.rvisor.internal",
            "mesh.mesh.mesh.rvisor.internal",
        ]
        .iter()
        .enumerate()
        {
            let q = build_dns_query(10 + idx as u16, name, DNS_TYPE_AAAA);
            let out = proxy.handle_query(
                &q,
                1,
                4,
                10,
                asker_meshes,
                &asker_names,
                &policy,
                1000,
                resolve,
            );
            assert!(
                !out.ambiguous_alias,
                "reserved mesh alias must not be marked ambiguous: {name}"
            );
            assert_same_negative_dns_reply(
                name,
                &out.response_wire,
                unknown_name,
                &unknown_out.response_wire,
            );
        }
        assert_eq!(
            aliases.calls(),
            0,
            "reserved `mesh` alias must be refused before consulting the alias directory"
        );

        // Other entries in the alias directory still resolve normally.
        for (idx, (name, expected)) in [
            ("home-svc.rvisor.internal", sb_home),
            ("db.rvisor.internal", sb_backend),
            ("db.backend.mesh.rvisor.internal", sb_backend),
            ("other.mesh.mesh.rvisor.internal", sb_mesh),
        ]
        .iter()
        .enumerate()
        {
            let q = build_dns_query(20 + idx as u16, name, DNS_TYPE_AAAA);
            let out = proxy.handle_query(
                &q,
                1,
                4,
                10,
                asker_meshes,
                &asker_names,
                &policy,
                1000,
                resolve,
            );
            assert!(!out.ambiguous_alias);
            let resp = DnsMessage::parse(&out.response_wire).unwrap();
            assert_eq!(resp.rcode(), RCODE_NOERROR);
            assert_eq!(resp.answers.len(), 1);
            assert_eq!(
                resp.answers[0].rdata,
                addr_cfg.sandbox_ipv6(*expected).octets()
            );
        }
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
        fn resolve(
            &self,
            _query_wire: &[u8],
            _qname: &str,
            _qtype: u16,
        ) -> Result<Vec<u8>, DnsError> {
            Ok(self.response.clone())
        }
    }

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

        let resolve =
            |id| (id == sb_db).then_some((1, 4, 20, MeshSet::new(&[mesh_backend]).unwrap()));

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
    fn short_alias_same_job_answers_and_reachability_clears_ambiguity() {
        use crate::location::MESH_ID_BIT;

        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();

        let mesh_a = MESH_ID_BIT | 0x201;
        let mesh_b = MESH_ID_BIT | 0x202;
        let asker_meshes = MeshSet::new(&[mesh_a, mesh_b]).unwrap();
        let asker_names =
            MeshNames::validate_for(asker_meshes, &[Some("a".into()), Some("b".into())]).unwrap();

        let sb_shared = JobId::new(2, 1);
        let sb_other_env = JobId::new(2, 2);
        let sb_left_mesh = JobId::new(2, 3);
        let sb_live_b = JobId::new(2, 4);

        // Same job in both meshes.
        aliases.set_alias(1, 3, mesh_a, "same-two-meshes", sb_shared);
        aliases.set_alias(1, 3, mesh_b, "same-two-meshes", sb_shared);

        // Same job in home network (10) and mesh_a.
        aliases.set_alias(1, 3, 10, "same-home-and-mesh", sb_shared);
        aliases.set_alias(1, 3, mesh_a, "same-home-and-mesh", sb_shared);

        // Different jobs, but mesh_a target is in another environment -> mesh_b target wins.
        aliases.set_alias(1, 3, mesh_a, "env-filtered", sb_other_env);
        aliases.set_alias(1, 3, mesh_b, "env-filtered", sb_live_b);

        // Different jobs, but mesh_a target left mesh_a -> mesh_b target wins.
        aliases.set_alias(1, 3, mesh_a, "left-filtered", sb_left_mesh);
        aliases.set_alias(1, 3, mesh_b, "left-filtered", sb_live_b);

        let resolve = |id| {
            if id == sb_shared {
                Some((1, 3, 10, asker_meshes))
            } else if id == sb_other_env {
                Some((1, 99, 20, MeshSet::new(&[mesh_a]).unwrap()))
            } else if id == sb_left_mesh {
                Some((1, 3, 21, MeshSet::EMPTY))
            } else if id == sb_live_b {
                Some((1, 3, 22, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        };

        for (txid, name, expected) in [
            (1u16, "same-two-meshes.rvisor.internal", sb_shared),
            (2, "same-home-and-mesh.rvisor.internal", sb_shared),
            (3, "env-filtered.rvisor.internal", sb_live_b),
            (4, "left-filtered.rvisor.internal", sb_live_b),
        ] {
            let out = proxy.handle_query(
                &build_dns_query(txid, name, DNS_TYPE_AAAA),
                1,
                3,
                10,
                asker_meshes,
                &asker_names,
                &policy,
                1000,
                resolve,
            );
            assert!(!out.ambiguous_alias, "{name} should not be ambiguous");
            let resp = DnsMessage::parse(&out.response_wire).unwrap();
            assert_eq!(resp.rcode(), RCODE_NOERROR);
            assert_eq!(resp.answers.len(), 1);
            assert_eq!(
                resp.answers[0].rdata,
                addr_cfg.sandbox_ipv6(expected).octets()
            );
        }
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
}
