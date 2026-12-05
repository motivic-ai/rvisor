//! Unit tests for systemd unit generation and background supervision scripts.

use std::collections::BTreeMap;
use std::path::Path;

use crate::worker_join::config::{
    ControlPlaneEndpoints, RelayConfig, SvidPaths, WorkerHardwareConfig, WorkerIdentityConfig,
    WorkerTomlConfig,
};

use super::*;

fn sample_worker_config() -> WorkerTomlConfig {
    let mut labels = BTreeMap::new();
    labels.insert("arch".to_owned(), "x86_64".to_owned());
    WorkerTomlConfig {
        spiffe_uri: Some("spiffe://rvisor.test/region/us-east-1/worker/w-01".to_owned()),
        version: "0.2.0".to_owned(),
        region: "us-east-1".to_owned(),
        az: "us-east-1a".to_owned(),
        spot: false,
        private_addr: "10.0.1.5".to_owned(),
        advertise_addr: "198.51.100.5".to_owned(),
        control_plane: ControlPlaneEndpoints {
            api_internal_url: "https://api.us-east-1.rvisor.test:8443".to_owned(),
            scheduler_addr: "10.0.0.10:7001".to_owned(),
            edge_addr: "10.0.0.11:7002".to_owned(),
            data_addr: "10.0.0.12:7003".to_owned(),
            registry_addr: "10.0.0.13:7004".to_owned(),
            volume_addr: "10.0.0.14:7005".to_owned(),
        },
        svid: SvidPaths {
            cert_path: "/etc/rvisor/svid/cert.pem".to_owned(),
            key_path: "/etc/rvisor/svid/key.pem".to_owned(),
            trust_bundle_path: "/etc/rvisor/svid/trust-bundle.pem".to_owned(),
            renew_url: "https://api.us-east-1.rvisor.test:8443/v1/renew".to_owned(),
            trust_domain: Some("rvisor.test".to_owned()),
        },
        relays: RelayConfig {
            enable_data_relay: true,
            enable_pager: true,
        },
        supervise: SuperviseMode::Systemd,
        hardware: WorkerHardwareConfig {
            kvm: true,
            gpu_count: 2,
            labels,
        },
        worker: WorkerIdentityConfig {
            identity: Some("w-01".to_owned()),
            trust_domain: Some("rvisor.test".to_owned()),
        },
    }
}

#[test]
fn data_relay_systemd_unit_uses_explicit_flags_never_config() {
    let cfg = sample_worker_config();
    let unit = render_data_relay_systemd_unit(&cfg, "/usr/local/bin/rvisor-worker-data").unwrap();
    assert!(!unit.contains("--config"));
    assert!(unit.contains("ExecStart=/usr/local/bin/rvisor-worker-data"));
    assert!(unit.contains("--listen unix:///run/rvisor/data.sock"));
    assert!(unit.contains("--data-addr 10.0.0.12:7003"));
    assert!(unit.contains("--tls-cert /etc/rvisor/svid/cert.pem"));
    assert!(unit.contains("--tls-key /etc/rvisor/svid/key.pem"));
    assert!(unit.contains("--tls-trust-bundle /etc/rvisor/svid/trust-bundle.pem"));
    assert!(unit.contains("--tls-trust-domain rvisor.test"));
    assert!(unit.contains("--tls-region us-east-1"));

    // Without TCP data_addr, --tls-* flags must NOT be emitted (rvisor-worker-data rejects them).
    let mut no_upstream = cfg.clone();
    no_upstream.control_plane.data_addr.clear();
    let unit_local =
        render_data_relay_systemd_unit(&no_upstream, "/usr/local/bin/rvisor-worker-data").unwrap();
    assert!(!unit_local.contains("--config"));
    assert!(!unit_local.contains("--data-addr"));
    assert!(!unit_local.contains("--tls-cert"));

    let mut unix_upstream = cfg;
    unix_upstream.control_plane.data_addr = "unix:///run/rvisor/upstream-data.sock".to_owned();
    let unit_unix =
        render_data_relay_systemd_unit(&unix_upstream, "/usr/local/bin/rvisor-worker-data")
            .unwrap();
    assert!(unit_unix.contains("--data-addr unix:///run/rvisor/upstream-data.sock"));
    assert!(!unit_unix.contains("--tls-cert"));
}

