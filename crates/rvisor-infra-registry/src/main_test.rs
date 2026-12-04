use super::*;

fn parse(args: &[&str]) -> Result<CliArgs, String> {
    parse_args(args.iter().map(|s| (*s).to_owned()))
}

#[test]
fn parse_minimal_args_keeps_replication_disabled() {
    let parsed = parse(&["--blob-dir", "/tmp/blobs", "--state-dir", "/tmp/state"]).unwrap();
    assert_eq!(parsed.listen, "127.0.0.1:0");
    assert_eq!(parsed.blob_dir, Some(PathBuf::from("/tmp/blobs")));
    assert_eq!(parsed.state_dir, PathBuf::from("/tmp/state"));
    assert_eq!(parsed.max_connections, DEFAULT_MAX_CONNECTIONS);
    assert!(!parsed.gc_config.verify_index_blobs);
    assert!(parsed.build_trust_keys.is_empty());
    assert!(parsed.s3.is_none());
    assert!(parsed.region.is_none());
    assert!(parsed.replication_topology.groups().is_empty());
    assert!(parsed.peer_blob_dirs.is_empty());
}

#[test]
fn parse_region_ungrouped_succeeds() {
    let parsed = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--region",
        "ap-south-1",
    ])
    .unwrap();
    assert_eq!(parsed.region.as_deref(), Some("ap-south-1"));
    assert!(parsed.replication_topology.groups().is_empty());
    assert!(parsed.peer_blob_dirs.is_empty());
}

#[test]
fn parse_region_with_groups_and_peers() {
    let parsed = parse(&[
        "--blob-dir",
        "/tmp/us-east-1",
        "--state-dir",
        "/tmp/state",
        "--region",
        "us-east-1",
        "--replication-group",
        "us=us-east-1,us-west-2",
        "--replication-group",
        "eu=eu-west-1,eu-central-1",
        "--peer-blob-dir",
        "us-west-2=/tmp/us-west-2",
        "--peer-blob-dir",
        "eu-west-1=/tmp/eu-west-1",
    ])
    .unwrap();
    assert_eq!(parsed.region.as_deref(), Some("us-east-1"));
    assert_eq!(
        parsed.replication_topology.peers_of("us-east-1"),
        vec!["us-west-2".to_owned()]
    );
    assert_eq!(
        parsed.replication_topology.group_of("eu-central-1"),
        Some("eu")
    );
    assert_eq!(
        parsed.peer_blob_dirs.get("us-west-2"),
        Some(&PathBuf::from("/tmp/us-west-2"))
    );
    assert_eq!(
        parsed.peer_blob_dirs.get("eu-west-1"),
        Some(&PathBuf::from("/tmp/eu-west-1"))
    );
}

