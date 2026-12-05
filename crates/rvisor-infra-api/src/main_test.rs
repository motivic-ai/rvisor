use super::*;

#[test]
fn empty_cli_api_key_falls_back_to_env_key() {
    assert_eq!(
        resolve_api_key(Some(""), Some("env-token")),
        Some("env-token".to_owned())
    );
    assert_eq!(
        resolve_api_key(Some("   "), Some("env-token")),
        Some("env-token".to_owned())
    );
    assert_eq!(
        resolve_api_key(Some("cli-token"), Some("env-token")),
        Some("cli-token".to_owned())
    );
    assert_eq!(resolve_api_key(Some(""), Some("  ")), None);
}

#[test]
fn parses_repeatable_shard_flag_and_optional_flags() {
    let args: Vec<String> = vec![
        "--listen",
        "127.0.0.1:0",
        "--shard",
        "0=127.0.0.1:5000",
        "--shard=1=127.0.0.1:5001,127.0.0.1:5002",
        "--ready-timeout-ms",
        "3000",
        "--batch-window-ms",
        "2",
        "--apps-domain",
        "apps.example.test",
        "--ingress-signer-token",
        "signer-cli-tok",
        "--enable-batch-tier",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();

    let parsed = parse_args(&args).unwrap().unwrap();
    assert_eq!(parsed.shards.len(), 2);
    assert_eq!(parsed.ready_timeout_ms, Some(3000));
    assert_eq!(parsed.batch_window_ms, Some(2));
    assert!(parsed.enable_batch_tier);
    assert_eq!(parsed.apps_domain.as_deref(), Some("apps.example.test"));
    assert_eq!(
        parsed.ingress_signer_token.as_deref(),
        Some("signer-cli-tok")
    );

    let ep0 = parse_shard_spec(&parsed.shards[0]).unwrap();
    assert_eq!(ep0.shard_id, 0);
    assert_eq!(ep0.addrs.len(), 1);

    let ep1 = parse_shard_spec(&parsed.shards[1]).unwrap();
    assert_eq!(ep1.shard_id, 1);
    assert_eq!(ep1.addrs.len(), 2);
}

#[test]
fn parses_blob_dir_and_repeatable_image_alias() {
    let hex = format!("01{}", "ab".repeat(32));
    let to_args = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_owned()).collect() };
    let base = ["--listen", "127.0.0.1:0", "--state-dir", "s"];

    let ubuntu = format!("ubuntu={hex}");
    let bash = format!("--image-alias=library/bash:5={hex}");
    let mut args = to_args(&base);
    args.extend(to_args(&[
        "--blob-dir",
        "b",
        "--image-alias",
        &ubuntu,
        &bash,
    ]));
    let parsed = parse_args(&args).unwrap().unwrap();
    assert_eq!(parsed.blob_dir, Some(PathBuf::from("b")));
    assert_eq!(parsed.image_aliases.len(), 2);
    let (name, image) = parse_image_alias(&parsed.image_aliases[1]).unwrap();
    assert_eq!(name, "library/bash:5");
    assert_eq!(image.digest, [0xab; 32]);

    let mut no_dir = to_args(&base);
    no_dir.extend(to_args(&["--image-alias", &ubuntu]));
    assert!(parse_args(&no_dir).err().unwrap().contains("--blob-dir"));

    for bad in ["ubuntu", "ubuntu=abcd", "ubuntu=zz"] {
        assert!(parse_image_alias(bad).is_err(), "{bad}");
    }
}

