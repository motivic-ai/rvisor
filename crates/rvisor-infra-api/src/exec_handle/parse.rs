//! Request body and query parameter parsers for `/v1/sandboxes/<id>/exec/*`.

use rvisor_protocol::{
    DEFAULT_EXEC_TIMEOUT_MS, MAX_EXEC_BUFFER_BYTES, MAX_EXEC_ENTRIES, MAX_EXEC_OUTPUT_BYTES,
    MAX_EXEC_STDIN_BYTES, MAX_EXEC_TIMEOUT_MS, RuntimeExec, RuntimeExecStart,
};

use crate::http::HttpRequest;
use crate::json::parse_json;
use crate::routes::get_non_null;
use crate::spec::parse_argv_with;

const DEFAULT_KILL_SIGNAL: i32 = 15; // SIGTERM

pub(super) fn parse_exec_id(raw: &str) -> Result<u64, String> {
    if raw.is_empty() {
        return Err("exec_id must not be empty".into());
    }
    let id = raw
        .parse::<u64>()
        .map_err(|_| format!("invalid exec_id `{raw}`: expected a positive integer"))?;
    if id == 0 {
        return Err("invalid exec_id `0`: expected a positive integer".into());
    }
    Ok(id)
}

pub(super) fn parse_start_request(body: &[u8]) -> Result<RuntimeExecStart, String> {
    let text = std::str::from_utf8(body).map_err(|_| "exec start body is not UTF-8")?;
    let json = parse_json(text).map_err(|e| e.to_string())?;
    let obj = json
        .as_object()
        .ok_or("exec start body must be a JSON object")?;
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "command"
                | "env"
                | "workdir"
                | "timeout_ms"
                | "stdin"
                | "detached"
                | "stream"
                | "max_output_buffer_bytes"
        ) {
            return Err(format!("unknown exec start field `{key}`"));
        }
    }

    let argv = parse_argv_with(
        obj.get("command").ok_or("missing command")?,
        "command",
        MAX_EXEC_ENTRIES,
    )?;

    let mut env = Vec::new();
    if let Some(v) = get_non_null(obj, "env") {
        for (key, val) in v.as_object().ok_or("env must be an object")? {
            env.push((
                key.clone(),
                val.as_str()
                    .ok_or("expected string environment value")?
                    .to_owned(),
            ));
        }
    }

    let workdir = get_non_null(obj, "workdir")
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or("workdir must be a string")
        })
        .transpose()?;

    let timeout_ms = match get_non_null(obj, "timeout_ms") {
        None => DEFAULT_EXEC_TIMEOUT_MS,
        Some(v) => match v.as_u64() {
            Some(ms) if (1..=MAX_EXEC_TIMEOUT_MS).contains(&ms) => ms,
            _ => {
                return Err(format!(
                    "timeout_ms must be an integer between 1 and {MAX_EXEC_TIMEOUT_MS}"
                ));
            }
        },
    };

    let stdin = match get_non_null(obj, "stdin") {
        None => None,
        Some(v) => {
            let s = v.as_str().ok_or("stdin must be a string")?;
            if s.len() > MAX_EXEC_STDIN_BYTES {
                return Err(format!(
                    "stdin length {} exceeds maximum {MAX_EXEC_STDIN_BYTES} bytes",
                    s.len()
                ));
            }
            Some(s.as_bytes().to_vec())
        }
    };

    let detached = get_non_null(obj, "detached")
        .map(|v| v.as_bool().ok_or("detached must be a boolean"))
        .transpose()?
        .unwrap_or(false);

    let stream = get_non_null(obj, "stream")
        .map(|v| v.as_bool().ok_or("stream must be a boolean"))
        .transpose()?
        .unwrap_or(false);

    let max_output_buffer_bytes = match get_non_null(obj, "max_output_buffer_bytes") {
        None => 0,
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(n) if n <= MAX_EXEC_BUFFER_BYTES => n,
            _ => {
                return Err(format!(
                    "max_output_buffer_bytes must be an integer between 0 and {MAX_EXEC_BUFFER_BYTES}"
                ));
            }
        },
    };

    let start = RuntimeExecStart {
        exec: RuntimeExec {
            argv,
            env,
            workdir,
            timeout_ms,
        },
        detached,
        stream,
        max_output_buffer_bytes,
        stdin,
    };
    start.validate().map_err(|e| e.to_string())?;
    Ok(start)
}

pub(super) fn parse_kill_signal(body: &[u8]) -> Result<i32, String> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(DEFAULT_KILL_SIGNAL);
    }
    let text = std::str::from_utf8(body).map_err(|_| "exec kill body is not UTF-8")?;
    let json = parse_json(text).map_err(|e| e.to_string())?;
    let obj = json
        .as_object()
        .ok_or("exec kill body must be a JSON object")?;
    for key in obj.keys() {
        if key != "signal" {
            return Err(format!("unknown exec kill field `{key}`"));
        }
    }
    match get_non_null(obj, "signal") {
        None => Ok(DEFAULT_KILL_SIGNAL),
        Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
            Some(sig) if (1..=64).contains(&sig) => Ok(sig),
            _ => Err("signal must be an integer between 1 and 64".into()),
        },
    }
}

pub(super) fn parse_output_query(req: &HttpRequest) -> Result<(u64, u64, u32), String> {
    let stdout_offset = parse_u64_query(req, "stdout_offset")?;
    let stderr_offset = parse_u64_query(req, "stderr_offset")?;
    let max_bytes = match req.query_param("max_bytes") {
        None => 0,
        Some(raw) => {
            let n = raw
                .parse::<u32>()
                .map_err(|_| format!("invalid max_bytes `{raw}`: expected an unsigned integer"))?;
            if n as usize > MAX_EXEC_OUTPUT_BYTES {
                return Err(format!(
                    "max_bytes `{n}` exceeds maximum {MAX_EXEC_OUTPUT_BYTES}"
                ));
            }
            n
        }
    };
    Ok((stdout_offset, stderr_offset, max_bytes))
}

pub(super) fn parse_stream_query(req: &HttpRequest) -> Result<(u64, u64), String> {
    let stdout_offset = parse_u64_query(req, "stdout_offset")?;
    let stderr_offset = parse_u64_query(req, "stderr_offset")?;
    Ok((stdout_offset, stderr_offset))
}

fn parse_u64_query(req: &HttpRequest, key: &str) -> Result<u64, String> {
    match req.query_param(key) {
        None => Ok(0),
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid {key} `{raw}`: expected an unsigned integer")),
    }
}
