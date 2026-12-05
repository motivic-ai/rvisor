use std::path::PathBuf;
use std::sync::Arc;

use crate::hooks::SnapshotCommittedHook;

use super::super::parse::parse_worker_args;
use super::super::*;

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
            pager_sock: None,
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
            drain_sock: None,
            drain_control: None,
            spec_validator: None,
            snapshot_committed_hook: None,
            job_lifecycle_hooks: Vec::new(),
            gpu_broker_manager: None,
            gpu_scrub_adapter: None,
            egress_proxy_admin_socket: None,
            egress_proxy_gateway_addr: None,
            secrets_seal_key_file: None,
            bucket_credential_resolver: None,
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
            pager_sock: None,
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
            drain_sock: None,
            drain_control: None,
            spec_validator: None,
            snapshot_committed_hook: None,
            job_lifecycle_hooks: Vec::new(),
            gpu_broker_manager: None,
            gpu_scrub_adapter: None,
            egress_proxy_admin_socket: None,
            egress_proxy_gateway_addr: None,
            secrets_seal_key_file: None,
            bucket_credential_resolver: None,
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
