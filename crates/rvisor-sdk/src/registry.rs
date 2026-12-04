//! Zero-dependency HTTP/1.1 client for `rvisor-infra-registry`.
//!
//! Covers templates (`/v1/templates/<name>`, including M8 U8 `/upgrade`, `/pin`, and
//! `?min_epoch=&max_epoch=` range resolution), warden builds (`/v1/builds*`, M8 U6),
//! retained snapshots (`/v1/snapshots/<id>`), snapshot families (`/v1/families*`),
//! working-set prefetch profiles (`/v1/profiles`), and garbage collection
//! (`/v1/gc/run`, `/v1/gc/families/run`).

use std::time::Duration;

use crate::client::ClientConfig;
use crate::error::{Error, Result};
use crate::http::{HttpResponse, HttpTransport, ParsedBaseUrl};
use crate::json::{JsonObject, JsonValue, parse_json};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Validate a single URL path segment (such as a template name or snapshot ID)
/// against empty values, dot segments, control characters, whitespace, and URL delimiters.
pub fn validate_segment<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    if value == "." || value == ".." {
        return Err(Error::InvalidInput(format!(
            "{field} must not be `.` or `..`"
        )));
    }
    if value
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%' | b'&'))
    {
        return Err(Error::InvalidInput(format!(
            "{field} contains forbidden URL characters: `{value}`"
        )));
    }
    Ok(value)
}

fn validate_family_id(family_id: u64) -> Result<u64> {
    if family_id == 0 {
        return Err(Error::InvalidInput("family_id must be >= 1".into()));
    }
    Ok(family_id)
}

fn validate_blob_id<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    if value == "." || value == ".." || value.contains("..") {
        return Err(Error::InvalidInput(format!(
            "{field} must not contain `..`"
        )));
    }
    if value
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'\\' | b'?' | b'#' | b'%' | b'&'))
    {
        return Err(Error::InvalidInput(format!(
            "{field} contains forbidden URL characters: `{value}`"
        )));
    }
    Ok(value)
}

fn validate_non_empty_no_ctrl<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(Error::InvalidInput(format!(
            "{field} contains control characters"
        )));
    }
    Ok(value)
}

fn validate_template_request(req: &PublishTemplateRequest) -> Result<()> {
    validate_blob_id(&req.manifest, "manifest")?;
    if let Some(ref mb) = req.min_build {
        validate_non_empty_no_ctrl(mb, "min_build")?;
    }
    Ok(())
}

fn percent_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/templates/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishTemplateRequest {
    pub manifest: String,
    pub schema_epoch: u32,
    pub shape_class: Option<u32>,
    pub min_build: Option<String>,
}

impl PublishTemplateRequest {
    pub fn new(manifest: impl Into<String>) -> Self {
        Self {
            manifest: manifest.into(),
            schema_epoch: 0,
            shape_class: None,
            min_build: None,
        }
    }

    pub fn with_schema_epoch(mut self, schema_epoch: u32) -> Self {
        self.schema_epoch = schema_epoch;
        self
    }

    pub fn with_shape_class(mut self, shape_class: u32) -> Self {
        self.shape_class = Some(shape_class);
        self
    }

    pub fn with_min_build(mut self, min_build: impl Into<String>) -> Self {
        self.min_build = Some(min_build.into());
        self
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("manifest".into(), JsonValue::from(self.manifest.as_str()));
        obj.insert("schema_epoch".into(), JsonValue::from(self.schema_epoch));
        if let Some(sc) = self.shape_class {
            obj.insert("shape_class".into(), JsonValue::from(sc));
        }
        if let Some(ref mb) = self.min_build {
            obj.insert("min_build".into(), JsonValue::from(mb.as_str()));
        }
        JsonValue::Object(obj)
    }
}

/// Pinned `(schema_epoch, manifest)` entry on a [`TemplateEntry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PinnedManifest {
    pub schema_epoch: u32,
    pub manifest: String,
}

impl PinnedManifest {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "PinnedManifest")?;
        Ok(Self {
            schema_epoch: req_u32(obj, "schema_epoch")?,
            manifest: req_str(obj, "manifest")?,
        })
    }
}

/// Response for `POST /v1/templates/<name>` and `GET /v1/templates/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TemplateEntry {
    pub name: String,
    pub current_manifest: String,
    pub schema_epoch: u32,
    pub pinned_manifests: Vec<PinnedManifest>,
    pub shape_class: Option<u32>,
    pub min_build: Option<String>,
}

impl TemplateEntry {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "TemplateEntry")?;
        let pinned_arr = obj
            .get("pinned_manifests")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("TemplateEntry missing array field `pinned_manifests`".into())
            })?;
        let mut pinned_manifests = Vec::with_capacity(pinned_arr.len());
        for item in pinned_arr {
            pinned_manifests.push(PinnedManifest::from_json_value(item)?);
        }
        Ok(Self {
            name: req_str(obj, "name")?,
            current_manifest: req_str(obj, "current_manifest")?,
            schema_epoch: req_u32(obj, "schema_epoch")?,
            pinned_manifests,
            shape_class: opt_u32(obj, "shape_class")?,
            min_build: opt_str(obj, "min_build")?,
        })
    }
}

