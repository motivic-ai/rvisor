//! Unit and in-process TLS 1.3 tests for the shared HTTP/1.1 + HTTPS (`rustls`) client.

use std::fs;
use std::io::{BufReader, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rvisor_common::http1::{HttpLimits, HttpResponse, read_request, write_response};

use crate::fleet::enroll::{
    MintJoinTokenSpec, WorkerEnrollParams, enroll_worker_with_ca, fetch_trust_bundle_with_ca,
    mint_join_token_with_ca,
};
use crate::release::{
    S3Credentials, S3Location, S3UploadOptions, SigV4Timestamp, upload_signed_put,
};

use super::*;

struct TestTlsBundle {
    ca_cert_pem: Vec<u8>,
    server_config: Arc<rustls::ServerConfig>,
}

fn generate_test_tls_bundle(ca_cn: &str) -> TestTlsBundle {
    let tmp = tempfile::tempdir().expect("create temp dir for test certs");
    let ca_key = tmp.path().join("ca.key.pem");
    let ca_cert_pem_path = tmp.path().join("ca.cert.pem");
    let leaf_key_pem = tmp.path().join("leaf.key.pem");
    let leaf_key_der = tmp.path().join("leaf.key.der");
    let leaf_csr = tmp.path().join("leaf.csr");
    let leaf_ext = tmp.path().join("leaf.ext");
    let leaf_cert_der = tmp.path().join("leaf.cert.der");

    let run_openssl = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .output()
            .expect("spawn openssl");
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        ca_key.to_str().unwrap(),
        "-out",
        ca_cert_pem_path.to_str().unwrap(),
        "-days",
        "1",
        "-subj",
        &format!("/CN={ca_cn}"),
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        leaf_key_pem.to_str().unwrap(),
        "-out",
        leaf_csr.to_str().unwrap(),
        "-subj",
        "/CN=localhost",
    ]);
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        leaf_key_pem.to_str().unwrap(),
        "-outform",
        "DER",
        "-out",
        leaf_key_der.to_str().unwrap(),
    ]);
    fs::write(
        &leaf_ext,
        "basicConstraints=critical,CA:FALSE\n\
         keyUsage=critical,digitalSignature\n\
         extendedKeyUsage=serverAuth\n\
         subjectAltName=IP:127.0.0.1,DNS:localhost\n",
    )
    .expect("write leaf.ext");
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        leaf_csr.to_str().unwrap(),
        "-CA",
        ca_cert_pem_path.to_str().unwrap(),
        "-CAkey",
        ca_key.to_str().unwrap(),
        "-CAcreateserial",
        "-outform",
        "DER",
        "-out",
        leaf_cert_der.to_str().unwrap(),
        "-days",
        "1",
        "-extfile",
        leaf_ext.to_str().unwrap(),
    ]);

    let ca_cert_pem = fs::read(&ca_cert_pem_path).expect("read ca.cert.pem");
    let leaf_cert = CertificateDer::from(fs::read(&leaf_cert_der).expect("read leaf.cert.der"));
    let leaf_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
        fs::read(&leaf_key_der).expect("read leaf.key.der"),
    ));

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring provider supports default TLS versions")
        .with_no_client_auth()
        .with_single_cert(vec![leaf_cert], leaf_key)
        .expect("build ServerConfig");

    TestTlsBundle {
        ca_cert_pem,
        server_config: Arc::new(server_config),
    }
}

