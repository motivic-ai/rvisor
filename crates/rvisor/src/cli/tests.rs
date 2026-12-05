use std::collections::BTreeMap;
use std::time::Duration;

use rvisor_sdk::{
    BINARY_VERSION, BINARY_VERSION_TAG, GpuInterconnectTier, GpuRequirement, GroupFateSharing,
    GroupLocality, GroupPlacementMode, GuestArch, GuestOs, JobTier, ResourceRange,
    SchedulingConstraints, SnapshotMode, VersionInfo,
};

use super::args::{EXIT_NOT_IMPLEMENTED, EXIT_OK, EXIT_USAGE, GlobalOpts};
use super::duration::{parse_cpu_millis, parse_duration, parse_duration_ms, parse_size_mib};
use super::group::parse_group_create_args;
use super::local_cmd::{parse_dashboard_args_with_env, parse_local_opts};
use super::run;
use super::sandbox::parse_create_args;
use super::snapshot::{parse_cli_snapshot_mode, parse_snapshot_delete_args};
use super::system::{format_version_human, format_version_json};
use super::tunnels::normalize_forward_args;

fn args(slice: &[&str]) -> Vec<String> {
    slice.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn duration_parser_accepts_human_units_and_rejects_invalid() {
    assert_eq!(
        parse_duration("500ms", "--timeout").unwrap(),
        Duration::from_millis(500)
    );
    assert_eq!(
        parse_duration("30s", "--timeout").unwrap(),
        Duration::from_secs(30)
    );
    assert_eq!(
        parse_duration("1.5s", "--timeout").unwrap(),
        Duration::from_millis(1500)
    );
    assert_eq!(
        parse_duration("5m", "--timeout").unwrap(),
        Duration::from_secs(300)
    );
    assert_eq!(
        parse_duration("1h", "--timeout").unwrap(),
        Duration::from_secs(3600)
    );
    assert_eq!(parse_duration_ms("250ms", "--poll").unwrap(), 250);

    for bad in ["", "0s", "-5s", "30", "abc", "5d", "NaNs"] {
        assert!(
            parse_duration(bad, "--timeout").is_err(),
            "expected error for `{bad}`"
        );
    }
}

#[test]
fn resource_parsers_handle_cpu_and_memory_units() {
    assert_eq!(parse_cpu_millis("0.5", "--cpu").unwrap(), 500);
    assert_eq!(parse_cpu_millis("2", "--cpu").unwrap(), 2000);
    assert_eq!(parse_cpu_millis("250m", "--cpu").unwrap(), 250);
    assert!(parse_cpu_millis("0", "--cpu").is_err());
    assert!(parse_cpu_millis("-1", "--cpu").is_err());

    assert_eq!(parse_size_mib("256Mi", "--memory").unwrap(), 256);
    assert_eq!(parse_size_mib("512M", "--memory").unwrap(), 512);
    assert_eq!(parse_size_mib("1Gi", "--memory").unwrap(), 1024);
    assert_eq!(parse_size_mib("1.5Gi", "--memory").unwrap(), 1536);
    assert!(parse_size_mib("0Mi", "--memory").is_err());
}

#[test]
fn snapshot_mode_accepts_stop_live_template_and_rejects_pass() {
    assert_eq!(parse_cli_snapshot_mode("stop").unwrap(), SnapshotMode::Stop);
    assert_eq!(parse_cli_snapshot_mode("live").unwrap(), SnapshotMode::Fork);
    assert_eq!(
        parse_cli_snapshot_mode("template").unwrap(),
        SnapshotMode::Template
    );
    assert!(parse_cli_snapshot_mode("pass").is_err());
    assert!(parse_cli_snapshot_mode("fork").is_err());
}

#[test]
fn create_args_accepts_uniform_resource_flags_and_rejects_legacy() {
    let mut g = GlobalOpts::default();
    let req = parse_create_args(
        &mut g,
        &args(&[
            "--cpu",
            "0.5",
            "--memory",
            "256Mi",
            "--disk",
            "10Gi",
            "--dedicated",
            "--gpu",
            "h100:1",
            "--arch",
            "aarch64",
            "--os",
            "linux",
        ]),
    )
    .unwrap()
    .expect("parsed create args");
    assert_eq!(
        req.constraints,
        Some(SchedulingConstraints {
            sensitive: true,
            arch: Some(GuestArch::Aarch64),
            os: GuestOs::Linux,
            vcpus_millis: ResourceRange::fixed(500),
            ram_mib: ResourceRange::fixed(256),
            disk_mib: 10 * 1024,
            gpu: Some(GpuRequirement {
                kind: "h100".to_owned(),
                count: 1,
            }),
            ..SchedulingConstraints::default()
        })
    );

    // Legacy flags must be rejected.
    for legacy in [
        &["--cpu-millis", "500"][..],
        &["--memory-mib", "256"][..],
        &["--sensitive"][..],
    ] {
        let mut g2 = GlobalOpts::default();
        assert!(
            parse_create_args(&mut g2, &args(legacy)).is_err(),
            "expected rejection of legacy flags {legacy:?}"
        );
    }
}

#[test]
fn top_level_dispatch_enforces_strict_noun_verb_and_shortcuts() {
    // Removed top-level commands must fail with EXIT_USAGE.
    assert_eq!(run(&args(&["up"])), EXIT_USAGE);
    assert_eq!(run(&args(&["frontend"])), EXIT_USAGE);
    assert_eq!(run(&args(&["attach-ticket"])), EXIT_USAGE);
    assert_eq!(run(&args(&["dashboard"])), EXIT_USAGE);
    assert_eq!(run(&args(&["workers"])), EXIT_USAGE);
    assert_eq!(run(&args(&["output"])), EXIT_USAGE);

    // Help works for nouns and shortcuts.
    assert_eq!(run(&args(&["--help"])), EXIT_OK);
    assert_eq!(run(&args(&["sandbox", "--help"])), EXIT_OK);
    assert_eq!(run(&args(&["secret", "--help"])), EXIT_OK);
    assert_eq!(run(&args(&["billing", "--help"])), EXIT_OK);
    assert_eq!(run(&args(&["local", "--help"])), EXIT_OK);
    assert_eq!(run(&args(&["admin", "--help"])), EXIT_OK);
    assert_eq!(run(&args(&["ps", "--help"])), EXIT_OK);

    // Unimplemented nouns return EXIT_NOT_IMPLEMENTED when given a verb.
    assert_eq!(run(&args(&["volume", "ls"])), EXIT_NOT_IMPLEMENTED);
}

#[test]
fn local_opts_parses_human_startup_timeout_and_rejects_strict_g1() {
    let mut g = GlobalOpts::default();
    let opts = parse_local_opts(&mut g, &args(&["--startup-timeout", "45s"]), "local up")
        .unwrap()
        .unwrap();
    assert_eq!(opts.startup_timeout, Duration::from_secs(45));
    assert!(opts.pager);

    let mut g2 = GlobalOpts::default();
    assert!(parse_local_opts(&mut g2, &args(&["--strict-g1"]), "local up").is_err());
}

#[test]
fn local_opts_parses_pager_flags_and_rejects_conflicts() {
    let mut g = GlobalOpts::default();
    let opts = parse_local_opts(&mut g, &args(&["--no-pager"]), "local up")
        .unwrap()
        .unwrap();
    assert!(!opts.pager);

    let mut g2 = GlobalOpts::default();
    let opts2 = parse_local_opts(
        &mut g2,
        &args(&["--mode", "real", "--worker", "real", "--pager"]),
        "local up",
    )
    .unwrap()
    .unwrap();
    assert!(opts2.pager);

    for bad in [
        &["--pager", "--no-pager"][..],
        &["--mode", "sim", "--pager"][..],
        &["--worker", "null", "--pager"][..],
    ] {
        let mut gx = GlobalOpts::default();
        assert!(
            parse_local_opts(&mut gx, &args(bad), "local up").is_err(),
            "expected error for {bad:?}"
        );
    }
}

#[test]
fn dashboard_args_parses_human_upstream_deadline() {
    let env = BTreeMap::from([(
        "RVISOR_API_URL".to_owned(),
        "http://127.0.0.1:8080".to_owned(),
    )]);
    let mut g = GlobalOpts::default();
    let parsed =
        parse_dashboard_args_with_env(&mut g, &args(&["--upstream-deadline", "15s"]), |k| {
            env.get(k).cloned()
        })
        .unwrap()
        .unwrap();
    assert_eq!(parsed.config.upstream_deadline, Duration::from_secs(15));
}

#[test]
fn version_formatting_works_with_and_without_server() {
    let local_json = format_version_json(None);
    assert_eq!(
        local_json
            .get("client")
            .and_then(|v| v.get("binary_version"))
            .and_then(|v| v.as_u64()),
        Some(BINARY_VERSION)
    );
    let srv = VersionInfo {
        binary_version: BINARY_VERSION,
        binary_version_tag: BINARY_VERSION_TAG.to_owned(),
        protocol_version: Some(1),
        record_version: Some(1),
        header_tag: Some(BINARY_VERSION_TAG.to_owned()),
    };
    let human = format_version_human(Some(&srv));
    assert!(human.contains(BINARY_VERSION_TAG));
}

#[test]
fn snapshot_delete_args_validates_id() {
    let mut g = GlobalOpts::default();
    let snap_id = "snap-0123456789abcdef0123";
    let (id, tid) = parse_snapshot_delete_args(&mut g, &args(&[snap_id, "--tenant-id", "7"]))
        .unwrap()
        .unwrap();
    assert_eq!(id, snap_id);
    assert_eq!(tid, Some(7));
}

#[test]
fn forward_args_skips_global_option_values_when_normalizing_port() {
    let out = normalize_forward_args(&args(&[
        "--url",
        "http://127.0.0.1:8080",
        "--api-key",
        "secret",
        "0:42",
        "9000:8080",
    ]));
    assert_eq!(
        out,
        args(&[
            "--url",
            "http://127.0.0.1:8080",
            "--api-key",
            "secret",
            "0:42",
            "8080",
        ])
    );
}

#[test]
fn create_args_rejects_conflicting_disk_flags() {
    for bad in [
        &["--disk", "10Gi", "--disk-mib", "1024"][..],
        &["--disk-gib", "10", "--disk", "10Gi"][..],
    ] {
        let mut g = GlobalOpts::default();
        assert!(parse_create_args(&mut g, &args(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn create_args_parses_regions_and_region_fallback() {
    let mut g = GlobalOpts::default();
    let req = parse_create_args(
        &mut g,
        &args(&[
            "--image",
            "alpine:3.20",
            "--regions",
            "us-east-1,us-west-2,eu-central-1",
            "--region-fallback",
        ]),
    )
    .unwrap()
    .unwrap();
    assert_eq!(req.regions, vec!["us-east-1", "us-west-2", "eu-central-1"]);
    assert_eq!(req.region_fallback, Some(true));

    // Duplicate region rejected.
    let mut g2 = GlobalOpts::default();
    assert!(
        parse_create_args(
            &mut g2,
            &args(&["--image", "alpine", "--regions", "us-east-1,us-east-1"]),
        )
        .is_err()
    );
}

#[test]
fn group_create_args_parses_all_flags_and_rejects_conflicts() {
    let mut g = GlobalOpts::default();
    let req = parse_group_create_args(
        &mut g,
        &args(&[
            "train-8x-h100",
            "--world-size",
            "4",
            "--image",
            "pytorch:2.5",
            "--placement",
            "gang",
            "--locality",
            "same_az",
            "--anti-affinity-host",
            "--fate-sharing",
            "terminate_group",
            "--gpu",
            "h100:4",
            "--gpu-interconnect",
            "nvlink",
            "--regions",
            "us-east-1,us-west-2",
            "--region-fallback",
            "--tier",
            "spot",
            "--vcpus",
            "8",
            "--ram-mib",
            "32768",
            "--",
            "torchrun",
            "train.py",
        ]),
    )
    .unwrap()
    .unwrap();

    assert_eq!(req.name, "train-8x-h100");
    assert_eq!(req.world_size, 4);
    assert_eq!(req.placement, GroupPlacementMode::Gang);
    assert_eq!(req.locality, GroupLocality::SameAz);
    assert!(req.anti_affinity_host);
    assert_eq!(req.fate_sharing, GroupFateSharing::TerminateGroup);
    assert_eq!(
        req.gpu_affinity.unwrap().min_interconnect,
        GpuInterconnectTier::NvLink
    );
    assert_eq!(req.sandbox.tier, JobTier::Spot);
    assert_eq!(req.sandbox.regions, vec!["us-east-1", "us-west-2"]);
    assert_eq!(req.sandbox.region_fallback, Some(true));
    assert_eq!(
        req.sandbox.command,
        Some(vec!["torchrun".to_owned(), "train.py".to_owned()])
    );

    // same_host + anti_affinity_host conflict rejected.
    let mut g2 = GlobalOpts::default();
    assert!(
        parse_group_create_args(
            &mut g2,
            &args(&[
                "conflict",
                "--world-size",
                "2",
                "--image",
                "alpine",
                "--locality",
                "same_host",
                "--anti-affinity-host",
            ]),
        )
        .is_err()
    );
}
