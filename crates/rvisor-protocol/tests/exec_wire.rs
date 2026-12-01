#![forbid(unsafe_code)]
use rvisor_protocol::{
    DEFAULT_EXEC_TIMEOUT_MS, DEFAULT_FRAME_VERSION, EXEC_PROTOCOL_VERSION, FrameHeader, JobId,
    LeaderTerm, LeaseTerm, MAX_EXEC_ENTRIES, MAX_EXEC_OUTPUT_BYTES, MAX_EXEC_TIMEOUT_MS,
    PROTOCOL_VERSION, PlacementEpoch, WardenControlMessage, WardenExec, WardenExecResult,
    WireError, WorkerExecRequest, WorkerExecResponse, WorkerMessage,
};

fn command() -> WardenExec {
    WardenExec {
        argv: vec!["/bin/printf".into(), "%s".into(), "two words".into()],
        env: vec![("VALUE".into(), "a=b".into())],
        workdir: Some("/tmp".into()),
        timeout_ms: 1250,
    }
}

fn worker_req() -> WorkerExecRequest {
    WorkerExecRequest {
        leader_term: LeaderTerm(5),
        lease_term: LeaseTerm(9),
        job_id: JobId::new(2, 3),
        epoch: PlacementEpoch(7),
        request_id: [0xA5; 16],
        issued_unix_ms: 1_700_000_000_000,
        exec: command(),
        auth: [0; 32],
    }
}

fn reframe(version: u16, msg_type: u16, payload: &[u8]) -> Vec<u8> {
    let hdr = FrameHeader {
        version,
        msg_type,
        payload_len: payload.len() as u32,
        correlation_id: 1,
    };
    let mut out = Vec::with_capacity(FrameHeader::WIRE_LEN + payload.len());
    out.extend_from_slice(&hdr.encode());
    out.extend_from_slice(payload);
    out
}

#[test]
fn exec_round_trips_and_signs_placement_replay_and_arguments() {
    let mut req = worker_req();
    let msg = WorkerMessage::ExecRequest(req.clone());
    let bytes = msg
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 73)
        .unwrap();
    assert_eq!(WorkerMessage::decode_frame(&bytes).unwrap().1, msg);
    assert_eq!(
        msg.encode_frame_with_version(DEFAULT_FRAME_VERSION, 73),
        Err(WireError::UnsupportedVersion(DEFAULT_FRAME_VERSION))
    );
    assert_eq!(
        msg.encode_frame_with_version(PROTOCOL_VERSION, 73),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION))
    );

    let mac = msg.peer_auth_input().unwrap();
    let mut changed = req.clone();
    changed.request_id[0] ^= 1;
    assert_ne!(
        WorkerMessage::ExecRequest(changed)
            .peer_auth_input()
            .unwrap(),
        mac
    );
    let mut changed = req.clone();
    changed.issued_unix_ms += 1;
    assert_ne!(
        WorkerMessage::ExecRequest(changed)
            .peer_auth_input()
            .unwrap(),
        mac
    );
    req.exec.argv[1].push('x');
    assert_ne!(
        WorkerMessage::ExecRequest(req.clone())
            .peer_auth_input()
            .unwrap(),
        mac
    );
    let a = WorkerMessage::ExecRequest(req.clone())
        .peer_auth_input()
        .unwrap();
    req.epoch = PlacementEpoch(8);
    assert_ne!(
        WorkerMessage::ExecRequest(req).peer_auth_input().unwrap(),
        a
    );
}

#[test]
fn warden_result_preserves_binary_stdout_and_bounds_each_stream() {
    let result = WardenControlMessage::ExecResult(WardenExecResult::Exited {
        exit_code: 7,
        stdout: vec![0xff, 0],
        stderr: b"failure".to_vec(),
    });
    let bytes = result
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 4)
        .unwrap();
    assert_eq!(
        WardenControlMessage::decode_frame(&bytes).unwrap().1,
        result
    );
    assert_eq!(
        result.encode_frame_with_version(PROTOCOL_VERSION, 4),
        Err(WireError::UnsupportedVersion(PROTOCOL_VERSION))
    );
    let too_large = WardenControlMessage::ExecResult(WardenExecResult::Exited {
        exit_code: 0,
        stdout: vec![],
        stderr: vec![0; MAX_EXEC_OUTPUT_BYTES + 1],
    });
    assert!(
        too_large
            .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 4)
            .is_err()
    );
    let mut bad = command();
    bad.argv[1].push('\0');
    assert!(bad.validate().is_err());
}