#[test]
fn parsed_http_url_accepts_http_and_https_and_rejects_malformed() {
    let https_default = ParsedHttpUrl::parse("https://enroll.rvisor.internal/api/").unwrap();
    assert_eq!(https_default.scheme, HttpScheme::Https);
    assert_eq!(https_default.host, "enroll.rvisor.internal");
    assert_eq!(https_default.port, 443);
    assert_eq!(https_default.host_header, "enroll.rvisor.internal");
    assert_eq!(https_default.connect_addr, "enroll.rvisor.internal:443");
    assert_eq!(https_default.base_path, "/api");

    let http_default = ParsedHttpUrl::parse("http://127.0.0.1").unwrap();
    assert_eq!(http_default.scheme, HttpScheme::Http);
    assert_eq!(http_default.port, 80);
    assert_eq!(http_default.connect_addr, "127.0.0.1:80");

    let https_v6 = ParsedHttpUrl::parse("https://[::1]:8443/v1/").unwrap();
    assert_eq!(https_v6.scheme, HttpScheme::Https);
    assert_eq!(https_v6.host, "::1");
    assert_eq!(https_v6.port, 8443);
    assert_eq!(https_v6.host_header, "[::1]:8443");
    assert_eq!(https_v6.connect_addr, "[::1]:8443");
    assert_eq!(https_v6.base_path, "/v1");
    assert!(https_v6.server_name().is_ok());

    for bad in [
        "",
        "ftp://example.com",
        "https://",
        "https://127.0.0.1:8443/a b",
        "https://127.0.0.1:8443\r\nX-Inject: 1",
        "https://127.0.0.1:8443?q=1",
        "https://127.0.0.1:8443#frag",
        "https://user:pass@127.0.0.1:8443",
        "https://[::1:8443",
        "https://[::1]junk",
        "https://127.0.0.1:0",
        "https://127.0.0.1:notaport",
        "https://:8443",
    ] {
        assert!(
            ParsedHttpUrl::parse(bad).is_err(),
            "expected `{bad}` to be rejected"
        );
    }
}

