use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use crate::hooks::SnapshotCommittedHook;
use crate::net::{EgressUplinkMode, NetConfig};

use super::parse::parse_worker_args;
use super::*;

#[test]
fn argv0_dispatch_matches_bundle_personalities() {
    assert_eq!(
        Personality::from_argv0("rvisor-worker"),
        Personality::Worker
    );
    assert_eq!(
        Personality::from_argv0("/usr/local/bin/rvisor-worker-pager"),
        Personality::Pager
    );
    assert_eq!(
        Personality::from_argv0("/opt/bin/rvisor-worker-switch"),
        Personality::Switch
    );
    assert_eq!(
        Personality::from_argv0("rvisor-warden-gpuio"),
        Personality::Gpuio
    );
    assert_eq!(
        Personality::from_argv0("/usr/local/bin/rvisor-worker-data"),
        Personality::Data
    );
    assert_eq!(Personality::from_argv0("data"), Personality::Data);
}

#[test]
fn explicit_personality_overrides_argv0() {
    let act = parse_args(
        "/usr/bin/rvisor-worker-pager",
        ["--personality", "switch", "--help"],
    )
    .unwrap();
    assert_eq!(
        act,
        CliAction::RunPersonality {
            personality: Personality::Switch,
            args: vec!["--help".into()],
        }
    );

    let gpu = parse_args(
        "rvisor-worker",
        ["--personality=gpuio", "--socket", "/tmp/g.sock"],
    )
    .unwrap();
    assert_eq!(
        gpu,
        CliAction::RunPersonality {
            personality: Personality::Gpuio,
            args: vec!["--socket".into(), "/tmp/g.sock".into()],
        }
    );

    let data = parse_args(
        "rvisor-worker",
        ["--personality", "data", "--socket", "/tmp/d.sock"],
    )
    .unwrap();
    assert_eq!(
        data,
        CliAction::RunPersonality {
            personality: Personality::Data,
            args: vec!["--socket".into(), "/tmp/d.sock".into()],
        }
    );

    let worker_help = parse_args("rvisor-worker", ["--help"]).unwrap();
    assert_eq!(worker_help, CliAction::Help(Personality::Worker));
}

#[test]
fn parse_worker_full_cli_flags() {
    let act = parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            "127.0.0.1:7000",
            "--listen=127.0.0.1:0",
            "--blob-dir",
            "/tmp/b",
            "--journal-dir",
            "/tmp/j",
            "--warden-bin",
            "/tmp/warden",
            "--identity",
            "spot-1",
            "--reclaimable",
            "--reclaim-notice-ms",
            "120000",
            "--addr-file",
            "/tmp/w.addr",
        ],
    )
    .unwrap();
    assert_eq!(
        act,
        CliAction::RunWorker(WorkerConfig {
            control_plane: "127.0.0.1:7000".into(),
            listen: "127.0.0.1:0".into(),
            blob_dir: PathBuf::from("/tmp/b"),
            journal_dir: PathBuf::from("/tmp/j"),
            warden_bin: Some(PathBuf::from("/tmp/warden")),
            identity: Some("spot-1".into()),
            reclaimable: true,
            reclaim_notice_ms: 120_000,
            addr_file: Some(PathBuf::from("/tmp/w.addr")),
            region_id: 0,
            az_id: 0,
            vpc_id: 0,
            imds_endpoint: None,
            imds_poll_interval_ms: crate::imds::DEFAULT_IMDS_POLL_INTERVAL_MS,
            warden_pool_size: 0,
            exposure_reserve_ms: None,
            initial_drain_rate_bps: None,
            pass_interval_ms: 0,
            inherit_warden_stdout: false,
            peer_key_file: None,
            cgroup_root: None,
            pager_admin_sock: None,
            data_socket: None,
            data_worker_socket: None,
            data_namespace_prefix: None,
            gpu_scrub_command: None,
            gpu_scrub_timeout_ms: 60_000,
            gpu_broker_cgroup_parent: None,
            gpu_broker_uid: None,
            gpu_broker_gid: None,
            nvidia_driver_layer: None,
            net: None,
            vivid: None,
            tls: None,
            upgrade_handover_sock: None,
            spec_validator: None,
            snapshot_committed_hook: None,
            job_lifecycle_hooks: Vec::new(),
            gpu_broker_manager: None,
            gpu_scrub_adapter: None,
        })
    );
}

