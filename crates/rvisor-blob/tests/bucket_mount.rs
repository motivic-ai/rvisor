//! Integration tests for cloud bucket mount URIs, `ListObjectsV2` (delimiter + pagination),
//! `DeleteObject`, and single-PUT / Multipart Upload via `ExternalRangeStore` + `MockS3Server`.

#![forbid(unsafe_code)]

use std::io::{self, Cursor, Read};

use rvisor_blob::{
    BlobError, BucketUri, ExternalPin, ExternalRangeStore, MockS3Server, MultipartUploadConfig,
    S3Credentials,
};

struct FailingReader {
    data: Vec<u8>,
    pos: usize,
    fail_at: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.fail_at {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected mid-stream read failure",
            ));
        }
        let max_read = (self.fail_at - self.pos).min(buf.len());
        let avail = (self.data.len() - self.pos).min(max_read);
        if avail == 0 {
            return Ok(0);
        }
        buf[..avail].copy_from_slice(&self.data[self.pos..self.pos + avail]);
        self.pos += avail;
        Ok(avail)
    }
}

#[test]
fn list_objects_with_delimiter_pagination_and_prefix_containment() {
    let server = MockS3Server::start_with_bucket("datasets", false).unwrap();
    let creds = S3Credentials::new("ak-list", "sk-list");
    server.add_credentials(creds.clone());
    server.set_require_auth(true);

    server.put_raw_object("datasets", "team-a/alpha.txt", b"a".to_vec());
    server.put_raw_object("datasets", "team-a/beta.txt", b"bb".to_vec());
    server.put_raw_object("datasets", "team-a/dir1/x.bin", b"xxx".to_vec());
    server.put_raw_object("datasets", "team-a/dir1/y.bin", b"yyyy".to_vec());
    server.put_raw_object("datasets", "team-a/dir2/z.bin", b"zzzzz".to_vec());
    server.put_raw_object("datasets", "team-b/secret.txt", b"secret".to_vec());

    let uri = BucketUri::parse("s3://datasets/team-a/").unwrap();
    let grant = uri
        .into_grant(
            10,
            1,
            Some(&server.endpoint()),
            Some("us-east-1"),
            None,
            creds,
            true,
        )
        .unwrap();

    let store = ExternalRangeStore::new_tls();
    store.register_grant(grant).unwrap();

    // Paginate with delimiter="/" and max_keys=2 across mixed objects and common prefixes.
    let mut all_keys = Vec::new();
    let mut all_prefixes = Vec::new();
    let mut token: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let page = store
            .list_objects(10, 1, "", Some("/"), token.as_deref(), Some(2))
            .unwrap();
        pages += 1;
        all_keys.extend(page.entries.into_iter().map(|e| e.key));
        all_prefixes.extend(page.common_prefixes);
        if !page.is_truncated {
            assert!(page.next_continuation_token.is_none());
            break;
        }
        token = page.next_continuation_token;
        assert!(token.is_some());
    }

    assert!(pages >= 2, "expected multiple pages with max_keys=2");
    assert_eq!(all_keys, vec!["team-a/alpha.txt", "team-a/beta.txt"]);
    assert_eq!(all_prefixes, vec!["team-a/dir1/", "team-a/dir2/"]);

    // List inside a subdirectory.
    let sub = store
        .list_objects(10, 1, "team-a/dir1/", Some("/"), None, None)
        .unwrap();
    assert!(!sub.is_truncated);
    assert_eq!(
        sub.entries
            .iter()
            .map(|e| e.key.as_str())
            .collect::<Vec<_>>(),
        vec!["team-a/dir1/x.bin", "team-a/dir1/y.bin"]
    );
    assert!(sub.common_prefixes.is_empty());

    // Prefix escape attempts must fail with Unauthorized.
    assert!(matches!(
        store.list_objects(10, 1, "team-b/", Some("/"), None, None),
        Err(BlobError::Unauthorized(_))
    ));
    assert!(matches!(
        store.list_objects(10, 1, "team-a/../team-b/", Some("/"), None, None),
        Err(BlobError::Unauthorized(_))
    ));
}

