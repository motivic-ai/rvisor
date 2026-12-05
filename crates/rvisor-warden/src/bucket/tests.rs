#![forbid(unsafe_code)]

use std::io;

use rvisor_blob::{BlobError, ExternalPin, VolumeMountSpec};
use rvisor_warden_volume::{BucketError, BucketPin};
use rvisor_worker_pager::{ErrorCode, PagerError, ResolvedRange};

use super::backend::{
    bucket_pin_to_external_pin, convert_resolved_range, external_pin_to_bucket_pin, map_pager_error,
};
use super::{WardenBucketMountSpec, validate_bucket_mount_specs};
use crate::cli::{WardenCommand, parse_args};

fn bucket_spec(grant_id: u32, path: &str) -> WardenBucketMountSpec {
    WardenBucketMountSpec {
        grant_id,
        path: path.to_owned(),
        prefix: String::new(),
        read_only: true,
        max_object_bytes: None,
    }
}

#[test]
fn map_pager_error_covers_all_variants() {
    let pin = BucketPin::Etag("abc123".into());

    assert_eq!(
        map_pager_error(PagerError::NotFound("missing".into()), "k", None),
        BucketError::NotFound("missing".into())
    );
    assert_eq!(
        map_pager_error(
            PagerError::Remote {
                code: ErrorCode::NotFound,
                message: "remote missing".into(),
            },
            "k",
            None,
        ),
        BucketError::NotFound("remote missing".into())
    );

    assert_eq!(
        map_pager_error(PagerError::Unauthorized("denied".into()), "k", None),
        BucketError::Unauthorized("denied".into())
    );
    assert_eq!(
        map_pager_error(
            PagerError::Remote {
                code: ErrorCode::Unauthorized,
                message: "ro grant".into(),
            },
            "k",
            None,
        ),
        BucketError::Unauthorized("ro grant".into())
    );

    assert_eq!(
        map_pager_error(
            PagerError::ExternalContentChanged("changed".into()),
            "datasets/a.bin",
            Some(&pin),
        ),
        BucketError::ContentChanged {
            key: "datasets/a.bin".into(),
            expected_pin: "etag:abc123".into(),
        }
    );
    assert_eq!(
        map_pager_error(
            PagerError::Remote {
                code: ErrorCode::ExternalContentChanged,
                message: "412".into(),
            },
            "datasets/a.bin",
            Some(&pin),
        ),
        BucketError::ContentChanged {
            key: "datasets/a.bin".into(),
            expected_pin: "etag:abc123".into(),
        }
    );

    assert_eq!(
        map_pager_error(
            PagerError::OutOfBounds {
                offset: 10,
                len: 20,
                total: 15,
            },
            "k",
            None,
        ),
        BucketError::OutOfBounds {
            offset: 10,
            len: 20,
            total: 15,
        }
    );
    assert_eq!(
        map_pager_error(
            PagerError::Remote {
                code: ErrorCode::OutOfBounds,
                message: "oob".into(),
            },
            "k",
            None,
        ),
        BucketError::OutOfBounds {
            offset: 0,
            len: 0,
            total: 0,
        }
    );

    assert_eq!(
        map_pager_error(PagerError::InvalidRequest("bad arg".into()), "k", None),
        BucketError::InvalidArgument("bad arg".into())
    );
    assert_eq!(
        map_pager_error(PagerError::InvalidConfig("bad cfg".into()), "k", None),
        BucketError::InvalidArgument("bad cfg".into())
    );
    assert_eq!(
        map_pager_error(
            PagerError::Remote {
                code: ErrorCode::InvalidRequest,
                message: "bad wire".into(),
            },
            "k",
            None,
        ),
        BucketError::InvalidArgument("bad wire".into())
    );

    assert!(matches!(
        map_pager_error(
            PagerError::Blob(BlobError::ExternalNotFound {
                bucket: "b".into(),
                key: "k".into(),
            }),
            "k",
            None,
        ),
        BucketError::NotFound(_)
    ));
    assert_eq!(
        map_pager_error(
            PagerError::Blob(BlobError::Unauthorized("nope".into())),
            "k",
            None,
        ),
        BucketError::Unauthorized("nope".into())
    );
    assert_eq!(
        map_pager_error(
            PagerError::Blob(BlobError::ExternalContentChanged {
                bucket: "b".into(),
                key: "k".into(),
                expected_pin: "v1".into(),
            }),
            "k",
            None,
        ),
        BucketError::ContentChanged {
            key: "k".into(),
            expected_pin: "v1".into(),
        }
    );
    assert_eq!(
        map_pager_error(
            PagerError::Blob(BlobError::OutOfBounds {
                offset: 5,
                len: 10,
                total: 8,
            }),
            "k",
            None,
        ),
        BucketError::OutOfBounds {
            offset: 5,
            len: 10,
            total: 8,
        }
    );

    assert!(matches!(
        map_pager_error(PagerError::Closed, "k", None),
        BucketError::Io(_)
    ));
    assert!(matches!(
        map_pager_error(PagerError::Io(io::Error::other("disk")), "k", None),
        BucketError::Io(_)
    ));
}

