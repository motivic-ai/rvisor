use super::*;
use crate::runtime::{MAX_MAINTENANCE_TOKEN_LEN, RuntimeMaintenanceKind, RuntimeMaintenanceNotice};

#[test]
fn maintenance_notice_request_and_response_roundtrip() {
    let req = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(3, 42),
        attempt: Attempt(2),
        epoch: PlacementEpoch(9),
        notice: RuntimeMaintenanceNotice {
            id: "quota-42-2".into(),
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 5_000,
            reason: Some("quota_exhausted".into()),
        },
    });
    let frame = req.encode_frame(77).expect("encode maintenance req");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode maintenance req");
    assert_eq!(hdr.correlation_id, 77);
    assert_eq!(hdr.msg_type, WorkerMessage::MSG_MAINTENANCE_NOTICE_REQ);
    assert_eq!(decoded, req);

    // Also verify `reason: None` roundtrips cleanly.
    let req_no_reason = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 7),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: RuntimeMaintenanceNotice {
            id: "maint-1".into(),
            kind: RuntimeMaintenanceKind::Migrate,
            grace_ms: 0,
            reason: None,
        },
    });
    let frame = req_no_reason
        .encode_frame(88)
        .expect("encode maintenance req without reason");
    let (_, decoded) = WorkerMessage::decode_frame(&frame).expect("decode req without reason");
    assert_eq!(decoded, req_no_reason);

    for status in [
        MaintenanceNoticeStatus::Delivered,
        MaintenanceNoticeStatus::NotFound,
        MaintenanceNoticeStatus::Failed,
    ] {
        let resp = WorkerMessage::MaintenanceNoticeResponse(MaintenanceNoticeResponse {
            job_id: JobId::new(3, 42),
            status,
        });
        let frame = resp.encode_frame(99).expect("encode maintenance resp");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode maintenance resp");
        assert_eq!(hdr.correlation_id, 99);
        assert_eq!(hdr.msg_type, WorkerMessage::MSG_MAINTENANCE_NOTICE_RESP);
        assert_eq!(decoded, resp);
    }
}

#[test]
fn maintenance_notice_rejects_malformed_frames() {
    // Whitespace or empty id rejected on encode.
    let bad_id = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: RuntimeMaintenanceNotice {
            id: "bad id".into(),
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 1_000,
            reason: Some("quota_exhausted".into()),
        },
    });
    assert_eq!(
        bad_id.encode_frame(1),
        Err(WireError::InvalidField("maintenance.id"))
    );

    // Overlong reason rejected on encode.
    let overlong_reason = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: RuntimeMaintenanceNotice {
            id: "ok".into(),
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 1_000,
            reason: Some("x".repeat(MAX_MAINTENANCE_TOKEN_LEN + 1)),
        },
    });
    assert_eq!(
        overlong_reason.encode_frame(1),
        Err(WireError::InvalidField("maintenance.reason"))
    );

    // Unknown MaintenanceNoticeStatus discriminant rejected on decode.
    let resp = WorkerMessage::MaintenanceNoticeResponse(MaintenanceNoticeResponse {
        job_id: JobId::new(1, 1),
        status: MaintenanceNoticeStatus::Delivered,
    });
    let mut bad_status_frame = resp.encode_frame(5).unwrap();
    let last = bad_status_frame.len() - 1;
    bad_status_frame[last] = 9;
    assert_eq!(
        WorkerMessage::decode_frame(&bad_status_frame),
        Err(WireError::InvalidDiscriminant {
            field: "maintenance_notice_response.status",
            value: 9,
        })
    );

    // Truncated request payload rejected on decode.
    let valid_req = WorkerMessage::MaintenanceNoticeRequest(MaintenanceNoticeRequest {
        job_id: JobId::new(1, 1),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        notice: RuntimeMaintenanceNotice {
            id: "ok".into(),
            kind: RuntimeMaintenanceKind::Terminate,
            grace_ms: 500,
            reason: Some("quota_exhausted".into()),
        },
    });
    let frame = valid_req.encode_frame(1).unwrap();
    assert!(matches!(
        WorkerMessage::decode_frame(&frame[..frame.len() - 3]),
        Err(WireError::BufferTooShort { .. })
    ));

    // Trailing bytes rejected on decode.
    let mut payload = frame[FrameHeader::WIRE_LEN..].to_vec();
    payload.push(0xFF);
    assert_eq!(
        WorkerMessage::decode_payload(
            PROTOCOL_VERSION,
            WorkerMessage::MSG_MAINTENANCE_NOTICE_REQ,
            &payload
        ),
        Err(WireError::TrailingBytes(1))
    );
}

