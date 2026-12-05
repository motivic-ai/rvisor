use rvisor_blob::{BlobSlice, hash_data};
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch};

use crate::VolumeError;

use super::*;

#[test]
fn version_negotiation_handles_valid_and_disjoint_ranges() {
    assert_eq!(negotiate_volume_version(6, 6), Some(VOLUME_PROTO_VERSION));
    assert_eq!(negotiate_volume_version(5, 6), Some(VOLUME_PROTO_VERSION));
    assert_eq!(negotiate_volume_version(6, 7), Some(VOLUME_PROTO_VERSION));
    assert_eq!(negotiate_volume_version(5, 5), None);
    assert_eq!(negotiate_volume_version(4, 4), None);
    assert_eq!(negotiate_volume_version(3, 3), None);
    assert_eq!(negotiate_volume_version(1, 2), None);
    assert_eq!(negotiate_volume_version(7, 6), None);
    assert_eq!(negotiate_volume_version(7, 8), None);
}

#[test]
fn wire_roundtrip_requests_responses_and_recalls() {
    let blob_id = hash_data(b"extent-payload");
    let messages = [
        VolumeMessage::Hello {
            min_version: MIN_VOLUME_PROTO_VERSION,
            max_version: VOLUME_PROTO_VERSION,
        },
        VolumeMessage::HelloAck {
            negotiated_version: VOLUME_PROTO_VERSION,
        },
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 42,
            seq: 7,
            request: VolumeRequest::Publish {
                inode: 100,
                lease_epoch: 3,
                deltas: vec![
                    ExtentDelta {
                        file_offset: 0,
                        len: 4096,
                        backing: ExtentBacking::Blob(BlobSlice {
                            blob_id,
                            offset: 0,
                            len: 4096,
                        }),
                    },
                    ExtentDelta {
                        file_offset: 4096,
                        len: 4096,
                        backing: ExtentBacking::External(ExternalExtentRef {
                            grant_id: 9,
                            bucket: "my-bucket".into(),
                            key: "prefix/a.bin".into(),
                            pin: ExternalPin::ETag("\"abc123\"".into()),
                            offset: 0,
                            len: 4096,
                        }),
                    },
                ],
                mtime_unix_ms: 1_700_000_000_000,
                expected_base_versions: Some(vec![(0, 1), (4096, 0)]),
            },
        }),
        VolumeMessage::Response(Ok(VolumeResponse::GcRoots(VolumeGcRoots {
            root_index_blobs: vec![blob_id],
            unflushed_tail_blobs: vec![blob_id],
        }))),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::QueryAllGcRoots {
                cursor: None,
                limit: 128,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 1,
            request: VolumeRequest::QueryAllGcRoots {
                cursor: Some(blob_id),
                limit: MAX_GC_ROOTS_PAGE,
            },
        }),
        VolumeMessage::Response(Ok(VolumeResponse::AllGcRoots {
            roots: vec![blob_id],
            has_more: true,
            root_set_epoch: 7,
        })),
        VolumeMessage::Response(Ok(VolumeResponse::Unlinked { deleted_inode: 55 })),
        VolumeMessage::Response(Ok(VolumeResponse::Renamed {
            attr: InodeAttr {
                inode: 10,
                parent: ROOT_INODE,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 128,
                nlink: 1,
                mtime_unix_ms: 1_700_000_000_000,
                atime_unix_ms: 1_700_000_000_000,
                symlink_target: None,
            },
            replaced_inode: Some(20),
        })),
        VolumeMessage::Response(Ok(VolumeResponse::Renamed {
            attr: InodeAttr {
                inode: 11,
                parent: ROOT_INODE,
                kind: FileKind::Regular,
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 0,
                nlink: 1,
                mtime_unix_ms: 1_700_000_000_001,
                atime_unix_ms: 1_700_000_000_001,
                symlink_target: None,
            },
            replaced_inode: None,
        })),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 42,
            seq: 8,
            request: VolumeRequest::GetExtents {
                inode: 100,
                after_offset: Some(8192),
                max_bytes: 65_536,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSnapshotSession {
                volume_id: 7,
                tenant_id: 1,
                job_id: JobId::new(2, 3),
                placement_epoch: PlacementEpoch(4),
                client_instance: 99,
                snapshot_root: blob_id,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 42,
            seq: 0,
            request: VolumeRequest::WaitRecalls {
                volume_id: 7,
                job_id: JobId::new(2, 3),
                timeout_ms: 5_000,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 42,
            seq: 9,
            request: VolumeRequest::QueryLock {
                inode: 100,
                owner: 77,
                kind: LockKind::Exclusive,
                start: 16,
                len: 64,
            },
        }),
        VolumeMessage::Response(Ok(VolumeResponse::Extents {
            size: 16_384,
            extents: vec![Extent {
                file_offset: 12_288,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: 4096,
                }),
                version: 3,
            }],
            has_more: true,
        })),
        VolumeMessage::Response(Ok(VolumeResponse::LeaseGranted {
            epoch: 5,
            size: 8192,
            extents: vec![Extent {
                file_offset: 0,
                len: 4096,
                backing: ExtentBacking::Blob(BlobSlice {
                    blob_id,
                    offset: 0,
                    len: 4096,
                }),
                version: 1,
            }],
            has_more_extents: true,
        })),
        VolumeMessage::Response(Ok(VolumeResponse::Lock {
            result: LockResult::Acquired,
            revalidated_size: 4096,
            extent_versions: vec![(0, 1)],
            extent_versions_truncated: true,
        })),
        VolumeMessage::Response(Err(WireVolumeError {
            code: 11,
            message: "stale lease epoch".into(),
        })),
        VolumeMessage::Recall(RecallNotice::DirRecall {
            volume_id: 5,
            dir_inode: 12,
            epoch: 99,
            reason: RecallReason::DirLookup,
        }),
    ];

    for (i, msg) in messages.iter().enumerate() {
        let encoded = msg.encode_frame(i as u64 + 10).expect("encode");
        let (hdr, decoded) = VolumeMessage::decode_frame(&encoded).expect("decode");
        assert_eq!(hdr.version, VOLUME_PROTO_VERSION);
        assert_eq!(hdr.correlation_id, i as u64 + 10);
        assert_eq!(&decoded, msg);
    }
}