/// Response for `GET /v1/templates/<name>?epoch=<u32>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TemplateResolution {
    pub name: String,
    pub schema_epoch: u32,
    pub manifest: String,
    pub shape_class: Option<u32>,
    pub min_build: Option<String>,
}

impl TemplateResolution {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "TemplateResolution")?;
        Ok(Self {
            name: req_str(obj, "name")?,
            schema_epoch: req_u32(obj, "schema_epoch")?,
            manifest: req_str(obj, "manifest")?,
            shape_class: opt_u32(obj, "shape_class")?,
            min_build: opt_str(obj, "min_build")?,
        })
    }
}

/// Response for `DELETE /v1/templates/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteTemplateResponse {
    pub deleted: bool,
    pub name: String,
}

impl DeleteTemplateResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "DeleteTemplateResponse")?;
        Ok(Self {
            deleted: req_bool(obj, "deleted")?,
            name: req_str(obj, "name")?,
        })
    }
}

/// Response for `DELETE /v1/templates/<name>?epoch=<u32>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetireTemplateEpochResponse {
    pub retired: bool,
    pub name: String,
    pub schema_epoch: u32,
}

impl RetireTemplateEpochResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "RetireTemplateEpochResponse")?;
        Ok(Self {
            retired: req_bool(obj, "retired")?,
            name: req_str(obj, "name")?,
            schema_epoch: req_u32(obj, "schema_epoch")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Warden Builds (M8 U6)
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/builds/<version>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisterBuildRequest {
    pub build_index: String,
    pub min_schema_epoch: u32,
    pub max_schema_epoch: u32,
    pub active: bool,
}

impl RegisterBuildRequest {
    pub fn new(
        build_index: impl Into<String>,
        min_schema_epoch: u32,
        max_schema_epoch: u32,
    ) -> Self {
        Self {
            build_index: build_index.into(),
            min_schema_epoch,
            max_schema_epoch,
            active: true,
        }
    }

    pub fn with_active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "build_index".into(),
            JsonValue::from(self.build_index.as_str()),
        );
        obj.insert(
            "min_schema_epoch".into(),
            JsonValue::from(self.min_schema_epoch),
        );
        obj.insert(
            "max_schema_epoch".into(),
            JsonValue::from(self.max_schema_epoch),
        );
        obj.insert("active".into(), JsonValue::from(self.active));
        JsonValue::Object(obj)
    }
}

/// Response for `POST /v1/builds/<version>`, `GET /v1/builds/<version>`, and
/// `POST /v1/builds/<version>/active`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildEntry {
    pub build_version: String,
    pub build_index: String,
    pub min_schema_epoch: u32,
    pub max_schema_epoch: u32,
    pub active: bool,
}

impl BuildEntry {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "BuildEntry")?;
        Ok(Self {
            build_version: req_str(obj, "build_version")?,
            build_index: req_str(obj, "build_index")?,
            min_schema_epoch: req_u32(obj, "min_schema_epoch")?,
            max_schema_epoch: req_u32(obj, "max_schema_epoch")?,
            active: req_bool(obj, "active")?,
        })
    }
}

/// Response for `GET /v1/builds`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildListResponse {
    pub builds: Vec<BuildEntry>,
}

impl BuildListResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "BuildListResponse")?;
        let raw = obj
            .get("builds")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("BuildListResponse missing array field `builds`".into())
            })?;
        let mut builds = Vec::with_capacity(raw.len());
        for item in raw {
            builds.push(BuildEntry::from_json_value(item)?);
        }
        Ok(Self { builds })
    }
}

/// Response for `DELETE /v1/builds/<version>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteBuildResponse {
    pub deleted: bool,
    pub build_version: String,
}

