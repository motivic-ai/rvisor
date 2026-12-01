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
    /// Tenant specs can never disable `block_metadata_and_local` or grant
    /// `allowed_peer_networks`.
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
            allowed_peer_networks: Vec::new(),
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
mod tests {
    use super::*;
    use crate::policy::DomainPattern;

    fn sample_spec() -> NetPolicySpec {
        NetPolicySpec {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: true,
            cidr_rules: vec![
                CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                    .with_proto(CidrProto::Tcp)
                    .with_ports(PortRange { lo: 443, hi: 443 }),
                CidrRule::deny(IpCidr::v4(Ipv4Addr::new(198, 51, 100, 7), 32))
                    .with_proto(CidrProto::Udp)
                    .with_ports(PortRange { lo: 53, hi: 53 }),
                CidrRule::allow(IpCidr::v6("2001:db8::".parse().unwrap(), 32))
                    .with_proto(CidrProto::Icmp),
                CidrRule::deny(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0))
                    .with_proto(CidrProto::Any)
                    .with_ports(PortRange { lo: 8000, hi: 8080 }),
            ],
            domain_rules: vec![
                (RuleAction::Allow, "api.example.com".to_owned()),
                (RuleAction::Deny, "*.bad-1.example.com".to_owned()),
            ],
        }
    }

    #[test]
    fn round_trip_canonical_bytes_and_wire_layout() {
        let spec = sample_spec();
        let bytes = spec.encode().unwrap();
        let decoded = NetPolicySpec::decode(&bytes).unwrap();
        assert_eq!(decoded, spec);
        assert_eq!(decoded.encode().unwrap(), bytes);

        // Verify exact header bytes: magic, LE version=1, default_action=1 (deny), flags=1,
        // cidr_count=4, domain_count=2.
        assert_eq!(&bytes[0..4], b"RVNP");
        assert_eq!(&bytes[4..6], &1u16.to_le_bytes());
        assert_eq!(bytes[6], 1);
        assert_eq!(bytes[7], 1);
        assert_eq!(&bytes[8..10], &4u16.to_le_bytes());
        assert_eq!(&bytes[10..12], &2u16.to_le_bytes());

        // First CIDR rule: v4 203.0.113.0/24 tcp allow 443..=443
        assert_eq!(bytes[12], 4);
        assert_eq!(&bytes[13..17], &[203, 0, 113, 0]);
        assert_eq!(bytes[17], 24);
        assert_eq!(bytes[18], 1); // tcp
        assert_eq!(bytes[19], 0); // allow
        assert_eq!(&bytes[20..22], &443u16.to_le_bytes());
        assert_eq!(&bytes[22..24], &443u16.to_le_bytes());

        // Also round-trip default_action=Allow and flags=0 with empty rules.
        let minimal = NetPolicySpec {
            default_action: RuleAction::Allow,
            allow_http_host_on_port_80: false,
            cidr_rules: Vec::new(),
            domain_rules: Vec::new(),
        };
        let min_bytes = minimal.encode().unwrap();
        assert_eq!(min_bytes, [b'R', b'V', b'N', b'P', 1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(NetPolicySpec::decode(&min_bytes).unwrap(), minimal);
    }

    #[test]
    fn reject_short_input_magic_version_flags_and_trailing_bytes() {
        let valid = sample_spec().encode().unwrap();

        assert_eq!(
            NetPolicySpec::decode(&[]),
            Err(NetPolicySpecError::TooShort)
        );
        assert_eq!(
            NetPolicySpec::decode(&valid[..11]),
            Err(NetPolicySpecError::TooShort)
        );
        assert_eq!(
            NetPolicySpec::decode(&valid[..valid.len() - 1]),
            Err(NetPolicySpecError::TooShort)
        );

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            NetPolicySpec::decode(&bad_magic),
            Err(NetPolicySpecError::InvalidMagic)
        );

        let mut bad_ver = valid.clone();
        bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            NetPolicySpec::decode(&bad_ver),
            Err(NetPolicySpecError::UnsupportedVersion(2))
        );
        bad_ver[4..6].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            NetPolicySpec::decode(&bad_ver),
            Err(NetPolicySpecError::UnsupportedVersion(0))
        );

        let mut bad_flags = valid.clone();
        bad_flags[7] = 0x02;
        assert_eq!(
            NetPolicySpec::decode(&bad_flags),
            Err(NetPolicySpecError::ReservedFlagsSet(0x02))
        );
        bad_flags[7] = 0x81;
        assert_eq!(
            NetPolicySpec::decode(&bad_flags),
            Err(NetPolicySpecError::ReservedFlagsSet(0x81))
        );

        let mut trailing = valid.clone();
        trailing.push(0);
        assert_eq!(
            NetPolicySpec::decode(&trailing),
            Err(NetPolicySpecError::TrailingBytes(1))
        );
    }

    #[test]
    fn reject_unknown_enum_bytes() {
        let base = NetPolicySpec {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: false,
            cidr_rules: vec![CidrRule::allow(IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8))],
            domain_rules: vec![(RuleAction::Deny, "example.com".to_owned())],
        }
        .encode()
        .unwrap();

        let mut bad_default = base.clone();
        bad_default[6] = 2;
        assert_eq!(
            NetPolicySpec::decode(&bad_default),
            Err(NetPolicySpecError::InvalidAction(2))
        );

        let mut bad_family = base.clone();
        bad_family[12] = 5;
        assert_eq!(
            NetPolicySpec::decode(&bad_family),
            Err(NetPolicySpecError::InvalidAddressFamily(5))
        );

        let mut bad_proto = base.clone();
        bad_proto[18] = 4;
        assert_eq!(
            NetPolicySpec::decode(&bad_proto),
            Err(NetPolicySpecError::InvalidProto(4))
        );

        let mut bad_cidr_action = base.clone();
        bad_cidr_action[19] = 9;
        assert_eq!(
            NetPolicySpec::decode(&bad_cidr_action),
            Err(NetPolicySpecError::InvalidAction(9))
        );

        // Domain rule starts at 12 + 12 = 24.
        let mut bad_dom_action = base.clone();
        bad_dom_action[24] = 3;
        assert_eq!(
            NetPolicySpec::decode(&bad_dom_action),
            Err(NetPolicySpecError::InvalidAction(3))
        );
    }

    #[test]
    fn reject_counts_and_total_length_over_bound() {
        let rule = CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24));
        let too_many_cidrs = NetPolicySpec {
            cidr_rules: vec![rule; MAX_NET_POLICY_CIDR_RULES + 1],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            too_many_cidrs.encode(),
            Err(NetPolicySpecError::TooManyCidrRules {
                count: MAX_NET_POLICY_CIDR_RULES + 1,
                max: MAX_NET_POLICY_CIDR_RULES,
            })
        );

        let mut wire_cidrs = NetPolicySpec::default().encode().unwrap();
        wire_cidrs[8..10].copy_from_slice(&((MAX_NET_POLICY_CIDR_RULES + 1) as u16).to_le_bytes());
        assert_eq!(
            NetPolicySpec::decode(&wire_cidrs),
            Err(NetPolicySpecError::TooManyCidrRules {
                count: MAX_NET_POLICY_CIDR_RULES + 1,
                max: MAX_NET_POLICY_CIDR_RULES,
            })
        );

        let too_many_domains = NetPolicySpec {
            domain_rules: vec![
                (RuleAction::Allow, "a.example.com".to_owned());
                MAX_NET_POLICY_DOMAIN_RULES + 1
            ],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            too_many_domains.encode(),
            Err(NetPolicySpecError::TooManyDomainRules {
                count: MAX_NET_POLICY_DOMAIN_RULES + 1,
                max: MAX_NET_POLICY_DOMAIN_RULES,
            })
        );

        let mut wire_domains = NetPolicySpec::default().encode().unwrap();
        wire_domains[10..12]
            .copy_from_slice(&((MAX_NET_POLICY_DOMAIN_RULES + 1) as u16).to_le_bytes());
        assert_eq!(
            NetPolicySpec::decode(&wire_domains),
            Err(NetPolicySpecError::TooManyDomainRules {
                count: MAX_NET_POLICY_DOMAIN_RULES + 1,
                max: MAX_NET_POLICY_DOMAIN_RULES,
            })
        );

        // Total length over MAX_NET_POLICY_SPEC_BYTES (8192) despite valid rule counts:
        // 40 rules * (2 + 220) = 8800 bytes + 12 header = 8812 bytes.
        let long_dom = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(28));
        assert_eq!(long_dom.len(), 220);
        let over_size = NetPolicySpec {
            domain_rules: vec![(RuleAction::Allow, long_dom); 40],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            over_size.encode(),
            Err(NetPolicySpecError::TooLong {
                len: 12 + 40 * 222,
                max: MAX_NET_POLICY_SPEC_BYTES,
            })
        );

        let raw_over = vec![0u8; MAX_NET_POLICY_SPEC_BYTES + 1];
        assert_eq!(
            NetPolicySpec::decode(&raw_over),
            Err(NetPolicySpecError::TooLong {
                len: MAX_NET_POLICY_SPEC_BYTES + 1,
                max: MAX_NET_POLICY_SPEC_BYTES,
            })
        );

        // Exactly MAX_NET_POLICY_SPEC_BYTES is accepted!
        // Header (12) + 32 domain rules of 253 bytes (32 * 255 = 8160) + 1 domain rule of 18 bytes (20) = 8192.
        let max_dom = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "a".repeat(61));
        assert_eq!(max_dom.len(), MAX_NET_POLICY_DOMAIN_LEN);
        let mut exact_rules = vec![(RuleAction::Allow, max_dom); 32];
        exact_rules.push((RuleAction::Allow, "b".repeat(18)));
        let exact = NetPolicySpec {
            domain_rules: exact_rules,
            ..NetPolicySpec::default()
        };
        let encoded = exact.encode().unwrap();
        assert_eq!(encoded.len(), MAX_NET_POLICY_SPEC_BYTES);
        assert_eq!(NetPolicySpec::decode(&encoded).unwrap(), exact);
    }

    #[test]
    fn reject_invalid_cidr_prefix_non_canonical_and_ports() {
        // IPv4 prefix > 32
        let bad_v4_prefix = NetPolicySpec {
            cidr_rules: vec![CidrRule::allow(IpCidr::v4(Ipv4Addr::UNSPECIFIED, 33))],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            bad_v4_prefix.encode(),
            Err(NetPolicySpecError::InvalidPrefixLen {
                prefix_len: 33,
                max: 32,
            })
        );

        // IPv6 prefix > 128
        let bad_v6_prefix = NetPolicySpec {
            cidr_rules: vec![CidrRule::allow(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 129))],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            bad_v6_prefix.encode(),
            Err(NetPolicySpecError::InvalidPrefixLen {
                prefix_len: 129,
                max: 128,
            })
        );

        // Non-canonical IPv4 and IPv6 CIDRs (both /0 and mid-prefix)
        for cidr in [
            IpCidr::v4(Ipv4Addr::new(0, 0, 0, 1), 0),
            IpCidr::v4(Ipv4Addr::new(203, 0, 113, 1), 24),
            IpCidr::v6("::1".parse().unwrap(), 0),
            IpCidr::v6("2001:db8::1".parse().unwrap(), 64),
        ] {
            let spec = NetPolicySpec {
                cidr_rules: vec![CidrRule::allow(cidr)],
                ..NetPolicySpec::default()
            };
            assert_eq!(spec.encode(), Err(NetPolicySpecError::NonCanonicalCidr));
        }

        // Decode checks the exact same CIDR rejections on raw wire bytes.
        let base_v4 = NetPolicySpec {
            cidr_rules: vec![CidrRule::allow(IpCidr::v4(
                Ipv4Addr::new(203, 0, 113, 0),
                24,
            ))],
            ..NetPolicySpec::default()
        }
        .encode()
        .unwrap();

        let mut wire_bad_prefix = base_v4.clone();
        wire_bad_prefix[17] = 33;
        assert_eq!(
            NetPolicySpec::decode(&wire_bad_prefix),
            Err(NetPolicySpecError::InvalidPrefixLen {
                prefix_len: 33,
                max: 32,
            })
        );

        let mut wire_non_canon = base_v4.clone();
        wire_non_canon[16] = 1; // 203.0.113.1/24
        assert_eq!(
            NetPolicySpec::decode(&wire_non_canon),
            Err(NetPolicySpecError::NonCanonicalCidr)
        );

        // port_lo > port_hi
        let bad_ports = NetPolicySpec {
            cidr_rules: vec![
                CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                    .with_proto(CidrProto::Tcp)
                    .with_ports(PortRange { lo: 444, hi: 443 }),
            ],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            bad_ports.encode(),
            Err(NetPolicySpecError::InvalidPortRange { lo: 444, hi: 443 })
        );
        let mut wire_bad_ports = base_v4.clone();
        wire_bad_ports[20..22].copy_from_slice(&444u16.to_le_bytes());
        wire_bad_ports[22..24].copy_from_slice(&443u16.to_le_bytes());
        assert_eq!(
            NetPolicySpec::decode(&wire_bad_ports),
            Err(NetPolicySpecError::InvalidPortRange { lo: 444, hi: 443 })
        );

        // Non-ALL ports with ICMP
        let bad_icmp = NetPolicySpec {
            cidr_rules: vec![
                CidrRule::allow(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 0), 24))
                    .with_proto(CidrProto::Icmp)
                    .with_ports(PortRange { lo: 80, hi: 80 }),
            ],
            ..NetPolicySpec::default()
        };
        assert_eq!(
            bad_icmp.encode(),
            Err(NetPolicySpecError::PortsNotAllowedForIcmp)
        );
        let mut wire_bad_icmp = base_v4;
        wire_bad_icmp[18] = 3; // icmp
        wire_bad_icmp[20..22].copy_from_slice(&80u16.to_le_bytes());
        wire_bad_icmp[22..24].copy_from_slice(&80u16.to_le_bytes());
        assert_eq!(
            NetPolicySpec::decode(&wire_bad_icmp),
            Err(NetPolicySpecError::PortsNotAllowedForIcmp)
        );
    }

    #[test]
    fn reject_invalid_domain_patterns_on_encode_and_decode() {
        let check_both = |pattern: &str, expected: NetPolicySpecError| {
            let spec = NetPolicySpec {
                domain_rules: vec![(RuleAction::Allow, pattern.to_owned())],
                ..NetPolicySpec::default()
            };
            assert_eq!(spec.encode(), Err(expected), "encode `{pattern}`");

            let raw = pattern.as_bytes();
            if let Ok(len_u8) = u8::try_from(raw.len()) {
                let mut wire = NetPolicySpec::default().encode().unwrap();
                wire[10..12].copy_from_slice(&1u16.to_le_bytes());
                wire.push(0); // Allow
                wire.push(len_u8);
                wire.extend_from_slice(raw);
                assert_eq!(
                    NetPolicySpec::decode(&wire),
                    Err(expected),
                    "decode `{pattern}`"
                );
            }
        };

        check_both("", NetPolicySpecError::EmptyDomainPattern);
        check_both(
            &"a".repeat(254),
            NetPolicySpecError::DomainPatternTooLong {
                len: 254,
                max: MAX_NET_POLICY_DOMAIN_LEN,
            },
        );
        check_both("éxample.com", NetPolicySpecError::NonAsciiDomainPattern);
        check_both(
            "Api.example.com",
            NetPolicySpecError::UppercaseDomainPattern,
        );
        check_both("*.Example.com", NetPolicySpecError::UppercaseDomainPattern);

        let label_64 = "a".repeat(64);
        let label_64_sub = format!("{label_64}.example.com");
        for invalid in [
            ".example.com",
            "example.com.",
            "api..example.com",
            "*.",
            "*..example.com",
            "*",
            "*.*.example.com",
            "a.*.example.com",
            "foo*.example.com",
            "a_b.example.com",
            "a/b.example.com",
            "a b.example.com",
            "example.com:443",
            "-example.com",
            "example-.com",
            "api.-bad.example.com",
            "api.bad-.example.com",
            "*.-example.com",
            "*.example-.com",
            "-.example.com",
            label_64.as_str(),
            label_64_sub.as_str(),
        ] {
            check_both(invalid, NetPolicySpecError::InvalidDomainPattern);
        }
    }

    #[test]
    fn reject_domain_rules_with_default_allow() {
        // The engine denies every destination no domain rule allows, so a default of
        // allow next to domain rules would be silently ignored.
        let mut spec = NetPolicySpec {
            default_action: RuleAction::Deny,
            domain_rules: vec![(RuleAction::Deny, "tracker.example.com".to_owned())],
            ..NetPolicySpec::default()
        };
        let mut bytes = spec.encode().unwrap();
        spec.default_action = RuleAction::Allow;
        assert_eq!(
            spec.encode(),
            Err(NetPolicySpecError::DomainRulesRequireDefaultDeny)
        );
        bytes[6] = 0;
        assert_eq!(
            NetPolicySpec::decode(&bytes),
            Err(NetPolicySpecError::DomainRulesRequireDefaultDeny)
        );
    }

    #[test]
    fn compile_enforces_metadata_guard_and_empty_peer_networks() {
        let spec = NetPolicySpec {
            default_action: RuleAction::Deny,
            allow_http_host_on_port_80: false,
            cidr_rules: vec![
                CidrRule::allow(IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0)),
                CidrRule::deny(IpCidr::v4(Ipv4Addr::new(203, 0, 113, 7), 32))
                    .with_proto(CidrProto::Tcp)
                    .with_ports(PortRange { lo: 443, hi: 443 }),
            ],
            domain_rules: vec![
                (RuleAction::Allow, "api.example.com".to_owned()),
                (RuleAction::Deny, "*.corp.internal".to_owned()),
            ],
        };

        let bytes = spec.encode().unwrap();
        let compiled = decode_and_compile(&bytes).unwrap();
        assert_eq!(compiled, spec.compile());
        assert_eq!(compiled.default_action, RuleAction::Deny);
        assert!(!compiled.allow_http_host_on_port_80);
        assert!(compiled.block_metadata_and_local);
        assert!(compiled.allowed_peer_networks.is_empty());
        assert_eq!(compiled.cidr_rules, spec.cidr_rules);
        assert_eq!(
            compiled.domain_rules,
            vec![
                DomainRule {
                    pattern: DomainPattern::Exact("api.example.com".to_owned()),
                    action: RuleAction::Allow,
                },
                DomainRule {
                    pattern: DomainPattern::Wildcard("corp.internal".to_owned()),
                    action: RuleAction::Deny,
                },
            ]
        );
    }
}
