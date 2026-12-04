//! End-to-end integration tests for `CloudBucketMount` through
//! `PagerClient -> PagerDaemon -> ExternalCache -> ExternalRangeStore -> MockS3Server`,
//! including dynamic `ADD_GRANT` over the `0o600` admin Unix socket.

#![forbid(unsafe_code)]

use std::io::Write;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use rvisor_blob::{
    BucketUri, ExternalPin, ExternalRangeStore, MemoryStore, MockS3Server, MultipartUploadConfig,
    S3Credentials,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_pager::{
    ErrorCode, ExternalFetcher, ExternalRangeStoreFetcher, PagerAdminClient, PagerClient,
    PagerConfig, PagerDaemon, PagerError, PlainBlobStore,
};

fn read_exact_at(file: &std::fs::File, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    file.read_exact_at(&mut buf, offset).unwrap();
    buf
}

#[test]
fn bucket_mount_full_lifecycle_through_pager_daemon_and_admin_socket() {
    let s3 = MockS3Server::start_with_bucket("tenant-bucket", false).unwrap();
    let creds = S3Credentials::new("ak-pager", "sk-pager");
    s3.add_credentials(creds.clone());
    s3.set_require_auth(true);

    // Seed objects in two tenant prefixes.
    let alpha_data: Vec<u8> = (0..12_288).map(|i| (i % 251) as u8).collect();
    s3.put_raw_object("tenant-bucket", "t1/alpha.bin", alpha_data.clone());
    s3.put_raw_object("tenant-bucket", "t1/beta.txt", b"beta".to_vec());
    s3.put_raw_object("tenant-bucket", "t1/sub/nested.bin", b"nested".to_vec());
    s3.put_raw_object("tenant-bucket", "t2/secret.bin", b"top-secret".to_vec());

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = PagerConfig::new(tmp.path().join("cache"));
    cfg.fetch_unit_bytes = 4096;

    // Use a small multipart threshold (4 KiB) so tests exercise both single PUT and multipart.
    let ext_store = Arc::new(ExternalRangeStore::new_tls());
    let mp_cfg = MultipartUploadConfig::for_testing(4096, 4096).unwrap();
    let fetcher: Arc<dyn ExternalFetcher> =
        Arc::new(ExternalRangeStoreFetcher::new(ext_store).with_multipart_config(mp_cfg));
    let backing = Arc::new(PlainBlobStore(Arc::new(MemoryStore::new())));
    let daemon = PagerDaemon::with_external_fetcher(cfg, backing, fetcher).unwrap();

    let sock_path = tmp.path().join("pager.sock");
    let admin_sock = tmp.path().join("admin.sock");
    daemon.bind_unix(&sock_path).unwrap();
    daemon.bind_admin_unix(&admin_sock).unwrap();

    // Register two sandboxes for tenant 1 (sharing cache) and one sandbox for tenant 2.
    let job_t1_a = JobId::new(1, 1);
    let job_t1_b = JobId::new(1, 2);
    let job_t2 = JobId::new(1, 3);

    let mut admin = PagerAdminClient::connect(&admin_sock).unwrap();
    admin
        .register_sandbox(job_t1_a, 100, PlacementEpoch(1), &[])
        .unwrap();
    admin
        .register_sandbox(job_t1_b, 100, PlacementEpoch(1), &[])
        .unwrap();
    admin
        .register_sandbox(job_t2, 200, PlacementEpoch(1), &[])
        .unwrap();

    // Attach bucket grants dynamically over the admin socket (including read-only and read-write).
    let t1_uri = BucketUri::parse("s3://tenant-bucket/t1/").unwrap();
    let t1_rw_grant = t1_uri
        .into_grant(
            999, // intentionally wrong tenant_id: daemon must stamp authoritative 100
            1,
            Some(&s3.endpoint()),
            Some("us-east-1"),
            None,
            creds.clone(),
            false,
        )
        .unwrap();
    let t1_ro_grant = t1_uri
        .into_grant(
            100,
            2,
            Some(&s3.endpoint()),
            Some("us-east-1"),
            None,
            creds.clone(),
            true,
        )
        .unwrap();
    let t2_grant = BucketUri::parse("s3://tenant-bucket/t2/")
        .unwrap()
        .into_grant(
            200,
            1,
            Some(&s3.endpoint()),
            Some("us-east-1"),
            None,
            creds,
            true,
        )
        .unwrap();

    admin.add_bucket_grant(job_t1_a, &t1_rw_grant).unwrap();
    admin.add_bucket_grant(job_t1_a, &t1_ro_grant).unwrap();
    admin.add_bucket_grant(job_t1_b, &t1_rw_grant).unwrap();
    admin.add_bucket_grant(job_t2, &t2_grant).unwrap();

    let mut client_a = PagerClient::connect_unix(job_t1_a, &sock_path).unwrap();
    let mut client_b = PagerClient::connect_unix(job_t1_b, &sock_path).unwrap();
    let mut client_t2 = PagerClient::connect_unix(job_t2, &sock_path).unwrap();

    // 1. head_external + list_external with delimiter and pagination.
    let head = client_a.head_external(1, "t1/alpha.bin").unwrap();
    assert_eq!(head.size, alpha_data.len() as u64);
    assert!(matches!(head.pin, ExternalPin::Etag(_)));

    let mut listed_keys = Vec::new();
    let mut listed_prefixes = Vec::new();
    let mut tok: Option<String> = None;
    loop {
        let page = client_a
            .list_external(1, "", Some("/"), tok.as_deref(), Some(2))
            .unwrap();
        listed_keys.extend(page.entries.into_iter().map(|e| e.key));
        listed_prefixes.extend(page.common_prefixes);
        if !page.is_truncated {
            break;
        }
        tok = page.next_continuation_token;
    }
    assert_eq!(listed_keys, vec!["t1/alpha.bin", "t1/beta.txt"]);
    assert_eq!(listed_prefixes, vec!["t1/sub/"]);

    // 2. Prefix escape rejected with Unauthorized.
    assert!(matches!(
        client_a.head_external(1, "t2/secret.bin"),
        Err(PagerError::Unauthorized(_))
    ));
    assert!(matches!(
        client_a.list_external(1, "t2/", Some("/"), None, None),
        Err(PagerError::Unauthorized(_))
    ));
    assert!(matches!(
        client_a.head_external(1, "t1/../t2/secret.bin"),
        Err(PagerError::Unauthorized(_))
    ));

    // 3. resolve_external: same-tenant sandboxes share the tenant cache; tenant 2 is isolated.
    let reqs_before = s3.request_count();
    let r1 = client_a
        .resolve_external(1, "t1/alpha.bin", head.pin.clone(), 0, 4096)
        .unwrap();
    assert_eq!(read_exact_at(&r1.file, 0, 4096), &alpha_data[0..4096]);
    let reqs_after_a = s3.request_count();
    assert!(reqs_after_a > reqs_before);

    let r2 = client_b
        .resolve_external(1, "t1/alpha.bin", head.pin.clone(), 0, 4096)
        .unwrap();
    assert_eq!(read_exact_at(&r2.file, 0, 4096), &alpha_data[0..4096]);
    assert_eq!(
        s3.request_count(),
        reqs_after_a,
        "second sandbox of same tenant must hit external cache with zero upstream S3 requests"
    );
    drop(r1);
    drop(r2);

    // Tenant 2 cannot access tenant 1's key even with the same pin.
    assert!(matches!(
        client_t2.resolve_external(1, "t1/alpha.bin", head.pin.clone(), 0, 4096),
        Err(PagerError::Unauthorized(_))
    ));

    // 4. Concurrent external overwrite -> ExternalContentChanged (never torn data!).
    s3.put_raw_object("tenant-bucket", "t1/alpha.bin", vec![0xFFu8; 12_288]);
    assert!(matches!(
        client_a.resolve_external(1, "t1/alpha.bin", head.pin.clone(), 4096, 4096),
        Err(PagerError::ExternalContentChanged(_))
    ));

    // 5. put_external_fd: single PUT (<= 4 KiB) and multipart (> 4 KiB) from staging file fd.
    let mut small_staging = tempfile::tempfile().unwrap();
    let small_bytes = b"hello from staging fd";
    small_staging.write_all(b"PREFIX").unwrap();
    small_staging.write_all(small_bytes).unwrap();
    let small_pin = client_a
        .put_external_fd(
            1,
            "t1/written-small.txt",
            small_staging.as_fd(),
            6,
            small_bytes.len() as u64,
        )
        .unwrap();
    let small_resolved = client_a
        .resolve_external(
            1,
            "t1/written-small.txt",
            small_pin,
            0,
            small_bytes.len() as u64,
        )
        .unwrap();
    assert_eq!(
        read_exact_at(&small_resolved.file, 0, small_bytes.len()),
        small_bytes
    );
    drop(small_resolved);

    let mut large_staging = tempfile::tempfile().unwrap();
    let large_bytes: Vec<u8> = (0..10_000).map(|i| ((i * 7) % 256) as u8).collect();
    large_staging.write_all(&large_bytes).unwrap();
    let large_pin = client_a
        .put_external_fd(
            1,
            "t1/written-large.bin",
            large_staging.as_fd(),
            0,
            large_bytes.len() as u64,
        )
        .unwrap();
    assert_eq!(s3.active_multipart_uploads(), 0);
    let large_head = client_a.head_external(1, "t1/written-large.bin").unwrap();
    assert_eq!(large_head.size, large_bytes.len() as u64);
    assert_eq!(large_head.pin, large_pin);

    // 6. Read-only grant rejects put_external_fd and delete_external.
    assert!(matches!(
        client_a.put_external_fd(
            2,
            "t1/denied.bin",
            small_staging.as_fd(),
            6,
            small_bytes.len() as u64
        ),
        Err(PagerError::Unauthorized(_))
    ));
    assert!(matches!(
        client_a.delete_external(2, "t1/written-small.txt"),
        Err(PagerError::Unauthorized(_))
    ));

    // 7. delete_external deletes from bucket and invalidates local pager cache.
    assert!(daemon.external_cache().tenant_bytes(100) > 0);
    client_a.delete_external(1, "t1/written-small.txt").unwrap();
    assert!(matches!(
        client_a.head_external(1, "t1/written-small.txt"),
        Err(PagerError::NotFound(_))
    ));
    client_a.delete_external(1, "t1/alpha.bin").unwrap();
    assert_eq!(daemon.external_cache().tenant_bytes(100), 0);

    // 8. Short staging fd returns OutOfBounds cleanly before touching S3.
    assert!(matches!(
        client_a.put_external_fd(1, "t1/oob.bin", small_staging.as_fd(), 0, 1_000_000),
        Err(PagerError::Remote {
            code: ErrorCode::OutOfBounds,
            ..
        })
    ));

    // 9. Oversized ExternalList returns InvalidRequest without tearing down the session.
    for i in 0..700 {
        let key = format!("t1/many/item-{i:04}-{}.bin", "x".repeat(160));
        s3.put_raw_object("tenant-bucket", &key, b"v".to_vec());
    }
    assert!(matches!(
        client_a.list_external(1, "t1/many/", None, None, Some(700)),
        Err(PagerError::InvalidRequest(_))
    ));
    // Session must remain alive and serve a smaller page cleanly.
    let small_page = client_a
        .list_external(1, "t1/many/", None, None, Some(5))
        .unwrap();
    assert_eq!(small_page.entries.len(), 5);
    assert!(small_page.is_truncated);

    client_a.close();
    client_b.close();
    client_t2.close();
    daemon.shutdown();
}
