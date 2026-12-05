//! Unit tests for the live SVID enrollment HTTP client and `worker.toml` writer.

use std::collections::BTreeMap;
use std::fs;
use std::io::BufReader;
use std::net::TcpListener;
use std::thread;

use rvisor_common::http1::{HttpLimits, HttpResponse, read_request, write_response};

use super::*;

#[test]
fn debug_redacts_secrets_and_private_keys() {
    let issued = IssuedJoinTokenInfo {
        token_id: "tok-01".to_owned(),
        token: "rvj_super_secret_token".to_owned(),
        issued_at_unix_secs: 1000,
        expires_at_unix_secs: 1900,
        max_uses: 1,
        region: Some("us-east-1".to_owned()),
        az: None,
        spot_only: None,
    };
    let dbg_issued = format!("{issued:?}");
    assert!(!dbg_issued.contains("rvj_super_secret_token"));
    assert!(dbg_issued.contains("tok-01"));

    let params = WorkerEnrollParams {
        join_token: Some("rvj_another_secret".to_owned()),
        attestation: Some(AttestationSpec {
            provider: "aws".to_owned(),
            evidence: "secret-evidence-bytes".to_owned(),
        }),
        region: Some("us-east-1".to_owned()),
        az: None,
        spot: Some(false),
        hostname: Some("worker-01".to_owned()),
    };
    let dbg_params = format!("{params:?}");
    assert!(!dbg_params.contains("rvj_another_secret"));
    assert!(!dbg_params.contains("secret-evidence-bytes"));

    let bundle = EnrolledWorkerBundle {
        version: "0.1.0".to_owned(),
        worker_id: "worker-0001".to_owned(),
        spiffe_uri: "spiffe://rvisor.test/region/us-east-1/worker/worker-0001".to_owned(),
        svid_cert_pem: "CERT".to_owned(),
        svid_key_pem: "PRIVATE-KEY-SECRET".to_owned(),
        trust_bundle_pem: "BUNDLE".to_owned(),
        expires_at_unix_secs: 2000,
        control_plane: EnrolledControlPlane::default(),
    };
    let dbg_bundle = format!("{bundle:?}");
    assert!(!dbg_bundle.contains("PRIVATE-KEY-SECRET"));
    assert!(dbg_bundle.contains("worker-0001"));
}

#[test]
fn extract_trust_domain_parses_spiffe_uri() {
    assert_eq!(
        extract_trust_domain_from_spiffe("spiffe://rvisor.test/region/us-east-1/worker/w1"),
        Some("rvisor.test")
    );
    assert_eq!(
        extract_trust_domain_from_spiffe("https://example.com"),
        None
    );
    assert_eq!(extract_trust_domain_from_spiffe("spiffe:///bad"), None);
}

