use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::RwLock;
use std::time::Duration;

use rvisor_protocol::{JobId, ProjectId};

use crate::api_alias::AliasAnswer;
use crate::policy::normalize_domain;

use super::{
    DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_AAAA, DNS_TYPE_ANY, DNS_TYPE_HTTPS, DNS_TYPE_OPT,
    DNS_TYPE_SVCB, DnsError, DnsMessage, DnsRecord, RCODE_NOERROR, RCODE_NXDOMAIN,
};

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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
    aliases: RwLock<HashMap<(ProjectId, u32, u64, String), JobId>>,
}

impl InMemoryAliasDirectory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or overwrite an alias within `(tenant_id, environment_id, network_id)`.
    pub fn set_alias(
        &self,
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
        tenant_id: ProjectId,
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
