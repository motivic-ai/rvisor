use super::*;

#[test]
fn parse_plaintext_defaults() {
    let ParseOutcome::Run(cli) =
        parse_args_from(["--listen", "127.0.0.1:0", "--state-dir", "/tmp/mem-state"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(cli.listen, "127.0.0.1:0".parse::<SocketAddr>().unwrap());
    assert_eq!(cli.state_dir.as_deref(), Some(Path::new("/tmp/mem-state")));
    assert_eq!(cli.durability, WalDurability::Fdatasync);
    assert_eq!(cli.node_id, 1);
    assert_eq!(
        cli.raft_listen,
        "127.0.0.1:0".parse::<SocketAddr>().unwrap()
    );
    assert!(cli.peers.is_empty());
    assert!(cli.raft_addr_file.is_none());
    assert!(cli.addr_file.is_none());
    assert!(cli.region.is_none());
    assert!(cli.tls.is_none());
}

#[test]
fn parse_uniform_flags_and_equals_syntax() {
    let ParseOutcome::Run(cli) = parse_args_from([
        "--listen=127.0.0.1:7100",
        "--state-dir=/var/lib/membership",
        "--durability=buffered",
        "--raft-node-id=2",
        "--raft-listen=127.0.0.1:7200",
        "--raft-peer=1=127.0.0.1:7201",
        "--raft-peer",
        "3=127.0.0.1:7203",
        "--raft-addr-file=/run/mem.raft.addr",
        "--addr-file=/run/mem.addr",
        "--region=us-east-1",
        "--tls-cert=/etc/svid/cert.pem",
        "--tls-key=/etc/svid/key.pem",
        "--tls-trust-bundle=/etc/svid/bundle.pem",
        "--tls-trust-domain=rvisor.internal",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(cli.listen, "127.0.0.1:7100".parse::<SocketAddr>().unwrap());
    assert_eq!(
        cli.state_dir.as_deref(),
        Some(Path::new("/var/lib/membership"))
    );
    assert_eq!(cli.durability, WalDurability::WriteOnly);
    assert_eq!(cli.node_id, 2);
    assert_eq!(cli.peers.len(), 2);
    assert_eq!(
        cli.raft_addr_file.as_deref(),
        Some(Path::new("/run/mem.raft.addr"))
    );
    assert_eq!(cli.addr_file.as_deref(), Some(Path::new("/run/mem.addr")));
    assert_eq!(cli.region.as_deref(), Some("us-east-1"));
    let tls = cli.tls.expect("expected TLS config");
    assert_eq!(tls.cert, PathBuf::from("/etc/svid/cert.pem"));
    assert_eq!(tls.key, PathBuf::from("/etc/svid/key.pem"));
    assert_eq!(tls.trust_bundle, PathBuf::from("/etc/svid/bundle.pem"));
    assert_eq!(tls.trust_domain, "rvisor.internal");
    assert_eq!(tls.region, "us-east-1");
}

#[test]
fn parse_legacy_aliases_node_id_peer_and_tls_region() {
    let ParseOutcome::Run(cli) = parse_args_from([
        "--listen",
        "127.0.0.1:7100",
        "--state-dir",
        "/var/lib/membership",
        "--node-id",
        "2",
        "--raft-listen",
        "127.0.0.1:7200",
        "--peer",
        "1=127.0.0.1:7201",
        "--peer",
        "3=127.0.0.1:7203",
        "--addr-file",
        "/run/mem.addr",
        "--tls-cert",
        "/etc/svid/cert.pem",
        "--tls-key",
        "/etc/svid/key.pem",
        "--tls-trust-bundle",
        "/etc/svid/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-east-1",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(cli.node_id, 2);
    assert_eq!(cli.peers.len(), 2);
    assert_eq!(cli.tls.as_ref().unwrap().region, "us-east-1");
}

#[test]
fn durability_memory_allows_omitting_state_dir() {
    let ParseOutcome::Run(cli) =
        parse_args_from(["--listen", "127.0.0.1:0", "--durability", "memory"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(cli.durability, WalDurability::InMemory);
    assert!(cli.state_dir.is_none());

    // Without --durability memory, omitting --state-dir fails.
    assert!(parse_args_from(["--listen", "127.0.0.1:0"]).is_err());
    assert!(parse_args_from(["--listen", "127.0.0.1:0", "--durability=buffered"]).is_err());
    assert!(parse_args_from(["--listen", "127.0.0.1:0", "--durability=bogus"]).is_err());
}

#[test]
fn reject_partial_tls_flags_and_conflicting_regions() {
    let err = parse_args_from([
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/cert.pem",
        "--tls-key",
        "/tmp/key.pem",
    ])
    .expect_err("partial TLS flags must fail");
    assert!(err.contains("partial TLS flags"), "unexpected error: {err}");

    let conflict = parse_args_from([
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/s",
        "--region",
        "us-east-1",
        "--tls-region",
        "eu-west-1",
    ])
    .expect_err("conflicting --region and --tls-region must fail");
    assert!(
        conflict.contains("conflicting --region"),
        "unexpected error: {conflict}"
    );
}

#[test]
fn reject_zero_node_id_and_bad_peers() {
    for flag in ["--raft-node-id", "--node-id"] {
        assert!(
            parse_args_from([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/s",
                flag,
                "0"
            ])
            .is_err()
        );
    }
    for flag in ["--raft-peer", "--peer"] {
        assert!(
            parse_args_from([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/s",
                flag,
                "not-a-peer",
            ])
            .is_err()
        );
        assert!(
            parse_args_from([
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "/tmp/s",
                flag,
                "2=127.0.0.1:7001",
                flag,
                "2=127.0.0.1:7002",
            ])
            .is_err()
        );
    }
}

#[test]
fn help_and_version_flags() {
    assert_eq!(parse_args_from(["-h"]), Ok(ParseOutcome::Help));
    assert_eq!(parse_args_from(["--help"]), Ok(ParseOutcome::Help));
    assert_eq!(parse_args_from(["-V"]), Ok(ParseOutcome::Version));
    assert_eq!(parse_args_from(["--version"]), Ok(ParseOutcome::Version));
    assert_eq!(
        version_string(),
        format!("rvisor-infra-membership {BINARY_VERSION_TAG}")
    );
    assert!(!usage().contains("M5"));
    assert!(!usage().contains("C0"));
    assert!(!usage().contains("C1"));
}