#[test]
fn https_s3_put_and_enrollment_roundtrip_and_untrusted_ca_rejection() {
    let tls = generate_test_tls_bundle("rvisor-https-test-ca");
    let untrusted = generate_test_tls_bundle("rvisor-untrusted-ca");

    // 1. In-process TLS 1.3 mock S3 server (handles 2 PUTs + 1 rejected untrusted handshake).
    let s3_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let s3_addr = s3_listener.local_addr().unwrap();
    let s3_cfg = Arc::clone(&tls.server_config);
    let captured_targets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured_targets);

    let s3_server = thread::spawn(move || {
        // 2 valid PUTs
        for _ in 0..2 {
            let (tcp, _) = s3_listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::clone(&s3_cfg)).unwrap();
            let tls_stream = rustls::StreamOwned::new(conn, tcp);
            let mut reader = BufReader::new(tls_stream);
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.method, "PUT");
            captured_srv.lock().unwrap().push(req.target);
            let mut stream = reader.into_inner();
            write_response(&mut stream, &HttpResponse::new(200, "OK")).unwrap();
            let _ = stream.flush();
        }
        // 1 untrusted client connection (handshake fails on client side)
        if let Ok((tcp, _)) = s3_listener.accept() {
            let conn = rustls::ServerConnection::new(Arc::clone(&s3_cfg)).unwrap();
            let mut tls_stream = rustls::StreamOwned::new(conn, tcp);
            let mut reader = BufReader::new(&mut tls_stream);
            let _ = read_request(&mut reader, &HttpLimits::default());
        }
    });

    let loc = S3Location {
        bucket: "tls-bucket".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: Some(format!("https://{s3_addr}")),
        path_style: true,
    };
    let creds = S3Credentials {
        access_key_id: "AKIA_TLS".to_owned(),
        secret_access_key: "SECRET_TLS".to_owned(),
        session_token: None,
    };
    let ts = SigV4Timestamp::from_unix_secs(1_750_000_000);
    let files = vec![
        (
            "SHA256SUMS".to_owned(),
            b"abc  bin\n".to_vec(),
            "text/plain",
        ),
        (
            "manifest.json".to_owned(),
            b"{\"version\":\"0.2.0\"}".to_vec(),
            "application/json",
        ),
    ];

    let uploaded = upload_signed_put(
        &loc,
        "releases/0.2.0/x86_64",
        &files,
        &creds,
        &ts,
        &S3UploadOptions {
            ca_cert_pem: Some(&tls.ca_cert_pem),
        },
    )
    .expect("HTTPS S3 PUT with trusted CA must succeed");
    assert_eq!(uploaded.len(), 2);
    assert_eq!(uploaded[0], "releases/0.2.0/x86_64/SHA256SUMS");
    assert_eq!(uploaded[1], "releases/0.2.0/x86_64/manifest.json");

    // Untrusted CA must fail TLS verification.
    let untrusted_err = upload_signed_put(
        &loc,
        "releases/0.2.0/x86_64",
        &files[..1],
        &creds,
        &ts,
        &S3UploadOptions {
            ca_cert_pem: Some(&untrusted.ca_cert_pem),
        },
    )
    .expect_err("HTTPS S3 PUT with untrusted CA must fail");
    assert!(!untrusted_err.is_empty());
    s3_server.join().unwrap();
    assert_eq!(captured_targets.lock().unwrap().len(), 2);

    // 2. In-process TLS 1.3 enrollment server (mint + enroll + trust-bundle).
    let enroll_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let enroll_addr = enroll_listener.local_addr().unwrap();
    let enroll_cfg = Arc::clone(&tls.server_config);

    let enroll_server = thread::spawn(move || {
        // POST /v1/join-tokens
        {
            let (tcp, _) = enroll_listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::clone(&enroll_cfg)).unwrap();
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.target, "/v1/join-tokens");
            let mut resp = HttpResponse::new(201, "Created");
            resp.headers
                .push(("Content-Type".to_owned(), "application/json".to_owned()));
            resp.body = br#"{
                "token_id": "tok-tls",
                "token": "rvj_tlstoken123456",
                "issued_at_unix_secs": 1750000000,
                "expires_at_unix_secs": 1750000900,
                "max_uses": 1,
                "region": "us-east-1"
            }"#
            .to_vec();
            let mut stream = reader.into_inner();
            write_response(&mut stream, &resp).unwrap();
            let _ = stream.flush();
        }
        // POST /v1/enroll
        {
            let (tcp, _) = enroll_listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::clone(&enroll_cfg)).unwrap();
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.target, "/v1/enroll");
            let mut resp = HttpResponse::new(200, "OK");
            resp.headers
                .push(("Content-Type".to_owned(), "application/json".to_owned()));
            resp.body = br#"{
                "version": "0.2.0",
                "worker_id": "worker-tls-1",
                "spiffe_uri": "spiffe://rvisor.test/region/us-east-1/worker/worker-tls-1",
                "svid_cert_pem": "-----BEGIN CERTIFICATE-----\nCERT\n-----END CERTIFICATE-----\n",
                "svid_key_pem": "-----BEGIN PRIVATE KEY-----\nKEY\n-----END PRIVATE KEY-----\n",
                "trust_bundle_pem": "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n",
                "expires_at_unix_secs": 1750003600,
                "control_plane": {
                    "api_internal_url": "https://api.rvisor.test:8443",
                    "scheduler_addr": "10.0.0.10:7001"
                }
            }"#
            .to_vec();
            let mut stream = reader.into_inner();
            write_response(&mut stream, &resp).unwrap();
            let _ = stream.flush();
        }
        // GET /v1/trust-bundle
        {
            let (tcp, _) = enroll_listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::clone(&enroll_cfg)).unwrap();
            let mut reader = BufReader::new(rustls::StreamOwned::new(conn, tcp));
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            assert_eq!(req.target, "/v1/trust-bundle");
            let mut resp = HttpResponse::new(200, "OK");
            resp.body = b"-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n".to_vec();
            let mut stream = reader.into_inner();
            write_response(&mut stream, &resp).unwrap();
            let _ = stream.flush();
        }
    });

    let enroll_url = format!("https://{enroll_addr}");
    let issued = mint_join_token_with_ca(
        &enroll_url,
        "admin-tls-secret",
        &MintJoinTokenSpec {
            max_uses: Some(1),
            region: Some("us-east-1".to_owned()),
            ..Default::default()
        },
        Some(&tls.ca_cert_pem),
    )
    .expect("HTTPS mint_join_token must succeed");
    assert_eq!(issued.token, "rvj_tlstoken123456");

    let bundle = enroll_worker_with_ca(
        &enroll_url,
        &WorkerEnrollParams {
            join_token: Some(issued.token),
            region: Some("us-east-1".to_owned()),
            ..Default::default()
        },
        Some(&tls.ca_cert_pem),
    )
    .expect("HTTPS enroll_worker must succeed");
    assert_eq!(bundle.worker_id, "worker-tls-1");

    let pem = fetch_trust_bundle_with_ca(&enroll_url, Some(&tls.ca_cert_pem))
        .expect("HTTPS fetch_trust_bundle must succeed");
    assert_eq!(pem, bundle.trust_bundle_pem);

    enroll_server.join().unwrap();
}
