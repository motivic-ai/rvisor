//! JSON parsing for `"mounts"` (map form) and `"bucket_mounts"` (array form) on
//! `POST /v1/sandboxes`.

use std::collections::BTreeSet;

use crate::json::{JsonObject, JsonValue};

use super::{ApiCloudBucketMount, MAX_BUCKET_MOUNTS_PER_SANDBOX};

fn get_non_null<'a>(obj: &'a JsonObject, key: &str) -> Option<&'a JsonValue> {
    obj.get(key).filter(|v| !v.is_null())
}

/// Parse optional `"mounts"` or `"bucket_mounts"` from a `POST /v1/sandboxes` JSON body.
///
/// Accepts either:
/// - `"mounts": { "/data": { "type": "cloud_bucket", "uri": "s3://...", "secret": "...", "read_only": true, ... } }`
/// - `"bucket_mounts": [ { "mount_path": "/data", "uri": "s3://...", "secret_name": "...", "read_only": true, ... } ]`
pub(crate) fn parse_bucket_mounts_from_create(
    obj: &JsonObject,
) -> Result<Vec<ApiCloudBucketMount>, String> {
    let mounts_val = get_non_null(obj, "mounts");
    let list_val = get_non_null(obj, "bucket_mounts");

    if mounts_val.is_some() && list_val.is_some() {
        return Err("cannot specify both `mounts` and `bucket_mounts`".to_owned());
    }

    let parsed = if let Some(val) = mounts_val {
        parse_mounts_map(val)?
    } else if let Some(val) = list_val {
        parse_bucket_mounts_array(val)?
    } else {
        return Ok(Vec::new());
    };

    if parsed.len() > MAX_BUCKET_MOUNTS_PER_SANDBOX {
        return Err(format!(
            "sandbox specifies {} bucket mounts, exceeding maximum {MAX_BUCKET_MOUNTS_PER_SANDBOX}",
            parsed.len()
        ));
    }

    let mut seen_paths = BTreeSet::new();
    for mount in &parsed {
        if !seen_paths.insert(mount.mount_path.as_str()) {
            return Err(format!(
                "duplicate bucket mount path {:?}",
                mount.mount_path
            ));
        }
    }

    Ok(parsed)
}

fn parse_mounts_map(val: &JsonValue) -> Result<Vec<ApiCloudBucketMount>, String> {
    let map = val.as_object().ok_or_else(|| {
        "`mounts` must be a JSON object mapping mount paths to descriptors".to_owned()
    })?;
    if map.len() > MAX_BUCKET_MOUNTS_PER_SANDBOX {
        return Err(format!(
            "`mounts` has {} entries, exceeding maximum {MAX_BUCKET_MOUNTS_PER_SANDBOX}",
            map.len()
        ));
    }

    let mut out = Vec::with_capacity(map.len());
    for (mount_path, desc_val) in map {
        let desc = desc_val
            .as_object()
            .ok_or_else(|| format!("`mounts[{mount_path:?}]` must be a JSON object"))?;
        for key in desc.keys() {
            if !matches!(
                key.as_str(),
                "type" | "uri" | "read_only" | "secret" | "secret_name" | "endpoint" | "region"
            ) {
                return Err(format!("unknown field `{key}` in `mounts[{mount_path:?}]`"));
            }
        }
        out.push(parse_mount_descriptor(mount_path, desc)?);
    }
    Ok(out)
}

fn parse_bucket_mounts_array(val: &JsonValue) -> Result<Vec<ApiCloudBucketMount>, String> {
    let items = val
        .as_array()
        .ok_or_else(|| "`bucket_mounts` must be a JSON array of mount objects".to_owned())?;
    if items.len() > MAX_BUCKET_MOUNTS_PER_SANDBOX {
        return Err(format!(
            "`bucket_mounts` has {} entries, exceeding maximum {MAX_BUCKET_MOUNTS_PER_SANDBOX}",
            items.len()
        ));
    }

    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let desc = item
            .as_object()
            .ok_or_else(|| format!("`bucket_mounts[{idx}]` must be a JSON object"))?;
        for key in desc.keys() {
            if !matches!(
                key.as_str(),
                "type"
                    | "mount_path"
                    | "uri"
                    | "read_only"
                    | "secret"
                    | "secret_name"
                    | "endpoint"
                    | "region"
            ) {
                return Err(format!("unknown field `{key}` in `bucket_mounts[{idx}]`"));
            }
        }
        let mount_path = get_non_null(desc, "mount_path")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("`bucket_mounts[{idx}].mount_path` must be a string"))?;
        out.push(parse_mount_descriptor(mount_path, desc)?);
    }
    Ok(out)
}

fn parse_mount_descriptor(
    mount_path: &str,
    desc: &JsonObject,
) -> Result<ApiCloudBucketMount, String> {
    if let Some(ty_val) = get_non_null(desc, "type") {
        let ty = ty_val
            .as_str()
            .ok_or_else(|| "bucket mount `type` must be a string".to_owned())?;
        if ty != "cloud_bucket" {
            return Err(format!(
                "unsupported mount `type` {ty:?}: expected \"cloud_bucket\""
            ));
        }
    }

    let uri = get_non_null(desc, "uri")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "bucket mount `uri` is required and must be a string".to_owned())?;

    let read_only = match get_non_null(desc, "read_only") {
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "bucket mount `read_only` must be a boolean".to_owned())?,
        None => true,
    };

    let secret_short = get_non_null(desc, "secret");
    let secret_long = get_non_null(desc, "secret_name");
    if secret_short.is_some() && secret_long.is_some() {
        return Err("bucket mount cannot specify both `secret` and `secret_name`".to_owned());
    }
    let secret_name = match secret_short.or(secret_long) {
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "bucket mount `secret` must be a string".to_owned())?,
        ),
        None => None,
    };

    let endpoint = match get_non_null(desc, "endpoint") {
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "bucket mount `endpoint` must be a string".to_owned())?,
        ),
        None => None,
    };

    let region = match get_non_null(desc, "region") {
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| "bucket mount `region` must be a string".to_owned())?,
        ),
        None => None,
    };

    ApiCloudBucketMount::from_raw(mount_path, uri, read_only, secret_name, endpoint, region)
}
