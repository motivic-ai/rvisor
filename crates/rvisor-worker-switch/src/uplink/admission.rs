//! Which destinations the host-socket uplink connects to on a sandbox's behalf.
//!
//! The uplink makes connections from the host for untrusted code, so by default it refuses
//! everything that is not a public unicast address, and the host's own addresses whatever range
//! they are in. The switch's egress policy has already run; this check does not depend on it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

use super::HostUplinkConfig;
use crate::policy::IpCidr;

/// Why a destination was refused.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// The address is in a range that is never public unicast.
    Range(&'static str),
    /// The address is assigned to this host.
    HostAddress,
    /// The address is on the configured deny list.
    Denied,
}

/// Destination rules of one uplink.
#[derive(Clone, Debug, Default)]
pub struct Admission {
    pub allow: Vec<IpCidr>,
    pub deny: Vec<IpCidr>,
    pub redirects: Vec<(IpAddr, IpAddr)>,
}

impl Admission {
    /// The address to connect to for a flow dialled to `dialled`, or why it is refused.
    /// The deny list comes first. A redirect is the operator's word and skips the other checks.
    /// An allow entry skips the range check; loopback and the host's own addresses are still
    /// refused unless the entry names exactly that address.
    pub fn resolve(&self, dialled: IpAddr) -> Result<IpAddr, Refusal> {
        if self.deny.iter().any(|cidr| cidr.contains(dialled)) {
            return Err(Refusal::Denied);
        }
        if let Some(&(_, to)) = self.redirects.iter().find(|(from, _)| *from == dialled) {
            return Ok(to);
        }
        let host_len = if dialled.is_ipv4() { 32 } else { 128 };
        if self
            .allow
            .iter()
            .any(|cidr| cidr.contains(dialled) && cidr.prefix_len() == host_len)
        {
            return Ok(dialled);
        }
        let allowed = self.allow.iter().any(|cidr| cidr.contains(dialled));
        if let Some(range) = refused_range(dialled)
            && (!allowed || reaches_this_host(dialled))
        {
            return Err(Refusal::Range(range));
        }
        if is_host_address(dialled) {
            return Err(Refusal::HostAddress);
        }
        Ok(dialled)
    }
}

/// The non-public range `ip` falls in, if any.
pub fn refused_range(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => refused_range_v4(v4),
        IpAddr::V6(v6) => refused_range_v6(v6),
    }
}

fn refused_range_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let o = ip.octets();
    Some(match o {
        [0, ..] => "unspecified (0.0.0.0/8)",
        [10, ..] => "private (10.0.0.0/8)",
        [100, b, ..] if b & 0xc0 == 64 => "carrier-grade NAT (100.64.0.0/10)",
        [127, ..] => "loopback (127.0.0.0/8)",
        [169, 254, ..] => "link-local (169.254.0.0/16)",
        [172, b, ..] if b & 0xf0 == 16 => "private (172.16.0.0/12)",
        [192, 168, ..] => "private (192.168.0.0/16)",
        [192, 0, 0, _] => "protocol assignments (192.0.0.0/24)",
        [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _] => "documentation (TEST-NET)",
        [192, 88, 99, _] => "6to4 relay anycast (192.88.99.0/24)",
        [168, 63, 129, 16] => "cloud platform service (168.63.129.16)",
        [198, b, ..] if b & 0xfe == 18 => "benchmarking (198.18.0.0/15)",
        [a, ..] if a & 0xf0 == 224 => "multicast (224.0.0.0/4)",
        [a, ..] if a >= 240 => "reserved or broadcast (240.0.0.0/4)",
        _ => return None,
    })
}

fn refused_range_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let s = ip.segments();
    if ip.is_unspecified() {
        Some("unspecified (::)")
    } else if ip.is_loopback() {
        Some("loopback (::1)")
    } else if s[..4] == [0; 4] {
        Some("IPv4-mapped, -compatible or -translated (::/64)")
    } else if s[..4] == [0x100, 0, 0, 0] {
        Some("discard (100::/64)")
    } else if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        Some("NAT64 (64:ff9b::/96)")
    } else if s[..3] == [0x64, 0xff9b, 1] {
        Some("local NAT64 (64:ff9b:1::/48)")
    } else if s[0] == 0x2002 {
        Some("6to4 (2002::/16)")
    } else if s[..2] == [0x2001, 0] {
        Some("Teredo (2001::/32)")
    } else if s[0] & 0xfe00 == 0xfc00 {
        Some("unique local (fc00::/7)")
    } else if s[0] & 0xffc0 == 0xfe80 {
        Some("link-local (fe80::/10)")
    } else if s[0] & 0xff00 == 0xff00 {
        Some("multicast (ff00::/8)")
    } else {
        None
    }
}

/// Loopback and unspecified: a connect to either reaches this host whatever its interfaces.
fn reaches_this_host(ip: IpAddr) -> bool {
    let v4 = |a: Ipv4Addr| a.is_loopback() || a.octets()[0] == 0;
    match ip {
        IpAddr::V4(a) => v4(a),
        IpAddr::V6(a) => {
            a.is_loopback() || a.is_unspecified() || a.to_ipv4_mapped().is_some_and(v4)
        }
    }
}

/// Whether `ip` is assigned to this host: only a local address can be bound. On a host with
/// `ip_nonlocal_bind` set every address binds, so every destination is refused. Fails closed:
/// any error but "address not available" (out of descriptors, buffers) counts as the host's.
fn is_host_address(ip: IpAddr) -> bool {
    bound_means_host(UdpSocket::bind((ip, 0)).map(drop))
}

fn bound_means_host(bind: std::io::Result<()>) -> bool {
    match bind {
        Ok(()) => true,
        Err(e) => e.kind() != std::io::ErrorKind::AddrNotAvailable,
    }
}

/// Flows held when one more is asked for.
#[derive(Copy, Clone, Debug)]
pub(super) struct Holdings {
    pub(super) total: usize,
    /// By the asking sandbox's tenant, over all its sandboxes here.
    pub(super) tenant: usize,
    /// Tenants with a sandbox here.
    pub(super) tenants: usize,
    pub(super) sandbox: usize,
    /// The sandbox's UDP sockets, when the new flow is UDP.
    pub(super) sandbox_udp: Option<usize>,
}

/// The flow budget: the total, a cap per sandbox (and on its UDP sockets) inside a cap per
/// tenant of at most half the total, past three quarters of the total a fair share (a tenant
/// holding a quarter of an even split among the tenants present gets no more), and past seven
/// eighths a small-tenant reserve: only tenants holding strictly fewer than `(max_flows / 64).max(1)`
/// flows (capped by `per_tenant`) may open flows in the final eighth, so heavy cooperating tenants
/// cannot starve a newcomer.
pub(super) fn admits(config: &HostUplinkConfig, h: Holdings) -> bool {
    let max = config.max_flows;
    let per_tenant = config.max_flows_per_tenant.min(max / 2).max(1);
    let share = (max / (4 * h.tenants.max(1))).max(1);
    let small_cap = (max / 64).max(1).min(per_tenant);
    h.total < max
        && h.sandbox < config.max_flows_per_sandbox
        && h.sandbox_udp.is_none_or(|n| n < config.max_udp_per_sandbox)
        && h.tenant < per_tenant
        && !(h.total >= max - max / 4 && h.tenant >= share)
        && !(h.total >= max - max / 8 && h.tenant >= small_cap)
}

#[cfg(test)]
#[path = "admission_test.rs"]
mod tests;
