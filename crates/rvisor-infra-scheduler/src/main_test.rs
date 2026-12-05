use super::*;

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

fn expect_run(args: &[String]) -> CliArgs {
    match parse_args_from(args).expect("parse") {
        CliAction::Run(cli) => *cli,
        other => panic!("expected CliAction::Run, got {other:?}"),
    }
}

#[test]
fn parses_version_help_region_durability_and_placement_policy() {
    assert_eq!(parse_args_from(&s(&["-V"])).unwrap(), CliAction::Version);
    assert_eq!(
        parse_args_from(&s(&["--version"])).unwrap(),
        CliAction::Version
    );
    assert_eq!(parse_args_from(&s(&["-h"])).unwrap(), CliAction::Help);
    assert_eq!(parse_args_from(&s(&["--help"])).unwrap(), CliAction::Help);

    let mem = expect_run(&s(&[
        "--listen=127.0.0.1:0",
        "--durability=memory",
        "--region=us-west",
        "--placement-policy=hook-chain",
    ]));
    assert_eq!(mem.durability, Some(DurabilityMode::Memory));
    assert_eq!(mem.region.as_deref(), Some("us-west"));
    assert_eq!(mem.placement_policy, PlacementPolicyMode::HookChain);
    assert!(mem.state_dir.is_none());
    assert!(mem.log_addr.is_none());

    // --durability memory cannot combine with --state-dir or --log.
    assert!(
        parse_args_from(&s(&[
            "--listen=127.0.0.1:0",
            "--durability=memory",
            "--state-dir=/tmp/unused",
        ]))
        .is_err()
    );
    // Conflicting --region and --tls-region fails closed.
    assert!(
        parse_args_from(&s(&[
            "--listen=127.0.0.1:0",
            "--durability=memory",
            "--region=us-east",
            "--tls-cert=/a",
            "--tls-key=/b",
            "--tls-trust-bundle=/c",
            "--tls-trust-domain=rvisor.internal",
            "--tls-region=us-west",
        ]))
        .is_err()
    );
}

#[test]
fn parses_repeatable_membership_addr_flag() {
    let parsed = expect_run(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/unused",
        "--membership-addr",
        "127.0.0.1:7001",
        "--membership-addr=127.0.0.1:7002,127.0.0.1:7003",
    ]));
    assert_eq!(
        parsed.membership_addrs,
        vec![
            "127.0.0.1:7001".parse::<SocketAddr>().unwrap(),
            "127.0.0.1:7002".parse::<SocketAddr>().unwrap(),
            "127.0.0.1:7003".parse::<SocketAddr>().unwrap(),
        ]
    );

    for bad in ["", "   ", ",,,", "127.0.0.1:7001,", ",127.0.0.1:7001"] {
        assert!(
            parse_args_from(&s(&[
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/unused",
                "--membership-addr",
                bad,
            ]))
            .is_err(),
            "expected parse error for --membership-addr '{bad}'"
        );
    }
}

#[test]
fn parses_tunnel_key_file_flag_and_usage_documents_multi_scheduler() {
    let parsed = expect_run(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/unused",
        "--tunnel-key-file",
        "/etc/rvisor/tunnel.key",
    ]));
    assert_eq!(
        parsed.tunnel_key_file,
        Some(PathBuf::from("/etc/rvisor/tunnel.key"))
    );

    let parsed = expect_run(&s(&[
        "--listen=127.0.0.1:0",
        "--state-dir=/tmp/unused",
        "--tunnel-key-file=/var/run/tunnel.key",
    ]));
    assert_eq!(
        parsed.tunnel_key_file,
        Some(PathBuf::from("/var/run/tunnel.key"))
    );

    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/unused",
        "--tunnel-key-file",
    ]))
    .expect_err("missing value");
    assert!(err.contains("--tunnel-key-file"), "{err}");

    assert!(usage().contains("--tunnel-key-file"));
    assert!(usage().contains("more than one scheduler process"));
    assert!(usage().contains("--tls-cert"));
    assert!(usage().contains("--tls-log-shard"));
    assert!(usage().contains("--durability"));
    assert!(usage().contains("--region"));
    assert!(usage().contains("--version"));
}