#[test]
fn parses_repeatable_membership_addr_flag_standalone() {
    let args: Vec<String> = vec![
        "--listen",
        "127.0.0.1:0",
        "--membership-addr",
        "127.0.0.1:7001",
        "--membership-addr=127.0.0.1:7002,127.0.0.1:7003",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();

    let parsed = parse_args(&args).unwrap().unwrap();
    assert!(parsed.shards.is_empty());
    assert_eq!(
        parsed.membership_addrs,
        vec!["127.0.0.1:7001", "127.0.0.1:7002", "127.0.0.1:7003"]
    );

    // Empty or comma-only --membership-addr segments must be rejected explicitly.
    for bad in ["", "   ", ",,,", "127.0.0.1:7001,", ",127.0.0.1:7001"] {
        let bad_args: Vec<String> = vec![
            "--listen".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--membership-addr".to_owned(),
            bad.to_owned(),
        ];
        assert!(
            parse_args(&bad_args).is_err(),
            "expected parse error for --membership-addr `{bad}`"
        );
    }
}

#[test]
fn parses_repeatable_data_addr_flag() {
    let args: Vec<String> = vec![
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "state-dir",
        "--data-addr",
        "127.0.0.1:8001",
        "--data-addr=127.0.0.1:8002,127.0.0.1:8003",
    ]
    .into_iter()
    .map(ToOwned::to_owned)
    .collect();

    let parsed = parse_args(&args).unwrap().unwrap();
    assert_eq!(
        parsed.data_addrs,
        vec!["127.0.0.1:8001", "127.0.0.1:8002", "127.0.0.1:8003"]
    );

    for bad in ["", "   ", ",,,", "127.0.0.1:8001,", ",127.0.0.1:8001"] {
        let bad_args: Vec<String> = vec![
            "--listen".to_owned(),
            "127.0.0.1:0".to_owned(),
            "--state-dir".to_owned(),
            "state-dir".to_owned(),
            "--data-addr".to_owned(),
            bad.to_owned(),
        ];
        assert!(
            parse_args(&bad_args).is_err(),
            "expected parse error for --data-addr `{bad}`"
        );
    }
}

#[test]
fn validates_rpc_listen_and_tls_flag_combinations() {
    let to_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };

    let ok_plain = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "state-dir",
        "--rpc-listen",
        "127.0.0.1:0",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(ok_plain.rpc_listen.as_deref(), Some("127.0.0.1:0"));
    assert!(ok_plain.rpc_tls_cert.is_none());
    assert!(ok_plain.rpc_tls_key.is_none());

    let ok_tls = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "state-dir",
        "--rpc-listen=127.0.0.1:0",
        "--rpc-tls-cert",
        "cert.pem",
        "--rpc-tls-key",
        "key.pem",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(ok_tls.rpc_tls_cert, Some(PathBuf::from("cert.pem")));
    assert_eq!(ok_tls.rpc_tls_key, Some(PathBuf::from("key.pem")));

    // Cert without key -> rejected.
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state-dir",
            "--rpc-listen",
            "127.0.0.1:0",
            "--rpc-tls-cert",
            "cert.pem",
        ]))
        .is_err()
    );

    // Key without cert -> rejected.
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state-dir",
            "--rpc-listen",
            "127.0.0.1:0",
            "--rpc-tls-key",
            "key.pem",
        ]))
        .is_err()
    );

    // Cert + key without --rpc-listen -> rejected.
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state-dir",
            "--rpc-tls-cert",
            "cert.pem",
            "--rpc-tls-key",
            "key.pem",
        ]))
        .is_err()
    );
}