impl DeleteBuildResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "DeleteBuildResponse")?;
        Ok(Self {
            deleted: req_bool(obj, "deleted")?,
            build_version: req_str(obj, "build_version")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Retained Snapshots
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/snapshots/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisterSnapshotRequest {
    pub manifest: String,
    pub tenant_id: Option<u64>,
    pub created_unix_ms: Option<u64>,
    pub expires_unix_ms: Option<u64>,
}

impl RegisterSnapshotRequest {
    pub fn new(manifest: impl Into<String>) -> Self {
        Self {
            manifest: manifest.into(),
            tenant_id: None,
            created_unix_ms: None,
            expires_unix_ms: None,
        }
    }

    pub fn with_tenant_id(mut self, tenant_id: u64) -> Self {
        self.tenant_id = Some(tenant_id);
        self
    }

    pub fn with_created_unix_ms(mut self, created_unix_ms: u64) -> Self {
        self.created_unix_ms = Some(created_unix_ms);
        self
    }

    pub fn with_expires_unix_ms(mut self, expires_unix_ms: u64) -> Self {
        self.expires_unix_ms = Some(expires_unix_ms);
        self
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("manifest".into(), JsonValue::from(self.manifest.as_str()));
        if let Some(tid) = self.tenant_id {
            obj.insert("tenant_id".into(), JsonValue::from(tid));
        }
        if let Some(created) = self.created_unix_ms {
            obj.insert("created_unix_ms".into(), JsonValue::from(created));
        }
        if let Some(expires) = self.expires_unix_ms {
            obj.insert("expires_unix_ms".into(), JsonValue::from(expires));
        }
        JsonValue::Object(obj)
    }
}

/// Response for `POST /v1/snapshots/<id>` and `GET /v1/snapshots/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistrySnapshot {
    pub snapshot_id: String,
    pub tenant_id: u64,
    pub manifest: String,
    pub created_unix_ms: u64,
    pub expires_unix_ms: Option<u64>,
}

impl RegistrySnapshot {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "RegistrySnapshot")?;
        Ok(Self {
            snapshot_id: req_str(obj, "snapshot_id")?,
            tenant_id: req_u64(obj, "tenant_id")?,
            manifest: req_str(obj, "manifest")?,
            created_unix_ms: req_u64(obj, "created_unix_ms")?,
            expires_unix_ms: opt_u64(obj, "expires_unix_ms")?,
        })
    }
}

/// Response for `DELETE /v1/snapshots/<id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteSnapshotResponse {
    pub deleted: bool,
    pub snapshot_id: String,
}

impl DeleteSnapshotResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "DeleteSnapshotResponse")?;
        Ok(Self {
            deleted: req_bool(obj, "deleted")?,
            snapshot_id: req_str(obj, "snapshot_id")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Families
// ---------------------------------------------------------------------------

/// Response for `POST /v1/families`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateFamilyResponse {
    pub family_id: u64,
    pub base_image: Option<String>,
}

impl CreateFamilyResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "CreateFamilyResponse")?;
        Ok(Self {
            family_id: req_u64(obj, "family_id")?,
            base_image: opt_str(obj, "base_image")?,
        })
    }
}

/// Family summary entry returned by `GET /v1/families`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyRecord {
    pub family_id: u64,
    pub base_image: Option<String>,
    pub live_snapshot_count: u64,
    pub total_written_bytes: u64,
    pub dead_snapshot_bytes: u64,
    pub created_unix_ms: u64,
    pub earliest_death_ms: Option<u64>,
    pub last_death_ms: Option<u64>,
}

impl FamilyRecord {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "FamilyRecord")?;
        Ok(Self {
            family_id: req_u64(obj, "family_id")?,
            base_image: opt_str(obj, "base_image")?,
            live_snapshot_count: req_u64(obj, "live_snapshot_count")?,
            total_written_bytes: req_u64(obj, "total_written_bytes")?,
            dead_snapshot_bytes: req_u64(obj, "dead_snapshot_bytes")?,
            created_unix_ms: req_u64(obj, "created_unix_ms")?,
            earliest_death_ms: opt_u64(obj, "earliest_death_ms")?,
            last_death_ms: opt_u64(obj, "last_death_ms")?,
        })
    }
}

/// Response for `GET /v1/families`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyListResponse {
    pub count: u64,
    pub families: Vec<FamilyRecord>,
}

impl FamilyListResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "FamilyListResponse")?;
        let count = req_u64(obj, "count")?;
        let arr = obj
            .get("families")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("FamilyListResponse missing array field `families`".into())
            })?;
        let mut families = Vec::with_capacity(arr.len());
        for item in arr {
            families.push(FamilyRecord::from_json_value(item)?);
        }
        Ok(Self { count, families })
    }
}

/// Request body for `POST /v1/families/<id>/snapshots`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegisterFamilySnapshotRequest {
    pub snapshot_id: String,
    pub pinned: bool,
    pub ttl_ms: Option<u64>,
    pub added_delta_bytes: u64,
}

impl RegisterFamilySnapshotRequest {
    /// Register a permanently pinned snapshot in a family.
    pub fn pinned(snapshot_id: impl Into<String>) -> Self {
        Self {
            snapshot_id: snapshot_id.into(),
            pinned: true,
            ttl_ms: None,
            added_delta_bytes: 0,
        }
    }

    /// Register a TTL-leased snapshot in a family.
    pub fn leased(snapshot_id: impl Into<String>, ttl_ms: u64) -> Self {
        Self {
            snapshot_id: snapshot_id.into(),
            pinned: false,
            ttl_ms: Some(ttl_ms),
            added_delta_bytes: 0,
        }
    }

    pub fn with_added_delta_bytes(mut self, added_delta_bytes: u64) -> Self {
        self.added_delta_bytes = added_delta_bytes;
        self
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "snapshot_id".into(),
            JsonValue::from(self.snapshot_id.as_str()),
        );
        obj.insert("pinned".into(), JsonValue::from(self.pinned));
        if let Some(ttl) = self.ttl_ms {
            obj.insert("ttl_ms".into(), JsonValue::from(ttl));
        }
        if self.added_delta_bytes != 0 {
            obj.insert(
                "added_delta_bytes".into(),
                JsonValue::from(self.added_delta_bytes),
            );
        }
        JsonValue::Object(obj)
    }
}