#[test]
fn parse_rejects_invalid_replication_flag_combinations() {
    // --peer-blob-dir without --region
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--peer-blob-dir",
        "us-west-2=/tmp/peer",
    ])
    .err()
    .expect("should reject --peer-blob-dir without --region");
    assert!(err.contains("--region"), "err={err}");

    // --replication-group without --region
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--replication-group",
        "us=us-east-1,us-west-2",
    ])
    .err()
    .expect("should reject --replication-group without --region");
    assert!(err.contains("--region"), "err={err}");

    // Empty --region
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--region",
        "",
    ])
    .err()
    .expect("should reject empty --region");
    assert!(err.contains("--region"), "err={err}");

    // Duplicate --peer-blob-dir
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--region",
        "us-east-1",
        "--peer-blob-dir",
        "us-west-2=/tmp/a",
        "--peer-blob-dir",
        "us-west-2=/tmp/b",
    ])
    .err()
    .expect("should reject duplicate peer");
    assert!(err.contains("duplicate"), "err={err}");

    // Self peer
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--region",
        "us-east-1",
        "--peer-blob-dir",
        "us-east-1=/tmp/self",
    ])
    .err()
    .expect("should reject self peer");
    assert!(err.contains("local region"), "err={err}");

    // Malformed --peer-blob-dir (no '=', empty region, empty dir)
    for bad in ["us-west-2", "=dir", "us-west-2="] {
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--peer-blob-dir",
            bad,
        ])
        .err()
        .unwrap_or_else(|| panic!("should reject malformed --peer-blob-dir '{bad}'"));
        assert!(err.contains("--peer-blob-dir"), "bad={bad} err={err}");
    }

    // Malformed --replication-group (no '=', empty group, empty region, duplicate region)
    for bad in [
        "us",
        "=us-east-1,us-west-2",
        "us=",
        "us=us-east-1,",
        "us=us-east-1,us-east-1",
    ] {
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--replication-group",
            bad,
        ])
        .err()
        .unwrap_or_else(|| panic!("should reject malformed --replication-group '{bad}'"));
        assert!(err.contains("--replication-group"), "bad={bad} err={err}");
    }

    // Duplicate region across two groups
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--region",
        "us-east-1",
        "--replication-group",
        "g1=us-east-1,us-west-2",
        "--replication-group",
        "g2=us-west-2,eu-west-1",
        "--peer-blob-dir",
        "us-west-2=/tmp/peer",
    ])
    .err()
    .expect("should reject duplicate region across groups");
    assert!(err.contains("already assigned"), "err={err}");

    // Missing --peer-blob-dir for same-group peer
    let err = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--region",
        "us-east-1",
        "--replication-group",
        "us=us-east-1,us-west-2",
    ])
    .err()
    .expect("should reject missing same-group peer dir");
    assert!(err.contains("us-west-2"), "err={err}");
}

#[test]
fn parse_volume_addr_repeatable_and_max_volume_roots() {
    let parsed = parse(&[
        "--blob-dir",
        "/tmp/blobs",
        "--state-dir",
        "/tmp/state",
        "--volume-addr",
        "127.0.0.1:7001",
        "--volume-addr",
        "unix:///tmp/vol.sock",
        "--max-volume-roots",
        "1234",
    ])
    .unwrap();
    assert_eq!(
        parsed.volume_addrs,
        vec!["127.0.0.1:7001", "unix:///tmp/vol.sock"]
    );
    assert_eq!(parsed.max_volume_roots, 1234);
}

#[test]
fn parse_volume_defaults_and_rejects_invalid() {
    let defaults = parse(&["--blob-dir", "/tmp/b", "--state-dir", "/tmp/s"]).unwrap();
    assert!(defaults.volume_addrs.is_empty());
    assert_eq!(
        defaults.max_volume_roots,
        VolumeServiceRootSource::DEFAULT_MAX_TOTAL
    );

    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--max-volume-roots",
            "0",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--max-volume-roots",
            "not-a-number",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--volume-addr",
            "   ",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--volume-addr",
            " 127.0.0.1:7001",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--volume-addr",
            "127.0.0.1:7001 ",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--max-volume-roots",
            "128",
        ])
        .is_err()
    );
    for bad in [
        "127.0.0.1:7001,",
        ",127.0.0.1:7001",
        "127.0.0.1:7001, 127.0.0.1:7002",
    ] {
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                bad,
            ])
            .is_err(),
            "should reject malformed --volume-addr {bad:?}"
        );
    }
}

