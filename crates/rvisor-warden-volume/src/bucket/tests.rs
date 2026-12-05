use rvisor_kernel_abi::errno::Errno;

use super::backend::{BucketBackend, BucketError, BucketPin, MemoryBucketBackend};
use super::snapshot::{
    BUCKET_MOUNT_SNAPSHOT_MAGIC, BUCKET_MOUNT_SNAPSHOT_VERSION, BucketMountSnapshot,
    BucketSnapshotError,
};
use super::staging::StagedWriteHandle;
use super::{child_dir_key, child_file_key, immediate_child_name, normalize_bucket_prefix};

#[test]
fn snapshot_encode_decode_roundtrip_and_zero_credentials() {
    let snap = BucketMountSnapshot {
        mount_path: "/mnt/models".to_owned(),
        grant_id: 42,
        prefix: "weights/v2/".to_owned(),
        read_only: true,
        metadata_ttl_ms: 5_000,
    };
    let encoded = snap.encode().expect("encode snapshot");
    assert_eq!(&encoded[0..4], &BUCKET_MOUNT_SNAPSHOT_MAGIC);
    assert_eq!(
        u16::from_le_bytes([encoded[4], encoded[5]]),
        BUCKET_MOUNT_SNAPSHOT_VERSION
    );

    let decoded = BucketMountSnapshot::decode(&encoded).expect("decode snapshot");
    assert_eq!(decoded, snap);

    // Ensure encoded bytes contain only the descriptor fields and no credential strings.
    let as_lossy = String::from_utf8_lossy(&encoded);
    assert!(as_lossy.contains("/mnt/models"));
    assert!(as_lossy.contains("weights/v2/"));
    assert!(!as_lossy.contains("AKIA"));
    assert!(!as_lossy.contains("secret"));
}

#[test]
fn snapshot_rejects_invalid_magic_and_version_and_trailing_bytes() {
    let snap = BucketMountSnapshot {
        mount_path: "/mnt/data".to_owned(),
        grant_id: 7,
        prefix: String::new(),
        read_only: false,
        metadata_ttl_ms: 1_500,
    };
    let encoded = snap.encode().expect("encode");

    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        BucketMountSnapshot::decode(&bad_magic),
        Err(BucketSnapshotError::InvalidMagic(*b"XVBM"))
    );

    let mut bad_ver = encoded.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert_eq!(
        BucketMountSnapshot::decode(&bad_ver),
        Err(BucketSnapshotError::UnsupportedVersion(99))
    );

    let mut trailing = encoded;
    trailing.push(0xAA);
    assert!(matches!(
        BucketMountSnapshot::decode(&trailing),
        Err(BucketSnapshotError::Bin(_))
    ));
}

#[test]
fn staged_write_handle_sequential_append_trunc_and_unsupported_random_writes() {
    let backend = MemoryBucketBackend::new(true);
    let mut handle = StagedWriteHandle::new("dir/out.bin".to_owned(), None, Some(64))
        .expect("create staging handle");
    assert_eq!(handle.key(), "dir/out.bin");
    assert_eq!(handle.written_len(), 0);
    assert!(!handle.is_dirty());

    // Sequential writes advance written_len and mark dirty.
    assert_eq!(handle.write_at(0, b"hello ").unwrap(), 6);
    assert_eq!(handle.append(b"world").unwrap(), 5);
    assert_eq!(handle.written_len(), 11);
    assert!(handle.is_dirty());

    // Read back staged content.
    let mut buf = [0u8; 32];
    let n = handle.read_at(0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"hello world");
    let n2 = handle.read_at(6, &mut buf).unwrap();
    assert_eq!(&buf[..n2], b"world");

    // Mid-file random overwrite and sparse gap both fail with EOPNOTSUPP.
    assert_eq!(handle.write_at(2, b"XX"), Err(Errno::EOPNOTSUPP));
    assert_eq!(handle.write_at(20, b"gap"), Err(Errno::EOPNOTSUPP));

    // Non-zero truncate fails with EOPNOTSUPP unless equal to current written_len.
    assert_eq!(handle.truncate(5), Err(Errno::EOPNOTSUPP));
    assert_eq!(handle.truncate(11), Ok(()));

    // Truncate to 0 resets staging state.
    assert_eq!(handle.truncate(0), Ok(()));
    assert_eq!(handle.written_len(), 0);
    assert!(handle.is_dirty());
    assert!(handle.is_truncated());

    // Quota cap enforced with ENOSPC.
    assert_eq!(handle.write_at(0, &[0xAB; 65]), Err(Errno::ENOSPC));
    assert_eq!(handle.write_at(0, b"final-payload").unwrap(), 13);

    // Fault-injected flush leaves dirty = true; retry succeeds.
    backend.set_fail_puts(true);
    assert_eq!(handle.flush(&backend, 1), Err(Errno::EIO));
    assert!(handle.is_dirty());
    assert!(handle.committed_pin().is_none());

    backend.set_fail_puts(false);
    let pin = handle
        .flush(&backend, 1)
        .expect("retry flush")
        .expect("pin returned");
    assert!(matches!(pin, BucketPin::VersionId(_)));
    assert!(!handle.is_dirty());
    assert_eq!(handle.committed_pin(), Some(&pin));
    assert_eq!(
        backend.get_bytes("dir/out.bin").as_deref(),
        Some(&b"final-payload"[..])
    );

    // Clean flush is a no-op (no extra put RPC).
    let puts_before = backend.put_call_count();
    let pin2 = handle.flush(&backend, 1).expect("clean flush");
    assert_eq!(pin2, Some(pin));
    assert_eq!(backend.put_call_count(), puts_before);
}

