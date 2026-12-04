use std::net::SocketAddr;
use std::path::PathBuf;

use crate::net::{EgressUplinkMode, NetConfig};

use super::super::*;

fn parse(extra: &[&str]) -> Result<Option<NetConfig>, String> {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];
    parse_args("rvisor-worker", base.iter().chain(extra)).map(|a| match a {
        CliAction::RunWorker(cfg) => cfg.net,
        other => panic!("{other:?}"),
    })
}

#[test]
fn net_edge_parses_one_or_more_addresses_in_order() {
    let first = "[::1]:45002";
    let second = "127.0.0.1:45001";
    assert_eq!(
        parse(&["--net", "--net-edge", first])
            .unwrap()
            .unwrap()
            .edge_addrs,
        [first.parse::<SocketAddr>().unwrap()]
    );
    assert_eq!(
        parse(&["--net-edge=[::1]:45002", "--net", "--net-edge", second])
            .unwrap()
            .unwrap()
            .edge_addrs,
        [
            first.parse::<SocketAddr>().unwrap(),
            second.parse().unwrap()
        ]
    );
}

#[test]
fn net_edge_rejects_invalid_missing_and_duplicate_addresses() {
    for bad in [
        "",
        "invalid",
        "127.0.0.1",
        "::1:45000",
        "localhost:45000",
        "127.0.0.1:65536",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "127.0.0.1:0",
        "[::1]:0",
    ] {
        let err = parse(&["--net", "--net-edge", bad]).unwrap_err();
        assert!(
            err.contains("--net-edge") && err.contains(&format!("`{bad}`")),
            "{err}"
        );
    }
    let err = parse(&["--net", "--net-edge"]).unwrap_err();
    assert!(err.contains("--net-edge"), "{err}");
    let duplicate = "[0:0:0:0:0:0:0:1]:45000";
    let err = parse(&["--net", "--net-edge=[::1]:45000", "--net-edge", duplicate]).unwrap_err();
    assert!(
        err.contains("--net-edge") && err.contains(duplicate),
        "{err}"
    );
}

#[test]
fn net_edge_rejects_multicast_and_broadcast() {
    for raw in [
        "239.255.73.19:45000",
        "[ff02::1]:45000",
        "[::ffff:239.255.73.19]:45000",
        "255.255.255.255:45000",
        "[::ffff:255.255.255.255]:45000",
    ] {
        let err = parse(&["--net", "--net-edge", raw]).unwrap_err();
        assert_eq!(
            err,
            format!("invalid --net-edge value `{raw}` (need the unicast address of one edge)")
        );
    }
}

#[test]
fn net_edge_rejects_zones_outside_link_local() {
    for raw in ["[::1%7]:45000", "[::ffff:127.0.0.1%7]:45000"] {
        let err = parse(&["--net", "--net-edge", raw]).unwrap_err();
        assert_eq!(
            err,
            format!(
                "invalid --net-edge value `{raw}` (a zone is only valid on a link-local address)"
            )
        );
    }
}

#[test]
fn net_edge_requires_and_preserves_link_local_zone() {
    let raw = "[fe80::2]:45000";
    let err = parse(&["--net", "--net-edge", raw]).unwrap_err();
    assert_eq!(
        err,
        format!(
            "invalid --net-edge value `{raw}` (a link-local address needs its numeric zone, [fe80::x%N]:port)"
        )
    );
    let scoped = "[fe80::2%7]:45000";
    let cfg = parse(&["--net", "--net-edge", scoped]).unwrap().unwrap();
    assert_eq!(cfg.edge_addrs, [scoped.parse::<SocketAddr>().unwrap()]);
}

#[test]
fn net_edge_preserves_a_mapped_address() {
    let mapped = "[::ffff:10.0.0.1]:45000";
    assert_eq!(
        parse(&["--net", "--net-edge", mapped])
            .unwrap()
            .unwrap()
            .edge_addrs,
        [mapped.parse::<SocketAddr>().unwrap()]
    );
}

#[test]
fn net_edge_accepts_the_tunnel_port_on_another_host() {
    assert!(
        parse(&[
            "--net",
            "--net-edge=10.0.0.1:45000",
            "--net-tunnel-bind=10.0.0.2:45000",
        ])
        .is_ok()
    );
}

#[test]
fn net_edge_requires_net() {
    let err = parse(&["--net-edge=127.0.0.1:45000"]).unwrap_err();
    assert!(
        err.contains("--net-edge") && err.contains("need --net"),
        "{err}"
    );
}

