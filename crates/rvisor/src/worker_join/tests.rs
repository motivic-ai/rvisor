use std::collections::BTreeMap;
use std::fs;
use std::io::BufReader;
use std::net::TcpListener;
use std::path::Path;
use std::thread;

use rvisor_common::http1::{HttpLimits, HttpResponse, read_request, write_response};

use super::*;

#[test]
fn worker_config_toml_roundtrip_and_validation() {
    let mut labels = BTreeMap::new();
    labels.insert("arch".to_owned(), "x86_64".to_owned());
    labels.insert("gpu_model".to_owned(), "h100".to_owned());

    let cfg = WorkerTomlConfig {
        spiffe_uri: None,
        version: "0.2.0".to_owned(),
        region: "us-east-1".to_owned(),
        az: "us-east-1a".to_owned(),
        spot: true,
        private_addr: "10.0.1.15".to_owned(),
        advertise_addr: "203.0.113.15".to_owned(),
        control_plane: ControlPlaneEndpoints {
            api_internal_url: "https://cp.us-east-1.internal:8443".to_owned(),
            scheduler_addr: "10.0.0.10:9001".to_owned(),
            edge_addr: "10.0.0.11:9002".to_owned(),
            data_addr: "10.0.0.12:9003".to_owned(),
            registry_addr: "10.0.0.13:9004".to_owned(),
            volume_addr: "10.0.0.14:9005".to_owned(),
        },
        svid: SvidPaths {
            cert_path: "/etc/rvisor/svid/worker.crt".to_owned(),
            key_path: "/etc/rvisor/svid/worker.key".to_owned(),
            trust_bundle_path: "/etc/rvisor/svid/trust-bundle.pem".to_owned(),
            renew_url: "https://cp.us-east-1.internal:8443/internal/v1/workers/svid/renew"
                .to_owned(),
            trust_domain: Some("rvisor.test".to_owned()),
        },
        relays: RelayConfig {
            enable_data_relay: true,
            enable_pager: false,
        },
        supervise: SuperviseMode::Systemd,
        hardware: WorkerHardwareConfig {
            kvm: true,
            gpu_count: 8,
            labels,
        },
        worker: WorkerIdentityConfig {
            identity: Some("worker-01".to_owned()),
            trust_domain: Some("rvisor.test".to_owned()),
        },
    };
    cfg.validate().unwrap();

    let rendered = cfg.render_toml();
    let parsed = WorkerTomlConfig::parse_toml(&rendered).unwrap();
    assert_eq!(parsed, cfg);

    // Verify `rvisor-worker`'s canonical TOML parser accepts the rendered document verbatim.
    let worker_loaded = rvisor_worker::parse_worker_toml(&rendered).unwrap();
    assert_eq!(worker_loaded.region.as_deref(), Some("us-east-1"));
    assert_eq!(worker_loaded.worker.identity.as_deref(), Some("worker-01"));
    assert_eq!(
        worker_loaded.svid.trust_domain.as_deref(),
        Some("rvisor.test")
    );

    // Missing required field fails validation.
    let mut invalid = cfg;
    invalid.region.clear();
    assert!(invalid.validate().is_err());
}

#[test]
fn detect_parsers_and_supervise_rendering() {
    let meminfo = "MemTotal:       32768000 kB\nMemFree:        12000000 kB\n";
    assert_eq!(parse_proc_meminfo_mib(meminfo), Some(32_000));

    let smi =
        "GPU 0: NVIDIA H100 80GB HBM3 (UUID: GPU-1)\nGPU 1: NVIDIA H100 80GB HBM3 (UUID: GPU-2)\n";
    assert_eq!(parse_nvidia_smi_list(smi), 2);
    assert_eq!(parse_nvidia_smi_list(""), 0);

    assert_eq!(SuperviseMode::Auto.resolve(true), SuperviseMode::Systemd);
    assert_eq!(
        SuperviseMode::Auto.resolve(false),
        SuperviseMode::Background
    );

    let unit = render_worker_systemd_unit(
        Path::new("/etc/rvisor/worker.toml"),
        "/usr/local/bin/rvisor-worker",
    )
    .unwrap();
    assert!(
        unit.contains("ExecStart=/usr/local/bin/rvisor-worker --config /etc/rvisor/worker.toml")
    );
    assert!(unit.contains("Restart=always"));
    assert!(unit.contains("LimitNOFILE=1048576"));

    let cfg = WorkerTomlConfig {
        version: "0.2.0".to_owned(),
        region: "us-east-1".to_owned(),
        control_plane: ControlPlaneEndpoints {
            api_internal_url: "https://cp.internal:8443".to_owned(),
            data_addr: "10.0.0.12:7003".to_owned(),
            volume_addr: "10.0.0.14:7005".to_owned(),
            ..Default::default()
        },
        svid: SvidPaths {
            cert_path: "/etc/rvisor/svid/cert.pem".to_owned(),
            key_path: "/etc/rvisor/svid/key.pem".to_owned(),
            trust_bundle_path: "/etc/rvisor/svid/trust-bundle.pem".to_owned(),
            renew_url: String::new(),
            trust_domain: Some("rvisor.test".to_owned()),
        },
        relays: RelayConfig::default(),
        ..Default::default()
    };
    let bg = render_background_supervisor_script(
        Path::new("/etc/rvisor/worker.toml"),
        Path::new("/var/lib/rvisor/run"),
        &cfg,
    )
    .unwrap();
    assert!(bg.contains("supervise_loop rvisor-worker "));
    assert!(bg.contains("supervise_loop rvisor-worker-data "));
    assert!(bg.contains("supervise_loop rvisor-worker-pager "));
}