/// Response for `POST /v1/families/<id>/snapshots`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilySnapshotLease {
    pub family_id: Option<u64>,
    pub snapshot_id: String,
    pub pinned: bool,
    pub pin_count: u64,
    pub lease_expires_ms: u64,
    pub added_delta_bytes: u64,
}

impl FamilySnapshotLease {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "FamilySnapshotLease")?;
        Ok(Self {
            family_id: opt_u64(obj, "family_id")?,
            snapshot_id: req_str(obj, "snapshot_id")?,
            pinned: req_bool(obj, "pinned")?,
            pin_count: req_u64(obj, "pin_count")?,
            lease_expires_ms: req_u64(obj, "lease_expires_ms")?,
            added_delta_bytes: req_u64(obj, "added_delta_bytes")?,
        })
    }
}

/// Response for `DELETE /v1/families/<id>/snapshots/<blob_id>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DropFamilySnapshotResponse {
    pub dropped: bool,
    pub family_id: u64,
    pub snapshot_id: String,
}

impl DropFamilySnapshotResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "DropFamilySnapshotResponse")?;
        Ok(Self {
            dropped: req_bool(obj, "dropped")?,
            family_id: req_u64(obj, "family_id")?,
            snapshot_id: req_str(obj, "snapshot_id")?,
        })
    }
}

/// Response for `DELETE /v1/families/<id>/base_image`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClearBaseImageResponse {
    pub family_id: u64,
    pub base_image: Option<String>,
}

impl ClearBaseImageResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "ClearBaseImageResponse")?;
        Ok(Self {
            family_id: req_u64(obj, "family_id")?,
            base_image: opt_str(obj, "base_image")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Working-Set Prefetch Profiles
// ---------------------------------------------------------------------------

/// Request body for `PUT /v1/profiles`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PutProfileRequest {
    pub target_blob: String,
    pub workload_key: String,
    pub tenant_id: u64,
    pub profile_blob_id: String,
    pub hot_set_hint_blob_id: Option<String>,
    pub generation: u32,
    pub ttl_ms: u64,
}

impl PutProfileRequest {
    pub fn new(
        target_blob: impl Into<String>,
        workload_key: impl Into<String>,
        tenant_id: u64,
        profile_blob_id: impl Into<String>,
        ttl_ms: u64,
    ) -> Self {
        Self {
            target_blob: target_blob.into(),
            workload_key: workload_key.into(),
            tenant_id,
            profile_blob_id: profile_blob_id.into(),
            hot_set_hint_blob_id: None,
            generation: 1,
            ttl_ms,
        }
    }

    pub fn with_hot_set_hint_blob_id(mut self, blob_id: impl Into<String>) -> Self {
        self.hot_set_hint_blob_id = Some(blob_id.into());
        self
    }

    pub fn with_generation(mut self, generation: u32) -> Self {
        self.generation = generation;
        self
    }

    /// Serialize this value to a JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert(
            "target_blob".into(),
            JsonValue::from(self.target_blob.as_str()),
        );
        obj.insert(
            "workload_key".into(),
            JsonValue::from(self.workload_key.as_str()),
        );
        obj.insert("tenant_id".into(), JsonValue::from(self.tenant_id));
        obj.insert(
            "profile_blob_id".into(),
            JsonValue::from(self.profile_blob_id.as_str()),
        );
        if let Some(ref hot) = self.hot_set_hint_blob_id {
            obj.insert("hot_set_hint_blob_id".into(), JsonValue::from(hot.as_str()));
        }
        obj.insert("generation".into(), JsonValue::from(self.generation));
        obj.insert("ttl_ms".into(), JsonValue::from(self.ttl_ms));
        JsonValue::Object(obj)
    }
}

/// Response for `PUT /v1/profiles` and `GET /v1/profiles`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProfileHint {
    pub target_blob: String,
    pub workload_key: String,
    pub tenant_id: u64,
    pub profile_blob_id: String,
    pub hot_set_hint_blob_id: Option<String>,
    pub generation: u32,
    pub lease_expires_ms: u64,
}

impl ProfileHint {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "ProfileHint")?;
        Ok(Self {
            target_blob: req_str(obj, "target_blob")?,
            workload_key: req_str(obj, "workload_key")?,
            tenant_id: req_u64(obj, "tenant_id")?,
            profile_blob_id: req_str(obj, "profile_blob_id")?,
            hot_set_hint_blob_id: opt_str(obj, "hot_set_hint_blob_id")?,
            generation: req_u32(obj, "generation")?,
            lease_expires_ms: req_u64(obj, "lease_expires_ms")?,
        })
    }
}

/// Response for `DELETE /v1/profiles`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeleteProfileResponse {
    pub removed: bool,
}

impl DeleteProfileResponse {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "DeleteProfileResponse")?;
        Ok(Self {
            removed: req_bool(obj, "removed")?,
        })
    }
}