#[test]
fn exec_handle_messages_roundtrip_and_peer_auth() {
    use crate::exec::RuntimeExec;
    use crate::runtime_exec_handle::{RuntimeExecState, RuntimeExecStreamKind};

    let job_id = JobId::new(2, 99);
    let epoch = PlacementEpoch(7);
    let auth = [0xAB; PEER_AUTH_LEN];

    let requests = [
        WorkerExecHandleRequest {
            job_id,
            epoch,
            op: WorkerExecHandleOp::Start(RuntimeExecStart {
                exec: RuntimeExec {
                    argv: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
                    env: vec![("K".into(), "V".into())],
                    workdir: Some("/tmp".into()),
                    timeout_ms: 5_000,
                },
                detached: true,
                stream: true,
                max_output_buffer_bytes: 65_536,
                stdin: Some(b"ping\n".to_vec()),
            }),
            auth,
        },
        WorkerExecHandleRequest {
            job_id,
            epoch,
            op: WorkerExecHandleOp::Poll { exec_id: 42 },
            auth,
        },
        WorkerExecHandleRequest {
            job_id,
            epoch,
            op: WorkerExecHandleOp::Output {
                exec_id: 42,
                stdout_offset: 10,
                stderr_offset: 20,
                max_bytes: 4096,
            },
            auth,
        },
        WorkerExecHandleRequest {
            job_id,
            epoch,
            op: WorkerExecHandleOp::Kill {
                exec_id: 42,
                signo: 15,
            },
            auth,
        },
        WorkerExecHandleRequest {
            job_id,
            epoch,
            op: WorkerExecHandleOp::Subscribe {
                exec_id: 42,
                stdout_offset: 0,
                stderr_offset: 5,
            },
            auth,
        },
    ];

    for (idx, req) in requests.into_iter().enumerate() {
        let msg = WorkerMessage::ExecHandleRequest(req);
        assert_eq!(msg.peer_auth(), Some(auth));
        assert!(msg.peer_auth_input().is_some());
        let corr = (idx as u64) + 1;
        let frame = msg.encode_frame(corr).expect("encode exec handle req");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode exec handle req");
        assert_eq!(hdr.msg_type, WorkerMessage::MSG_EXEC_HANDLE_REQ);
        assert_eq!(hdr.msg_type, 35);
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(decoded, msg);
    }

    let responses = [
        WorkerExecHandleResult::Started {
            exec_id: 42,
            pid: 1234,
        },
        WorkerExecHandleResult::Status(RuntimeExecStatus {
            exec_id: 42,
            state: RuntimeExecState::Exited {
                exit_code: 0,
                signal: Some(15),
            },
            stdout_bytes: 100,
            stderr_bytes: 20,
            stdout_dropped_bytes: 4,
            stderr_dropped_bytes: 0,
        }),
        WorkerExecHandleResult::Output(RuntimeExecOutputSlice {
            exec_id: 42,
            stdout: b"hello".to_vec(),
            stdout_offset: 0,
            stdout_next_offset: 5,
            stderr: b"err".to_vec(),
            stderr_offset: 1,
            stderr_next_offset: 4,
            done: true,
        }),
        WorkerExecHandleResult::KillAck,
        WorkerExecHandleResult::Subscribed,
        WorkerExecHandleResult::Error {
            code: -2,
            message: "exec not found".into(),
        },
    ];

    for (idx, result) in responses.into_iter().enumerate() {
        let msg = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse { job_id, result });
        let corr = 100 + idx as u64;
        let frame = msg.encode_frame(corr).expect("encode exec handle resp");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode exec handle resp");
        assert_eq!(hdr.msg_type, WorkerMessage::MSG_EXEC_HANDLE_RESP);
        assert_eq!(hdr.msg_type, 36);
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(decoded, msg);
    }

    let events = [
        RuntimeExecStreamEvent::Chunk {
            exec_id: 42,
            stream: RuntimeExecStreamKind::Stdout,
            offset: 0,
            data: b"chunk-1".to_vec(),
        },
        RuntimeExecStreamEvent::Truncated {
            exec_id: 42,
            stream: RuntimeExecStreamKind::Stderr,
            dropped_until: 512,
        },
        RuntimeExecStreamEvent::Done {
            exec_id: 42,
            state: RuntimeExecState::Failed {
                code: -13,
                message: "permission denied".into(),
            },
        },
    ];

    for (idx, ev) in events.into_iter().enumerate() {
        let msg = WorkerMessage::ExecStreamEvent(ev);
        let corr = 200 + idx as u64;
        let frame = msg.encode_frame(corr).expect("encode exec stream event");
        let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode exec stream event");
        assert_eq!(hdr.msg_type, WorkerMessage::MSG_EXEC_STREAM_EVENT);
        assert_eq!(hdr.msg_type, 37);
        assert_eq!(hdr.correlation_id, corr);
        assert_eq!(decoded, msg);
    }
}