#[test]
fn worker_join_enrolls_against_mock_http_and_writes_0600_svid() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/internal/v1/workers/enroll");
        let body_str = String::from_utf8_lossy(&req.body);
        assert!(body_str.contains("rvj_testtoken12345"));
        assert!(body_str.contains("us-west-2"));

        let resp_body = r#"{
            "worker_id": "wrk_0123456789abcdefgh",
            "version": "0.2.0",
            "svid_cert_pem": "-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----\n",
            "svid_key_pem": "-----BEGIN PRIVATE KEY-----\nKEY\n-----END PRIVATE KEY-----\n",
            "trust_bundle_pem": "-----BEGIN CERTIFICATE-----\nCA\n-----END CERTIFICATE-----\n",
            "control_plane": {
                "scheduler_addr": "10.0.0.1:9001",
                "edge_addr": "10.0.0.2:9002",
                "data_addr": "10.0.0.3:9003",
                "registry_addr": "10.0.0.4:9004",
                "volume_addr": "10.0.0.5:9005"
            }
        }"#;
        let mut resp = HttpResponse::new(200, "OK");
        resp.headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        resp.body = resp_body.as_bytes().to_vec();
        write_response(&mut stream, &resp).unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let opts = WorkerJoinOptions {
        api_internal_url: format!("http://{addr}"),
        auth: JoinAuth::Token("rvj_testtoken12345".to_owned()),
        config_path: dir.path().join("worker.toml"),
        svid_dir: dir.path().join("svid"),
        region: "us-west-2".to_owned(),
        az: "us-west-2a".to_owned(),
        spot: true,
        private_addr: Some("10.0.1.9".to_owned()),
        advertise_addr: Some("198.51.100.9".to_owned()),
        supervise: SuperviseMode::Auto,
        unit_out_dir: Some(dir.path().join("units")),
        ca_cert_pem: None,
        start: false,
        dry_run: false,
    };
    let fake_probe = HostHardwareProbe {
        arch: "x86_64".to_owned(),
        cpu_cores: 16,
        ram_mib: 65_536,
        has_kvm: true,
        gpu_count: 1,
        has_systemd: true,
    };

    let result = execute_worker_join(&opts, Some(fake_probe)).unwrap();
    server.join().unwrap();

    assert_eq!(result.worker_id, "wrk_0123456789abcdefgh");
    assert_eq!(result.effective_supervise, SuperviseMode::Systemd);
    assert!(opts.config_path.exists());
    assert!(opts.svid_dir.join("worker.key").exists());
    assert!(dir.path().join("units/rvisor-worker.service").exists());
    let data_unit =
        fs::read_to_string(dir.path().join("units/rvisor-worker-data.service")).unwrap();
    assert!(!data_unit.contains("--config"));
    assert!(data_unit.contains("--listen unix://"));
    let pager_unit =
        fs::read_to_string(dir.path().join("units/rvisor-worker-pager.service")).unwrap();
    assert!(!pager_unit.contains("--config"));
    assert!(pager_unit.contains("--socket "));
    assert!(pager_unit.contains("--cache-dir "));

    let parsed =
        WorkerTomlConfig::parse_toml(&fs::read_to_string(&opts.config_path).unwrap()).unwrap();
    assert_eq!(parsed.region, "us-west-2");
    assert!(parsed.spot);
    assert_eq!(parsed.control_plane.scheduler_addr, "10.0.0.1:9001");
    assert!(rvisor_worker::load_worker_toml(&opts.config_path).is_ok());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(opts.svid_dir.join("worker.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
}
