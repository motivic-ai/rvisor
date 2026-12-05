//! Request parsing, validation, and JSON response rendering for tenant-scoped
//! Named Images (`/v1/images/*`) and Named Snapshots (`/v1/snapshots/*`).

use std::collections::BTreeMap;

use rvisor_blob::{BlobClass, BlobId, BlobTag, HashAlgorithm};
use rvisor_common::id::{ID_PREFIX_IMAGE, ID_PREFIX_SNAP, validate_opaque_id};
use rvisor_infra_registry::{NamedImageEntry, NamedSnapshotEntry};
use rvisor_protocol::ProjectId;

use crate::http::HttpResponse;
use crate::image_builds::format_image_id;
use crate::json::{JsonObject, JsonValue};
use crate::routes::{format_snapshot_id, get_non_null, parse_job_id};
use crate::spec::parse_blob_id_hex;

pub(crate) const MAX_OBJECT_NAME_LEN: usize = 128;
pub(crate) const MAX_DESCRIPTION_LEN: usize = 1024;
pub(crate) const MAX_LABELS: usize = 64;
pub(crate) const MAX_LABEL_KEY_LEN: usize = 128;
pub(crate) const MAX_LABEL_VALUE_LEN: usize = 1024;

/// Reserved label keys used to persist optional named-snapshot metadata through
/// [`NamedSnapshotEntry::labels`] without colliding with caller-supplied labels.
pub(crate) const META_LABEL_DESCRIPTION: &str = "__rvisor.description";
pub(crate) const META_LABEL_SOURCE_JOB_ID: &str = "__rvisor.source_job_id";

const ALLOWED_PUT_IMAGE_KEYS: &[&str] = &[
    "image_id",
    "image_blob",
    "description",
    "labels",
    "tenant_id",
];

const ALLOWED_PUT_SNAPSHOT_KEYS: &[&str] = &[
    "snapshot_id",
    "manifest_blob",
    "manifest",
    "source_job_id",
    "ttl_ms",
    "expires_unix_ms",
    "expires_at_unix_ms",
    "description",
    "labels",
    "tenant_id",
];

/// Validate a tenant-scoped named image or named snapshot identifier.
///
/// Mirrors `rvisor-infra-registry`: 1..=128 ASCII bytes, starting with an ASCII
/// alphanumeric character, containing only `[A-Za-z0-9._-]`, and never containing `".."`.
pub(crate) fn validate_named_object_name(name: &str, kind: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{kind} name must not be empty"));
    }
    if name.len() > MAX_OBJECT_NAME_LEN {
        return Err(format!(
            "{kind} name exceeds maximum length of {MAX_OBJECT_NAME_LEN} bytes"
        ));
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(format!(
            "{kind} name must start with an ASCII alphanumeric character"
        ));
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "{kind} name may only contain ASCII alphanumerics, `.`, `_`, and `-`"
        ));
    }
    if name.contains("..") {
        return Err(format!("{kind} name must not contain `..`"));
    }
    Ok(())
}

/// Image reference parsed from `PUT /v1/images/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ImageRefInput {
    OpaqueId(String),
    Blob(BlobId),
}

/// Parsed body for `PUT /v1/images/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PutNamedImageInput {
    pub(crate) image_ref: ImageRefInput,
    pub(crate) description: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) tenant_id: Option<ProjectId>,
}

/// Snapshot reference parsed from `PUT /v1/snapshots/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SnapshotRefInput {
    /// Opaque `snap-*` ID resolved from the API's snapshot map (with optional explicit blob).
    OpaqueId {
        snapshot_id: String,
        manifest: Option<BlobId>,
    },
    /// Explicit index `BlobId` (derives canonical `snap-*` ID from its digest).
    Blob(BlobId),
}

/// Optional expiry specification parsed from `PUT /v1/snapshots/<name>`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SnapshotExpiryInput {
    TtlMs(u64),
    ExpiresAtUnixMs(u64),
}

/// Parsed body for `PUT /v1/snapshots/<name>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PutNamedSnapshotInput {
    pub(crate) snapshot_ref: SnapshotRefInput,
    pub(crate) source_job_id: Option<String>,
    pub(crate) expiry: Option<SnapshotExpiryInput>,
    pub(crate) description: Option<String>,
    pub(crate) labels: BTreeMap<String, String>,
    pub(crate) tenant_id: Option<ProjectId>,
}

