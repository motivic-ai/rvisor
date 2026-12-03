//! Egress source validation, CIDR and domain egress policies,
//! switch-side bounded first-flight TCP reassembly for TLS SNI / HTTP Host
//! inspection, per-flow remembered verdicts, and HMAC-SHA256
//! authenticated opaque state tokens.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_protocol::{JobId, TenantId};

use crate::address::{
    IPPROTO_ICMP, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP, ParsedIpPacket, TransportMeta,
    tcp_flags,
};
use crate::crypto::{SHA256_LEN, Sha256, hmac_sha256, verify_hmac_sha256};

/// Maximum contiguous first-flight TCP stream bytes reassembled per flow for
/// TLS ClientHello SNI or HTTP `Host:` inspection (handles 1.7–4 KiB
/// post-quantum X25519MLKEM768 ClientHellos with margin).
pub const MAX_FIRST_FLIGHT_BYTES: usize = 8192;

/// Maximum buffered packets per inspecting flow (supports 1-byte TCP splitting
/// up to [`MAX_FIRST_FLIGHT_BYTES`]).
pub const MAX_FIRST_FLIGHT_PACKETS: usize = MAX_FIRST_FLIGHT_BYTES + 16;

/// Magic bytes for HMAC-authenticated sealed policy state tokens (`"RVST"`).
pub const STATE_TOKEN_MAGIC: [u8; 4] = *b"RVST";

/// Current state token wire version.
pub const STATE_TOKEN_VERSION: u16 = 3;

// ============================================================================
// Egress Port Blocks & Source Validation
// ============================================================================

/// Worker-registered egress port block owned by a sandbox in a specific region.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct EgressBlock {
    pub region_id: u16,
    pub public_ipv4: Ipv4Addr,
    pub port_base: u16,
    pub port_len: u16,
}

impl EgressBlock {
    /// Returns `true` if `(ip, port_or_icmp_id)` falls inside this block.
    #[inline]
    pub fn contains(&self, ip: Ipv4Addr, port_or_id: u16) -> bool {
        if ip != self.public_ipv4 || self.port_len == 0 {
            return false;
        }
        let Some(offset) = port_or_id.checked_sub(self.port_base) else {
            return false;
        };
        offset < self.port_len
    }
}

/// Worker-registered dedicated public ingress IP owned by a sandbox.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct DedicatedIngressIp {
    pub region_id: u16,
    pub ip: IpAddr,
}

/// Reasons a packet can be dropped by egress validation or egress policy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PolicyDropReason {
    /// Outbound source IP/port/ICMP-echo-ID is outside the sandbox's worker-registered
    /// egress blocks and dedicated ingress IPs.
    SpoofedEgressSource,
    /// Destination is in a protected metadata, link-local, or loopback range.
    MetadataOrSpecialRangeBlocked,
    /// Matched an explicit CIDR deny rule or default-deny policy.
    CidrDenied,
    /// UDP (including QUIC) is denied under domain-only egress policies.
    UdpDeniedUnderDomainPolicy,
    /// Destination IP was not learned through the switch's DNS proxy under domain rules.
    UnlearnedDomainIp,
    /// TLS SNI or HTTP Host header did not match an allowed learned domain, was missing,
    /// or exceeded the first-flight inspection bound.
    SniOrHostMismatch,
}

/// Validate that an outbound external packet's public source `(src_ip, src_port / icmp_echo_id)`
/// belongs to one of the sandbox's worker-registered egress blocks or dedicated ingress IPs.
///
/// Returns the owning `region_id` (used to choose the origin region's edge for relay).
pub fn validate_egress_source(
    parsed: &ParsedIpPacket,
    egress_blocks: &[EgressBlock],
    dedicated_ingress_ips: &[DedicatedIngressIp],
) -> Result<u16, PolicyDropReason> {
    // Replies on a dedicated public ingress address leave via that IP's owning region.
    for ded in dedicated_ingress_ips {
        if ded.ip == parsed.src_ip {
            return Ok(ded.region_id);
        }
    }

    let IpAddr::V4(src_v4) = parsed.src_ip else {
        return Err(PolicyDropReason::SpoofedEgressSource);
    };

    let port_or_id = match parsed.transport {
        TransportMeta::Tcp { src_port, .. } | TransportMeta::Udp { src_port, .. } => src_port,
        TransportMeta::Icmp {
            echo_id: Some(id), ..
        } => id,
        _ => return Err(PolicyDropReason::SpoofedEgressSource),
    };

    for block in egress_blocks {
        if block.contains(src_v4, port_or_id) {
            return Ok(block.region_id);
        }
    }

    Err(PolicyDropReason::SpoofedEgressSource)
}

// ============================================================================
// CIDR & Domain Policy Definitions
// ============================================================================

/// Allow or deny action for an ordered policy rule.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RuleAction {
    Allow,
    Deny,
}

/// Protocol selector for a [`CidrRule`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum CidrProto {
    #[default]
    Any,
    Tcp,
    Udp,
    Icmp,
}

impl CidrProto {
    #[inline]
    pub const fn matches(self, ip_proto: u8) -> bool {
        match self {
            Self::Any => true,
            Self::Tcp => ip_proto == IPPROTO_TCP,
            Self::Udp => ip_proto == IPPROTO_UDP,
            Self::Icmp => ip_proto == IPPROTO_ICMP || ip_proto == IPPROTO_ICMPV6,
        }
    }
}

/// IPv4 or IPv6 CIDR prefix.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum IpCidr {
    V4 { addr: Ipv4Addr, prefix_len: u8 },
    V6 { addr: Ipv6Addr, prefix_len: u8 },
}

/// `10.0.0.0/8`, `fd00::/8`, or a bare address for its host prefix.
impl std::str::FromStr for IpCidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let (ip, len) = s
            .split_once('/')
            .map_or((s, None), |(ip, len)| (ip, Some(len)));
        let ip: IpAddr = ip.parse().map_err(|e| format!("`{s}`: {e}"))?;
        let max = if ip.is_ipv4() { 32 } else { 128 };
        let len = match len {
            Some(len) => len.parse().ok().filter(|&l| l <= max),
            None => Some(max),
        }
        .ok_or_else(|| format!("`{s}`: prefix length must be 0..={max}"))?;
        Ok(match ip {
            IpAddr::V4(addr) => Self::v4(addr, len),
            IpAddr::V6(addr) => Self::v6(addr, len),
        })
    }
}

impl IpCidr {
    pub const fn v4(addr: Ipv4Addr, prefix_len: u8) -> Self {
        Self::V4 { addr, prefix_len }
    }

    pub const fn v6(addr: Ipv6Addr, prefix_len: u8) -> Self {
        Self::V6 { addr, prefix_len }
    }

    /// Return the prefix length in bits.
    pub const fn prefix_len(self) -> u8 {
        match self {
            Self::V4 { prefix_len, .. } | Self::V6 { prefix_len, .. } => prefix_len,
        }
    }

    /// Return `true` if `ip` is contained in this CIDR prefix.
    pub fn contains(self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::V4 { addr, prefix_len }, IpAddr::V4(target)) => {
                if prefix_len == 0 {
                    return true;
                }
                if prefix_len >= 32 {
                    return addr == target;
                }
                let mask = !0u32 << (32 - prefix_len);
                (u32::from(addr) & mask) == (u32::from(target) & mask)
            }
            (Self::V6 { addr, prefix_len }, IpAddr::V6(target)) => {
                if prefix_len == 0 {
                    return true;
                }
                if prefix_len >= 128 {
                    return addr == target;
                }
                let mask = !0u128 << (128 - prefix_len);
                (u128::from(addr) & mask) == (u128::from(target) & mask)
            }
            _ => false,
        }
    }

    /// Whether this CIDR is specific enough to explicitly override the built-in
    /// metadata / loopback / link-local protection (as opposed to `0.0.0.0/0` or `::/0`).
    fn is_explicit_special_override(self) -> bool {
        match self {
            Self::V4 { prefix_len, .. } => prefix_len >= 8,
            Self::V6 { prefix_len, .. } => prefix_len >= 10,
        }
    }
}

/// A destination no tenant rule can allow: an address range, and optionally one TCP/UDP port
/// within it. Checked by the switch before the sandbox's policy. IPv4 ranges are kept in the
/// IPv4-mapped IPv6 space, so `::ffff:a.b.c.d` is the same destination as `a.b.c.d`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct DeniedDestination {
    net: u128,
    mask: u128,
    port: Option<u16>,
}

/// `ip` as a 128-bit key, IPv4 in its IPv4-mapped IPv6 form.
#[inline]
pub fn destination_key(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(a) => u128::from(a.to_ipv6_mapped()),
        IpAddr::V6(a) => u128::from(a),
    }
}

impl DeniedDestination {
    /// `cidr`, every port when `port` is `None`.
    pub fn new(cidr: IpCidr, port: Option<u16>) -> Self {
        let (addr, len) = match cidr {
            IpCidr::V4 { addr, prefix_len } => (IpAddr::V4(addr), 96 + prefix_len.min(32)),
            IpCidr::V6 { addr, prefix_len } => (IpAddr::V6(addr), prefix_len.min(128)),
        };
        let mask = if len == 0 {
            0
        } else {
            !0u128 << (128 - u32::from(len))
        };
        Self {
            net: destination_key(addr) & mask,
            mask,
            port,
        }
    }

    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Whether the address `key` ([`destination_key`]) is in this entry's range.
    #[inline]
    pub fn covers(&self, key: u128) -> bool {
        key & self.mask == self.net
    }
}

