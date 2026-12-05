//! `JobGroup` request/response types, validation, and JSON serialization (`#2901`).

use std::collections::BTreeMap;

use rvisor_common::id::{ID_PREFIX_GROUP, validate_opaque_id};
pub use rvisor_protocol::{
    DEFAULT_GROUP_MASTER_PORT, GpuAffinitySpec, GpuInterconnectTier, GroupFateSharing,
    GroupLocality, GroupPlacementMode, MAX_GROUP_WORLD_SIZE, group_master_addr, group_member_alias,
    group_rendezvous_env, is_valid_group_name,
};
use rvisor_protocol::{JobId, RequestId, WorkerId, format_worker_id};

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::types::ids::worker_id_from_json;
use crate::types::{CreateSandboxRequest, parse_job_id};

/// Validate an opaque `JobGroup` identifier (`group-<20 Crockford base32>`).
pub fn validate_group_id(input: &str) -> Result<String> {
    validate_opaque_id(ID_PREFIX_GROUP, input)
        .map_err(|err| Error::InvalidInput(format!("invalid group_id `{input}`: {err}")))?;
    Ok(input.to_owned())
}

pub(crate) fn gpu_affinity_to_json(spec: GpuAffinitySpec) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert(
        "min_interconnect".into(),
        JsonValue::from(spec.min_interconnect.as_str()),
    );
    obj.insert(
        "require_same_az".into(),
        JsonValue::from(spec.require_same_az),
    );
    obj.insert(
        "require_same_nvlink_fabric".into(),
        JsonValue::from(spec.require_same_nvlink_fabric),
    );
    obj.insert(
        "require_single_nvlink_island".into(),
        JsonValue::from(spec.require_single_nvlink_island),
    );
    obj.insert(
        "min_nvlink_links_per_gpu".into(),
        JsonValue::from(u64::from(spec.min_nvlink_links_per_gpu)),
    );
    JsonValue::Object(obj)
}

pub(crate) fn gpu_affinity_from_json(val: &JsonValue) -> Result<GpuAffinitySpec> {
    let obj = val
        .as_object()
        .ok_or_else(|| Error::Protocol("expected JSON object for `gpu_affinity`".into()))?;
    let min_interconnect = match obj.get("min_interconnect") {
        None | Some(JsonValue::Null) => GpuInterconnectTier::None,
        Some(JsonValue::String(s)) => GpuInterconnectTier::parse(s).map_err(|e| {
            Error::Protocol(format!("invalid `gpu_affinity.min_interconnect`: {e}"))
        })?,
        Some(_) => {
            return Err(Error::Protocol(
                "invalid `gpu_affinity.min_interconnect`: expected string".into(),
            ));
        }
    };
    let require_same_az = obj
        .get("require_same_az")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let require_same_nvlink_fabric = obj
        .get("require_same_nvlink_fabric")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let require_single_nvlink_island = obj
        .get("require_single_nvlink_island")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let min_nvlink_links_per_gpu = match obj.get("min_nvlink_links_per_gpu") {
        None | Some(JsonValue::Null) => 0,
        Some(v) => v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| {
                Error::Protocol("invalid `gpu_affinity.min_nvlink_links_per_gpu`".into())
            })?,
    };
    let spec = GpuAffinitySpec {
        min_interconnect,
        require_same_az,
        require_same_nvlink_fabric,
        require_single_nvlink_island,
        min_nvlink_links_per_gpu,
    };
    spec.validate()
        .map_err(|e| Error::Protocol(format!("invalid `gpu_affinity`: {e}")))?;
    Ok(spec)
}

/// Request payload for `POST /v1/job-groups`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateJobGroupRequest {
    pub name: String,
    pub world_size: u16,
    pub placement: GroupPlacementMode,
    pub locality: GroupLocality,
    pub anti_affinity_host: bool,
    pub fate_sharing: GroupFateSharing,
    pub gpu_affinity: Option<GpuAffinitySpec>,
    pub master_port: Option<u16>,
    /// Optional key-value labels attached to the `JobGroup`.
    pub labels: Option<BTreeMap<String, String>>,
    /// Member sandbox template (image, command, vcpus, ram_mib, tier, gpu, regions, etc.).
    pub sandbox: CreateSandboxRequest,
    /// Optional 16-byte idempotency key sent in the `Idempotency-Key` HTTP header.
    pub request_id: Option<RequestId>,
}

