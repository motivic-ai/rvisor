use super::*;

fn parse(args: &[&str]) -> Result<ParseAction, String> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    parse_args(&owned)
}

#[test]
fn parse_version_and_help() {
    assert_eq!(parse(&["-V"]).unwrap(), ParseAction::PrintVersion);
    assert_eq!(parse(&["--version"]).unwrap(), ParseAction::PrintVersion);
    assert_eq!(parse(&["-h"]).unwrap(), ParseAction::PrintHelp);
    assert_eq!(parse(&["--help"]).unwrap(), ParseAction::PrintHelp);
}

#[test]
fn parse_local_wal_defaults_and_rejects_raft_flags_without_node_id() {
    let ParseAction::Run(cli) = parse(&["--blob-dir", "/tmp/b", "--state-dir", "/tmp/s"]).unwrap()
    else {
        panic!("expected Run");
    };
    assert_eq!(cli.listen, "127.0.0.1:0");
    assert_eq!(cli.durability, DurabilityArg::Fdatasync);
    assert!(cli.raft.is_none());
    assert!(cli.tls.is_none());

    assert!(parse(&["--blob-dir", "/tmp/b"]).is_err());
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--raft-listen",
            "127.0.0.1:0"
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--durability",
            "memory"
        ])
        .is_err()
    );
}

#[test]
fn parse_raft_flags_peers_and_validations() {
    let ParseAction::Run(cli) = parse(&[
        "--blob-dir=/tmp/b",
        "--state-dir=/tmp/s",
        "--raft-node-id",
        "1",
        "--raft-listen=127.0.0.1:0",
        "--raft-addr-file",
        "/tmp/r1",
        "--raft-peer",
        "2=@/tmp/r2,@/tmp/c2",
        "--raft-peer=3=127.0.0.1:5003",
        "--raft-compact-every",
        "16",
        "--no-raft-lease-reads",
        "--durability",
        "buffered",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(cli.durability, DurabilityArg::Buffered);
    let raft = cli.raft.expect("raft config");
    assert_eq!(raft.node_id, 1);
    assert!(!raft.lease_reads);
    assert_eq!(raft.compact_every, 16);
    assert_eq!(raft.peers.len(), 2);
    assert_eq!(raft.peers[0].id, 2);
    assert_eq!(raft.peers[0].raft_addr, "@/tmp/r2");
    assert_eq!(raft.peers[0].client_addr.as_deref(), Some("@/tmp/c2"));
    assert_eq!(raft.peers[1].client_addr, None);

    // Raft mode without --state-dir and without explicit --durability memory fails closed.
    assert!(parse(&["--blob-dir", "/tmp/b", "--raft-node-id", "1"]).is_err());

    // Explicit --durability memory opt-in succeeds without --state-dir.
    let ParseAction::Run(mem_cli) = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--raft-node-id",
        "1",
        "--durability",
        "memory",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(mem_cli.durability, DurabilityArg::Memory);
    assert!(mem_cli.state_dir.is_none());

    // Duplicate peer ID rejected.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--raft-node-id",
            "1",
            "--raft-peer",
            "1=127.0.0.1:5001"
        ])
        .is_err()
    );
    // Zero node ID rejected.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--raft-node-id",
            "0"
        ])
        .is_err()
    );
    // Buffered durability without state-dir rejected.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--raft-node-id",
            "1",
            "--durability",
            "buffered"
        ])
        .is_err()
    );
    // Invalid lease margin rejected when lease reads enabled.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--raft-node-id",
            "1",
            "--raft-lease-margin-ms",
            "1"
        ])
        .is_err()
    );
}

#[test]
fn parse_tls_all_or_nothing_and_roles() {
    // Missing required TLS flags fails closed.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/c.pem"
        ])
        .is_err()
    );

    let ParseAction::Run(cli) = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/c.pem",
        "--tls-key",
        "/tmp/k.pem",
        "--tls-trust-bundle",
        "/tmp/ca.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-west-2",
        "--tls-cluster",
        "vol-0",
        "--tls-client-roles",
        "worker,log",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    let tls = cli.tls.expect("tls config");
    assert_eq!(tls.trust_domain, "rvisor.internal");
    assert_eq!(tls.region, "us-west-2");
    assert_eq!(tls.cluster.as_deref(), Some("vol-0"));
    assert_eq!(
        tls.client_roles,
        vec![SvidRoleKind::Worker, SvidRoleKind::Log]
    );
    assert_eq!(tls.reload_interval_ms, DEFAULT_SVID_RELOAD_INTERVAL_MS);

    // Explicit --tls-reload-interval-ms (including 0 to disable) parses cleanly.
    let ParseAction::Run(cli_reload) = parse(&[
        "--blob-dir",
        "/tmp/b",
        "--state-dir",
        "/tmp/s",
        "--tls-cert",
        "/tmp/c.pem",
        "--tls-key",
        "/tmp/k.pem",
        "--tls-trust-bundle",
        "/tmp/ca.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-west-2",
        "--tls-reload-interval-ms",
        "0",
    ])
    .unwrap() else {
        panic!("expected Run");
    };
    assert_eq!(cli_reload.tls.expect("tls").reload_interval_ms, 0);

    // --tls-reload-interval-ms alone fails closed without required TLS flags.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-reload-interval-ms",
            "100"
        ])
        .is_err()
    );

    // Bad role name rejected.
    assert!(
        parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/c.pem",
            "--tls-key",
            "/tmp/k.pem",
            "--tls-trust-bundle",
            "/tmp/ca.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-west-2",
            "--tls-client-roles",
            "unknown-role",
        ])
        .is_err()
    );
}