#[test]
fn wire_not_leader_error_roundtrip() {
    let with_hint = VolumeError::NotLeader {
        leader_hint: Some("127.0.0.1:7101".into()),
        term: LeaderTerm(42),
    };
    let wire = WireVolumeError::from(&with_hint);
    assert_eq!(wire.code, 27);
    assert!(matches!(
        VolumeError::from(wire),
        VolumeError::NotLeader {
            leader_hint: Some(ref hint),
            term: LeaderTerm(42),
        } if hint == "127.0.0.1:7101"
    ));

    let without_hint = VolumeError::NotLeader {
        leader_hint: None,
        term: LeaderTerm(9),
    };
    let wire = WireVolumeError::from(&without_hint);
    assert_eq!(wire.code, 27);
    assert!(matches!(
        VolumeError::from(wire),
        VolumeError::NotLeader {
            leader_hint: None,
            term: LeaderTerm(9),
        }
    ));
}

#[test]
fn extent_wire_len_matches_encoded_bytes_and_pack_extent_page_respects_budget() {
    let blob_id = hash_data(b"extent-len");
    let blob_ext = Extent {
        file_offset: 0,
        len: 4096,
        backing: ExtentBacking::Blob(BlobSlice {
            blob_id,
            offset: 128,
            len: 4096,
        }),
        version: 7,
    };
    let ext_ext = Extent {
        file_offset: 4096,
        len: 4096,
        backing: ExtentBacking::External(ExternalExtentRef {
            grant_id: 9,
            bucket: "test-bucket".into(),
            key: "dir/file.bin".into(),
            pin: ExternalPin::VersionId("v42".into()),
            offset: 0,
            len: 4096,
        }),
        version: 2,
    };
    for ext in [&blob_ext, &ext_ext] {
        let mut w = BinWriter::new();
        encode_extent(&mut w, ext).unwrap();
        assert_eq!(w.len(), extent_wire_len(ext));
    }

    // Packing with a tight budget takes at least 1 extent for forward progress and splits cleanly.
    let list = vec![blob_ext.clone(), ext_ext.clone(), blob_ext.clone()];
    let (p1, more1) = pack_extent_page(&list, 1);
    assert_eq!(p1.len(), 1);
    assert!(more1);

    let exact_two = extent_wire_len(&blob_ext) + extent_wire_len(&ext_ext);
    let (p2, more2) = pack_extent_page(&list, exact_two);
    assert_eq!(p2.len(), 2);
    assert!(more2);

    let (p3, more3) = pack_extent_page(&list, exact_two + extent_wire_len(&blob_ext));
    assert_eq!(p3.len(), 3);
    assert!(!more3);
}
