use std::collections::BTreeSet;

use super::*;

#[test]
fn preset_all_and_parsing_cover_tier0_through_tier3() {
    assert_eq!(Preset::ALL.len(), 4);
    assert_eq!(
        Preset::ALL,
        [
            Preset::G1Adjacent,
            Preset::VfsProc,
            Preset::ThreadsReadinessPty,
            Preset::NetSockets,
        ]
    );

    for alias in ["tier0", "tier-0", "g1-adjacent", "tier0:g1-adjacent"] {
        assert_eq!(Preset::parse(alias).unwrap(), Preset::G1Adjacent);
    }
    for alias in ["tier1", "tier-1", "vfs-proc", "tier1:vfs-proc"] {
        assert_eq!(Preset::parse(alias).unwrap(), Preset::VfsProc);
    }
    for alias in [
        "tier2",
        "tier-2",
        "threads-readiness-pty",
        "tier2:threads-readiness-pty",
    ] {
        assert_eq!(Preset::parse(alias).unwrap(), Preset::ThreadsReadinessPty);
    }
    for alias in ["tier3", "tier-3", "net-sockets", "tier3:net-sockets"] {
        assert_eq!(Preset::parse(alias).unwrap(), Preset::NetSockets);
    }

    assert_eq!(Preset::NetSockets.as_str(), "net-sockets");
    assert_eq!(Preset::NetSockets.tier_label(), "tier3");
    assert_eq!(Preset::NetSockets.to_string(), "net-sockets");

    let err = Preset::parse("tier99").unwrap_err();
    assert!(err.contains("tier3"));
    assert!(err.contains("net-sockets"));
}

#[test]
fn preset_net_sockets_targets_are_disjoint_and_well_formed() {
    let mut seen = BTreeSet::new();
    for preset in Preset::ALL {
        assert!(
            !preset.requested_syscalls().is_empty(),
            "{preset} requested_syscalls should not be empty"
        );
        assert!(
            !preset.binary_names().is_empty(),
            "{preset} binary_names should not be empty"
        );
        for &bin in preset.binary_names() {
            assert!(
                bin.ends_with("_test"),
                "binary name `{bin}` must end with _test"
            );
            assert!(
                seen.insert(bin),
                "binary `{bin}` appears in multiple presets"
            );
            assert_eq!(Preset::for_binary(bin), Some(preset));
        }
    }

    let expected_tier3 = [
        "socket_test",
        "tcp_socket_test",
        "udp_socket_test",
        "socket_unix_stream_test",
        "socket_unix_dgram_local_test",
        "socket_unix_seqpacket_local_test",
        "socket_unix_pair_test",
        "socket_ip_tcp_loopback_test",
        "socket_ip_udp_loopback_test",
        "socket_ipv4_udp_unbound_loopback_test",
        "socket_ipv6_udp_unbound_loopback_test",
        "socket_netlink_route_test",
        "socket_netlink_uevent_test",
        "socket_domain_test",
        "socket_capability_test",
        "socket_blocking_local_test",
        "socket_non_stream_blocking_local_test",
    ];
    assert_eq!(Preset::NetSockets.binary_names(), &expected_tier3);
    assert_eq!(
        Preset::NetSockets.requested_syscalls().len(),
        expected_tier3.len()
    );

    let formatted = Preset::format_all();
    assert!(formatted.contains("tier3 (net-sockets)"));
    assert!(formatted.contains("socket_unix_dgram_local_test"));
    assert!(formatted.contains("socket_netlink_route_test"));
}