impl From<std::net::SocketAddr> for DeniedDestination {
    fn from(addr: std::net::SocketAddr) -> Self {
        let cidr = match addr.ip() {
            IpAddr::V4(a) => IpCidr::v4(a, 32),
            IpAddr::V6(a) => IpCidr::v6(a, 128),
        };
        Self::new(cidr, Some(addr.port()))
    }
}

impl From<IpCidr> for DeniedDestination {
    fn from(cidr: IpCidr) -> Self {
        Self::new(cidr, None)
    }
}

/// `10.0.0.0/8`, `10.1.2.3`, `10.1.2.3:7000`, `[fd00::1]:7000`.
impl std::str::FromStr for DeniedDestination {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if let Ok(addr) = s.parse::<std::net::SocketAddr>() {
            return Ok(addr.into());
        }
        s.parse::<IpCidr>().map(Self::from)
    }
}

/// IPv6 forms that stand for an IPv4 address behind a translator: IPv4-compatible
/// (`::/96`), NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`) and 6to4 (`2002::/16`). IPv4-mapped
/// (`::ffff:0:0/96`) is not here: the switch matches it as the IPv4 address itself.
pub fn is_ipv4_translation(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    (s[..6] == [0; 6] && !ip.is_unspecified() && !ip.is_loopback())
        || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0]
        || s[..3] == [0x64, 0xff9b, 1]
        || s[0] == 0x2002
}

/// Inclusive destination port range for a [`CidrRule`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct PortRange {
    pub lo: u16,
    pub hi: u16,
}

impl PortRange {
    pub const ALL: Self = Self {
        lo: 0,
        hi: u16::MAX,
    };

    #[inline]
    pub const fn is_all(self) -> bool {
        self.lo == 0 && self.hi == u16::MAX
    }

    #[inline]
    pub const fn contains(self, port: u16) -> bool {
        port >= self.lo && port <= self.hi
    }
}

/// Ordered CIDR rule evaluated first-match-wins.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CidrRule {
    pub cidr: IpCidr,
    pub proto: CidrProto,
    pub action: RuleAction,
    pub ports: PortRange,
}

impl CidrRule {
    pub const fn allow(cidr: IpCidr) -> Self {
        Self {
            cidr,
            proto: CidrProto::Any,
            action: RuleAction::Allow,
            ports: PortRange::ALL,
        }
    }

    pub const fn deny(cidr: IpCidr) -> Self {
        Self {
            cidr,
            proto: CidrProto::Any,
            action: RuleAction::Deny,
            ports: PortRange::ALL,
        }
    }

    pub const fn with_proto(mut self, proto: CidrProto) -> Self {
        self.proto = proto;
        self
    }

    pub const fn with_ports(mut self, ports: PortRange) -> Self {
        self.ports = ports;
        self
    }
}

/// Exact or wildcard (`*.example.com`) domain match pattern.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum DomainPattern {
    /// Exact case-insensitive domain match (e.g. `api.example.com`).
    Exact(String),
    /// Wildcard subdomain match (`*.example.com` stored as normalized suffix `example.com`).
    /// Matches `a.example.com` and `a.b.example.com`, NOT apex `example.com`.
    Wildcard(String),
}

impl DomainPattern {
    /// Parse `"*.example.com"` or `"api.example.com"` into a normalized [`DomainPattern`].
    pub fn parse(raw: &str) -> Self {
        let norm = normalize_domain(raw);
        if let Some(suffix) = norm.strip_prefix("*.") {
            Self::Wildcard(suffix.to_owned())
        } else {
            Self::Exact(norm)
        }
    }

    /// Check whether `domain` matches this pattern (case-insensitive, trailing-dot agnostic).
    pub fn matches(&self, domain: &str) -> bool {
        let norm = normalize_domain(domain);
        match self {
            Self::Exact(exact) => norm == *exact,
            Self::Wildcard(suffix) => {
                norm.len() > suffix.len() + 1
                    && norm.ends_with(suffix.as_str())
                    && norm.as_bytes()[norm.len() - suffix.len() - 1] == b'.'
            }
        }
    }
}

/// Ordered domain allow/deny rule.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct DomainRule {
    pub pattern: DomainPattern,
    pub action: RuleAction,
}

impl DomainRule {
    pub fn allow(pattern: &str) -> Self {
        Self {
            pattern: DomainPattern::parse(pattern),
            action: RuleAction::Allow,
        }
    }

    pub fn deny(pattern: &str) -> Self {
        Self {
            pattern: DomainPattern::parse(pattern),
            action: RuleAction::Deny,
        }
    }
}

/// Worker-authoritative egress & reachability policy for a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EgressPolicy {
    /// Default action when no CIDR or domain rule matches (`Deny` by default).
    pub default_action: RuleAction,
    /// Ordered IPv4/IPv6 CIDR allow/deny rules (first match wins).
    pub cidr_rules: Vec<CidrRule>,
    /// Ordered exact/wildcard domain allow/deny rules (first match wins).
    pub domain_rules: Vec<DomainRule>,
    /// Allow plain HTTP/1.x on port 80 with a matching `Host:` header under domain rules.
    pub allow_http_host_on_port_80: bool,
    /// Block cloud metadata (`169.254.169.254/32`, `fd00:ec2::254/128`), link-local,
    /// and loopback destinations unless explicitly matched by a specific CIDR allow rule.
    pub block_metadata_and_local: bool,
}

impl Default for EgressPolicy {
    fn default() -> Self {
        Self::deny_all()
    }
}

impl EgressPolicy {
    /// Strict default-deny policy blocking all external egress.
    pub fn deny_all() -> Self {
        Self {
            default_action: RuleAction::Deny,
            cidr_rules: Vec::new(),
            domain_rules: Vec::new(),
            allow_http_host_on_port_80: true,
            block_metadata_and_local: true,
        }
    }

    /// Domain-allowlist policy (default-deny, blocks metadata/local & UDP/QUIC).
    pub fn allow_domains<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            domain_rules: patterns
                .into_iter()
                .map(|p| DomainRule::allow(p.as_ref()))
                .collect(),
            ..Self::deny_all()
        }
    }

    /// CIDR-allowlist policy (default-deny, blocks metadata/local unless explicitly listed).
    pub fn allow_cidrs<I>(cidrs: I) -> Self
    where
        I: IntoIterator<Item = IpCidr>,
    {
        Self {
            cidr_rules: cidrs.into_iter().map(CidrRule::allow).collect(),
            ..Self::deny_all()
        }
    }

    /// Evaluate ordered domain rules against `domain`.
    pub fn is_domain_allowed(&self, domain: &str) -> bool {
        for rule in &self.domain_rules {
            if rule.pattern.matches(domain) {
                return rule.action == RuleAction::Allow;
            }
        }
        self.default_action == RuleAction::Allow && self.domain_rules.is_empty()
    }

    pub(super) fn unseal_state(
        &self,
        token: &[u8],
        job_id: JobId,
        network_id: u64,
        key: &[u8; 32],
        anchor_ms: u64,
    ) -> Result<ExportedSandboxState, StateTokenError> {
        unseal_sandbox_state(token, job_id, network_id, &self.digest(), key, anchor_ms)
    }

    /// Compute a canonical SHA-256 digest of this policy (used to bind sealed
    /// policy state tokens so a warden cannot replay tokens from a wider policy).
    pub fn digest(&self) -> [u8; SHA256_LEN] {
        let mut h = Sha256::new();
        h.update(b"rvisor-egress-policy-v2");
        h.update(&[
            match self.default_action {
                RuleAction::Allow => 1,
                RuleAction::Deny => 0,
            },
            u8::from(self.allow_http_host_on_port_80),
            u8::from(self.block_metadata_and_local),
        ]);
        h.update(&(self.cidr_rules.len() as u32).to_le_bytes());
        for rule in &self.cidr_rules {
            h.update(&[match rule.action {
                RuleAction::Allow => 1,
                RuleAction::Deny => 0,
            }]);
            h.update(&[match rule.proto {
                CidrProto::Any => 0,
                CidrProto::Tcp => 1,
                CidrProto::Udp => 2,
                CidrProto::Icmp => 3,
            }]);
            match rule.cidr {
                IpCidr::V4 { addr, prefix_len } => {
                    h.update(&[4, prefix_len]);
                    h.update(&addr.octets());
                }
                IpCidr::V6 { addr, prefix_len } => {
                    h.update(&[6, prefix_len]);
                    h.update(&addr.octets());
                }
            }
            h.update(&rule.ports.lo.to_le_bytes());
            h.update(&rule.ports.hi.to_le_bytes());
        }
        h.update(&(self.domain_rules.len() as u32).to_le_bytes());
        for rule in &self.domain_rules {
            h.update(&[match rule.action {
                RuleAction::Allow => 1,
                RuleAction::Deny => 0,
            }]);
            match &rule.pattern {
                DomainPattern::Exact(s) => {
                    h.update(&[0]);
                    h.update(&(s.len() as u32).to_le_bytes());
                    h.update(s.as_bytes());
                }
                DomainPattern::Wildcard(s) => {
                    h.update(&[1]);
                    h.update(&(s.len() as u32).to_le_bytes());
                    h.update(s.as_bytes());
                }
            }
        }
        h.finalize()
    }
}