#[test]
fn pin_round_trips_between_external_and_bucket() {
    let etag = BucketPin::Etag("e1".into());
    assert_eq!(
        external_pin_to_bucket_pin(bucket_pin_to_external_pin(&etag)),
        etag
    );
    let ver = BucketPin::VersionId("v42".into());
    assert_eq!(
        external_pin_to_bucket_pin(bucket_pin_to_external_pin(&ver)),
        ver
    );
    assert_eq!(
        bucket_pin_to_external_pin(&ver),
        ExternalPin::VersionId("v42".into())
    );
}

#[test]
fn convert_resolved_range_adjusts_nonzero_sparse_offset_and_preserves_known_total() {
    let file = tempfile::tempfile().expect("tempfile");
    let resolved = ResolvedRange {
        file,
        present_offset: 262_144,
        present_len: 262_144,
        total_len: 1_000_000,
    };
    let converted = convert_resolved_range(resolved, 300_000, None).expect("convert");
    assert_eq!(converted.present_offset, 0);
    assert_eq!(converted.present_len, 524_288);
    assert_eq!(converted.total_len, 1_000_000);

    // Non-latest pinned VersionId read where ExternalCache returns a partial
    // `total_len = offset + len` (100) while head_object previously recorded 1000:
    // total_len must stay 1000 so multi-chunk reads never hit premature EOF.
    let file2 = tempfile::tempfile().expect("tempfile");
    let partial = ResolvedRange {
        file: file2,
        present_offset: 0,
        present_len: 100,
        total_len: 100,
    };
    let converted2 = convert_resolved_range(partial, 0, Some(1_000)).expect("convert partial");
    assert_eq!(converted2.present_offset, 0);
    assert_eq!(converted2.present_len, 100);
    assert_eq!(converted2.total_len, 1_000);
}

#[test]
fn validate_bucket_mount_specs_accepts_disjoint_multi_mount() {
    let buckets = vec![
        WardenBucketMountSpec {
            grant_id: 1,
            path: "/data".into(),
            prefix: "datasets/".into(),
            read_only: true,
            max_object_bytes: None,
        },
        WardenBucketMountSpec {
            grant_id: 2,
            path: "/outputs".into(),
            prefix: "outputs/".into(),
            read_only: false,
            max_object_bytes: Some(16 * 1024 * 1024),
        },
    ];
    let volumes = vec![VolumeMountSpec {
        volume_id: 9,
        path: "/workspace".into(),
        read_only: false,
    }];
    assert!(validate_bucket_mount_specs(&buckets, &volumes).is_ok());
}

