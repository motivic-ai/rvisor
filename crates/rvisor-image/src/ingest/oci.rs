use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::BlobStore;
use tar::{Archive, EntryType};

use crate::error::ImageError;
use crate::format::ImageConfig;
use crate::json::JsonValue;
use crate::registry::TargetPlatform;

use super::budget::{IngestBudget, LimitedReader, MaybeGzipReader, count_entry};
use super::tar::normalize_path_components;
use super::tree::TreeState;
use super::{
    IngestOptions, IngestResult, MAX_ARCHIVE_ALIAS_HOPS, MAX_METADATA_BYTES, MAX_OCI_INDEX_DEPTH,
};

// ---------------------------------------------------------------------------
// OCI Layout & Docker Manifest Helpers
// ---------------------------------------------------------------------------

pub(super) fn open_bounded_layer_file<'a>(
    file: File,
    what: &'static str,
    opts: &IngestOptions,
    budget: &'a IngestBudget,
) -> Result<LimitedReader<'a, File>, ImageError> {
    if let Ok(meta) = file.metadata()
        && meta.is_file()
        && meta.len() > opts.max_archive_bytes
    {
        return Err(ImageError::InvalidArchive(format!(
            "{what} ({} bytes) is larger than the max_archive_bytes budget of {} bytes",
            meta.len(),
            opts.max_archive_bytes
        )));
    }
    Ok(LimitedReader::archive(file, what, opts, budget))
}

pub(super) trait ArchiveSource {
    fn open_file(&self, rel_path: &str) -> Result<File, ImageError>;

    fn read_metadata_bytes(
        &self,
        rel_path: &str,
        limit: u64,
        missing_msg: &str,
    ) -> Result<Vec<u8>, ImageError> {
        let file = self
            .open_file(rel_path)
            .map_err(|_| ImageError::InvalidArchive(missing_msg.to_owned()))?;
        if let Ok(meta) = file.metadata()
            && meta.is_file()
            && meta.len() > limit
        {
            return Err(ImageError::InvalidArchive(format!(
                "metadata file {rel_path:?} ({} bytes) is larger than the metadata budget of {limit} bytes",
                meta.len()
            )));
        }
        let mut buf = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut buf)?;
        if buf.len() as u64 > limit {
            return Err(ImageError::InvalidArchive(format!(
                "metadata file {rel_path:?} is larger than the metadata budget of {limit} bytes"
            )));
        }
        Ok(buf)
    }
}

pub(super) fn ingest_oci_source<S: BlobStore + ?Sized, A: ArchiveSource>(
    store: &S,
    source: &A,
    opts: &IngestOptions,
    budget: &IngestBudget,
) -> Result<IngestResult, ImageError> {
    let meta_limit = MAX_METADATA_BYTES.min(opts.max_archive_bytes);

    // Validate `oci-layout`.
    let layout_bytes = source.read_metadata_bytes(
        "oci-layout",
        meta_limit,
        "OCI layout missing oci-layout file",
    )?;
    let layout_json = JsonValue::parse_bytes(&layout_bytes)?;
    let layout_version = layout_json.get_str("imageLayoutVersion").ok_or_else(|| {
        ImageError::InvalidArchive("oci-layout missing imageLayoutVersion string".into())
    })?;
    if layout_version != "1.0.0" {
        return Err(ImageError::InvalidArchive(format!(
            "unsupported OCI imageLayoutVersion {layout_version:?} (expected \"1.0.0\")"
        )));
    }

    // Load `index.json`.
    let index_bytes =
        source.read_metadata_bytes("index.json", meta_limit, "OCI layout missing index.json")?;
    let index_json = JsonValue::parse_bytes(&index_bytes)?;

    let manifest_json = resolve_oci_image_manifest(
        source,
        &index_json,
        opts.repo_tag.as_deref(),
        &opts.platform,
        meta_limit,
        0,
    )?;

    let config = match manifest_json.get("config") {
        Some(cfg_desc) if !cfg_desc.is_null() => {
            let digest = cfg_desc.get_str("digest").ok_or_else(|| {
                ImageError::InvalidArchive("OCI manifest config missing digest".into())
            })?;
            let blob_path = oci_digest_to_blob_path(digest)?;
            let cfg_bytes = source.read_metadata_bytes(
                &blob_path,
                meta_limit,
                &format!("OCI layout missing config blob {blob_path:?}"),
            )?;
            parse_image_config_json(&cfg_bytes)?
        }
        _ => ImageConfig::default(),
    };

    let layers = manifest_json.get_array("layers").ok_or_else(|| {
        ImageError::InvalidArchive("OCI image manifest missing layers array".into())
    })?;

    let mut tree = TreeState::new(opts.max_total_inodes);
    let mut layers_applied = 0u32;

    for (idx, layer_desc) in layers.iter().enumerate() {
        let digest = layer_desc.get_str("digest").ok_or_else(|| {
            ImageError::InvalidArchive(format!("OCI manifest layers[{idx}] missing digest"))
        })?;
        let blob_path = oci_digest_to_blob_path(digest)?;
        let layer_file = source.open_file(&blob_path).map_err(|_| {
            ImageError::InvalidArchive(format!("OCI layout missing layer blob {blob_path:?}"))
        })?;
        let bounded = open_bounded_layer_file(layer_file, "OCI layer blob", opts, budget)?;
        layers_applied += 1;
        tree.apply_tar_layer(store, bounded, layers_applied, opts, budget)?;
    }

    tree.finalize(store, config, layers_applied, opts)
}

