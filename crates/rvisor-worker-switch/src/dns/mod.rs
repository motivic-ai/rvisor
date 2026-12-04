//! Switch DNS proxy (UDP/53 & TCP/53) supporting:
//! - Deterministic `<shard>-<seq>.rvisor.internal` and tenant-scoped `<alias>.rvisor.internal`
//!   resolution to `AAAA` records (with cross-tenant isolation),
//! - External domain resolution via pluggable [`UpstreamResolver`],
//! - Advertising small EDNS0 UDP payload size (`1232` bytes),
//! - Stripping Encrypted ClientHello (`SvcParamKey == 5`) from `HTTPS` (type 65) and
//!   `SVCB` (type 64) records,
//! - Learning `(dst_ip, domain, expiry)` allowances into the sandbox's [`SandboxPolicyEngine`].

mod proxy;
mod tcp;
mod upstream;
mod wire;

#[cfg(test)]
mod tests;

pub use proxy::{DnsProxy, DnsProxyOutcome};
pub use tcp::{TcpDnsOutcome, TcpDnsTable, build_udp_dns_reply};
pub use upstream::{
    AliasDirectory, InMemoryAliasDirectory, MockUpstreamResolver, SystemUpstreamResolver,
    UdpUpstreamResolver, UpstreamResolver, parse_resolv_conf,
};
pub use wire::{
    DnsMessage, DnsQuestion, DnsRecord, build_dns_query, build_svcb_rdata, encode_dns_name,
    strip_ech_from_svcb_rdata, svcb_rdata_has_ech,
};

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
