use std::io;
use std::time::Duration;

use rvisor_blob::{ExternalListEntry, ExternalListPage, ExternalPin};
use rvisor_kernel_abi::errno::Errno;
use rvisor_ring::RingError;
use rvisor_worker_pager::{ErrorCode, PagerError};

use super::{
    PagerBucketReconnectConfig, bucket_pin_to_external, external_list_page_to_bucket,
    external_pin_to_bucket, is_disconnect_error, map_pager_error,
};
use crate::bucket::{BucketError, BucketListEntry, BucketPin};

#[test]
fn pin_roundtrip_conversions() {
    let v = BucketPin::VersionId("v-123".to_owned());
    let ext_v = bucket_pin_to_external(&v);
    assert_eq!(ext_v, ExternalPin::VersionId("v-123".to_owned()));
    assert_eq!(external_pin_to_bucket(ext_v), v);

    let e = BucketPin::Etag("etag-abc".to_owned());
    let ext_e = bucket_pin_to_external(&e);
    assert_eq!(ext_e, ExternalPin::Etag("etag-abc".to_owned()));
    assert_eq!(external_pin_to_bucket(ext_e), e);
}

#[test]
fn external_list_page_conversion_preserves_all_fields() {
    let ext_page = ExternalListPage {
        entries: vec![ExternalListEntry {
            key: "prefix/file.bin".to_owned(),
            size: 4096,
            etag: Some("abc123".to_owned()),
            last_modified_unix_ms: Some(1_750_000_000_000),
        }],
        common_prefixes: vec!["prefix/sub/".to_owned()],
        next_continuation_token: Some("tok-2".to_owned()),
        is_truncated: true,
    };

    let page = external_list_page_to_bucket(ext_page);
    assert_eq!(
        page.entries,
        vec![BucketListEntry {
            key: "prefix/file.bin".to_owned(),
            size: 4096,
            etag: Some("abc123".to_owned()),
            last_modified_unix_ms: Some(1_750_000_000_000),
        }]
    );
    assert_eq!(page.common_prefixes, vec!["prefix/sub/"]);
    assert_eq!(page.next_continuation_token.as_deref(), Some("tok-2"));
    assert!(page.is_truncated);
}

