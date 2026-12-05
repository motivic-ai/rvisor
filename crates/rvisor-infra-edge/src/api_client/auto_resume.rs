use std::net::SocketAddr;

use rvisor_protocol::{JobId, ProjectId};

use super::codec::json;
use super::directory::ApiIngressDirectory;
use super::http::HttpResponse;
use super::parsers::{
    api_error, optional_directory_stamp, optional_str, optional_u64, parse_error_envelope,
    parse_job_id,
};
use super::types::ApiClientError;

/// Endpoint representation carried by an inline or pushed ready-member activation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadyMemberEndpoint {
    /// Direct backend socket address (e.g. `127.0.0.1:8080` or `[fd00:...]:8080`).
    Addr(SocketAddr),
    /// Guest listening port whose IPv6 address is derived from `(data_prefix_48, job_id)`.
    Port(u16),
}

/// Immediate ready-member activation payload carried either inline on a
/// `POST /internal/v1/sandboxes/<job_id>/resume` response or pushed to
/// `POST /internal/v1/ingress/activate`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadyMemberActivation {
    pub service_id: String,
    pub job_id: JobId,
    pub endpoint: ReadyMemberEndpoint,
    pub tenant_id: Option<ProjectId>,
    pub directory_epoch: Option<u64>,
    pub directory_version: Option<u64>,
}

/// Build the non-blocking internal control-plane path for transparently waking a paused sandbox
/// behind an `auto_resume` job tunnel.
pub fn sandbox_resume_path(job_id: JobId) -> String {
    format!("/internal/v1/sandboxes/{job_id}/resume?wait=false")
}

/// Build the canonical JSON request body for `POST /internal/v1/sandboxes/<job_id>/resume?wait=false`.
///
/// Always includes `"wait": false`. When `service_id` is `Some` and non-empty, also includes
/// `"service_id"` so `rvisor-infra-api` can authorize a scoped router token (`rvrt_*`) against
/// `(tenant_id, service_id)`.
pub(crate) fn build_sandbox_resume_body(service_id: Option<&str>) -> String {
    let mut obj = json::Map::new();
    obj.insert("wait".to_owned(), json::Value::Bool(false));
    if let Some(svc) = service_id.map(str::trim).filter(|s| !s.is_empty()) {
        obj.insert("service_id".to_owned(), json::Value::String(svc.to_owned()));
    }
    json::to_string(&json::Value::Object(obj))
}

/// Parse the HTTP response from `POST /internal/v1/sandboxes/<job_id>/resume?wait=false`.
///
/// - `200 | 201 | 202`: observes any optional `(directory_epoch, directory_version)` stamp in the
///   JSON body, extracts any optional inline [`ReadyMemberActivation`], and returns `Ok(activation)`.
/// - `409 Conflict`: observes any directory stamp in the error envelope; treats
///   `code == "already_live"` or `code == "conflict"` with a message indicating the sandbox is
///   already live/running as an idempotent `Ok(activation)` (also extracting any inline ready
///   member) so concurrent resume races do not fail held requests. All other `409` responses
///   (e.g., `not_resumable`, `resume_conflict`) return `Err` so held requests fail fast with `503`.
/// - Any other status: parses the error envelope, observes any directory stamp, and returns `Err`.
pub(crate) fn parse_sandbox_resume_response(
    resp: &HttpResponse,
    directory: &ApiIngressDirectory,
    fallback_service_id: Option<&str>,
    fallback_job_id: Option<JobId>,
) -> Result<Option<ReadyMemberActivation>, ApiClientError> {
    if matches!(resp.status, 200..=202) {
        if !resp.body.is_empty()
            && let Ok(val) = json::parse_bytes(&resp.body)
            && let Some(obj) = val.as_object()
        {
            let stamp = optional_directory_stamp(obj).ok().flatten();
            directory.observe_stamp(stamp);
            let activation =
                parse_inline_ready_member(obj, stamp, fallback_service_id, fallback_job_id);
            return Ok(activation);
        }
        return Ok(None);
    }

    let (code, stamp) = parse_error_envelope(&resp.body)?;
    directory.observe_stamp(stamp);
    if resp.status == 409
        && (code == "already_live"
            || (code == "conflict" && message_indicates_already_live(&resp.body)))
    {
        let activation = json::parse_bytes(&resp.body).ok().and_then(|val| {
            val.as_object().and_then(|obj| {
                parse_inline_ready_member(obj, stamp, fallback_service_id, fallback_job_id)
            })
        });
        return Ok(activation);
    }
    Err(api_error(resp.status, code, stamp))
}

