use rvisor_blob::{hash_data, hash_index};

use super::*;

#[test]
fn roundtrip_all_requests_and_responses() {
    let data_id = hash_data(b"hello pager");
    let idx_id = hash_index(b"index payload");
    let job = JobId::new(7, 42);

    let requests = [
        PagerRequest::Hello {
            min_version: PAGER_PROTO_VERSION,
            max_version: PAGER_PROTO_VERSION,
            job_id: job,
        },
        PagerRequest::ResolveBlob {
            blob_id: data_id,
            offset: 4096,
            len: 65536,
        },
        PagerRequest::QueryBlobPresence {
            blob_id: data_id,
            offset: 8192,
            len: 262_144,
        },
        PagerRequest::ResolveExternal {
            grant_id: 9,
            key: "datasets/train.bin".into(),
            pin: ExternalPin::Etag("abc123".into()),
            offset: 0,
            len: 262_144,
        },
        PagerRequest::ResolveExternal {
            grant_id: 10,
            key: "weights/v2.safetensors".into(),
            pin: ExternalPin::VersionId("v17".into()),
            offset: 1024,
            len: 4096,
        },
        PagerRequest::UnpinBlob { blob_id: data_id },
        PagerRequest::RedeclarePins {
            blobs: vec![data_id, idx_id],
        },
        PagerRequest::Prefetch {
            targets: vec![
                PrefetchRange {
                    blob_id: data_id,
                    offset: 0,
                    len: 4096,
                },
                PrefetchRange {
                    blob_id: idx_id,
                    offset: 4096,
                    len: 8192,
                },
            ],
        },
        PagerRequest::PutMemfd {
            class: BlobClass::Data,
            offset: 128,
            len: 65_536,
        },
        PagerRequest::PeerServe {
            transfer_key: "mig-1-epoch-2".into(),
            total_len: 1_048_576,
        },
        PagerRequest::PeerPull {
            transfer_key: "mig-1-epoch-2".into(),
            src_offset: 4096,
            dst_offset: 8192,
            len: 4096,
        },
        PagerRequest::PeerRelease {
            transfer_key: "mig-1-epoch-2".into(),
        },
        PagerRequest::VolumeRelay {
            volume_id: 99,
            seq: 1234,
            payload: vec![1, 2, 3, 4, 5],
        },
        PagerRequest::HeadExternal {
            grant_id: 3,
            key: "datasets/file.parquet".into(),
        },
        PagerRequest::ListExternal {
            grant_id: 3,
            prefix: "datasets/".into(),
            delimiter: Some("/".into()),
            continuation_token: Some("tok-1".into()),
            max_keys: Some(50),
        },
        PagerRequest::ListExternal {
            grant_id: 3,
            prefix: String::new(),
            delimiter: None,
            continuation_token: None,
            max_keys: None,
        },
        PagerRequest::PutExternal {
            grant_id: 4,
            key: "out/checkpoint.bin".into(),
            offset: 512,
            len: 16_384,
        },
        PagerRequest::DeleteExternal {
            grant_id: 4,
            key: "out/old.bin".into(),
        },
    ];

    for (i, req) in requests.iter().enumerate() {
        let encoded = encode_request(PAGER_PROTO_VERSION, i as u64 + 1, req).unwrap();
        let decoded = decode_request(&encoded).unwrap();
        assert_eq!(decoded.version, PAGER_PROTO_VERSION);
        assert_eq!(decoded.req_id, i as u64 + 1);
        assert_eq!(&decoded.request, req);
    }

    let responses = [
        PagerResponse::HelloAck {
            negotiated_version: PAGER_PROTO_VERSION,
        },
        PagerResponse::Ok,
        PagerResponse::Resolved {
            present_offset: 0,
            present_len: 262_144,
            total_len: 1_048_576,
        },
        PagerResponse::PutComplete {
            blob_id: data_id,
            meta: BlobMeta {
                size: 11,
                last_written_unix_ms: 1_700_000_000_000,
                version_id: Some("v1".into()),
            },
        },
        PagerResponse::PutComplete {
            blob_id: idx_id,
            meta: BlobMeta {
                size: 13,
                last_written_unix_ms: 1_700_000_000_001,
                version_id: None,
            },
        },
        PagerResponse::VolumeRelayReply {
            payload: vec![9, 8, 7],
        },
        PagerResponse::NotPresent,
        PagerResponse::ExternalHead {
            size: 1_048_576,
            pin: ExternalPin::Etag("etag-abc".into()),
            last_modified_unix_ms: Some(1_700_000_000_000),
        },
        PagerResponse::ExternalHead {
            size: 0,
            pin: ExternalPin::VersionId("v42".into()),
            last_modified_unix_ms: None,
        },
        PagerResponse::ExternalList {
            page: ExternalListPage {
                entries: vec![ExternalListEntry {
                    key: "datasets/a.bin".into(),
                    size: 1234,
                    etag: Some("e1".into()),
                    last_modified_unix_ms: Some(1_700_000_123_000),
                }],
                common_prefixes: vec!["datasets/sub/".into()],
                next_continuation_token: Some("tok-next".into()),
                is_truncated: true,
            },
        },
        PagerResponse::ExternalPutComplete {
            pin: ExternalPin::VersionId("v99".into()),
        },
        PagerResponse::Error {
            code: ErrorCode::Unauthorized,
            message: "grant denied".into(),
        },
        PagerResponse::Error {
            code: ErrorCode::QuotaExceeded,
            message: "past the job bound".into(),
        },
    ];

    for (i, resp) in responses.iter().enumerate() {
        let encoded = encode_response(PAGER_PROTO_VERSION, i as u64 + 100, resp).unwrap();
        let decoded = decode_response(&encoded).unwrap();
        assert_eq!(decoded.version, PAGER_PROTO_VERSION);
        assert_eq!(decoded.req_id, i as u64 + 100);
        assert_eq!(&decoded.response, resp);
    }
}

