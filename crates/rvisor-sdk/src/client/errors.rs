use crate::error::{Error, Result};
use crate::http::HttpResponse;
use crate::json::{JsonValue, parse_json};

fn is_sandbox_not_running_code(code: &str) -> bool {
    matches!(
        code,
        "sandbox_exited"
            | "sandbox_stopped"
            | "sandbox_paused"
            | "sandbox_not_ready"
            | "job_not_placed"
            | "worker_job_not_found"
            | "stale_placement"
            | "not_running"
    )
}

fn parse_ascii_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

pub(crate) fn ensure_success(path: &str, resp: &HttpResponse, ok_statuses: &[u16]) -> Result<()> {
    ensure_success_with(path, resp, ok_statuses, false)
}

pub(crate) fn ensure_exec_success(
    path: &str,
    resp: &HttpResponse,
    ok_statuses: &[u16],
) -> Result<()> {
    ensure_success_with(path, resp, ok_statuses, true)
}

fn ensure_success_with(
    path: &str,
    resp: &HttpResponse,
    ok_statuses: &[u16],
    is_exec: bool,
) -> Result<()> {
    if ok_statuses.contains(&resp.status) {
        return Ok(());
    }

    let raw_body = String::from_utf8_lossy(&resp.body).trim().to_owned();
    let (error_code, message, timeout_ms) =
        extract_error_fields(&raw_body, resp.header("content-type"));

    // Match by structured `error.code` first, then fall back to HTTP status.
    if let Some(code) = error_code.as_deref() {
        match code {
            "exec_timeout" => {
                return Err(Error::ExecTimeout {
                    status: resp.status,
                    code: error_code,
                    message,
                    timeout_ms,
                    body: raw_body,
                });
            }
            c if is_sandbox_not_running_code(c) => {
                return Err(Error::SandboxNotRunning {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            "exec_limit" => {
                return Err(Error::ExecLimit {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            "payload_too_large" if is_exec => {
                return Err(Error::ExecLimit {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            // The API reuses `exec_failed` on HTTP 500 for unexpected errnos; only 422 means
            // the guest could not start the command.
            "exec_failed" if resp.status == 422 => {
                return Err(Error::ExecFailed {
                    status: resp.status,
                    code: error_code,
                    message,
                    body: raw_body,
                });
            }
            "exec_busy" => {
                let retry_after_s = resp
                    .header("retry-after")
                    .and_then(|v| parse_ascii_u64(v.trim()));
                return Err(Error::ExecBusy {
                    status: resp.status,
                    code: error_code,
                    message,
                    retry_after_s,
                    body: raw_body,
                });
            }
            _ => {}
        }
    }

    match resp.status {
        404 => Err(Error::NotFound {
            path: path.to_owned(),
            message,
        }),
        409 if error_code.as_deref() == Some("revision_conflict") => {
            let next_revision = extract_conflict_next_revision(&raw_body, &message);
            Err(Error::RevisionConflict {
                path: path.to_owned(),
                message,
                next_revision,
            })
        }
        409 if error_code.as_deref() == Some("tunnel_conflict") => {
            let current = extract_tunnel_conflict_current(&raw_body)?;
            Err(Error::TunnelConflict {
                path: path.to_owned(),
                message,
                current,
            })
        }
        409 if error_code.as_deref() == Some("tunnel_generation_conflict") => {
            let current = extract_tunnel_generation_conflict_current(&raw_body)?;
            Err(Error::TunnelGenerationConflict {
                path: path.to_owned(),
                message,
                current,
            })
        }
        409 if error_code.as_deref() == Some("tunnel_not_token_auth") => {
            Err(Error::TunnelNotTokenAuth {
                path: path.to_owned(),
                message,
            })
        }
        409 if error_code.as_deref() == Some("too_many_tunnels") => Err(Error::TunnelLimit {
            path: path.to_owned(),
            status: 409,
            error: "too_many_tunnels".into(),
            message,
        }),
        413 if is_exec => Err(Error::ExecLimit {
            status: 413,
            code: error_code,
            message,
            body: raw_body,
        }),
        501 => Err(Error::NotImplemented {
            path: path.to_owned(),
            message,
        }),
        status => Err(Error::HttpStatus {
            status,
            error: error_code,
            message,
            body: raw_body,
        }),
    }
}

fn extract_tunnel_conflict_current(body: &str) -> Result<crate::tunnels::TunnelCurrent> {
    if !body.starts_with('{') {
        return Err(Error::Protocol(
            "HTTP 409 tunnel_conflict response missing JSON body with `current`".into(),
        ));
    }
    let val = parse_json(body)?;
    let obj = val.as_object().ok_or_else(|| {
        Error::Protocol("HTTP 409 tunnel_conflict response must be a JSON object".into())
    })?;
    let raw_current = obj.get("current").ok_or_else(|| {
        Error::Protocol("HTTP 409 tunnel_conflict response missing `current` object".into())
    })?;
    crate::tunnels::TunnelCurrent::from_json_value(raw_current)
}

fn extract_tunnel_generation_conflict_current(
    body: &str,
) -> Result<crate::tunnels::TunnelGenerationCurrent> {
    if !body.starts_with('{') {
        return Err(Error::Protocol(
            "HTTP 409 tunnel_generation_conflict response missing JSON body with `current`".into(),
        ));
    }
    let val = parse_json(body)?;
    let obj = val.as_object().ok_or_else(|| {
        Error::Protocol("HTTP 409 tunnel_generation_conflict response must be a JSON object".into())
    })?;
    let raw_current = obj.get("current").ok_or_else(|| {
        Error::Protocol(
            "HTTP 409 tunnel_generation_conflict response missing `current` object".into(),
        )
    })?;
    crate::tunnels::TunnelGenerationCurrent::from_json_value(raw_current)
}

fn extract_conflict_next_revision(body: &str, message: &str) -> Option<u64> {
    if body.starts_with('{')
        && let Ok(val) = parse_json(body)
        && let Some(obj) = val.as_object()
    {
        for key in ["next_revision", "actual_revision", "revision"] {
            if let Some(n) = obj.get(key).and_then(JsonValue::as_u64)
                && n >= 1
            {
                return Some(n);
            }
        }
    }
    for marker in ["current revision is ", "next revision is "] {
        if let Some(idx) = message.find(marker) {
            let rest = &message[idx + marker.len()..];
            let end = rest.bytes().take_while(u8::is_ascii_digit).count();
            let at_boundary = rest[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_');
            if end > 0
                && end <= 20
                && at_boundary
                && let Ok(n) = rest[..end].parse::<u64>()
                && n >= 1
            {
                return Some(n);
            }
        }
    }
    None
}

fn extract_error_fields(
    body: &str,
    _content_type: Option<&str>,
) -> (Option<String>, String, Option<u64>) {
    if body.starts_with('{')
        && let Ok(val) = parse_json(body)
        && let Some(obj) = val.as_object()
    {
        let code = obj
            .get("error")
            .or_else(|| obj.get("code"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let msg = obj
            .get("message")
            .or_else(|| obj.get("detail"))
            .or_else(|| obj.get("error"))
            .and_then(JsonValue::as_str)
            .unwrap_or(body)
            .to_owned();
        let timeout_ms = obj.get("timeout_ms").and_then(JsonValue::as_u64);
        return (code, msg, timeout_ms);
    }
    (None, body.to_owned(), None)
}
