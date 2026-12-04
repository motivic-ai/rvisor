use rvisor_protocol::constraints::{
    AttachTargetKind, AttachTicketRequest, AttachTicketResponse, fields as constraint_fields,
};
use rvisor_protocol::{WorkerId, format_worker_id};

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};
use crate::types::ids::worker_id_from_json;

/// Type alias for [`rvisor_protocol::constraints::JobSchedulingConstraints`].
pub type SchedulingConstraints = rvisor_protocol::constraints::JobSchedulingConstraints;

/// Response from `GET /healthz`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthStatus {
    pub status: String,
}

/// Compatibility alias for [`HealthStatus`].
pub type HealthResponse = HealthStatus;

impl HealthStatus {
    pub fn is_ok(&self) -> bool {
        self.status.eq_ignore_ascii_case("ok")
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("status".into(), JsonValue::String(self.status.clone()));
        JsonValue::Object(obj)
    }
}

/// Version metadata returned by `GET /internal/v1/version`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VersionInfo {
    pub binary_version: u64,
    pub binary_version_tag: String,
    pub protocol_version: Option<u64>,
    pub record_version: Option<u64>,
    /// Value of the `X-Rvisor-Binary-Version` response header, if present.
    pub header_tag: Option<String>,
}

/// Compatibility alias for [`VersionInfo`].
pub type ApiVersionInfo = VersionInfo;

impl VersionInfo {
    /// Parse version info from a JSON string.
    pub fn from_json_str(s: &str, header_tag: Option<String>) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val, header_tag)
    }

    pub(crate) fn from_json_value(val: &JsonValue, header_tag: Option<String>) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for `/v1/version`".into()))?;
        let binary_version = obj
            .get(constraint_fields::BINARY_VERSION)
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `binary_version` in `/v1/version`".into())
            })?;
        let binary_version_tag = obj
            .get(constraint_fields::BINARY_VERSION_TAG)
            .and_then(JsonValue::as_str)
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `binary_version_tag` in `/v1/version`".into())
            })?
            .to_owned();
        let protocol_version = obj.get("protocol_version").and_then(JsonValue::as_u64);
        let record_version = obj.get("record_version").and_then(JsonValue::as_u64);
        Ok(Self {
            binary_version,
            binary_version_tag,
            protocol_version,
            record_version,
            header_tag,
        })
    }

    /// Parse a plain-text `/v1/version` response such as `"v1\n"`.
    pub fn from_text(text: &str, header_tag: Option<String>) -> Result<Self> {
        let tag = text.trim();
        let num_str = tag.strip_prefix('v').ok_or_else(|| {
            Error::Protocol(format!(
                "invalid plain-text `/v1/version` payload `{tag}`: expected `v<N>`"
            ))
        })?;
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Protocol(format!(
                "invalid plain-text `/v1/version` payload `{tag}`: expected `v<N>`"
            )));
        }
        let binary_version = num_str.parse::<u64>().map_err(|_| {
            Error::Protocol(format!(
                "invalid binary version number in `/v1/version` payload `{tag}`"
            ))
        })?;
        Ok(Self {
            binary_version,
            binary_version_tag: tag.to_owned(),
            protocol_version: None,
            record_version: None,
            header_tag,
        })
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            constraint_fields::BINARY_VERSION.into(),
            JsonValue::from(self.binary_version),
        );
        obj.insert(
            constraint_fields::BINARY_VERSION_TAG.into(),
            JsonValue::from(self.binary_version_tag.as_str()),
        );
        if let Some(v) = self.protocol_version {
            obj.insert("protocol_version".into(), JsonValue::from(v));
        }
        if let Some(v) = self.record_version {
            obj.insert("record_version".into(), JsonValue::from(v));
        }
        JsonValue::Object(obj)
    }
}

/// Serialize an [`AttachTicketRequest`] to the canonical JSON body for
/// `POST /v1/sandboxes/<id>/attach-ticket`.
pub(crate) fn attach_ticket_request_to_json(req: &AttachTicketRequest) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        constraint_fields::ATTACH_KIND.into(),
        JsonValue::from(req.kind.as_str()),
    );
    obj.insert(
        constraint_fields::ATTACH_OFFSET.into(),
        JsonValue::from(req.offset),
    );
    obj.insert(
        constraint_fields::ATTACH_KILL_ON_CLOSE.into(),
        JsonValue::from(req.kill_on_close),
    );
    JsonValue::Object(obj)
}

/// Parse and validate an [`AttachTicketResponse`] from JSON returned by
/// `POST /v1/sandboxes/<id>/attach-ticket`.
pub(crate) fn attach_ticket_response_from_json(val: &JsonValue) -> Result<AttachTicketResponse> {
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Protocol("expected JSON object for attach-ticket response".into()))?;
    let ticket = obj
        .get(constraint_fields::ATTACH_TICKET)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `ticket`".into()))?
        .to_owned();
    let target_addr = obj
        .get(constraint_fields::ATTACH_TARGET_ADDR)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `target_addr`".into()))?
        .to_owned();
    let target_kind_str = obj
        .get(constraint_fields::ATTACH_TARGET_KIND)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `target_kind`".into()))?;
    let target_kind = AttachTargetKind::parse(target_kind_str)
        .map_err(|e| Error::Protocol(format!("invalid `target_kind`: {e}")))?;
    let session_id = obj
        .get(constraint_fields::ATTACH_SESSION_ID)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `session_id`".into()))?
        .to_owned();
    let expires_at_unix_ms = obj
        .get(constraint_fields::ATTACH_EXPIRES_AT_UNIX_MS)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol("missing or invalid `expires_at_unix_ms`".into()))?;
    let fallback_attach_url = obj
        .get(constraint_fields::ATTACH_FALLBACK_ATTACH_URL)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol("missing or invalid `fallback_attach_url`".into()))?
        .to_owned();

    let resp = AttachTicketResponse {
        ticket,
        target_addr,
        target_kind,
        session_id,
        expires_at_unix_ms,
        fallback_attach_url,
    };
    resp.validate()
        .map_err(|e| Error::Protocol(e.to_string()))?;
    Ok(resp)
}