/// Parse an endpoint (`"endpoint": "<SocketAddr>"` OR `"port": <u16>`) from a JSON object.
pub(super) fn parse_ready_member_endpoint(
    obj: &json::Map<String, json::Value>,
) -> Result<ReadyMemberEndpoint, ApiClientError> {
    let endpoint_opt = optional_str(obj, "endpoint")?;
    let port_opt = optional_u64(obj, "port")?;
    match (endpoint_opt, port_opt) {
        (Some(ep_str), None) => {
            let addr = ep_str.parse::<SocketAddr>().map_err(|e| {
                ApiClientError::InvalidResponse(format!(
                    "invalid ready member endpoint `{ep_str}`: {e}"
                ))
            })?;
            if addr.port() == 0 {
                return Err(ApiClientError::InvalidResponse(
                    "ready member endpoint port must be non-zero".into(),
                ));
            }
            Ok(ReadyMemberEndpoint::Addr(addr))
        }
        (None, Some(port_u64)) => {
            let port = u16::try_from(port_u64)
                .ok()
                .filter(|&p| p != 0)
                .ok_or_else(|| {
                    ApiClientError::InvalidResponse(format!(
                        "ready member port out of range (expected 1..=65535): {port_u64}"
                    ))
                })?;
            Ok(ReadyMemberEndpoint::Port(port))
        }
        (Some(_), Some(_)) => Err(ApiClientError::InvalidResponse(
            "ready member must specify only one of `endpoint` or `port`, not both".into(),
        )),
        (None, None) => Err(ApiClientError::InvalidResponse(
            "ready member must specify exactly one of `endpoint` or `port`".into(),
        )),
    }
}

fn parse_inline_ready_member(
    obj: &json::Map<String, json::Value>,
    top_stamp: Option<(u64, u64)>,
    fallback_service_id: Option<&str>,
    fallback_job_id: Option<JobId>,
) -> Option<ReadyMemberActivation> {
    let (member_obj, is_nested) = match obj.get("ready_member") {
        Some(json::Value::Object(nested)) => (nested, true),
        Some(json::Value::Null) | None => (obj, false),
        Some(_) => return None,
    };

    let endpoint = parse_ready_member_endpoint(member_obj).ok()?;

    let service_id_opt = optional_str(member_obj, "service_id")
        .ok()?
        .or_else(|| {
            if is_nested {
                optional_str(obj, "service_id").ok().flatten()
            } else {
                None
            }
        })
        .or(fallback_service_id);
    let service_id = service_id_opt.map(str::trim).filter(|s| !s.is_empty())?;

    let job_id_str_opt = optional_str(member_obj, "job_id").ok()?.or_else(|| {
        if is_nested {
            optional_str(obj, "job_id").ok().flatten()
        } else {
            None
        }
    });
    let job_id = match job_id_str_opt {
        Some(raw) => parse_job_id(raw).ok()?,
        None => fallback_job_id?,
    };

    let tenant_id = optional_u64(member_obj, "tenant_id").ok()?.or_else(|| {
        if is_nested {
            optional_u64(obj, "tenant_id").ok().flatten()
        } else {
            None
        }
    });

    let stamp = if is_nested {
        optional_directory_stamp(member_obj)
            .ok()
            .flatten()
            .or(top_stamp)
    } else {
        top_stamp
    };

    Some(ReadyMemberActivation {
        service_id: service_id.to_owned(),
        job_id,
        endpoint,
        tenant_id,
        directory_epoch: stamp.map(|(e, _)| e),
        directory_version: stamp.map(|(_, v)| v),
    })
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
