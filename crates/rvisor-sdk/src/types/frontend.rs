use std::collections::BTreeMap;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};
use crate::types::sandbox::SandboxInfo;
use crate::types::system::WorkerInfo;

/// Read-only `/v1/frontend/sandboxes` summary counters (Issue #98 / M5 C2/C8).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxesSummary {
    pub total: u64,
    pub pending: u64,
    pub placed: u64,
    pub running: u64,
    pub exited: u64,
    pub region_blackout: u64,
    pub missing: u64,
    pub shard_count: u32,
}

impl Default for FrontendSandboxesSummary {
    fn default() -> Self {
        Self {
            total: 0,
            pending: 0,
            placed: 0,
            running: 0,
            exited: 0,
            region_blackout: 0,
            missing: 0,
            shard_count: 1,
        }
    }
}

impl FrontendSandboxesSummary {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("total".into(), JsonValue::from(self.total));
        obj.insert("pending".into(), JsonValue::from(self.pending));
        obj.insert("placed".into(), JsonValue::from(self.placed));
        obj.insert("running".into(), JsonValue::from(self.running));
        obj.insert("exited".into(), JsonValue::from(self.exited));
        obj.insert(
            "region_blackout".into(),
            JsonValue::from(self.region_blackout),
        );
        obj.insert("missing".into(), JsonValue::from(self.missing));
        obj.insert("shard_count".into(), JsonValue::from(self.shard_count));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for frontend sandboxes summary".into())
        })?;
        Ok(Self {
            total: obj.get("total").and_then(JsonValue::as_u64).unwrap_or(0),
            pending: obj.get("pending").and_then(JsonValue::as_u64).unwrap_or(0),
            placed: obj.get("placed").and_then(JsonValue::as_u64).unwrap_or(0),
            running: obj.get("running").and_then(JsonValue::as_u64).unwrap_or(0),
            exited: obj.get("exited").and_then(JsonValue::as_u64).unwrap_or(0),
            region_blackout: obj
                .get("region_blackout")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            missing: obj.get("missing").and_then(JsonValue::as_u64).unwrap_or(0),
            shard_count: obj
                .get("shard_count")
                .and_then(JsonValue::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(1),
        })
    }
}

/// Sandbox display view returned by `/v1/frontend/sandboxes` and `/v1/frontend/sandboxes/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxItem {
    pub info: SandboxInfo,
    pub tenant_id: Option<u64>,
    pub cpu_millis: Option<u32>,
    pub memory_mib: Option<u32>,
}

impl FrontendSandboxItem {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut val = self.info.to_json_value();
        if let JsonValue::Object(ref mut obj) = val {
            if let Some(tid) = self.tenant_id {
                obj.insert("tenant_id".into(), JsonValue::from(tid));
            }
            if let Some(cpu) = self.cpu_millis {
                obj.insert("cpu_millis".into(), JsonValue::from(cpu));
            }
            if let Some(mem) = self.memory_mib {
                obj.insert("memory_mib".into(), JsonValue::from(mem));
            }
        }
        val
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for frontend sandbox".into()))?;
        let info = SandboxInfo::from_json_value(val)?;
        let tenant_id = obj.get("tenant_id").and_then(JsonValue::as_u64);
        let cpu_millis = obj
            .get("cpu_millis")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let memory_mib = obj
            .get("memory_mib")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        Ok(Self {
            info,
            tenant_id,
            cpu_millis,
            memory_mib,
        })
    }
}

/// Response from `GET /v1/frontend/sandboxes`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxesResponse {
    pub surface: String,
    pub sandboxes: Vec<FrontendSandboxItem>,
    pub summary: FrontendSandboxesSummary,
}

impl FrontendSandboxesResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        obj.insert(
            "sandboxes".into(),
            JsonValue::Array(self.sandboxes.iter().map(|s| s.to_json_value()).collect()),
        );
        obj.insert("summary".into(), self.summary.to_json_value());
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/sandboxes".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let sandboxes = obj
            .get("sandboxes")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `sandboxes` array".into()))?
            .iter()
            .map(FrontendSandboxItem::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let summary = obj
            .get("summary")
            .map(FrontendSandboxesSummary::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            surface,
            sandboxes,
            summary,
        })
    }
}