fn resolve_oci_image_manifest<A: ArchiveSource>(
    source: &A,
    index_json: &JsonValue,
    repo_tag: Option<&str>,
    platform: &TargetPlatform,
    meta_limit: u64,
    depth: usize,
) -> Result<JsonValue, ImageError> {
    if depth > MAX_OCI_INDEX_DEPTH {
        return Err(ImageError::InvalidArchive(
            "OCI image index nesting depth exceeded".into(),
        ));
    }

    let manifests = index_json.get_array("manifests").ok_or_else(|| {
        ImageError::InvalidArchive("OCI index.json missing manifests array".into())
    })?;
    if manifests.is_empty() {
        return Err(ImageError::InvalidArchive(
            "OCI index.json contains no manifest descriptors".into(),
        ));
    }

    let selected = select_oci_descriptor(manifests, repo_tag, platform)?;
    let digest = selected.get_str("digest").ok_or_else(|| {
        ImageError::InvalidArchive("OCI manifest descriptor missing digest".into())
    })?;
    let blob_path = oci_digest_to_blob_path(digest)?;
    let blob_bytes = source.read_metadata_bytes(
        &blob_path,
        meta_limit,
        &format!("OCI layout missing manifest blob {blob_path:?}"),
    )?;
    let doc = JsonValue::parse_bytes(&blob_bytes)?;

    // Support nested OCI image indexes / Docker manifest lists.
    if doc.get_array("manifests").is_some() && doc.get_array("layers").is_none() {
        return resolve_oci_image_manifest(source, &doc, None, platform, meta_limit, depth + 1);
    }

    Ok(doc)
}

/// Pick the descriptor carrying `repo_tag` (when given) that best matches `platform`, ahead of
/// one that names no platform at all; attestations and other platforms are never picked.
fn select_oci_descriptor<'a>(
    manifests: &'a [JsonValue],
    repo_tag: Option<&str>,
    platform: &TargetPlatform,
) -> Result<&'a JsonValue, ImageError> {
    fn annotation<'a>(desc: &'a JsonValue, key: &str) -> Option<&'a str> {
        desc.get_object("annotations")?.get(key)?.as_str()
    }
    let mut tagged = false;
    let mut best: Option<(u8, &JsonValue)> = None;
    let mut available = Vec::new();
    for desc in manifests {
        if let Some(tag) = repo_tag
            && annotation(desc, "org.opencontainers.image.ref.name") != Some(tag)
            && annotation(desc, "io.containerd.image.name") != Some(tag)
        {
            continue;
        }
        tagged = true;
        if annotation(desc, "vnd.docker.reference.type") == Some("attestation-manifest") {
            continue;
        }
        let score = match desc.get("platform") {
            None => 1,
            Some(plat) => {
                let os = plat.get_str("os").unwrap_or_default();
                let arch = plat.get_str("architecture").unwrap_or_default();
                let variant = plat.get_str("variant").filter(|v| !v.is_empty());
                if os == "unknown" || arch == "unknown" {
                    continue;
                }
                available.push(match variant {
                    Some(v) => format!("{os}/{arch}/{v}"),
                    None => format!("{os}/{arch}"),
                });
                match platform.match_score(os, arch, variant) {
                    Some(score) => 1 + score,
                    None => continue,
                }
            }
        };
        if best.is_none_or(|(b, _)| score > b) {
            best = Some((score, desc));
        }
    }
    if let Some(tag) = repo_tag
        && !tagged
    {
        return Err(ImageError::TagNotFound(tag.to_owned()));
    }
    best.map(|(_, desc)| desc)
        .ok_or_else(|| ImageError::PlatformNotFound {
            platform: platform.to_string(),
            available,
        })
}

