#![forbid(unsafe_code)]
use rvisor_protocol::{
    DEFAULT_FRAME_VERSION, EXEC_PROTOCOL_VERSION, JobId, LeaderTerm, LeaseTerm,
    MAX_EXEC_OUTPUT_BYTES, PlacementEpoch, WardenControlMessage, WardenExec, WardenExecResult,
    WorkerExecRequest, WorkerMessage,
};

fn command() -> WardenExec {
    WardenExec {
        argv: vec!["/bin/printf".into(), "%s".into(), "two words".into()],
        env: vec![("VALUE".into(), "a=b".into())],
        workdir: Some("/tmp".into()),
        timeout_ms: Some(1250),
    }
}

#[test]
fn exec_round_trips_and_signs_placement_and_arguments() {
    let mut req = WorkerExecRequest {
        leader_term: LeaderTerm(5),
        lease_term: LeaseTerm(9),
        job_id: JobId::new(2, 3),
        epoch: PlacementEpoch(7),
        exec: command(),
        auth: [0; 32],
    };
    let msg = WorkerMessage::ExecRequest(req.clone());
    let bytes = msg
        .encode_frame_with_version(EXEC_PROTOCOL_VERSION, 73)
        .unwrap();
    assert_eq!(WorkerMessage::decode_frame(&bytes).unwrap().1, msg);
    assert!(
        msg.encode_frame_with_version(DEFAULT_FRAME_VERSION, 73)
            .is_err()
    );
    let mac = msg.peer_auth_input().unwrap();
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