/// Returns `true` if `ip` falls in cloud metadata (`169.254.169.254`, `fd00:ec2::254`),
/// link-local (`169.254.0.0/16`, `fe80::/10`), loopback (`127.0.0.0/8`, `::1`), or
/// unspecified (`0.0.0.0/8`, `::`) ranges.
pub fn is_special_protected_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            // 169.254.169.254 (metadata) & 169.254.0.0/16 (link-local)
            (o[0] == 169 && o[1] == 254)
                // 127.0.0.0/8 (loopback)
                || o[0] == 127
                // 0.0.0.0/8 (unspecified)
                || o[0] == 0
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            // fd00:ec2::254 (AWS IPv6 IMDS)
            v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254)
                // fe80::/10 (link-local)
                || (s[0] & 0xffc0) == 0xfe80
                // ::1 (loopback) & :: (unspecified)
                || v6.is_loopback()
                || v6.is_unspecified()
        }
    }
}

/// Normalize a domain name to lowercase with any trailing dot removed.
pub fn normalize_domain(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

// ============================================================================
// Learned DNS Allowances, Split-Segment TCP First-Flight Reassembly & Verdicts
// ============================================================================

/// A DNS answer learned by the switch's DNS proxy for a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LearnedAllowance {
    pub dst_ip: IpAddr,
    pub domain: String,
    pub expires_at_ms: u64,
}

/// TCP 4-tuple identifying an outbound flow for remembered policy verdicts.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FlowKey {
    pub src_ip: IpAddr,
    pub dst_ip: IpAddr,
    pub src_port: u16,
    pub dst_port: u16,
}

/// Serializable remembered verdict for a TCP flow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExportedVerdict {
    Allowed { domain: String },
    Denied,
}

/// Pair of `(FlowKey, ExportedVerdict)` stored in [`ExportedSandboxState`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportedFlowVerdict {
    pub flow: FlowKey,
    pub verdict: ExportedVerdict,
}

/// Bounded first-flight TCP stream reassembler handling arbitrary 1-byte and
/// out-of-order TCP segments up to [`MAX_FIRST_FLIGHT_BYTES`].
#[derive(Clone, Debug)]
struct FirstFlightBuffer {
    base_seq: Option<u32>,
    base_seq_locked: bool,
    buf: Vec<u8>,
    /// Bitset over `0..MAX_FIRST_FLIGHT_BYTES` (`128 * 64 = 8192` bits).
    present: [u64; 128],
    max_written: usize,
    buffered_packets: Vec<Vec<u8>>,
    buffered_payload_bytes: usize,
}

impl FirstFlightBuffer {
    fn new(isn_plus_one: Option<u32>) -> Self {
        Self {
            base_seq: isn_plus_one,
            base_seq_locked: isn_plus_one.is_some(),
            buf: Vec::new(),
            present: [0u64; 128],
            max_written: 0,
            buffered_packets: Vec::new(),
            buffered_payload_bytes: 0,
        }
    }

    fn insert_segment(&mut self, seq: u32, payload: &[u8], raw_pkt: Vec<u8>) -> Result<(), ()> {
        if self.buffered_packets.len() >= MAX_FIRST_FLIGHT_PACKETS {
            return Err(());
        }

        let base = match self.base_seq {
            Some(b) => {
                let rel_signed = seq.wrapping_sub(b) as i32;
                if rel_signed < 0 {
                    if self.base_seq_locked {
                        // Retransmission before ISN+1 or wrapped invalid sequence.
                        return Err(());
                    }
                    // Shift buffer right so earlier out-of-order segment becomes new base.
                    let shift = (-rel_signed) as usize;
                    if self.max_written + shift > MAX_FIRST_FLIGHT_BYTES {
                        return Err(());
                    }
                    self.shift_right(shift);
                    self.base_seq = Some(seq);
                    seq
                } else {
                    b
                }
            }
            None => {
                self.base_seq = Some(seq);
                seq
            }
        };

        let offset = seq.wrapping_sub(base) as usize;
        let end = offset.checked_add(payload.len()).ok_or(())?;
        if end > MAX_FIRST_FLIGHT_BYTES {
            return Err(());
        }

        if self.buf.len() < end {
            self.buf.resize(end, 0);
        }
        self.buf[offset..end].copy_from_slice(payload);
        for pos in offset..end {
            self.present[pos / 64] |= 1u64 << (pos % 64);
        }
        if end > self.max_written {
            self.max_written = end;
        }

        self.buffered_payload_bytes += payload.len();
        self.buffered_packets.push(raw_pkt);
        Ok(())
    }

    fn shift_right(&mut self, shift: usize) {
        if shift == 0 || self.max_written == 0 {
            return;
        }
        let new_len = self.max_written + shift;
        let mut new_buf = vec![0u8; new_len];
        new_buf[shift..shift + self.max_written].copy_from_slice(&self.buf[..self.max_written]);
        self.buf = new_buf;

        let mut new_present = [0u64; 128];
        for pos in 0..self.max_written {
            if (self.present[pos / 64] & (1u64 << (pos % 64))) != 0 {
                let npos = pos + shift;
                new_present[npos / 64] |= 1u64 << (npos % 64);
            }
        }
        self.present = new_present;
        self.max_written = new_len;
    }

    /// Length of the contiguous prefix starting at offset `0`.
    fn contiguous_len(&self) -> usize {
        let mut len = 0usize;
        for &word in &self.present {
            if word == u64::MAX {
                len += 64;
            } else {
                len += word.trailing_ones() as usize;
                break;
            }
        }
        len.min(self.buf.len())
    }

    fn contiguous_prefix(&self) -> &[u8] {
        let len = self.contiguous_len();
        &self.buf[..len]
    }
}

#[derive(Clone, Debug)]
enum FlowState {
    Inspecting(Box<FirstFlightBuffer>),
    Allowed { domain: String },
    Denied,
}

/// Outcome of evaluating a packet against a sandbox's [`SandboxPolicyEngine`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EgressDecision {
    /// Forward these packets immediately (usually 1 packet, or the released burst
    /// of buffered first-flight segments once TLS SNI / HTTP Host was verified).
    Allow(Vec<Vec<u8>>),
    /// Hold packet inside the bounded first-flight buffer awaiting more bytes.
    Hold,
    /// Drop packet with the given reason.
    Deny(PolicyDropReason),
}

/// Per-sandbox switch-owned policy state (learned DNS allowances + remembered
/// TCP flow verdicts). Owned strictly by the switch, never writable by wardens.
pub struct SandboxPolicyEngine {
    pub policy: EgressPolicy,
    learned: Vec<LearnedAllowance>,
    flows: HashMap<FlowKey, FlowState>,
    max_flows: usize,
}

impl SandboxPolicyEngine {
    pub fn new(policy: EgressPolicy) -> Self {
        Self {
            policy,
            learned: Vec::new(),
            flows: HashMap::new(),
            max_flows: 16_384,
        }
    }

    /// Record a learned DNS `(dst_ip, domain, expires_at_ms)` allowance from the DNS proxy.
    ///
    /// Special/metadata IPs are never recorded (prevents DNS rebinding attacks).
    pub fn record_learned_allowance(&mut self, dst_ip: IpAddr, domain: &str, expires_at_ms: u64) {
        if self.policy.block_metadata_and_local && is_special_protected_ip(dst_ip) {
            return;
        }
        let norm = normalize_domain(domain);
        if let Some(existing) = self
            .learned
            .iter_mut()
            .find(|a| a.dst_ip == dst_ip && a.domain == norm)
        {
            existing.expires_at_ms = existing.expires_at_ms.max(expires_at_ms);
        } else {
            self.learned.push(LearnedAllowance {
                dst_ip,
                domain: norm,
                expires_at_ms,
            });
        }
    }

    /// Return all currently non-expired learned allowances.
    pub fn active_allowances(&self, now_ms: u64) -> Vec<LearnedAllowance> {
        self.learned
            .iter()
            .filter(|a| a.expires_at_ms > now_ms)
            .cloned()
            .collect()
    }

    /// Check whether `dst_ip` has any active learned allowance permitted by `domain_rules`.
    fn has_any_learned_allowance(&self, dst_ip: IpAddr, now_ms: u64) -> bool {
        self.learned.iter().any(|a| {
            a.dst_ip == dst_ip
                && a.expires_at_ms > now_ms
                && self.policy.is_domain_allowed(&a.domain)
        })
    }

    /// Check whether `(dst_ip, hostname)` is both learned (non-expired) and allowed by `domain_rules`.
    fn is_learned_and_allowed(&self, dst_ip: IpAddr, hostname: &str, now_ms: u64) -> bool {
        let norm = normalize_domain(hostname);
        if !self.policy.is_domain_allowed(&norm) {
            return false;
        }
        self.learned
            .iter()
            .any(|a| a.dst_ip == dst_ip && a.expires_at_ms > now_ms && a.domain == norm)
    }