#[test]
fn validate_bucket_mount_specs_rejects_reserved_duplicate_overlap_and_zero_max() {
    for bad_path in [
        "/",
        "/proc",
        "/proc/x",
        "/sys",
        "/dev/foo",
        "/run/rvisor/a",
        "/data/",
        "/a/../b",
    ] {
        let err = validate_bucket_mount_specs(&[bucket_spec(1, bad_path)], &[])
            .expect_err("reserved/invalid path must fail");
        assert!(!err.is_empty());
    }

    let dup_err =
        validate_bucket_mount_specs(&[bucket_spec(1, "/data"), bucket_spec(2, "/data")], &[])
            .expect_err("duplicate bucket paths must fail");
    assert!(dup_err.contains("duplicate"), "{dup_err}");

    let nested_err =
        validate_bucket_mount_specs(&[bucket_spec(1, "/data"), bucket_spec(2, "/data/sub")], &[])
            .expect_err("nested bucket paths must fail");
    assert!(nested_err.contains("overlapping"), "{nested_err}");

    let vol_overlap_err = validate_bucket_mount_specs(
        &[bucket_spec(1, "/mnt/bucket")],
        &[VolumeMountSpec {
            volume_id: 1,
            path: "/mnt".into(),
            read_only: false,
        }],
    )
    .expect_err("bucket overlapping volume must fail");
    assert!(
        vol_overlap_err.contains("overlaps volume"),
        "{vol_overlap_err}"
    );

    let mut zero_max = bucket_spec(1, "/data");
    zero_max.max_object_bytes = Some(0);
    let zero_err = validate_bucket_mount_specs(&[zero_max], &[])
        .expect_err("max_object_bytes == Some(0) must fail");
    assert!(zero_err.contains("max_object_bytes"), "{zero_err}");
}

#[test]
fn cli_parses_repeatable_bucket_flags_in_control_and_image_modes() {
    let cmd = parse_args([
        "--control-socket",
        "/tmp/w.sock",
        "--blob-dir",
        "/tmp/blobs",
        "--exit-journal",
        "/tmp/exit.journal",
        "--pager-socket",
        "/tmp/pager.sock",
        "--bucket",
        "1,/data,prefix=datasets/",
        "--bucket=2,/outputs,rw,prefix=outputs/,max-bytes=1048576",
    ])
    .expect("parse control mode with --bucket");

    let WardenCommand::ControlSocket(args) = cmd else {
        panic!("expected ControlSocket");
    };
    assert_eq!(
        args.buckets,
        vec![
            WardenBucketMountSpec {
                grant_id: 1,
                path: "/data".into(),
                prefix: "datasets/".into(),
                read_only: true,
                max_object_bytes: None,
            },
            WardenBucketMountSpec {
                grant_id: 2,
                path: "/outputs".into(),
                prefix: "outputs/".into(),
                read_only: false,
                max_object_bytes: Some(1_048_576),
            },
        ]
    );

    // Rejects --bucket without --pager-socket in control mode.
    let err = parse_args([
        "--control-socket",
        "/tmp/w.sock",
        "--blob-dir",
        "/tmp/blobs",
        "--exit-journal",
        "/tmp/exit.journal",
        "--bucket",
        "1,/data",
    ])
    .expect_err("control mode --bucket requires --pager-socket");
    assert!(err.contains("--pager-socket"), "{err}");

    // Rejects --bucket with --run.
    let err = parse_args(["--run", "/bin/true", "--bucket", "1,/data"])
        .expect_err("--bucket with --run must fail");
    assert!(err.contains("--bucket"), "{err}");

    // Rejects --bucket overlapping --volume.
    let err = parse_args([
        "--control-socket",
        "/tmp/w.sock",
        "--blob-dir",
        "/tmp/blobs",
        "--exit-journal",
        "/tmp/exit.journal",
        "--pager-socket",
        "/tmp/pager.sock",
        "--volume",
        "7,/mnt",
        "--bucket",
        "1,/mnt/sub",
    ])
    .expect_err("--bucket overlapping --volume must fail");
    assert!(err.contains("overlaps"), "{err}");

    // Rejects --bucket combined with --export-root.
    let err = parse_args([
        "--control-socket",
        "/tmp/w.sock",
        "--blob-dir",
        "/tmp/blobs",
        "--exit-journal",
        "/tmp/exit.journal",
        "--pager-socket",
        "/tmp/pager.sock",
        "--export-root",
        "/tmp/root.id",
        "--bucket",
        "1,/data",
    ])
    .expect_err("--export-root with --bucket must fail");
    assert!(err.contains("--export-root"), "{err}");
}
