use std::collections::BTreeMap;
use std::fs;

use crate::worker_join::SuperviseMode;

use super::*;

fn sample_fleet() -> FleetConfig {
    let mut labels = BTreeMap::new();
    labels.insert("gpu".to_owned(), "h100".to_owned());
    FleetConfig {
        fleet: FleetMetadata {
            name: "prod".to_owned(),
            domain: "rvisor.example.com".to_owned(),
            release_version: "0.2.0".to_owned(),
            release_source: "s3://rvisor-releases/prod".to_owned(),
            release_region: Some("us-east-1".to_owned()),
            release_endpoint: None,
            seed_from_cp: true,
            max_unavailable: "10%".to_owned(),
        },
        locales: vec![
            LocaleConfig {
                region: "us-east-1".to_owned(),
                control_plane: vec![
                    HostEntry {
                        ssh: "ubuntu@10.0.0.1".to_owned(),
                        private_addr: Some("10.0.0.1".to_owned()),
                        advertise_addr: Some("198.51.100.1".to_owned()),
                        arch: Some("x86_64".to_owned()),
                    },
                    HostEntry {
                        ssh: "ubuntu@10.0.0.2".to_owned(),
                        private_addr: Some("10.0.0.2".to_owned()),
                        advertise_addr: Some("198.51.100.2".to_owned()),
                        arch: Some("x86_64".to_owned()),
                    },
                    HostEntry {
                        ssh: "ubuntu@10.0.0.3".to_owned(),
                        private_addr: Some("10.0.0.3".to_owned()),
                        advertise_addr: Some("198.51.100.3".to_owned()),
                        arch: Some("x86_64".to_owned()),
                    },
                ],
                edge: vec![HostEntry {
                    ssh: "ubuntu@198.51.100.10".to_owned(),
                    private_addr: Some("10.0.0.10".to_owned()),
                    advertise_addr: None,
                    arch: Some("arm64".to_owned()),
                }],
                workers: vec![
                    WorkerHostEntry {
                        ssh: "ubuntu@10.0.1.1:2222".to_owned(),
                        private_addr: Some("10.0.1.1".to_owned()),
                        advertise_addr: None,
                        arch: Some("x86_64".to_owned()),
                        spot: false,
                        supervise: SuperviseMode::Systemd,
                        labels,
                    },
                    WorkerHostEntry {
                        ssh: "ubuntu@10.0.1.2".to_owned(),
                        private_addr: Some("10.0.1.2".to_owned()),
                        advertise_addr: None,
                        arch: Some("x86_64".to_owned()),
                        spot: true,
                        supervise: SuperviseMode::Background,
                        labels: BTreeMap::new(),
                    },
                ],
            },
            LocaleConfig {
                region: "eu-central-1".to_owned(),
                control_plane: vec![HostEntry {
                    ssh: "ubuntu@10.1.0.1".to_owned(),
                    private_addr: Some("10.1.0.1".to_owned()),
                    advertise_addr: Some("203.0.113.1".to_owned()),
                    arch: Some("arm64".to_owned()),
                }],
                edge: Vec::new(),
                workers: vec![WorkerHostEntry {
                    ssh: "ubuntu@10.1.1.1".to_owned(),
                    private_addr: Some("10.1.1.1".to_owned()),
                    advertise_addr: None,
                    arch: Some("arm64".to_owned()),
                    spot: false,
                    supervise: SuperviseMode::Auto,
                    labels: BTreeMap::new(),
                }],
            },
        ],
    }
}

#[test]
fn fleet_config_toml_roundtrip_and_strict_validation() {
    let cfg = sample_fleet();
    cfg.validate().unwrap();

    let rendered = cfg.to_toml();
    let parsed = FleetConfig::parse_toml(&rendered).unwrap();
    assert_eq!(parsed, cfg);

    // Effective advertise_addr defaults to SSH host.
    assert_eq!(
        parsed.locales[0].workers[0]
            .effective_advertise_addr()
            .unwrap(),
        "10.0.1.1"
    );
    assert_eq!(
        parsed.locales[0].control_plane[0]
            .effective_advertise_addr()
            .unwrap(),
        "198.51.100.1"
    );

    // 2 control-plane nodes is rejected (Raft HA requires 1 or 3).
    let mut bad_ha = cfg.clone();
    bad_ha.locales[0].control_plane.pop();
    assert!(bad_ha.validate().is_err());

    // Duplicate region is rejected.
    let mut dup_region = cfg.clone();
    dup_region.locales[1].region = "us-east-1".to_owned();
    assert!(dup_region.validate().is_err());

    // Duplicate SSH host across locales is rejected.
    let mut dup_host = cfg;
    dup_host.locales[1].workers[0].ssh = "ubuntu@10.0.1.2".to_owned();
    assert!(dup_host.validate().is_err());
}