    /// Evaluate an outbound external IP packet against CIDR rules, metadata guard,
    /// learned DNS allowances, and switch-side first-flight SNI / HTTP Host inspection.
    pub fn evaluate_egress(
        &mut self,
        parsed: &ParsedIpPacket,
        raw_pkt: Vec<u8>,
        now_ms: u64,
    ) -> EgressDecision {
        let dst_ip = parsed.dst_ip;
        let is_special = self.policy.block_metadata_and_local && is_special_protected_ip(dst_ip);

        // 1. Ordered CIDR rules (first match wins).
        for rule in &self.policy.cidr_rules {
            if cidr_rule_matches(rule, parsed) {
                return match rule.action {
                    RuleAction::Deny => EgressDecision::Deny(PolicyDropReason::CidrDenied),
                    RuleAction::Allow => {
                        if is_special && !rule.cidr.is_explicit_special_override() {
                            EgressDecision::Deny(PolicyDropReason::MetadataOrSpecialRangeBlocked)
                        } else {
                            EgressDecision::Allow(vec![raw_pkt])
                        }
                    }
                };
            }
        }

        // 2. Built-in metadata / link-local / loopback block.
        if is_special {
            return EgressDecision::Deny(PolicyDropReason::MetadataOrSpecialRangeBlocked);
        }

        // 3. Domain rules (guardrail + switch-side defense-in-depth SNI/Host check).
        if !self.policy.domain_rules.is_empty() {
            // Under domain-only rules, deny UDP (including QUIC) unless a CIDR rule allowed it.
            if parsed.proto == IPPROTO_UDP {
                return EgressDecision::Deny(PolicyDropReason::UdpDeniedUnderDomainPolicy);
            }
            let TransportMeta::Tcp {
                src_port,
                dst_port,
                seq,
                flags,
                payload_offset,
                payload_len,
                ..
            } = parsed.transport
            else {
                return EgressDecision::Deny(PolicyDropReason::CidrDenied);
            };

            let flow_key = FlowKey {
                src_ip: parsed.src_ip,
                dst_ip,
                src_port,
                dst_port,
            };

            // Fast O(1) path for flows that already have a remembered verdict.
            if let Some(state) = self.flows.get(&flow_key) {
                match state {
                    FlowState::Allowed { .. } => return EgressDecision::Allow(vec![raw_pkt]),
                    FlowState::Denied => {
                        return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
                    }
                    FlowState::Inspecting(_) => {}
                }
            }

            // Destination IP must have a valid non-expired DNS allowance.
            if !self.has_any_learned_allowance(dst_ip, now_ms) {
                return EgressDecision::Deny(PolicyDropReason::UnlearnedDomainIp);
            }

            // TCP SYN opens the inspecting flow and locks ISN + 1.
            if (flags & tcp_flags::SYN) != 0 && payload_len == 0 {
                if self.flows.len() < self.max_flows {
                    self.flows.insert(
                        flow_key,
                        FlowState::Inspecting(Box::new(FirstFlightBuffer::new(Some(
                            seq.wrapping_add(1),
                        )))),
                    );
                }
                return EgressDecision::Allow(vec![raw_pkt]);
            }

            // Pure ACKs / zero-payload handshake packets pass while inspecting.
            if payload_len == 0 {
                if (flags & (tcp_flags::RST | tcp_flags::FIN)) != 0 {
                    self.flows.remove(&flow_key);
                }
                return EgressDecision::Allow(vec![raw_pkt]);
            }

            // Data segment on an inspecting flow: reassemble first flight and inspect SNI / Host.
            if !self.flows.contains_key(&flow_key) && self.flows.len() < self.max_flows {
                self.flows.insert(
                    flow_key,
                    FlowState::Inspecting(Box::new(FirstFlightBuffer::new(None))),
                );
            }

            let Some(FlowState::Inspecting(buf)) = self.flows.get_mut(&flow_key) else {
                return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
            };

            let payload_slice = &raw_pkt[payload_offset..payload_offset + payload_len];
            if buf
                .insert_segment(seq, payload_slice, raw_pkt.clone())
                .is_err()
            {
                self.flows.insert(flow_key, FlowState::Denied);
                return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
            }

            let prefix = buf.contiguous_prefix();
            if prefix.is_empty() {
                // Waiting for segment containing byte 0 (out-of-order arrival).
                return EgressDecision::Hold;
            }

            let outcome = inspect_first_flight(
                prefix,
                dst_port,
                self.policy.allow_http_host_on_port_80,
                buf.base_seq_locked,
            );

            return match outcome {
                ParseOutcome::NeedMoreBytes => {
                    if prefix.len() >= MAX_FIRST_FLIGHT_BYTES {
                        self.flows.insert(flow_key, FlowState::Denied);
                        EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
                    } else {
                        EgressDecision::Hold
                    }
                }
                ParseOutcome::Found(hostname) => {
                    if self.is_learned_and_allowed(dst_ip, &hostname, now_ms) {
                        let released = if let Some(FlowState::Inspecting(mut fbuf)) =
                            self.flows.remove(&flow_key)
                        {
                            // Release buffered packets in exact TCP sequence order!
                            sort_tcp_packets_by_seq(&mut fbuf.buffered_packets, fbuf.base_seq);
                            fbuf.buffered_packets
                        } else {
                            vec![raw_pkt]
                        };
                        self.flows.insert(
                            flow_key,
                            FlowState::Allowed {
                                domain: normalize_domain(&hostname),
                            },
                        );
                        EgressDecision::Allow(released)
                    } else {
                        self.flows.insert(flow_key, FlowState::Denied);
                        EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
                    }
                }
                ParseOutcome::Invalid => {
                    self.flows.insert(flow_key, FlowState::Denied);
                    EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
                }
            };
        }

        // 4. Fallback default action.
        match self.policy.default_action {
            RuleAction::Allow => EgressDecision::Allow(vec![raw_pkt]),
            RuleAction::Deny => EgressDecision::Deny(PolicyDropReason::CidrDenied),
        }
    }

    /// Export all switch-learned state (allowances + remembered flow verdicts)
    /// for migration or switch restart survival.
    pub fn export_state(
        &self,
        job_id: JobId,
        tenant_id: TenantId,
        network_id: u64,
        now_ms: u64,
    ) -> ExportedSandboxState {
        let learned_allowances = self.active_allowances(now_ms);
        let mut flow_verdicts = Vec::new();
        for (&flow, state) in &self.flows {
            match state {
                FlowState::Allowed { domain } => flow_verdicts.push(ExportedFlowVerdict {
                    flow,
                    verdict: ExportedVerdict::Allowed {
                        domain: domain.clone(),
                    },
                }),
                FlowState::Denied => flow_verdicts.push(ExportedFlowVerdict {
                    flow,
                    verdict: ExportedVerdict::Denied,
                }),
                FlowState::Inspecting(_) => {}
            }
        }
        ExportedSandboxState {
            job_id,
            tenant_id,
            network_id,
            policy_digest: self.policy.digest(),
            learned_allowances,
            flow_verdicts,
        }
    }

    /// Import previously exported learned allowances and remembered flow verdicts.
    pub fn import_state(&mut self, state: ExportedSandboxState, now_ms: u64) {
        for allowance in state.learned_allowances {
            if allowance.expires_at_ms > now_ms {
                self.record_learned_allowance(
                    allowance.dst_ip,
                    &allowance.domain,
                    allowance.expires_at_ms,
                );
            }
        }
        for fv in state.flow_verdicts {
            if self.flows.len() >= self.max_flows {
                break;
            }
            let st = match fv.verdict {
                ExportedVerdict::Allowed { domain } => FlowState::Allowed { domain },
                ExportedVerdict::Denied => FlowState::Denied,
            };
            self.flows.insert(fv.flow, st);
        }
    }

    /// Inspect remembered verdict for a flow (primarily for diagnostics/tests).
    pub fn flow_verdict(&self, flow: &FlowKey) -> Option<ExportedVerdict> {
        match self.flows.get(flow)? {
            FlowState::Allowed { domain } => Some(ExportedVerdict::Allowed {
                domain: domain.clone(),
            }),
            FlowState::Denied => Some(ExportedVerdict::Denied),
            FlowState::Inspecting(_) => None,
        }
    }
}

fn cidr_rule_matches(rule: &CidrRule, parsed: &ParsedIpPacket) -> bool {
    if !rule.cidr.contains(parsed.dst_ip) {
        return false;
    }
    // IPv6 extension headers are not walked: any next header other than TCP, UDP or ICMP
    // counts as an unknown protocol, which a protocol- or port-scoped deny rule takes and
    // a protocol- or port-scoped allow rule does not.
    let deny = rule.action == RuleAction::Deny;
    let proto_unknown = parsed.is_v6
        && !matches!(
            parsed.proto,
            IPPROTO_TCP | IPPROTO_UDP | IPPROTO_ICMP | IPPROTO_ICMPV6
        );
    let proto_match = rule.proto.matches(parsed.proto) || (deny && proto_unknown);
    if rule.ports.is_all() {
        return proto_match;
    }
    match parsed.transport {
        TransportMeta::Tcp { dst_port, .. } | TransportMeta::Udp { dst_port, .. } => {
            proto_match && rule.ports.contains(dst_port)
        }
        TransportMeta::Icmp { .. } => false,
        TransportMeta::Other => deny && proto_match,
    }
}

fn sort_tcp_packets_by_seq(packets: &mut [Vec<u8>], base_seq: Option<u32>) {
    let Some(base) = base_seq else {
        return;
    };
    packets.sort_by_key(|pkt| {
        crate::address::parse_ip_packet(pkt)
            .and_then(|p| match p.transport {
                TransportMeta::Tcp { seq, .. } => Some(seq.wrapping_sub(base)),
                _ => None,
            })
            .unwrap_or(u32::MAX)
    });
}

// ============================================================================
// TLS ClientHello SNI & HTTP/1.x Host Header Parsers
// ============================================================================

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseOutcome {
    Found(String),
    NeedMoreBytes,
    Invalid,
}

