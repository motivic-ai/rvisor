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
use crate::api_alias::AliasAnswer;
use crate::location::{MeshNames, MeshSet};
use crate::policy::{EgressPolicy, LearnedAllowance, normalize_domain};

/// DNS RR type A (IPv4 address).
pub const DNS_TYPE_A: u16 = 1;
/// DNS RR type NS (authoritative name server).
pub const DNS_TYPE_NS: u16 = 2;
/// DNS RR type MD (mail destination, obsolete RFC 1035 §3.3.4).
pub const DNS_TYPE_MD: u16 = 3;
/// DNS RR type MF (mail forwarder, obsolete RFC 1035 §3.3.5).
pub const DNS_TYPE_MF: u16 = 4;
/// DNS RR type CNAME (canonical name).
pub const DNS_TYPE_CNAME: u16 = 5;
/// DNS RR type SOA (start of authority).
pub const DNS_TYPE_SOA: u16 = 6;
/// DNS RR type MB (mailbox domain name, RFC 1035 §3.3.3).
pub const DNS_TYPE_MB: u16 = 7;
/// DNS RR type MG (mail group member, RFC 1035 §3.3.6).
pub const DNS_TYPE_MG: u16 = 8;
/// DNS RR type MR (mail rename domain name, RFC 1035 §3.3.8).
pub const DNS_TYPE_MR: u16 = 9;
/// DNS RR type PTR (domain name pointer).
pub const DNS_TYPE_PTR: u16 = 12;
/// DNS RR type MINFO (mailbox or mail list information, RFC 1035 §3.3.7).
pub const DNS_TYPE_MINFO: u16 = 14;
/// DNS RR type MX (mail exchange).
pub const DNS_TYPE_MX: u16 = 15;
/// DNS RR type RP (responsible person, RFC 1183 §2.2).
pub const DNS_TYPE_RP: u16 = 17;
/// DNS RR type AFSDB (AFS database location, RFC 1183 §1).
pub const DNS_TYPE_AFSDB: u16 = 18;
/// DNS RR type RT (route through, RFC 1183 §3.3).
pub const DNS_TYPE_RT: u16 = 21;
/// DNS RR type PX (X.400 mail mapping information, RFC 2163 §4).
pub const DNS_TYPE_PX: u16 = 26;
/// DNS RR type AAAA (IPv6 address).
pub const DNS_TYPE_AAAA: u16 = 28;
/// DNS RR type SRV (service locator, RFC 2782).
pub const DNS_TYPE_SRV: u16 = 33;
/// DNS RR type KX (key exchanger, RFC 2230).
pub const DNS_TYPE_KX: u16 = 36;
/// DNS RR type DNAME (delegation name, RFC 6672).
pub const DNS_TYPE_DNAME: u16 = 39;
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
pub const RCODE_NOTIMP: u16 = 4;
pub const RCODE_REFUSED: u16 = 5;

/// Fixed 12-byte RFC 1035 DNS message header length.
const DNS_HEADER_LEN: usize = 12;
/// RFC 1035 §2.3.4 maximum total wire length of a domain name (including length octets and root).
const MAX_DNS_WIRE_NAME_LEN: usize = 255;
/// Maximum length of a decoded dotted domain name (corresponding to 255 wire octets).
const MAX_DNS_DOTTED_NAME_LEN: usize = 253;
/// Maximum compression pointer jumps allowed while decoding a single domain name.
///
/// The strict backward-only pointer rule guarantees termination on its own, and a legal
/// 255-octet domain name has at most 127 labels, so a legal chain has at most 126 jumps
/// (or 127 if the final label jumps to an earlier bare root octet).
const MAX_DNS_POINTER_JUMPS: usize = 127;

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

    /// Non-blocking alias lookup that distinguishes an in-flight background fetch
    /// ([`AliasAnswer::Pending`]) from an authoritative miss ([`AliasAnswer::Absent`]).
    ///
    /// Implementations backed by a synchronous in-memory map inherit the default behavior
    /// delegating to [`Self::resolve_alias`].
    fn resolve_alias_or_pending(
        &self,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        alias: &str,
        _requester: JobId,
    ) -> AliasAnswer {
        match self.resolve_alias(tenant_id, environment_id, network_id, alias) {
            Some(id) => AliasAnswer::Found(id),
            None => AliasAnswer::Absent,
        }
    }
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
/// Records every incoming query's EDNS0 UDP payload size, `(qname, qtype)`, and raw wire bytes
/// so tests can assert EDNS0 compliance and exact wire-level query forwarding.
#[derive(Default)]
pub struct MockUpstreamResolver {
    records: RwLock<HashMap<(String, u16), Vec<DnsRecord>>>,
    raw_responses: RwLock<HashMap<(String, u16), Vec<u8>>>,
    observed_edns_sizes: RwLock<Vec<u16>>,
    observed_queries: RwLock<Vec<(String, u16)>>,
    observed_query_wires: RwLock<Vec<Vec<u8>>>,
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