pub(crate) fn parse_put_named_image(obj: &JsonObject) -> Result<PutNamedImageInput, String> {
    for key in obj.keys() {
        if !ALLOWED_PUT_IMAGE_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown field `{key}`"));
        }
    }

    let image_id_val = get_non_null(obj, "image_id");
    let image_blob_val = get_non_null(obj, "image_blob");
    let image_ref = match (image_id_val, image_blob_val) {
        (Some(_), Some(_)) => {
            return Err("specify only one of `image_id` or `image_blob`".to_owned());
        }
        (None, None) => {
            return Err("missing required field `image_id` or `image_blob`".to_owned());
        }
        (Some(val), None) => {
            let raw = val
                .as_str()
                .ok_or_else(|| "`image_id` must be a string".to_owned())?
                .trim();
            if validate_opaque_id(ID_PREFIX_IMAGE, raw).is_ok() {
                ImageRefInput::OpaqueId(raw.to_owned())
            } else if let Some(blob) = parse_blob_id_hex(raw) {
                validate_index_blob(blob, "image_id")?;
                ImageRefInput::Blob(blob)
            } else {
                return Err(
                    "`image_id` must be a valid `image-*` ID or 66-hex index blob ID".to_owned(),
                );
            }
        }
        (None, Some(val)) => {
            let raw = val
                .as_str()
                .ok_or_else(|| "`image_blob` must be a 66-hex index blob ID string".to_owned())?
                .trim();
            let blob = parse_blob_id_hex(raw).ok_or_else(|| {
                "`image_blob` must be a 66-hex blob ID (tag byte + digest)".to_owned()
            })?;
            validate_index_blob(blob, "image_blob")?;
            ImageRefInput::Blob(blob)
        }
    };

    let description = parse_opt_description(obj)?;
    let labels = parse_opt_labels(obj)?;
    let tenant_id = parse_opt_tenant_id(obj)?;

    Ok(PutNamedImageInput {
        image_ref,
        description,
        labels,
        tenant_id,
    })
}