#[test]
fn parse_max_unavailable_handles_percent_and_counts() {
    assert_eq!(parse_max_unavailable("10%", 10).unwrap(), 1);
    assert_eq!(parse_max_unavailable("10%", 1).unwrap(), 1);
    assert_eq!(parse_max_unavailable("10%", 25).unwrap(), 3);
    assert_eq!(parse_max_unavailable("2", 10).unwrap(), 2);
    assert_eq!(parse_max_unavailable("50", 4).unwrap(), 4);
    assert_eq!(parse_max_unavailable("10%", 0).unwrap(), 0);
    assert!(parse_max_unavailable("0%", 10).is_err());
    assert!(parse_max_unavailable("101%", 10).is_err());
    assert!(parse_max_unavailable("0", 10).is_err());
}

#[test]
fn ssh_target_validation_rejects_option_and_shell_injection() {
    let ok = SshTarget::parse("ubuntu@10.0.1.5:2222").unwrap();
    assert_eq!(ok.user.as_deref(), Some("ubuntu"));
    assert_eq!(ok.host, "10.0.1.5");
    assert_eq!(ok.port, Some(2222));
    assert_eq!(ok.to_canonical_string(), "ubuntu@10.0.1.5:2222");

    let ok_scheme = SshTarget::parse("ssh://root@worker-01.internal").unwrap();
    assert_eq!(ok_scheme.destination(), "root@worker-01.internal");

    for bad in [
        "",
        "-oProxyCommand=id",
        "root@-oProxyCommand=id",
        "-baduser@10.0.0.1",
        "ubuntu@10.0.0.1;rm -rf /",
        "ubuntu@10.0.0.1$(whoami)",
        "ubuntu@10.0.0.1:0",
        "ubuntu@10.0.0.1/path",
    ] {
        assert!(SshTarget::parse(bad).is_err(), "should reject `{bad}`");
    }

    assert_eq!(shell_quote("simple"), "'simple'");
    assert_eq!(shell_quote("a'b"), "'a'\\''b'");

    let install_cmd = build_onboard_install_cmd(
        "https://bucket.s3.us-east-1.amazonaws.com/releases/0.2.0/x86_64/rvisor-worker?X-Amz-Signature=deadbeef",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "PUBKEYB64==",
        "rvisor-worker",
    )
    .unwrap();
    assert!(install_cmd.contains("sha256sum -c -"));
    assert!(!install_cmd.contains("AWS_SECRET_ACCESS_KEY"));

    for bad_file in ["", ".", "..", "../evil", "a/b", "a\\b", "bad file"] {
        assert!(
            build_onboard_install_cmd("https://example.invalid/x", "a", "b", bad_file).is_err(),
            "should reject filename `{bad_file}`"
        );
    }

    let join_cmd = build_worker_join_cmd(
        "https://cp.internal:8443",
        "us-east-1",
        true,
        SuperviseMode::Auto,
        None,
        None,
    );
    assert!(join_cmd.contains("--join-token-stdin"));
    assert!(!join_cmd.contains("--join-token '"));
}

#[test]
fn parse_probe_and_draft_fleet_config() {
    let raw = "arch=aarch64\ncpus=32\nram_mib=131072\nhas_kvm=true\ngpu_count=4\nhas_systemd=false\nprivate_ip=10.20.0.5\n";
    let p1 = parse_probe_output("ubuntu@203.0.113.5", raw).unwrap();
    assert_eq!(p1.arch, "arm64");
    assert_eq!(p1.cpu_cores, 32);
    assert_eq!(p1.ram_mib, 131_072);
    assert!(p1.has_kvm);
    assert_eq!(p1.gpu_count, 4);
    assert!(!p1.has_systemd);
    assert_eq!(p1.private_ip.as_deref(), Some("10.20.0.5"));

    let p2 = parse_probe_output(
        "ubuntu@203.0.113.6",
        "arch=x86_64\ncpus=16\nram_mib=65536\nhas_kvm=true\ngpu_count=0\nhas_systemd=true\nprivate_ip=10.20.0.6\n",
    )
    .unwrap();
    let drafted = draft_fleet_config(&[p1, p2], "staging", "us-west-2").unwrap();
    drafted.validate().unwrap();
    assert_eq!(drafted.locales[0].control_plane.len(), 1);
    assert_eq!(drafted.locales[0].workers.len(), 1);
    assert_eq!(
        drafted.locales[0].workers[0].supervise,
        SuperviseMode::Systemd
    );
}