fn inspect_first_flight(
    data: &[u8],
    dst_port: u16,
    allow_http_port_80: bool,
    base_seq_locked: bool,
) -> ParseOutcome {
    if data.is_empty() {
        return ParseOutcome::NeedMoreBytes;
    }

    // TLS Handshake record starts with content type 0x16.
    if data[0] == 0x16 {
        return extract_tls_sni(data);
    }

    // Optional plain HTTP/1.x on port 80 with Host header check.
    if dst_port == 80 && allow_http_port_80 {
        return extract_http_host(data);
    }

    // If base_seq wasn't locked by SYN and we only have a couple of bytes,
    // wait briefly in case byte 0 arrived out-of-order.
    if !base_seq_locked && data.len() < 5 {
        return ParseOutcome::NeedMoreBytes;
    }

    ParseOutcome::Invalid
}

/// Parse a TLS ClientHello (across one or more TLS handshake records) and extract
/// the RFC 6066 `server_name` (`host_name`) extension.
pub fn extract_tls_sni(data: &[u8]) -> ParseOutcome {
    if data.len() < 5 {
        return if data[0] == 0x16 {
            ParseOutcome::NeedMoreBytes
        } else {
            ParseOutcome::Invalid
        };
    }

    // Reassemble handshake stream across one or more consecutive TLS 0x16 records.
    let mut handshake = Vec::new();
    let mut off = 0usize;
    let mut need_more_record_bytes = false;

    while off < data.len() {
        if data.len() - off < 5 {
            need_more_record_bytes = true;
            break;
        }
        let content_type = data[off];
        let major = data[off + 1];
        let minor = data[off + 2];
        if content_type != 0x16 || major != 0x03 || minor > 0x04 {
            if handshake.is_empty() {
                return ParseOutcome::Invalid;
            }
            break;
        }
        let rec_len = u16::from_be_bytes([data[off + 3], data[off + 4]]) as usize;
        if rec_len == 0 || rec_len > 16_384 {
            return ParseOutcome::Invalid;
        }
        let avail = (data.len() - (off + 5)).min(rec_len);
        handshake.extend_from_slice(&data[off + 5..off + 5 + avail]);
        if avail < rec_len {
            need_more_record_bytes = true;
            break;
        }
        off += 5 + rec_len;

        // Check if we already have the full ClientHello handshake message.
        if handshake.len() >= 4 {
            let hs_len = ((handshake[1] as usize) << 16)
                | ((handshake[2] as usize) << 8)
                | (handshake[3] as usize);
            if handshake.len() >= 4 + hs_len {
                break;
            }
        }
    }

    if handshake.len() < 4 {
        return ParseOutcome::NeedMoreBytes;
    }
    if handshake[0] != 0x01 {
        // Not a ClientHello
        return ParseOutcome::Invalid;
    }
    let hs_len =
        ((handshake[1] as usize) << 16) | ((handshake[2] as usize) << 8) | (handshake[3] as usize);
    let total_hs = 4 + hs_len;

    // Parse ClientHello fields progressively so even huge ClientHellos can yield
    // SNI as soon as the SNI extension is present in the contiguous prefix.
    let body = &handshake[4..handshake.len().min(total_hs)];
    let is_complete = handshake.len() >= total_hs && !need_more_record_bytes;

    // client_version (2) + random (32) = 34 bytes
    let mut pos = 34usize;
    if body.len() < pos + 1 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // session_id
    let sid_len = body[pos] as usize;
    pos += 1 + sid_len;
    if body.len() < pos + 2 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // cipher_suites
    let cs_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2 + cs_len;
    if body.len() < pos + 1 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // compression_methods
    let comp_len = body[pos] as usize;
    pos += 1 + comp_len;
    if body.len() < pos + 2 {
        return if is_complete {
            ParseOutcome::Invalid
        } else {
            ParseOutcome::NeedMoreBytes
        };
    }

    // extensions
    let ext_total = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    let ext_end = pos + ext_total;

    while pos < ext_end {
        if body.len() < pos + 4 {
            return if is_complete {
                ParseOutcome::Invalid
            } else {
                ParseOutcome::NeedMoreBytes
            };
        }
        let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
        let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
        pos += 4;
        if body.len() < pos + ext_len {
            return if is_complete {
                ParseOutcome::Invalid
            } else {
                ParseOutcome::NeedMoreBytes
            };
        }
        let ext_data = &body[pos..pos + ext_len];
        pos += ext_len;

        if ext_type == 0x0000 {
            return parse_sni_extension(ext_data);
        }
    }

    if is_complete {
        ParseOutcome::Invalid
    } else {
        ParseOutcome::NeedMoreBytes
    }
}

fn parse_sni_extension(ext: &[u8]) -> ParseOutcome {
    if ext.len() < 2 {
        return ParseOutcome::Invalid;
    }
    let list_len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
    if 2 + list_len > ext.len() {
        return ParseOutcome::Invalid;
    }
    let mut pos = 2usize;
    let end = 2 + list_len;
    while pos + 3 <= end {
        let name_type = ext[pos];
        let name_len = u16::from_be_bytes([ext[pos + 1], ext[pos + 2]]) as usize;
        pos += 3;
        if pos + name_len > end {
            return ParseOutcome::Invalid;
        }
        if name_type == 0x00 {
            let Ok(name) = core::str::from_utf8(&ext[pos..pos + name_len]) else {
                return ParseOutcome::Invalid;
            };
            if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
                return ParseOutcome::Invalid;
            }
            return ParseOutcome::Found(normalize_domain(name));
        }
        pos += name_len;
    }
    ParseOutcome::Invalid
}

/// Extract the `Host:` header from an HTTP/1.x request head (rejecting missing or
/// conflicting duplicate `Host:` headers).
pub fn extract_http_host(data: &[u8]) -> ParseOutcome {
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"HEAD ",
        b"DELETE ",
        b"PATCH ",
        b"OPTIONS ",
    ];

    let matches_any_method = METHODS.iter().any(|m| {
        if data.len() >= m.len() {
            data.starts_with(m)
        } else {
            m.starts_with(data)
        }
    });
    if !matches_any_method {
        return ParseOutcome::Invalid;
    }

    let Some(header_end) = data.windows(4).position(|w| w == b"\r\n\r\n") else {
        return ParseOutcome::NeedMoreBytes;
    };

    let Ok(head_str) = core::str::from_utf8(&data[..header_end]) else {
        return ParseOutcome::Invalid;
    };

    let mut found_host: Option<String> = None;
    for line in head_str.split("\r\n").skip(1) {
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("host")
        {
            let trimmed = val.trim();
            if trimmed.is_empty() {
                return ParseOutcome::Invalid;
            }
            // Strip optional `:port` (handling IPv6 bracketed literals safely)
            let host_only = if trimmed.starts_with('[') {
                trimmed
            } else {
                trimmed.split_once(':').map(|(h, _)| h).unwrap_or(trimmed)
            };
            let norm = normalize_domain(host_only);
            if let Some(prev) = &found_host {
                if *prev != norm {
                    return ParseOutcome::Invalid;
                }
            } else {
                found_host = Some(norm);
            }
        }
    }

    match found_host {
        Some(h) if !h.is_empty() => ParseOutcome::Found(h),
        _ => ParseOutcome::Invalid,
    }
}

// ============================================================================
// Exportable & HMAC-SHA256 Authenticated State Tokens
// ============================================================================

/// Switch-learned per-sandbox state exported across switch restarts or sandbox moves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportedSandboxState {
    pub job_id: JobId,
    pub tenant_id: TenantId,
    pub network_id: u64,
    pub policy_digest: [u8; SHA256_LEN],
    pub learned_allowances: Vec<LearnedAllowance>,
    pub flow_verdicts: Vec<ExportedFlowVerdict>,
}

/// Errors returned when unsealing an HMAC-authenticated sandbox policy state token.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StateTokenError {
    TooShort,
    InvalidMagic,
    UnsupportedVersion(u16),
    InvalidMac,
    MalformedBody,
    IdentityMismatch,
    PolicyMismatch,
}

impl core::fmt::Display for StateTokenError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooShort => write!(f, "policy state token too short"),
            Self::InvalidMagic => write!(f, "invalid policy state token magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported state token version {v}"),
            Self::InvalidMac => write!(f, "policy state token HMAC verification failed"),
            Self::MalformedBody => write!(f, "malformed policy state token body"),
            Self::IdentityMismatch => {
                write!(
                    f,
                    "policy state token bound to a different sandbox or network"
                )
            }
            Self::PolicyMismatch => write!(f, "policy state token bound to a different policy"),
        }
    }
}

impl std::error::Error for StateTokenError {}