impl CreateJobGroupRequest {
    /// Construct a `CreateJobGroupRequest` with gang placement defaults.
    pub fn new(name: impl Into<String>, world_size: u16, sandbox: CreateSandboxRequest) -> Self {
        Self {
            name: name.into(),
            world_size,
            placement: GroupPlacementMode::Gang,
            locality: GroupLocality::None,
            anti_affinity_host: false,
            fate_sharing: GroupFateSharing::Independent,
            gpu_affinity: None,
            master_port: None,
            labels: None,
            sandbox,
            request_id: None,
        }
    }

    pub fn with_placement(mut self, placement: GroupPlacementMode) -> Self {
        self.placement = placement;
        self
    }

    pub fn with_locality(mut self, locality: GroupLocality) -> Self {
        self.locality = locality;
        self
    }

    pub fn with_anti_affinity_host(mut self, anti_affinity_host: bool) -> Self {
        self.anti_affinity_host = anti_affinity_host;
        self
    }

    pub fn with_fate_sharing(mut self, fate_sharing: GroupFateSharing) -> Self {
        self.fate_sharing = fate_sharing;
        self
    }

    pub fn with_gpu_affinity(mut self, gpu_affinity: GpuAffinitySpec) -> Self {
        self.gpu_affinity = Some(gpu_affinity);
        self
    }

    pub fn with_master_port(mut self, master_port: u16) -> Self {
        self.master_port = Some(master_port);
        self
    }

    pub fn with_labels(mut self, labels: BTreeMap<String, String>) -> Self {
        self.labels = Some(labels);
        self
    }

    pub fn with_request_id(mut self, request_id: RequestId) -> Self {
        self.request_id = Some(request_id);
        self
    }

    /// Strictly validate all `JobGroup` fields and cross-field invariants.
    pub fn validate(&self) -> Result<()> {
        if !is_valid_group_name(&self.name) {
            return Err(Error::InvalidInput(format!(
                "invalid job group `name` `{}`: must be 1..=63 ASCII `[a-z0-9-]` without leading/trailing `-`",
                self.name
            )));
        }
        if self.world_size == 0 || self.world_size > MAX_GROUP_WORLD_SIZE {
            return Err(Error::InvalidInput(format!(
                "`world_size` must be in 1..={MAX_GROUP_WORLD_SIZE}, got {}",
                self.world_size
            )));
        }
        if self.locality == GroupLocality::SameHost
            && self.anti_affinity_host
            && self.world_size > 1
        {
            return Err(Error::InvalidInput(
                "`anti_affinity_host` conflicts with `same_host` locality when `world_size > 1`"
                    .into(),
            ));
        }
        if self.master_port == Some(0) {
            return Err(Error::InvalidInput(
                "`master_port` must be non-zero (1..=65535)".into(),
            ));
        }
        if let Some(spec) = self.gpu_affinity {
            spec.validate()
                .map_err(|e| Error::InvalidInput(format!("invalid `gpu_affinity`: {e}")))?;
        }
        self.sandbox.validate()?;
        Ok(())
    }

    /// Validate and serialize this request to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        Ok(self.to_json_value()?.to_json_string())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = match self.sandbox.to_json_value()? {
            JsonValue::Object(map) => map,
            _ => JsonObject::new(),
        };
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "world_size".into(),
            JsonValue::from(u64::from(self.world_size)),
        );
        obj.insert("placement".into(), JsonValue::from(self.placement.as_str()));
        obj.insert("locality".into(), JsonValue::from(self.locality.as_str()));
        obj.insert(
            "anti_affinity_host".into(),
            JsonValue::from(self.anti_affinity_host),
        );
        obj.insert(
            "fate_sharing".into(),
            JsonValue::from(self.fate_sharing.as_str()),
        );
        if let Some(spec) = self.gpu_affinity {
            obj.insert("gpu_affinity".into(), gpu_affinity_to_json(spec));
        }
        if let Some(port) = self.master_port {
            obj.insert("master_port".into(), JsonValue::from(u64::from(port)));
        }
        if let Some(ref labels) = self.labels {
            let mut labels_obj = JsonObject::new();
            for (k, v) in labels {
                labels_obj.insert(k.clone(), JsonValue::from(v.as_str()));
            }
            obj.insert("labels".into(), JsonValue::Object(labels_obj));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// One ranked member of a `JobGroup`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobGroupMember {
    pub rank: u16,
    pub job_id: JobId,
    pub alias: String,
    pub state: String,
    pub worker_id: Option<WorkerId>,
    pub region: Option<String>,
}

