use super::*;

fn parse_outcome(args: &[&str]) -> Result<CliParseOutcome, String> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    parse_args(&owned)
}

fn parse(args: &[&str]) -> Result<Option<CliArgs>, String> {
    match parse_outcome(args)? {
        CliParseOutcome::Help | CliParseOutcome::Version => Ok(None),
        CliParseOutcome::Run(cli) => Ok(Some(*cli)),
    }
}

#[test]
fn parse_args_version_and_help() {
    assert!(matches!(
        parse_outcome(&["-V"]),
        Ok(CliParseOutcome::Version)
    ));
    assert!(matches!(
        parse_outcome(&["--version"]),
        Ok(CliParseOutcome::Version)
    ));
    assert!(matches!(parse_outcome(&["-h"]), Ok(CliParseOutcome::Help)));
    assert!(matches!(
        parse_outcome(&["--help"]),
        Ok(CliParseOutcome::Help)
    ));
}

#[test]
fn raft_mode_requires_state_dir_or_explicit_memory_durability() {
    let err = parse(&["--node-id", "1"]).err().unwrap();
    assert!(err.contains("--state-dir"), "{err}");
    assert!(err.contains("--durability memory"), "{err}");

    let err = parse(&["--raft-node-id=1"]).err().unwrap();
    assert!(err.contains("--state-dir"), "{err}");
    assert!(err.contains("--durability memory"), "{err}");

    let mem = parse(&["--node-id", "1", "--durability", "memory"])
        .expect("explicit memory durability")
        .unwrap();
    assert_eq!(mem.durability, DurabilityMode::InMemory);
    assert_eq!(mem.raft.unwrap().node_id, 1);

    let inline = parse(&["--raft-node-id=1", "--durability=memory"])
        .expect("inline --raft-node-id and --durability")
        .unwrap();
    assert_eq!(inline.durability, DurabilityMode::InMemory);
    assert_eq!(inline.raft.unwrap().node_id, 1);

    let disk = parse(&["--raft-node-id=2", "--state-dir=/tmp/raft-state"])
        .expect("raft with state-dir defaults to fdatasync")
        .unwrap();
    assert_eq!(disk.durability, DurabilityMode::WalFdatasyncGroupCommit);
    assert_eq!(disk.raft.unwrap().node_id, 2);
}

#[test]
fn grant_keys_need_tls() {
    let err = parse(&["--data-grant-keys", "keys.txt"]).err().unwrap();
    assert!(err.contains("--data-grant-keys requires --tls-*"), "{err}");
}