#[test]
fn parse_tls_flags_valid_and_fail_closed() {
    // Valid full mTLS flags + comma-separated Raft volume shard + explicit roles/cluster/SNI.
    let parsed = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--volume-addr",
        "127.0.0.1:7001,127.0.0.1:7002,127.0.0.1:7003",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-client-roles",
        "worker,api",
        "--tls-volume-cluster",
        "vol-shard-0",
        "--tls-volume-server-name",
        "volume.rvisor.internal",
    ])
    .unwrap();
    let tls = parsed.tls.expect("tls configured");
    assert_eq!(tls.trust_domain, "rvisor.test");
    assert_eq!(tls.region, "us-east-1");
    assert_eq!(
        tls.client_roles,
        vec![SvidRoleKind::Worker, SvidRoleKind::Api]
    );
    assert_eq!(tls.volume_cluster.as_deref(), Some("vol-shard-0"));
    assert_eq!(
        tls.volume_server_name,
        ServerName::try_from("volume.rvisor.internal").unwrap()
    );

    // Valid minimal mTLS flags apply default client roles and volume SNI.
    let minimal = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
    ])
    .unwrap();
    let minimal_tls = minimal.tls.expect("minimal tls");
    assert_eq!(minimal_tls.client_roles, DEFAULT_REGISTRY_CLIENT_ROLES);
    assert!(minimal_tls.volume_cluster.is_none());

    // Partial --tls-* flags fail closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
    ])
    .err()
    .expect("partial tls must fail");
    assert!(err.contains("all-or-nothing"), "err={err}");

    // --tls-volume-cluster without --volume-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-volume-cluster",
        "vol-0",
    ])
    .err()
    .expect("--tls-volume-cluster without --volume-addr must fail");
    assert!(err.contains("--volume-addr"), "err={err}");

    // --tls-* combined with unix:// --volume-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--volume-addr",
        "unix:///tmp/vol.sock",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
    ])
    .err()
    .expect("tls with unix volume-addr must fail");
    assert!(err.contains("unix"), "err={err}");

    // Unknown --tls-client-roles rejected.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-client-roles",
        "worker,unknown_role",
    ])
    .err()
    .expect("unknown client role must fail");
    assert!(err.contains("--tls-client-roles"), "err={err}");

    // Valid --tls-data-shard and --tls-data-server-name with --data-addr.
    let data_tls = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--data-addr",
        "127.0.0.1:7100",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-data-shard",
        "data-custom",
        "--tls-data-server-name",
        "data.rvisor.internal",
    ])
    .unwrap()
    .tls
    .expect("data tls configured");
    assert_eq!(data_tls.data_shard, "data-custom");
    assert_eq!(
        data_tls.data_server_name,
        ServerName::try_from("data.rvisor.internal").unwrap()
    );

    // Minimal mTLS defaults data shard, server name, and PEM reload interval.
    assert_eq!(minimal_tls.data_shard, DEFAULT_DATA_SVID_SHARD);
    assert_eq!(
        minimal_tls.data_server_name,
        ServerName::try_from(DEFAULT_DATA_TLS_SERVER_NAME).unwrap()
    );
    assert_eq!(
        minimal_tls.reload_interval_ms,
        DEFAULT_SVID_RELOAD_INTERVAL_MS
    );

    // Explicit --tls-reload-interval-ms (including 0 to disable) parses cleanly.
    let reload_tls = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-reload-interval-ms",
        "0",
    ])
    .unwrap()
    .tls
    .expect("tls configured");
    assert_eq!(reload_tls.reload_interval_ms, 0);

    // --tls-reload-interval-ms alone triggers all-or-nothing TLS validation.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-reload-interval-ms",
        "250",
    ])
    .err()
    .expect("partial tls with --tls-reload-interval-ms must fail");
    assert!(err.contains("all-or-nothing"), "err={err}");

    // --tls-data-shard without --data-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-data-shard",
        "data",
    ])
    .err()
    .expect("--tls-data-shard without --data-addr must fail");
    assert!(err.contains("--data-addr"), "err={err}");

    // --tls-* combined with unix:// --data-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--data-addr",
        "unix:///tmp/data.sock",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
    ])
    .err()
    .expect("tls with unix data-addr must fail");
    assert!(err.contains("unix"), "err={err}");

    // --tls-data-shard alone triggers all-or-nothing TLS validation.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--data-addr",
        "127.0.0.1:7100",
        "--tls-data-shard",
        "data",
    ])
    .err()
    .expect("partial tls with --tls-data-shard must fail");
    assert!(err.contains("all-or-nothing"), "err={err}");
}

