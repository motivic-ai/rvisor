use std::fs;

use rvisor_blob::{BlobStore, MemoryStore};
use sha2::{Digest, Sha256};

use super::UploadManager;
use crate::oci::{OciErrorCode, format_sha256_digest};

fn sha256_digest_str(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let bytes: [u8; 32] = h.finalize().into();
    format_sha256_digest(&bytes)
}

#[test]
fn chunked_upload_roundtrip_and_cleanup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new();
    let mgr = UploadManager::new(dir.path().to_path_buf(), 1024 * 1024).expect("manager");

    let session = mgr.start(1, "acme/app").expect("start");
    assert_eq!(session.bytes_written, 0);
    assert_eq!(session.range_header(), "0-0");
    assert_eq!(mgr.active_count(), 1);

    let p1 = b"hello ";
    let p2 = b"chunked ";
    let p3 = b"world!";
    let mut full = Vec::new();
    full.extend_from_slice(p1);
    full.extend_from_slice(p2);
    full.extend_from_slice(p3);
    let expected = sha256_digest_str(&full);

    let s1 = mgr
        .append_chunk(&session.uuid, 1, "acme/app", Some("0-5"), p1)
        .expect("chunk 1");
    assert_eq!(s1.bytes_written, 6);
    assert_eq!(s1.range_header(), "0-5");

    let s2 = mgr
        .append_chunk(&session.uuid, 1, "acme/app", None, p2)
        .expect("chunk 2");
    assert_eq!(s2.bytes_written, 14);
    assert_eq!(s2.range_header(), "0-13");

    let st = mgr.status(&session.uuid, 1, "acme/app").expect("status");
    assert_eq!(st.bytes_written, 14);

    let completed = mgr
        .finish(
            &session.uuid,
            1,
            "acme/app",
            &expected,
            Some("14-19"),
            p3,
            &store,
        )
        .expect("finish");
    assert_eq!(completed.digest, expected);
    assert_eq!(completed.size, full.len() as u64);
    assert_eq!(store.get(&completed.blob_id).expect("stored blob"), full);
    assert_eq!(mgr.active_count(), 0);

    // Temp staging file must be cleaned up.
    let remaining: Vec<_> = fs::read_dir(dir.path())
        .expect("read_dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("entries");
    assert!(remaining.is_empty(), "expected staging dir to be empty");
}

#[test]
fn range_mismatch_and_size_limit_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mgr = UploadManager::new(dir.path().to_path_buf(), 10).expect("manager");

    let session = mgr.start(7, "acme/limited").expect("start");

    // Wrong starting offset -> 416 RangeNotSatisfiable.
    let err = mgr
        .append_chunk(&session.uuid, 7, "acme/limited", Some("2-5"), b"abcd")
        .expect_err("wrong start offset");
    assert_eq!(err.code, OciErrorCode::RangeNotSatisfiable);

    // Wrong length in Content-Range -> 416 RangeNotSatisfiable.
    let err = mgr
        .append_chunk(&session.uuid, 7, "acme/limited", Some("0-5"), b"abcd")
        .expect_err("wrong length");
    assert_eq!(err.code, OciErrorCode::RangeNotSatisfiable);

    // Valid first chunk.
    let s1 = mgr
        .append_chunk(&session.uuid, 7, "acme/limited", Some("0-5"), b"012345")
        .expect("chunk 1");
    assert_eq!(s1.bytes_written, 6);

    // Exceeds max_blob_bytes (6 + 5 > 10) -> 413 PayloadTooLarge.
    let err = mgr
        .append_chunk(&session.uuid, 7, "acme/limited", Some("6-10"), b"67890")
        .expect_err("exceeds limit");
    assert_eq!(err.code, OciErrorCode::PayloadTooLarge);
}

#[test]
fn digest_mismatch_cleans_up_staging_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = MemoryStore::new();
    let mgr = UploadManager::new(dir.path().to_path_buf(), 1024).expect("manager");

    let session = mgr.start(3, "acme/bad").expect("start");
    mgr.append_chunk(&session.uuid, 3, "acme/bad", None, b"actual payload")
        .expect("append");

    let wrong_digest = sha256_digest_str(b"different payload");
    let err = mgr
        .finish(
            &session.uuid,
            3,
            "acme/bad",
            &wrong_digest,
            None,
            b"",
            &store,
        )
        .expect_err("digest mismatch");
    assert_eq!(err.code, OciErrorCode::DigestInvalid);
    assert_eq!(mgr.active_count(), 0);

    let remaining: Vec<_> = fs::read_dir(dir.path())
        .expect("read_dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("entries");
    assert!(
        remaining.is_empty(),
        "staging file must be removed on digest mismatch"
    );
}

#[test]
fn tenant_and_repo_isolation_enforced() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mgr = UploadManager::new(dir.path().to_path_buf(), 1024).expect("manager");

    let session = mgr.start(10, "acme/repo-a").expect("start");

    // Different tenant cannot inspect, append, or cancel.
    assert_eq!(
        mgr.status(&session.uuid, 20, "acme/repo-a")
            .expect_err("other tenant status")
            .code,
        OciErrorCode::BlobUploadUnknown
    );
    assert_eq!(
        mgr.append_chunk(&session.uuid, 20, "acme/repo-a", None, b"x")
            .expect_err("other tenant append")
            .code,
        OciErrorCode::BlobUploadUnknown
    );
    assert_eq!(
        mgr.cancel(&session.uuid, 20, "acme/repo-a")
            .expect_err("other tenant cancel")
            .code,
        OciErrorCode::BlobUploadUnknown
    );

    // Same tenant, different repo cannot access session either.
    assert_eq!(
        mgr.status(&session.uuid, 10, "acme/repo-b")
            .expect_err("other repo status")
            .code,
        OciErrorCode::BlobUploadUnknown
    );

    // Owner can cancel cleanly and staging file is removed.
    mgr.cancel(&session.uuid, 10, "acme/repo-a")
        .expect("owner cancel");
    assert_eq!(mgr.active_count(), 0);
    let remaining: Vec<_> = fs::read_dir(dir.path())
        .expect("read_dir")
        .collect::<Result<Vec<_>, _>>()
        .expect("entries");
    assert!(remaining.is_empty());
}
