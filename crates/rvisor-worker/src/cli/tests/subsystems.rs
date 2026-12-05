use std::path::PathBuf;

use super::super::*;

#[test]
fn parse_worker_pager_admin_sock_flag() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];

    let CliAction::RunWorker(cfg_space) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-admin-sock", "/run/rvisor/pager-admin.sock"]),
    )
    .expect("parse --pager-admin-sock <path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_space.pager_admin_sock,
        Some(PathBuf::from("/run/rvisor/pager-admin.sock"))
    );

    let CliAction::RunWorker(cfg_eq) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-admin-sock=/run/rvisor/pager-admin2.sock"]),
    )
    .expect("parse --pager-admin-sock=<path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_eq.pager_admin_sock,
        Some(PathBuf::from("/run/rvisor/pager-admin2.sock"))
    );

    let built = cfg_eq.with_pager_admin_sock("/run/rvisor/override.sock");
    assert_eq!(
        built.pager_admin_sock,
        Some(PathBuf::from("/run/rvisor/override.sock"))
    );

    let err = parse_args("rvisor-worker", base.iter().chain(&["--pager-admin-sock"]))
        .expect_err("missing value for --pager-admin-sock must fail");
    assert!(err.contains("--pager-admin-sock"), "{err}");
}

#[test]
fn parse_worker_pager_sock_flag() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];

    let CliAction::RunWorker(cfg_space) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-socket", "/run/rvisor/pager.sock"]),
    )
    .expect("parse --pager-socket <path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_space.pager_sock,
        Some(PathBuf::from("/run/rvisor/pager.sock"))
    );

    let CliAction::RunWorker(cfg_eq) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-socket=/run/rvisor/pager2.sock"]),
    )
    .expect("parse --pager-socket=<path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_eq.pager_sock,
        Some(PathBuf::from("/run/rvisor/pager2.sock"))
    );

    let CliAction::RunWorker(cfg_alias) = parse_args(
        "rvisor-worker",
        base.iter()
            .chain(&["--pager-sock", "/run/rvisor/pager3.sock"]),
    )
    .expect("parse --pager-sock <path>") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_alias.pager_sock,
        Some(PathBuf::from("/run/rvisor/pager3.sock"))
    );

    let built = cfg_eq.with_pager_sock("/run/rvisor/override-pager.sock");
    assert_eq!(
        built.pager_sock,
        Some(PathBuf::from("/run/rvisor/override-pager.sock"))
    );

    for bad in [
        vec!["--pager-socket"],
        vec!["--pager-socket="],
        vec!["--pager-sock"],
        vec!["--pager-sock="],
    ] {
        assert!(
            parse_args("rvisor-worker", base.iter().copied().chain(bad.clone())).is_err(),
            "expected error for {bad:?}"
        );
    }
}

#[test]
fn parse_worker_vivid_monitor_flags() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];
    let vivid = |extra: &[&str]| match parse_args("rvisor-worker", base.iter().chain(extra)) {
        Ok(CliAction::RunWorker(cfg)) => Ok(cfg.vivid),
        Ok(_) => panic!("expected RunWorker"),
        Err(err) => Err(err),
    };

    assert_eq!(vivid(&[]), Ok(None));
    assert_eq!(
        vivid(&["--vivid-monitor-bin", "/opt/monitor"]),
        Ok(Some(VividConfig {
            monitor_bin: PathBuf::from("/opt/monitor"),
            monitor_args: Vec::new(),
            cache_dir: None,
            initrd: None,
            upper_mib: 1024,
        }))
    );
    // An argument is passed on as written, with its own `=` and in the order given.
    assert_eq!(
        vivid(&[
            "--vivid-initrd",
            "/boot/cpio",
            "--vivid-upper-mib=2",
            "--vivid-cache-dir",
            "/cache",
            "--vivid-monitor-arg=--kernel=/boot/k",
            "--vivid-monitor-bin=/opt/monitor",
            "--vivid-monitor-arg",
            "--vcpus",
            "--vivid-monitor-arg",
            "2",
        ]),
        Ok(Some(VividConfig {
            monitor_bin: PathBuf::from("/opt/monitor"),
            cache_dir: Some("/cache".into()),
            initrd: Some("/boot/cpio".into()),
            upper_mib: 2,
            monitor_args: vec!["--kernel=/boot/k".into(), "--vcpus".into(), "2".into()],
        }))
    );

    let monitor = "--vivid-monitor-bin=/opt/monitor";
    assert_eq!(
        vivid(&[monitor, "--vivid-upper-mib=16777215"])
            .unwrap()
            .unwrap()
            .upper_mib,
        16_777_215
    );

    for flag in [
        "--root-disk",
        "--job-dir",
        "--control-socket",
        "--exit-journal",
    ] {
        for arg in [flag.to_string(), format!("{flag}=/shared")] {
            let err = vivid(&[
                "--vivid-monitor-bin=/opt/monitor",
                "--vivid-monitor-arg",
                &arg,
            ])
            .unwrap_err();
            assert!(err.contains(flag), "{err}");
            if flag != "--root-disk" {
                assert!(err.contains("worker already supplies"), "{err}");
            }
        }
    }

    for flag in [
        "--vivid-cache-dir=x",
        "--vivid-initrd=x",
        "--vivid-upper-mib=2",
    ] {
        assert!(vivid(&[flag]).unwrap_err().contains("--vivid-monitor-bin"));
    }
    for n in ["1", "0", "16777216", "no", "18446744073709551615"] {
        assert!(
            vivid(&["--vivid-monitor-bin=m", "--vivid-upper-mib", n])
                .unwrap_err()
                .contains("--vivid-upper-mib")
        );
    }
    let err = vivid(&["--vivid-monitor-arg=--vcpus=2"]).unwrap_err();
    assert!(err.contains("--vivid-monitor-bin"), "{err}");
    let err = vivid(&["--vivid-monitor-bin"]).unwrap_err();
    assert!(err.contains("--vivid-monitor-bin"), "{err}");
}

