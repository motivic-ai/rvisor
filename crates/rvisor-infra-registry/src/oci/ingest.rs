//! OCI manifest ingestion into `rvisor-blob` (`RVIM`), `ManifestRegistry` named-image binding,
//! and lazy EROFS / ext4 disk image caching.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use rvisor_blob::{BlobId, BlobStore, hash_data, hex_encode};
use rvisor_common::json::{Map as JsonMap, Value as JsonValue, parse_slice as parse_json_slice};
use rvisor_image::IngestOptions;
use rvisor_image::vivid_disk::{
    RootDiskOptions, RootDiskWriter, RootLower, RootLowerCacheOptions, build_root_disk,
    ensure_root_lower_with_options, root_disk_key,
};
use rvisor_protocol::ProjectId;
use sha2::{Digest, Sha256};

use crate::state::{NamedImageEntry, validate_object_name};

use super::{
    OciError, OciErrorCode, OciManifestRecord, OciRegistry, format_sha256_digest,
    parse_sha256_digest, validate_tag,
};

#[cfg(test)]
#[path = "ingest_test.rs"]
mod tests;

/// OCI Image Manifest v1 media type.
pub const MEDIA_TYPE_OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
/// Docker Distribution Schema 2 Image Manifest media type.
pub const MEDIA_TYPE_DOCKER_MANIFEST_V2: &str =
    "application/vnd.docker.distribution.manifest.v2+json";
/// OCI Image Index v1 media type.
pub const MEDIA_TYPE_OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
/// Docker Distribution Manifest List v2 media type.
pub const MEDIA_TYPE_DOCKER_MANIFEST_LIST_V2: &str =
    "application/vnd.docker.distribution.manifest.list.v2+json";

const MAX_NAMED_IMAGE_LEN: usize = 128;

/// Outcome of ingesting an OCI manifest or image index into [`OciRegistry`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OciIngestOutcome {
    pub manifest_digest: String,
    pub media_type: String,
    pub manifest_blob_id: BlobId,
    pub size: u64,
    pub image_blob_id: Option<BlobId>,
    pub named_image_name: Option<String>,
}

/// Normalize an OCI `(repo, tag)` pair into a deterministic `ManifestRegistry` named-image key
/// that always satisfies `validate_object_name`:
///
/// - Path separators `'/'` in `repo` are replaced with `"--"`.
/// - `repo` and `tag` are joined with `"__"`.
/// - Any `".."` sequence is rewritten to `"._"` so traversal checks never reject valid OCI tags.
/// - If the result does not start with an ASCII alphanumeric character, `'i'` is prepended.
/// - If the normalized name exceeds 128 bytes, it is truncated to 111 bytes and suffixed with
///   `-<16-hex>` derived from `SHA-256("<repo>:<tag>")`.
pub fn oci_named_image_name(repo: &str, tag: &str) -> String {
    let mut raw = format!("{}__{}", repo.replace('/', "--"), tag);
    while raw.contains("..") {
        raw = raw.replace("..", "._");
    }
    let mut cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !cleaned
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
    {
        cleaned.insert(0, 'i');
    }
    if cleaned.len() > MAX_NAMED_IMAGE_LEN {
        let mut h = Sha256::new();
        h.update(repo.as_bytes());
        h.update(b":");
        h.update(tag.as_bytes());
        let digest = h.finalize();
        let suffix = hex_encode(&digest[..8]);
        let mut prefix = cleaned[..MAX_NAMED_IMAGE_LEN - 1 - suffix.len()].to_owned();
        while prefix.ends_with('.') {
            prefix.pop();
        }
        cleaned = format!("{prefix}-{suffix}");
    }
    debug_assert!(validate_object_name(&cleaned, "image name").is_ok());
    cleaned
}

/// Lazy on-disk cache for read-only EROFS lower images and sparse ext4 root disks derived from
/// ingested `rvisor-image` `ImageIndex` blobs.
pub struct OciDiskCache {
    erofs_dir: PathBuf,
    ext4_dir: PathBuf,
    work_dir: PathBuf,
    max_bytes: Option<u64>,
    ext4_lock: Mutex<()>,
}