#[test]
fn gpu_scrub_flags_validate_timeout_and_broker() {
    let parse = |extra: &[&str]| {
        let mut args = vec![
            "--control-plane",
            "127.0.0.1:0",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            ".",
            "--journal-dir",
            ".",
        ];
        args.extend_from_slice(extra);
        parse_worker_args(&args.into_iter().map(str::to_owned).collect::<Vec<_>>())
    };
    assert!(
        parse(&["--gpu-scrub-command", "scrub"])
            .unwrap_err()
            .contains("--gpu-scrub-command requires")
    );
    assert_eq!(parse(&[]).unwrap().gpu_scrub_timeout_ms, 60_000);
    let mut invalid = parse(&[]).unwrap();
    invalid.gpu_scrub_command = Some("scrub".into());
    assert_eq!(
        crate::worker::run(invalid).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert!(
        parse(&[
            "--gpu-scrub-command",
            "scrub",
            "--gpu-scrub-timeout-ms",
            "0"
        ])
        .unwrap_err()
        .contains("--gpu-scrub-timeout-ms")
    );
    assert!(
        parse(&["--gpu-scrub-timeout-ms", "5"])
            .unwrap_err()
            .contains("requires --gpu-scrub-command")
    );
    let broker = [
        "--gpu-broker-cgroup-parent",
        ".",
        "--gpu-broker-uid",
        "1",
        "--gpu-broker-gid",
        "1",
    ];
    for omitted in 0..3 {
        let mut args = vec!["--gpu-scrub-command", "scrub"];
        for (i, pair) in broker.chunks(2).enumerate() {
            if i != omitted {
                args.extend_from_slice(pair);
            }
        }
        assert!(
            parse(&args)
                .unwrap_err()
                .contains("--gpu-scrub-command requires")
        );
    }
    let mut args = broker.to_vec();
    args.extend([
        "--gpu-scrub-command",
        "scrub",
        "--gpu-scrub-timeout-ms",
        "42",
    ]);
    let config = parse(&args).unwrap();
    assert_eq!(config.gpu_scrub_command, Some("scrub".into()));
    assert_eq!(config.gpu_scrub_timeout_ms, 42);
}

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

#[test]
fn parse_worker_m5_scale_cli_flags() {
    let act = parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            "127.0.0.1:7000",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            "/tmp/b",
            "--journal-dir",
            "/tmp/j",
            "--region-id",
            "3",
            "--az-id",
            "11",
            "--vpc-id",
            "4242",
            "--imds-endpoint",
            "http://127.0.0.1:18169",
            "--imds-poll-interval-ms",
            "250",
            "--warden-pool-size",
            "4",
            "--exposure-reserve-ms",
            "5000",
            "--initial-drain-rate-bps",
            "52428800",
            "--pass-interval-ms",
            "10000",
            "--cgroup-root",
            "/sys/fs/cgroup/rvisor.slice",
        ],
    )
    .unwrap();
    assert_eq!(
        act,
        CliAction::RunWorker(WorkerConfig {
            control_plane: "127.0.0.1:7000".into(),
            listen: "127.0.0.1:0".into(),
            blob_dir: PathBuf::from("/tmp/b"),
            journal_dir: PathBuf::from("/tmp/j"),
            warden_bin: None,
            identity: None,
            reclaimable: false,
            reclaim_notice_ms: 0,
            addr_file: None,
            region_id: 3,
            az_id: 11,
            vpc_id: 4242,
            imds_endpoint: Some("http://127.0.0.1:18169".into()),
            imds_poll_interval_ms: 250,
            warden_pool_size: 4,
            exposure_reserve_ms: Some(5_000),
            initial_drain_rate_bps: Some(52_428_800),
            pass_interval_ms: 10_000,
            inherit_warden_stdout: false,
            peer_key_file: None,
            cgroup_root: Some(PathBuf::from("/sys/fs/cgroup/rvisor.slice")),
            pager_admin_sock: None,
            data_socket: None,
            data_worker_socket: None,
            data_namespace_prefix: None,
            gpu_scrub_command: None,
            gpu_scrub_timeout_ms: 60_000,
            gpu_broker_cgroup_parent: None,
            gpu_broker_uid: None,
            gpu_broker_gid: None,
            nvidia_driver_layer: None,
            net: None,
            vivid: None,
            tls: None,
            upgrade_handover_sock: None,
            spec_validator: None,
            snapshot_committed_hook: None,
            job_lifecycle_hooks: Vec::new(),
            gpu_broker_manager: None,
            gpu_scrub_adapter: None,
        })
    );
}