#[test]
fn net_api_flags_parse_and_validate() {
    // Valid `--net --net-api` without key file (space and `=` forms, IPv4 and IPv6).
    assert_eq!(
        parse(&["--net", "--net-api", "127.0.0.1:8080"]),
        Ok(Some(NetConfig {
            api_addr: Some("127.0.0.1:8080".parse().unwrap()),
            ..NetConfig::default()
        }))
    );
    assert_eq!(
        parse(&["--net", "--net-api=[::1]:8081"]),
        Ok(Some(NetConfig {
            api_addr: Some("[::1]:8081".parse().unwrap()),
            ..NetConfig::default()
        }))
    );
    assert_eq!(
        parse(&["--net", "--net-api", "[fe80::2%7]:8080"]),
        Ok(Some(NetConfig {
            api_addr: Some("[fe80::2%7]:8080".parse().unwrap()),
            ..NetConfig::default()
        }))
    );

    // Valid `--net --net-api` with `--net-api-key-file` (both space and `=` forms).
    assert_eq!(
        parse(&[
            "--net",
            "--net-api=127.0.0.1:8080",
            "--net-api-key-file",
            "/run/rvisor/api.key",
        ]),
        Ok(Some(NetConfig {
            api_addr: Some("127.0.0.1:8080".parse().unwrap()),
            api_key_file: Some(PathBuf::from("/run/rvisor/api.key")),
            ..NetConfig::default()
        }))
    );
    assert_eq!(
        parse(&[
            "--net-api-key-file=/run/rvisor/api.key",
            "--net",
            "--net-api",
            "10.0.0.5:8080",
        ]),
        Ok(Some(NetConfig {
            api_addr: Some("10.0.0.5:8080".parse().unwrap()),
            api_key_file: Some(PathBuf::from("/run/rvisor/api.key")),
            ..NetConfig::default()
        }))
    );

    // Missing `--net`.
    let err = parse(&["--net-api=127.0.0.1:8080"]).unwrap_err();
    assert!(
        err.contains("--net-api") && err.contains("need --net"),
        "{err}"
    );
    let err = parse(&["--net-api-key-file=/run/rvisor/api.key"]).unwrap_err();
    assert!(
        err.contains("--net-api-key-file") && err.contains("need --net"),
        "{err}"
    );

    // `--net-api-key-file` without `--net-api`.
    let err = parse(&["--net", "--net-api-key-file", "/run/rvisor/api.key"]).unwrap_err();
    assert_eq!(err, "--net-api-key-file needs --net-api");

    // Empty or missing `--net-api-key-file`.
    for args in [
        vec!["--net", "--net-api=127.0.0.1:8080", "--net-api-key-file"],
        vec!["--net", "--net-api=127.0.0.1:8080", "--net-api-key-file="],
        vec![
            "--net",
            "--net-api=127.0.0.1:8080",
            "--net-api-key-file",
            "",
        ],
    ] {
        let err = parse(&args).unwrap_err();
        assert!(err.contains("--net-api-key-file"), "{args:?}: {err}");
    }

    // Malformed, port-0, unspecified, multicast, broadcast, and invalid-zone `--net-api`.
    let err = parse(&["--net", "--net-api"]).unwrap_err();
    assert!(err.contains("--net-api"), "{err}");
    for bad in [
        "",
        "invalid",
        "127.0.0.1",
        "::1:8080",
        "localhost:8080",
        "127.0.0.1:65536",
        "127.0.0.1:0",
        "[::1]:0",
        "0.0.0.0:8080",
        "[::]:8080",
        "[::ffff:0.0.0.0]:8080",
        "239.255.73.19:8080",
        "[ff02::1]:8080",
        "[::ffff:239.255.73.19]:8080",
        "255.255.255.255:8080",
        "[::ffff:255.255.255.255]:8080",
        "[fe80::2]:8080",
        "[::1%7]:8080",
        "[::ffff:127.0.0.1%7]:8080",
    ] {
        let err = parse(&["--net", "--net-api", bad]).unwrap_err();
        assert!(
            err.contains("--net-api") && err.contains(&format!("`{bad}`")),
            "{bad}: {err}"
        );
    }
}