#[test]
fn parse_worker_data_flags_and_validation() {
    let base = [
        "--control-plane=127.0.0.1:7000",
        "--listen=127.0.0.1:0",
        "--blob-dir=/tmp/b",
        "--journal-dir=/tmp/j",
    ];

    // --data-socket (space and '=' forms) with optional --data-namespace-prefix.
    let CliAction::RunWorker(cfg_ds) = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--data-socket",
            "/run/rvisor/infra-data.sock",
            "--data-namespace-prefix",
            "prod-tenant",
        ]),
    )
    .expect("parse --data-socket with prefix") else {
        panic!("expected RunWorker");
    };
    assert_eq!(
        cfg_ds.data_socket,
        Some(PathBuf::from("/run/rvisor/infra-data.sock"))
    );
    assert_eq!(cfg_ds.data_worker_socket, None);
    assert_eq!(cfg_ds.data_namespace_prefix.as_deref(), Some("prod-tenant"));

    // --data-worker-socket ('=' form) with '=' prefix.
    let CliAction::RunWorker(cfg_dws) = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--data-worker-socket=/run/rvisor/worker-data.sock",
            "--data-namespace-prefix=org_a.ns:1/t",
        ]),
    )
    .expect("parse --data-worker-socket with prefix") else {
        panic!("expected RunWorker");
    };
    assert_eq!(cfg_dws.data_socket, None);
    assert_eq!(
        cfg_dws.data_worker_socket,
        Some(PathBuf::from("/run/rvisor/worker-data.sock"))
    );
    assert_eq!(
        cfg_dws.data_namespace_prefix.as_deref(),
        Some("org_a.ns:1/t")
    );

    // Builder helpers.
    let built = cfg_dws
        .with_data_socket("/run/rvisor/override-data.sock")
        .with_data_worker_socket("/run/rvisor/override-worker-data.sock")
        .with_data_namespace_prefix("custom");
    assert_eq!(
        built.data_socket,
        Some(PathBuf::from("/run/rvisor/override-data.sock"))
    );
    assert_eq!(
        built.data_worker_socket,
        Some(PathBuf::from("/run/rvisor/override-worker-data.sock"))
    );
    assert_eq!(built.data_namespace_prefix.as_deref(), Some("custom"));

    // Mutually exclusive --data-socket + --data-worker-socket must fail at parse time.
    let err = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--data-socket",
            "/tmp/a.sock",
            "--data-worker-socket",
            "/tmp/b.sock",
        ]),
    )
    .expect_err("mutually exclusive data sockets must fail");
    assert!(err.contains("mutually exclusive"), "{err}");

    // --data-namespace-prefix without a data socket must fail at parse time.
    let err = parse_args(
        "rvisor-worker",
        base.iter().chain(&["--data-namespace-prefix", "tenant"]),
    )
    .expect_err("--data-namespace-prefix without data socket must fail");
    assert!(err.contains("--data-namespace-prefix"), "{err}");

    // Empty paths and missing values must fail.
    for bad in [
        vec!["--data-socket"],
        vec!["--data-socket="],
        vec!["--data-worker-socket"],
        vec!["--data-worker-socket="],
        vec!["--data-namespace-prefix"],
        vec!["--data-socket=/tmp/a.sock", "--data-namespace-prefix="],
    ] {
        assert!(
            parse_args("rvisor-worker", base.iter().copied().chain(bad.clone())).is_err(),
            "expected error for {bad:?}"
        );
    }

    // Invalid prefix characters (whitespace, NUL, non-ASCII, punctuation) and overlong prefix.
    let too_long = "a".repeat(crate::worker::MAX_DATA_NAMESPACE_PREFIX_LEN + 1);
    for bad_prefix in [
        "bad space",
        "bad\0nul",
        "bad\tline",
        "bad$shell",
        "café",
        too_long.as_str(),
    ] {
        assert!(
            parse_args(
                "rvisor-worker",
                base.iter().chain(&[
                    "--data-worker-socket=/tmp/d.sock",
                    "--data-namespace-prefix",
                    bad_prefix,
                ]),
            )
            .is_err(),
            "expected invalid prefix error for `{bad_prefix}`"
        );
    }

    // Exact max-length prefix succeeds.
    let max_ok = "a".repeat(crate::worker::MAX_DATA_NAMESPACE_PREFIX_LEN);
    assert!(
        parse_args(
            "rvisor-worker",
            base.iter().chain(&[
                "--data-worker-socket=/tmp/d.sock",
                "--data-namespace-prefix",
                max_ok.as_str(),
            ]),
        )
        .is_ok()
    );
}