    /// Register a caller-built raw wire DNS response (which may carry real compression
    /// pointers or malformed records) to return verbatim when `(qname, qtype)` is queried.
    pub fn add_raw_response(&self, qname: &str, qtype: u16, wire: Vec<u8>) {
        let norm = normalize_domain(qname);
        self.raw_responses
            .write()
            .unwrap()
            .insert((norm, qtype), wire);
    }

    /// Return all EDNS0 UDP payload sizes advertised by queries received so far.
    pub fn observed_edns_sizes(&self) -> Vec<u16> {
        self.observed_edns_sizes.read().unwrap().clone()
    }

    /// Return all `(qname, qtype)` queries received so far.
    pub fn observed_queries(&self) -> Vec<(String, u16)> {
        self.observed_queries.read().unwrap().clone()
    }

    /// Return the raw wire bytes of every query received so far.
    pub fn observed_query_wires(&self) -> Vec<Vec<u8>> {
        self.observed_query_wires.read().unwrap().clone()
    }
}

impl UpstreamResolver for MockUpstreamResolver {
    fn resolve(&self, query_wire: &[u8], qname: &str, qtype: u16) -> Result<Vec<u8>, DnsError> {
        self.observed_query_wires
            .write()
            .unwrap()
            .push(query_wire.to_vec());
        let req = DnsMessage::parse(query_wire)?;
        if req.questions.len() != 1 {
            return Err(DnsError::MalformedMessage(
                "upstream query must contain exactly one question",
            ));
        }
        let wire_q = &req.questions[0];
        if wire_q.name != normalize_domain(qname) || wire_q.qtype != qtype {
            return Err(DnsError::MalformedMessage(
                "upstream query wire question does not match qname/qtype",
            ));
        }
        self.observed_queries
            .write()
            .unwrap()
            .push((wire_q.name.clone(), wire_q.qtype));
        if let Some(opt) = req.additional.iter().find(|r| r.rtype == DNS_TYPE_OPT) {
            self.observed_edns_sizes.write().unwrap().push(opt.rclass);
        }

        let norm = normalize_domain(&wire_q.name);
        let wire_qtype = wire_q.qtype;
        if let Some(raw) = self
            .raw_responses
            .read()
            .unwrap()
            .get(&(norm.clone(), wire_qtype))
            .cloned()
        {
            return Ok(raw);
        }
        let map = self.records.read().unwrap();
        let mut answers = map
            .get(&(norm.clone(), wire_qtype))
            .cloned()
            .unwrap_or_default();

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
        if wire_qtype != DNS_TYPE_HTTPS
            && let Some(https_rrs) = map.get(&(norm.clone(), DNS_TYPE_HTTPS))
        {
            additional.extend(https_rrs.iter().cloned());
        }
        if wire_qtype != DNS_TYPE_SVCB
            && let Some(svcb_rrs) = map.get(&(norm.clone(), DNS_TYPE_SVCB))
        {
            additional.extend(svcb_rrs.iter().cloned());
        }
        if answers.is_empty() && wire_qtype == DNS_TYPE_ANY {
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
struct RdataNameLayout {
    rtype: u16,
    prefix_bytes: usize,
    name_count: u8,
    suffix_bytes: usize,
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
const RDATA_NAME_LAYOUTS: &[RdataNameLayout] = &[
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

fn rdata_name_layout(rtype: u16) -> Option<RdataNameLayout> {
    RDATA_NAME_LAYOUTS
        .iter()
        .copied()
        .find(|layout| layout.rtype == rtype)
}

fn expand_rr_rdata(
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

fn encode_rr(out: &mut Vec<u8>, rr: &DnsRecord) {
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

fn walk_dns_name_bounded<F>(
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

fn decode_dns_name(buf: &[u8], cur: &mut usize) -> Result<String, DnsError> {
    decode_dns_name_bounded(buf, cur, buf.len(), DNS_HEADER_LEN)
}

fn decode_dns_name_bounded(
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

fn expand_wire_name_bounded(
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
    fn resolve_internal<F, P>(
        &self,
        rest: &str,
        requester: Option<JobId>,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        allow_alias_pending: bool,
        resolve_sandbox_network: &F,
        on_alias_pending: &P,
    ) -> InternalLookup
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
        P: Fn(u64, &str),
    {
        if rest.is_empty() {
            return InternalLookup::NotFound;
        }

        let lookup_alias = |net_id: u64, alias: &str| -> Option<JobId> {
            match requester {
                Some(req) => match self.aliases.resolve_alias_or_pending(
                    tenant_id,
                    environment_id,
                    net_id,
                    alias,
                    req,
                ) {
                    AliasAnswer::Found(id) => Some(id),
                    AliasAnswer::Pending => {
                        if allow_alias_pending {
                            on_alias_pending(net_id, alias);
                        }
                        None
                    }
                    AliasAnswer::Absent => None,
                },
                None => self
                    .aliases
                    .resolve_alias(tenant_id, environment_id, net_id, alias),
            }
        };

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
            let target = lookup_alias(mesh_id, alias).filter(|&id| {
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
        // if they name different jobs, answer NXDOMAIN and report ambiguity immediately.
        let mut candidate: Option<JobId> = lookup_alias(network_id, rest).filter(|&id| {
            matches!(
                resolve_sandbox_network(id),
                Some((dst_tenant, dst_env, dst_net, _))
                    if dst_tenant == tenant_id
                        && dst_env == environment_id
                        && dst_net == network_id
            )
        });

        for mesh_id in mesh_ids.iter() {
            let hit = lookup_alias(mesh_id, rest).filter(|&id| {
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
        self.handle_query_with_pending(
            query_wire,
            None,
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            mesh_names,
            policy,
            now_ms,
            false,
            resolve_sandbox_network,
            |_, _| {},
        )
    }

    /// Like [`Self::handle_query`], calling [`AliasDirectory::resolve_alias_or_pending`] when
    /// `requester` is `Some` and invoking `on_alias_pending(network_id, alias)` whenever an
    /// internal alias lookup returns [`AliasAnswer::Pending`] and `allow_alias_pending` is `true`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_query_with_pending<F, P>(
        &self,
        query_wire: &[u8],
        requester: Option<JobId>,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        allow_alias_pending: bool,
        resolve_sandbox_network: F,
        on_alias_pending: P,
    ) -> DnsProxyOutcome
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
        P: Fn(u64, &str),
    {
        let Ok(req) = DnsMessage::parse(query_wire) else {
            return DnsProxyOutcome {
                response_wire: build_error_response(0, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        };

        // Refusals before any lookup. A message with QR == 1 (a response) is malformed here.
        if (req.flags & 0x8000) != 0 {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // Only opcode QUERY (bits 14..11 zero).
        if (req.flags & 0x7800) != 0 {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_NOTIMP),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // Exactly one question.
        if req.questions.len() != 1 {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        let question = req.questions[0].clone();

        // The name: printable ASCII, labels of 1..=63 bytes, at most 253 bytes.
        let qname = normalize_domain(&question.name);
        if !is_valid_query_name(&question.name, &qname) {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, None, RCODE_FORMERR),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // Only class IN. Checked after the name, so the echoed question is a valid one.
        if question.qclass != DNS_CLASS_IN {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_REFUSED),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

        // 1. Internal `.rvisor.internal` resolution.
        let suffix_dot = format!(".{INTERNAL_DNS_SUFFIX}");
        if let Some(rest) = qname.strip_suffix(&suffix_dot) {
            let lookup = self.resolve_internal(
                rest,
                requester,
                tenant_id,
                environment_id,
                network_id,
                mesh_ids,
                mesh_names,
                allow_alias_pending,
                &resolve_sandbox_network,
                &on_alias_pending,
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

        // 3. Rebuild a fresh upstream query containing only the single checked question and a
        //    synthetic EDNS0 OPT record advertising small UDP payload size (1232 bytes).
        //    Everything else from the sandbox (extra flags other than RD, answers, authorities,
        //    and any sandbox additional records or OPT options) is dropped.
        let upstream_msg = DnsMessage {
            id: req.id,
            flags: req.flags & 0x0100, // QR=0, Opcode=0; preserve RD bit only
            questions: vec![DnsQuestion {
                name: qname.clone(),
                qtype: question.qtype,
                qclass: question.qclass,
            }],
            answers: Vec::new(),
            authorities: Vec::new(),
            additional: vec![DnsRecord {
                name: String::new(),
                rtype: DNS_TYPE_OPT,
                rclass: EDNS0_UDP_PAYLOAD_SIZE,
                ttl: 0,
                rdata: Vec::new(),
            }],
        };
        let upstream_query = upstream_msg.encode();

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

        // Refuse upstream answers whose id, QR bit, or question section do not match the one
        // query asked (id equal, QR == 1, name case-insensitively, type, and class) so nothing is
        // returned or learned from them.
        let echoed_matches = resp.id == req.id
            && (resp.flags & 0x8000) != 0
            && matches!(
                resp.questions.as_slice(),
                [echoed]
                    if echoed.name.eq_ignore_ascii_case(&qname)
                        && echoed.qtype == question.qtype
                        && echoed.qclass == question.qclass
            );
        if !echoed_matches {
            return DnsProxyOutcome {
                response_wire: build_error_response(req.id, Some(question), RCODE_SERVFAIL),
                learned_allowances: Vec::new(),
                ambiguous_alias: false,
            };
        }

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

/// Return `true` iff `decoded` (from [`decode_dns_name`]) equals `normalized`
/// (from [`normalize_domain`]), is at most 253 bytes (255 wire octets), and every label is
/// non-empty, at most 63 bytes, and consists solely of printable ASCII bytes (`0x21..=0x7e`).
///
/// Enforced in [`DnsProxy::handle_query`] (not [`decode_dns_name`]) so upstream responses such as
/// DNS-SD records with spaces in owner names continue to parse while every forwarded sandbox query
/// re-encodes to the exact wire labels that policy evaluated.
fn is_valid_query_name(decoded: &str, normalized: &str) -> bool {
    if decoded != normalized || decoded.len() > MAX_DNS_DOTTED_NAME_LEN {
        return false;
    }
    if decoded.is_empty() {
        return true;
    }
    decoded.split('.').all(|label| {
        !label.is_empty() && label.len() <= 63 && label.bytes().all(|b| (0x21..=0x7e).contains(&b))
    })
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
    // Follow CNAME chain starting from qname. Answer owner names and CNAME targets are compared as
    // decoded by `decode_dns_name` (already ASCII-lowercased with the root label stripped), never
    // via `normalize_domain`, and only class IN records participate.
    let mut valid_owners: HashSet<String> = HashSet::new();
    valid_owners.insert(qname.to_owned());

    let mut changed = true;
    while changed {
        changed = false;
        for rr in answers {
            if rr.rclass == DNS_CLASS_IN
                && rr.rtype == DNS_TYPE_CNAME
                && valid_owners.contains(&rr.name)
            {
                let mut cur = 0usize;
                if let Ok(target) = decode_dns_name(&rr.rdata, &mut cur)
                    && valid_owners.insert(target)
                {
                    changed = true;
                }
            }
        }
    }

    let mut learned = Vec::new();
    for rr in answers {
        if rr.rclass != DNS_CLASS_IN || !valid_owners.contains(&rr.name) {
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
            domain: qname.to_owned(),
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
    /// Number of queries in this packet answered `SERVFAIL` because a needed job location was
    /// pending.
    pub pending_servfails: u64,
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
        self.handle_tcp_packet_with_pending(
            parsed,
            raw_pkt,
            proxy,
            None,
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            mesh_names,
            policy,
            now_ms,
            false,
            resolve_sandbox_network,
            |_, _| {},
            || false,
        )
    }

    /// Like [`Self::handle_tcp_packet`], calling `take_pending()` after each query; if it
    /// returns `true` (a needed alias or job location was pending) and the query did not already
    /// decide an ambiguous alias, the query is answered with `SERVFAIL` instead of a negative
    /// answer and counted in [`TcpDnsOutcome::pending_servfails`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_tcp_packet_with_pending<F, A, P>(
        &mut self,
        parsed: &crate::address::ParsedIpPacket,
        raw_pkt: &[u8],
        proxy: &DnsProxy<'_>,
        requester: Option<JobId>,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        allow_alias_pending: bool,
        resolve_sandbox_network: F,
        on_alias_pending: A,
        mut take_pending: P,
    ) -> TcpDnsOutcome
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
        A: Fn(u64, &str),
        P: FnMut() -> bool,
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
                pending_servfails: 0,
            };
        }

        let Some(sess) = self.sessions.get_mut(&key) else {
            return TcpDnsOutcome::default();
        };

        let mut replies = Vec::new();
        let mut all_learned = Vec::new();
        let mut ambiguous_aliases = 0u64;
        let mut pending_servfails = 0u64;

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

                let mut outcome = proxy.handle_query_with_pending(
                    &query_wire,
                    requester,
                    tenant_id,
                    environment_id,
                    network_id,
                    mesh_ids,
                    mesh_names,
                    policy,
                    now_ms,
                    allow_alias_pending,
                    &resolve_sandbox_network,
                    &on_alias_pending,
                );
                if take_pending() && !outcome.ambiguous_alias {
                    let (id, question) = match DnsMessage::parse(&query_wire) {
                        Ok(req) => (req.id, req.questions.into_iter().next()),
                        Err(_) => (0, None),
                    };
                    outcome = DnsProxyOutcome {
                        response_wire: build_error_response(id, question, RCODE_SERVFAIL),
                        learned_allowances: Vec::new(),
                        ambiguous_alias: false,
                    };
                    pending_servfails += 1;
                }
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
            pending_servfails,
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
            fn resolve(
                &self,
                query_wire: &[u8],
                qname: &str,
                qtype: u16,
            ) -> Result<Vec<u8>, DnsError> {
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
            let expected_vecs: Vec<Vec<u8>> =
                case.expected_labels.iter().map(|s| s.to_vec()).collect();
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
            let name =
                strict_parse_name(buf, &mut cur, buf.len(), &mut valid_offsets, &mut saw_ptr)?;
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
                let ttl = u32::from_be_bytes([
                    buf[*cur + 4],
                    buf[*cur + 5],
                    buf[*cur + 6],
                    buf[*cur + 7],
                ]);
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
                        let n = strict_parse_wire_name(
                            buf,
                            &mut rcur,
                            rdata_end,
                            valid_offsets,
                            saw_ptr,
                        )?;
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
                    write_compressed_wire_labels(
                        &mut out,
                        &labels,
                        &mut suffix_offsets,
                        ptr_counter,
                    );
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
            let expected_from_up =
                |rrs: &[StrictParsedRr]| -> Vec<(String, u16, u16, Vec<Vec<u8>>)> {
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
            let actual_from_reply =
                |rrs: &[StrictParsedRr]| -> Vec<(String, u16, u16, Vec<Vec<u8>>)> {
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

        let expected_labels: Vec<[u8; 1]> =
            expected_labels_rev.iter().rev().map(|&b| [b]).collect();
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
}