/// Serialize and authenticate [`ExportedSandboxState`] with an HMAC-SHA256 tag
/// keyed by a switch/cluster secret that wardens never possess. Each learned allowance
/// carries its remaining validity at `now_ms` on the sealing switch.
pub fn seal_sandbox_state(
    state: &ExportedSandboxState,
    cluster_secret: &[u8; 32],
    now_ms: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&STATE_TOKEN_MAGIC);
    out.extend_from_slice(&STATE_TOKEN_VERSION.to_le_bytes());
    out.extend_from_slice(&state.job_id.to_le_bytes());
    out.extend_from_slice(&state.tenant_id.to_le_bytes());
    out.extend_from_slice(&state.network_id.to_le_bytes());
    out.extend_from_slice(&state.policy_digest);

    out.extend_from_slice(&(state.learned_allowances.len() as u32).to_le_bytes());
    for a in &state.learned_allowances {
        encode_ip(&mut out, a.dst_ip);
        out.extend_from_slice(&(a.domain.len() as u16).to_le_bytes());
        out.extend_from_slice(a.domain.as_bytes());
        out.extend_from_slice(&a.expires_at_ms.saturating_sub(now_ms).to_le_bytes());
    }

    out.extend_from_slice(&(state.flow_verdicts.len() as u32).to_le_bytes());
    for fv in &state.flow_verdicts {
        encode_ip(&mut out, fv.flow.src_ip);
        encode_ip(&mut out, fv.flow.dst_ip);
        out.extend_from_slice(&fv.flow.src_port.to_le_bytes());
        out.extend_from_slice(&fv.flow.dst_port.to_le_bytes());
        match &fv.verdict {
            ExportedVerdict::Allowed { domain } => {
                out.push(1);
                out.extend_from_slice(&(domain.len() as u16).to_le_bytes());
                out.extend_from_slice(domain.as_bytes());
            }
            ExportedVerdict::Denied => {
                out.push(0);
            }
        }
    }

    let mac = hmac_sha256(cluster_secret, &out);
    out.extend_from_slice(&mac);
    out
}

/// Verify the HMAC-SHA256 tag and identity/policy bindings of an opaque state token,
/// returning the authenticated [`ExportedSandboxState`] with allowance expiries relative
/// to `anchor_ms` on the receiving switch.
pub fn unseal_sandbox_state(
    token: &[u8],
    expected_job_id: JobId,
    expected_network_id: u64,
    expected_policy_digest: &[u8; SHA256_LEN],
    cluster_secret: &[u8; 32],
    anchor_ms: u64,
) -> Result<ExportedSandboxState, StateTokenError> {
    let min_len = 4 + 2 + 10 + 8 + 8 + 32 + 4 + 4 + SHA256_LEN;
    if token.len() < min_len {
        return Err(StateTokenError::TooShort);
    }

    let body_len = token.len() - SHA256_LEN;
    let body = &token[..body_len];
    let mac: [u8; SHA256_LEN] = token[body_len..].try_into().unwrap();
    if !verify_hmac_sha256(cluster_secret, body, &mac) {
        return Err(StateTokenError::InvalidMac);
    }

    if body[0..4] != STATE_TOKEN_MAGIC {
        return Err(StateTokenError::InvalidMagic);
    }
    let version = u16::from_le_bytes([body[4], body[5]]);
    if version != STATE_TOKEN_VERSION {
        return Err(StateTokenError::UnsupportedVersion(version));
    }

    let mut cur = 6usize;
    let job_id = JobId::from_le_bytes(read_exact::<10>(body, &mut cur)?);
    let tenant_id = u64::from_le_bytes(read_exact::<8>(body, &mut cur)?);
    let network_id = u64::from_le_bytes(read_exact::<8>(body, &mut cur)?);
    let policy_digest = read_exact::<32>(body, &mut cur)?;

    if job_id != expected_job_id || network_id != expected_network_id {
        return Err(StateTokenError::IdentityMismatch);
    }
    if &policy_digest != expected_policy_digest {
        return Err(StateTokenError::PolicyMismatch);
    }

    let allowance_count = u32::from_le_bytes(read_exact::<4>(body, &mut cur)?) as usize;
    let mut learned_allowances = Vec::with_capacity(allowance_count.min(4096));
    for _ in 0..allowance_count {
        let dst_ip = decode_ip(body, &mut cur)?;
        let dom_len = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?) as usize;
        let dom_bytes = read_slice(body, &mut cur, dom_len)?;
        let domain = core::str::from_utf8(dom_bytes)
            .map_err(|_| StateTokenError::MalformedBody)?
            .to_owned();
        let remaining_ms = u64::from_le_bytes(read_exact::<8>(body, &mut cur)?);
        if remaining_ms == 0 {
            continue;
        }
        learned_allowances.push(LearnedAllowance {
            dst_ip,
            domain,
            expires_at_ms: anchor_ms.saturating_add(remaining_ms),
        });
    }

    let verdict_count = u32::from_le_bytes(read_exact::<4>(body, &mut cur)?) as usize;
    let mut flow_verdicts = Vec::with_capacity(verdict_count.min(4096));
    for _ in 0..verdict_count {
        let src_ip = decode_ip(body, &mut cur)?;
        let dst_ip = decode_ip(body, &mut cur)?;
        let src_port = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?);
        let dst_port = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?);
        let tag = read_exact::<1>(body, &mut cur)?[0];
        let verdict = match tag {
            0 => ExportedVerdict::Denied,
            1 => {
                let dom_len = u16::from_le_bytes(read_exact::<2>(body, &mut cur)?) as usize;
                let dom_bytes = read_slice(body, &mut cur, dom_len)?;
                let domain = core::str::from_utf8(dom_bytes)
                    .map_err(|_| StateTokenError::MalformedBody)?
                    .to_owned();
                ExportedVerdict::Allowed { domain }
            }
            _ => return Err(StateTokenError::MalformedBody),
        };
        flow_verdicts.push(ExportedFlowVerdict {
            flow: FlowKey {
                src_ip,
                dst_ip,
                src_port,
                dst_port,
            },
            verdict,
        });
    }

    if cur != body.len() {
        return Err(StateTokenError::MalformedBody);
    }

    Ok(ExportedSandboxState {
        job_id,
        tenant_id,
        network_id,
        policy_digest,
        learned_allowances,
        flow_verdicts,
    })
}

fn encode_ip(out: &mut Vec<u8>, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            out.push(4);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.push(6);
            out.extend_from_slice(&v6.octets());
        }
    }
}

fn decode_ip(buf: &[u8], cur: &mut usize) -> Result<IpAddr, StateTokenError> {
    let family = read_exact::<1>(buf, cur)?[0];
    match family {
        4 => Ok(IpAddr::V4(Ipv4Addr::from(read_exact::<4>(buf, cur)?))),
        6 => Ok(IpAddr::V6(Ipv6Addr::from(read_exact::<16>(buf, cur)?))),
        _ => Err(StateTokenError::MalformedBody),
    }
}

fn read_exact<const N: usize>(buf: &[u8], cur: &mut usize) -> Result<[u8; N], StateTokenError> {
    if buf.len().saturating_sub(*cur) < N {
        return Err(StateTokenError::MalformedBody);
    }
    let arr: [u8; N] = buf[*cur..*cur + N].try_into().unwrap();
    *cur += N;
    Ok(arr)
}

fn read_slice<'a>(buf: &'a [u8], cur: &mut usize, len: usize) -> Result<&'a [u8], StateTokenError> {
    if buf.len().saturating_sub(*cur) < len {
        return Err(StateTokenError::MalformedBody);
    }
    let s = &buf[*cur..*cur + len];
    *cur += len;
    Ok(s)
}

/// Build a synthetic TLS 1.3 ClientHello containing a large post-quantum key_share
/// padding extension plus the given `sni` hostname (useful for tests & benchmarks).
pub fn build_tls_client_hello(sni: &str, key_share_padding_bytes: usize) -> Vec<u8> {
    let mut exts = Vec::new();

    // Put a post-quantum key_share extension (type 0x0033) BEFORE SNI so the SNI
    // sits well past the first TCP segment (like X25519MLKEM768 = 1216+ bytes)!
    if key_share_padding_bytes > 0 {
        exts.extend_from_slice(&0x0033u16.to_be_bytes());
        exts.extend_from_slice(&(key_share_padding_bytes as u16).to_be_bytes());
        exts.resize(exts.len() + key_share_padding_bytes, 0x5A);
    }

    // SNI extension (type 0x0000)
    if !sni.is_empty() {
        let name_bytes = sni.as_bytes();
        let entry_len = 1 + 2 + name_bytes.len();
        let ext_len = 2 + entry_len;
        exts.extend_from_slice(&0x0000u16.to_be_bytes());
        exts.extend_from_slice(&(ext_len as u16).to_be_bytes());
        exts.extend_from_slice(&(entry_len as u16).to_be_bytes());
        exts.push(0x00); // host_name
        exts.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes());
        exts.extend_from_slice(name_bytes);
    }

    // ClientHello body
    let mut ch = Vec::new();
    ch.extend_from_slice(&[0x03, 0x03]); // TLS 1.2 legacy version
    ch.extend_from_slice(&[0x11u8; 32]); // random
    ch.push(32); // session_id_len
    ch.extend_from_slice(&[0x22u8; 32]); // session_id
    ch.extend_from_slice(&4u16.to_be_bytes()); // cipher_suites len
    ch.extend_from_slice(&[0x13, 0x01, 0x13, 0x02]); // TLS_AES_128/256_GCM
    ch.push(1); // compression methods len
    ch.push(0); // null compression
    ch.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    ch.extend_from_slice(&exts);

    // Handshake header
    let mut hs = Vec::with_capacity(4 + ch.len());
    hs.push(0x01); // ClientHello
    let hl = ch.len();
    hs.push(((hl >> 16) & 0xff) as u8);
    hs.push(((hl >> 8) & 0xff) as u8);
    hs.push((hl & 0xff) as u8);
    hs.extend_from_slice(&ch);

    // TLS record header
    let mut rec = Vec::with_capacity(5 + hs.len());
    rec.push(0x16); // Handshake
    rec.extend_from_slice(&[0x03, 0x01]); // TLS 1.0 record layer version
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