#[test]
fn exec_handle_rejects_malformed_frames() {
    let job_id = JobId::new(1, 1);
    let epoch = PlacementEpoch(1);

    // Invalid signal rejected on encode.
    let bad_sig = WorkerMessage::ExecHandleRequest(WorkerExecHandleRequest {
        job_id,
        epoch,
        op: WorkerExecHandleOp::Kill {
            exec_id: 1,
            signo: 0,
        },
        auth: [0; PEER_AUTH_LEN],
    });
    assert_eq!(
        bad_sig.encode_frame(1),
        Err(WireError::InvalidField("worker_exec_handle.signo"))
    );

    // Excessive max_bytes rejected on encode.
    let bad_max = WorkerMessage::ExecHandleRequest(WorkerExecHandleRequest {
        job_id,
        epoch,
        op: WorkerExecHandleOp::Output {
            exec_id: 1,
            stdout_offset: 0,
            stderr_offset: 0,
            max_bytes: (MAX_EXEC_OUTPUT_BYTES as u32) + 1,
        },
        auth: [0; PEER_AUTH_LEN],
    });
    assert_eq!(
        bad_max.encode_frame(1),
        Err(WireError::InvalidField("worker_exec_handle.max_bytes"))
    );

    // Overlong error message rejected on encode.
    let bad_err = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
        job_id,
        result: WorkerExecHandleResult::Error {
            code: -5,
            message: "x".repeat(MAX_EXEC_ERROR_LEN + 1),
        },
    });
    assert_eq!(
        bad_err.encode_frame(1),
        Err(WireError::InvalidField("worker_exec_handle_result.message"))
    );

    // Unknown op discriminant rejected on decode.
    let valid_req = WorkerMessage::ExecHandleRequest(WorkerExecHandleRequest {
        job_id,
        epoch,
        op: WorkerExecHandleOp::Poll { exec_id: 1 },
        auth: [0; PEER_AUTH_LEN],
    });
    let mut bad_op_payload = valid_req.encode_frame(1).unwrap()[FrameHeader::WIRE_LEN..].to_vec();
    bad_op_payload[18] = 99;
    assert_eq!(
        WorkerMessage::decode_payload(
            PROTOCOL_VERSION,
            WorkerMessage::MSG_EXEC_HANDLE_REQ,
            &bad_op_payload
        ),
        Err(WireError::InvalidDiscriminant {
            field: "worker_exec_handle.op",
            value: 99,
        })
    );

    // Unknown result discriminant rejected on decode.
    let valid_resp = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
        job_id,
        result: WorkerExecHandleResult::KillAck,
    });
    let mut bad_res_payload = valid_resp.encode_frame(1).unwrap()[FrameHeader::WIRE_LEN..].to_vec();
    bad_res_payload[10] = 77;
    assert_eq!(
        WorkerMessage::decode_payload(
            PROTOCOL_VERSION,
            WorkerMessage::MSG_EXEC_HANDLE_RESP,
            &bad_res_payload
        ),
        Err(WireError::InvalidDiscriminant {
            field: "worker_exec_handle_result",
            value: 77,
        })
    );

    // Truncated frame rejected on decode.
    let frame = valid_req.encode_frame(1).unwrap();
    assert!(matches!(
        WorkerMessage::decode_frame(&frame[..frame.len() - 4]),
        Err(WireError::BufferTooShort { .. })
    ));

    // Trailing bytes rejected on decode.
    let mut trailing = frame[FrameHeader::WIRE_LEN..].to_vec();
    trailing.push(0x01);
    assert_eq!(
        WorkerMessage::decode_payload(
            PROTOCOL_VERSION,
            WorkerMessage::MSG_EXEC_HANDLE_REQ,
            &trailing
        ),
        Err(WireError::TrailingBytes(1))
    );
}