#[test]
fn worker_config_debug_formats_custom_hooks() {
    use crate::hooks::{BlobSpecValidator, SnapshotCommitEvent};
    use rvisor_blob::MemoryStore;

    struct NoopSnapshotHook;
    impl SnapshotCommittedHook for NoopSnapshotHook {
        fn on_snapshot_committed(&self, _event: SnapshotCommitEvent) {}
    }

    let CliAction::RunWorker(base) = parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            "127.0.0.1:7000",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            "/tmp/b",
            "--journal-dir",
            "/tmp/j",
        ],
    )
    .unwrap() else {
        panic!("expected RunWorker");
    };

    let dbg_none = format!("{base:?}");
    assert!(dbg_none.contains("spec_validator: None"));
    assert!(dbg_none.contains("snapshot_committed_hook: None"));

    let cfg = base
        .with_spec_validator(Arc::new(BlobSpecValidator::from_store(MemoryStore::new())))
        .with_snapshot_committed_hook(Arc::new(NoopSnapshotHook));
    let dbg_custom = format!("{cfg:?}");
    assert!(dbg_custom.contains("spec_validator: Some(<custom>)"));
    assert!(dbg_custom.contains("snapshot_committed_hook: Some(<custom>)"));
}

#[test]
fn parse_worker_pager_admin_sock_flag() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];

    let CliAction::RunWorker(cfg_space) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-admin-sock", "/run/rvisor/pager-admin.sock"]),
    )
    .expect("parse --pager-admin-sock <path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_space.pager_admin_sock,
        Some(PathBuf::from("/run/rvisor/pager-admin.sock"))
    );

    let CliAction::RunWorker(cfg_eq) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-admin-sock=/run/rvisor/pager-admin2.sock"]),
    )
    .expect("parse --pager-admin-sock=<path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_eq.pager_admin_sock,
        Some(PathBuf::from("/run/rvisor/pager-admin2.sock"))
    );

    let built = cfg_eq.with_pager_admin_sock("/run/rvisor/override.sock");
    assert_eq!(
        built.pager_admin_sock,
        Some(PathBuf::from("/run/rvisor/override.sock"))
    );

    let err = parse_args("rvisor-worker", base.iter().chain(&["--pager-admin-sock"]))
        .expect_err("missing value for --pager-admin-sock must fail");
    assert!(err.contains("--pager-admin-sock"), "{err}");
}