impl JobGroupMember {
    /// Serialize this member to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("rank".into(), JsonValue::from(u64::from(self.rank)));
        obj.insert("job_id".into(), JsonValue::from(self.job_id.to_string()));
        obj.insert("alias".into(), JsonValue::from(self.alias.as_str()));
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        if let Some(w) = self.worker_id {
            obj.insert(
                "worker_id".into(),
                JsonValue::from(format_worker_id(w).to_string()),
            );
        }
        if let Some(ref region) = self.region {
            obj.insert("region".into(), JsonValue::from(region.as_str()));
        }
        JsonValue::Object(obj)
    }

    /// Parse this member from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for JobGroupMember".into()))?;
        let rank = obj
            .get("rank")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| Error::Protocol("missing or invalid `rank` in JobGroupMember".into()))?;
        let job_id_str = obj
            .get("job_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `job_id` in JobGroupMember".into()))?;
        let job_id = parse_job_id(job_id_str)
            .map_err(|e| Error::Protocol(format!("invalid JobGroupMember.job_id: {e}")))?;
        let alias = obj
            .get("alias")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `alias` in JobGroupMember".into()))?
            .to_owned();
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let worker_id = match obj.get("worker_id") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(worker_id_from_json(v)?),
        };
        let region = obj
            .get("region")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self {
            rank,
            job_id,
            alias,
            state,
            worker_id,
            region,
        })
    }
}

/// `JobGroup` representation returned by `/v1/job-groups` endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JobGroupInfo {
    pub id: String,
    pub name: String,
    pub state: String,
    pub world_size: u16,
    pub placement: GroupPlacementMode,
    pub locality: GroupLocality,
    pub anti_affinity_host: bool,
    pub fate_sharing: GroupFateSharing,
    pub gpu_affinity: Option<GpuAffinitySpec>,
    pub master_addr: String,
    pub master_port: u16,
    pub placed_region: Option<String>,
    pub members: Vec<JobGroupMember>,
    pub created_unix_ms: u64,
    pub updated_unix_ms: u64,
}

