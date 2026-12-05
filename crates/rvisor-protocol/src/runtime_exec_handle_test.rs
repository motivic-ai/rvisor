use crate::exec::{MAX_EXEC_OUTPUT_BYTES, RuntimeExec};
use crate::runtime_exec_handle::{
    MAX_EXEC_BUFFER_BYTES, MAX_EXEC_ERROR_LEN, MAX_EXEC_STDIN_BYTES, MAX_EXEC_STREAM_CHUNK_BYTES,
    RuntimeExecOutputSlice, RuntimeExecStart, RuntimeExecState, RuntimeExecStatus,
    RuntimeExecStreamEvent, RuntimeExecStreamKind,
};
use crate::worker::Cursor;
use crate::{RuntimeControlMessage, WireError};

fn sample_exec() -> RuntimeExec {
    RuntimeExec {
        argv: vec!["/bin/sh".into(), "-c".into(), "echo hi".into()],
        env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        workdir: Some("/work".into()),
        timeout_ms: 5_000,
    }
}

#[test]
fn exec_start_roundtrip_and_bounds() {
    let valid = RuntimeExecStart {
        exec: sample_exec(),
        detached: true,
        stream: true,
        max_output_buffer_bytes: MAX_EXEC_BUFFER_BYTES,
        stdin: Some(b"hello stdin\n".to_vec()),
    };
    let mut buf = Vec::new();
    valid.encode(&mut buf).unwrap();
    let mut cur = Cursor::new(&buf);
    assert_eq!(RuntimeExecStart::decode(&mut cur).unwrap(), valid);
    assert_eq!(cur.remaining(), 0);

    // Zero means warden default and `stdin: None` is valid.
    let default_buf = RuntimeExecStart {
        max_output_buffer_bytes: 0,
        stdin: None,
        ..valid.clone()
    };
    let mut buf = Vec::new();
    default_buf.encode(&mut buf).unwrap();
    assert_eq!(
        RuntimeExecStart::decode(&mut Cursor::new(&buf)).unwrap(),
        default_buf
    );

    // Oversized stdin is rejected on encode.
    let oversized_stdin = RuntimeExecStart {
        stdin: Some(vec![b'x'; MAX_EXEC_STDIN_BYTES + 1]),
        ..valid.clone()
    };
    assert_eq!(
        oversized_stdin.encode(&mut Vec::new()),
        Err(WireError::InvalidField("exec_start.stdin"))
    );

    // Exceeding MAX_EXEC_BUFFER_BYTES is rejected on encode and decode.
    let oversized = RuntimeExecStart {
        max_output_buffer_bytes: MAX_EXEC_BUFFER_BYTES + 1,
        ..valid
    };
    assert_eq!(
        oversized.encode(&mut Vec::new()),
        Err(WireError::InvalidField(
            "exec_start.max_output_buffer_bytes"
        ))
    );
    let len = buf.len();
    buf[len - 5..len - 1].copy_from_slice(&(MAX_EXEC_BUFFER_BYTES + 1).to_le_bytes());
    assert_eq!(
        RuntimeExecStart::decode(&mut Cursor::new(&buf)),
        Err(WireError::InvalidField(
            "exec_start.max_output_buffer_bytes"
        ))
    );
}