#[test]
fn parse_worker_vivid_monitor_flags() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];
    let vivid = |extra: &[&str]| match parse_args("rvisor-worker", base.iter().chain(extra)) {
        Ok(CliAction::RunWorker(cfg)) => Ok(cfg.vivid),
        Ok(_) => panic!("expected RunWorker"),
        Err(err) => Err(err),
    };

    assert_eq!(vivid(&[]), Ok(None));
    assert_eq!(
        vivid(&["--vivid-monitor-bin", "/opt/monitor"]),
        Ok(Some(VividConfig {
            monitor_bin: PathBuf::from("/opt/monitor"),
            monitor_args: Vec::new(),
            cache_dir: None,
            initrd: None,
            upper_mib: 1024,
        }))
    );
    // An argument is passed on as written, with its own `=` and in the order given.
    assert_eq!(
        vivid(&[
            "--vivid-initrd",
            "/boot/cpio",
            "--vivid-upper-mib=2",
            "--vivid-cache-dir",
            "/cache",
            "--vivid-monitor-arg=--kernel=/boot/k",
            "--vivid-monitor-bin=/opt/monitor",
            "--vivid-monitor-arg",
            "--vcpus",
            "--vivid-monitor-arg",
            "2",
        ]),
        Ok(Some(VividConfig {
            monitor_bin: PathBuf::from("/opt/monitor"),
            cache_dir: Some("/cache".into()),
            initrd: Some("/boot/cpio".into()),
            upper_mib: 2,
            monitor_args: vec!["--kernel=/boot/k".into(), "--vcpus".into(), "2".into()],
        }))
    );

    let monitor = "--vivid-monitor-bin=/opt/monitor";
    assert_eq!(
        vivid(&[monitor, "--vivid-upper-mib=16777215"])
            .unwrap()
            .unwrap()
            .upper_mib,
        16_777_215
    );

    for flag in [
        "--root-disk",
        "--job-dir",
        "--control-socket",
        "--exit-journal",
    ] {
        for arg in [flag.to_string(), format!("{flag}=/shared")] {
            let err = vivid(&[
                "--vivid-monitor-bin=/opt/monitor",
                "--vivid-monitor-arg",
                &arg,
            ])
            .unwrap_err();
            assert!(err.contains(flag), "{err}");
            if flag != "--root-disk" {
                assert!(err.contains("worker already supplies"), "{err}");
            }
        }
    }

    for flag in [
        "--vivid-cache-dir=x",
        "--vivid-initrd=x",
        "--vivid-upper-mib=2",
    ] {
        assert!(vivid(&[flag]).unwrap_err().contains("--vivid-monitor-bin"));
    }
    for n in ["1", "0", "16777216", "no", "18446744073709551615"] {
        assert!(
            vivid(&["--vivid-monitor-bin=m", "--vivid-upper-mib", n])
                .unwrap_err()
                .contains("--vivid-upper-mib")
        );
    }
    let err = vivid(&["--vivid-monitor-arg=--vcpus=2"]).unwrap_err();
    assert!(err.contains("--vivid-monitor-bin"), "{err}");
    let err = vivid(&["--vivid-monitor-bin"]).unwrap_err();
    assert!(err.contains("--vivid-monitor-bin"), "{err}");
}