#[test]
fn put_object_from_reader_single_and_multipart_and_delete() {
    let server = MockS3Server::start_with_bucket("workloads", true).unwrap();
    let creds = S3Credentials::new("ak-rw", "sk-rw");
    server.add_credentials(creds.clone());
    server.set_require_auth(true);

    let uri = BucketUri::parse("gs://workloads/out/").unwrap();
    let rw_grant = uri
        .into_grant(
            20,
            1,
            Some(&server.endpoint()),
            Some("auto"),
            None,
            creds.clone(),
            false,
        )
        .unwrap();
    let ro_grant = uri
        .into_grant(
            20,
            2,
            Some(&server.endpoint()),
            Some("auto"),
            None,
            creds,
            true,
        )
        .unwrap();

    let store = ExternalRangeStore::new_tls();
    store.register_grant(rw_grant).unwrap();
    store.register_grant(ro_grant).unwrap();

    let mp_cfg = MultipartUploadConfig::for_testing(4096, 4096).unwrap();

    // 1. Small payload uses single PUT.
    let small_payload = vec![0xABu8; 2048];
    let mut small_cursor = Cursor::new(&small_payload);
    let small_ref = store
        .put_object_from_reader(
            20,
            1,
            "out/small.bin",
            &mut small_cursor,
            small_payload.len() as u64,
            &mp_cfg,
        )
        .unwrap();
    assert!(matches!(small_ref.pin, ExternalPin::VersionId(_)));
    let read_back = store
        .get_range_cached(20, &small_ref, 0, small_payload.len())
        .unwrap();
    assert_eq!(read_back, small_payload);
    assert_eq!(store.cache_len(), 1);

    // 2. Large payload (> multipart_threshold) uses Multipart Upload across 3 parts.
    let mut large_payload = vec![0u8; 10_000];
    for (i, b) in large_payload.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let mut large_cursor = Cursor::new(&large_payload);
    let large_ref = store
        .put_object_from_reader(
            20,
            1,
            "out/large.bin",
            &mut large_cursor,
            large_payload.len() as u64,
            &mp_cfg,
        )
        .unwrap();
    assert!(matches!(large_ref.pin, ExternalPin::VersionId(_)));
    assert_eq!(server.active_multipart_uploads(), 0);

    let (head_ref, meta) = store.head_and_pin(20, 1, "out/large.bin").unwrap();
    assert_eq!(head_ref.pin, large_ref.pin);
    assert_eq!(meta.size, large_payload.len() as u64);
    let fetched = store
        .get_range(20, &large_ref, 0, large_payload.len())
        .unwrap();
    assert_eq!(fetched, large_payload);

    // 3. Mid-stream reader failure aborts the multipart upload cleanly.
    let mut failing = FailingReader {
        data: large_payload.clone(),
        pos: 0,
        fail_at: 5_000,
    };
    let err = store
        .put_object_from_reader(
            20,
            1,
            "out/aborted.bin",
            &mut failing,
            large_payload.len() as u64,
            &mp_cfg,
        )
        .unwrap_err();
    assert!(matches!(err, BlobError::Io(_)));
    assert_eq!(
        server.active_multipart_uploads(),
        0,
        "failed multipart upload must be aborted on server"
    );
    assert!(matches!(
        store.head_and_pin(20, 1, "out/aborted.bin"),
        Err(BlobError::ExternalNotFound { .. })
    ));

    // 4. Read-only grant rejects write and delete.
    let mut ro_cursor = Cursor::new(&small_payload);
    assert!(matches!(
        store.put_object_from_reader(
            20,
            2,
            "out/denied.bin",
            &mut ro_cursor,
            small_payload.len() as u64,
            &mp_cfg,
        ),
        Err(BlobError::Unauthorized(_))
    ));
    assert!(matches!(
        store.delete_object(20, 2, "out/small.bin"),
        Err(BlobError::Unauthorized(_))
    ));

    // 5. Delete succeeds, purges local cache, and is idempotent on missing keys.
    store.delete_object(20, 1, "out/small.bin").unwrap();
    assert_eq!(store.cache_len(), 0);
    assert!(matches!(
        store.head_and_pin(20, 1, "out/small.bin"),
        Err(BlobError::ExternalNotFound { .. })
    ));
    store.delete_object(20, 1, "out/small.bin").unwrap();
}
