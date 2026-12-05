//! Live NDJSON (`application/x-ndjson`) streaming relay for `GET /v1/sandboxes/<id>/exec/<exec_id>/stream`.

use std::io::{self, ErrorKind, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rvisor_protocol::{
    RuntimeExecState, RuntimeExecStreamEvent, RuntimeExecStreamKind, WorkerExecHandleOp,
    WorkerExecHandleRequest, WorkerExecHandleResult,
};

use crate::console::{WorkerOperation, locate_worker};
use crate::http::{HttpRequest, HttpResponse};
use crate::json::{JsonObject, JsonValue};
use crate::routes::ApiState;
use crate::tenancy::AuthIdentity;
use crate::worker_rpc::{
    ExecStreamRead, WorkerStream, open_exec_stream_on_worker, read_exec_stream_event,
};

const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

use super::parse::parse_stream_query;
use super::{map_rpc_error, map_warden_error, parse_ids, unexpected_result_response};

/// Active exec stream handoff carrying the authenticated worker connection.
#[derive(Debug)]
pub(crate) struct ExecStreamRelay {
    worker: WorkerStream,
}

pub(super) fn handle_stream(
    id_str: &str,
    exec_id_str: &str,
    req: &HttpRequest,
    auth: AuthIdentity,
    state: &ApiState,
) -> HttpResponse {
    let (job_id, exec_id) = match parse_ids(id_str, exec_id_str) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let (stdout_offset, stderr_offset) = match parse_stream_query(req) {
        Ok(v) => v,
        Err(e) => return HttpResponse::error(true, 400, "Bad Request", "invalid_request", &e),
    };
    let target = match locate_worker(job_id, auth, state, true, WorkerOperation::ExecHandle) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let worker_req = WorkerExecHandleRequest {
        job_id,
        epoch: target.epoch,
        op: WorkerExecHandleOp::Subscribe {
            exec_id,
            stdout_offset,
            stderr_offset,
        },
        auth: [0; 32],
    };
    let (result, worker) = match open_exec_stream_on_worker(
        &target.listen_addr,
        worker_req,
        state.worker_rpc_timeout,
        state.peer_key.as_ref(),
        state.worker_mtls.as_deref(),
        &state.stop,
    ) {
        Ok(v) => v,
        Err(err) => return map_rpc_error(err),
    };
    match result {
        WorkerExecHandleResult::Subscribed => {
            HttpResponse::ndjson_stream(ExecStreamRelay { worker })
        }
        WorkerExecHandleResult::Error { code, message } => map_warden_error(code, &message),
        _ => unexpected_result_response(),
    }
}

/// Relay every [`RuntimeExecStreamEvent`] from the worker as an HTTP/1.1 chunked
/// NDJSON line until `Done`, worker EOF, client disconnect, or server shutdown.
pub(crate) fn relay_stream(mut relay: ExecStreamRelay, mut client: TcpStream, stop: &AtomicBool) {
    let _ = client.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let ev = match read_exec_stream_event(&mut relay.worker, stop) {
            Ok(ExecStreamRead::Event(ev)) => ev,
            Ok(ExecStreamRead::Timeout) => {
                if client_disconnected(&client) {
                    return;
                }
                continue;
            }
            Ok(ExecStreamRead::Eof) => break,
            Err(_) => return,
        };
        let is_done = matches!(ev, RuntimeExecStreamEvent::Done { .. });
        let mut line = format_stream_event_json(&ev);
        line.push('\n');
        if write_chunk(&mut client, line.as_bytes()).is_err() {
            return;
        }
        if is_done {
            break;
        }
    }
    let _ = write_all_retry(&mut client, b"0\r\n\r\n");
    let _ = client.flush();
}

fn client_disconnected(client: &TcpStream) -> bool {
    if client.set_nonblocking(true).is_err() {
        return false;
    }
    let mut probe = [0u8; 1];
    let disconnected = match client.peek(&mut probe) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
            ) =>
        {
            false
        }
        Err(_) => true,
    };
    let _ = client.set_nonblocking(false);
    disconnected
}

pub(super) fn format_stream_event_json(ev: &RuntimeExecStreamEvent) -> String {
    let mut obj = JsonObject::new();
    match ev {
        RuntimeExecStreamEvent::Chunk {
            exec_id,
            stream,
            offset,
            data,
        } => {
            obj.insert("type".into(), JsonValue::from("chunk"));
            obj.insert("exec_id".into(), JsonValue::from(exec_id.to_string()));
            obj.insert("stream".into(), JsonValue::from(stream_kind_str(*stream)));
            obj.insert("offset".into(), JsonValue::from(*offset));
            obj.insert(
                "data".into(),
                JsonValue::from(String::from_utf8_lossy(data).into_owned()),
            );
        }
        RuntimeExecStreamEvent::Truncated {
            exec_id,
            stream,
            dropped_until,
        } => {
            obj.insert("type".into(), JsonValue::from("truncated"));
            obj.insert("exec_id".into(), JsonValue::from(exec_id.to_string()));
            obj.insert("stream".into(), JsonValue::from(stream_kind_str(*stream)));
            obj.insert("dropped_until".into(), JsonValue::from(*dropped_until));
        }
        RuntimeExecStreamEvent::Done { exec_id, state } => {
            obj.insert("type".into(), JsonValue::from("done"));
            obj.insert("exec_id".into(), JsonValue::from(exec_id.to_string()));
            match state {
                RuntimeExecState::Running { .. } => {
                    obj.insert("state".into(), JsonValue::from("running"));
                }
                RuntimeExecState::Exited { exit_code, signal } => {
                    obj.insert("state".into(), JsonValue::from("exited"));
                    obj.insert("exit_code".into(), JsonValue::from(*exit_code));
                    if let Some(sig) = signal {
                        obj.insert("signal".into(), JsonValue::from(*sig));
                    }
                }
                RuntimeExecState::Failed { code, message } => {
                    obj.insert("state".into(), JsonValue::from("failed"));
                    obj.insert("error_code".into(), JsonValue::from(*code));
                    obj.insert("error_message".into(), JsonValue::from(message.clone()));
                }
            }
        }
    }
    JsonValue::Object(obj).to_json_string()
}

fn stream_kind_str(kind: RuntimeExecStreamKind) -> &'static str {
    match kind {
        RuntimeExecStreamKind::Stdout => "stdout",
        RuntimeExecStreamKind::Stderr => "stderr",
    }
}

fn write_chunk(writer: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    let header = format!("{:x}\r\n", data.len());
    write_all_retry(writer, header.as_bytes())?;
    write_all_retry(writer, data)?;
    write_all_retry(writer, b"\r\n")?;
    writer.flush()
}

fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "short write on exec stream",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