#[test]
fn parse_worker_data_flags_and_validation() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];

    // --data-socket (space and '=' forms) with optional --data-namespace-prefix.
    let CliAction::RunWorker(cfg_ds) = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--data-socket",
            "/run/rvisor/infra-data.sock",
            "--data-namespace-prefix",
            "prod-tenant",
        ]),
    )
    .expect("parse --data-socket with prefix") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_ds.data_socket,
        Some(PathBuf::from("/run/rvisor/infra-data.sock"))
    );
    assert_eq!(cfg_ds.data_worker_socket, None);
    assert_eq!(cfg_ds.data_namespace_prefix.as_deref(), Some("prod-tenant"));

    // --data-worker-socket ('=' form) with '=' prefix.
    let CliAction::RunWorker(cfg_dws) = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--data-worker-socket=/run/rvisor/worker-data.sock",
            "--data-namespace-prefix=org_a.ns:1/t",
        ]),
    )
    .expect("parse --data-worker-socket with prefix") else {
        panic!("expected RunWorker");
    };
    assert_eq!(cfg_dws.data_socket, None);
    assert_eq!(
        cfg_dws.data_worker_socket,
        Some(PathBuf::from("/run/rvisor/worker-data.sock"))
    );
    assert_eq!(
        cfg_dws.data_namespace_prefix.as_deref(),
        Some("org_a.ns:1/t")
    );

    // Builder helpers.
    let built = cfg_dws
        .with_data_socket("/run/rvisor/override-data.sock")
        .with_data_worker_socket("/run/rvisor/override-worker-data.sock")
        .with_data_namespace_prefix("custom");
    assert_eq!(
        built.data_socket,
        Some(PathBuf::from("/run/rvisor/override-data.sock"))
    );
    assert_eq!(
        built.data_worker_socket,
        Some(PathBuf::from("/run/rvisor/override-worker-data.sock"))
    );
    assert_eq!(built.data_namespace_prefix.as_deref(), Some("custom"));

    // Mutually exclusive --data-socket + --data-worker-socket must fail at parse time.
    let err = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--data-socket",
            "/tmp/a.sock",
            "--data-worker-socket",
            "/tmp/b.sock",
        ]),
    )
    .expect_err("mutually exclusive data sockets must fail");
    assert!(err.contains("mutually exclusive"), "{err}");

    // --data-namespace-prefix without a data socket must fail at parse time.
    let err = parse_args(
        "rvisor-worker",
        base.iter().chain(&["--data-namespace-prefix", "tenant"]),
    )
    .expect_err("--data-namespace-prefix without data socket must fail");
    assert!(err.contains("--data-namespace-prefix"), "{err}");

    // Empty paths and missing values must fail.
    for bad in [
        vec!["--data-socket"],
        vec!["--data-socket="],
        vec!["--data-worker-socket"],
        vec!["--data-worker-socket="],
        vec!["--data-namespace-prefix"],
        vec!["--data-socket=/tmp/a.sock", "--data-namespace-prefix="],
    ] {
        assert!(
            parse_args("rvisor-worker", base.iter().copied().chain(bad.clone())).is_err(),
            "expected error for {bad:?}"
        );
    }

    // Invalid prefix characters (whitespace, NUL, non-ASCII, punctuation) and overlong prefix.
    let too_long = "a".repeat(crate::worker::MAX_DATA_NAMESPACE_PREFIX_LEN + 1);
    for bad_prefix in [
        "bad space",
        "bad\0nul",
        "bad\tline",
        "bad$shell",
        "café",
        too_long.as_str(),
    ] {
        assert!(
            parse_args(
                "rvisor-worker",
                base.iter().chain(&[
                    "--data-worker-socket=/tmp/d.sock",
                    "--data-namespace-prefix",
                    bad_prefix,
                ]),
            )
            .is_err(),
            "expected invalid prefix error for `{bad_prefix}`"
        );
    }

    // Exact max-length prefix succeeds.
    let max_ok = "a".repeat(crate::worker::MAX_DATA_NAMESPACE_PREFIX_LEN);
    assert!(
        parse_args(
            "rvisor-worker",
            base.iter().chain(&[
                "--data-worker-socket=/tmp/d.sock",
                "--data-namespace-prefix",
                max_ok.as_str(),
            ]),
        )
        .is_ok()
    );
}

#[test]
fn personality_image_build_extracts_and_forwards_rest() {
    let act = parse_args(
        "rvisor-worker",
        ["--personality", "image-build", "--socket", "/a"],
    )
    .expect("image-build personality");
    assert_eq!(
        act,
        CliAction::RunPersonality {
            personality: Personality::ImageBuild,
            args: vec!["--socket".into(), "/a".into()],
        }
    );
    assert_eq!(Personality::ImageBuild.name(), "image-build");
}