#[test]
fn parse_worker_net_flags() {
    assert_eq!(parse(&[]), Ok(None));
    assert_eq!(parse(&["--net"]), Ok(Some(NetConfig::default())));
    assert_eq!(
        parse(&[
            "--net",
            "--net-tenant=7",
            "--net-egress-block=203.0.113.7:1024:64",
            "--net-egress-block",
            "203.0.113.7:1088:64",
        ]),
        Ok(Some(NetConfig {
            tenant_id: 7,
            egress_blocks: vec![
                ("203.0.113.7".parse().unwrap(), 1024, 64),
                ("203.0.113.7".parse().unwrap(), 1088, 64),
            ],
            ..NetConfig::default()
        }))
    );
    assert!(parse(&["--net-tenant=7"]).is_err());
    for bad in [
        "203.0.113.7:1024",
        "203.0.113.7:1024:0",
        "x:1:1",
        "1.2.3.4:1:1:1",
    ] {
        assert!(
            parse(&["--net", "--net-egress-block", bad]).is_err(),
            "{bad}"
        );
    }

    // `--net-tunnel-bind` parses IPv4 and bracketed IPv6 in both space and `=` forms.
    assert_eq!(
        parse(&["--net", "--net-tunnel-bind", "0.0.0.0:45000"]),
        Ok(Some(NetConfig {
            tunnel_bind: "0.0.0.0:45000".parse().unwrap(),
            ..NetConfig::default()
        }))
    );
    assert_eq!(
        parse(&["--net", "--net-tunnel-bind=[::1]:45001"]),
        Ok(Some(NetConfig {
            tunnel_bind: "[::1]:45001".parse().unwrap(),
            ..NetConfig::default()
        }))
    );

    // `--net-tunnel-bind` requires `--net`, even when given the default address.
    for addr in ["0.0.0.0:45000", "127.0.0.1:0"] {
        let err = parse(&["--net-tunnel-bind", addr]).unwrap_err();
        assert!(err.contains("--net"), "{err}");
    }

    // Malformed or missing `--net-tunnel-bind` values fail with a clear error.
    let err = parse(&["--net", "--net-tunnel-bind"]).unwrap_err();
    assert!(err.contains("--net-tunnel-bind"), "{err}");
    for bad in [
        "",
        "not-an-addr",
        "127.0.0.1",
        "::1:45001",
        "127.0.0.1:99999",
        "localhost:45000",
    ] {
        let err = parse(&["--net", "--net-tunnel-bind", bad]).unwrap_err();
        assert!(err.contains("--net-tunnel-bind"), "{bad}: {err}");
    }
}

#[test]
fn parse_worker_egress_uplink_flags() {
    // `--egress-uplink host` with repeatable IPv4 + IPv6 allow/deny CIDRs.
    assert_eq!(
        parse(&[
            "--net",
            "--egress-uplink",
            "host",
            "--egress-uplink-allow=127.0.0.1/32",
            "--egress-uplink-allow",
            "fd00::/8",
            "--egress-uplink-deny",
            "10.0.0.0/8",
            "--egress-uplink-deny=2001:db8::/32",
        ]),
        Ok(Some(NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap(), "fd00::/8".parse().unwrap(),],
            egress_uplink_deny: vec![
                "10.0.0.0/8".parse().unwrap(),
                "2001:db8::/32".parse().unwrap(),
            ],
            ..NetConfig::default()
        }))
    );

    // Explicit `none` matches default.
    assert_eq!(
        parse(&["--net", "--egress-uplink=none"]),
        Ok(Some(NetConfig::default()))
    );

    // `--egress-uplink host` without `--net` must fail cleanly.
    let err = parse(&["--egress-uplink", "host"]).unwrap_err();
    assert!(err.contains("--net"), "{err}");

    // `--egress-uplink-allow` / `--egress-uplink-deny` require both `--net` and `--egress-uplink host`.
    assert!(parse(&["--egress-uplink-allow=127.0.0.1/32"]).is_err());
    assert!(parse(&["--egress-uplink-deny=10.0.0.0/8"]).is_err());
    let err = parse(&["--net", "--egress-uplink-allow=127.0.0.1/32"]).unwrap_err();
    assert!(err.contains("--egress-uplink host"), "{err}");
    let err = parse(&["--net", "--egress-uplink-deny=10.0.0.0/8"]).unwrap_err();
    assert!(err.contains("--egress-uplink host"), "{err}");

    // Invalid uplink mode and invalid CIDRs fail at CLI parse time.
    let err = parse(&["--net", "--egress-uplink", "bogus"]).unwrap_err();
    assert!(err.contains("--egress-uplink"), "{err}");
    for bad_cidr in ["not-an-ip", "127.0.0.1/33", "::1/129", "10.0.0.1/abc"] {
        assert!(
            parse(&[
                "--net",
                "--egress-uplink=host",
                "--egress-uplink-allow",
                bad_cidr
            ])
            .is_err(),
            "allow {bad_cidr}"
        );
        assert!(
            parse(&[
                "--net",
                "--egress-uplink=host",
                "--egress-uplink-deny",
                bad_cidr
            ])
            .is_err(),
            "deny {bad_cidr}"
        );
    }
}