#[test]
fn prefix_normalization_and_key_mapping_edge_cases() {
    assert_eq!(normalize_bucket_prefix(""), "");
    assert_eq!(normalize_bucket_prefix("/"), "");
    assert_eq!(normalize_bucket_prefix("///"), "");
    assert_eq!(normalize_bucket_prefix("foo"), "foo/");
    assert_eq!(normalize_bucket_prefix("/foo/bar"), "foo/bar/");
    assert_eq!(normalize_bucket_prefix("///foo//bar///"), "foo/bar/");

    assert_eq!(child_file_key("", "a.txt"), "a.txt");
    assert_eq!(child_file_key("p/", "a.txt"), "p/a.txt");
    assert_eq!(child_dir_key("", "sub"), "sub/");
    assert_eq!(child_dir_key("p/", "sub"), "p/sub/");

    assert_eq!(immediate_child_name("p/", "p/a.txt", false), Some("a.txt"));
    assert_eq!(immediate_child_name("p/", "p/sub/a.txt", false), None);
    assert_eq!(immediate_child_name("p/", "p/", false), None);
    assert_eq!(immediate_child_name("p/", "p/sub/", true), Some("sub"));
    assert_eq!(immediate_child_name("p/", "p/sub/deep/", true), None);
    assert_eq!(immediate_child_name("p/", "other/a.txt", false), None);
}

#[test]
fn bucket_error_to_errno_mapping() {
    assert_eq!(BucketError::NotFound("k".into()).to_errno(), Errno::ENOENT);
    assert_eq!(
        BucketError::Unauthorized("denied".into()).to_errno(),
        Errno::EACCES
    );
    assert_eq!(BucketError::ReadOnly.to_errno(), Errno::EROFS);
    assert_eq!(
        BucketError::ContentChanged {
            key: "k".into(),
            expected_pin: "v1".into()
        }
        .to_errno(),
        Errno::EIO
    );
    assert_eq!(
        BucketError::Unsupported("rename".into()).to_errno(),
        Errno::EOPNOTSUPP
    );
    assert_eq!(
        BucketError::InvalidArgument("bad".into()).to_errno(),
        Errno::EINVAL
    );
    assert_eq!(
        BucketError::OutOfBounds {
            offset: 10,
            len: 5,
            total: 4
        }
        .to_errno(),
        Errno::EINVAL
    );
    assert_eq!(BucketError::Io("err".into()).to_errno(), Errno::EIO);
}

#[test]
fn memory_backend_unversioned_etag_pin_detects_overwrite() {
    let backend = MemoryBucketBackend::new(false);
    let pin1 = backend.put_bytes("obj.bin", b"aaaaaaaa".to_vec());
    assert!(matches!(pin1, BucketPin::Etag(_)));

    let r1 = backend
        .resolve_range(1, "obj.bin", &pin1, 0, 4)
        .expect("initial range");
    assert_eq!(r1.present_len, 4);

    // External overwrite invalidates pin1.
    let _pin2 = backend.put_bytes("obj.bin", b"bbbbbbbb".to_vec());
    let err = backend
        .resolve_range(1, "obj.bin", &pin1, 4, 4)
        .expect_err("stale pin must fail");
    assert!(matches!(err, BucketError::ContentChanged { .. }));
    assert_eq!(err.to_errno(), Errno::EIO);
}

#[test]
fn memory_backend_resolve_range_writes_at_sparse_present_offset() {
    use super::backend::read_file_at;

    let backend = MemoryBucketBackend::new(true);
    let data: Vec<u8> = (0u8..64).collect();
    let pin = backend.put_bytes("sparse.bin", data.clone());

    let resolved = backend
        .resolve_range(1, "sparse.bin", &pin, 20, 16)
        .expect("resolve non-zero range");
    assert_eq!(resolved.present_offset, 20);
    assert_eq!(resolved.present_len, 16);
    assert_eq!(resolved.total_len, 64);

    let mut slice = [0u8; 16];
    let n = read_file_at(&resolved.file, 20, &mut slice).expect("read at present_offset");
    assert_eq!(n, 16);
    assert_eq!(&slice, &data[20..36]);
}