#[test]
fn parse_tls_log_flags_valid_and_fail_closed() {
    // Valid --tls-log-shard and --tls-log-server-name with --log-addr and full TLS flags.
    let parsed = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "127.0.0.1:7200",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-log-shard",
        "shard-0",
        "--tls-log-server-name",
        "log-custom.rvisor.internal",
    ])
    .unwrap();
    let tls = parsed.tls.expect("log tls configured");
    assert_eq!(tls.log_shard.as_deref(), Some("shard-0"));
    assert_eq!(tls.log_server_name, "log-custom.rvisor.internal");

    // Minimal mTLS defaults log_shard to None and log_server_name to DEFAULT_LOG_TLS_SERVER_NAME.
    let minimal = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "127.0.0.1:7200",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
    ])
    .unwrap();
    let minimal_tls = minimal.tls.expect("minimal log tls");
    assert!(minimal_tls.log_shard.is_none());
    assert_eq!(minimal_tls.log_server_name, DEFAULT_LOG_TLS_SERVER_NAME);

    // --tls-log-shard alone triggers all-or-nothing TLS validation.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "127.0.0.1:7200",
        "--tls-log-shard",
        "shard-0",
    ])
    .err()
    .expect("partial tls with --tls-log-shard must fail");
    assert!(err.contains("all-or-nothing"), "err={err}");

    // --tls-log-server-name alone triggers all-or-nothing TLS validation.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "127.0.0.1:7200",
        "--tls-log-server-name",
        "log.rvisor.internal",
    ])
    .err()
    .expect("partial tls with --tls-log-server-name must fail");
    assert!(err.contains("all-or-nothing"), "err={err}");

    // --tls-log-shard without --log-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-log-shard",
        "shard-0",
    ])
    .err()
    .expect("--tls-log-shard without --log-addr must fail");
    assert!(err.contains("--log-addr"), "err={err}");

    // --tls-log-server-name without --log-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-log-server-name",
        "log.rvisor.internal",
    ])
    .err()
    .expect("--tls-log-server-name without --log-addr must fail");
    assert!(err.contains("--log-addr"), "err={err}");

    // Empty --tls-log-shard rejected.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "127.0.0.1:7200",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-log-shard",
        "",
    ])
    .err()
    .expect("empty --tls-log-shard must fail");
    assert!(err.contains("--tls-log-shard"), "err={err}");

    // Empty --tls-log-server-name rejected.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "127.0.0.1:7200",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
        "--tls-log-server-name",
        "",
    ])
    .err()
    .expect("empty --tls-log-server-name must fail");
    assert!(err.contains("--tls-log-server-name"), "err={err}");

    // --tls-* combined with unix:// --log-addr fails closed.
    let err = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--log-addr",
        "unix:///tmp/log.sock",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/bundle.pem",
        "--tls-trust-domain",
        "rvisor.test",
        "--tls-region",
        "us-east-1",
    ])
    .err()
    .expect("tls with unix log-addr must fail");
    assert!(err.contains("unix"), "err={err}");
}

#[test]
fn parse_equals_syntax_and_hardening_flags() {
    let parsed = parse(&[
        "--listen=127.0.0.1:9001",
        "--blob-dir=/tmp/blobs",
        "--state-dir=/tmp/state",
        "--max-connections=64",
        "--build-trust-keys=/tmp/keys1.txt",
        "--build-trust-keys",
        "/tmp/keys-dir",
        "--verify-index-blobs",
    ])
    .unwrap();
    assert_eq!(parsed.listen, "127.0.0.1:9001");
    assert_eq!(parsed.blob_dir, Some(PathBuf::from("/tmp/blobs")));
    assert_eq!(parsed.state_dir, PathBuf::from("/tmp/state"));
    assert_eq!(parsed.max_connections, 64);
    assert_eq!(
        parsed.build_trust_keys,
        vec![
            PathBuf::from("/tmp/keys1.txt"),
            PathBuf::from("/tmp/keys-dir")
        ]
    );
    assert!(parsed.gc_config.verify_index_blobs);

    let parsed_false = parse(&[
        "--blob-dir=/tmp/blobs",
        "--state-dir=/tmp/state",
        "--verify-index-blobs=false",
    ])
    .unwrap();
    assert!(!parsed_false.gc_config.verify_index_blobs);

    assert!(
        parse(&[
            "--blob-dir=/tmp/blobs",
            "--state-dir=/tmp/state",
            "--max-connections=0",
        ])
        .is_err()
    );
}