#[test]
fn parse_tls_and_upgrade_handover_sock_flags() {
    let base = [
        "--control-plane",
        "127.0.0.1:7000",
        "--listen",
        "127.0.0.1:0",
        "--blob-dir",
        "/tmp/b",
        "--journal-dir",
        "/tmp/j",
    ];

    // Full TLS + handover socket parses cleanly.
    let act = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--tls-cert",
            "/etc/rvisor/worker.crt",
            "--tls-key=/etc/rvisor/worker.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region=us-west",
            "--upgrade-handover-sock",
            "/run/rvisor/handover.sock",
        ]),
    )
    .expect("full tls and handover sock");
    match act {
        CliAction::RunWorker(cfg) => {
            assert_eq!(
                cfg.tls,
                Some(WorkerTlsConfig {
                    cert_path: PathBuf::from("/etc/rvisor/worker.crt"),
                    key_path: PathBuf::from("/etc/rvisor/worker.key"),
                    trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                    trust_domain: "rvisor.internal".into(),
                    region: "us-west".into(),
                })
            );
            assert_eq!(
                cfg.upgrade_handover_sock,
                Some(PathBuf::from("/run/rvisor/handover.sock"))
            );
        }
        other => panic!("expected RunWorker, got {other:?}"),
    }

    // Partial TLS flags must fail closed.
    let tls_pairs = [
        ("--tls-cert", "/tmp/c.pem"),
        ("--tls-key", "/tmp/k.pem"),
        ("--tls-trust-bundle", "/tmp/b.pem"),
        ("--tls-trust-domain", "rvisor.internal"),
        ("--tls-region", "us-west"),
    ];
    for omit in 0..tls_pairs.len() {
        let mut args: Vec<&str> = base.to_vec();
        for (idx, (flag, val)) in tls_pairs.iter().enumerate() {
            if idx != omit {
                args.push(flag);
                args.push(val);
            }
        }
        let err = parse_args("rvisor-worker", args).expect_err("partial tls must fail");
        assert!(
            err.contains("partial TLS configuration"),
            "omit={omit} err={err}"
        );
    }

    // Empty values must fail closed.
    for (flag, _) in tls_pairs {
        let mut args: Vec<&str> = base.to_vec();
        args.push(flag);
        args.push("");
        let err = parse_args("rvisor-worker", args).expect_err("empty tls flag must fail");
        assert!(err.contains("must not be empty"), "flag={flag} err={err}");
    }

    let err = parse_args(
        "rvisor-worker",
        base.iter().chain(&["--upgrade-handover-sock="]),
    )
    .expect_err("empty --upgrade-handover-sock must fail");
    assert!(err.contains("must not be empty"), "err={err}");
}

#[test]
fn version_flag_and_uniform_flag_aliases_work() {
    assert_eq!(
        parse_args("rvisor-worker", ["-V"]).unwrap(),
        CliAction::Version
    );
    assert_eq!(
        parse_args("rvisor-worker", ["--version"]).unwrap(),
        CliAction::Version
    );

    let CliAction::RunWorker(cfg) = parse_args(
        "rvisor-worker",
        [
            "--control-plane=127.0.0.1:7000",
            "--listen=127.0.0.1:0",
            "--blob-dir=/tmp/blobs",
            "--journal-dir=/tmp/journal",
            "--pager-admin-socket=/tmp/pager.sock",
            "--upgrade-handover-socket=/tmp/handover.sock",
            "--net",
            "--api-addr=127.0.0.1:8080",
            "--api-key-file=/tmp/api.key",
            "--tls-cert=/tmp/leaf.pem",
            "--tls-key=/tmp/leaf.key",
            "--tls-trust-bundle=/tmp/bundle.pem",
            "--tls-trust-domain=rvisor.internal",
            "--region=us-west",
        ],
    )
    .unwrap() else {
        panic!("expected RunWorker");
    };
    assert_eq!(cfg.pager_admin_sock, Some(PathBuf::from("/tmp/pager.sock")));
    assert_eq!(
        cfg.upgrade_handover_sock,
        Some(PathBuf::from("/tmp/handover.sock"))
    );
    let net = cfg.net.expect("net config");
    assert_eq!(net.api_addr, Some("127.0.0.1:8080".parse().unwrap()));
    assert_eq!(net.api_key_file, Some(PathBuf::from("/tmp/api.key")));
    let tls = cfg.tls.expect("tls config");
    assert_eq!(tls.region, "us-west");

    // Legacy -sock aliases still parse cleanly.
    let CliAction::RunWorker(legacy) = parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            "127.0.0.1:7000",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            "/tmp/blobs",
            "--journal-dir",
            "/tmp/journal",
            "--pager-admin-sock",
            "/tmp/pager-legacy.sock",
            "--upgrade-handover-sock",
            "/tmp/handover-legacy.sock",
        ],
    )
    .unwrap() else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        legacy.pager_admin_sock,
        Some(PathBuf::from("/tmp/pager-legacy.sock"))
    );
    assert_eq!(
        legacy.upgrade_handover_sock,
        Some(PathBuf::from("/tmp/handover-legacy.sock"))
    );
}