impl OciDiskCache {
    /// Initialize an [`OciDiskCache`] under `cache_dir` with an optional EROFS eviction budget.
    pub fn new(cache_dir: PathBuf, max_bytes: Option<u64>) -> Result<Self, OciError> {
        let erofs_dir = cache_dir.join("erofs");
        let ext4_dir = cache_dir.join("ext4");
        let work_dir = cache_dir.join("work");
        for dir in [&cache_dir, &erofs_dir, &ext4_dir, &work_dir] {
            fs::create_dir_all(dir).map_err(|err| {
                OciError::new(
                    OciErrorCode::Internal,
                    format!("failed to create OCI disk cache directory: {err}"),
                )
            })?;
        }
        Ok(Self {
            erofs_dir,
            ext4_dir,
            work_dir,
            max_bytes,
            ext4_lock: Mutex::new(()),
        })
    }

    /// Lazily build or return the cached read-only EROFS lower image for `image_id`.
    pub fn ensure_erofs_lower(
        &self,
        store: &dyn BlobStore,
        image_id: &BlobId,
    ) -> Result<RootLower, OciError> {
        ensure_root_lower_with_options(
            store,
            image_id,
            &self.erofs_dir,
            RootLowerCacheOptions {
                max_bytes: self.max_bytes,
            },
        )
        .map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to ensure EROFS lower image: {err}"),
            )
        })
    }

    /// Lazily build or return the cached sparse ext4 root disk image of `size_bytes` for `image_id`.
    pub fn ensure_ext4_disk(
        &self,
        store: &dyn BlobStore,
        image_id: &BlobId,
        size_bytes: u64,
    ) -> Result<PathBuf, OciError> {
        let mut opts = RootDiskOptions::new(size_bytes, self.work_dir.clone());
        opts.writer = RootDiskWriter::Native;

        let key = root_disk_key(image_id, &opts);
        let out_path = self.ext4_dir.join(format!("{}.ext4", hex_encode(&key)));

        let _guard = self.ext4_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(meta) = fs::metadata(&out_path)
            && meta.is_file()
            && meta.len() == size_bytes
        {
            return Ok(out_path);
        }

        build_root_disk(store, image_id, &opts, &out_path).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to build ext4 root disk image: {err}"),
            )
        })?;
        Ok(out_path)
    }
}

/// Validate, store, and ingest an OCI manifest or image index pushed to
/// `PUT /v2/<repo>/manifests/<reference>`.
pub(crate) fn put_and_ingest_manifest(
    registry: &OciRegistry,
    tenant_id: ProjectId,
    repo: &str,
    reference: &str,
    content_type: Option<&str>,
    manifest_bytes: &[u8],
) -> Result<OciIngestOutcome, OciError> {
    if manifest_bytes.is_empty() {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "manifest body must not be empty",
        ));
    }
    if manifest_bytes.len() > registry.max_manifest_bytes {
        return Err(OciError::new(
            OciErrorCode::PayloadTooLarge,
            format!(
                "manifest exceeds maximum size of {} bytes",
                registry.max_manifest_bytes
            ),
        ));
    }

    let is_digest_ref = reference.starts_with("sha256:");
    let expected_ref_digest = if is_digest_ref {
        Some(parse_sha256_digest(reference)?)
    } else {
        validate_tag(reference)?;
        None
    };

    let mut hasher = Sha256::new();
    hasher.update(manifest_bytes);
    let actual_digest_bytes: [u8; 32] = hasher.finalize().into();
    let manifest_digest = format_sha256_digest(&actual_digest_bytes);

    if let Some(expected) = expected_ref_digest
        && expected != actual_digest_bytes
    {
        return Err(OciError::new(
            OciErrorCode::DigestInvalid,
            format!("manifest digest {manifest_digest} does not match reference {reference}"),
        ));
    }

    let parsed = parse_json_slice(manifest_bytes, registry.max_manifest_bytes).map_err(|err| {
        OciError::new(
            OciErrorCode::ManifestInvalid,
            format!("invalid manifest JSON: {err}"),
        )
    })?;
    let JsonValue::Object(obj) = parsed else {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "manifest JSON root must be an object",
        ));
    };

    let media_type = resolve_manifest_media_type(&obj, content_type)?;
    let is_index = is_index_media_type(&media_type, &obj);

    let (image_blob_id, config_digest, layer_digests) = if is_index {
        let img = verify_and_resolve_index(registry, tenant_id, repo, &obj)?;
        (img, None, Vec::new())
    } else {
        let (cfg_digest, layers, cfg_blob_id, layer_blob_ids) =
            verify_image_manifest_blobs(registry, tenant_id, repo, &obj)?;
        let ingested_id = ingest_single_manifest_into_rvisor(
            registry,
            &manifest_digest,
            &media_type,
            manifest_bytes,
            &cfg_digest,
            cfg_blob_id,
            &layers,
            &layer_blob_ids,
        )?;
        (Some(ingested_id), Some(cfg_digest), layers)
    };

    let manifest_blob_id = hash_data(manifest_bytes);
    registry
        .blob_store
        .put(&manifest_blob_id, manifest_bytes)
        .map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to store OCI manifest blob: {err}"),
            )
        })?;

    let named_image_name = if !is_digest_ref {
        if let Some(img_id) = image_blob_id {
            let bound = oci_named_image_name(repo, reference);
            let mut labels = BTreeMap::new();
            labels.insert("oci.repo".to_owned(), repo.to_owned());
            labels.insert("oci.tag".to_owned(), reference.to_owned());
            labels.insert("oci.digest".to_owned(), manifest_digest.clone());
            registry
                .manifest_registry
                .put_named_image(NamedImageEntry {
                    tenant_id,
                    name: bound.clone(),
                    image_blob: img_id,
                    created_unix_ms: 0,
                    updated_unix_ms: 0,
                    description: Some(format!("OCI image {repo}:{reference}")),
                    labels,
                })
                .map_err(|err| {
                    OciError::new(
                        OciErrorCode::Internal,
                        format!("failed to bind named image '{bound}': {err}"),
                    )
                })?;
            Some(bound)
        } else {
            None
        }
    } else {
        None
    };

    let size = manifest_bytes.len() as u64;
    let record = OciManifestRecord {
        digest: manifest_digest.clone(),
        media_type: media_type.clone(),
        manifest_blob_id,
        size,
        image_blob_id,
        named_image_name: named_image_name.clone(),
        layer_digests,
        config_digest,
    };

    {
        let mut guard = registry.store.write().unwrap_or_else(|e| e.into_inner());
        guard.manifests_by_digest.insert(
            (tenant_id, repo.to_owned(), manifest_digest.clone()),
            record,
        );
        if !is_digest_ref {
            guard
                .tags
                .entry((tenant_id, repo.to_owned()))
                .or_default()
                .insert(reference.to_owned(), manifest_digest.clone());
        }
    }

    Ok(OciIngestOutcome {
        manifest_digest,
        media_type,
        manifest_blob_id,
        size,
        image_blob_id,
        named_image_name,
    })
}