#[test]
fn parse_s3_flags_and_rejects_cli_secret_flags() {
    let parsed = parse(&[
        "--state-dir=/tmp/state",
        "--s3-endpoint=https://s3.us-east-1.amazonaws.com",
        "--s3-bucket=rvisor-blobs",
        "--s3-region=us-east-1",
        "--s3-prefix=prod",
        "--s3-credentials-file=/tmp/s3.creds",
    ])
    .unwrap();
    assert!(parsed.blob_dir.is_none());
    let s3 = parsed.s3.expect("s3 args");
    assert_eq!(s3.endpoint, "https://s3.us-east-1.amazonaws.com");
    assert_eq!(s3.bucket, "rvisor-blobs");
    assert_eq!(s3.region, "us-east-1");
    assert_eq!(s3.prefix.as_deref(), Some("prod"));
    assert_eq!(s3.credentials_file, Some(PathBuf::from("/tmp/s3.creds")));

    // Mutually exclusive with --blob-dir.
    assert!(
        parse(&[
            "--blob-dir=/tmp/blobs",
            "--state-dir=/tmp/state",
            "--s3-endpoint=http://127.0.0.1:9000",
            "--s3-bucket=b",
            "--s3-region=us-east-1",
        ])
        .is_err()
    );

    // Secret CLI argv flags must never be accepted.
    assert!(
        parse(&[
            "--state-dir=/tmp/state",
            "--s3-endpoint=http://127.0.0.1:9000",
            "--s3-bucket=b",
            "--s3-region=us-east-1",
            "--s3-access-key=AKIA",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--state-dir=/tmp/state",
            "--s3-endpoint=http://127.0.0.1:9000",
            "--s3-bucket=b",
            "--s3-region=us-east-1",
            "--s3-secret-key=SECRET",
        ])
        .is_err()
    );
}

#[test]
fn load_build_trust_store_supports_file_and_dir_and_fails_closed() {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("rvisor-reg-trust-keys-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let key_a_hex = "11".repeat(32);
    let key_b_hex = "22".repeat(32);
    let file_path = dir.join("keys.txt");
    fs::write(&file_path, format!("# comment\nkey-a={key_a_hex}\n")).unwrap();

    let subdir = dir.join("keydir");
    fs::create_dir_all(&subdir).unwrap();
    fs::write(subdir.join("key-b.pub"), format!("{key_b_hex}\n")).unwrap();

    let store = load_build_trust_store(&[file_path.clone(), subdir.clone()]).unwrap();
    assert_eq!(store.get_key("key-a"), Some(&[0x11u8; 32]));
    assert_eq!(store.get_key("key-b"), Some(&[0x22u8; 32]));

    // Duplicate key_id across files or lines must fail closed instead of overwriting.
    let dup_file = dir.join("dup.txt");
    fs::write(&dup_file, format!("key-a={key_a_hex}\nkey-a={key_b_hex}\n")).unwrap();
    assert!(load_build_trust_store(&[dup_file]).is_err());
    assert!(load_build_trust_store(&[file_path.clone(), file_path]).is_err());

    let empty_file = dir.join("empty.txt");
    fs::write(&empty_file, "# only comments\n\n").unwrap();
    assert!(load_build_trust_store(&[empty_file]).is_err());

    let creds_file = dir.join("s3.creds");
    fs::write(
        &creds_file,
        "# s3 creds\nAWS_ACCESS_KEY_ID=AKIA_TEST\nAWS_SECRET_ACCESS_KEY=SECRET_TEST\n",
    )
    .unwrap();
    let (ak, sk, tok) = load_s3_credentials(Some(&creds_file)).unwrap();
    assert_eq!(ak, "AKIA_TEST");
    assert_eq!(sk, "SECRET_TEST");
    assert_eq!(tok, None);

    let _ = fs::remove_dir_all(&dir);
}