#[test]
fn mint_enroll_and_trust_bundle_roundtrip_over_http1() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        // 1. POST /v1/join-tokens
        {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.method, "POST");
            assert_eq!(req.target, "/v1/join-tokens");
            assert_eq!(req.header("authorization"), Some("Bearer admin-secret"));
            let body = String::from_utf8_lossy(&req.body);
            assert!(body.contains("\"region\":\"us-east-1\""));
            assert!(body.contains("\"max_uses\":1"));

            let mut resp = HttpResponse::new(201, "Created");
            resp.headers
                .push(("Content-Type".to_owned(), "application/json".to_owned()));
            resp.body = br#"{
                "token_id": "tok-abc",
                "token": "rvj_mocktoken123456",
                "issued_at_unix_secs": 1750000000,
                "expires_at_unix_secs": 1750000900,
                "max_uses": 1,
                "region": "us-east-1",
                "spot_only": true
            }"#
            .to_vec();
            write_response(&mut stream, &resp).unwrap();
        }

        // 2. POST /v1/enroll
        {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.method, "POST");
            assert_eq!(req.target, "/v1/enroll");
            let body = String::from_utf8_lossy(&req.body);
            assert!(body.contains("\"join_token\":\"rvj_mocktoken123456\""));
            assert!(body.contains("\"region\":\"us-east-1\""));
            assert!(body.contains("\"spot\":true"));

            let mut resp = HttpResponse::new(200, "OK");
            resp.headers
                .push(("Content-Type".to_owned(), "application/json".to_owned()));
            resp.body = br#"{
                "version": "0.1.0",
                "worker_id": "worker-0001",
                "spiffe_uri": "spiffe://rvisor.test/region/us-east-1/worker/worker-0001",
                "svid_cert_pem": "-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----\n",
                "svid_key_pem": "-----BEGIN PRIVATE KEY-----\nKEY\n-----END PRIVATE KEY-----\n",
                "trust_bundle_pem": "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n",
                "expires_at_unix_secs": 1750003600,
                "control_plane": {
                    "api_internal_url": "https://api.rvisor.test:8443",
                    "scheduler_addr": "10.0.0.10:7001",
                    "edge_addr": "10.0.0.11:7002"
                }
            }"#
            .to_vec();
            write_response(&mut stream, &resp).unwrap();
        }

        // 3. GET /v1/trust-bundle
        {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.method, "GET");
            assert_eq!(req.target, "/v1/trust-bundle");

            let mut resp = HttpResponse::new(200, "OK");
            resp.headers.push((
                "Content-Type".to_owned(),
                "application/x-pem-file".to_owned(),
            ));
            resp.body = b"-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n".to_vec();
            write_response(&mut stream, &resp).unwrap();
        }
    });

    let base_url = format!("http://{addr}");

    let issued = mint_join_token(
        &base_url,
        "admin-secret",
        &MintJoinTokenSpec {
            ttl_secs: Some(900),
            max_uses: Some(1),
            region: Some("us-east-1".to_owned()),
            az: None,
            spot_only: Some(true),
        },
    )
    .unwrap();
    assert_eq!(issued.token_id, "tok-abc");
    assert_eq!(issued.token, "rvj_mocktoken123456");
    assert_eq!(issued.max_uses, 1);
    assert_eq!(issued.spot_only, Some(true));

    let bundle = enroll_worker(
        &base_url,
        &WorkerEnrollParams {
            join_token: Some(issued.token),
            attestation: None,
            region: Some("us-east-1".to_owned()),
            az: None,
            spot: Some(true),
            hostname: Some("host-1".to_owned()),
        },
    )
    .unwrap();
    assert_eq!(bundle.worker_id, "worker-0001");
    assert_eq!(
        bundle.spiffe_uri,
        "spiffe://rvisor.test/region/us-east-1/worker/worker-0001"
    );
    assert_eq!(bundle.control_plane.scheduler_addr, "10.0.0.10:7001");

    let trust_pem = fetch_trust_bundle(&base_url).unwrap();
    assert_eq!(trust_pem, bundle.trust_bundle_pem);

    server.join().unwrap();

    // Write artifacts and verify 0600 permissions + worker.toml content.
    let dir = tempfile::tempdir().unwrap();
    let mut labels = BTreeMap::new();
    labels.insert("arch".to_owned(), "x86_64".to_owned());
    labels.insert("nvidia.com/gpu".to_owned(), "h100".to_owned());

    let written = write_enrolled_worker_artifacts(
        &bundle,
        &WorkerArtifactWriteOptions {
            output_dir: dir.path().to_path_buf(),
            region: "us-east-1".to_owned(),
            az: Some("us-east-1a".to_owned()),
            spot: true,
            private_addr: Some("10.0.1.5:7100".to_owned()),
            advertise_addr: None,
            supervise: SuperviseMode::Systemd,
            renew_url: None,
            hardware_kvm: true,
            hardware_gpu_count: 2,
            hardware_labels: labels,
        },
    )
    .unwrap();

    assert!(written.cert_path.exists());
    assert!(written.key_path.exists());
    assert!(written.trust_bundle_path.exists());
    assert!(written.config_path.exists());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&written.key_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let toml = fs::read_to_string(&written.config_path).unwrap();
    assert!(toml.contains("region = \"us-east-1\""));
    assert!(toml.contains("scheduler_addr = \"10.0.0.10:7001\""));
    assert!(toml.contains("identity = \"worker-0001\""));
    assert!(toml.contains("trust_domain = \"rvisor.test\""));
    assert!(toml.contains("\"nvidia.com/gpu\" = \"h100\""));
    assert!(toml.contains("arch = \"x86_64\""));
    assert!(!toml.contains("BEGIN PRIVATE KEY"));

    // Verify canonical worker.toml parses cleanly via rvisor-worker's #3100 loader.
    let loaded = rvisor_worker::load_worker_toml(&written.config_path).unwrap();
    assert_eq!(loaded.region.as_deref(), Some("us-east-1"));
    assert_eq!(loaded.worker.identity.as_deref(), Some("worker-0001"));
    assert_eq!(loaded.svid.trust_domain.as_deref(), Some("rvisor.test"));
}

