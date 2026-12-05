use rvisor_protocol::{
    RuntimeExecOutputSlice, RuntimeExecState, RuntimeExecStatus, RuntimeExecStreamEvent,
    RuntimeExecStreamKind,
};

use crate::json::parse_json;

use super::parse::{parse_exec_id, parse_kill_signal, parse_start_request};
use super::stream::format_stream_event_json;
use super::{format_output, format_status, map_warden_error};

#[test]
fn parse_exec_id_accepts_positive_u64_and_rejects_invalid() {
    assert_eq!(parse_exec_id("1"), Ok(1));
    assert_eq!(parse_exec_id("99999"), Ok(99_999));
    assert!(parse_exec_id("0").is_err());
    assert!(parse_exec_id("").is_err());
    assert!(parse_exec_id("-5").is_err());
    assert!(parse_exec_id("abc").is_err());
}

#[test]
fn parse_start_request_validates_fields() {
    let body = br#"{"command":["/bin/echo","hi"],"env":{"A":"1"},"workdir":"/tmp","timeout_ms":5000,"stdin":"hello\n","detached":true,"stream":true,"max_output_buffer_bytes":65536}"#;
    let parsed = parse_start_request(body).expect("valid start request");
    assert_eq!(parsed.exec.argv, vec!["/bin/echo", "hi"]);
    assert_eq!(parsed.exec.env, vec![("A".into(), "1".into())]);
    assert_eq!(parsed.exec.workdir.as_deref(), Some("/tmp"));
    assert_eq!(parsed.exec.timeout_ms, 5000);
    assert_eq!(parsed.stdin.as_deref(), Some(&b"hello\n"[..]));
    assert!(parsed.detached);
    assert!(parsed.stream);
    assert_eq!(parsed.max_output_buffer_bytes, 65_536);

    let no_stdin = parse_start_request(br#"{"command":["/bin/true"]}"#).expect("no stdin");
    assert_eq!(no_stdin.stdin, None);

    assert!(parse_start_request(br#"{"command":["/bin/true"],"stdin":123}"#).is_err());
    assert!(parse_start_request(br#"{"command":[],"detached":true}"#).is_err());
    assert!(parse_start_request(br#"{"command":["/bin/true"],"bogus":1}"#).is_err());
}

#[test]
fn parse_kill_signal_defaults_to_sigterm_and_bounds_range() {
    assert_eq!(parse_kill_signal(b""), Ok(15));
    assert_eq!(parse_kill_signal(b"{}"), Ok(15));
    assert_eq!(parse_kill_signal(br#"{"signal":9}"#), Ok(9));
    assert!(parse_kill_signal(br#"{"signal":0}"#).is_err());
    assert!(parse_kill_signal(br#"{"signal":65}"#).is_err());
    assert!(parse_kill_signal(br#"{"signal":-1}"#).is_err());
}

#[test]
fn format_status_output_and_stream_events_match_schema() {
    let status = RuntimeExecStatus {
        exec_id: 7,
        state: RuntimeExecState::Exited {
            exit_code: 143,
            signal: Some(15),
        },
        stdout_bytes: 100,
        stderr_bytes: 20,
        stdout_dropped_bytes: 4,
        stderr_dropped_bytes: 0,
    };
    let s_json = format_status(&status);
    let obj = s_json.as_object().unwrap();
    assert_eq!(obj.get("exec_id").and_then(|v| v.as_str()), Some("7"));
    assert_eq!(obj.get("state").and_then(|v| v.as_str()), Some("exited"));
    assert_eq!(obj.get("exit_code").and_then(|v| v.as_i64()), Some(143));
    assert_eq!(obj.get("signal").and_then(|v| v.as_i64()), Some(15));
    assert_eq!(obj.get("stdout_bytes").and_then(|v| v.as_u64()), Some(100));
    assert_eq!(
        obj.get("stdout_dropped_bytes").and_then(|v| v.as_u64()),
        Some(4)
    );

    let slice = RuntimeExecOutputSlice {
        exec_id: 7,
        stdout: b"out".to_vec(),
        stdout_offset: 0,
        stdout_next_offset: 3,
        stderr: b"err".to_vec(),
        stderr_offset: 2,
        stderr_next_offset: 5,
        done: true,
    };
    let o_json = format_output(&slice);
    let o_obj = o_json.as_object().unwrap();
    assert_eq!(o_obj.get("exec_id").and_then(|v| v.as_str()), Some("7"));
    assert_eq!(o_obj.get("stdout").and_then(|v| v.as_str()), Some("out"));
    assert_eq!(
        o_obj.get("stdout_next_offset").and_then(|v| v.as_u64()),
        Some(3)
    );
    assert_eq!(o_obj.get("done").and_then(|v| v.as_bool()), Some(true));

    let chunk_line = format_stream_event_json(&RuntimeExecStreamEvent::Chunk {
        exec_id: 7,
        stream: RuntimeExecStreamKind::Stdout,
        offset: 0,
        data: b"hi\n".to_vec(),
    });
    let chunk_val = parse_json(&chunk_line).unwrap();
    let c_obj = chunk_val.as_object().unwrap();
    assert_eq!(c_obj.get("type").and_then(|v| v.as_str()), Some("chunk"));
    assert_eq!(c_obj.get("exec_id").and_then(|v| v.as_str()), Some("7"));
    assert_eq!(c_obj.get("stream").and_then(|v| v.as_str()), Some("stdout"));
    assert_eq!(c_obj.get("offset").and_then(|v| v.as_u64()), Some(0));
    assert_eq!(c_obj.get("data").and_then(|v| v.as_str()), Some("hi\n"));

    let trunc_line = format_stream_event_json(&RuntimeExecStreamEvent::Truncated {
        exec_id: 7,
        stream: RuntimeExecStreamKind::Stderr,
        dropped_until: 512,
    });
    let trunc_val = parse_json(&trunc_line).unwrap();
    let t_obj = trunc_val.as_object().unwrap();
    assert_eq!(
        t_obj.get("type").and_then(|v| v.as_str()),
        Some("truncated")
    );
    assert_eq!(t_obj.get("stream").and_then(|v| v.as_str()), Some("stderr"));
    assert_eq!(
        t_obj.get("dropped_until").and_then(|v| v.as_u64()),
        Some(512)
    );

    let done_line = format_stream_event_json(&RuntimeExecStreamEvent::Done {
        exec_id: 7,
        state: RuntimeExecState::Failed {
            code: -2,
            message: "exec not found".into(),
        },
    });
    let done_val = parse_json(&done_line).unwrap();
    let d_obj = done_val.as_object().unwrap();
    assert_eq!(d_obj.get("type").and_then(|v| v.as_str()), Some("done"));
    assert_eq!(d_obj.get("state").and_then(|v| v.as_str()), Some("failed"));
    assert_eq!(d_obj.get("error_code").and_then(|v| v.as_i64()), Some(-2));
    assert_eq!(
        d_obj.get("error_message").and_then(|v| v.as_str()),
        Some("exec not found")
    );

    assert_eq!(map_warden_error(-2, "unknown exec").status, 404);
    assert_eq!(map_warden_error(-22, "bad signal").status, 400);
}