#[test]
fn pager_systemd_unit_uses_explicit_flags_never_config() {
    let cfg = sample_worker_config();
    let unit = render_pager_systemd_unit(&cfg, "/usr/local/bin/rvisor-worker-pager").unwrap();
    assert!(!unit.contains("--config"));
    assert!(unit.contains("ExecStart=/usr/local/bin/rvisor-worker-pager"));
    assert!(unit.contains("--socket /run/rvisor/pager.sock"));
    assert!(unit.contains("--cache-dir /var/lib/rvisor/pager-cache"));
    assert!(unit.contains("--volume-addr 10.0.0.14:7005"));
    assert!(unit.contains("--tls-cert /etc/rvisor/svid/cert.pem"));
    assert!(unit.contains("--tls-key /etc/rvisor/svid/key.pem"));
    assert!(unit.contains("--tls-trust-bundle /etc/rvisor/svid/trust-bundle.pem"));
    assert!(unit.contains("--tls-trust-domain rvisor.test"));
    assert!(unit.contains("--tls-region us-east-1"));

    let mut no_vol = cfg;
    no_vol.control_plane.volume_addr.clear();
    let unit_no_vol =
        render_pager_systemd_unit(&no_vol, "/usr/local/bin/rvisor-worker-pager").unwrap();
    assert!(!unit_no_vol.contains("--config"));
    assert!(!unit_no_vol.contains("--volume-addr"));
    assert!(!unit_no_vol.contains("--tls-cert"));
}

#[test]
fn background_supervisor_script_passes_config_only_to_worker_and_explicit_flags_to_relays() {
    let cfg = sample_worker_config();
    let script = render_background_supervisor_script(
        Path::new("/etc/rvisor/worker.toml"),
        Path::new("/var/lib/rvisor/run"),
        &cfg,
    )
    .unwrap();

    let worker_line = script
        .lines()
        .find(|l| l.starts_with("supervise_loop rvisor-worker "))
        .expect("worker supervise_loop line");
    assert!(worker_line.contains("--config \"$CONFIG_PATH\""));

    let data_line = script
        .lines()
        .find(|l| l.starts_with("supervise_loop rvisor-worker-data "))
        .expect("data relay supervise_loop line");
    assert!(!data_line.contains("--config"));
    assert!(data_line.contains("'--listen' 'unix:///var/lib/rvisor/run/data.sock'"));
    assert!(data_line.contains("'--data-addr' '10.0.0.12:7003'"));
    assert!(data_line.contains("'--tls-cert' '/etc/rvisor/svid/cert.pem'"));

    let pager_line = script
        .lines()
        .find(|l| l.starts_with("supervise_loop rvisor-worker-pager "))
        .expect("pager supervise_loop line");
    assert!(!pager_line.contains("--config"));
    assert!(pager_line.contains("'--socket' '/var/lib/rvisor/run/pager.sock'"));
    assert!(pager_line.contains("'--cache-dir' '/var/lib/rvisor/run/pager-cache'"));
    assert!(pager_line.contains("'--volume-addr' '10.0.0.14:7005'"));
    assert!(pager_line.contains("'--tls-trust-domain' 'rvisor.test'"));
}

#[test]
fn unit_renderers_reject_control_chars_and_newlines() {
    let mut bad = sample_worker_config();
    bad.control_plane.data_addr = "10.0.0.12:7003\nExecStartPost=/bin/evil".to_owned();
    assert!(render_data_relay_systemd_unit(&bad, "/usr/local/bin/rvisor-worker-data").is_err());

    let mut bad_vol = sample_worker_config();
    bad_vol.control_plane.volume_addr = "10.0.0.14:7005\r\nBad=1".to_owned();
    assert!(render_pager_systemd_unit(&bad_vol, "/usr/local/bin/rvisor-worker-pager").is_err());
}
