use std::fs;
use std::io::BufReader;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use rvisor_common::http1::{HttpLimits, HttpResponse, read_request, write_response};

use super::*;

#[test]
fn ed25519_sign_verify_and_tamper_rejection() {
    let (pkcs8, pub_b64) = generate_ed25519_keypair().unwrap();
    let (_other_pkcs8, other_pub_b64) = generate_ed25519_keypair().unwrap();

    let mut manifest = ReleaseManifest {
        version: "0.2.0".to_owned(),
        arch: "x86_64".to_owned(),
        artifacts: vec![ReleaseArtifact {
            name: "rvisor-worker".to_owned(),
            filename: "rvisor-worker".to_owned(),
            sha256: sha256_bytes(b"worker-elf-payload"),
            size_bytes: 18,
        }],
        created_at_unix_ms: 1_750_000_000_000,
        signature_ed25519_b64: String::new(),
        public_key_ed25519_b64: String::new(),
    };
    manifest.sign(&pkcs8).unwrap();
    assert_eq!(manifest.public_key_ed25519_b64, pub_b64);
    manifest.verify(Some(&pub_b64)).unwrap();

    // JSON roundtrip preserves signature validity.
    let parsed = ReleaseManifest::from_json_str(&manifest.to_json_pretty()).unwrap();
    parsed.verify(Some(&pub_b64)).unwrap();

    // Wrong expected public key is rejected.
    assert!(parsed.verify(Some(&other_pub_b64)).is_err());

    // Tampering with any signed field invalidates the signature.
    let mut tampered = parsed.clone();
    tampered.version = "0.2.1".to_owned();
    assert!(tampered.verify(Some(&pub_b64)).is_err());

    let mut tampered_art = parsed;
    tampered_art.artifacts[0].size_bytes += 1;
    assert!(tampered_art.verify(Some(&pub_b64)).is_err());
}

#[test]
fn sha256sums_render_and_verify() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("rvisor-worker"), b"alpha-binary").unwrap();
    fs::write(dir.path().join("rvisor-warden"), b"beta-binary").unwrap();

    let (h1, s1) = sha256_file(&dir.path().join("rvisor-worker")).unwrap();
    let (h2, s2) = sha256_file(&dir.path().join("rvisor-warden")).unwrap();
    let sums = render_sha256sums(&[
        ReleaseArtifact {
            name: "rvisor-worker".to_owned(),
            filename: "rvisor-worker".to_owned(),
            sha256: h1,
            size_bytes: s1,
        },
        ReleaseArtifact {
            name: "rvisor-warden".to_owned(),
            filename: "rvisor-warden".to_owned(),
            sha256: h2,
            size_bytes: s2,
        },
    ]);

    // Sorted alphabetically by filename.
    let lines: Vec<&str> = sums.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].ends_with("  rvisor-warden"));
    assert!(lines[1].ends_with("  rvisor-worker"));

    assert_eq!(verify_sha256sums(dir.path(), &sums).unwrap(), 2);

    // Corrupting a file fails verification.
    fs::write(dir.path().join("rvisor-worker"), b"tampered").unwrap();
    assert!(verify_sha256sums(dir.path(), &sums).is_err());
}

#[test]
fn release_source_parses_s3_https_and_local() {
    let s3 = ReleaseSource::parse("s3://rvisor-releases/prod/", Some("us-west-2"), None).unwrap();
    assert_eq!(
        s3,
        ReleaseSource::S3 {
            bucket: "rvisor-releases".to_owned(),
            prefix: "prod".to_owned(),
            region: "us-west-2".to_owned(),
            endpoint: None,
        }
    );
    assert_eq!(
        s3.release_subpath("0.2.0", "x86_64"),
        "prod/releases/0.2.0/x86_64"
    );

    let https = ReleaseSource::parse("https://releases.example.com/rvisor/", None, None).unwrap();
    assert_eq!(
        https,
        ReleaseSource::HttpsUrl("https://releases.example.com/rvisor".to_owned())
    );

    let local = ReleaseSource::parse("/var/lib/rvisor/releases", None, None).unwrap();
    assert!(matches!(local, ReleaseSource::LocalDir(_)));
}