pub(crate) fn parse_put_named_snapshot(obj: &JsonObject) -> Result<PutNamedSnapshotInput, String> {
    for key in obj.keys() {
        if !ALLOWED_PUT_SNAPSHOT_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown field `{key}`"));
        }
    }

    let snap_id_val = get_non_null(obj, "snapshot_id");
    let manifest_blob_val = get_non_null(obj, "manifest_blob");
    let manifest_val = get_non_null(obj, "manifest");
    if manifest_blob_val.is_some() && manifest_val.is_some() {
        return Err("specify only one of `manifest_blob` or `manifest`".to_owned());
    }
    let explicit_manifest = match manifest_blob_val.or(manifest_val) {
        Some(val) => {
            let raw = val
                .as_str()
                .ok_or_else(|| "`manifest_blob` must be a 66-hex index blob ID string".to_owned())?
                .trim();
            let blob = parse_blob_id_hex(raw).ok_or_else(|| {
                "`manifest_blob` must be a 66-hex blob ID (tag byte + digest)".to_owned()
            })?;
            validate_index_blob(blob, "manifest_blob")?;
            Some(blob)
        }
        None => None,
    };

    let snapshot_ref = match (snap_id_val, explicit_manifest) {
        (Some(val), opt_manifest) => {
            let raw = val
                .as_str()
                .ok_or_else(|| "`snapshot_id` must be a string".to_owned())?
                .trim();
            if validate_opaque_id(ID_PREFIX_SNAP, raw).is_ok() {
                SnapshotRefInput::OpaqueId {
                    snapshot_id: raw.to_owned(),
                    manifest: opt_manifest,
                }
            } else if let Some(blob) = parse_blob_id_hex(raw) {
                if opt_manifest.is_some() {
                    return Err(
                        "do not pass both a hex `snapshot_id` and `manifest_blob`".to_owned()
                    );
                }
                validate_index_blob(blob, "snapshot_id")?;
                SnapshotRefInput::Blob(blob)
            } else {
                return Err(
                    "`snapshot_id` must be a valid `snap-*` ID or 66-hex index blob ID".to_owned(),
                );
            }
        }
        (None, Some(blob)) => SnapshotRefInput::Blob(blob),
        (None, None) => {
            return Err("missing required field `snapshot_id` or `manifest_blob`".to_owned());
        }
    };

    let source_job_id = match get_non_null(obj, "source_job_id") {
        Some(val) => {
            let raw = val
                .as_str()
                .ok_or_else(|| "`source_job_id` must be a string".to_owned())?
                .trim();
            let parsed = parse_job_id(raw).map_err(|e| format!("invalid `source_job_id`: {e}"))?;
            Some(parsed.to_string())
        }
        None => None,
    };

    let ttl_val = get_non_null(obj, "ttl_ms");
    let exp_val = get_non_null(obj, "expires_unix_ms");
    let exp_at_val = get_non_null(obj, "expires_at_unix_ms");
    if exp_val.is_some() && exp_at_val.is_some() {
        return Err("specify only one of `expires_unix_ms` or `expires_at_unix_ms`".to_owned());
    }
    let abs_exp_val = exp_val.or(exp_at_val);
    let expiry = match (ttl_val, abs_exp_val) {
        (Some(_), Some(_)) => {
            return Err("specify only one of `ttl_ms` or `expires_unix_ms`".to_owned());
        }
        (Some(val), None) => {
            let ttl = val
                .as_u64()
                .ok_or_else(|| "`ttl_ms` must be a positive unsigned integer".to_owned())?;
            if ttl == 0 {
                return Err("`ttl_ms` must be greater than 0".to_owned());
            }
            Some(SnapshotExpiryInput::TtlMs(ttl))
        }
        (None, Some(val)) => {
            let exp = val
                .as_u64()
                .ok_or_else(|| "`expires_unix_ms` must be an unsigned integer".to_owned())?;
            Some(SnapshotExpiryInput::ExpiresAtUnixMs(exp))
        }
        (None, None) => None,
    };

    let description = parse_opt_description(obj)?;
    let labels = parse_opt_labels(obj)?;
    let tenant_id = parse_opt_tenant_id(obj)?;

    // Ensure room for reserved metadata labels if present.
    let meta_count = usize::from(description.is_some()) + usize::from(source_job_id.is_some());
    if labels.len() + meta_count > MAX_LABELS {
        return Err(format!(
            "`labels` exceeds maximum allowed count of {}",
            MAX_LABELS - meta_count
        ));
    }

    Ok(PutNamedSnapshotInput {
        snapshot_ref,
        source_job_id,
        expiry,
        description,
        labels,
        tenant_id,
    })
}

pub(crate) fn index_blob_from_digest(digest: [u8; 32]) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest,
    )
}

fn validate_index_blob(blob: BlobId, field: &str) -> Result<(), String> {
    if blob.is_zero() {
        return Err(format!("`{field}` must not be a zero blob ID"));
    }
    if blob.tag.algorithm().is_err() {
        return Err(format!("`{field}` has an unsupported hash algorithm tag"));
    }
    if blob.tag.class() != BlobClass::Index {
        return Err(format!("`{field}` must be an index blob"));
    }
    Ok(())
}

fn parse_opt_description(obj: &JsonObject) -> Result<Option<String>, String> {
    let Some(val) = get_non_null(obj, "description") else {
        return Ok(None);
    };
    let s = val
        .as_str()
        .ok_or_else(|| "`description` must be a string".to_owned())?;
    if s.len() > MAX_DESCRIPTION_LEN {
        return Err(format!(
            "`description` exceeds maximum length of {MAX_DESCRIPTION_LEN} bytes"
        ));
    }
    if s.contains('\0') {
        return Err("`description` must not contain NUL bytes".to_owned());
    }
    Ok(Some(s.to_owned()))
}

