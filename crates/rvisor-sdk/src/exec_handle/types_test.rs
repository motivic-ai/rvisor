use super::*;

#[test]
fn exec_start_request_validates_command_buffer_and_timeout() {
    assert!(
        ExecStartRequest::new(Vec::<String>::new())
            .validate()
            .is_err()
    );
    assert!(ExecStartRequest::new([""]).validate().is_err());
    assert!(ExecStartRequest::new(["echo", "a\0b"]).validate().is_err());

    let ok = ExecStartRequest::new(["echo", "hi"])
        .with_env("FOO", "bar")
        .with_workdir("/tmp")
        .with_timeout_ms(5_000)
        .with_detached(true)
        .with_stream(true)
        .with_max_output_buffer_bytes(MAX_EXEC_BUFFER_BYTES);
    assert!(ok.validate().is_ok());

    let too_big = ok
        .clone()
        .with_max_output_buffer_bytes(MAX_EXEC_BUFFER_BYTES + 1);
    assert!(too_big.validate().is_err());

    let bad_timeout = ok.with_timeout_ms(0);
    assert!(bad_timeout.validate().is_err());
}

#[test]
fn exec_signal_validation_enforces_posix_range() {
    assert_eq!(validate_exec_signal(1).unwrap(), 1);
    assert_eq!(validate_exec_signal(9).unwrap(), 9);
    assert_eq!(validate_exec_signal(15).unwrap(), 15);
    assert_eq!(validate_exec_signal(64).unwrap(), 64);
    assert!(validate_exec_signal(0).is_err());
    assert!(validate_exec_signal(-1).is_err());
    assert!(validate_exec_signal(65).is_err());
}

#[test]
fn exec_handle_responses_and_stream_events_round_trip() {
    let started = ExecStartedResponse {
        exec_id: "exec-1".into(),
        pid: Some(42),
        state: ExecStateKind::Running,
    };
    assert_eq!(
        ExecStartedResponse::from_json_str(&started.to_json_string()).unwrap(),
        started
    );

    let status = ExecStatusResponse {
        exec_id: "exec-1".into(),
        state: ExecStateKind::Exited,
        pid: Some(42),
        exit_code: Some(0),
        signal: None,
        error_code: None,
        error_message: None,
        stdout_bytes: 12,
        stderr_bytes: 0,
        stdout_dropped_bytes: 0,
        stderr_dropped_bytes: 0,
    };
    assert!(status.is_done());
    assert_eq!(
        ExecStatusResponse::from_json_str(&status.to_json_string()).unwrap(),
        status
    );

    let output = ExecOutputResponse {
        exec_id: "exec-1".into(),
        stdout: "hello\n".into(),
        stdout_offset: 0,
        stdout_next_offset: 6,
        stderr: String::new(),
        stderr_offset: 0,
        stderr_next_offset: 0,
        done: true,
    };
    assert_eq!(
        ExecOutputResponse::from_json_str(&output.to_json_string()).unwrap(),
        output
    );

    let kill = ExecKillResponse {
        exec_id: "exec-1".into(),
        signaled: true,
        signal: 15,
    };
    assert_eq!(
        ExecKillResponse::from_json_str(&kill.to_json_string()).unwrap(),
        kill
    );

    for ev in [
        ExecStreamEvent::Chunk {
            exec_id: "exec-1".into(),
            stream: ExecStreamKind::Stdout,
            offset: 0,
            data: "line1\n".into(),
        },
        ExecStreamEvent::Truncated {
            exec_id: "exec-1".into(),
            stream: ExecStreamKind::Stderr,
            dropped_until: 4096,
        },
        ExecStreamEvent::Done {
            exec_id: "exec-1".into(),
            state: ExecStateKind::Failed,
            exit_code: None,
            signal: None,
            error_code: Some(2),
            error_message: Some("enoent".into()),
        },
    ] {
        assert_eq!(
            ExecStreamEvent::from_json_str(&ev.to_json_string()).unwrap(),
            ev
        );
    }
}