// ---------------------------------------------------------------------------
// Garbage Collection
// ---------------------------------------------------------------------------

/// Response for `POST /v1/gc/run`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GcReport {
    pub mark_start_ms: u64,
    pub root_count: u64,
    pub marked_count: u64,
    pub scanned_count: u64,
    pub deleted_count: u64,
    pub deleted_bytes: u64,
    pub skipped_fresh_count: u64,
    pub skipped_reserved_count: u64,
    pub skipped_version_race_count: u64,
    pub dangling_ref_count: u64,
}

impl GcReport {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "GcReport")?;
        Ok(Self {
            mark_start_ms: req_u64(obj, "mark_start_ms")?,
            root_count: req_u64(obj, "root_count")?,
            marked_count: req_u64(obj, "marked_count")?,
            scanned_count: req_u64(obj, "scanned_count")?,
            deleted_count: req_u64(obj, "deleted_count")?,
            deleted_bytes: req_u64(obj, "deleted_bytes")?,
            skipped_fresh_count: req_u64(obj, "skipped_fresh_count")?,
            skipped_reserved_count: req_u64(obj, "skipped_reserved_count")?,
            skipped_version_race_count: req_u64(obj, "skipped_version_race_count")?,
            dangling_ref_count: req_u64(obj, "dangling_ref_count")?,
        })
    }
}

/// Per-family error entry inside [`FamilyGcReport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FailedFamilyGc {
    pub family_id: u64,
    pub error: String,
}

impl FailedFamilyGc {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "FailedFamilyGc")?;
        Ok(Self {
            family_id: req_u64(obj, "family_id")?,
            error: req_str(obj, "error")?,
        })
    }
}

/// Response for `POST /v1/gc/families/run`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FamilyGcReport {
    pub dead_families_purged: u64,
    pub live_families_swept: u64,
    pub blobs_deleted: u64,
    pub bytes_deleted: u64,
    pub blobs_condemned_to_staging: u64,
    pub bytes_condemned_to_staging: u64,
    pub metadata_bytes_read: u64,
    pub index_blobs_read: u64,
    pub max_reclaim_lag_ms: u64,
    pub failed_families: Vec<FailedFamilyGc>,
}

impl FamilyGcReport {
    /// Parse this value from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = crate::json::parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = expect_object(val, "FamilyGcReport")?;
        let failed_arr = obj
            .get("failed_families")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                Error::Protocol("FamilyGcReport missing array field `failed_families`".into())
            })?;
        let mut failed_families = Vec::with_capacity(failed_arr.len());
        for item in failed_arr {
            failed_families.push(FailedFamilyGc::from_json_value(item)?);
        }
        Ok(Self {
            dead_families_purged: req_u64(obj, "dead_families_purged")?,
            live_families_swept: req_u64(obj, "live_families_swept")?,
            blobs_deleted: req_u64(obj, "blobs_deleted")?,
            bytes_deleted: req_u64(obj, "bytes_deleted")?,
            blobs_condemned_to_staging: req_u64(obj, "blobs_condemned_to_staging")?,
            bytes_condemned_to_staging: req_u64(obj, "bytes_condemned_to_staging")?,
            metadata_bytes_read: req_u64(obj, "metadata_bytes_read")?,
            index_blobs_read: req_u64(obj, "index_blobs_read")?,
            max_reclaim_lag_ms: req_u64(obj, "max_reclaim_lag_ms")?,
            failed_families,
        })
    }
}

// ---------------------------------------------------------------------------
// RegistryClient
// ---------------------------------------------------------------------------

/// HTTP/1.1 client for `rvisor-infra-registry`.
pub struct RegistryClient {
    http: HttpTransport,
}