fn resolve_manifest_media_type(
    obj: &JsonMap<String, JsonValue>,
    content_type: Option<&str>,
) -> Result<String, OciError> {
    let header_mt = content_type
        .map(|ct| ct.split(';').next().unwrap_or("").trim())
        .filter(|ct| !ct.is_empty());
    let json_mt = obj.get("mediaType").and_then(|v| match v {
        JsonValue::String(s) if !s.is_empty() => Some(s.as_str()),
        _ => None,
    });

    if let Some(mt) = json_mt.or(header_mt) {
        if is_known_manifest_media_type(mt) {
            return Ok(mt.to_owned());
        }
        // Generic JSON/octet-stream headers fall through to structural inference.
        if !matches!(mt, "application/json" | "application/octet-stream") {
            return Err(OciError::new(
                OciErrorCode::ManifestInvalid,
                format!("unsupported manifest mediaType '{mt}'"),
            ));
        }
    }

    if obj.contains_key("manifests") {
        Ok(MEDIA_TYPE_OCI_INDEX.to_owned())
    } else if obj.contains_key("config") && obj.contains_key("layers") {
        Ok(MEDIA_TYPE_OCI_MANIFEST.to_owned())
    } else {
        Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "manifest missing recognized mediaType or required fields",
        ))
    }
}

fn is_known_manifest_media_type(mt: &str) -> bool {
    matches!(
        mt,
        MEDIA_TYPE_OCI_MANIFEST
            | MEDIA_TYPE_DOCKER_MANIFEST_V2
            | MEDIA_TYPE_OCI_INDEX
            | MEDIA_TYPE_DOCKER_MANIFEST_LIST_V2
    )
}

fn is_index_media_type(mt: &str, obj: &JsonMap<String, JsonValue>) -> bool {
    matches!(
        mt,
        MEDIA_TYPE_OCI_INDEX | MEDIA_TYPE_DOCKER_MANIFEST_LIST_V2
    ) || (obj.contains_key("manifests") && !obj.contains_key("layers"))
}

