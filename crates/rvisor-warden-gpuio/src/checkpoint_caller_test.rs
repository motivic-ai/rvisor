use std::io::Cursor as IoCursor;

use super::CheckpointOp as Op;
use super::CuCheckpointState as St;
use super::RequestKind as Rk;
use super::ResponseBody as Rb;
use super::*;

fn req(seq: u64, pid: i32, kind: RequestKind) -> Request {
    Request { seq, pid, kind }
}

fn resp(seq: u64, op: Option<CheckpointOp>, body: ResponseBody) -> Response {
    Response { seq, op, body }
}

fn sample_uuid(seed: u8) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add(i as u8);
    }
    out
}

#[test]
fn request_roundtrip_all_ops_and_bounds() {
    let max_pairs: Vec<([u8; 16], [u8; 16])> = (0..MAX_UUID_PAIRS)
        .map(|i| (sample_uuid(i as u8), sample_uuid((i + 128) as u8)))
        .collect();

    let requests = vec![
        req(1, 42, Rk::GetState),
        req(2, 42, Rk::GetRestoreThreadId),
        req(3, 42, Rk::Lock { timeout_ms: 0 }),
        req(
            4,
            i32::MAX,
            Rk::Lock {
                timeout_ms: u32::MAX,
            },
        ),
        req(5, 100, Rk::Checkpoint),
        req(6, 100, Rk::Restore { uuid_pairs: vec![] }),
        req(
            7,
            100,
            Rk::Restore {
                uuid_pairs: vec![(sample_uuid(1), sample_uuid(2))],
            },
        ),
        req(
            8,
            100,
            Rk::Restore {
                uuid_pairs: max_pairs,
            },
        ),
        req(u64::MAX, 1, Rk::Unlock),
    ];

    for r in &requests {
        let encoded = r.encode().expect("encode request");
        assert!(encoded.len() <= MAX_FRAME_LEN);
        let decoded = Request::decode(&encoded).expect("decode request");
        assert_eq!(&decoded, r);
        assert_eq!(decoded.encode().unwrap(), encoded);
    }
}

#[test]
fn response_roundtrip_all_statuses_and_results() {
    let max_detail = "x".repeat(MAX_DETAIL_LEN);
    let responses = vec![
        resp(1, Some(Op::GetState), Rb::State(St::Running)),
        resp(2, Some(Op::GetState), Rb::State(St::Locked)),
        resp(3, Some(Op::GetState), Rb::State(St::Checkpointed)),
        resp(4, Some(Op::GetState), Rb::State(St::Failed)),
        resp(5, Some(Op::GetRestoreThreadId), Rb::RestoreThreadId(None)),
        resp(
            6,
            Some(Op::GetRestoreThreadId),
            Rb::RestoreThreadId(Some(98765)),
        ),
        resp(7, Some(Op::Lock), Rb::Ack),
        resp(8, Some(Op::Checkpoint), Rb::Ack),
        resp(9, Some(Op::Restore), Rb::Ack),
        resp(10, Some(Op::Unlock), Rb::Ack),
        resp(
            11,
            Some(Op::Lock),
            Rb::LockTimeout {
                detail: "timed out".into(),
            },
        ),
        resp(
            12,
            Some(Op::Checkpoint),
            Rb::NotSupported {
                detail: String::new(),
            },
        ),
        resp(
            13,
            Some(Op::Restore),
            Rb::CudaError {
                code: CUDA_ERROR_ILLEGAL_STATE,
                detail: max_detail,
            },
        ),
        resp(
            14,
            Some(Op::Unlock),
            Rb::CudaError {
                code: -1,
                detail: "negative code".into(),
            },
        ),
        resp(
            15,
            None,
            Rb::MalformedRequest {
                detail: "bad framing".into(),
            },
        ),
        resp(
            16,
            Some(Op::Lock),
            Rb::MalformedRequest {
                detail: "invalid pid".into(),
            },
        ),
        resp(
            17,
            None,
            Rb::UnsupportedVersion {
                detail: "v9".into(),
            },
        ),
        resp(
            18,
            None,
            Rb::UnsupportedOp {
                detail: "op 99".into(),
            },
        ),
    ];

    for r in &responses {
        let encoded = r.encode().expect("encode response");
        assert!(encoded.len() <= MAX_FRAME_LEN);
        let decoded = Response::decode(&encoded).expect("decode response");
        assert_eq!(&decoded, r);
        assert_eq!(decoded.encode().unwrap(), encoded);
    }
}