#[test]
fn parse_tls_args_defaults_log_shard_from_shard_id() {
    let parsed = expect_run(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--log",
        "127.0.0.1:9000",
        "--shard-id",
        "3",
        "--tls-cert",
        "/etc/rvisor/sched.crt",
        "--tls-key",
        "/etc/rvisor/sched.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-west",
    ]));

    assert_eq!(
        parsed.tls,
        Some(TlsCliArgs {
            cert_path: PathBuf::from("/etc/rvisor/sched.crt"),
            key_path: PathBuf::from("/etc/rvisor/sched.key"),
            trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
            trust_domain: "rvisor.internal".into(),
            region: "us-west".into(),
            log_shard: "shard-3".into(),
        })
    );
    assert_eq!(parsed.region.as_deref(), Some("us-west"));
}

#[test]
fn parse_tls_args_with_explicit_log_shard() {
    let parsed = expect_run(&s(&[
        "--listen=127.0.0.1:0",
        "--log=127.0.0.1:9000",
        "--shard-id=3",
        "--tls-cert=/etc/rvisor/sched.crt",
        "--tls-key=/etc/rvisor/sched.key",
        "--tls-trust-bundle=/etc/rvisor/bundle.pem",
        "--tls-trust-domain=rvisor.internal",
        "--tls-region=us-west",
        "--tls-log-shard=custom-shard",
    ]));

    assert_eq!(parsed.tls.expect("tls").log_shard, "custom-shard");
}

#[test]
fn parse_rejects_every_partial_tls_flag_set() {
    let required = [
        ("--tls-cert", "/etc/rvisor/sched.crt"),
        ("--tls-key", "/etc/rvisor/sched.key"),
        ("--tls-trust-bundle", "/etc/rvisor/bundle.pem"),
        ("--tls-trust-domain", "rvisor.internal"),
        ("--tls-region", "us-west"),
    ];
    for omit_idx in 0..required.len() {
        let mut args = s(&["--listen", "127.0.0.1:0", "--state-dir", "/tmp/unused"]);
        for (idx, (flag, val)) in required.iter().enumerate() {
            if idx != omit_idx {
                args.push((*flag).to_owned());
                args.push((*val).to_owned());
            }
        }
        let err = parse_args_from(&args).expect_err("partial tls flags must fail closed");
        assert!(
            err.contains("partial TLS configuration"),
            "omit_idx={omit_idx} err={err}"
        );
        assert!(
            err.contains(required[omit_idx].0),
            "omit_idx={omit_idx} err={err}"
        );
    }
}

#[test]
fn parse_rejects_tls_log_shard_without_tls_flags() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--log",
        "127.0.0.1:9000",
        "--tls-log-shard",
        "shard-0",
    ]))
    .expect_err("--tls-log-shard without --tls-* must fail closed");
    assert!(err.contains("--tls-log-shard requires"), "err={err}");
}

#[test]
fn parse_rejects_empty_tls_values() {
    let empty_region = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--log",
        "127.0.0.1:9000",
        "--tls-cert",
        "/etc/rvisor/sched.crt",
        "--tls-key",
        "/etc/rvisor/sched.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "",
    ]))
    .expect_err("empty --tls-region must fail");
    assert!(empty_region.contains("non-empty"), "err={empty_region}");

    let empty_shard = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--log",
        "127.0.0.1:9000",
        "--tls-cert",
        "/etc/rvisor/sched.crt",
        "--tls-key",
        "/etc/rvisor/sched.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-west",
        "--tls-log-shard",
        "",
    ]))
    .expect_err("empty --tls-log-shard must fail");
    assert!(
        empty_shard.contains("--tls-log-shard must be non-empty"),
        "err={empty_shard}"
    );
}

