//! Versioned, bounded wire format (`NetPolicySpec` v1) for tenant-facing
//! per-job egress policies and compilation into [`EgressPolicy`].

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use crate::policy::{CidrProto, CidrRule, DomainRule, EgressPolicy, IpCidr, PortRange, RuleAction};

/// Wire magic bytes for `NetPolicySpec` (`"RVNP"`).
pub const NET_POLICY_SPEC_MAGIC: [u8; 4] = *b"RVNP";

/// Wire format version for `NetPolicySpec`.
pub const NET_POLICY_SPEC_VERSION: u16 = 1;

/// Maximum number of CIDR rules permitted in a `NetPolicySpec`.
pub const MAX_NET_POLICY_CIDR_RULES: usize = 128;

/// Maximum number of domain rules permitted in a `NetPolicySpec`.
pub const MAX_NET_POLICY_DOMAIN_RULES: usize = 64;

/// Maximum byte length of a single domain pattern in `NetPolicySpec`.
pub const MAX_NET_POLICY_DOMAIN_LEN: usize = 253;

/// Maximum total encoded byte length of a `NetPolicySpec`.
pub const MAX_NET_POLICY_SPEC_BYTES: usize = 8192;

const HEADER_LEN: usize = 12;
const FLAG_ALLOW_HTTP_HOST_ON_PORT_80: u8 = 1 << 0;

/// Validation and codec errors for [`NetPolicySpec`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NetPolicySpecError {
    TooShort,
    TooLong { len: usize, max: usize },
    InvalidMagic,
    UnsupportedVersion(u16),
    ReservedFlagsSet(u8),
    InvalidAction(u8),
    InvalidAddressFamily(u8),
    InvalidProto(u8),
    TooManyCidrRules { count: usize, max: usize },
    TooManyDomainRules { count: usize, max: usize },
    InvalidPrefixLen { prefix_len: u8, max: u8 },
    NonCanonicalCidr,
    InvalidPortRange { lo: u16, hi: u16 },
    PortsNotAllowedForIcmp,
    EmptyDomainPattern,
    DomainPatternTooLong { len: usize, max: usize },
    NonAsciiDomainPattern,
    UppercaseDomainPattern,
    InvalidDomainPattern,
    DomainRulesRequireDefaultDeny,
    TrailingBytes(usize),
}

impl fmt::Display for NetPolicySpecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort => write!(f, "network policy spec truncated"),
            Self::TooLong { len, max } => {
                write!(f, "network policy spec length {len} exceeds maximum {max}")
            }
            Self::InvalidMagic => write!(f, "invalid network policy spec magic"),
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported network policy spec version {v}")
            }
            Self::ReservedFlagsSet(flags) => {
                write!(
                    f,
                    "reserved flag bits set in network policy spec: {flags:#04x}"
                )
            }
            Self::InvalidAction(b) => write!(f, "invalid action byte {b}"),
            Self::InvalidAddressFamily(b) => write!(f, "invalid CIDR address family byte {b}"),
            Self::InvalidProto(b) => write!(f, "invalid CIDR protocol byte {b}"),
            Self::TooManyCidrRules { count, max } => {
                write!(f, "CIDR rule count {count} exceeds maximum {max}")
            }
            Self::TooManyDomainRules { count, max } => {
                write!(f, "domain rule count {count} exceeds maximum {max}")
            }
            Self::InvalidPrefixLen { prefix_len, max } => {
                write!(f, "CIDR prefix length {prefix_len} exceeds maximum {max}")
            }
            Self::NonCanonicalCidr => {
                write!(f, "CIDR address has host bits set beyond prefix length")
            }
            Self::InvalidPortRange { lo, hi } => {
                write!(f, "invalid port range {lo}..={hi} (lo > hi)")
            }
            Self::PortsNotAllowedForIcmp => {
                write!(f, "non-ALL port range is not allowed with ICMP protocol")
            }
            Self::EmptyDomainPattern => write!(f, "domain pattern must not be empty"),
            Self::DomainPatternTooLong { len, max } => {
                write!(f, "domain pattern length {len} exceeds maximum {max}")
            }
            Self::NonAsciiDomainPattern => write!(f, "domain pattern must be ASCII"),
            Self::UppercaseDomainPattern => write!(f, "domain pattern must be lowercase"),
            Self::InvalidDomainPattern => write!(f, "invalid domain pattern"),
            Self::DomainRulesRequireDefaultDeny => {
                write!(f, "domain rules require a default action of deny")
            }
            Self::TrailingBytes(n) => {
                write!(f, "{n} trailing byte(s) after network policy spec")
            }
        }
    }
}