/// Response from `GET /v1/frontend/sandboxes/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendSandboxResponse {
    pub surface: String,
    pub sandbox: FrontendSandboxItem,
}

impl FrontendSandboxResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut val = self.sandbox.to_json_value();
        if let JsonValue::Object(ref mut obj) = val {
            obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        }
        val
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/sandboxes/<id>".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let sandbox = FrontendSandboxItem::from_json_value(val)?;
        Ok(Self { surface, sandbox })
    }
}

/// Read-only `/v1/frontend/workers` summary counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FrontendWorkersSummary {
    pub total: u64,
    pub ready: u64,
    pub draining: u64,
    pub reclaimable: u64,
}

impl FrontendWorkersSummary {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("total".into(), JsonValue::from(self.total));
        obj.insert("ready".into(), JsonValue::from(self.ready));
        obj.insert("draining".into(), JsonValue::from(self.draining));
        obj.insert("reclaimable".into(), JsonValue::from(self.reclaimable));
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for frontend workers summary".into())
        })?;
        Ok(Self {
            total: obj.get("total").and_then(JsonValue::as_u64).unwrap_or(0),
            ready: obj.get("ready").and_then(JsonValue::as_u64).unwrap_or(0),
            draining: obj.get("draining").and_then(JsonValue::as_u64).unwrap_or(0),
            reclaimable: obj
                .get("reclaimable")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Response from `GET /v1/frontend/workers`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendWorkersResponse {
    pub surface: String,
    pub workers: Vec<WorkerInfo>,
    pub summary: FrontendWorkersSummary,
}

impl FrontendWorkersResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        obj.insert(
            "workers".into(),
            JsonValue::Array(self.workers.iter().map(WorkerInfo::to_json_value).collect()),
        );
        obj.insert("summary".into(), self.summary.to_json_value());
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/workers".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let workers = obj
            .get("workers")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `workers` array".into()))?
            .iter()
            .map(WorkerInfo::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        let summary = obj
            .get("summary")
            .map(FrontendWorkersSummary::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            surface,
            workers,
            summary,
        })
    }
}

/// Configured quota limits for one job tier (`on-demand` or `spot`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TierQuotaConfig {
    pub max_concurrent_jobs: u64,
    pub max_create_rate_per_sec: u64,
    pub burst: u64,
    pub max_memory_mib: u64,
}