#[test]
fn version_negotiation_v2_only() {
    assert_eq!(MIN_PAGER_PROTO_VERSION, 2);
    assert_eq!(PAGER_PROTO_VERSION, 2);
    assert_eq!(negotiate_version(2, 2).unwrap(), 2);
    assert_eq!(negotiate_version(1, 2).unwrap(), 2);
    assert_eq!(negotiate_version(2, 3).unwrap(), 2);
    assert!(matches!(
        negotiate_version(1, 1),
        Err(PagerError::UnsupportedVersion {
            found: 1,
            min: 2,
            max: 2
        })
    ));
    assert!(matches!(
        negotiate_version(0, 0),
        Err(PagerError::UnsupportedVersion {
            found: 0,
            min: 2,
            max: 2
        })
    ));
    assert!(matches!(
        negotiate_version(3, 4),
        Err(PagerError::UnsupportedVersion {
            found: 4,
            min: 2,
            max: 2
        })
    ));
    assert!(matches!(
        negotiate_version(3, 1),
        Err(PagerError::InvalidRequest(_))
    ));
}

#[test]
fn rejects_v1_frames_and_encoding() {
    let hello = PagerRequest::Hello {
        min_version: 1,
        max_version: 1,
        job_id: JobId::new(1, 1),
    };
    let query = PagerRequest::QueryBlobPresence {
        blob_id: hash_data(b"v2-only"),
        offset: 0,
        len: 4096,
    };
    for req in [&hello, &query] {
        assert!(matches!(
            encode_request(1, 1, req),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
        let mut v1_frame = encode_request(2, 1, req).unwrap();
        v1_frame[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            decode_request(&v1_frame),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
    }

    for resp in [&PagerResponse::Ok, &PagerResponse::NotPresent] {
        assert!(matches!(
            encode_response(1, 1, resp),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
        let mut v1_resp = encode_response(2, 1, resp).unwrap();
        v1_resp[4..6].copy_from_slice(&1u16.to_le_bytes());
        assert!(matches!(
            decode_response(&v1_resp),
            Err(PagerError::UnsupportedVersion {
                found: 1,
                min: 2,
                max: 2
            })
        ));
    }
}

#[test]
fn rejects_corrupt_and_trailing_frames() {
    let mut raw = encode_request(
        PAGER_PROTO_VERSION,
        7,
        &PagerRequest::UnpinBlob {
            blob_id: hash_data(b"x"),
        },
    )
    .unwrap();
    // Trailing byte
    raw.push(0xFF);
    assert!(decode_request(&raw).is_err());
    raw.pop();

    // Wrong fd_count in header
    let mut bad_fd = raw.clone();
    bad_fd[7] = 1;
    assert!(decode_request(&bad_fd).is_err());

    // Unsupported version in header
    let mut bad_ver = raw.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        decode_request(&bad_ver),
        Err(PagerError::UnsupportedVersion { found: 99, .. })
    ));

    // Bad magic
    let mut bad_magic = raw;
    bad_magic[0] = b'X';
    assert!(decode_request(&bad_magic).is_err());
}