#[test]
fn every_truncation_length_is_rejected() {
    let req_bytes = req(
        9,
        123,
        Rk::Restore {
            uuid_pairs: vec![(sample_uuid(10), sample_uuid(20))],
        },
    )
    .encode()
    .unwrap();

    for cut in 0..req_bytes.len() {
        assert!(matches!(
            Request::decode(&req_bytes[..cut]),
            Err(CodecError::Truncated { .. })
        ));
    }

    let resp_samples = [
        resp(1, Some(Op::GetState), Rb::State(St::Locked))
            .encode()
            .unwrap(),
        resp(
            2,
            Some(Op::GetRestoreThreadId),
            Rb::RestoreThreadId(Some(777)),
        )
        .encode()
        .unwrap(),
        resp(
            3,
            Some(Op::Checkpoint),
            Rb::CudaError {
                code: 401,
                detail: "illegal state".into(),
            },
        )
        .encode()
        .unwrap(),
    ];

    for sample in &resp_samples {
        for cut in 0..sample.len() {
            assert!(matches!(
                Response::decode(&sample[..cut]),
                Err(CodecError::Truncated { .. })
            ));
        }
    }
}

fn is_malformed<T>(r: Result<T, CodecError>) -> bool {
    matches!(r, Err(CodecError::Malformed(_)))
}

