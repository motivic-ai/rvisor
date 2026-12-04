use super::*;

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn parse_plaintext_args() {
    let parsed = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--shard-id",
        "7",
        "--sync-mode",
        "buffered",
        "--leader-term",
        "4",
    ]))
    .expect("parse plaintext");

    assert_eq!(
        parsed,
        ParseAction::Run(Box::new(CliArgs {
            listen: "127.0.0.1:0".into(),
            state_dir: PathBuf::from("/tmp/log-state"),
            addr_file: None,
            shard_id: 7,
            sync_mode: SyncMode::Buffered,
            leader_term: LeaderTerm(4),
            tls: None,
            raft: None,
        }))
    );
}

#[test]
fn parse_tls_args_defaults_shard_from_shard_id() {
    let parsed = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--shard-id",
        "3",
        "--tls-cert",
        "/etc/rvisor/log.crt",
        "--tls-key",
        "/etc/rvisor/log.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-east-1",
    ]))
    .expect("parse tls");

    assert_eq!(
        parsed,
        ParseAction::Run(Box::new(CliArgs {
            listen: "127.0.0.1:0".into(),
            state_dir: PathBuf::from("/tmp/log-state"),
            addr_file: None,
            shard_id: 3,
            sync_mode: SyncMode::Always,
            leader_term: LeaderTerm(1),
            tls: Some(TlsCliArgs {
                cert_path: PathBuf::from("/etc/rvisor/log.crt"),
                key_path: PathBuf::from("/etc/rvisor/log.key"),
                trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                trust_domain: "rvisor.internal".into(),
                region: "us-east-1".into(),
                shard: "shard-3".into(),
            }),
            raft: None,
        }))
    );
}

#[test]
fn parse_tls_args_with_explicit_shard() {
    let parsed = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--shard-id",
        "3",
        "--tls-cert",
        "/etc/rvisor/log.crt",
        "--tls-key",
        "/etc/rvisor/log.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-east-1",
        "--tls-shard",
        "custom-shard",
    ]))
    .expect("parse tls with explicit shard");

    match parsed {
        ParseAction::Run(cli) => {
            assert_eq!(cli.tls.expect("tls").shard, "custom-shard");
        }
        ParseAction::PrintHelp | ParseAction::PrintVersion => panic!("unexpected help/version"),
    }
}

#[test]
fn parse_rejects_partial_tls_flags() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--tls-cert",
        "/etc/rvisor/log.crt",
        "--tls-key",
        "/etc/rvisor/log.key",
    ]))
    .expect_err("partial tls flags must fail closed");
    assert!(err.contains("partial TLS configuration"), "err={err}");
}

#[test]
fn parse_rejects_tls_shard_without_tls_flags() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--tls-shard",
        "shard-0",
    ]))
    .expect_err("--tls-shard without --tls-* must fail closed");
    assert!(err.contains("--tls-shard requires"), "err={err}");
}

#[test]
fn parse_help_and_version_flags() {
    assert_eq!(parse_args_from(&s(&["-h"])), Ok(ParseAction::PrintHelp));
    assert_eq!(parse_args_from(&s(&["--help"])), Ok(ParseAction::PrintHelp));
    assert_eq!(parse_args_from(&s(&["-V"])), Ok(ParseAction::PrintVersion));
    assert_eq!(
        parse_args_from(&s(&["--version"])),
        Ok(ParseAction::PrintVersion)
    );
    assert_eq!(
        version_string(),
        format!("rvisor-infra-log {BINARY_VERSION_TAG}")
    );
}

#[test]
fn parse_equals_syntax_for_all_value_flags() {
    let parsed = parse_args_from(&s(&[
        "--listen=127.0.0.1:0",
        "--state-dir=/tmp/log-state",
        "--addr-file=/tmp/log.addr",
        "--shard-id=5",
        "--sync-mode=buffered",
        "--leader-term=9",
    ]))
    .expect("parse --flag=value syntax");
    assert_eq!(
        parsed,
        ParseAction::Run(Box::new(CliArgs {
            listen: "127.0.0.1:0".into(),
            state_dir: PathBuf::from("/tmp/log-state"),
            addr_file: Some(PathBuf::from("/tmp/log.addr")),
            shard_id: 5,
            sync_mode: SyncMode::Buffered,
            leader_term: LeaderTerm(9),
            tls: None,
            raft: None,
        }))
    );
}