/// Worker summary returned by `GET /internal/v1/workers`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerInfo {
    pub worker_id: WorkerId,
    pub state: String,
    pub endpoint: Option<String>,
    pub arch: Option<String>,
    pub reclaimable: Option<bool>,
    pub draining: Option<bool>,
    pub region_id: Option<String>,
    pub az_id: Option<String>,
    pub vpc_id: Option<String>,
    pub cpus: Option<u32>,
    pub mem_mb: Option<u64>,
    pub cpu_millis_total: Option<u32>,
    pub cpu_millis_available: Option<u32>,
    pub memory_mib_total: Option<u32>,
    pub memory_mib_available: Option<u32>,
    pub active_jobs: Option<u32>,
    pub capacity: Option<u32>,
    pub lease_term: Option<u64>,
    pub identity: Option<String>,
}

impl WorkerInfo {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "worker_id".into(),
            JsonValue::from(format_worker_id(self.worker_id).to_string()),
        );
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        if let Some(ref v) = self.endpoint {
            obj.insert("endpoint".into(), JsonValue::from(v.as_str()));
        }
        if let Some(ref v) = self.arch {
            obj.insert("arch".into(), JsonValue::from(v.as_str()));
        }
        if let Some(v) = self.reclaimable {
            obj.insert("reclaimable".into(), JsonValue::from(v));
        }
        if let Some(v) = self.draining {
            obj.insert("draining".into(), JsonValue::from(v));
        }
        if let Some(ref v) = self.region_id {
            obj.insert("region_id".into(), JsonValue::from(v.as_str()));
        }
        if let Some(ref v) = self.az_id {
            obj.insert("az_id".into(), JsonValue::from(v.as_str()));
        }
        if let Some(ref v) = self.vpc_id {
            obj.insert("vpc_id".into(), JsonValue::from(v.as_str()));
        }
        if let Some(v) = self.cpus {
            obj.insert("cpus".into(), JsonValue::from(v));
        }
        if let Some(v) = self.mem_mb {
            obj.insert("mem_mb".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cpu_millis_total {
            obj.insert("cpu_millis_total".into(), JsonValue::from(v));
        }
        if let Some(v) = self.cpu_millis_available {
            obj.insert("cpu_millis_available".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib_total {
            obj.insert("memory_mib_total".into(), JsonValue::from(v));
        }
        if let Some(v) = self.memory_mib_available {
            obj.insert("memory_mib_available".into(), JsonValue::from(v));
        }
        if let Some(v) = self.active_jobs {
            obj.insert("active_jobs".into(), JsonValue::from(v));
        }
        if let Some(v) = self.capacity {
            obj.insert("capacity".into(), JsonValue::from(v));
        }
        if let Some(v) = self.lease_term {
            obj.insert("lease_term".into(), JsonValue::from(v));
        }
        if let Some(ref v) = self.identity {
            obj.insert("identity".into(), JsonValue::from(v.as_str()));
        }
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for worker".into()))?;
        let worker_id = obj
            .get("worker_id")
            .or_else(|| obj.get("id"))
            .ok_or_else(|| Error::Protocol("missing `worker_id` in worker object".into()))
            .and_then(worker_id_from_json)?;
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("ready")
            .to_owned();
        let endpoint = obj
            .get("endpoint")
            .or_else(|| obj.get("addr"))
            .or_else(|| obj.get("listen_addr"))
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let arch = obj
            .get("arch")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let reclaimable = obj.get("reclaimable").and_then(JsonValue::as_bool);
        let draining = obj.get("draining").and_then(JsonValue::as_bool);
        let region_id = obj
            .get("region_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let az_id = obj
            .get("az_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let vpc_id = obj
            .get("vpc_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let cpus = obj
            .get("cpus")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let mem_mb = obj.get("mem_mb").and_then(JsonValue::as_u64);
        let cpu_millis_total = obj
            .get("cpu_millis_total")
            .or_else(|| obj.get("cpu_millis"))
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let cpu_millis_available = obj
            .get("cpu_millis_available")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let memory_mib_total = obj
            .get("memory_mib_total")
            .or_else(|| obj.get("memory_mib"))
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let memory_mib_available = obj
            .get("memory_mib_available")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let active_jobs = obj
            .get("active_jobs")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let capacity = obj
            .get("capacity")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let lease_term = obj.get("lease_term").and_then(JsonValue::as_u64);
        let identity = obj
            .get("identity")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);

        Ok(Self {
            worker_id,
            state,
            endpoint,
            arch,
            reclaimable,
            draining,
            region_id,
            az_id,
            vpc_id,
            cpus,
            mem_mb,
            cpu_millis_total,
            cpu_millis_available,
            memory_mib_total,
            memory_mib_available,
            active_jobs,
            capacity,
            lease_term,
            identity,
        })
    }
}