impl RegistryClient {
    /// Construct a client targeting `base_url` (for example `"http://127.0.0.1:8080"`).
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let parsed = ParsedBaseUrl::parse(&base_url.into())?;
        let http = HttpTransport::new(
            parsed,
            None,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_REQUEST_TIMEOUT,
            true,
        )?;
        Ok(Self { http })
    }

    /// Construct a client from a [`ClientConfig`].
    pub fn from_config(config: ClientConfig) -> Result<Self> {
        let parsed = ParsedBaseUrl::parse(&config.base_url)?;
        let http = HttpTransport::new(
            parsed,
            config.api_key,
            config.connect_timeout,
            config.request_timeout,
            config.keep_alive,
        )?;
        Ok(Self { http })
    }

    /// Base URL configured for this client.
    pub fn base_url(&self) -> &str {
        self.http.base_url()
    }

    /// `GET /healthz` — returns the plain-text health response body (typically `"ok"`).
    pub fn healthz(&self) -> Result<String> {
        let path = "/healthz";
        let resp = self.http.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        Ok(resp.body_str()?.trim().to_owned())
    }

    // -- Templates ----------------------------------------------------------

    /// `POST /v1/templates/<name>` — publish or update a template manifest.
    pub fn publish_template(
        &self,
        name: &str,
        req: &PublishTemplateRequest,
    ) -> Result<TemplateEntry> {
        let name = validate_segment(name, "template_name")?;
        validate_template_request(req)?;
        let path = format!("/v1/templates/{name}");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TemplateEntry::from_json_value(&val)
    }

    /// `POST /v1/templates/<name>/upgrade` — advance a template to a newer schema epoch,
    /// pinning the previous current manifest automatically.
    pub fn upgrade_template(
        &self,
        name: &str,
        req: &PublishTemplateRequest,
    ) -> Result<TemplateEntry> {
        let name = validate_segment(name, "template_name")?;
        validate_template_request(req)?;
        let path = format!("/v1/templates/{name}/upgrade");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TemplateEntry::from_json_value(&val)
    }

    /// `POST /v1/templates/<name>/pin` — pin an additional schema-epoch manifest on a template
    /// without changing `current_manifest`.
    pub fn pin_template_manifest(
        &self,
        name: &str,
        req: &PublishTemplateRequest,
    ) -> Result<TemplateEntry> {
        let name = validate_segment(name, "template_name")?;
        validate_template_request(req)?;
        let path = format!("/v1/templates/{name}/pin");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TemplateEntry::from_json_value(&val)
    }

    /// `GET /v1/templates/<name>` — fetch the current template entry and pinned epochs.
    pub fn get_template(&self, name: &str) -> Result<TemplateEntry> {
        let name = validate_segment(name, "template_name")?;
        let path = format!("/v1/templates/{name}");
        let resp = self.http.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TemplateEntry::from_json_value(&val)
    }

    /// `GET /v1/templates/<name>?epoch=<u32>` — resolve a template at a specific schema epoch.
    pub fn resolve_template(&self, name: &str, epoch: u32) -> Result<TemplateResolution> {
        let name = validate_segment(name, "template_name")?;
        let path = format!("/v1/templates/{name}?epoch={epoch}");
        let resp = self.http.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TemplateResolution::from_json_value(&val)
    }

    /// `GET /v1/templates/<name>?min_epoch=<u32>&max_epoch=<u32>` — resolve the highest-epoch
    /// template manifest compatible with `[min_epoch, max_epoch]`.
    pub fn resolve_template_epoch_range(
        &self,
        name: &str,
        min_epoch: u32,
        max_epoch: u32,
    ) -> Result<TemplateResolution> {
        let name = validate_segment(name, "template_name")?;
        if min_epoch > max_epoch {
            return Err(Error::InvalidInput(format!(
                "min_epoch ({min_epoch}) must be <= max_epoch ({max_epoch})"
            )));
        }
        let path = format!("/v1/templates/{name}?min_epoch={min_epoch}&max_epoch={max_epoch}");
        let resp = self.http.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        TemplateResolution::from_json_value(&val)
    }

    /// `DELETE /v1/templates/<name>` — delete a template and all its pinned epochs.
    pub fn delete_template(&self, name: &str) -> Result<DeleteTemplateResponse> {
        let name = validate_segment(name, "template_name")?;
        let path = format!("/v1/templates/{name}");
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteTemplateResponse::from_json_value(&val)
    }

    /// `DELETE /v1/templates/<name>?epoch=<u32>` — retire a single pinned schema epoch.
    pub fn retire_template_epoch(
        &self,
        name: &str,
        epoch: u32,
    ) -> Result<RetireTemplateEpochResponse> {
        let name = validate_segment(name, "template_name")?;
        let path = format!("/v1/templates/{name}?epoch={epoch}");
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        RetireTemplateEpochResponse::from_json_value(&val)
    }

    // -- Warden Builds (M8 U6) ----------------------------------------------

    /// `GET /v1/builds` — list all registered warden builds.
    pub fn list_builds(&self) -> Result<BuildListResponse> {
        let path = "/v1/builds";
        let resp = self.http.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        BuildListResponse::from_json_value(&val)
    }

    /// `POST /v1/builds/<version>` — register or update a warden build entry.
    pub fn register_build(&self, version: &str, req: &RegisterBuildRequest) -> Result<BuildEntry> {
        let version = validate_segment(version, "build_version")?;
        validate_blob_id(&req.build_index, "build_index")?;
        if req.min_schema_epoch > req.max_schema_epoch {
            return Err(Error::InvalidInput(format!(
                "min_schema_epoch ({}) must be <= max_schema_epoch ({})",
                req.min_schema_epoch, req.max_schema_epoch
            )));
        }
        let path = format!("/v1/builds/{version}");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        BuildEntry::from_json_value(&val)
    }

    /// `GET /v1/builds/<version>` — fetch a registered warden build entry.
    pub fn get_build(&self, version: &str) -> Result<BuildEntry> {
        let version = validate_segment(version, "build_version")?;
        let path = format!("/v1/builds/{version}");
        let resp = self.http.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        BuildEntry::from_json_value(&val)
    }

    /// `POST /v1/builds/<version>/active` — toggle whether a warden build is active for GC pinning.
    pub fn set_build_active(&self, version: &str, active: bool) -> Result<BuildEntry> {
        let version = validate_segment(version, "build_version")?;
        let path = format!("/v1/builds/{version}/active");
        let mut obj = JsonObject::new();
        obj.insert("active".into(), JsonValue::from(active));
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        BuildEntry::from_json_value(&val)
    }

    /// `DELETE /v1/builds/<version>` — delete a warden build entry.
    pub fn delete_build(&self, version: &str) -> Result<DeleteBuildResponse> {
        let version = validate_segment(version, "build_version")?;
        let path = format!("/v1/builds/{version}");
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteBuildResponse::from_json_value(&val)
    }

    // -- Retained Snapshots -------------------------------------------------

    /// `POST /v1/snapshots/<id>` — register or update a retained snapshot.
    pub fn register_snapshot(
        &self,
        snapshot_id: &str,
        req: &RegisterSnapshotRequest,
    ) -> Result<RegistrySnapshot> {
        let id = validate_segment(snapshot_id, "snapshot_id")?;
        validate_blob_id(&req.manifest, "manifest")?;
        let path = format!("/v1/snapshots/{id}");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        RegistrySnapshot::from_json_value(&val)
    }

    /// `GET /v1/snapshots/<id>` — fetch a retained snapshot entry.
    pub fn get_snapshot(&self, snapshot_id: &str) -> Result<RegistrySnapshot> {
        let id = validate_segment(snapshot_id, "snapshot_id")?;
        let path = format!("/v1/snapshots/{id}");
        let resp = self.http.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        RegistrySnapshot::from_json_value(&val)
    }

    /// `DELETE /v1/snapshots/<id>` — delete a retained snapshot entry.
    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<DeleteSnapshotResponse> {
        let id = validate_segment(snapshot_id, "snapshot_id")?;
        let path = format!("/v1/snapshots/{id}");
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteSnapshotResponse::from_json_value(&val)
    }

    // -- Families -----------------------------------------------------------

    /// `POST /v1/families` — create a new snapshot family, optionally pinning `base_image`.
    pub fn create_family(&self, base_image: Option<&str>) -> Result<CreateFamilyResponse> {
        let path = "/v1/families";
        let mut obj = JsonObject::new();
        if let Some(base) = base_image {
            validate_blob_id(base, "base_image")?;
            obj.insert("base_image".into(), JsonValue::from(base));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        CreateFamilyResponse::from_json_value(&val)
    }

    /// `GET /v1/families` — list all snapshot families.
    pub fn list_families(&self) -> Result<FamilyListResponse> {
        let path = "/v1/families";
        let resp = self.http.request("GET", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FamilyListResponse::from_json_value(&val)
    }

    /// `POST /v1/families/<id>/snapshots` — register a pinned or leased snapshot in a family.
    pub fn register_family_snapshot(
        &self,
        family_id: u64,
        req: &RegisterFamilySnapshotRequest,
    ) -> Result<FamilySnapshotLease> {
        let family_id = validate_family_id(family_id)?;
        validate_blob_id(&req.snapshot_id, "snapshot_id")?;
        if !req.pinned && req.ttl_ms.is_none() {
            return Err(Error::InvalidInput(
                "ttl_ms is required when pinned is false".into(),
            ));
        }
        let path = format!("/v1/families/{family_id}/snapshots");
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("POST", &path, &headers, Some(payload.as_bytes()))?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FamilySnapshotLease::from_json_value(&val)
    }

    /// `DELETE /v1/families/<id>/snapshots/<blob_id>` — drop a snapshot from a family.
    pub fn drop_family_snapshot(
        &self,
        family_id: u64,
        snapshot_id: &str,
    ) -> Result<DropFamilySnapshotResponse> {
        let family_id = validate_family_id(family_id)?;
        let snapshot_id = validate_blob_id(snapshot_id, "snapshot_id")?;
        let encoded = percent_encode_component(snapshot_id);
        let path = format!("/v1/families/{family_id}/snapshots/{encoded}");
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DropFamilySnapshotResponse::from_json_value(&val)
    }

    /// `DELETE /v1/families/<id>/base_image` — clear a lost base image pin from a family.
    pub fn clear_family_base_image(&self, family_id: u64) -> Result<ClearBaseImageResponse> {
        let family_id = validate_family_id(family_id)?;
        let path = format!("/v1/families/{family_id}/base_image");
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ClearBaseImageResponse::from_json_value(&val)
    }

    // -- Working-Set Prefetch Profiles --------------------------------------

    /// `PUT /v1/profiles` — attach or update a tenant-isolated leased working-set profile hint.
    pub fn put_profile(&self, req: &PutProfileRequest) -> Result<ProfileHint> {
        validate_blob_id(&req.target_blob, "target_blob")?;
        validate_non_empty_no_ctrl(&req.workload_key, "workload_key")?;
        validate_blob_id(&req.profile_blob_id, "profile_blob_id")?;
        if let Some(ref hot) = req.hot_set_hint_blob_id {
            validate_blob_id(hot, "hot_set_hint_blob_id")?;
        }
        let path = "/v1/profiles";
        let payload = req.to_json_value().to_json_string();
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http
            .request("PUT", path, &headers, Some(payload.as_bytes()))?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ProfileHint::from_json_value(&val)
    }

    /// `GET /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>` — look up a profile hint.
    pub fn get_profile(
        &self,
        target_blob: &str,
        workload_key: &str,
        tenant_id: u64,
    ) -> Result<ProfileHint> {
        let path = profile_query_path(target_blob, workload_key, tenant_id)?;
        let resp = self.http.request("GET", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ProfileHint::from_json_value(&val)
    }

    /// `DELETE /v1/profiles?target_blob=<hex>&workload_key=<str>&tenant_id=<u64>` — remove a profile hint.
    pub fn delete_profile(
        &self,
        target_blob: &str,
        workload_key: &str,
        tenant_id: u64,
    ) -> Result<DeleteProfileResponse> {
        let path = profile_query_path(target_blob, workload_key, tenant_id)?;
        let resp = self.http.request("DELETE", &path, &[], None)?;
        ensure_success(&path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteProfileResponse::from_json_value(&val)
    }

    // -- Garbage Collection -------------------------------------------------

    /// `POST /v1/gc/run` — trigger a global mark-and-sweep garbage collection pass.
    pub fn run_gc(&self) -> Result<GcReport> {
        let path = "/v1/gc/run";
        let resp = self.http.request("POST", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        GcReport::from_json_value(&val)
    }

    /// `POST /v1/gc/families/run` — trigger a family-scoped garbage collection pass.
    pub fn run_family_gc(&self) -> Result<FamilyGcReport> {
        let path = "/v1/gc/families/run";
        let resp = self.http.request("POST", path, &[], None)?;
        ensure_success(path, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FamilyGcReport::from_json_value(&val)
    }
}

fn profile_query_path(target_blob: &str, workload_key: &str, tenant_id: u64) -> Result<String> {
    let target_blob = validate_blob_id(target_blob, "target_blob")?;
    let workload_key = validate_non_empty_no_ctrl(workload_key, "workload_key")?;
    Ok(format!(
        "/v1/profiles?target_blob={}&workload_key={}&tenant_id={tenant_id}",
        percent_encode_component(target_blob),
        percent_encode_component(workload_key),
    ))
}

// ---------------------------------------------------------------------------
// JSON & HTTP error helpers
// ---------------------------------------------------------------------------

fn ensure_success(path: &str, resp: &HttpResponse, ok_statuses: &[u16]) -> Result<()> {
    if ok_statuses.contains(&resp.status) {
        return Ok(());
    }

    let raw_body = String::from_utf8_lossy(&resp.body).trim().to_owned();
    let (error_code, message) = extract_error_fields(&raw_body);

    match resp.status {
        404 => Err(Error::NotFound {
            path: path.to_owned(),
            message,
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

fn extract_error_fields(body: &str) -> (Option<String>, String) {
    if body.starts_with('{')
        && let Ok(val) = parse_json(body)
        && let Some(obj) = val.as_object()
    {
        let code = obj
            .get("error")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let msg = obj
            .get("message")
            .or_else(|| obj.get("detail"))
            .or_else(|| obj.get("error"))
            .and_then(JsonValue::as_str)
            .unwrap_or(body)
            .to_owned();
        return (code, msg);
    }
    (None, body.to_owned())
}

fn expect_object<'a>(val: &'a JsonValue, label: &str) -> Result<&'a JsonObject> {
    val.as_object()
        .ok_or_else(|| Error::Protocol(format!("expected JSON object for {label}")))
}

fn req_str(obj: &JsonObject, key: &str) -> Result<String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::Protocol(format!("missing string field `{key}`")))
}

fn opt_str(obj: &JsonObject, key: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Error::Protocol(format!(
            "field `{key}` must be a string or null"
        ))),
    }
}

fn req_bool(obj: &JsonObject, key: &str) -> Result<bool> {
    obj.get(key)
        .and_then(JsonValue::as_bool)
        .ok_or_else(|| Error::Protocol(format!("missing boolean field `{key}`")))
}

fn req_u64(obj: &JsonObject, key: &str) -> Result<u64> {
    obj.get(key)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol(format!("missing unsigned integer field `{key}`")))
}

fn opt_u64(obj: &JsonObject, key: &str) -> Result<Option<u64>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| Error::Protocol(format!("field `{key}` must be u64 or null"))),
    }
}

fn req_u32(obj: &JsonObject, key: &str) -> Result<u32> {
    let raw = req_u64(obj, key)?;
    u32::try_from(raw)
        .map_err(|_| Error::Protocol(format!("field `{key}` exceeds u32 range: {raw}")))
}

fn opt_u32(obj: &JsonObject, key: &str) -> Result<Option<u32>> {
    match opt_u64(obj, key)? {
        None => Ok(None),
        Some(raw) => u32::try_from(raw)
            .map(Some)
            .map_err(|_| Error::Protocol(format!("field `{key}` exceeds u32 range: {raw}"))),
    }
}