#[test]
fn sigv4_timestamp_and_presigned_url_are_deterministic_and_well_formed() {
    // 2013-05-24T00:00:00Z = 1369353600
    let ts = SigV4Timestamp::from_unix_secs(1_369_353_600);
    assert_eq!(ts.date_stamp, "20130524");
    assert_eq!(ts.amz_date, "20130524T000000Z");

    let creds = S3Credentials {
        access_key_id: "AKIAIOSFODNN7EXAMPLE".to_owned(),
        secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_owned(),
        session_token: None,
    };
    let loc_vh = S3Location {
        bucket: "rvisor-releases".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: None,
        path_style: false,
    };
    let url1 = presign_get_url(
        &loc_vh,
        "releases/0.2.0/x86_64/rvisor-bundle.tar.gz",
        &creds,
        &ts,
        900,
    )
    .unwrap();
    let url2 = presign_get_url(
        &loc_vh,
        "releases/0.2.0/x86_64/rvisor-bundle.tar.gz",
        &creds,
        &ts,
        900,
    )
    .unwrap();
    assert_eq!(url1, url2);
    assert!(url1.starts_with(
        "https://rvisor-releases.s3.us-east-1.amazonaws.com/releases/0.2.0/x86_64/rvisor-bundle.tar.gz?"
    ));
    assert!(url1.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    assert!(url1.contains("X-Amz-Date=20130524T000000Z"));
    assert!(url1.contains("X-Amz-Expires=900"));
    assert!(url1.contains("X-Amz-SignedHeaders=host"));
    assert!(url1.contains("&X-Amz-Signature="));
    // Credentials secret must NEVER leak into the presigned URL.
    assert!(!url1.contains(&creds.secret_access_key));

    // Path-style custom endpoint (MinIO / R2) + session token.
    let loc_path = S3Location {
        bucket: "rvisor-releases".to_owned(),
        region: "auto".to_owned(),
        endpoint: Some("http://127.0.0.1:9000".to_owned()),
        path_style: true,
    };
    let mut creds_tok = creds;
    creds_tok.session_token = Some("sess-tok-123".to_owned());
    let url_path = presign_get_url(
        &loc_path,
        "releases/0.2.0/arm64/manifest.json",
        &creds_tok,
        &ts,
        300,
    )
    .unwrap();
    assert!(
        url_path.starts_with(
            "http://127.0.0.1:9000/rvisor-releases/releases/0.2.0/arm64/manifest.json?"
        )
    );
    assert!(url_path.contains("X-Amz-Security-Token=sess-tok-123"));

    // Invalid expiry is rejected.
    assert!(presign_get_url(&loc_path, "a", &creds_tok, &ts, 0).is_err());
    assert!(presign_get_url(&loc_path, "a", &creds_tok, &ts, 604_801).is_err());
}

#[test]
fn package_and_atomic_mock_s3_upload() {
    let src = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    fs::write(src.path().join("rvisor-worker"), b"worker-binary-bytes").unwrap();
    fs::write(src.path().join("rvisor-warden"), b"warden-binary-bytes").unwrap();

    let (pkcs8, pub_b64) = generate_ed25519_keypair().unwrap();
    let pkg = package_release_dir(
        "0.2.0",
        "x86_64",
        src.path(),
        &pkcs8,
        1_750_000_000_000,
        Some(out.path()),
    )
    .unwrap();
    pkg.manifest.verify(Some(&pub_b64)).unwrap();

    let local_dir = out.path().join("releases/0.2.0/x86_64");
    assert_eq!(verify_sha256sums(&local_dir, &pkg.sha256sums).unwrap(), 2);

    // Mock S3 HTTP/1.1 server capturing upload order & headers.
    struct CapturedPut {
        target: String,
        auth: String,
        sha: String,
        body: Vec<u8>,
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let received: Arc<Mutex<Vec<CapturedPut>>> = Arc::new(Mutex::new(Vec::new()));
    let received_srv = Arc::clone(&received);
    let expected_count = pkg.files.len();

    let server = thread::spawn(move || {
        for _ in 0..expected_count {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let req = read_request(&mut reader, &HttpLimits::default()).unwrap();
            let auth = req.header("authorization").unwrap_or_default().to_owned();
            let sha = req
                .header("x-amz-content-sha256")
                .unwrap_or_default()
                .to_owned();
            received_srv.lock().unwrap().push(CapturedPut {
                target: req.target.clone(),
                auth,
                sha,
                body: req.body.clone(),
            });
            let resp = HttpResponse::new(200, "OK");
            write_response(&mut stream, &resp).unwrap();
        }
    });

    let loc = S3Location {
        bucket: "fleet-bucket".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: Some(format!("http://{addr}")),
        path_style: true,
    };
    let creds = S3Credentials {
        access_key_id: "AKIA_TEST".to_owned(),
        secret_access_key: "SECRET_TEST".to_owned(),
        session_token: None,
    };
    let ts = SigV4Timestamp::from_unix_secs(1_750_000_000);
    let uploaded =
        upload_release_http(&loc, "releases/0.2.0/x86_64", &pkg.files, &creds, &ts).unwrap();
    server.join().unwrap();

    assert_eq!(uploaded.len(), 4);
    assert_eq!(uploaded[2], "releases/0.2.0/x86_64/SHA256SUMS");
    assert_eq!(uploaded[3], "releases/0.2.0/x86_64/manifest.json");

    let log = received.lock().unwrap();
    assert_eq!(log.len(), 4);
    for entry in log.iter() {
        assert!(
            entry
                .target
                .starts_with("/fleet-bucket/releases/0.2.0/x86_64/")
        );
        assert!(
            entry
                .auth
                .starts_with("AWS4-HMAC-SHA256 Credential=AKIA_TEST/")
        );
        assert_eq!(entry.sha, sha256_bytes(&entry.body));
    }
}

#[test]
fn path_traversal_duplicate_filenames_and_debug_redaction() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("rvisor-worker"), b"bin").unwrap();
    let (pkcs8, _) = generate_ed25519_keypair().unwrap();

    for bad_ver in [
        "",
        ".",
        "..",
        "../escape",
        "/abs",
        "1.0/2.0",
        "1.0\\2.0",
        "1.0 2.0",
    ] {
        assert!(
            package_release_dir(bad_ver, "x86_64", dir.path(), &pkcs8, 1, None).is_err(),
            "should reject version `{bad_ver}`"
        );
    }

    let valid_sha = "a".repeat(64);
    for bad_name in [".", "..", "../foo", "a/b", "a\\b"] {
        let sums = format!("{valid_sha}  {bad_name}\n");
        assert!(
            verify_sha256sums(dir.path(), &sums).is_err(),
            "should reject SHA256SUMS filename `{bad_name}`"
        );
    }

    let dup_manifest = ReleaseManifest {
        version: "0.2.0".to_owned(),
        arch: "x86_64".to_owned(),
        artifacts: vec![
            ReleaseArtifact {
                name: "a".to_owned(),
                filename: "dup".to_owned(),
                sha256: valid_sha.clone(),
                size_bytes: 1,
            },
            ReleaseArtifact {
                name: "b".to_owned(),
                filename: "dup".to_owned(),
                sha256: valid_sha,
                size_bytes: 1,
            },
        ],
        created_at_unix_ms: 1,
        signature_ed25519_b64: String::new(),
        public_key_ed25519_b64: String::new(),
    };
    assert!(dup_manifest.validate_fields().is_err());

    let creds = S3Credentials {
        access_key_id: "AKIA_TEST".to_owned(),
        secret_access_key: "SUPER_SECRET_VALUE".to_owned(),
        session_token: Some("SUPER_SESSION_TOKEN".to_owned()),
    };
    let dbg = format!("{creds:?}");
    assert!(!dbg.contains("SUPER_SECRET_VALUE"));
    assert!(!dbg.contains("SUPER_SESSION_TOKEN"));
    assert!(dbg.contains("<redacted>"));
}