impl std::error::Error for NetPolicySpecError {}

/// Tenant-facing, bounded network egress policy specification (`NetPolicySpec` v1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetPolicySpec {
    pub default_action: RuleAction,
    pub allow_http_host_on_port_80: bool,
    pub cidr_rules: Vec<CidrRule>,
    pub domain_rules: Vec<(RuleAction, String)>,
}

impl Default for NetPolicySpec {
    fn default() -> Self {
        Self {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: true,
            cidr_rules: Vec::new(),
            domain_rules: Vec::new(),
        }
    }
}

impl NetPolicySpec {
    /// Validate and encode this specification into canonical `NetPolicySpec` v1 bytes.
    pub fn encode(&self) -> Result<Vec<u8>, NetPolicySpecError> {
        if self.cidr_rules.len() > MAX_NET_POLICY_CIDR_RULES {
            return Err(NetPolicySpecError::TooManyCidrRules {
                count: self.cidr_rules.len(),
                max: MAX_NET_POLICY_CIDR_RULES,
            });
        }
        if self.domain_rules.len() > MAX_NET_POLICY_DOMAIN_RULES {
            return Err(NetPolicySpecError::TooManyDomainRules {
                count: self.domain_rules.len(),
                max: MAX_NET_POLICY_DOMAIN_RULES,
            });
        }

        if self.default_action == RuleAction::Allow && !self.domain_rules.is_empty() {
            return Err(NetPolicySpecError::DomainRulesRequireDefaultDeny);
        }

        let mut out = Vec::with_capacity(HEADER_LEN);
        out.extend_from_slice(&NET_POLICY_SPEC_MAGIC);
        out.extend_from_slice(&NET_POLICY_SPEC_VERSION.to_le_bytes());
        out.push(encode_action(self.default_action));
        let flags = if self.allow_http_host_on_port_80 {
            FLAG_ALLOW_HTTP_HOST_ON_PORT_80
        } else {
            0
        };
        out.push(flags);
        out.extend_from_slice(&(self.cidr_rules.len() as u16).to_le_bytes());
        out.extend_from_slice(&(self.domain_rules.len() as u16).to_le_bytes());

        for rule in &self.cidr_rules {
            validate_cidr_rule(rule)?;
            match rule.cidr {
                IpCidr::V4 { addr, prefix_len } => {
                    out.push(4);
                    out.extend_from_slice(&addr.octets());
                    out.push(prefix_len);
                }
                IpCidr::V6 { addr, prefix_len } => {
                    out.push(6);
                    out.extend_from_slice(&addr.octets());
                    out.push(prefix_len);
                }
            }
            out.push(encode_proto(rule.proto));
            out.push(encode_action(rule.action));
            out.extend_from_slice(&rule.ports.lo.to_le_bytes());
            out.extend_from_slice(&rule.ports.hi.to_le_bytes());
        }

        for (action, pattern) in &self.domain_rules {
            let pat_bytes = pattern.as_bytes();
            validate_domain_pattern(pat_bytes)?;
            out.push(encode_action(*action));
            out.push(pat_bytes.len() as u8);
            out.extend_from_slice(pat_bytes);
        }

        if out.len() > MAX_NET_POLICY_SPEC_BYTES {
            return Err(NetPolicySpecError::TooLong {
                len: out.len(),
                max: MAX_NET_POLICY_SPEC_BYTES,
            });
        }

        Ok(out)
    }