#[test]
fn compute_fleet_diff_covers_bootstrap_noop_and_rolling_upgrade() {
    let cfg = sample_fleet();

    // 1. Fresh bootstrap produces ordered steps: RootCA -> IntermediateCA -> CP -> FederatedTrust -> Edge -> Workers.
    let fresh = compute_fleet_diff(&cfg, &ObservedFleet::default()).unwrap();
    assert!(!fresh.is_noop());
    assert!(matches!(fresh.steps[0], FleetStep::EnsureRootCa));
    assert!(matches!(
        fresh.steps[1],
        FleetStep::EnsureLocaleIntermediateCa { .. }
    ));
    let fed_idx = fresh
        .steps
        .iter()
        .position(|s| matches!(s, FleetStep::WireFederatedTrust { .. }))
        .unwrap();
    let cp_idx = fresh
        .steps
        .iter()
        .position(|s| matches!(s, FleetStep::ConvergeControlPlane { .. }))
        .unwrap();
    let worker_idx = fresh
        .steps
        .iter()
        .position(|s| matches!(s, FleetStep::OnboardWorkers { .. }))
        .unwrap();
    assert!(cp_idx < fed_idx);
    assert!(fed_idx < worker_idx);

    // 2. Converged fleet produces a no-op plan.
    let mut converged = ObservedFleet {
        root_ca_initialized: true,
        locales: BTreeMap::new(),
    };
    for loc in &cfg.locales {
        let mut obs_loc = ObservedLocale {
            region: loc.region.clone(),
            ca_initialized: true,
            federated_trust_wired: true,
            ..Default::default()
        };
        for cp in &loc.control_plane {
            obs_loc.control_plane.insert(
                cp.ssh.clone(),
                ObservedHost {
                    ssh: cp.ssh.clone(),
                    version: Some("0.2.0".to_owned()),
                    healthy: true,
                },
            );
        }
        for e in &loc.edge {
            obs_loc.edge.insert(
                e.ssh.clone(),
                ObservedHost {
                    ssh: e.ssh.clone(),
                    version: Some("0.2.0".to_owned()),
                    healthy: true,
                },
            );
        }
        for w in &loc.workers {
            obs_loc.workers.insert(
                w.ssh.clone(),
                ObservedHost {
                    ssh: w.ssh.clone(),
                    version: Some("0.2.0".to_owned()),
                    healthy: true,
                },
            );
        }
        converged.locales.insert(loc.region.clone(), obs_loc);
    }
    let noop_plan = compute_fleet_diff(&cfg, &converged).unwrap();
    assert!(noop_plan.is_noop());

    // 3. Rolling upgrade batches workers respecting max_unavailable ("10%" of 2 workers -> batch size 1 -> 2 batches).
    let mut upgraded_cfg = cfg;
    upgraded_cfg.fleet.release_version = "0.3.0".to_owned();
    let upgrade_plan = compute_fleet_diff(&upgraded_cfg, &converged).unwrap();
    let us_batches: Vec<_> = upgrade_plan
        .steps
        .iter()
        .filter(
            |s| matches!(s, FleetStep::RollingUpgradeBatch { region, .. } if region == "us-east-1"),
        )
        .collect();
    assert_eq!(us_batches.len(), 2);
}

#[test]
fn write_local_cli_config_writes_0600_toml() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let fleet = sample_fleet();
    write_local_cli_config(
        &cfg_path,
        &fleet,
        "https://api.rvisor.example.com",
        Some("rvk_abc"),
    )
    .unwrap();
    let text = fs::read_to_string(&cfg_path).unwrap();
    assert!(text.contains("fleet = \"prod\""));
    assert!(text.contains("api_url = \"https://api.rvisor.example.com\""));
    assert!(text.contains("api_key = \"rvk_abc\""));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
