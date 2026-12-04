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
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse().unwrap())
    }

    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse().unwrap())
    }

    #[test]
    fn refuses_every_non_public_range() {
        for ip in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "10.255.255.255",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "127.8.8.8",
            "169.254.169.254",
            "169.254.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "192.0.0.8",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.2.1",
            "198.51.100.10",
            "203.0.113.10",
            "192.88.99.1",
            "168.63.129.16",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(refused_range(v4(ip)).is_some(), "{ip}");
            assert!(Admission::default().resolve(v4(ip)).is_err(), "{ip}");
        }
        for ip in [
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::7f00:1",
            "64:ff9b::7f00:1",
            "64:ff9b:1::a00:1",
            "2002:7f00:1::1",
            "2001:0:7f00:1::1",
            "::ffff:169.254.169.254",
            "::ffff:0:a00:1",
            "100::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "febf::1",
            "ff02::1",
        ] {
            assert!(refused_range(v6(ip)).is_some(), "{ip}");
        }
    }

    #[test]
    fn range_edges_stay_public() {
        for ip in [
            "1.1.1.1",
            "9.255.255.255",
            "11.0.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "126.255.255.255",
            "128.0.0.1",
            "169.253.255.255",
            "169.255.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.167.255.255",
            "192.169.0.0",
            "192.0.1.0",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
        ] {
            assert_eq!(refused_range(v4(ip)), None, "{ip}");
        }
        for ip in ["2001:4860:4860::8888", "2606:4700:4700::1111", "fec0::1"] {
            assert_eq!(refused_range(v6(ip)), None, "{ip}");
        }
    }

    #[test]
    fn the_hosts_own_outward_address_is_refused() {
        let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
        if probe.connect("192.0.2.1:9").is_err() {
            return;
        }
        let own = probe.local_addr().unwrap().ip();
        assert!(is_host_address(own), "{own}");
        assert!(Admission::default().resolve(own).is_err(), "{own}");
    }

    #[test]
    fn loopback_is_a_host_address_and_a_public_address_is_not() {
        assert!(is_host_address(v4("127.0.0.1")));
        assert!(!is_host_address(v4("192.0.2.1")));
        assert_eq!(
            Admission::default().resolve(v4("1.1.1.1")),
            Ok(v4("1.1.1.1"))
        );
    }

    #[test]
    fn an_allow_range_does_not_admit_loopback_or_the_hosts_addresses() {
        let wide = Admission {
            allow: vec![IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0)],
            ..Admission::default()
        };
        for ip in ["127.0.0.1", "0.0.0.0", "0.1.2.3"] {
            assert!(
                matches!(wide.resolve(v4(ip)), Err(Refusal::Range(_))),
                "{ip}"
            );
        }
        assert_eq!(wide.resolve(v4("10.9.9.9")), Ok(v4("10.9.9.9")));
        let probe = UdpSocket::bind("0.0.0.0:0").unwrap();
        if probe.connect("192.0.2.1:9").is_ok() {
            let own = probe.local_addr().unwrap().ip();
            assert!(wide.resolve(own).is_err(), "{own}");
        }
        let exact = Admission {
            allow: vec![IpCidr::v4(Ipv4Addr::LOCALHOST, 32)],
            ..Admission::default()
        };
        assert_eq!(exact.resolve(v4("127.0.0.1")), Ok(v4("127.0.0.1")));
        assert!(exact.resolve(v4("127.0.0.2")).is_err());
    }

    #[test]
    fn the_host_address_check_fails_closed() {
        use std::io::{Error, ErrorKind};
        assert!(bound_means_host(Ok(())));
        assert!(!bound_means_host(Err(Error::from(
            ErrorKind::AddrNotAvailable
        ))));
        for errno in [24, 23, 105] {
            // EMFILE, ENFILE, ENOBUFS: no answer is not "not the host's".
            assert!(
                bound_means_host(Err(Error::from_raw_os_error(errno))),
                "{errno}"
            );
        }
    }

    #[test]
    fn the_deny_list_comes_first() {
        let rules = Admission {
            allow: vec![IpCidr::v4(Ipv4Addr::new(10, 0, 0, 0), 8)],
            deny: vec![
                IpCidr::v4(Ipv4Addr::new(10, 1, 2, 3), 32),
                IpCidr::v4(Ipv4Addr::new(1, 1, 1, 1), 32),
            ],
            redirects: vec![(v4("1.1.1.1"), v4("127.0.0.1"))],
        };
        assert_eq!(rules.resolve(v4("10.1.2.3")), Err(Refusal::Denied));
        assert_eq!(rules.resolve(v4("1.1.1.1")), Err(Refusal::Denied));
        assert_eq!(rules.resolve(v4("10.1.2.4")), Ok(v4("10.1.2.4")));
    }

    #[test]
    fn allow_and_redirect_are_explicit_and_exact() {
        let rules = Admission {
            allow: vec![IpCidr::v4(Ipv4Addr::new(10, 1, 0, 0), 16)],
            deny: Vec::new(),
            redirects: vec![(v4("198.51.100.10"), v4("127.0.0.1"))],
        };
        assert_eq!(rules.resolve(v4("10.1.2.3")), Ok(v4("10.1.2.3")));
        assert!(matches!(
            rules.resolve(v4("10.2.0.1")),
            Err(Refusal::Range(_))
        ));
        assert_eq!(rules.resolve(v4("198.51.100.10")), Ok(v4("127.0.0.1")));
        assert!(matches!(
            rules.resolve(v4("198.51.100.11")),
            Err(Refusal::Range(_))
        ));
        assert!(matches!(
            rules.resolve(v4("127.0.0.1")),
            Err(Refusal::Range(_))
        ));
    }
}