#[test]
fn map_pager_error_covers_all_variants_and_errno() {
    let not_found = map_pager_error(PagerError::NotFound("missing".into()), Some("a/b"), None);
    assert_eq!(not_found, BucketError::NotFound("missing".into()));
    assert_eq!(not_found.to_errno(), Errno::ENOENT);

    let unauth = map_pager_error(
        PagerError::Unauthorized("tenant mismatch".into()),
        Some("a/b"),
        None,
    );
    assert_eq!(unauth, BucketError::Unauthorized("tenant mismatch".into()));
    assert_eq!(unauth.to_errno(), Errno::EACCES);

    let ro = map_pager_error(
        PagerError::Unauthorized(
            "external grant 2 for sandbox JobId(1, 1) (tenant 100) is read-only".into(),
        ),
        Some("a/b"),
        None,
    );
    assert_eq!(ro, BucketError::ReadOnly);
    assert_eq!(ro.to_errno(), Errno::EROFS);

    let changed = map_pager_error(
        PagerError::ExternalContentChanged("etag mismatch".into()),
        Some("t1/alpha.bin"),
        None,
    );
    assert_eq!(
        changed,
        BucketError::ContentChanged {
            key: "t1/alpha.bin".into(),
            expected_pin: "etag mismatch".into(),
        }
    );
    assert_eq!(changed.to_errno(), Errno::EIO);

    let invalid = map_pager_error(
        PagerError::InvalidRequest("too many keys".into()),
        None,
        None,
    );
    assert_eq!(
        invalid,
        BucketError::InvalidArgument("too many keys".into())
    );
    assert_eq!(invalid.to_errno(), Errno::EINVAL);

    let oob = map_pager_error(
        PagerError::OutOfBounds {
            offset: 100,
            len: 50,
            total: 120,
        },
        Some("k"),
        Some((100, 50)),
    );
    assert_eq!(
        oob,
        BucketError::OutOfBounds {
            offset: 100,
            len: 50,
            total: 120,
        }
    );
    assert_eq!(oob.to_errno(), Errno::EINVAL);

    let remote_oob = map_pager_error(
        PagerError::Remote {
            code: ErrorCode::OutOfBounds,
            message: "past EOF".into(),
        },
        Some("k"),
        Some((64, 128)),
    );
    assert_eq!(
        remote_oob,
        BucketError::OutOfBounds {
            offset: 64,
            len: 128,
            total: 0,
        }
    );

    let remote_ro = map_pager_error(
        PagerError::Remote {
            code: ErrorCode::Unauthorized,
            message: "grant is read-only".into(),
        },
        None,
        None,
    );
    assert_eq!(remote_ro, BucketError::ReadOnly);

    let remote_nf = map_pager_error(
        PagerError::Remote {
            code: ErrorCode::NotFound,
            message: "gone".into(),
        },
        None,
        None,
    );
    assert_eq!(remote_nf, BucketError::NotFound("gone".into()));

    let remote_changed = map_pager_error(
        PagerError::Remote {
            code: ErrorCode::ExternalContentChanged,
            message: "changed".into(),
        },
        Some("x.bin"),
        None,
    );
    assert_eq!(
        remote_changed,
        BucketError::ContentChanged {
            key: "x.bin".into(),
            expected_pin: "changed".into(),
        }
    );

    let io_mapped = map_pager_error(PagerError::Closed, None, None);
    assert!(matches!(io_mapped, BucketError::Io(_)));
    assert_eq!(io_mapped.to_errno(), Errno::EIO);

    let remote_io = map_pager_error(
        PagerError::Remote {
            code: ErrorCode::Io,
            message: "upstream 503".into(),
        },
        None,
        None,
    );
    assert!(matches!(remote_io, BucketError::Io(_)));
    assert_eq!(remote_io.to_errno(), Errno::EIO);
}

#[test]
fn disconnect_detection_identifies_closed_and_socket_resets() {
    assert!(is_disconnect_error(&PagerError::Closed));
    assert!(is_disconnect_error(&PagerError::Ring(RingError::Closed)));
    assert!(is_disconnect_error(&PagerError::Io(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "broken pipe",
    ))));
    assert!(is_disconnect_error(&PagerError::Ring(RingError::Io(
        io::Error::new(io::ErrorKind::ConnectionReset, "reset"),
    ))));
    assert!(!is_disconnect_error(&PagerError::NotFound("k".into())));
    assert!(!is_disconnect_error(&PagerError::Unauthorized("u".into())));
}

#[test]
fn reconnect_config_validation_and_capped_backoff() {
    let def = PagerBucketReconnectConfig::default();
    assert_eq!(def.max_attempts, 32);
    assert_eq!(def.initial_backoff, Duration::from_millis(5));
    assert_eq!(def.max_backoff, Duration::from_millis(100));
    assert!(def.validate().is_ok());

    assert_eq!(def.backoff_for_attempt(0), Duration::from_millis(5));
    assert_eq!(def.backoff_for_attempt(1), Duration::from_millis(10));
    assert_eq!(def.backoff_for_attempt(2), Duration::from_millis(20));
    assert_eq!(def.backoff_for_attempt(3), Duration::from_millis(40));
    assert_eq!(def.backoff_for_attempt(4), Duration::from_millis(80));
    assert_eq!(def.backoff_for_attempt(5), Duration::from_millis(100));
    assert_eq!(def.backoff_for_attempt(30), Duration::from_millis(100));

    let zero_attempts = PagerBucketReconnectConfig {
        max_attempts: 0,
        ..def
    };
    assert!(matches!(
        zero_attempts.validate(),
        Err(BucketError::InvalidArgument(_))
    ));

    let inverted = PagerBucketReconnectConfig {
        max_attempts: 4,
        initial_backoff: Duration::from_millis(200),
        max_backoff: Duration::from_millis(50),
    };
    assert!(matches!(
        inverted.validate(),
        Err(BucketError::InvalidArgument(_))
    ));
}
