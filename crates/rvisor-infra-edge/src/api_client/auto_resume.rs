use rvisor_protocol::JobId;

use super::codec::json;
use super::directory::ApiIngressDirectory;
use super::http::HttpResponse;
use super::parsers::{api_error, optional_directory_stamp, parse_error_envelope};
use super::types::ApiClientError;

/// Build the non-blocking internal control-plane path for transparently waking a paused sandbox
/// behind an `auto_resume` job tunnel.
pub fn sandbox_resume_path(job_id: JobId) -> String {
    format!("/internal/v1/sandboxes/{job_id}/resume?wait=false")
}

/// Build the canonical JSON request body for `POST /internal/v1/sandboxes/<job_id>/resume?wait=false`.
pub(crate) fn build_sandbox_resume_body() -> String {
    let mut obj = json::Map::new();
    obj.insert("wait".to_owned(), json::Value::Bool(false));
    json::to_string(&json::Value::Object(obj))
}

/// Parse the HTTP response from `POST /internal/v1/sandboxes/<job_id>/resume?wait=false`.
///
/// - `200 | 201 | 202`: observes any optional `(directory_epoch, directory_version)` stamp in the
///   JSON body and returns `Ok(())`.
/// - `409 Conflict`: observes any directory stamp in the error envelope; treats
///   `code == "already_live"` or `code == "conflict"` with a message indicating the sandbox is
///   already live/running as an idempotent `Ok(())` so concurrent resume races do not fail held
///   requests. All other `409` responses (e.g., `not_resumable`, `resume_conflict`) return `Err`
///   so held requests fail fast with `503`.
/// - Any other status: parses the error envelope, observes any directory stamp, and returns `Err`.
pub(crate) fn parse_sandbox_resume_response(
    resp: &HttpResponse,
    directory: &ApiIngressDirectory,
) -> Result<(), ApiClientError> {
    if matches!(resp.status, 200..=202) {
        if !resp.body.is_empty()
            && let Ok(val) = json::parse_bytes(&resp.body)
            && let Some(obj) = val.as_object()
            && let Ok(stamp) = optional_directory_stamp(obj)
        {
            directory.observe_stamp(stamp);
        }
        return Ok(());
    }

    let (code, stamp) = parse_error_envelope(&resp.body)?;
    directory.observe_stamp(stamp);
    if resp.status == 409
        && (code == "already_live"
            || (code == "conflict" && message_indicates_already_live(&resp.body)))
    {
        return Ok(());
    }
    Err(api_error(resp.status, code, stamp))
}

fn message_indicates_already_live(body: &[u8]) -> bool {
    let Ok(val) = json::parse_bytes(body) else {
        return false;
    };
    let Some(msg) = val
        .as_object()
        .and_then(|obj| obj.get("message"))
        .and_then(json::Value::as_str)
    else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    lower.contains("already live") || lower.contains("already running")
}