#[test]
fn enrollment_url_and_token_validation_rejects_malformed_inputs() {
    let ok_https = ParsedHttpUrl::parse("https://enroll.local:8443").unwrap();
    assert_eq!(ok_https.connect_addr, "enroll.local:8443");

    for bad_url in [
        "",
        "ftp://enroll.local:8443",
        "http://127.0.0.1:8080/a b",
        "http://127.0.0.1:8080\r\nX-Inject: 1",
        "http://127.0.0.1:8080?foo=bar",
        "http://127.0.0.1:8080#frag",
        "http://user:pass@127.0.0.1:8080",
        "http://[::1:8080",
        "http://[::1]junk",
        "http://127.0.0.1:0",
        "http://127.0.0.1:notaport",
        "http://:8080",
    ] {
        assert!(
            ParsedHttpUrl::parse(bad_url).is_err(),
            "expected `{bad_url}` to be rejected"
        );
    }

    let ok_v6 = ParsedHttpUrl::parse("http://[::1]:9090/enroll/").unwrap();
    assert_eq!(ok_v6.connect_addr, "[::1]:9090");
    assert_eq!(ok_v6.base_path, "/enroll");

    let err = mint_join_token(
        "http://127.0.0.1:9090",
        "bad\r\nAuthorization: x",
        &MintJoinTokenSpec::default(),
    )
    .unwrap_err();
    assert!(err.contains("control characters"));
}

#[test]
fn build_enrolled_worker_config_strips_control_chars_from_spiffe_uri_comment() {
    let bundle = EnrolledWorkerBundle {
        version: "1".to_owned(),
        worker_id: "worker-0002".to_owned(),
        spiffe_uri: "spiffe://rvisor.test/worker/w2\nspot = true\r#injected".to_owned(),
        svid_cert_pem: String::new(),
        svid_key_pem: String::new(),
        trust_bundle_pem: String::new(),
        expires_at_unix_secs: 0,
        control_plane: EnrolledControlPlane {
            api_internal_url: "http://10.0.0.1:8081".to_owned(),
            scheduler_addr: "10.0.0.1:7001".to_owned(),
            edge_addr: None,
            data_addr: None,
            registry_addr: None,
            volume_addr: None,
        },
    };
    let paths = WrittenWorkerArtifacts {
        cert_path: PathBuf::from("/etc/rvisor/svid/cert.pem"),
        key_path: PathBuf::from("/etc/rvisor/svid/key.pem"),
        trust_bundle_path: PathBuf::from("/etc/rvisor/svid/trust-bundle.pem"),
        config_path: PathBuf::from("/etc/rvisor/worker.toml"),
    };
    let cfg = build_enrolled_worker_config(
        &bundle,
        &paths,
        &WorkerArtifactWriteOptions {
            output_dir: PathBuf::from("/etc/rvisor"),
            region: "us-east-1".to_owned(),
            az: None,
            spot: false,
            private_addr: None,
            advertise_addr: None,
            supervise: SuperviseMode::Systemd,
            renew_url: None,
            hardware_kvm: false,
            hardware_gpu_count: 0,
            hardware_labels: BTreeMap::new(),
        },
    );
    let toml = cfg.render_toml();
    assert!(!toml.contains("\nspot = true\r"));
    assert!(toml.contains("\nspot = false\n"));
}