#[test]
fn worker_fs_messages_roundtrip_and_peer_auth() {
    use crate::runtime_fs::{
        RuntimeFsDirEntry, RuntimeFsFileKind, RuntimeFsStat, RuntimeFsWatchEventKind,
    };

    let req = WorkerMessage::FsRequest(WorkerFsRequest {
        leader_term: LeaderTerm(7),
        lease_term: LeaseTerm(12),
        job_id: JobId::new(2, 99),
        epoch: PlacementEpoch(4),
        request: RuntimeFsRequest::Stat {
            path: "/workspace/hello.txt".into(),
            follow_symlinks: true,
            as_root: false,
        },
        auth: [0xAB; PEER_AUTH_LEN],
    });
    let frame = req.encode_frame(101).expect("encode fs req");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs req");
    assert_eq!(hdr.correlation_id, 101);
    assert_eq!(hdr.msg_type, 29);
    assert_eq!(decoded, req);

    // peer_auth_input zeroes the trailing MAC so signing is invariant to previous auth value.
    let mut other = req.clone();
    assert!(other.set_peer_auth([0x11; PEER_AUTH_LEN]));
    assert_eq!(req.peer_auth_input(), other.peer_auth_input());

    let resp_ok = WorkerMessage::FsResponse(WorkerFsResponse {
        job_id: JobId::new(2, 99),
        outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Stat(RuntimeFsStat {
            kind: RuntimeFsFileKind::Regular,
            size: 1234,
            mode: 0o644,
            uid: 1000,
            gid: 1000,
            nlink: 1,
            ino: 42,
            atime_ns: 10,
            mtime_ns: 20,
            ctime_ns: 30,
            symlink_target: None,
        })),
    });
    let frame = resp_ok.encode_frame(102).expect("encode fs resp ok");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs resp ok");
    assert_eq!(hdr.msg_type, 30);
    assert_eq!(decoded, resp_ok);

    let resp_entries = WorkerMessage::FsResponse(WorkerFsResponse {
        job_id: JobId::new(2, 99),
        outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Entries(vec![RuntimeFsDirEntry {
            name: "a.txt".into(),
            kind: RuntimeFsFileKind::Regular,
            ino: 7,
            size: 5,
            mode: 0o600,
            mtime_ns: 100,
        }])),
    });
    let frame = resp_entries
        .encode_frame(103)
        .expect("encode fs resp entries");
    let (_, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs resp entries");
    assert_eq!(decoded, resp_entries);

    let resp_err = WorkerMessage::FsResponse(WorkerFsResponse {
        job_id: JobId::new(2, 99),
        outcome: WorkerFsOutcome::Error {
            code: -2,
            message: "no such file or directory".into(),
        },
    });
    let frame = resp_err.encode_frame(104).expect("encode fs resp err");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs resp err");
    assert_eq!(hdr.msg_type, 30);
    assert_eq!(decoded, resp_err);

    let data_chunk = WorkerMessage::FsDataChunk {
        stream_id: 55,
        data: b"binary\x00payload".to_vec(),
        eof: true,
    };
    let frame = data_chunk.encode_frame(105).expect("encode fs data chunk");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs data chunk");
    assert_eq!(hdr.msg_type, 31);
    assert_eq!(decoded, data_chunk);

    let write_chunk = WorkerMessage::FsWriteChunk {
        stream_id: 56,
        data: vec![0xDE, 0xAD, 0xBE, 0xEF],
        finish: false,
    };
    let frame = write_chunk
        .encode_frame(106)
        .expect("encode fs write chunk");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs write chunk");
    assert_eq!(hdr.msg_type, 32);
    assert_eq!(decoded, write_chunk);

    let watch_event = WorkerMessage::FsWatchEvent(RuntimeFsWatchEvent {
        watch_id: 9,
        seq: 1,
        kind: RuntimeFsWatchEventKind::Renamed,
        path: "/workspace/new.txt".into(),
        old_path: Some("/workspace/old.txt".into()),
        is_dir: false,
    });
    let frame = watch_event
        .encode_frame(107)
        .expect("encode fs watch event");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs watch event");
    assert_eq!(hdr.msg_type, 33);
    assert_eq!(decoded, watch_event);

    let watch_close = WorkerMessage::FsWatchClose { watch_id: 9 };
    let frame = watch_close
        .encode_frame(108)
        .expect("encode fs watch close");
    let (hdr, decoded) = WorkerMessage::decode_frame(&frame).expect("decode fs watch close");
    assert_eq!(hdr.msg_type, 34);
    assert_eq!(decoded, watch_close);
}