pub(super) fn select_docker_manifest_entry<'a>(
    entries: &'a [JsonValue],
    repo_tag: Option<&str>,
) -> Result<&'a JsonValue, ImageError> {
    let Some(tag) = repo_tag else {
        return Ok(&entries[0]);
    };
    for entry in entries {
        if let Some(tags) = entry.get_array("RepoTags")
            && tags.iter().any(|t| t.as_str() == Some(tag))
        {
            return Ok(entry);
        }
    }
    Err(ImageError::TagNotFound(tag.to_owned()))
}

fn oci_digest_to_blob_path(digest: &str) -> Result<String, ImageError> {
    let Some((alg, hex)) = digest.split_once(':') else {
        return Err(ImageError::InvalidArchive(format!(
            "invalid OCI digest {digest:?}: missing ':'"
        )));
    };
    if alg.is_empty()
        || hex.is_empty()
        || !alg.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'+' | b'.' | b'_' | b'-')
        })
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(ImageError::InvalidArchive(format!(
            "invalid OCI digest {digest:?}"
        )));
    }
    Ok(format!("blobs/{alg}/{hex}"))
}

pub(crate) fn parse_image_config_json(bytes: &[u8]) -> Result<ImageConfig, ImageError> {
    let doc = JsonValue::parse_bytes(bytes)?;
    let cfg_val = doc.get("config").or_else(|| doc.get("Config"));
    let Some(cfg_val) = cfg_val else {
        return Ok(ImageConfig::default());
    };
    if cfg_val.is_null() {
        return Ok(ImageConfig::default());
    }
    if cfg_val.as_object().is_none() {
        return Err(ImageError::InvalidJson(
            "image config \"config\" field must be an object or null".into(),
        ));
    }

    Ok(ImageConfig {
        entrypoint: parse_optional_string_list(cfg_val, "Entrypoint")?,
        cmd: parse_optional_string_list(cfg_val, "Cmd")?,
        env: parse_optional_string_list(cfg_val, "Env")?,
        working_dir: parse_optional_string(cfg_val, "WorkingDir")?,
        user: parse_optional_string(cfg_val, "User")?,
    })
}

