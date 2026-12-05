use super::*;

fn to_args(raw: &[&str]) -> Vec<String> {
    raw.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn usage_shows_default_address_prefixes() {
    let defaults = AddressConfig::default();
    for (flag, prefix) in [
        ("--private-prefix", defaults.private_prefix),
        ("--control-prefix", defaults.control_prefix),
    ] {
        let mut octets = [0; 16];
        octets[..6].copy_from_slice(&prefix);
        let address = std::net::Ipv6Addr::from(octets);
        let line = USAGE
            .lines()
            .find(|s| s.trim_start().starts_with(flag))
            .unwrap();
        assert!(
            line.ends_with(&format!("(default: {address}/48)")),
            "{line}"
        );
    }
}

#[test]
fn version_uses_binary_version_tag() {
    assert_eq!(
        version_string(),
        format!("rvisor-worker-switch {BINARY_VERSION_TAG}")
    );
    assert_eq!(parse_cli_args(&to_args(&["-V"])), Ok(CliAction::Version));
    assert_eq!(
        parse_cli_args(&to_args(&["--version"])),
        Ok(CliAction::Version)
    );
    assert_eq!(parse_cli_args(&to_args(&["-h"])), Ok(CliAction::Help));
    assert_eq!(parse_cli_args(&to_args(&["--help"])), Ok(CliAction::Help));
}

#[test]
fn parses_space_separated_and_equals_flags_identically() {
    let space = to_args(&[
        "--worker-id",
        "7",
        "--region",
        "3",
        "--listen",
        "127.0.0.1:4242",
        "--private-prefix",
        "fd00:1111:2222::/48",
        "--control-prefix",
        "fd00:3333:4444::/48",
        "--tunnel-key-file",
        "/tmp/key=1",
        "--self-check",
    ]);
    let equals = to_args(&[
        "--worker-id=7",
        "--region=3",
        "--listen=127.0.0.1:4242",
        "--private-prefix=fd00:1111:2222::/48",
        "--control-prefix=fd00:3333:4444::/48",
        "--tunnel-key-file=/tmp/key=1",
        "--self-check",
    ]);

    let parsed_space = parse_cli_args(&space).unwrap();
    let parsed_equals = parse_cli_args(&equals).unwrap();
    assert_eq!(parsed_space, parsed_equals);

    let CliAction::Run(opts) = parsed_equals else {
        panic!("expected Run action");
    };
    assert_eq!(opts.worker_id, 7);
    assert_eq!(opts.region_id, 3);
    assert_eq!(opts.listen_addr, "127.0.0.1:4242".parse().unwrap());
    assert_eq!(
        opts.addr_cfg.private_prefix,
        parse_ipv6_prefix48("fd00:1111:2222::/48").unwrap()
    );
    assert_eq!(
        opts.addr_cfg.control_prefix,
        parse_ipv6_prefix48("fd00:3333:4444::/48").unwrap()
    );
    assert_eq!(opts.tunnel_key_file, Some(Path::new("/tmp/key=1")));
    assert!(opts.self_check);
}

#[test]
fn rejects_missing_empty_and_unknown_cli_arguments() {
    for flag in [
        "--worker-id",
        "--region",
        "--listen",
        "--private-prefix",
        "--control-prefix",
        "--tunnel-key-file",
    ] {
        assert_eq!(
            parse_cli_args(&to_args(&[flag])),
            Err(format!("missing value for {flag}"))
        );
        assert_eq!(
            parse_cli_args(&to_args(&[&format!("{flag}=")])),
            Err(format!("missing value for {flag}"))
        );
        assert_eq!(
            parse_cli_args(&to_args(&[flag, ""])),
            Err(format!("missing value for {flag}"))
        );
    }

    // Invalid typed values
    assert!(
        parse_cli_args(&to_args(&["--region=abc"]))
            .unwrap_err()
            .starts_with("invalid --region `abc`:")
    );
    assert!(
        parse_cli_args(&to_args(&["--worker-id=nope"]))
            .unwrap_err()
            .starts_with("invalid --worker-id `nope`:")
    );
    assert!(
        parse_cli_args(&to_args(&["--listen=not-an-addr"]))
            .unwrap_err()
            .starts_with("invalid --listen `not-an-addr`:")
    );

    // Deprecated --region-id and unexpected inline values on boolean flags are rejected.
    for bad in [
        "--region-id",
        "--region-id=1",
        "--self-check=true",
        "--version=1",
        "--help=1",
        "--bogus",
    ] {
        let err = parse_cli_args(&to_args(&[bad])).unwrap_err();
        assert!(
            err.contains(&format!("unknown argument `{bad}`")),
            "unexpected error for {bad}: {err}"
        );
    }
}

#[test]
fn tunnel_key_accepts_hex_with_or_without_one_newline() {
    for pair in ["ab", "AB", "aB"] {
        let hex = pair.repeat(32);
        for suffix in ["", "\n"] {
            assert_eq!(
                parse_tunnel_key((hex.clone() + suffix).as_bytes()),
                Ok([0xab; 32])
            );
        }
    }
}

#[test]
fn malformed_tunnel_keys_report_only_the_reason() {
    let hex = "e3".repeat(32);
    let length = "--tunnel-key-file requires exactly 64 hex digits and an optional final newline";
    let non_hex = "--tunnel-key-file contains a non-hex character";
    let all_zero = "--tunnel-key-file must not contain an all-zero key";
    for (raw, expected) in [
        (String::new(), length),
        (hex[..63].to_owned(), length),
        (format!("{hex}1"), length),
        (format!(" {hex}"), length),
        (format!("{hex} "), length),
        (format!("{hex}\r\n"), length),
        (format!("{hex}\n\n"), length),
        (format!("+{}", &hex[1..]), non_hex),
        (format!("{}g", &hex[..63]), non_hex),
        ("0".repeat(64), all_zero),
    ] {
        assert_eq!(parse_tunnel_key(raw.as_bytes()), Err(expected));
    }
    let mut invalid_bytes = hex.into_bytes();
    invalid_bytes[1] = 0xff;
    assert_eq!(parse_tunnel_key(&invalid_bytes), Err(non_hex));
}

#[test]
fn unreadable_tunnel_key_names_the_flag() {
    let dir = temp_dir::TempDirGuard::new("unreadable");
    let path = dir.0.join("missing");
    let os_error = File::open(&path).unwrap_err();
    let err = read_tunnel_key_file(&path).unwrap_err();
    assert_eq!(err, format!("cannot read --tunnel-key-file: {os_error}"));
}

#[test]
fn switch_config_uses_tunnel_key_and_derived_policy_key() {
    let dir = temp_dir::TempDirGuard::new("config");
    let path = dir.0.join("key");
    let key = std::array::from_fn(|i| i as u8);
    std::fs::write(
        &path,
        "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
    )
    .unwrap();
    let cfg =
        build_switch_config(9, 2, AddressConfig::default(), Some(&path), false, None).unwrap();
    assert_eq!(
        cfg.tunnel_crypto.intra_region_key,
        Some(intra_region_mac_key(&key))
    );
    assert_eq!(cfg.tunnel_crypto.inter_region_key, key);
    assert_eq!(
        cfg.policy_token_key,
        derive_subkey(&key, b"rvisor-worker switch policy tokens")
    );
    assert!(cfg.special_egress_allow.is_empty());

    let cfg_with_gw = build_switch_config(
        9,
        2,
        AddressConfig::default(),
        Some(&path),
        false,
        Some(DEFAULT_EGRESS_PROXY_GATEWAY_IP),
    )
    .unwrap();
    assert_eq!(
        cfg_with_gw.special_egress_allow,
        vec![IpCidr::v4(std::net::Ipv4Addr::new(100, 64, 0, 1), 32)]
    );
}

#[test]
fn parses_and_validates_egress_proxy_cli_flags() {
    let space = to_args(&[
        "--egress-proxy-listen",
        "127.0.0.1:31280",
        "--egress-proxy-admin-socket",
        "/tmp/egress-admin.sock",
        "--egress-proxy-gateway-ip",
        "100.64.0.1",
        "--egress-proxy-allow-private-upstreams",
    ]);
    let equals = to_args(&[
        "--egress-proxy-listen=127.0.0.1:31280",
        "--egress-proxy-admin-socket=/tmp/egress-admin.sock",
        "--egress-proxy-gateway-ip=100.64.0.1",
        "--egress-proxy-allow-private-upstreams",
    ]);
    assert_eq!(parse_cli_args(&space), parse_cli_args(&equals));

    let CliAction::Run(opts) = parse_cli_args(&space).unwrap() else {
        panic!("expected Run action");
    };
    assert_eq!(
        opts.egress_proxy_listen,
        Some("127.0.0.1:31280".parse().unwrap())
    );
    assert_eq!(
        opts.egress_proxy_admin_socket,
        Some(Path::new("/tmp/egress-admin.sock"))
    );
    assert_eq!(
        opts.egress_proxy_gateway_ip,
        Some(DEFAULT_EGRESS_PROXY_GATEWAY_IP)
    );
    assert!(opts.egress_proxy_allow_private_upstreams);

    // Dependency validation: admin socket and gateway IP require --egress-proxy-listen.
    assert_eq!(
        parse_cli_args(&to_args(&["--egress-proxy-admin-socket", "/tmp/a.sock"])),
        Err("--egress-proxy-admin-socket requires --egress-proxy-listen".to_owned())
    );
    assert_eq!(
        parse_cli_args(&to_args(&["--egress-proxy-gateway-ip", "100.64.0.1"])),
        Err("--egress-proxy-gateway-ip requires --egress-proxy-listen".to_owned())
    );
    assert_eq!(
        parse_cli_args(&to_args(&["--egress-proxy-allow-private-upstreams"])),
        Err("--egress-proxy-allow-private-upstreams requires --egress-proxy-listen".to_owned())
    );

    // Invalid values and unexpected inline boolean value.
    assert!(
        parse_cli_args(&to_args(&["--egress-proxy-listen=bad"]))
            .unwrap_err()
            .starts_with("invalid --egress-proxy-listen `bad`:")
    );
    assert!(
        parse_cli_args(&to_args(&[
            "--egress-proxy-listen=127.0.0.1:0",
            "--egress-proxy-gateway-ip=not-an-ip",
        ]))
        .unwrap_err()
        .starts_with("invalid --egress-proxy-gateway-ip `not-an-ip`:")
    );
    assert!(
        parse_cli_args(&to_args(&["--egress-proxy-allow-private-upstreams=true"]))
            .unwrap_err()
            .contains("unknown argument `--egress-proxy-allow-private-upstreams=true`")
    );
}
