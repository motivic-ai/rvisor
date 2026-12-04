use std::fs;
use std::time::Duration;

use rvisor_infra_svid::{SvidPemPaths, SvidRole, now_unix_secs, write_svid_pem_files};

use crate::harness::{
    REGION, TRUST_DOMAIN, bootstrap_authority, issue_leaf, new_temp_dir, run_expect_failure,
};

#[test]
fn cli_mtls_and_handover_fail_closed_negative_cases() {
    let tmp = new_temp_dir("rvisor-worker-cli-mtls-neg");
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle = auth.trust_bundle_store().current();

    let blob_dir = tmp.path().join("blobs");
    let journal_dir = tmp.path().join("journal");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&journal_dir).unwrap();
    let blob_str = blob_dir.to_str().unwrap();
    let journal_str = journal_dir.to_str().unwrap();

    let timeout = Duration::from_secs(10);

    // 1. Partial --tls-* flags must fail closed.
    let (_st, stderr) = run_expect_failure(
        &[
            "--control-plane",
            "127.0.0.1:1",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_str,
            "--journal-dir",
            journal_str,
            "--tls-cert",
            "/nonexistent/worker.crt",
            "--tls-key",
            "/nonexistent/worker.key",
        ],
        timeout,
    );
    assert!(
        stderr.contains("partial TLS configuration"),
        "expected partial TLS error, got: {stderr}"
    );

    // 2. Empty --tls-* value must fail closed.
    let (_st, stderr) = run_expect_failure(
        &[
            "--control-plane",
            "127.0.0.1:1",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_str,
            "--journal-dir",
            journal_str,
            "--tls-region",
            "",
        ],
        timeout,
    );
    assert!(
        stderr.contains("must not be empty"),
        "expected empty flag error, got: {stderr}"
    );

    // 3. Non-Worker leaf SVID (Api role) must fail closed at startup.
    let api_paths = SvidPemPaths::new(
        tmp.path().join("api.crt"),
        tmp.path().join("api.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    write_svid_pem_files(&api_paths, &api_leaf, &bundle).unwrap();
    let (_st, stderr) = run_expect_failure(
        &[
            "--control-plane",
            "127.0.0.1:1",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_str,
            "--journal-dir",
            journal_str,
            "--tls-cert",
            api_paths.cert_chain.to_str().unwrap(),
            "--tls-key",
            api_paths.private_key.to_str().unwrap(),
            "--tls-trust-bundle",
            api_paths.trust_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ],
        timeout,
    );
    assert!(
        stderr.contains("Worker"),
        "expected Worker role mismatch error, got: {stderr}"
    );

    // 4. Wrong-region Worker leaf SVID must fail closed at startup.
    let wrong_region_paths = SvidPemPaths::new(
        tmp.path().join("wrong-region.crt"),
        tmp.path().join("wrong-region.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let wrong_region_leaf = issue_leaf(&auth, &SvidRole::worker("eu-central", "worker-1"), now);
    write_svid_pem_files(&wrong_region_paths, &wrong_region_leaf, &bundle).unwrap();
    let (_st, stderr) = run_expect_failure(
        &[
            "--control-plane",
            "127.0.0.1:1",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_str,
            "--journal-dir",
            journal_str,
            "--tls-cert",
            wrong_region_paths.cert_chain.to_str().unwrap(),
            "--tls-key",
            wrong_region_paths.private_key.to_str().unwrap(),
            "--tls-trust-bundle",
            wrong_region_paths.trust_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ],
        timeout,
    );
    assert!(
        stderr.contains("region"),
        "expected region mismatch error, got: {stderr}"
    );

    // 5. Invalid --upgrade-handover-sock parent directory must fail closed.
    let bad_handover = tmp.path().join("nonexistent-dir").join("handover.sock");
    let (_st, stderr) = run_expect_failure(
        &[
            "--control-plane",
            "127.0.0.1:1",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_str,
            "--journal-dir",
            journal_str,
            "--upgrade-handover-socket",
            bad_handover.to_str().unwrap(),
        ],
        timeout,
    );
    assert!(
        stderr.contains("--upgrade-handover-sock"),
        "expected handover socket error, got: {stderr}"
    );

    // 6. Existing regular file at --upgrade-handover-sock must fail closed without unlinking it.
    let regular_file = tmp.path().join("do-not-delete.txt");
    let sentinel = b"preserve-regular-file-contents";
    fs::write(&regular_file, sentinel).unwrap();
    let (_st, stderr) = run_expect_failure(
        &[
            "--control-plane",
            "127.0.0.1:1",
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_str,
            "--journal-dir",
            journal_str,
            "--upgrade-handover-socket",
            regular_file.to_str().unwrap(),
        ],
        timeout,
    );
    assert!(
        stderr.contains("not a Unix domain socket"),
        "expected non-socket rejection error, got: {stderr}"
    );
    assert_eq!(
        fs::read(&regular_file).expect("regular file must remain intact"),
        sentinel
    );
}