fn verify_and_resolve_index(
    registry: &OciRegistry,
    tenant_id: ProjectId,
    repo: &str,
    obj: &JsonMap<String, JsonValue>,
) -> Result<Option<BlobId>, OciError> {
    let Some(JsonValue::Array(manifests)) = obj.get("manifests") else {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "image index missing 'manifests' array",
        ));
    };
    if manifests.is_empty() {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "image index 'manifests' array must not be empty",
        ));
    }

    let host_arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };

    let guard = registry.store.read().unwrap_or_else(|e| e.into_inner());
    let mut preferred: Option<BlobId> = None;
    let mut fallback: Option<BlobId> = None;

    for (idx, desc) in manifests.iter().enumerate() {
        let JsonValue::Object(desc_obj) = desc else {
            return Err(OciError::new(
                OciErrorCode::ManifestInvalid,
                format!("manifests[{idx}] must be a JSON object"),
            ));
        };
        let digest = desc_obj
            .get("digest")
            .and_then(|v| match v {
                JsonValue::String(s) => Some(s.as_str()),
                _ => None,
            })
            .ok_or_else(|| {
                OciError::new(
                    OciErrorCode::ManifestInvalid,
                    format!("manifests[{idx}] missing string 'digest'"),
                )
            })?;
        let _ = parse_sha256_digest(digest)?;

        let Some(child) =
            guard
                .manifests_by_digest
                .get(&(tenant_id, repo.to_owned(), digest.to_owned()))
        else {
            return Err(OciError::new(
                OciErrorCode::ManifestBlobUnknown,
                format!("referenced manifest '{digest}' not found in repository '{repo}'"),
            ));
        };

        if let Some(img_id) = child.image_blob_id {
            if fallback.is_none() {
                fallback = Some(img_id);
            }
            let arch_matches = desc_obj
                .get("platform")
                .and_then(|p| match p {
                    JsonValue::Object(pm) => pm.get("architecture"),
                    _ => None,
                })
                .and_then(|a| match a {
                    JsonValue::String(s) => Some(s.as_str()),
                    _ => None,
                })
                .is_some_and(|a| a == host_arch);
            if arch_matches && preferred.is_none() {
                preferred = Some(img_id);
            }
        }
    }

    Ok(preferred.or(fallback))
}

fn verify_image_manifest_blobs(
    registry: &OciRegistry,
    tenant_id: ProjectId,
    repo: &str,
    obj: &JsonMap<String, JsonValue>,
) -> Result<(String, Vec<String>, BlobId, Vec<BlobId>), OciError> {
    let config_digest = obj
        .get("config")
        .and_then(|v| match v {
            JsonValue::Object(m) => m.get("digest"),
            _ => None,
        })
        .and_then(|v| match v {
            JsonValue::String(s) => Some(s.as_str()),
            _ => None,
        })
        .ok_or_else(|| {
            OciError::new(
                OciErrorCode::ManifestInvalid,
                "image manifest missing 'config.digest'",
            )
        })?;
    let _ = parse_sha256_digest(config_digest)?;

    let Some(JsonValue::Array(layers_arr)) = obj.get("layers") else {
        return Err(OciError::new(
            OciErrorCode::ManifestInvalid,
            "image manifest missing 'layers' array",
        ));
    };

    let mut layer_digests = Vec::with_capacity(layers_arr.len());
    for (idx, item) in layers_arr.iter().enumerate() {
        let digest = match item {
            JsonValue::Object(m) => m.get("digest").and_then(|v| match v {
                JsonValue::String(s) => Some(s.as_str()),
                _ => None,
            }),
            _ => None,
        }
        .ok_or_else(|| {
            OciError::new(
                OciErrorCode::ManifestInvalid,
                format!("image manifest layers[{idx}] missing string 'digest'"),
            )
        })?;
        let _ = parse_sha256_digest(digest)?;
        layer_digests.push(digest.to_owned());
    }

    let guard = registry.store.read().unwrap_or_else(|e| e.into_inner());
    let repo_key = repo.to_owned();
    if !guard
        .repo_blobs
        .contains(&(tenant_id, repo_key.clone(), config_digest.to_owned()))
    {
        return Err(OciError::new(
            OciErrorCode::ManifestBlobUnknown,
            format!("config blob '{config_digest}' not found in repository '{repo}'"),
        ));
    }
    let cfg_blob_id = guard
        .blobs
        .get(&(tenant_id, config_digest.to_owned()))
        .map(|r| r.blob_id)
        .ok_or_else(|| {
            OciError::new(
                OciErrorCode::ManifestBlobUnknown,
                format!("config blob '{config_digest}' not found in repository '{repo}'"),
            )
        })?;

    let mut layer_blob_ids = Vec::with_capacity(layer_digests.len());
    for digest in &layer_digests {
        if !guard
            .repo_blobs
            .contains(&(tenant_id, repo_key.clone(), digest.clone()))
        {
            return Err(OciError::new(
                OciErrorCode::ManifestBlobUnknown,
                format!("layer blob '{digest}' not found in repository '{repo}'"),
            ));
        }
        let blob_id = guard
            .blobs
            .get(&(tenant_id, digest.clone()))
            .map(|r| r.blob_id)
            .ok_or_else(|| {
                OciError::new(
                    OciErrorCode::ManifestBlobUnknown,
                    format!("layer blob '{digest}' not found in repository '{repo}'"),
                )
            })?;
        layer_blob_ids.push(blob_id);
    }

    Ok((
        config_digest.to_owned(),
        layer_digests,
        cfg_blob_id,
        layer_blob_ids,
    ))
}