    /// Strictly decode and validate `NetPolicySpec` v1 bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, NetPolicySpecError> {
        if bytes.len() > MAX_NET_POLICY_SPEC_BYTES {
            return Err(NetPolicySpecError::TooLong {
                len: bytes.len(),
                max: MAX_NET_POLICY_SPEC_BYTES,
            });
        }
        if bytes.len() < HEADER_LEN {
            return Err(NetPolicySpecError::TooShort);
        }
        if bytes[0..4] != NET_POLICY_SPEC_MAGIC {
            return Err(NetPolicySpecError::InvalidMagic);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != NET_POLICY_SPEC_VERSION {
            return Err(NetPolicySpecError::UnsupportedVersion(version));
        }

        let default_action = decode_action(bytes[6])?;
        let flags = bytes[7];
        if (flags & !FLAG_ALLOW_HTTP_HOST_ON_PORT_80) != 0 {
            return Err(NetPolicySpecError::ReservedFlagsSet(flags));
        }
        let allow_http_host_on_port_80 = (flags & FLAG_ALLOW_HTTP_HOST_ON_PORT_80) != 0;

        let cidr_count = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
        if cidr_count > MAX_NET_POLICY_CIDR_RULES {
            return Err(NetPolicySpecError::TooManyCidrRules {
                count: cidr_count,
                max: MAX_NET_POLICY_CIDR_RULES,
            });
        }
        let domain_count = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
        if domain_count > MAX_NET_POLICY_DOMAIN_RULES {
            return Err(NetPolicySpecError::TooManyDomainRules {
                count: domain_count,
                max: MAX_NET_POLICY_DOMAIN_RULES,
            });
        }
        if default_action == RuleAction::Allow && domain_count != 0 {
            return Err(NetPolicySpecError::DomainRulesRequireDefaultDeny);
        }

        let mut cur = HEADER_LEN;
        let mut cidr_rules = Vec::with_capacity(cidr_count);
        for _ in 0..cidr_count {
            let family = read_u8(bytes, &mut cur)?;
            let cidr = match family {
                4 => {
                    let b = read_slice(bytes, &mut cur, 4)?;
                    let prefix_len = read_u8(bytes, &mut cur)?;
                    IpCidr::v4(Ipv4Addr::new(b[0], b[1], b[2], b[3]), prefix_len)
                }
                6 => {
                    let b: [u8; 16] = read_slice(bytes, &mut cur, 16)?.try_into().unwrap();
                    let prefix_len = read_u8(bytes, &mut cur)?;
                    IpCidr::v6(Ipv6Addr::from(b), prefix_len)
                }
                other => return Err(NetPolicySpecError::InvalidAddressFamily(other)),
            };
            let proto = decode_proto(read_u8(bytes, &mut cur)?)?;
            let action = decode_action(read_u8(bytes, &mut cur)?)?;
            let lo = read_u16(bytes, &mut cur)?;
            let hi = read_u16(bytes, &mut cur)?;
            let rule = CidrRule {
                cidr,
                proto,
                action,
                ports: PortRange { lo, hi },
            };
            validate_cidr_rule(&rule)?;
            cidr_rules.push(rule);
        }

        let mut domain_rules = Vec::with_capacity(domain_count);
        for _ in 0..domain_count {
            let action = decode_action(read_u8(bytes, &mut cur)?)?;
            let len = read_u8(bytes, &mut cur)? as usize;
            if len == 0 {
                return Err(NetPolicySpecError::EmptyDomainPattern);
            }
            if len > MAX_NET_POLICY_DOMAIN_LEN {
                return Err(NetPolicySpecError::DomainPatternTooLong {
                    len,
                    max: MAX_NET_POLICY_DOMAIN_LEN,
                });
            }
            let pat_bytes = read_slice(bytes, &mut cur, len)?;
            validate_domain_pattern(pat_bytes)?;
            let pattern = std::str::from_utf8(pat_bytes)
                .map_err(|_| NetPolicySpecError::NonAsciiDomainPattern)?
                .to_owned();
            domain_rules.push((action, pattern));
        }

        if cur != bytes.len() {
            return Err(NetPolicySpecError::TrailingBytes(bytes.len() - cur));
        }

        Ok(Self {
            default_action,
            allow_http_host_on_port_80,
            cidr_rules,
            domain_rules,
        })
    }

    /// Compile this specification into a switch [`EgressPolicy`].
    ///
    /// Tenant specs can never disable `block_metadata_and_local`.
    pub fn compile(&self) -> EgressPolicy {
        let domain_rules = self
            .domain_rules
            .iter()
            .map(|(action, pattern)| match action {
                RuleAction::Allow => DomainRule::allow(pattern),
                RuleAction::Deny => DomainRule::deny(pattern),
            })
            .collect();
        EgressPolicy {
            default_action: self.default_action,
            cidr_rules: self.cidr_rules.clone(),
            domain_rules,
            allow_http_host_on_port_80: self.allow_http_host_on_port_80,
            block_metadata_and_local: true,
        }
    }
}

/// Decode `NetPolicySpec` v1 bytes and compile them into an [`EgressPolicy`].
pub fn decode_and_compile(bytes: &[u8]) -> Result<EgressPolicy, NetPolicySpecError> {
    NetPolicySpec::decode(bytes).map(|spec| spec.compile())
}

fn encode_action(action: RuleAction) -> u8 {
    match action {
        RuleAction::Allow => 0,
        RuleAction::Deny => 1,
    }
}

