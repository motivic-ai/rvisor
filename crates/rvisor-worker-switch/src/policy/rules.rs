//! Egress port blocks, source validation, CIDR/domain policy rules, and
//! metadata/special-range protection.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_protocol::JobId;

use crate::address::{
    IPPROTO_ICMP, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP, ParsedIpPacket, TransportMeta,
};
use crate::crypto::{SHA256_LEN, Sha256};

use super::token::{ExportedSandboxState, StateTokenError, unseal_sandbox_state};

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
    pub(super) fn is_explicit_special_override(self) -> bool {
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

    pub(crate) fn unseal_state(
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