#[test]
fn decode_rejects_truncation_at_every_byte_and_trailing_bytes() {
    let worker_frames = [
        WorkerMessage::ExecRequest(worker_req())
            .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 1)
            .unwrap(),
        WorkerMessage::ExecResponse(WorkerExecResponse {
            job_id: JobId::new(1, 2),
            result: WardenExecResult::Exited {
                exit_code: 0,
                stdout: b"out".to_vec(),
                stderr: b"err".to_vec(),
            },
        })
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 2)
        .unwrap(),
        WorkerMessage::ExecResponse(WorkerExecResponse {
            job_id: JobId::new(1, 2),
            result: WardenExecResult::Failed {
                code: -110,
                message: "timeout".into(),
            },
        })
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 3)
        .unwrap(),
    ];
    for frame in &worker_frames {
        let hdr = FrameHeader::decode_worker(frame).unwrap();
        let payload = &frame[FrameHeader::WIRE_LEN..];
        for len in 0..payload.len() {
            assert!(
                WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &payload[..len]).is_err(),
                "worker msg_type={} accepted truncation at {len}/{}",
                hdr.msg_type,
                payload.len()
            );
        }
        let mut with_extra = payload.to_vec();
        with_extra.push(0);
        assert_eq!(
            WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &with_extra),
            Err(WireError::TrailingBytes(1))
        );
    }

    let warden_frames = [
        WardenControlMessage::Exec(command())
            .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 1)
            .unwrap(),
        WardenControlMessage::ExecResult(WardenExecResult::Exited {
            exit_code: 3,
            stdout: b"hi".to_vec(),
            stderr: b"lo".to_vec(),
        })
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 2)
        .unwrap(),
        WardenControlMessage::ExecResult(WardenExecResult::Failed {
            code: -16,
            message: "busy".into(),
        })
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 3)
        .unwrap(),
    ];
    for frame in &warden_frames {
        let hdr = FrameHeader::decode_warden(frame).unwrap();
        let payload = &frame[FrameHeader::WIRE_LEN..];
        for len in 0..payload.len() {
            assert!(
                WardenControlMessage::decode_payload(hdr.version, hdr.msg_type, &payload[..len])
                    .is_err(),
                "warden msg_type={} accepted truncation at {len}/{}",
                hdr.msg_type,
                payload.len()
            );
        }
        let mut with_extra = payload.to_vec();
        with_extra.push(0);
        assert_eq!(
            WardenControlMessage::decode_payload(hdr.version, hdr.msg_type, &with_extra),
            Err(WireError::TrailingBytes(1))
        );
    }
}

#[test]
fn decode_rejects_oversize_counts_outputs_invalid_tags_and_bad_timeouts() {
    // timeout_ms == 0 and timeout_ms > MAX_EXEC_TIMEOUT_MS fail validate, encode, and wire decode.
    for bad_timeout in [0, MAX_EXEC_TIMEOUT_MS + 1, u64::MAX] {
        let mut bad = command();
        bad.timeout_ms = bad_timeout;
        assert!(bad.validate().is_err());
        assert!(
            WardenControlMessage::Exec(bad)
                .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 1)
                .is_err()
        );

        let mut frame = WardenControlMessage::Exec(command())
            .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 1)
            .unwrap();
        let start = frame.len() - 8;
        frame[start..].copy_from_slice(&bad_timeout.to_le_bytes());
        assert!(WardenControlMessage::decode_frame(&frame).is_err());
    }
    let mut at_max = command();
    at_max.timeout_ms = MAX_EXEC_TIMEOUT_MS;
    assert!(at_max.validate().is_ok());
    let mut at_default = command();
    at_default.timeout_ms = DEFAULT_EXEC_TIMEOUT_MS;
    assert!(at_default.validate().is_ok());

    // Oversize argc (0 and MAX_EXEC_ENTRIES + 1) and envc (MAX_EXEC_ENTRIES + 1).
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u16.to_le_bytes());
    assert!(WardenControlMessage::decode_payload(EXEC_PROTOCOL_VERSION, 115, &payload).is_err());

    let over_entries = (MAX_EXEC_ENTRIES as u16) + 1;
    let mut payload = Vec::new();
    payload.extend_from_slice(&over_entries.to_le_bytes());
    assert!(WardenControlMessage::decode_payload(EXEC_PROTOCOL_VERSION, 115, &payload).is_err());

    let mut payload = Vec::new();
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.extend_from_slice(&1u16.to_le_bytes());
    payload.push(b'x');
    payload.extend_from_slice(&over_entries.to_le_bytes());
    assert!(WardenControlMessage::decode_payload(EXEC_PROTOCOL_VERSION, 115, &payload).is_err());

    // Oversize stdout and stderr lengths on wire decode.
    let over_out = (MAX_EXEC_OUTPUT_BYTES as u32) + 1;
    let mut bad_stdout = vec![0u8];
    bad_stdout.extend_from_slice(&0u32.to_le_bytes());
    bad_stdout.extend_from_slice(&over_out.to_le_bytes());
    assert!(WardenControlMessage::decode_payload(EXEC_PROTOCOL_VERSION, 116, &bad_stdout).is_err());

    let mut bad_stderr = vec![0u8];
    bad_stderr.extend_from_slice(&0u32.to_le_bytes());
    bad_stderr.extend_from_slice(&0u32.to_le_bytes());
    bad_stderr.extend_from_slice(&over_out.to_le_bytes());
    assert!(WardenControlMessage::decode_payload(EXEC_PROTOCOL_VERSION, 116, &bad_stderr).is_err());

    // Invalid result tags on both warden and worker response paths.
    for bad_tag in [2u8, 255u8] {
        let mut p = vec![bad_tag];
        p.extend_from_slice(&0u32.to_le_bytes());
        assert!(WardenControlMessage::decode_payload(EXEC_PROTOCOL_VERSION, 116, &p).is_err());
        let mut wp = JobId::new(1, 2).to_le_bytes().to_vec();
        wp.extend_from_slice(&p);
        let frame = reframe(EXEC_PROTOCOL_VERSION, 26, &wp);
        assert!(WorkerMessage::decode_frame(&frame).is_err());
    }
}