#[test]
fn rejects_bad_magic_version_oversize_trailing_and_invalid_fields() {
    let valid_req = req(1, 10, Rk::Lock { timeout_ms: 500 }).encode().unwrap();
    let valid_resp = resp(1, Some(Op::Lock), Rb::Ack).encode().unwrap();

    let mut bad_magic = valid_req.clone();
    bad_magic[0] = b'X';
    assert_eq!(
        Request::decode(&bad_magic),
        Err(CodecError::BadMagic(*b"XVGC"))
    );

    for bad_ver in [0u16, 2, u16::MAX] {
        let mut buf = valid_req.clone();
        buf[4..6].copy_from_slice(&bad_ver.to_le_bytes());
        assert_eq!(
            Request::decode(&buf),
            Err(CodecError::UnsupportedVersion(bad_ver))
        );
    }

    assert!(is_malformed(Request::decode(&valid_resp)));
    assert!(is_malformed(Response::decode(&valid_req)));

    for bad_len in [(MAX_PAYLOAD_LEN + 1) as u32, u32::MAX] {
        let mut hdr = valid_req.clone();
        hdr[16..20].copy_from_slice(&bad_len.to_le_bytes());
        assert!(matches!(
            Request::decode(&hdr),
            Err(CodecError::FrameTooLarge { .. })
        ));
    }
    let huge_buf = vec![0u8; MAX_FRAME_LEN + 1];
    assert!(matches!(
        Request::decode(&huge_buf),
        Err(CodecError::FrameTooLarge { .. })
    ));
    assert!(matches!(
        Response::decode(&huge_buf),
        Err(CodecError::FrameTooLarge { .. })
    ));

    let mut trailing_req = valid_req.clone();
    trailing_req.push(0);
    assert_eq!(
        Request::decode(&trailing_req),
        Err(CodecError::TrailingBytes(1))
    );
    let mut trailing_resp = valid_resp.clone();
    trailing_resp.extend_from_slice(&[1, 2]);
    assert_eq!(
        Response::decode(&trailing_resp),
        Err(CodecError::TrailingBytes(2))
    );
    let mut inner_trailing = valid_req.clone();
    inner_trailing.push(0);
    inner_trailing[16..20].copy_from_slice(&9u32.to_le_bytes());
    assert_eq!(
        Request::decode(&inner_trailing),
        Err(CodecError::TrailingBytes(1))
    );

    for bad_op in [0u8, 7, 255] {
        let mut buf = valid_req.clone();
        buf[7] = bad_op;
        assert_eq!(
            Request::decode(&buf),
            Err(CodecError::UnsupportedOp(bad_op))
        );
    }
    let mut bad_resp_op = valid_resp.clone();
    bad_resp_op[7] = 7;
    assert_eq!(
        Response::decode(&bad_resp_op),
        Err(CodecError::UnsupportedOp(7))
    );

    let mut bad_status = valid_resp.clone();
    bad_status[FRAME_HEADER_LEN] = 7;
    assert!(is_malformed(Response::decode(&bad_status)));

    // LockTimeout is valid only for CheckpointOp::Lock (encode and decode).
    let lock_timeout_raw = resp(
        1,
        Some(Op::Lock),
        Rb::LockTimeout {
            detail: "late".into(),
        },
    )
    .encode()
    .unwrap();
    for bad_op in [
        None,
        Some(Op::GetState),
        Some(Op::GetRestoreThreadId),
        Some(Op::Checkpoint),
        Some(Op::Restore),
        Some(Op::Unlock),
    ] {
        assert!(is_malformed(
            resp(
                1,
                bad_op,
                Rb::LockTimeout {
                    detail: "late".into()
                }
            )
            .encode()
        ));
        let mut raw = lock_timeout_raw.clone();
        raw[7] = bad_op.map_or(0, |op| op as u8);
        assert!(is_malformed(Response::decode(&raw)));
    }

    // Ok, NotSupported, and CudaError all require a known op (encode and decode).
    for (sample, none_resp) in [
        (
            resp(1, Some(Op::Lock), Rb::Ack).encode().unwrap(),
            resp(1, None, Rb::Ack),
        ),
        (
            resp(1, Some(Op::GetState), Rb::State(St::Running))
                .encode()
                .unwrap(),
            resp(1, None, Rb::State(St::Running)),
        ),
        (
            resp(
                1,
                Some(Op::Checkpoint),
                Rb::NotSupported {
                    detail: "no api".into(),
                },
            )
            .encode()
            .unwrap(),
            resp(
                1,
                None,
                Rb::NotSupported {
                    detail: "no api".into(),
                },
            ),
        ),
        (
            resp(
                1,
                Some(Op::Restore),
                Rb::CudaError {
                    code: CUDA_ERROR_ILLEGAL_STATE,
                    detail: "bad state".into(),
                },
            )
            .encode()
            .unwrap(),
            resp(
                1,
                None,
                Rb::CudaError {
                    code: CUDA_ERROR_ILLEGAL_STATE,
                    detail: "bad state".into(),
                },
            ),
        ),
    ] {
        assert!(is_malformed(none_resp.encode()));
        let mut raw = sample;
        raw[7] = 0;
        assert!(is_malformed(Response::decode(&raw)));
    }

    let mut bad_state = resp(1, Some(Op::GetState), Rb::State(St::Running))
        .encode()
        .unwrap();
    bad_state[FRAME_HEADER_LEN + 1..FRAME_HEADER_LEN + 5].copy_from_slice(&99u32.to_le_bytes());
    assert!(is_malformed(Response::decode(&bad_state)));

    let mut zero_tid = resp(
        1,
        Some(Op::GetRestoreThreadId),
        Rb::RestoreThreadId(Some(1)),
    )
    .encode()
    .unwrap();
    zero_tid[FRAME_HEADER_LEN + 2..FRAME_HEADER_LEN + 6].copy_from_slice(&0u32.to_le_bytes());
    assert!(is_malformed(Response::decode(&zero_tid)));
    let mut bad_tag = zero_tid.clone();
    bad_tag[FRAME_HEADER_LEN + 1] = 2;
    assert!(is_malformed(Response::decode(&bad_tag)));

    let too_many_pairs = vec![([0u8; 16], [1u8; 16]); MAX_UUID_PAIRS + 1];
    assert!(is_malformed(
        req(
            1,
            10,
            Rk::Restore {
                uuid_pairs: too_many_pairs
            }
        )
        .encode()
    ));
    let mut crafted = FrameHeader {
        version: CHECKPOINT_CALLER_VERSION,
        msg_kind: MessageKind::Request,
        raw_op: Op::Restore as u8,
        seq: 1,
        payload_len: 8,
    }
    .encode()
    .to_vec();
    crafted.extend_from_slice(&10i32.to_le_bytes());
    crafted.extend_from_slice(&((MAX_UUID_PAIRS + 1) as u32).to_le_bytes());
    assert!(is_malformed(Request::decode(&crafted)));

    let base_get = req(1, 1, Rk::GetState).encode().unwrap();
    for bad_pid in [0, -1, i32::MIN] {
        assert!(is_malformed(req(1, bad_pid, Rk::GetState).encode()));
        let mut raw = base_get.clone();
        raw[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 4].copy_from_slice(&bad_pid.to_le_bytes());
        assert!(is_malformed(Request::decode(&raw)));
    }

    assert!(is_malformed(
        resp(
            1,
            None,
            Rb::MalformedRequest {
                detail: "a".repeat(MAX_DETAIL_LEN + 1)
            }
        )
        .encode()
    ));
    let mut bad_utf8 = resp(
        1,
        None,
        Rb::MalformedRequest {
            detail: "ab".into(),
        },
    )
    .encode()
    .unwrap();
    let len = bad_utf8.len();
    bad_utf8[len - 2..].copy_from_slice(&[0xFF, 0xFE]);
    assert!(is_malformed(Response::decode(&bad_utf8)));
}