#[test]
fn tunnel_token_key_file_validates_regular_non_symlink_and_min_len() {
    let tmp = tempfile::Builder::new()
        .prefix("rvisor-api-tunnel-key-test-")
        .tempdir()
        .unwrap();
    let dir = tmp.path();

    // Valid regular file with trailing newline.
    let good = dir.join("good.key");
    let secret = "0123456789abcdef0123456789abcdef";
    fs::write(&good, format!("{secret}\n")).unwrap();
    assert_eq!(
        read_tunnel_token_key_file(&good).unwrap(),
        secret.as_bytes()
    );

    // Short key rejected without leaking contents.
    let short_secret = "too-short-key-val";
    let short = dir.join("short.key");
    fs::write(&short, format!("{short_secret}\n")).unwrap();
    let err = read_tunnel_token_key_file(&short).unwrap_err();
    assert!(err.contains("--tunnel-token-key-file"), "{err}");
    assert!(!err.contains(short_secret), "error leaked key: {err}");

    // Internal whitespace rejected without leaking contents.
    let ws_secret = "0123456789abcdef 0123456789abcdef";
    let ws = dir.join("ws.key");
    fs::write(&ws, ws_secret).unwrap();
    let err = read_tunnel_token_key_file(&ws).unwrap_err();
    assert!(!err.contains("0123456789abcdef"), "error leaked key: {err}");

    // Directory rejected as non-regular file.
    let err = read_tunnel_token_key_file(dir).unwrap_err();
    assert!(err.contains("regular file"), "{err}");

    // Symlink rejected on Unix.
    #[cfg(unix)]
    {
        let link = dir.join("link.key");
        std::os::unix::fs::symlink(&good, &link).unwrap();
        let err = read_tunnel_token_key_file(&link).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
    }

    // CLI flag parsing.
    let parsed = parse_args(&[
        "--listen".into(),
        "127.0.0.1:0".into(),
        "--state-dir".into(),
        "s".into(),
        "--tunnel-token-key-file".into(),
        good.to_string_lossy().into_owned(),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(parsed.tunnel_token_key_file, Some(good));
}

#[test]
fn parses_svid_mtls_flags_independently_from_rpc_tls() {
    let to_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };

    // Complete SVID mTLS flags without --tls-log-shard -> defaults to "shard-0".
    let parsed = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--log",
        "127.0.0.1:5000",
        "--tls-cert",
        "/etc/rvisor/api.crt",
        "--tls-key",
        "/etc/rvisor/api.key",
        "--tls-trust-bundle",
        "/etc/rvisor/bundle.pem",
        "--tls-trust-domain",
        "rvisor.internal",
        "--tls-region",
        "us-east-1",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(
        parsed.tls,
        Some(TlsCliArgs {
            cert_path: PathBuf::from("/etc/rvisor/api.crt"),
            key_path: PathBuf::from("/etc/rvisor/api.key"),
            trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
            trust_domain: "rvisor.internal".to_owned(),
            region: "us-east-1".to_owned(),
            log_shard: "shard-0".to_owned(),
        })
    );
    assert!(parsed.rpc_tls_cert.is_none());
    assert!(parsed.rpc_tls_key.is_none());

    // Custom --tls-log-shard AND independent --rpc-tls-* together.
    let both = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--log",
        "127.0.0.1:5000",
        "--rpc-listen",
        "127.0.0.1:0",
        "--rpc-tls-cert",
        "edge-cert.pem",
        "--rpc-tls-key",
        "edge-key.pem",
        "--tls-cert=svid.crt",
        "--tls-key=svid.key",
        "--tls-trust-bundle=bundle.pem",
        "--tls-trust-domain=rvisor.internal",
        "--tls-region=us-west-2",
        "--tls-log-shard=shard-7",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(both.rpc_tls_cert, Some(PathBuf::from("edge-cert.pem")));
    assert_eq!(both.rpc_tls_key, Some(PathBuf::from("edge-key.pem")));
    assert_eq!(
        both.tls.as_ref().map(|t| t.log_shard.as_str()),
        Some("shard-7")
    );
}

#[test]
fn rejects_partial_or_empty_svid_mtls_flags() {
    let to_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };
    let base = ["--listen", "127.0.0.1:0", "--log", "127.0.0.1:5000"];

    // Each single required flag omitted must fail closed.
    let full = [
        ("--tls-cert", "api.crt"),
        ("--tls-key", "api.key"),
        ("--tls-trust-bundle", "bundle.pem"),
        ("--tls-trust-domain", "rvisor.internal"),
        ("--tls-region", "us-east-1"),
    ];
    for omit_idx in 0..full.len() {
        let mut args = to_vec(&base);
        for (idx, (flag, val)) in full.iter().enumerate() {
            if idx != omit_idx {
                args.push((*flag).to_owned());
                args.push((*val).to_owned());
            }
        }
        assert!(
            parse_args(&args).is_err(),
            "expected partial TLS rejection when omitting {}",
            full[omit_idx].0
        );
    }

    // --tls-log-shard without --tls-* must fail closed.
    let mut shard_only = to_vec(&base);
    shard_only.extend(to_vec(&["--tls-log-shard", "shard-1"]));
    assert!(parse_args(&shard_only).is_err());

    // Empty values for any --tls-* flag must fail closed.
    for empty_idx in 0..full.len() {
        let mut args = to_vec(&base);
        for (idx, (flag, val)) in full.iter().enumerate() {
            args.push((*flag).to_owned());
            args.push(if idx == empty_idx {
                String::new()
            } else {
                (*val).to_owned()
            });
        }
        assert!(
            parse_args(&args).is_err(),
            "expected empty value rejection for {}",
            full[empty_idx].0
        );
    }

    // Empty --tls-log-shard must fail closed.
    let mut empty_shard = to_vec(&base);
    for (flag, val) in full {
        empty_shard.push(flag.to_owned());
        empty_shard.push(val.to_owned());
    }
    empty_shard.extend(to_vec(&["--tls-log-shard", "   "]));
    assert!(parse_args(&empty_shard).is_err());
}

#[test]
fn validates_api_svid_identity_role_and_region() {
    use rvisor_infra_svid::SvidRole;

    let ok_id = SvidId::from_role("rvisor.internal", &SvidRole::api("us-east-1", "api-1")).unwrap();
    assert!(validate_api_svid_identity(&ok_id, "us-east-1").is_ok());

    // Wrong region -> rejected.
    let err = validate_api_svid_identity(&ok_id, "eu-west-1").unwrap_err();
    assert!(err.contains("region"), "{err}");

    // Wrong role (Worker instead of Api) -> rejected.
    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-east-1", "w-1")).unwrap();
    let err = validate_api_svid_identity(&worker_id, "us-east-1").unwrap_err();
    assert!(err.contains("role"), "{err}");
}