#[test]
fn zero_reload_interval_disables_the_periodic_reload() {
    assert_eq!(reload_interval(0), None);
    assert_eq!(reload_interval(1), Some(Duration::from_millis(1)));
    assert_eq!(
        reload_interval(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        Some(Duration::from_millis(5_000))
    );
}

#[test]
fn raft_lease_flags_default_and_validation() {
    let cli = parse(&["--node-id", "1", "--durability", "memory"])
        .expect("default raft args")
        .unwrap();
    let raft = cli.raft.expect("raft config");
    assert!(raft.lease_reads);
    assert_eq!(raft.lease_margin_ms, DEFAULT_LEASE_MARGIN_MS);

    let cli = parse(&[
        "--node-id",
        "1",
        "--durability",
        "memory",
        "--no-raft-lease-reads",
    ])
    .expect("disable lease reads")
    .unwrap();
    assert!(!cli.raft.unwrap().lease_reads);

    let cli = parse(&[
        "--node-id",
        "1",
        "--durability",
        "memory",
        "--raft-lease-reads",
        "--raft-lease-margin-ms",
        "20",
    ])
    .expect("explicit lease margin")
    .unwrap();
    let raft = cli.raft.unwrap();
    assert!(raft.lease_reads);
    assert_eq!(raft.lease_margin_ms, 20);

    // Margin below MIN_LEASE_MARGIN_MS or >= DEFAULT_ELECTION_TIMEOUT_MIN_MS is rejected.
    assert!(
        parse(&[
            "--node-id",
            "1",
            "--durability",
            "memory",
            "--raft-lease-margin-ms",
            "1"
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--node-id",
            "1",
            "--durability",
            "memory",
            "--raft-lease-margin-ms",
            &DEFAULT_ELECTION_TIMEOUT_MIN_MS.to_string(),
        ])
        .is_err()
    );
    // Raft lease flags require --raft-node-id / --node-id.
    assert!(parse(&["--no-raft-lease-reads"]).is_err());
    assert!(parse(&["--raft-lease-margin-ms", "30"]).is_err());
}

#[test]
fn parse_args_raft_compact_bytes() {
    let def = parse(&[]).unwrap().unwrap();
    assert_eq!(def.raft_compact_bytes, DEFAULT_RAFT_COMPACT_BYTES);

    let disabled = parse(&["--raft-compact-bytes", "0"]).unwrap().unwrap();
    assert_eq!(disabled.raft_compact_bytes, 0);

    let custom = parse(&["--raft-compact-bytes=1048576"]).unwrap().unwrap();
    assert_eq!(custom.raft_compact_bytes, 1_048_576);

    let bad = parse(&["--raft-compact-bytes", "not-a-number"]);
    assert!(bad.is_err());
}

#[test]
fn parse_args_raft_max_snapshot_bytes() {
    let def = parse(&[]).unwrap().unwrap();
    assert_eq!(def.raft_max_snapshot_bytes, DEFAULT_RAFT_MAX_SNAPSHOT_BYTES);

    let custom = parse(&["--raft-max-snapshot-bytes", "268435456"])
        .unwrap()
        .unwrap();
    assert_eq!(custom.raft_max_snapshot_bytes, 256 * 1024 * 1024);

    let inline = parse(&["--raft-max-snapshot-bytes=4194304"])
        .unwrap()
        .unwrap();
    assert_eq!(inline.raft_max_snapshot_bytes, 4 * 1024 * 1024);

    let zero = parse(&["--raft-max-snapshot-bytes", "0"]);
    assert!(zero.is_err());

    let bad = parse(&["--raft-max-snapshot-bytes", "not-a-number"]);
    assert!(bad.is_err());
}

#[test]
fn parse_args_tls_defaults_and_overrides() {
    let def = parse(&[]).unwrap().unwrap();
    assert!(def.tls.is_none());

    let cli = parse(&[
        "--region",
        "us-west",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key=/tmp/key.pem",
        "--tls-trust-bundle",
        "/tmp/ca.pem",
        "--tls-trust-domain=rvisor.test",
    ])
    .expect("valid minimal tls args")
    .unwrap();
    let tls = cli.tls.expect("tls args");
    assert_eq!(tls.cert_path, PathBuf::from("/tmp/cert.pem"));
    assert_eq!(tls.key_path, PathBuf::from("/tmp/key.pem"));
    assert_eq!(tls.trust_bundle_path, PathBuf::from("/tmp/ca.pem"));
    assert_eq!(tls.trust_domain, "rvisor.test");
    assert_eq!(tls.region, "us-west");
    assert_eq!(tls.shard, DEFAULT_DATA_SVID_SHARD);
    assert_eq!(tls.server_name, DEFAULT_TLS_SERVER_NAME);
    assert_eq!(tls.client_roles.as_slice(), &DEFAULT_DATA_CLIENT_ROLES);
    assert_eq!(tls.reload_interval_ms, DEFAULT_SVID_RELOAD_INTERVAL_MS);

    let custom = parse(&[
        "--region",
        "us-west",
        "--tls-cert",
        "c.pem",
        "--tls-key",
        "k.pem",
        "--tls-trust-bundle",
        "ca.pem",
        "--tls-trust-domain",
        "rvisor.prod",
        "--tls-region=eu-west",
        "--tls-shard=custom-data",
        "--tls-server-name=data.prod.internal",
        "--tls-client-roles=worker,log",
        "--tls-reload-interval-ms=250",
    ])
    .expect("valid custom tls args")
    .unwrap();
    let tls = custom.tls.expect("custom tls args");
    assert_eq!(tls.region, "eu-west");
    assert_eq!(tls.shard, "custom-data");
    assert_eq!(tls.server_name, "data.prod.internal");
    assert_eq!(
        tls.client_roles,
        vec![SvidRoleKind::Worker, SvidRoleKind::Log]
    );
    assert_eq!(tls.reload_interval_ms, 250);

    let disabled = parse(&[
        "--tls-cert",
        "c.pem",
        "--tls-key",
        "k.pem",
        "--tls-trust-bundle",
        "ca.pem",
        "--tls-trust-domain",
        "rvisor.prod",
        "--tls-reload-interval-ms",
        "0",
    ])
    .expect("valid zero reload interval")
    .unwrap();
    assert_eq!(disabled.tls.expect("tls args").reload_interval_ms, 0);
}

#[test]
fn parse_args_tls_fail_closed_validation() {
    // Partial TLS flags must be rejected.
    assert!(parse(&["--tls-cert", "c.pem"]).is_err());
    assert!(parse(&["--tls-trust-domain", "rvisor.test"]).is_err());
    assert!(parse(&["--tls-client-roles", "worker"]).is_err());
    assert!(parse(&["--tls-reload-interval-ms", "250"]).is_err());
    assert!(
        parse(&[
            "--tls-cert",
            "c.pem",
            "--tls-key",
            "k.pem",
            "--tls-trust-bundle",
            "ca.pem",
        ])
        .is_err()
    );

    let base = [
        "--tls-cert",
        "c.pem",
        "--tls-key",
        "k.pem",
        "--tls-trust-bundle",
        "ca.pem",
        "--tls-trust-domain",
        "rvisor.test",
    ];

    // Empty trust domain / region / shard
    assert!(
        parse(&[
            "--tls-cert",
            "c.pem",
            "--tls-key",
            "k.pem",
            "--tls-trust-bundle",
            "ca.pem",
            "--tls-trust-domain",
            "   ",
        ])
        .is_err()
    );
    assert!(
        parse(&[
            base[0],
            base[1],
            base[2],
            base[3],
            base[4],
            base[5],
            base[6],
            base[7],
            "--tls-region",
            ""
        ])
        .is_err()
    );
    assert!(
        parse(&[
            base[0],
            base[1],
            base[2],
            base[3],
            base[4],
            base[5],
            base[6],
            base[7],
            "--tls-shard",
            ""
        ])
        .is_err()
    );

    // Invalid SNI / client roles
    assert!(
        parse(&[
            base[0],
            base[1],
            base[2],
            base[3],
            base[4],
            base[5],
            base[6],
            base[7],
            "--tls-server-name",
            "bad host!"
        ])
        .is_err()
    );
    assert!(
        parse(&[
            base[0],
            base[1],
            base[2],
            base[3],
            base[4],
            base[5],
            base[6],
            base[7],
            "--tls-client-roles",
            "worker,bogus"
        ])
        .is_err()
    );

    for bad in ["not-a-number", "-1"] {
        let mut args = base.to_vec();
        args.extend(["--tls-reload-interval-ms", bad]);
        assert!(parse(&args).is_err());
    }

    // Unix listen socket + TLS rejected
    assert!(
        parse(&[
            base[0],
            base[1],
            base[2],
            base[3],
            base[4],
            base[5],
            base[6],
            base[7],
            "--listen",
            "unix:///tmp/data.sock"
        ])
        .is_err()
    );

    // Unix remote-region + TLS rejected
    assert!(
        parse(&[
            base[0],
            base[1],
            base[2],
            base[3],
            base[4],
            base[5],
            base[6],
            base[7],
            "--remote-region",
            "eu-west=unix:///tmp/eu.sock"
        ])
        .is_err()
    );
}

#[test]
fn parse_args_encryption_key_file() {
    let def = parse(&[]).unwrap().unwrap();
    assert!(def.encryption_key_file.is_none());

    let space = parse(&["--encryption-key-file", "/etc/rvisor/data.keys"])
        .expect("valid --encryption-key-file")
        .unwrap();
    assert_eq!(
        space.encryption_key_file,
        Some(PathBuf::from("/etc/rvisor/data.keys"))
    );

    let eq = parse(&["--encryption-key-file=/var/run/rvisor/keys"])
        .expect("valid inline --encryption-key-file")
        .unwrap();
    assert_eq!(
        eq.encryption_key_file,
        Some(PathBuf::from("/var/run/rvisor/keys"))
    );

    let err = parse(&["--encryption-key-file", ""]).err().unwrap();
    assert!(
        err.contains("--encryption-key-file must not be empty"),
        "{err}"
    );
}