struct DummyCallee {
    state: CuCheckpointState,
}

impl CudaCheckpointCallee for DummyCallee {
    fn get_state(&mut self, _pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
        Ok(self.state)
    }
    fn get_restore_tid(&mut self, _pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        Ok(Some(555))
    }
    fn lock(&mut self, _pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        self.state = St::Locked;
        Ok(())
    }
    fn checkpoint(&mut self, _pid: i32) -> Result<(), CudaCheckpointError> {
        Err(CudaCheckpointError::InvalidState)
    }
    fn restore(
        &mut self,
        _pid: i32,
        _uuid_pairs: &[([u8; 16], [u8; 16])],
    ) -> Result<(), CudaCheckpointError> {
        Ok(())
    }
    fn unlock(&mut self, _pid: i32) -> Result<(), CudaCheckpointError> {
        self.state = St::Running;
        Ok(())
    }
}

fn read_all_responses(bytes: &[u8]) -> Vec<Response> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let hdr_bytes: [u8; FRAME_HEADER_LEN] =
            bytes[pos..pos + FRAME_HEADER_LEN].try_into().unwrap();
        let hdr = FrameHeader::decode(&hdr_bytes).unwrap();
        let end = pos + FRAME_HEADER_LEN + hdr.payload_len as usize;
        out.push(Response::decode(&bytes[pos..end]).unwrap());
        pos = end;
    }
    out
}