#[test]
fn parse_raft_args_with_optional_rpc_addrs_and_tls() {
    let parsed = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:8001",
        "--state-dir",
        "/tmp/log-raft-1",
        "--shard-id",
        "2",
        "--raft-node-id",
        "1",
        "--raft-listen",
        "127.0.0.1:7001",
        "--raft-peer",
        "1=127.0.0.1:7001=127.0.0.1:8001",
        "--raft-peer=2=127.0.0.1:7002=127.0.0.1:8002",
        "--raft-peer",
        "3=127.0.0.1:7003",
        "--raft-addr-file",
        "/tmp/raft.addr",
        "--tls-cert",
        "/etc/rvisor/log.crt",
        "--tls-key",
        "/etc/rvisor/log.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-west",
    ]))
    .expect("parse raft + tls args");

    let ParseAction::Run(cli) = parsed else {
        panic!("expected Run");
    };
    let raft = cli.raft.expect("raft config");
    assert_eq!(raft.node_id, 1);
    assert_eq!(raft.listen, "127.0.0.1:7001".parse::<SocketAddr>().unwrap());
    assert_eq!(raft.addr_file, Some(PathBuf::from("/tmp/raft.addr")));
    assert_eq!(
        raft.peers,
        vec![
            RaftPeerCliArg {
                node_id: 1,
                raft_addr: "127.0.0.1:7001".parse().unwrap(),
                rpc_addr: Some("127.0.0.1:8001".parse().unwrap()),
            },
            RaftPeerCliArg {
                node_id: 2,
                raft_addr: "127.0.0.1:7002".parse().unwrap(),
                rpc_addr: Some("127.0.0.1:8002".parse().unwrap()),
            },
            RaftPeerCliArg {
                node_id: 3,
                raft_addr: "127.0.0.1:7003".parse().unwrap(),
                rpc_addr: None,
            },
        ]
    );
    let tls = cli.tls.expect("tls config");
    assert_eq!(tls.shard, "shard-2");
}

#[test]
fn parse_rejects_partial_raft_flags() {
    for (name, extra) in [
        ("node_id_only", vec!["--raft-node-id", "1"]),
        ("listen_only", vec!["--raft-listen", "127.0.0.1:7001"]),
        ("peer_only", vec!["--raft-peer", "1=127.0.0.1:7001"]),
        ("addr_file_only", vec!["--raft-addr-file", "/tmp/raft.addr"]),
        (
            "missing_peers",
            vec!["--raft-node-id", "1", "--raft-listen", "127.0.0.1:7001"],
        ),
        (
            "missing_listen",
            vec!["--raft-node-id", "1", "--raft-peer", "1=127.0.0.1:7001"],
        ),
        (
            "missing_node_id",
            vec![
                "--raft-listen",
                "127.0.0.1:7001",
                "--raft-peer",
                "1=127.0.0.1:7001",
            ],
        ),
    ] {
        let mut argv = vec!["--listen", "127.0.0.1:0", "--state-dir", "/tmp/log-state"];
        argv.extend(extra);
        let err = parse_args_from(&s(&argv)).expect_err(&format!(
            "case {name} must fail closed on partial raft flags"
        ));
        assert!(
            err.contains("partial Raft configuration"),
            "case {name}: err={err}"
        );
    }
}

#[test]
fn parse_rejects_raft_node_id_zero_and_peer_id_zero() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--raft-node-id",
        "0",
        "--raft-listen",
        "127.0.0.1:7001",
        "--raft-peer",
        "1=127.0.0.1:7001",
    ]))
    .expect_err("node id 0 must fail");
    assert!(err.contains("must be >= 1"), "err={err}");

    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--raft-node-id",
        "1",
        "--raft-listen",
        "127.0.0.1:7001",
        "--raft-peer",
        "0=127.0.0.1:7001",
    ]))
    .expect_err("peer id 0 must fail");
    assert!(err.contains("must be >= 1"), "err={err}");
}

#[test]
fn parse_rejects_duplicate_raft_peer_ids() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--raft-node-id",
        "1",
        "--raft-listen",
        "127.0.0.1:7001",
        "--raft-peer",
        "2=127.0.0.1:7002",
        "--raft-peer",
        "2=127.0.0.1:7003",
    ]))
    .expect_err("duplicate peer id must fail");
    assert!(err.contains("duplicate --raft-peer"), "err={err}");
}

#[test]
fn parse_rejects_malformed_raft_peer() {
    for bad in [
        "1",
        "=127.0.0.1:7001",
        "1=",
        "1=not-an-addr",
        "1=127.0.0.1:7001=",
        "1=127.0.0.1:7001=bad-rpc",
        "1=127.0.0.1:7001=127.0.0.1:8001=extra",
        "abc=127.0.0.1:7001",
    ] {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--raft-node-id",
            "1",
            "--raft-listen",
            "127.0.0.1:7001",
            "--raft-peer",
            bad,
        ]))
        .expect_err(&format!("malformed peer '{bad}' must fail"));
        assert!(err.contains("invalid --raft-peer"), "bad='{bad}' err={err}");
    }
}

#[test]
fn parse_rejects_self_peer_addr_mismatch() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--raft-node-id",
        "1",
        "--raft-listen",
        "127.0.0.1:7001",
        "--raft-peer",
        "1=127.0.0.1:7999",
    ]))
    .expect_err("mismatched self peer addr must fail");
    assert!(err.contains("does not match --raft-listen"), "err={err}");
}

#[test]
fn parse_rejects_leader_term_with_raft_flags() {
    let err = parse_args_from(&s(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "/tmp/log-state",
        "--leader-term",
        "5",
        "--raft-node-id",
        "1",
        "--raft-listen",
        "127.0.0.1:7001",
        "--raft-peer",
        "1=127.0.0.1:7001",
    ]))
    .expect_err("--leader-term with --raft-* must fail closed");
    assert!(err.contains("--leader-term"), "err={err}");
}