fn decode_action(b: u8) -> Result<RuleAction, NetPolicySpecError> {
    match b {
        0 => Ok(RuleAction::Allow),
        1 => Ok(RuleAction::Deny),
        other => Err(NetPolicySpecError::InvalidAction(other)),
    }
}

fn encode_proto(proto: CidrProto) -> u8 {
    match proto {
        CidrProto::Any => 0,
        CidrProto::Tcp => 1,
        CidrProto::Udp => 2,
        CidrProto::Icmp => 3,
    }
}

fn decode_proto(b: u8) -> Result<CidrProto, NetPolicySpecError> {
    match b {
        0 => Ok(CidrProto::Any),
        1 => Ok(CidrProto::Tcp),
        2 => Ok(CidrProto::Udp),
        3 => Ok(CidrProto::Icmp),
        other => Err(NetPolicySpecError::InvalidProto(other)),
    }
}

fn validate_cidr_rule(rule: &CidrRule) -> Result<(), NetPolicySpecError> {
    match rule.cidr {
        IpCidr::V4 { addr, prefix_len } => {
            if prefix_len > 32 {
                return Err(NetPolicySpecError::InvalidPrefixLen {
                    prefix_len,
                    max: 32,
                });
            }
            let host_bits = if prefix_len == 0 {
                u32::from(addr)
            } else if prefix_len == 32 {
                0
            } else {
                u32::from(addr) & !(!0u32 << (32 - prefix_len))
            };
            if host_bits != 0 {
                return Err(NetPolicySpecError::NonCanonicalCidr);
            }
        }
        IpCidr::V6 { addr, prefix_len } => {
            if prefix_len > 128 {
                return Err(NetPolicySpecError::InvalidPrefixLen {
                    prefix_len,
                    max: 128,
                });
            }
            let host_bits = if prefix_len == 0 {
                u128::from(addr)
            } else if prefix_len == 128 {
                0
            } else {
                u128::from(addr) & !(!0u128 << (128 - prefix_len))
            };
            if host_bits != 0 {
                return Err(NetPolicySpecError::NonCanonicalCidr);
            }
        }
    }

    if rule.ports.lo > rule.ports.hi {
        return Err(NetPolicySpecError::InvalidPortRange {
            lo: rule.ports.lo,
            hi: rule.ports.hi,
        });
    }
    if rule.proto == CidrProto::Icmp && !rule.ports.is_all() {
        return Err(NetPolicySpecError::PortsNotAllowedForIcmp);
    }
    Ok(())
}

fn validate_domain_pattern(bytes: &[u8]) -> Result<(), NetPolicySpecError> {
    if bytes.is_empty() {
        return Err(NetPolicySpecError::EmptyDomainPattern);
    }
    if bytes.len() > MAX_NET_POLICY_DOMAIN_LEN {
        return Err(NetPolicySpecError::DomainPatternTooLong {
            len: bytes.len(),
            max: MAX_NET_POLICY_DOMAIN_LEN,
        });
    }
    if !bytes.is_ascii() {
        return Err(NetPolicySpecError::NonAsciiDomainPattern);
    }
    if bytes.iter().any(u8::is_ascii_uppercase) {
        return Err(NetPolicySpecError::UppercaseDomainPattern);
    }

    let body = bytes.strip_prefix(b"*.").unwrap_or(bytes);
    if body.is_empty() {
        return Err(NetPolicySpecError::InvalidDomainPattern);
    }
    for label in body.split(|&b| b == b'.') {
        if label.is_empty() || label.len() > 63 {
            return Err(NetPolicySpecError::InvalidDomainPattern);
        }
        if label.starts_with(b"-") || label.ends_with(b"-") {
            return Err(NetPolicySpecError::InvalidDomainPattern);
        }
        if !label
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(NetPolicySpecError::InvalidDomainPattern);
        }
    }
    Ok(())
}

fn read_slice<'a>(
    buf: &'a [u8],
    cur: &mut usize,
    len: usize,
) -> Result<&'a [u8], NetPolicySpecError> {
    if buf.len().saturating_sub(*cur) < len {
        return Err(NetPolicySpecError::TooShort);
    }
    let slice = &buf[*cur..*cur + len];
    *cur += len;
    Ok(slice)
}

fn read_u8(buf: &[u8], cur: &mut usize) -> Result<u8, NetPolicySpecError> {
    Ok(read_slice(buf, cur, 1)?[0])
}

fn read_u16(buf: &[u8], cur: &mut usize) -> Result<u16, NetPolicySpecError> {
    let b = read_slice(buf, cur, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

#[cfg(test)]
#[path = "policy_spec_test.rs"]
mod tests;