#[allow(clippy::too_many_arguments)]
fn ingest_single_manifest_into_rvisor(
    registry: &OciRegistry,
    manifest_digest: &str,
    media_type: &str,
    manifest_bytes: &[u8],
    config_digest: &str,
    config_blob_id: BlobId,
    layer_digests: &[String],
    layer_blob_ids: &[BlobId],
) -> Result<BlobId, OciError> {
    let layout_dir = tempfile::tempdir_in(&registry.staging_dir).map_err(|err| {
        OciError::new(
            OciErrorCode::Internal,
            format!("failed to create OCI ingest layout directory: {err}"),
        )
    })?;
    let sha256_dir = layout_dir.path().join("blobs").join("sha256");
    fs::create_dir_all(&sha256_dir).map_err(|err| {
        OciError::new(
            OciErrorCode::Internal,
            format!("failed to create OCI layout blobs/sha256 dir: {err}"),
        )
    })?;

    fs::write(
        layout_dir.path().join("oci-layout"),
        br#"{"imageLayoutVersion":"1.0.0"}"#,
    )
    .map_err(|err| {
        OciError::new(
            OciErrorCode::Internal,
            format!("failed to write oci-layout: {err}"),
        )
    })?;

    let manifest_hex = manifest_digest
        .strip_prefix("sha256:")
        .expect("validated sha256 digest");
    fs::write(sha256_dir.join(manifest_hex), manifest_bytes).map_err(|err| {
        OciError::new(
            OciErrorCode::Internal,
            format!("failed to write staged manifest blob: {err}"),
        )
    })?;

    let config_hex = config_digest
        .strip_prefix("sha256:")
        .expect("validated sha256 digest");
    let config_bytes = registry.blob_store.get(&config_blob_id).map_err(|err| {
        OciError::new(
            OciErrorCode::ManifestBlobUnknown,
            format!("failed to read config blob '{config_digest}': {err}"),
        )
    })?;
    fs::write(sha256_dir.join(config_hex), &config_bytes).map_err(|err| {
        OciError::new(
            OciErrorCode::Internal,
            format!("failed to write staged config blob: {err}"),
        )
    })?;

    for (digest, blob_id) in layer_digests.iter().zip(layer_blob_ids.iter()) {
        let hex = digest
            .strip_prefix("sha256:")
            .expect("validated sha256 digest");
        let dst = sha256_dir.join(hex);
        if dst.exists() {
            continue;
        }
        let bytes = registry.blob_store.get(blob_id).map_err(|err| {
            OciError::new(
                OciErrorCode::ManifestBlobUnknown,
                format!("failed to read layer blob '{digest}': {err}"),
            )
        })?;
        fs::write(&dst, &bytes).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to write staged layer blob: {err}"),
            )
        })?;
    }

    let index_json = format!(
        "{{\"schemaVersion\":2,\"manifests\":[{{\"mediaType\":\"{media_type}\",\"digest\":\"{manifest_digest}\",\"size\":{}}}]}}",
        manifest_bytes.len()
    );
    fs::write(layout_dir.path().join("index.json"), index_json.as_bytes()).map_err(|err| {
        OciError::new(
            OciErrorCode::Internal,
            format!("failed to write OCI layout index.json: {err}"),
        )
    })?;

    let ingest_opts = IngestOptions::default().with_spool_dir(registry.staging_dir.clone());
    let ingested = rvisor_image::ingest_oci_dir(
        registry.blob_store.as_ref(),
        layout_dir.path(),
        &ingest_opts,
    )
    .map_err(|err| {
        OciError::new(
            OciErrorCode::ManifestInvalid,
            format!("OCI image ingestion failed: {err}"),
        )
    })?;

    Ok(ingested.image_id)
}
