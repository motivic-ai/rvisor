use super::frame::DIR_BATCH_FRAME_HEADER_LEN;
use super::*;
use rvisor_protocol::{BlobClass, BlobId, BlobTag, HashAlgorithm, WireError};

fn sample_blob_delta(index: usize) -> ExtentDelta {
    ExtentDelta {
        file_offset: (index as u64) * EXTENT_ALIGN,
        len: EXTENT_ALIGN,
        backing: ExtentBacking::Blob(BlobSlice {
            blob_id: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Data),
                [0xAB; 32],
            ),
            offset: (index as u32) * (EXTENT_ALIGN as u32),
            len: EXTENT_ALIGN as u32,
        }),
    }
}

#[test]
fn publish_request_frame_len_matches_encoded_frame_exact() {
    let cases = [
        (0usize, None),
        (1, None),
        (17, None),
        (0, Some(0)),
        (1, Some(1)),
        (5, Some(12)),
        (256, Some(512)),
    ];
    for (delta_count, expected_versions_count) in cases {
        let deltas: Vec<ExtentDelta> = (0..delta_count).map(sample_blob_delta).collect();
        let expected_base_versions = expected_versions_count.map(|n| {
            (0..n)
                .map(|i| ((i as u64) * EXTENT_ALIGN, i as u64))
                .collect::<Vec<_>>()
        });
        let encoded = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 42,
            seq: 7,
            request: VolumeRequest::Publish {
                inode: 99,
                lease_epoch: 3,
                deltas,
                mtime_unix_ms: 1_700_000_000_000,
                expected_base_versions,
            },
        })
        .encode_frame(11)
        .expect("encode Publish frame");
        assert_eq!(
            publish_request_frame_len(delta_count, expected_versions_count),
            encoded.len(),
            "mismatch for delta_count={delta_count}, expected_versions_count={expected_versions_count:?}"
        );
    }
}

#[test]
fn create_file_extent_capacity_matches_encoded_frame_and_dir_batch_prefix() {
    for (name, frame_limit) in [
        ("large", 120 * 1024),
        ("a-longer-file-name.dat", 120 * 1024),
        ("x", 256),
        (
            "exact-zero",
            DIR_BATCH_FRAME_HEADER_LEN + 53 + "exact-zero".len(),
        ),
    ] {
        let cap = create_file_extent_capacity(name, frame_limit)
            .expect("frame_limit must fit at least 0 extents");

        let make_op = |n: usize| DirBatchOp::CreateFile {
            parent: ROOT_INODE,
            inode: 100,
            name: name.to_string(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            extents: (0..n).map(sample_blob_delta).collect(),
            size: (n as u64) * EXTENT_ALIGN,
            mtime_unix_ms: 1_700_000_000_000,
        };

        let op_at_cap = make_op(cap);
        let encoded_at_cap = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 1,
            seq: 2,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: ROOT_INODE,
                epoch: 3,
                ops: vec![op_at_cap.clone()],
            },
        })
        .encode_frame(1)
        .expect("encode CreateFile at capacity");
        assert!(
            encoded_at_cap.len() <= frame_limit,
            "at-cap frame {} exceeded limit {frame_limit}",
            encoded_at_cap.len()
        );
        assert!(
            frame_limit - encoded_at_cap.len() < BLOB_EXTENT_DELTA_WIRE_LEN,
            "at-cap frame left room for another extent: {} vs {frame_limit}",
            encoded_at_cap.len()
        );
        assert_eq!(dir_batch_prefix(&[op_at_cap], frame_limit).unwrap(), 1);

        let op_over_cap = make_op(cap + 1);
        let encoded_over_cap = VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 1,
            seq: 2,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: ROOT_INODE,
                epoch: 3,
                ops: vec![op_over_cap.clone()],
            },
        })
        .encode_frame(1)
        .expect("encode CreateFile over capacity");
        assert!(
            encoded_over_cap.len() > frame_limit,
            "over-cap frame {} must exceed limit {frame_limit}",
            encoded_over_cap.len()
        );
        assert!(matches!(
            dir_batch_prefix(&[op_over_cap], frame_limit),
            Err(WireError::FrameTooLarge { .. })
        ));
    }

    // One byte smaller than the zero-extent CreateFile frame must fail with FrameTooLarge.
    let name = "too-small";
    let min_frame = DIR_BATCH_FRAME_HEADER_LEN + 53 + name.len();
    assert_eq!(create_file_extent_capacity(name, min_frame).unwrap(), 0);
    assert!(matches!(
        create_file_extent_capacity(name, min_frame - 1),
        Err(WireError::FrameTooLarge { .. })
    ));
}

#[test]
fn d12_new_wire_opcodes_roundtrip() {
    use rvisor_protocol::{BlobId, JobId, PlacementEpoch};

    let root = BlobId::from_bytes([0x5a; BlobId::WIRE_LEN]);
    let msgs = vec![
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 7,
            seq: 1,
            request: VolumeRequest::SnapshotVolume {
                volume_id: 11,
                quiesce: true,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::OpenSnapshotSession {
                volume_id: 11,
                tenant_id: 2,
                job_id: JobId::new(3, 4),
                placement_epoch: PlacementEpoch(5),
                client_instance: 77,
                snapshot_root: root,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 7,
            seq: 0,
            request: VolumeRequest::WaitRecalls {
                volume_id: 11,
                job_id: JobId::new(3, 4),
                timeout_ms: 5_000,
            },
        }),
        VolumeMessage::Request(VolumeRequestEnvelope {
            session_id: 7,
            seq: 2,
            request: VolumeRequest::QueryLock {
                inode: 42,
                owner: 1001,
                kind: LockKind::Exclusive,
                start: 16,
                len: 64,
            },
        }),
        VolumeMessage::Response(Ok(VolumeResponse::Snapshot {
            snapshot_id: 9,
            root_blob: root,
            log_index: 42,
        })),
    ];

    for (i, msg) in msgs.into_iter().enumerate() {
        let frame = msg.encode_frame(i as u64 + 1).expect("encode");
        let (hdr, decoded) = VolumeMessage::decode_frame(&frame).expect("decode");
        assert_eq!(hdr.correlation_id, i as u64 + 1);
        assert_eq!(decoded, msg);
    }
}