fn parse_opt_labels(obj: &JsonObject) -> Result<BTreeMap<String, String>, String> {
    let Some(val) = get_non_null(obj, "labels") else {
        return Ok(BTreeMap::new());
    };
    let map = val
        .as_object()
        .ok_or_else(|| "`labels` must be a JSON object of strings".to_owned())?;
    if map.len() > MAX_LABELS {
        return Err(format!(
            "`labels` has {} entries, exceeding maximum {MAX_LABELS}",
            map.len()
        ));
    }
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if k.is_empty() || k.len() > MAX_LABEL_KEY_LEN || k.contains('\0') {
            return Err(format!(
                "`labels` key `{k}` must be 1..={MAX_LABEL_KEY_LEN} bytes without NUL bytes"
            ));
        }
        if k == META_LABEL_DESCRIPTION || k == META_LABEL_SOURCE_JOB_ID {
            return Err(format!("`labels` key `{k}` is reserved"));
        }
        let s = v
            .as_str()
            .ok_or_else(|| format!("`labels.{k}` must be a string"))?;
        if s.len() > MAX_LABEL_VALUE_LEN || s.contains('\0') {
            return Err(format!(
                "`labels.{k}` exceeds maximum length of {MAX_LABEL_VALUE_LEN} bytes or contains NUL"
            ));
        }
        out.insert(k.clone(), s.to_owned());
    }
    Ok(out)
}

fn parse_opt_tenant_id(obj: &JsonObject) -> Result<Option<ProjectId>, String> {
    let Some(val) = get_non_null(obj, "tenant_id") else {
        return Ok(None);
    };
    val.as_u64()
        .map(Some)
        .ok_or_else(|| "`tenant_id` must be an unsigned 64-bit integer".to_owned())
}

pub(crate) fn render_named_image(entry: &NamedImageEntry) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(entry.name.as_str()));
    obj.insert(
        "image_id".into(),
        JsonValue::from(format_image_id(&entry.image_blob)),
    );
    if let Some(ref desc) = entry.description {
        obj.insert("description".into(), JsonValue::from(desc.as_str()));
    }
    let mut labels_obj = JsonObject::new();
    for (k, v) in &entry.labels {
        labels_obj.insert(k.clone(), JsonValue::from(v.as_str()));
    }
    obj.insert("labels".into(), JsonValue::Object(labels_obj));
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(entry.created_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(entry.updated_unix_ms),
    );
    JsonValue::Object(obj)
}

pub(crate) fn render_named_image_list(entries: &[NamedImageEntry]) -> JsonValue {
    let items = entries.iter().map(render_named_image).collect();
    let mut obj = JsonObject::new();
    obj.insert("images".into(), JsonValue::Array(items));
    JsonValue::Object(obj)
}

pub(crate) fn render_named_snapshot(entry: &NamedSnapshotEntry) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("name".into(), JsonValue::from(entry.name.as_str()));
    let snap_id = entry
        .snapshot_id
        .clone()
        .unwrap_or_else(|| format_snapshot_id(&entry.manifest.digest));
    obj.insert("snapshot_id".into(), JsonValue::from(snap_id));
    if let Some(source_job_id) = entry.labels.get(META_LABEL_SOURCE_JOB_ID) {
        obj.insert(
            "source_job_id".into(),
            JsonValue::from(source_job_id.as_str()),
        );
    }
    if let Some(description) = entry.labels.get(META_LABEL_DESCRIPTION) {
        obj.insert("description".into(), JsonValue::from(description.as_str()));
    }
    let mut labels_obj = JsonObject::new();
    for (k, v) in &entry.labels {
        if k == META_LABEL_DESCRIPTION || k == META_LABEL_SOURCE_JOB_ID {
            continue;
        }
        labels_obj.insert(k.clone(), JsonValue::from(v.as_str()));
    }
    obj.insert("labels".into(), JsonValue::Object(labels_obj));
    obj.insert(
        "created_at_unix_ms".into(),
        JsonValue::from(entry.created_unix_ms),
    );
    obj.insert(
        "updated_at_unix_ms".into(),
        JsonValue::from(entry.updated_unix_ms),
    );
    if let Some(expires_at) = entry.expires_unix_ms {
        obj.insert("expires_at_unix_ms".into(), JsonValue::from(expires_at));
    }
    JsonValue::Object(obj)
}

pub(crate) fn render_named_snapshot_list(entries: &[NamedSnapshotEntry]) -> JsonValue {
    let items = entries.iter().map(render_named_snapshot).collect();
    let mut obj = JsonObject::new();
    obj.insert("snapshots".into(), JsonValue::Array(items));
    JsonValue::Object(obj)
}

pub(crate) fn deleted_named_response(name: &str) -> HttpResponse {
    let mut obj = JsonObject::new();
    obj.insert("deleted".into(), JsonValue::from(true));
    obj.insert("name".into(), JsonValue::from(name));
    HttpResponse::json(200, "OK", &JsonValue::Object(obj))
}