#[test]
fn serve_keeps_connection_on_framed_errors_and_stops_on_broken_framing() {
    let mut callee = DummyCallee { state: St::Running };

    let mut empty = IoCursor::new(Vec::<u8>::new());
    let mut out = Vec::new();
    serve(&mut empty, &mut out, &mut callee).unwrap();
    assert!(out.is_empty());

    let mut bad_ver = req(10, 1, Rk::GetState).encode().unwrap();
    bad_ver[4..6].copy_from_slice(&2u16.to_le_bytes());
    let mut bad_op = req(11, 1, Rk::GetState).encode().unwrap();
    bad_op[7] = 99;
    let mut bad_pid = req(12, 1, Rk::GetState).encode().unwrap();
    bad_pid[FRAME_HEADER_LEN..FRAME_HEADER_LEN + 4].copy_from_slice(&0i32.to_le_bytes());
    let good_req = req(13, 1, Rk::GetState).encode().unwrap();

    let mut stream = Vec::new();
    for f in [&bad_ver, &bad_op, &bad_pid, &good_req] {
        stream.extend_from_slice(f);
    }

    let mut writer = Vec::new();
    serve(&mut IoCursor::new(stream), &mut writer, &mut callee).unwrap();
    let responses = read_all_responses(&writer);
    assert_eq!(responses.len(), 4);
    assert_eq!(
        (responses[0].seq, responses[0].status()),
        (10, ResponseStatus::UnsupportedVersion)
    );
    assert_eq!(
        (responses[1].seq, responses[1].status()),
        (11, ResponseStatus::UnsupportedOp)
    );
    assert_eq!(
        (responses[2].seq, responses[2].status()),
        (12, ResponseStatus::MalformedRequest)
    );
    assert_eq!(
        responses[3],
        resp(13, Some(Op::GetState), Rb::State(St::Running))
    );

    let mut broken = b"NOPE".repeat(5).to_vec();
    broken.extend_from_slice(&good_req);
    let mut writer = Vec::new();
    let err = serve(&mut IoCursor::new(broken), &mut writer, &mut callee).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    let responses = read_all_responses(&writer);
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].status(), ResponseStatus::MalformedRequest);
}

#[test]
fn serve_handles_mid_header_eof_mid_payload_eof_and_payload_io_error() {
    let mut callee = DummyCallee { state: St::Running };
    let valid = req(7, 42, Rk::Lock { timeout_ms: 100 }).encode().unwrap();

    let mut writer = Vec::new();
    let err = serve(
        &mut IoCursor::new(valid[..8].to_vec()),
        &mut writer,
        &mut callee,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    let responses = read_all_responses(&writer);
    assert_eq!(responses.len(), 1);
    assert_eq!((responses[0].seq, responses[0].op), (0, None));
    assert!(matches!(
        &responses[0].body,
        Rb::MalformedRequest { detail } if detail.contains("truncated request header")
    ));

    let mut writer = Vec::new();
    let err = serve(
        &mut IoCursor::new(valid[..FRAME_HEADER_LEN + 3].to_vec()),
        &mut writer,
        &mut callee,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    let responses = read_all_responses(&writer);
    assert_eq!(responses.len(), 1);
    assert_eq!((responses[0].seq, responses[0].op), (7, Some(Op::Lock)));
    assert!(matches!(
        &responses[0].body,
        Rb::MalformedRequest { detail } if detail.contains("truncated request payload")
    ));

    struct FailAfterHeader(Vec<u8>, usize);
    impl Read for FailAfterHeader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.1 < self.0.len() {
                let n = (self.0.len() - self.1).min(buf.len());
                buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
                self.1 += n;
                return Ok(n);
            }
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "peer reset"))
        }
    }
    let mut reader = FailAfterHeader(valid[..FRAME_HEADER_LEN].to_vec(), 0);
    let mut writer = Vec::new();
    let err = serve(&mut reader, &mut writer, &mut callee).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    let responses = read_all_responses(&writer);
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].seq, 7);
    assert!(matches!(
        &responses[0].body,
        Rb::MalformedRequest { detail }
            if !detail.contains("truncated") && detail.contains("peer reset")
    ));
}