#[cfg(test)]
mod tests {
    #[test]
    fn cidr_from_str() {
        use std::str::FromStr;
        assert_eq!(
            IpCidr::from_str("10.1.0.0/16"),
            Ok(IpCidr::v4(Ipv4Addr::new(10, 1, 0, 0), 16))
        );
        assert_eq!(
            IpCidr::from_str("127.0.0.1"),
            Ok(IpCidr::v4(Ipv4Addr::LOCALHOST, 32))
        );
        assert_eq!(
            IpCidr::from_str("fd00::/8"),
            Ok(IpCidr::v6("fd00::".parse().unwrap(), 8))
        );
        assert!(IpCidr::from_str("10.0.0.0/33").is_err());
        assert!(IpCidr::from_str("example.com").is_err());
    }

    use super::*;
    use crate::address::{build_ipv4_tcp_packet, parse_ip_packet};

    #[test]
    fn post_quantum_client_hello_1byte_out_of_order_reassembly() {
        let mut engine = SandboxPolicyEngine::new(EgressPolicy::allow_domains(["*.example.com"]));
        let dst = Ipv4Addr::new(93, 184, 216, 34);
        let src = Ipv4Addr::new(198, 51, 100, 10);
        engine.record_learned_allowance(IpAddr::V4(dst), "api.example.com", 60_000);

        // 2,048+ byte post-quantum ClientHello
        let ch = build_tls_client_hello("api.example.com", 2000);
        assert!(ch.len() > 2048);

        // 1. Send SYN (ISN = 1000 -> base_seq = 1001)
        let syn = build_ipv4_tcp_packet(src, dst, 50000, 443, 1000, 0, tcp_flags::SYN, 65535, &[]);
        let parsed_syn = parse_ip_packet(&syn).unwrap();
        assert!(matches!(
            engine.evaluate_egress(&parsed_syn, syn, 1000),
            EgressDecision::Allow(_)
        ));

        // 2. Split into 1-byte segments, send bytes 1..N first in reverse chunks, byte 0 LAST!
        for i in (1..ch.len()).rev() {
            let pkt = build_ipv4_tcp_packet(
                src,
                dst,
                50000,
                443,
                1001 + i as u32,
                1,
                tcp_flags::ACK,
                65535,
                &ch[i..i + 1],
            );
            let parsed = parse_ip_packet(&pkt).unwrap();
            assert_eq!(
                engine.evaluate_egress(&parsed, pkt, 1000),
                EgressDecision::Hold
            );
        }

        // Byte 0 arrives last -> contiguous stream completes -> SNI verified -> all packets released!
        let pkt0 = build_ipv4_tcp_packet(
            src,
            dst,
            50000,
            443,
            1001,
            1,
            tcp_flags::ACK,
            65535,
            &ch[0..1],
        );
        let parsed0 = parse_ip_packet(&pkt0).unwrap();
        match engine.evaluate_egress(&parsed0, pkt0, 1000) {
            EgressDecision::Allow(released) => assert_eq!(released.len(), ch.len()),
            other => panic!("expected Allow with all segments, got {other:?}"),
        }

        // Subsequent segment passes immediately via remembered verdict!
        let next = build_ipv4_tcp_packet(
            src,
            dst,
            50000,
            443,
            1001 + ch.len() as u32,
            1,
            tcp_flags::ACK,
            65535,
            b"application data",
        );
        let parsed_next = parse_ip_packet(&next).unwrap();
        assert!(matches!(
            engine.evaluate_egress(&parsed_next, next, 1000),
            EgressDecision::Allow(v) if v.len() == 1
        ));
    }

