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