impl JobGroupInfo {
    /// Serialize this group to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        obj.insert(
            "world_size".into(),
            JsonValue::from(u64::from(self.world_size)),
        );
        obj.insert("placement".into(), JsonValue::from(self.placement.as_str()));
        obj.insert("locality".into(), JsonValue::from(self.locality.as_str()));
        obj.insert(
            "anti_affinity_host".into(),
            JsonValue::from(self.anti_affinity_host),
        );
        obj.insert(
            "fate_sharing".into(),
            JsonValue::from(self.fate_sharing.as_str()),
        );
        if let Some(spec) = self.gpu_affinity {
            obj.insert("gpu_affinity".into(), gpu_affinity_to_json(spec));
        }
        obj.insert(
            "master_addr".into(),
            JsonValue::from(self.master_addr.as_str()),
        );
        obj.insert(
            "master_port".into(),
            JsonValue::from(u64::from(self.master_port)),
        );
        if let Some(ref region) = self.placed_region {
            obj.insert("placed_region".into(), JsonValue::from(region.as_str()));
        }
        obj.insert(
            "members".into(),
            JsonValue::Array(
                self.members
                    .iter()
                    .map(JobGroupMember::to_json_value)
                    .collect(),
            ),
        );
        obj.insert(
            "created_unix_ms".into(),
            JsonValue::from(self.created_unix_ms),
        );
        obj.insert(
            "updated_unix_ms".into(),
            JsonValue::from(self.updated_unix_ms),
        );
        JsonValue::Object(obj)
    }

    /// Parse this group from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for JobGroupInfo".into()))?;
        let raw_id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `id` in JobGroupInfo".into()))?;
        let id = validate_group_id(raw_id)
            .map_err(|e| Error::Protocol(format!("invalid JobGroupInfo.id: {e}")))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `name` in JobGroupInfo".into()))?
            .to_owned();
        let state = obj
            .get("state")
            .and_then(JsonValue::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let world_size = obj
            .get("world_size")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .ok_or_else(|| {
                Error::Protocol("missing or invalid `world_size` in JobGroupInfo".into())
            })?;
        let placement = match obj.get("placement").and_then(JsonValue::as_str) {
            Some(s) => GroupPlacementMode::parse(s)
                .map_err(|e| Error::Protocol(format!("invalid JobGroupInfo.placement: {e}")))?,
            None => GroupPlacementMode::Gang,
        };
        let locality = match obj.get("locality").and_then(JsonValue::as_str) {
            Some(s) => GroupLocality::parse(s)
                .map_err(|e| Error::Protocol(format!("invalid JobGroupInfo.locality: {e}")))?,
            None => GroupLocality::None,
        };
        let anti_affinity_host = obj
            .get("anti_affinity_host")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let fate_sharing = match obj.get("fate_sharing").and_then(JsonValue::as_str) {
            Some(s) => GroupFateSharing::parse(s)
                .map_err(|e| Error::Protocol(format!("invalid JobGroupInfo.fate_sharing: {e}")))?,
            None => GroupFateSharing::Independent,
        };
        let gpu_affinity = match obj.get("gpu_affinity") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(gpu_affinity_from_json(v)?),
        };
        let master_addr = obj
            .get("master_addr")
            .and_then(JsonValue::as_str)
            .map_or_else(|| group_master_addr(&name), ToOwned::to_owned);
        let master_port = match obj.get("master_port") {
            None | Some(JsonValue::Null) => DEFAULT_GROUP_MASTER_PORT,
            Some(v) => v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .ok_or_else(|| Error::Protocol("invalid `master_port` in JobGroupInfo".into()))?,
        };
        let placed_region = obj
            .get("placed_region")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let members = match obj.get("members") {
            None | Some(JsonValue::Null) => Vec::new(),
            Some(JsonValue::Array(items)) => items
                .iter()
                .map(JobGroupMember::from_json_value)
                .collect::<Result<Vec<_>>>()?,
            Some(_) => {
                return Err(Error::Protocol(
                    "JobGroupInfo.members must be a JSON array".into(),
                ));
            }
        };
        let created_unix_ms = obj
            .get("created_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        let updated_unix_ms = obj
            .get("updated_unix_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0);
        Ok(Self {
            id,
            name,
            state,
            world_size,
            placement,
            locality,
            anti_affinity_host,
            fate_sharing,
            gpu_affinity,
            master_addr,
            master_port,
            placed_region,
            members,
            created_unix_ms,
            updated_unix_ms,
        })
    }
}

/// Response payload for `GET /v1/job-groups`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct JobGroupListResponse {
    pub items: Vec<JobGroupInfo>,
    pub next_cursor: Option<String>,
}

impl JobGroupListResponse {
    /// Serialize this response to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "items".into(),
            JsonValue::Array(self.items.iter().map(JobGroupInfo::to_json_value).collect()),
        );
        if let Some(ref cursor) = self.next_cursor {
            obj.insert("next_cursor".into(), JsonValue::from(cursor.as_str()));
        }
        JsonValue::Object(obj)
    }

    /// Parse this response from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for JobGroupListResponse".into())
        })?;
        let arr = obj
            .get("items")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("missing `items` array in JobGroupListResponse".into())
            })?;
        let items = arr
            .iter()
            .map(JobGroupInfo::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let next_cursor = obj
            .get("next_cursor")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        Ok(Self { items, next_cursor })
    }
}

/// Uniform response payload for `DELETE /v1/job-groups/<group_id>` (`{"deleted": bool, "id": String}`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteJobGroupResponse {
    pub deleted: bool,
    pub id: String,
}

impl DeleteJobGroupResponse {
    /// Serialize this response to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("deleted".into(), JsonValue::from(self.deleted));
        obj.insert("id".into(), JsonValue::from(self.id.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse this response from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for DeleteJobGroupResponse".into())
        })?;
        let deleted = obj
            .get("deleted")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `deleted` in DeleteJobGroupResponse".into()))?;
        let raw_id = obj
            .get("id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `id` in DeleteJobGroupResponse".into()))?;
        let id = validate_group_id(raw_id)
            .map_err(|e| Error::Protocol(format!("invalid DeleteJobGroupResponse.id: {e}")))?;
        Ok(Self { deleted, id })
    }
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
