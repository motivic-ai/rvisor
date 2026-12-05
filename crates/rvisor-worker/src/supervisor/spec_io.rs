//! Cold-boot spec and network-policy loading from the worker's local blob store.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use rvisor_blob::{BlobClass, ColdBootOptions, ColdBootSpec, format_key, hash_index};
use rvisor_protocol::{BlobId, SpawnSource};

use super::MAX_COLD_BOOT_SPEC_BYTES;

pub(super) enum SpecReadError {
    Missing(String),
    Other(String),
}

/// Read and verify a cold-boot spec blob from `blob_dir` with a strict size bound before reading.
pub(super) fn read_cold_boot_options(
    blob_dir: &Path,
    spec_id: BlobId,
) -> Result<ColdBootOptions, SpecReadError> {
    if spec_id.tag.algorithm().is_err() {
        return Err(SpecReadError::Other(format!(
            "spec blob {spec_id:?} has unknown hash algorithm"
        )));
    }
    let key = format_key(&spec_id)
        .map_err(|err| SpecReadError::Other(format!("invalid spec blob id {spec_id:?}: {err}")))?;
    let path = blob_dir.join(&key);
    // Stat before opening so a FIFO (or symlink to one) is rejected without blocking
    // `File::open` (no `O_NONBLOCK` constant is reachable without adding a dependency);
    // `fs::metadata` follows symlinks to match `ReadOnlyLocalDirSpecValidator`, and the
    // opened handle's metadata is checked again below.
    let pre_meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if spec_id.tag.class() != BlobClass::Index {
                return Err(SpecReadError::Missing(format!(
                    "spec blob {key} is not an index blob and not found in blob store"
                )));
            }
            return Err(SpecReadError::Missing(format!(
                "spec blob {key} not found in blob store"
            )));
        }
        Err(err) => {
            return Err(SpecReadError::Other(format!(
                "failed to stat spec blob {key}: {err}"
            )));
        }
    };
    if !pre_meta.is_file() {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} is not a regular file"
        )));
    }
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if spec_id.tag.class() != BlobClass::Index {
                return Err(SpecReadError::Missing(format!(
                    "spec blob {key} is not an index blob and not found in blob store"
                )));
            }
            return Err(SpecReadError::Missing(format!(
                "spec blob {key} not found in blob store"
            )));
        }
        Err(err) => {
            return Err(SpecReadError::Other(format!(
                "failed to open spec blob {key}: {err}"
            )));
        }
    };
    if spec_id.tag.class() != BlobClass::Index {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} is not an index blob"
        )));
    }
    let meta = file
        .metadata()
        .map_err(|err| SpecReadError::Other(format!("failed to stat spec blob {key}: {err}")))?;
    if !meta.is_file() {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} is not a regular file"
        )));
    }
    if meta.len() > MAX_COLD_BOOT_SPEC_BYTES {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} size {} exceeds maximum {} bytes",
            meta.len(),
            MAX_COLD_BOOT_SPEC_BYTES
        )));
    }
    let cap = usize::try_from(meta.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(cap);
    file.take(MAX_COLD_BOOT_SPEC_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| SpecReadError::Other(format!("failed to read spec blob {key}: {err}")))?;
    if bytes.len() as u64 > MAX_COLD_BOOT_SPEC_BYTES {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} exceeds maximum {} bytes",
            MAX_COLD_BOOT_SPEC_BYTES
        )));
    }
    let actual = hash_index(&bytes);
    if actual != spec_id {
        return Err(SpecReadError::Other(format!(
            "spec blob {key} digest mismatch (computed {actual:?})"
        )));
    }
    let spec = ColdBootSpec::decode(&bytes)
        .map_err(|err| SpecReadError::Other(format!("failed to decode spec blob {key}: {err}")))?;
    Ok(spec.options)
}

/// Cold-boot spec options extracted by the worker prior to launching a warden.
#[derive(Default)]
pub(super) struct JobSpecOptions {
    pub(super) net_policy: Option<Vec<u8>>,
    pub(super) volume_allowlist: Vec<u64>,
}

/// Extract the job's optional network policy bytes and unique sorted shared-volume
/// allowlist from its spec blob, if the spawn names one.
pub(super) fn load_job_spec_options(
    blob_dir: &Path,
    source: SpawnSource,
    has_net: bool,
) -> Result<JobSpecOptions, String> {
    let spec_blob = match source {
        SpawnSource::ColdBoot { spec } => spec,
        SpawnSource::Manifest { spec, .. } if !spec.is_zero() => spec,
        SpawnSource::Manifest { .. }
        | SpawnSource::Bare { .. }
        | SpawnSource::ImageBuild { .. } => return Ok(JobSpecOptions::default()),
    };
    match read_cold_boot_options(blob_dir, spec_blob) {
        Ok(options) => {
            if !has_net && options.net_policy.is_some() {
                return Err(
                    "cold-boot spec sets net_policy, but this worker has no network switch (--net)"
                        .into(),
                );
            }
            let mut volume_allowlist: Vec<u64> =
                options.volume_mounts.iter().map(|m| m.volume_id).collect();
            volume_allowlist.sort_unstable();
            volume_allowlist.dedup();
            Ok(JobSpecOptions {
                net_policy: options.net_policy,
                volume_allowlist,
            })
        }
        Err(SpecReadError::Missing(msg)) => {
            if has_net {
                Err(msg)
            } else {
                Ok(JobSpecOptions::default())
            }
        }
        Err(SpecReadError::Other(msg)) => Err(msg),
    }
}