#[test]
fn exec_state_roundtrip_and_validation() {
    let cases = [
        RuntimeExecState::Running { pid: 42 },
        RuntimeExecState::Exited {
            exit_code: 0,
            signal: None,
        },
        RuntimeExecState::Exited {
            exit_code: 137,
            signal: Some(9),
        },
        RuntimeExecState::Exited {
            exit_code: -1,
            signal: Some(64),
        },
        RuntimeExecState::Failed {
            code: -2,
            message: "ENOENT".into(),
        },
    ];
    for state in cases {
        let mut buf = Vec::new();
        state.encode(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        assert_eq!(RuntimeExecState::decode(&mut cur).unwrap(), state);
        assert_eq!(cur.remaining(), 0);
    }

    // Invalid signals rejected on encode and decode.
    for bad_sig in [0, -1, 65, 255] {
        let state = RuntimeExecState::Exited {
            exit_code: 1,
            signal: Some(bad_sig),
        };
        assert_eq!(
            state.encode(&mut Vec::new()),
            Err(WireError::InvalidField("exec_state.signal"))
        );
    }
    let wire_bad_sig = [1u8, 0, 0, 0, 0, 65];
    assert_eq!(
        RuntimeExecState::decode(&mut Cursor::new(&wire_bad_sig)),
        Err(WireError::InvalidField("exec_state.signal"))
    );

    // Oversized error message rejected on encode and decode.
    let too_long = RuntimeExecState::Failed {
        code: -5,
        message: "x".repeat(MAX_EXEC_ERROR_LEN + 1),
    };
    assert_eq!(
        too_long.encode(&mut Vec::new()),
        Err(WireError::InvalidField("exec_state.message"))
    );
    let mut wire_long = vec![2u8, 0, 0, 0, 0];
    wire_long.extend_from_slice(&((MAX_EXEC_ERROR_LEN + 1) as u16).to_le_bytes());
    assert_eq!(
        RuntimeExecState::decode(&mut Cursor::new(&wire_long)),
        Err(WireError::InvalidField("exec_state.message"))
    );

    // Unknown state tag rejected.
    assert_eq!(
        RuntimeExecState::decode(&mut Cursor::new(&[9u8])),
        Err(WireError::InvalidDiscriminant {
            field: "exec_state",
            value: 9,
        })
    );
}

#[test]
fn exec_status_output_slice_and_stream_events_roundtrip() {
    let status = RuntimeExecStatus {
        exec_id: 77,
        state: RuntimeExecState::Running { pid: 123 },
        stdout_bytes: 1024,
        stderr_bytes: 512,
        stdout_dropped_bytes: 64,
        stderr_dropped_bytes: 0,
    };
    let mut buf = Vec::new();
    status.encode(&mut buf).unwrap();
    assert_eq!(
        RuntimeExecStatus::decode(&mut Cursor::new(&buf)).unwrap(),
        status
    );

    let slice = RuntimeExecOutputSlice {
        exec_id: 77,
        stdout: b"hello".to_vec(),
        stdout_offset: 10,
        stdout_next_offset: 15,
        stderr: b"warn".to_vec(),
        stderr_offset: 0,
        stderr_next_offset: 4,
        done: true,
    };
    buf.clear();
    slice.encode(&mut buf).unwrap();
    assert_eq!(
        RuntimeExecOutputSlice::decode(&mut Cursor::new(&buf)).unwrap(),
        slice
    );

    // Oversized stdout/stderr in output slice rejected on encode and decode.
    let bad_slice = RuntimeExecOutputSlice {
        stdout: vec![0u8; MAX_EXEC_OUTPUT_BYTES + 1],
        ..slice
    };
    assert_eq!(
        bad_slice.encode(&mut Vec::new()),
        Err(WireError::InvalidField("exec_output_slice.stdout"))
    );

    for event in [
        RuntimeExecStreamEvent::Chunk {
            exec_id: 77,
            stream: RuntimeExecStreamKind::Stdout,
            offset: 100,
            data: b"chunk".to_vec(),
        },
        RuntimeExecStreamEvent::Truncated {
            exec_id: 77,
            stream: RuntimeExecStreamKind::Stderr,
            dropped_until: 2048,
        },
        RuntimeExecStreamEvent::Done {
            exec_id: 77,
            state: RuntimeExecState::Exited {
                exit_code: 0,
                signal: None,
            },
        },
    ] {
        buf.clear();
        event.encode(&mut buf).unwrap();
        let mut cur = Cursor::new(&buf);
        assert_eq!(RuntimeExecStreamEvent::decode(&mut cur).unwrap(), event);
        assert_eq!(cur.remaining(), 0);
    }

    // Oversized stream chunk rejected on encode and decode.
    let bad_chunk = RuntimeExecStreamEvent::Chunk {
        exec_id: 1,
        stream: RuntimeExecStreamKind::Stdout,
        offset: 0,
        data: vec![0u8; MAX_EXEC_STREAM_CHUNK_BYTES + 1],
    };
    assert_eq!(
        bad_chunk.encode(&mut Vec::new()),
        Err(WireError::InvalidField("exec_stream_event.data"))
    );
    let mut wire_bad_chunk = vec![0u8];
    wire_bad_chunk.extend_from_slice(&1u64.to_le_bytes());
    wire_bad_chunk.push(0);
    wire_bad_chunk.extend_from_slice(&0u64.to_le_bytes());
    wire_bad_chunk.extend_from_slice(&((MAX_EXEC_STREAM_CHUNK_BYTES + 1) as u32).to_le_bytes());
    assert_eq!(
        RuntimeExecStreamEvent::decode(&mut Cursor::new(&wire_bad_chunk)),
        Err(WireError::InvalidField("exec_stream_event.data"))
    );
}

#[test]
fn exec_control_message_bounds() {
    let bad_output = RuntimeControlMessage::ExecOutput {
        exec_id: 1,
        stdout_offset: 0,
        stderr_offset: 0,
        max_bytes: (MAX_EXEC_OUTPUT_BYTES + 1) as u32,
    };
    assert_eq!(
        bad_output.encode_frame(1),
        Err(WireError::InvalidField("exec_output.max_bytes"))
    );

    for bad_sig in [0, -9, 65] {
        let bad_kill = RuntimeControlMessage::ExecKill {
            exec_id: 1,
            signo: bad_sig,
        };
        assert_eq!(
            bad_kill.encode_frame(2),
            Err(WireError::InvalidField("exec_kill.signo"))
        );
    }
}
