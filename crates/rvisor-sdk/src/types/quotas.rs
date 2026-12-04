use std::collections::BTreeMap;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue};

/// Configured quota limits for one job tier (`on-demand`, `spot`, or `batch`).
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

/// Public tier quota view returned inside `GET /v1/quotas`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PublicTierQuotaUsage {
    pub configured: TierQuotaConfig,
    pub active_jobs: u64,
    pub active_memory_mib: u64,
}

impl PublicTierQuotaUsage {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("configured".into(), self.configured.to_json_value());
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
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for public tier quota usage".into())
        })?;
        let configured = obj
            .get("configured")
            .map(TierQuotaConfig::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            configured,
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

/// Public workspace quota response returned by `GET /v1/quotas`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicQuotasResponse {
    pub workspace_id: String,
    pub name: String,
    pub enabled: bool,
    pub on_demand: PublicTierQuotaUsage,
    pub spot: PublicTierQuotaUsage,
    pub batch: PublicTierQuotaUsage,
}

impl PublicQuotasResponse {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "workspace_id".into(),
            JsonValue::from(self.workspace_id.as_str()),
        );
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("enabled".into(), JsonValue::from(self.enabled));
        obj.insert("on_demand".into(), self.on_demand.to_json_value());
        obj.insert("spot".into(), self.spot.to_json_value());
        obj.insert("batch".into(), self.batch.to_json_value());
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
            .ok_or_else(|| Error::Protocol("expected JSON object for /v1/quotas".into()))?;
        let workspace_id = obj
            .get("workspace_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| Error::Protocol("missing `workspace_id` in /v1/quotas".into()))?
            .to_owned();
        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("default")
            .to_owned();
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let on_demand = obj
            .get("on_demand")
            .map(PublicTierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let spot = obj
            .get("spot")
            .map(PublicTierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        let batch = obj
            .get("batch")
            .map(PublicTierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            workspace_id,
            name,
            enabled,
            on_demand,
            spot,
            batch,
        })
    }
}

/// Per-shard active quota usage counters (internal admin API).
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

/// Quota configuration and live per-shard usage for one tier of a tenant (internal admin API).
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

/// Snapshot of one tenant's configured and active quotas from `GET /internal/v1/tenants/<id>/quotas`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TenantQuotaSnapshot {
    pub tenant_id: u64,
    pub workspace_id: Option<String>,
    pub name: String,
    pub quota_mode: String,
    pub enabled: bool,
    pub shard_count: u32,
    pub home_shard: Option<u32>,
    pub on_demand: TierQuotaUsage,
    pub spot: TierQuotaUsage,
    pub batch: TierQuotaUsage,
}

impl TenantQuotaSnapshot {
    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        if let Some(ref ws) = self.workspace_id {
            obj.insert("workspace_id".into(), JsonValue::from(ws.as_str()));
        }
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
        obj.insert("batch".into(), self.batch.to_json_value());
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
        let workspace_id = obj
            .get("workspace_id")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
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
        let batch = obj
            .get("batch")
            .map(TierQuotaUsage::from_json_value)
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            tenant_id,
            workspace_id,
            name,
            quota_mode,
            enabled,
            shard_count,
            home_shard,
            on_demand,
            spot,
            batch,
        })
    }
}