impl TierQuotaConfig {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "max_concurrent_jobs".into(),
            JsonValue::from(self.max_concurrent_jobs),
        );
        obj.insert(
            "max_create_rate_per_sec".into(),
            JsonValue::from(self.max_create_rate_per_sec),
        );
        obj.insert("burst".into(), JsonValue::from(self.burst));
        obj.insert(
            "max_memory_mib".into(),
            JsonValue::from(self.max_memory_mib),
        );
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
            .ok_or_else(|| Error::Protocol("expected JSON object for tier quota config".into()))?;
        Ok(Self {
            max_concurrent_jobs: obj
                .get("max_concurrent_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            max_create_rate_per_sec: obj
                .get("max_create_rate_per_sec")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            burst: obj.get("burst").and_then(JsonValue::as_u64).unwrap_or(0),
            max_memory_mib: obj
                .get("max_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Per-shard active quota usage counters.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShardQuotaUsage {
    pub active_jobs: u64,
    pub active_memory_mib: u64,
}

impl ShardQuotaUsage {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("active_jobs".into(), JsonValue::from(self.active_jobs));
        obj.insert(
            "active_memory_mib".into(),
            JsonValue::from(self.active_memory_mib),
        );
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
            .ok_or_else(|| Error::Protocol("expected JSON object for shard quota usage".into()))?;
        Ok(Self {
            active_jobs: obj
                .get("active_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            active_memory_mib: obj
                .get("active_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Quota configuration and live usage for one tier of a tenant.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TierQuotaUsage {
    pub configured: TierQuotaConfig,
    pub per_shard_max_concurrent_jobs: u64,
    pub per_shard_max_memory_mib: u64,
    pub active_jobs: u64,
    pub active_memory_mib: u64,
    pub per_shard: BTreeMap<u32, ShardQuotaUsage>,
}

impl TierQuotaUsage {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("configured".into(), self.configured.to_json_value());
        obj.insert(
            "per_shard_max_concurrent_jobs".into(),
            JsonValue::from(self.per_shard_max_concurrent_jobs),
        );
        obj.insert(
            "per_shard_max_memory_mib".into(),
            JsonValue::from(self.per_shard_max_memory_mib),
        );
        obj.insert("active_jobs".into(), JsonValue::from(self.active_jobs));
        obj.insert(
            "active_memory_mib".into(),
            JsonValue::from(self.active_memory_mib),
        );
        let mut shards = JsonObject::new();
        for (&sid, usage) in &self.per_shard {
            shards.insert(sid.to_string(), usage.to_json_value());
        }
        obj.insert("per_shard".into(), JsonValue::Object(shards));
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
            .ok_or_else(|| Error::Protocol("expected JSON object for tier quota usage".into()))?;
        let configured = obj
            .get("configured")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let mut per_shard = BTreeMap::new();
        if let Some(shards) = obj.get("per_shard").and_then(JsonValue::as_object) {
            for (k, v) in shards {
                if let Ok(sid) = k.parse::<u32>() {
                    per_shard.insert(sid, ShardQuotaUsage::from_json_value(v)?);
                }
            }
        }
        Ok(Self {
            configured,
            per_shard_max_concurrent_jobs: obj
                .get("per_shard_max_concurrent_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            per_shard_max_memory_mib: obj
                .get("per_shard_max_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            active_jobs: obj
                .get("active_jobs")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            active_memory_mib: obj
                .get("active_memory_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0),
            per_shard,
        })
    }
}

/// Snapshot of one tenant's configured and active quotas from `GET /v1/frontend/quotas`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantQuotaSnapshot {
    pub tenant_id: u64,
    pub name: String,
    pub quota_mode: String,
    pub enabled: bool,
    pub shard_count: u32,
    pub home_shard: Option<u32>,
    pub on_demand: TierQuotaUsage,
    pub spot: TierQuotaUsage,
}

impl TenantQuotaSnapshot {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert(
            "quota_mode".into(),
            JsonValue::from(self.quota_mode.as_str()),
        );
        obj.insert("enabled".into(), JsonValue::from(self.enabled));
        obj.insert("shard_count".into(), JsonValue::from(self.shard_count));
        if let Some(hs) = self.home_shard {
            obj.insert("home_shard".into(), JsonValue::from(hs));
        }
        obj.insert("on_demand".into(), self.on_demand.to_json_value());
        obj.insert("spot".into(), self.spot.to_json_value());
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for tenant quota snapshot".into())
        })?;
        let tenant_id = obj
            .get("tenant_id")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| Error::Protocol("missing `tenant_id` in quota snapshot".into()))?;
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let quota_mode = obj
            .get("quota_mode")
            .and_then(JsonValue::as_str)
            .unwrap_or("home_shard")
            .to_owned();
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let shard_count = obj
            .get("shard_count")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1);
        let home_shard = obj
            .get("home_shard")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let on_demand = obj
            .get("on_demand")
            .map(TierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let spot = obj
            .get("spot")
            .map(TierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            tenant_id,
            name,
            quota_mode,
            enabled,
            shard_count,
            home_shard,
            on_demand,
            spot,
        })
    }
}

/// Response from `GET /v1/frontend/quotas`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrontendQuotasResponse {
    pub surface: String,
    pub quotas: Vec<TenantQuotaSnapshot>,
}

impl FrontendQuotasResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("surface".into(), JsonValue::from(self.surface.as_str()));
        obj.insert(
            "quotas".into(),
            JsonValue::Array(
                self.quotas
                    .iter()
                    .map(TenantQuotaSnapshot::to_json_value)
                    .collect(),
            ),
        );
        JsonValue::Object(obj)
    }

    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for /v1/frontend/quotas".into())
        })?;
        let surface = obj
            .get("surface")
            .and_then(JsonValue::as_str)
            .unwrap_or("frontend_readonly_v1")
            .to_owned();
        let quotas = obj
            .get("quotas")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `quotas` array".into()))?
            .iter()
            .map(TenantQuotaSnapshot::from_json_value)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { surface, quotas })
    }
}