    #[test]
    fn sealed_state_token_round_trip_and_tamper_rejection() {
        let policy = EgressPolicy::allow_domains(["api.example.com"]);
        let state = ExportedSandboxState {
            job_id: JobId::new(1, 99),
            tenant_id: 7,
            network_id: 42,
            policy_digest: policy.digest(),
            learned_allowances: vec![LearnedAllowance {
                dst_ip: IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                domain: "api.example.com".into(),
                expires_at_ms: 99_999,
            }],
            flow_verdicts: vec![ExportedFlowVerdict {
                flow: FlowKey {
                    src_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
                    dst_ip: IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                    src_port: 12345,
                    dst_port: 443,
                },
                verdict: ExportedVerdict::Allowed {
                    domain: "api.example.com".into(),
                },
            }],
        };

        let secret = [0xABu8; 32];
        let mut at_seal = state.clone();
        let mut expired = state.learned_allowances[0].clone();
        expired.expires_at_ms = 99_980;
        at_seal.learned_allowances.push(expired);
        let token = seal_sandbox_state(&at_seal, &secret, 99_990);
        let unsealed =
            unseal_sandbox_state(&token, state.job_id, 42, &policy.digest(), &secret, 100).unwrap();
        let mut expected = state.clone();
        expected.learned_allowances[0].expires_at_ms = 109;
        assert_eq!(unsealed, expected);

        // Sealing at zero writes the absolute expiry used in v2. Authenticate the v2 header.
        let mut previous = seal_sandbox_state(&state, &secret, 0);
        previous.truncate(previous.len() - SHA256_LEN);
        previous[4..6].copy_from_slice(&2u16.to_le_bytes());
        previous.extend_from_slice(&hmac_sha256(&secret, &previous));
        assert_eq!(
            unseal_sandbox_state(&previous, state.job_id, 42, &policy.digest(), &secret, 100),
            Err(StateTokenError::UnsupportedVersion(2))
        );

        // Tampered byte fails MAC check
        let mut forged = token.clone();
        forged[12] ^= 0x01;
        assert_eq!(
            unseal_sandbox_state(&forged, state.job_id, 42, &policy.digest(), &secret, 0),
            Err(StateTokenError::InvalidMac)
        );

        // Replay under a different sandbox ID fails identity check
        assert_eq!(
            unseal_sandbox_state(&token, JobId::new(1, 100), 42, &policy.digest(), &secret, 0),
            Err(StateTokenError::IdentityMismatch)
        );

        // Token sealed under one CIDR port range is refused under another
        let cidr = IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24);
        let mut p_443 = EgressPolicy::deny_all();
        p_443
            .cidr_rules
            .push(CidrRule::allow(cidr).with_ports(PortRange { lo: 443, hi: 443 }));
        let p_all = EgressPolicy::allow_cidrs([cidr]);
        let mut port_state = state.clone();
        port_state.policy_digest = p_443.digest();
        let port_token = seal_sandbox_state(&port_state, &secret, 0);
        assert_eq!(
            unseal_sandbox_state(
                &port_token,
                port_state.job_id,
                42,
                &p_443.digest(),
                &secret,
                0
            ),
            Ok(port_state)
        );
        assert_eq!(
            unseal_sandbox_state(&port_token, state.job_id, 42, &p_all.digest(), &secret, 0),
            Err(StateTokenError::PolicyMismatch)
        );
    }

    fn build_ipv4_icmp_echo(src: Ipv4Addr, dst: Ipv4Addr, echo_id: u16) -> Vec<u8> {
        let mut pkt = vec![0x45, 0, 0, 28, 0, 0, 0, 0, 64, IPPROTO_ICMP, 0, 0];
        pkt.extend_from_slice(&src.octets());
        pkt.extend_from_slice(&dst.octets());
        let [id_hi, id_lo] = echo_id.to_be_bytes();
        pkt.extend_from_slice(&[8, 0, 0, 0, id_hi, id_lo, 0, 1]);
        let ip_sum = crate::address::ipv4_header_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&ip_sum.to_be_bytes());
        let icmp_sum = crate::address::internet_checksum(&pkt[20..]);
        pkt[22..24].copy_from_slice(&icmp_sum.to_be_bytes());
        pkt
    }

    fn refragment_ipv4(mut pkt: Vec<u8>, len: usize, more: bool, offset: usize) -> Vec<u8> {
        pkt.truncate(len);
        pkt[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        let field = (u16::from(more) << 13) | (offset / 8) as u16;
        pkt[6..8].copy_from_slice(&field.to_be_bytes());
        pkt[10..12].copy_from_slice(&[0, 0]);
        let sum = crate::address::ipv4_header_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&sum.to_be_bytes());
        pkt
    }

    #[test]
    fn port_range_matching_and_non_all_never_matches_icmp() {
        assert!(PortRange::ALL.is_all());
        assert!(PortRange::ALL.contains(0));
        assert!(PortRange::ALL.contains(u16::MAX));
        let https = PortRange { lo: 443, hi: 443 };
        assert!(!https.is_all());
        assert!(https.contains(443));
        assert!(!https.contains(80));

        let mut policy = EgressPolicy::deny_all();
        policy.cidr_rules.push(
            CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                .with_proto(CidrProto::Any)
                .with_ports(PortRange { lo: 443, hi: 444 }),
        );
        let mut engine = SandboxPolicyEngine::new(policy);

        let src = Ipv4Addr::new(198, 51, 100, 1);
        let dst = Ipv4Addr::new(203, 0, 113, 9);

        let tcp_443 = build_ipv4_tcp_packet(src, dst, 40000, 443, 1, 0, tcp_flags::SYN, 65535, &[]);
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&tcp_443).unwrap(), tcp_443, 0),
            EgressDecision::Allow(_)
        ));

        let udp_444 = crate::address::build_ipv4_udp_packet(src, dst, 40001, 444, b"hi");
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&udp_444).unwrap(), udp_444, 0),
            EgressDecision::Allow(_)
        ));

        let tcp_80 = build_ipv4_tcp_packet(src, dst, 40002, 80, 1, 0, tcp_flags::SYN, 65535, &[]);
        assert_eq!(
            engine.evaluate_egress(&parse_ip_packet(&tcp_80).unwrap(), tcp_80, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );

        let icmp = build_ipv4_icmp_echo(src, dst, 443);
        assert_eq!(crate::address::internet_checksum(&icmp[20..]), 0);
        let parsed_icmp = parse_ip_packet(&icmp).unwrap();
        assert_eq!(
            parsed_icmp.transport,
            TransportMeta::Icmp {
                icmp_type: 8,
                icmp_code: 0,
                echo_id: Some(443),
            }
        );
        assert_eq!(
            engine.evaluate_egress(&parsed_icmp, icmp, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );
    }

    #[test]
    fn port_range_deny_fails_closed_on_unreadable_l4() {
        let policy = EgressPolicy {
            default_action: RuleAction::Allow,
            cidr_rules: vec![
                CidrRule::deny(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                    .with_proto(CidrProto::Tcp)
                    .with_ports(PortRange { lo: 22, hi: 22 }),
                CidrRule::deny(IpCidr::v6("2001:db8::".parse().unwrap(), 32))
                    .with_proto(CidrProto::Tcp)
                    .with_ports(PortRange { lo: 22, hi: 22 }),
            ],
            ..EgressPolicy::deny_all()
        };
        let mut engine = SandboxPolicyEngine::new(policy);

        let src4 = Ipv4Addr::new(198, 51, 100, 1);
        let dst4 = Ipv4Addr::new(203, 0, 113, 7);
        let src6: Ipv6Addr = "2001:db8:1::1".parse().unwrap();
        let dst6: Ipv6Addr = "2001:db8::7".parse().unwrap();

        // IPv4 tiny first fragment (MF set, 8 bytes of TCP header < 20 bytes) -> Denied.
        let whole = build_ipv4_tcp_packet(src4, dst4, 40_000, 22, 1, 0, tcp_flags::SYN, 65535, &[]);
        let tiny_first = refragment_ipv4(whole.clone(), 28, true, 0);
        let parsed_first = parse_ip_packet(&tiny_first).unwrap();
        assert_eq!(parsed_first.transport, TransportMeta::Other);
        assert_eq!(
            engine.evaluate_egress(&parsed_first, tiny_first, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );

        // IPv4 non-first fragment (fragment offset != 0, protocol TCP) -> Denied.
        let mut second = whole[..20].to_vec();
        second.extend_from_slice(&whole[28..40]);
        let non_first = refragment_ipv4(second, 32, false, 8);
        let parsed_second = parse_ip_packet(&non_first).unwrap();
        assert!(parsed_second.is_non_first_fragment);
        assert_eq!(parsed_second.transport, TransportMeta::Other);
        assert_eq!(
            engine.evaluate_egress(&parsed_second, non_first, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );

        // IPv6 packet with an 8-byte Hop-by-Hop header before TCP -> Denied.
        let mut hop = crate::address::build_ipv6_tcp_packet(
            src6,
            dst6,
            40_001,
            22,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        let payload_len = u16::from_be_bytes([hop[4], hop[5]]) + 8;
        hop[4..6].copy_from_slice(&payload_len.to_be_bytes());
        hop[6] = 0; // Hop-by-Hop Options
        hop.splice(40..40, [IPPROTO_TCP, 0, 1, 4, 0, 0, 0, 0]);
        let parsed_hop = parse_ip_packet(&hop).unwrap();
        assert!(parsed_hop.is_v6);
        assert_eq!(parsed_hop.transport, TransportMeta::Other);
        assert_eq!(
            engine.evaluate_egress(&parsed_hop, hop, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );

        // Unfragmented TCP SYN to port 23 -> Allowed.
        let tcp_23 =
            build_ipv4_tcp_packet(src4, dst4, 40_002, 23, 1, 0, tcp_flags::SYN, 65535, &[]);
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&tcp_23).unwrap(), tcp_23, 0),
            EgressDecision::Allow(_)
        ));
        let tcp6_23 = crate::address::build_ipv6_tcp_packet(
            src6,
            dst6,
            40_002,
            23,
            1,
            0,
            tcp_flags::SYN,
            65535,
            &[],
        );
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&tcp6_23).unwrap(), tcp6_23, 0),
            EgressDecision::Allow(_)
        ));

        // Unfragmented UDP to port 22 -> Allowed (rule is tcp-only).
        let udp_22 = crate::address::build_ipv4_udp_packet(src4, dst4, 40_003, 22, b"hi");
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&udp_22).unwrap(), udp_22, 0),
            EgressDecision::Allow(_)
        ));
        let udp6_22 = crate::address::build_ipv6_udp_packet(src6, dst6, 40_003, 22, b"hi");
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&udp6_22).unwrap(), udp6_22, 0),
            EgressDecision::Allow(_)
        ));

        // ICMP echo -> Allowed.
        let icmp = build_ipv4_icmp_echo(src4, dst4, 22);
        assert!(matches!(
            engine.evaluate_egress(&parse_ip_packet(&icmp).unwrap(), icmp, 0),
            EgressDecision::Allow(_)
        ));
    }

    #[test]
    fn proto_scoped_rules_fail_closed_behind_ipv6_extension_headers() {
        let net = IpCidr::v6("2001:db8::".parse().unwrap(), 32);
        let src: Ipv6Addr = "2001:db8:1::1".parse().unwrap();
        let dst: Ipv6Addr = "2001:db8::7".parse().unwrap();
        let hop_by_hop_tcp = || {
            let mut pkt = crate::address::build_ipv6_tcp_packet(
                src,
                dst,
                40_001,
                443,
                1,
                0,
                tcp_flags::SYN,
                65535,
                &[],
            );
            let payload_len = u16::from_be_bytes([pkt[4], pkt[5]]) + 8;
            pkt[4..6].copy_from_slice(&payload_len.to_be_bytes());
            pkt[6] = 0;
            pkt.splice(40..40, [IPPROTO_TCP, 0, 1, 4, 0, 0, 0, 0]);
            pkt
        };

        let mut deny_tcp = SandboxPolicyEngine::new(EgressPolicy {
            default_action: RuleAction::Allow,
            cidr_rules: vec![CidrRule::deny(net).with_proto(CidrProto::Tcp)],
            ..EgressPolicy::deny_all()
        });
        let pkt = hop_by_hop_tcp();
        assert_eq!(
            deny_tcp.evaluate_egress(&parse_ip_packet(&pkt).unwrap(), pkt, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );
        let udp = crate::address::build_ipv6_udp_packet(src, dst, 40_002, 443, b"hi");
        assert!(matches!(
            deny_tcp.evaluate_egress(&parse_ip_packet(&udp).unwrap(), udp, 0),
            EgressDecision::Allow(_)
        ));

        let mut allow_tcp = SandboxPolicyEngine::new(EgressPolicy {
            cidr_rules: vec![CidrRule::allow(net).with_proto(CidrProto::Tcp)],
            ..EgressPolicy::deny_all()
        });
        let pkt = hop_by_hop_tcp();
        assert_eq!(
            allow_tcp.evaluate_egress(&parse_ip_packet(&pkt).unwrap(), pkt, 0),
            EgressDecision::Deny(PolicyDropReason::CidrDenied)
        );
    }

    #[test]
    fn digest_distinguishes_cidr_rule_fields() {
        let cidr_a = IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24);
        let cidr_b = IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 25);
        let base_rule = CidrRule::allow(cidr_a)
            .with_proto(CidrProto::Tcp)
            .with_ports(PortRange { lo: 443, hi: 443 });

        let with_rule = |rule: CidrRule| {
            let mut p = EgressPolicy::deny_all();
            p.cidr_rules.push(rule);
            p
        };

        let base = with_rule(base_rule);
        assert_eq!(base.digest(), with_rule(base_rule).digest());

        let all_ports = with_rule(base_rule.with_ports(PortRange::ALL));
        assert_eq!(
            all_ports.digest(),
            with_rule(base_rule.with_ports(PortRange::ALL)).digest()
        );

        // Differing only in port range
        let diff_port = with_rule(base_rule.with_ports(PortRange { lo: 80, hi: 80 }));
        let diff_port_hi = with_rule(base_rule.with_ports(PortRange { lo: 443, hi: 444 }));
        assert_ne!(base.digest(), all_ports.digest());
        assert_ne!(base.digest(), diff_port.digest());
        assert_ne!(base.digest(), diff_port_hi.digest());

        // Differing only in protocol
        let diff_proto = with_rule(base_rule.with_proto(CidrProto::Udp));
        assert_ne!(base.digest(), diff_proto.digest());

        // Differing only in action
        let diff_action = with_rule(
            CidrRule::deny(cidr_a)
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        );
        assert_ne!(base.digest(), diff_action.digest());

        // Differing only in CIDR
        let diff_cidr = with_rule(
            CidrRule::allow(cidr_b)
                .with_proto(CidrProto::Tcp)
                .with_ports(PortRange { lo: 443, hi: 443 }),
        );
        assert_ne!(base.digest(), diff_cidr.digest());
    }
}
