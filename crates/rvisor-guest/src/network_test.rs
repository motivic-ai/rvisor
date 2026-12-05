use std::fs;

use super::*;

#[test]
fn default_resolver_renders_switch_dns_and_search_without_ndots() {
    let cfg = GuestNetworkConfig::default_resolver();
    assert_eq!(cfg.version, 1);
    let rendered = cfg.render_resolv_conf().unwrap();
    assert_eq!(rendered, DEFAULT_GUEST_RESOLV_CONF);
    assert!(rendered.contains("nameserver 100.64.0.53\n"));
    assert!(rendered.contains("nameserver fd00:7276:2::53\n"));
    assert!(rendered.contains("search rvisor.internal\n"));
    assert!(!rendered.contains("ndots"));
}

#[test]
fn parses_v1_network_document_and_rejects_unknown_versions_and_bad_inputs() {
    let raw = r#"{
        "version": 1,
        "ipv6": "fd00:7276:1::42",
        "prefix_len": 128,
        "gateway": "fd00:7276:1::1",
        "dns": ["fd00:7276:2::53", "100.64.0.53"],
        "search": ["rvisor.internal", "svc.rvisor.internal"],
        "mtu": 1420
    }"#;
    let cfg = GuestNetworkConfig::from_json_str(raw).unwrap();
    assert_eq!(cfg.version, 1);
    assert_eq!(cfg.ipv6.as_deref(), Some("fd00:7276:1::42"));
    assert_eq!(cfg.prefix_len, Some(128));
    assert_eq!(cfg.gateway.as_deref(), Some("fd00:7276:1::1"));
    assert_eq!(cfg.mtu, Some(1420));
    assert_eq!(
        cfg.render_resolv_conf().unwrap(),
        "nameserver fd00:7276:2::53\nnameserver 100.64.0.53\nsearch rvisor.internal svc.rvisor.internal\n"
    );

    // Defaults applied when dns/search omitted in v1 doc.
    let minimal = GuestNetworkConfig::from_json_str(r#"{"version": 1}"#).unwrap();
    assert_eq!(
        minimal.render_resolv_conf().unwrap(),
        DEFAULT_GUEST_RESOLV_CONF
    );

    for bad in [
        r#"{}"#,
        r#"{"version": 0}"#,
        r#"{"version": 2}"#,
        r#"{"version": 99}"#,
        r#"{"version": 1, "ipv6": "10.0.0.1"}"#,
        r#"{"version": 1, "prefix_len": 129}"#,
        r#"{"version": 1, "gateway": "not-an-ip"}"#,
        r#"{"version": 1, "mtu": 100}"#,
        r#"{"version": 1, "dns": ["not-an-ip"]}"#,
        r#"{"version": 1, "search": ["rvisor.internal\nnameserver 1.2.3.4"]}"#,
        r#"{"version": 1, "search": ["bad domain"]}"#,
        r#"{"version": 1, "search": ["-leading-hyphen.internal"]}"#,
        r#"{"version": 1, "search": [""]}"#,
    ] {
        assert!(
            GuestNetworkConfig::from_json_str(bad).is_err(),
            "expected invalid document to fail: {bad}"
        );
    }
}

#[test]
fn install_resolv_conf_replaces_regular_file_and_dangling_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let etc = dir.path().join("etc");
    fs::create_dir_all(&etc).unwrap();

    // Case 1: replace existing regular file.
    let resolv = etc.join("resolv.conf");
    fs::write(&resolv, "nameserver 8.8.8.8\n").unwrap();
    let cfg = GuestNetworkConfig::default_resolver();
    install_resolv_conf(&etc, &cfg).unwrap();
    assert_eq!(
        fs::read_to_string(&resolv).unwrap(),
        DEFAULT_GUEST_RESOLV_CONF
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let mode = fs::metadata(&resolv).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);

        // Case 2: replace dangling symlink without creating its target.
        fs::remove_file(&resolv).unwrap();
        let dangling_target = dir.path().join("run/systemd/resolve/stub-resolv.conf");
        symlink(&dangling_target, &resolv).unwrap();
        assert!(
            fs::symlink_metadata(&resolv)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        install_resolv_conf(&etc, &cfg).unwrap();
        assert!(
            !fs::symlink_metadata(&resolv)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!dangling_target.exists());
        assert_eq!(
            fs::read_to_string(&resolv).unwrap(),
            DEFAULT_GUEST_RESOLV_CONF
        );
    }
}

#[test]
fn load_and_install_resolv_conf_reads_network_json_or_falls_back_to_default() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = load_and_install_resolv_conf(dir.path()).unwrap();
    assert_eq!(cfg, GuestNetworkConfig::default_resolver());
    assert_eq!(
        fs::read_to_string(dir.path().join("etc/resolv.conf")).unwrap(),
        DEFAULT_GUEST_RESOLV_CONF
    );

    let run_dir = dir.path().join("run/rvisor");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        run_dir.join("network.json"),
        r#"{"version":1,"dns":["fd00:7276:2::53"],"search":["rvisor.internal"]}"#,
    )
    .unwrap();
    let loaded = load_and_install_resolv_conf(dir.path()).unwrap();
    assert_eq!(loaded.dns, vec!["fd00:7276:2::53".to_owned()]);
    assert_eq!(
        fs::read_to_string(dir.path().join("etc/resolv.conf")).unwrap(),
        "nameserver fd00:7276:2::53\nsearch rvisor.internal\n"
    );

    // Unsupported version fails closed without overwriting existing resolv.conf.
    fs::write(run_dir.join("network.json"), r#"{"version":2}"#).unwrap();
    assert!(load_and_install_resolv_conf(dir.path()).is_err());
    assert_eq!(
        fs::read_to_string(dir.path().join("etc/resolv.conf")).unwrap(),
        "nameserver fd00:7276:2::53\nsearch rvisor.internal\n"
    );
}