#[test]
fn parse_tls_and_upgrade_handover_sock_flags() {
    let base = [
        "--control-plane",
        "127.0.0.1:7000",
        "--listen",
        "127.0.0.1:0",
        "--blob-dir",
        "/tmp/b",
        "--journal-dir",
        "/tmp/j",
    ];

    // Full TLS + handover socket parses cleanly.
    let act = parse_args(
        "rvisor-worker",
        base.iter().chain(&[
            "--tls-cert",
            "/etc/rvisor/worker.crt",
            "--tls-key=/etc/rvisor/worker.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region=us-west",
            "--upgrade-handover-sock",
            "/run/rvisor/handover.sock",
        ]),
    )
    .expect("full tls and handover sock");
    match act {
        CliAction::RunWorker(cfg) => {
            assert_eq!(
                cfg.tls,
                Some(WorkerTlsConfig {
                    cert_path: PathBuf::from("/etc/rvisor/worker.crt"),
                    key_path: PathBuf::from("/etc/rvisor/worker.key"),
                    trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                    trust_domain: "rvisor.internal".into(),
                    region: "us-west".into(),
                    renew_url: None,
                })
            );
            assert_eq!(
                cfg.upgrade_handover_sock,
                Some(PathBuf::from("/run/rvisor/handover.sock"))
            );
        }
        other => panic!("expected RunWorker, got {other:?}"),
    }

    // Partial TLS flags must fail closed.
    let tls_pairs = [
        ("--tls-cert", "/tmp/c.pem"),
        ("--tls-key", "/tmp/k.pem"),
        ("--tls-trust-bundle", "/tmp/b.pem"),
        ("--tls-trust-domain", "rvisor.internal"),
        ("--tls-region", "us-west"),
    ];
    for omit in 0..tls_pairs.len() {
        let mut args: Vec<&str> = base.to_vec();
        for (idx, (flag, val)) in tls_pairs.iter().enumerate() {
            if idx != omit {
                args.push(flag);
                args.push(val);
            }
        }
        let err = parse_args("rvisor-worker", args).expect_err("partial tls must fail");
        assert!(
            err.contains("partial TLS configuration"),
            "omit={omit} err={err}"
        );
    }

    // Empty values must fail closed.
    for (flag, _) in tls_pairs {
        let mut args: Vec<&str> = base.to_vec();
        args.push(flag);
        args.push("");
        let err = parse_args("rvisor-worker", args).expect_err("empty tls flag must fail");
        assert!(err.contains("must not be empty"), "flag={flag} err={err}");
    }

    let err = parse_args(
        "rvisor-worker",
        base.iter().chain(&["--upgrade-handover-sock="]),
    )
    .expect_err("empty --upgrade-handover-sock must fail");
    assert!(err.contains("must not be empty"), "err={err}");
}