impl ParseOutcome {
    fn unwrap(self) -> CliArgs {
        match self {
            ParseOutcome::Run(c) => *c,
            ParseOutcome::Help => panic!("expected ParseOutcome::Run, got Help"),
            ParseOutcome::Version => panic!("expected ParseOutcome::Run, got Version"),
        }
    }
}

#[test]
fn parses_version_tunnel_key_and_internal_listen_flags() {
    let to_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };

    assert!(matches!(
        parse_args(&to_vec(&["-V"])),
        Ok(ParseOutcome::Version)
    ));
    assert!(matches!(
        parse_args(&to_vec(&["--version"])),
        Ok(ParseOutcome::Version)
    ));
    assert!(matches!(
        parse_args(&to_vec(&["--help"])),
        Ok(ParseOutcome::Help)
    ));

    let parsed = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "state",
        "--tunnel-key-file",
        "/tmp/tunnel.key",
        "--internal-listen",
        "127.0.0.1:0",
        "--internal-addr-file",
        "/tmp/internal.addr",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(
        parsed.tunnel_token_key_file,
        Some(PathBuf::from("/tmp/tunnel.key"))
    );
    assert_eq!(parsed.internal_listen.as_deref(), Some("127.0.0.1:0"));
    assert_eq!(
        parsed.internal_addr_file,
        Some(PathBuf::from("/tmp/internal.addr"))
    );

    // --internal-addr-file works without explicit --internal-listen (defaults to 127.0.0.1:0).
    let parsed_default_internal = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "state",
        "--internal-addr-file",
        "/tmp/internal.addr",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(parsed_default_internal.internal_listen, None);
    assert_eq!(
        parsed_default_internal.internal_addr_file,
        Some(PathBuf::from("/tmp/internal.addr"))
    );

    // Removed --public-only-no-internal flag is rejected.
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state",
            "--public-only-no-internal",
        ]))
        .is_err()
    );

    // Help text should not contain stale milestone jargon.
    let help = usage();
    assert!(!help.contains("C0 membership"));
    assert!(!help.contains("c468eec"));
}

#[test]
fn parses_enroll_listen_and_validates_dependent_flags() {
    let to_vec = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_owned()).collect() };
    let parsed = parse_args(&to_vec(&[
        "--listen",
        "127.0.0.1:0",
        "--state-dir",
        "state",
        "--enroll-listen",
        "127.0.0.1:0",
        "--enroll-mtls-listen=127.0.0.1:0",
        "--enroll-trust-domain",
        "rvisor.prod",
        "--enroll-region",
        "us-west-2",
        "--enroll-scheduler-addr",
        "10.0.0.10:7001",
        "--enroll-api-url",
        "https://api.rvisor.prod:8443",
        "--enroll-addr-file",
        "/tmp/enroll.addr",
        "--enroll-mtls-addr-file",
        "/tmp/enroll-mtls.addr",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(parsed.enroll_listen.as_deref(), Some("127.0.0.1:0"));
    assert_eq!(parsed.enroll_mtls_listen.as_deref(), Some("127.0.0.1:0"));
    assert_eq!(parsed.enroll_trust_domain.as_deref(), Some("rvisor.prod"));
    assert_eq!(parsed.enroll_region.as_deref(), Some("us-west-2"));
    assert_eq!(
        parsed.enroll_scheduler_addr.as_deref(),
        Some("10.0.0.10:7001")
    );
    assert_eq!(
        parsed.enroll_api_url.as_deref(),
        Some("https://api.rvisor.prod:8443")
    );
    assert_eq!(
        parsed.enroll_addr_file,
        Some(PathBuf::from("/tmp/enroll.addr"))
    );
    assert_eq!(
        parsed.enroll_mtls_addr_file,
        Some(PathBuf::from("/tmp/enroll-mtls.addr"))
    );

    // Dependent flags without --enroll-listen / --enroll-mtls-listen must fail.
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state",
            "--enroll-mtls-listen",
            "127.0.0.1:0",
        ]))
        .is_err()
    );
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state",
            "--enroll-addr-file",
            "/tmp/enroll.addr",
        ]))
        .is_err()
    );
    assert!(
        parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state",
            "--enroll-listen",
            "127.0.0.1:0",
            "--enroll-mtls-addr-file",
            "/tmp/enroll-mtls.addr",
        ]))
        .is_err()
    );
}