#[test]
fn validate_scheduler_leaf_identity_rejects_wrong_role_and_region() {
    let ok_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-1"),
    )
    .expect("valid scheduler SvidId");
    validate_scheduler_leaf_identity(&ok_id, "us-west").expect("matching role and region");

    let wrong_region_err =
        validate_scheduler_leaf_identity(&ok_id, "us-east").expect_err("wrong region must fail");
    assert!(
        wrong_region_err.contains("region"),
        "err={wrong_region_err}"
    );

    let worker_id = SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "worker-1"))
        .expect("valid worker SvidId");
    let wrong_role_err = validate_scheduler_leaf_identity(&worker_id, "us-west")
        .expect_err("non-Scheduler role must fail");
    assert!(
        wrong_role_err.contains("expected Scheduler"),
        "err={wrong_role_err}"
    );
}

#[test]
fn load_and_build_mtls_rejects_wrong_role_and_blocks_wrong_region_reload() {
    use rvisor_infra_svid::{
        DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
        TwoLoopAuthority, now_unix_secs, write_svid_pem_files,
    };

    let dir = tempfile::tempdir().expect("create temp dir");
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let bundle = auth.trust_bundle_store().current();
    let paths = SvidPemPaths::new(
        dir.path().join("sched.crt"),
        dir.path().join("sched.key"),
        dir.path().join("bundle.pem"),
        "rvisor.internal",
    );

    let tls_args = TlsCliArgs {
        cert_path: paths.cert_chain.clone(),
        key_path: paths.private_key.clone(),
        trust_bundle_path: paths.trust_bundle.clone(),
        trust_domain: "rvisor.internal".into(),
        region: "us-west".into(),
        log_shard: "shard-0".into(),
    };

    // Non-scheduler leaf fails closed.
    let api_id =
        SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).expect("api id");
    let api_leaf = auth
        .issue_leaf(&api_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("api leaf");
    write_svid_pem_files(&paths, &api_leaf, &bundle).expect("write api pems");
    let err = load_and_build_mtls(&tls_args, true, false, false)
        .err()
        .expect("api leaf must fail");
    assert!(err.contains("expected Scheduler"), "err={err}");

    // Valid scheduler leaf succeeds and builds reloader with region validator.
    let sched_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-1"),
    )
    .expect("sched id");
    let sched_leaf = auth
        .issue_leaf(&sched_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("sched leaf");
    write_svid_pem_files(&paths, &sched_leaf, &bundle).expect("write sched pems");
    let loaded = load_and_build_mtls(&tls_args, true, true, true).expect("valid scheduler mtls");
    assert!(loaded.log_connector.is_some());
    assert!(loaded.membership_connector.is_some());
    assert!(loaded.data_credentials.is_some());

    // Overwriting PEMs with a wrong-region scheduler leaf must fail reload cleanly.
    let wrong_region_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-east", "sched-1"),
    )
    .expect("wrong region id");
    let wrong_region_leaf = auth
        .issue_leaf(&wrong_region_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("wrong region leaf");
    write_svid_pem_files(&paths, &wrong_region_leaf, &bundle).expect("write wrong region pems");
    let reload_err = loaded
        .reloader
        .reload_now()
        .expect_err("wrong-region reload must fail closed");
    assert!(
        reload_err.to_string().contains("region"),
        "err={reload_err}"
    );
    assert_eq!(loaded.reloader.reloads_failed(), 1);
    assert_eq!(loaded.reloader.reloads_succeeded(), 0);
}

#[test]
fn parses_data_addr_flag_and_rejects_empty() {
    let default_cli = expect_run(&s(&["--listen=127.0.0.1:0", "--durability=memory"]));
    assert_eq!(default_cli.data_addr, None);

    let separate = expect_run(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--durability",
        "memory",
        "--data-addr",
        "127.0.0.1:7440",
    ]));
    assert_eq!(separate.data_addr.as_deref(), Some("127.0.0.1:7440"));

    let inline = expect_run(&s(&[
        "--listen=127.0.0.1:0",
        "--durability=memory",
        "--data-addr=10.0.0.9:7440",
    ]));
    assert_eq!(inline.data_addr.as_deref(), Some("10.0.0.9:7440"));

    for bad in ["", "   "] {
        let err = parse_args_from(&s(&[
            "--listen=127.0.0.1:0",
            "--durability=memory",
            "--data-addr",
            bad,
        ]))
        .expect_err("empty --data-addr must fail");
        assert!(err.contains("--data-addr"), "err={err}");
    }

    assert!(usage().contains("--data-addr"));
}