#[test]
fn worker_fs_rejects_malformed_frames() {
    let oversized_data = WorkerMessage::FsDataChunk {
        stream_id: 1,
        data: vec![0u8; MAX_FS_CHUNK_BYTES + 1],
        eof: false,
    };
    assert_eq!(
        oversized_data.encode_frame(1),
        Err(WireError::InvalidField("fs_data_chunk.data"))
    );

    let oversized_write = WorkerMessage::FsWriteChunk {
        stream_id: 1,
        data: vec![0u8; MAX_FS_CHUNK_BYTES + 1],
        finish: true,
    };
    assert_eq!(
        oversized_write.encode_frame(1),
        Err(WireError::InvalidField("fs_write_chunk.data"))
    );

    let resp = WorkerMessage::FsResponse(WorkerFsResponse {
        job_id: JobId::new(1, 1),
        outcome: WorkerFsOutcome::Response(RuntimeFsResponse::Ok),
    });
    let mut bad_outcome = resp.encode_frame(1).unwrap();
    // Outcome discriminant sits right after 20-byte header + 10-byte job_id.
    bad_outcome[FrameHeader::WIRE_LEN + 10] = 7;
    assert_eq!(
        WorkerMessage::decode_frame(&bad_outcome),
        Err(WireError::InvalidDiscriminant {
            field: "worker_fs_response.outcome",
            value: 7,
        })
    );

    let close = WorkerMessage::FsWatchClose { watch_id: 42 };
    let frame = close.encode_frame(1).unwrap();
    let mut payload = frame[FrameHeader::WIRE_LEN..].to_vec();
    payload.push(0x00);
    assert_eq!(
        WorkerMessage::decode_payload(
            PROTOCOL_VERSION,
            WorkerMessage::MSG_FS_WATCH_CLOSE,
            &payload
        ),
        Err(WireError::TrailingBytes(1))
    );
}