fn parse_optional_string_list(obj: &JsonValue, key: &str) -> Result<Vec<String>, ImageError> {
    let Some(val) = obj.get(key) else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val.as_array().ok_or_else(|| {
        ImageError::InvalidJson(format!("image config.{key} must be an array of strings"))
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().ok_or_else(|| {
            ImageError::InvalidJson(format!("image config.{key} contains non-string element"))
        })?;
        out.push(s.to_owned());
    }
    Ok(out)
}

fn parse_optional_string(obj: &JsonValue, key: &str) -> Result<String, ImageError> {
    let Some(val) = obj.get(key) else {
        return Ok(String::new());
    };
    if val.is_null() {
        return Ok(String::new());
    }
    val.as_str()
        .map(str::to_owned)
        .ok_or_else(|| ImageError::InvalidJson(format!("image config.{key} must be a string")))
}

// ---------------------------------------------------------------------------
// Outer Archive Staging & Directory Source
// ---------------------------------------------------------------------------

enum StagedEntry {
    File(PathBuf),
    Alias(String),
}

pub(super) struct StagedArchive {
    dir: PathBuf,
    entries: HashMap<String, StagedEntry>,
}

impl Drop for StagedArchive {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl StagedArchive {
    pub(super) fn from_tar(
        reader: impl Read,
        opts: &IngestOptions,
        budget: &IngestBudget,
    ) -> Result<Self, ImageError> {
        static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rvisor-image-stage-{pid}-{seq}"));
        fs::create_dir_all(&dir)?;

        let mut staged = Self {
            dir,
            entries: HashMap::new(),
        };

        let bounded_raw = LimitedReader::archive(reader, "outer archive", opts, budget);
        let stream = MaybeGzipReader::new(bounded_raw).map_err(|e| budget.map_err(e))?;
        if stream.is_empty() {
            return Err(ImageError::InvalidArchive("archive stream is empty".into()));
        }
        let bounded_stream =
            LimitedReader::archive(stream, "decompressed outer archive", opts, budget);

        let mut archive = Archive::new(bounded_stream);
        let mut file_seq = 0u64;
        let mut entry_count = 0u64;

        for entry_res in archive.entries().map_err(|e| budget.map_io(e))? {
            let mut entry = entry_res.map_err(|e| budget.map_io(e))?;
            count_entry(&mut entry_count, opts.max_layer_entries, "outer archive")?;
            let entry_type = entry.header().entry_type();
            if matches!(
                entry_type,
                EntryType::Directory
                    | EntryType::XHeader
                    | EntryType::XGlobalHeader
                    | EntryType::GNULongName
                    | EntryType::GNULongLink
            ) {
                continue;
            }

            let raw_path = entry.path_bytes().into_owned();
            let norm_path = normalize_utf8_archive_path(&raw_path)?;
            if norm_path.is_empty() {
                continue;
            }

            match entry_type {
                EntryType::Regular | EntryType::Continuous => {
                    let file_path = staged.dir.join(format!("f{file_seq}"));
                    file_seq += 1;
                    let mut out = File::create(&file_path)?;
                    io::copy(&mut entry, &mut out).map_err(|e| budget.map_io(e))?;
                    staged
                        .entries
                        .insert(norm_path, StagedEntry::File(file_path));
                }
                EntryType::Link => {
                    let target_raw = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("outer tar hardlink missing target".into())
                        })?
                        .into_owned();
                    let target = normalize_utf8_archive_path(&target_raw)?;
                    staged.entries.insert(norm_path, StagedEntry::Alias(target));
                }
                EntryType::Symlink => {
                    let target_raw = entry
                        .link_name_bytes()
                        .ok_or_else(|| {
                            ImageError::InvalidArchive("outer tar symlink missing target".into())
                        })?
                        .into_owned();
                    let target_str = std::str::from_utf8(&target_raw).map_err(|_| {
                        ImageError::InvalidArchive("non-UTF-8 symlink target in outer tar".into())
                    })?;
                    let resolved = if target_str.starts_with('/') {
                        normalize_utf8_archive_path(&target_raw)?
                    } else {
                        let parent = norm_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                        let combined = if parent.is_empty() {
                            target_str.to_owned()
                        } else {
                            format!("{parent}/{target_str}")
                        };
                        normalize_utf8_archive_path(combined.as_bytes())?
                    };
                    staged
                        .entries
                        .insert(norm_path, StagedEntry::Alias(resolved));
                }
                _ => {}
            }
        }

        Ok(staged)
    }
}

impl ArchiveSource for StagedArchive {
    fn open_file(&self, rel_path: &str) -> Result<File, ImageError> {
        let mut current = normalize_utf8_archive_path(rel_path.as_bytes())?;
        for _ in 0..=MAX_ARCHIVE_ALIAS_HOPS {
            match self.entries.get(&current) {
                Some(StagedEntry::File(path)) => return Ok(File::open(path)?),
                Some(StagedEntry::Alias(next)) => current = next.clone(),
                None => {
                    return Err(ImageError::InvalidArchive(format!(
                        "archive entry {rel_path:?} not found"
                    )));
                }
            }
        }
        Err(ImageError::InvalidArchive(format!(
            "archive alias loop resolving {rel_path:?}"
        )))
    }
}

pub(super) struct DirSource {
    pub(super) root: PathBuf,
}

impl ArchiveSource for DirSource {
    fn open_file(&self, rel_path: &str) -> Result<File, ImageError> {
        let norm = normalize_utf8_archive_path(rel_path.as_bytes())?;
        if norm.is_empty() {
            return Err(ImageError::InvalidPath("empty relative path".into()));
        }
        let mut full = self.root.clone();
        for comp in norm.split('/') {
            full.push(comp);
        }
        Ok(File::open(full)?)
    }
}

pub(super) fn normalize_utf8_archive_path(raw: &[u8]) -> Result<String, ImageError> {
    let parts = normalize_path_components(raw)?;
    let mut out = String::new();
    for (idx, part) in parts.iter().enumerate() {
        let s = std::str::from_utf8(part)
            .map_err(|_| ImageError::InvalidArchive("non-UTF-8 outer archive path".into()))?;
        if idx > 0 {
            out.push('/');
        }
        out.push_str(s);
    }
    Ok(out)
}