#[test]
fn vivid_probe_spawn_snapshot_and_job_series_roundtrip() {
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
        identity: "w-vivid".to_owned(),
        listen_addr: "127.0.0.1:9000".to_owned(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            cpu_feature_fingerprint: [1; 32],
            total_memory_mib: 8192,
            total_cpu_millis: 4000,
            has_kvm: true,
            vivid: true,
            vivid_partial_restore: true,
            reclaimable: false,
            reclaim_notice_ms: 0,
            gpu_count: 0,
            kernel_major: 6,
            kernel_minor: 12,
            page_size_bytes: 4096,
            user_va_bits: 47,
            warden_build_digest: [2; 32],
            gpu_topology: crate::GpuTopologySummary::default(),
            gpu_classes: Vec::new(),
            vivid_machine_view_digest: [0x5A; 32],
            vivid_cpu_tags: vec![
                "intel-ice-lake".to_owned(),
                "intel-sapphire-rapids".to_owned(),
            ],
        },
    });
    let frame = join.encode_frame(11).unwrap();
    let (_, decoded) = WorkerMessage::decode_frame(&frame).unwrap();
    assert_eq!(decoded, join);

    // Reject vivid_cpu_tags when vivid == false.
    let WorkerMessage::JoinRequest(mut bad_join) = join.clone() else {
        unreachable!()
    };
    bad_join.probe.vivid = false;
    bad_join.probe.vivid_partial_restore = false;
    assert_eq!(
        WorkerMessage::JoinRequest(bad_join).encode_frame(12),
        Err(WireError::InvalidField("host_probe.vivid_cpu_tags"))
    );

    // Reject duplicate vivid_cpu_tags.
    let WorkerMessage::JoinRequest(mut dup_join) = join else {
        unreachable!()
    };
    dup_join.probe.vivid_cpu_tags = vec!["amd-zen4".into(), "amd-zen4".into()];
    assert_eq!(
        WorkerMessage::JoinRequest(dup_join).encode_frame(13),
        Err(WireError::InvalidField("host_probe.vivid_cpu_tags"))
    );

    // SpawnItem vivid_cpu_tag roundtrip + non-Vivid rejection.
    let mut item = SpawnItem {
        gpu_count: 0,
        gpu_kind: crate::GpuKind::ANY,
        request_id: [3; 16],
        job_id: JobId::new(1, 2),
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        source: SpawnSource::ColdBoot { spec: BlobId::ZERO },
        mode: SpawnMode::Clone,
        runtime: JobRuntime::Vivid,
        limits: JobLimits {
            cpu_millis: 1000,
            memory_mib: 512,
        },
        deadline_unix_ms: 10_000,
        tenant_id: 7,
        environment_id: 0,
        mesh_ids: [0; MAX_MESH_MEMBERSHIPS],
        sealed_secrets: Vec::new(),
        vivid_cpu_tag: Some("amd-zen4".to_owned()),
    };
    let batch = WorkerMessage::SpawnBatch(SpawnBatch {
        leader_term: LeaderTerm(1),
        lease_term: LeaseTerm(1),
        items: vec![item.clone()],
    });
    let (_, decoded_batch) = WorkerMessage::decode_frame(&batch.encode_frame(14).unwrap()).unwrap();
    assert_eq!(decoded_batch, batch);

    item.runtime = JobRuntime::Warden;
    assert_eq!(
        WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![item],
        })
        .encode_frame(15),
        Err(WireError::InvalidField("spawn_item.vivid_cpu_tag"))
    );

    // SnapshotResponse vivid metadata roundtrip.
    let snap = WorkerMessage::SnapshotResponse(SnapshotResponse {
        job_id: JobId::new(1, 2),
        epoch: PlacementEpoch(1),
        status: SnapshotStatus::Committed,
        captured_parts: SnapshotParts::FS_AND_MEMORY,
        manifest: BlobId::new(
            crate::BlobTag::new(crate::HashAlgorithm::Sha256Leaf, crate::BlobClass::Index),
            [0x77; 32],
        ),
        dirty_bytes: 4096,
        message: "ok".to_owned(),
        vivid_cpu_tag: Some("arm64-neoverse-v2".to_owned()),
        vivid_machine_view_digest: [0x99; 32],
    });
    let (_, decoded_snap) = WorkerMessage::decode_frame(&snap.encode_frame(16).unwrap()).unwrap();
    assert_eq!(decoded_snap, snap);

    // WorkerJobSeriesRequest + peer_auth_input + WorkerJobSeriesResponse roundtrip.
    let series_req = WorkerMessage::JobSeriesRequest(WorkerJobSeriesRequest {
        lease_term: LeaseTerm(4),
        job_id: JobId::new(2, 9),
        attempt: Attempt(1),
        t0_unix_ms: 1_000,
        t1_unix_ms: 20_000,
        auth: [0xEE; PEER_AUTH_LEN],
    });
    assert!(series_req.peer_auth_input().is_some());
    let (_, decoded_req) =
        WorkerMessage::decode_frame(&series_req.encode_frame(17).unwrap()).unwrap();
    assert_eq!(decoded_req, series_req);

    let series_resp = WorkerMessage::JobSeriesResponse(WorkerJobSeriesResponse {
        job_id: JobId::new(2, 9),
        attempt: Attempt(1),
        status: WorkerJobSeriesStatus::Points,
        epoch: PlacementEpoch(3),
        interval_ms: 10_000,
        peaks_sampled: false,
        points: vec![WorkerJobSeriesPoint {
            t_unix_ms: 10_000,
            cpu_usec_total: 250_000,
            memory_bytes: 64 * 1024 * 1024,
            memory_peak_bytes: 72 * 1024 * 1024,
        }],
    });
    let (_, decoded_resp) =
        WorkerMessage::decode_frame(&series_resp.encode_frame(18).unwrap()).unwrap();
    assert_eq!(decoded_resp, series_resp);

    let too_many = WorkerMessage::JobSeriesResponse(WorkerJobSeriesResponse {
        job_id: JobId::new(2, 9),
        attempt: Attempt(1),
        status: WorkerJobSeriesStatus::Points,
        epoch: PlacementEpoch(3),
        interval_ms: 10_000,
        peaks_sampled: false,
        points: vec![
            WorkerJobSeriesPoint {
                t_unix_ms: 1,
                cpu_usec_total: 1,
                memory_bytes: 1,
                memory_peak_bytes: 1,
            };
            MAX_JOB_SERIES_POINTS + 1
        ],
    });
    assert_eq!(
        too_many.encode_frame(19),
        Err(WireError::InvalidField("job_series_response.points"))
    );
}
