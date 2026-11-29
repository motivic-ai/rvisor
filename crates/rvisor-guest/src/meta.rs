//! Sandbox metadata (`/run/rvisor/meta/*`) and combined [`SandboxInfo`] snapshot.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use rvisor_protocol::{JobId, JobTier};

use crate::error::GuestError;
use crate::events::Events;
use crate::json::JsonValue;
use crate::maintenance::MaintenanceEvent;

/// Combined snapshot of sandbox metadata, monotonic event counters, and active
/// maintenance notices.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SandboxInfo {
    /// Value of `meta/job_id` (falling back to `meta/sandbox_id`), if present.
    pub job_id: Option<String>,
    /// Value of `meta/template`, if present.
    pub template: Option<String>,
    /// Value of `meta/region`, if present.
    pub region: Option<String>,
    /// Value of `meta/tier`, if present.
    pub tier: Option<String>,
    /// All key-value pairs discovered under `meta/*` (sorted by key).
    pub meta: BTreeMap<String, String>,
    /// Current counter snapshot from `events`.
    pub events: Events,
    /// Active maintenance notices from `maintenance`.
    pub maintenance: Vec<MaintenanceEvent>,
}

impl SandboxInfo {
    /// Construct a [`SandboxInfo`] from raw components, populating typed convenience fields.
    pub fn new(
        meta: BTreeMap<String, String>,
        events: Events,
        maintenance: Vec<MaintenanceEvent>,
    ) -> Self {
        let job_id = meta
            .get("job_id")
            .or_else(|| meta.get("sandbox_id"))
            .cloned();
        let template = meta.get("template").cloned();
        let region = meta.get("region").cloned();
        let tier = meta.get("tier").cloned();
        Self {
            job_id,
            template,
            region,
            tier,
            meta,
            events,
            maintenance,
        }
    }

    /// Parse `meta/tier` into [`rvisor_protocol::JobTier`] when it matches a known tier name.
    pub fn job_tier(&self) -> Option<JobTier> {
        parse_job_tier(self.tier.as_deref()?)
    }

    /// Parse `meta/job_id` (or `meta/sandbox_id`) into [`rvisor_protocol::JobId`] when
    /// formatted as `<shard>:<sequence>` (decimal) or a 20-character big-endian hex string.
    pub fn parsed_job_id(&self) -> Option<JobId> {
        parse_job_id(self.job_id.as_deref()?)
    }

    /// Encode this combined snapshot as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        let meta_obj = self
            .meta
            .iter()
            .map(|(k, v)| (k.clone(), JsonValue::str(v.clone())))
            .collect();
        let maint_arr = self
            .maintenance
            .iter()
            .map(MaintenanceEvent::to_json)
            .collect();

        JsonValue::Object(vec![
            ("job_id".into(), JsonValue::opt_str(self.job_id.as_deref())),
            (
                "template".into(),
                JsonValue::opt_str(self.template.as_deref()),
            ),
            ("region".into(), JsonValue::opt_str(self.region.as_deref())),
            ("tier".into(), JsonValue::opt_str(self.tier.as_deref())),
            ("meta".into(), JsonValue::Object(meta_obj)),
            ("events".into(), self.events.to_json()),
            ("maintenance".into(), JsonValue::Array(maint_arr)),
        ])
    }
}

/// Parse a job tier string (`"on-demand"`, `"spot"` or `"batch"`, case-insensitive) into [`JobTier`].
pub fn parse_job_tier(value: &str) -> Option<JobTier> {
    if value.eq_ignore_ascii_case("on-demand") {
        Some(JobTier::OnDemand)
    } else if value.eq_ignore_ascii_case("spot") {
        Some(JobTier::Spot)
    } else if value.eq_ignore_ascii_case("batch") {
        Some(JobTier::Batch)
    } else {
        None
    }
}

/// Parse a textual job ID into [`JobId`].
///
/// Accepts `<shard>:<sequence>` in base-10 (e.g. `"3:42"`) or a 20-hex-digit
/// representation (`<4-hex-shard><16-hex-sequence>`).
pub fn parse_job_id(value: &str) -> Option<JobId> {
    if let Some((shard_str, seq_str)) = value.split_once(':') {
        let shard = shard_str.parse::<u16>().ok()?;
        let sequence = seq_str.parse::<u64>().ok()?;
        return Some(JobId::new(shard, sequence));
    }
    if value.len() == 20 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        let shard = u16::from_str_radix(&value[..4], 16).ok()?;
        let sequence = u64::from_str_radix(&value[4..], 16).ok()?;
        return Some(JobId::new(shard, sequence));
    }
    None
}

/// Validate that a metadata key refers to a single entry inside `meta/` without
/// path traversal.
pub(crate) fn validate_meta_key(key: &str) -> Result<(), GuestError> {
    if key.is_empty() {
        return Err(GuestError::invalid_input("metadata key must not be empty"));
    }
    if key == "." || key == ".." {
        return Err(GuestError::invalid_input(format!(
            "metadata key `{key}` is not allowed"
        )));
    }
    if key.contains('/') || key.contains('\\') || key.contains('\0') {
        return Err(GuestError::invalid_input(format!(
            "metadata key `{key}` must not contain path separators or NUL bytes"
        )));
    }
    Ok(())
}

pub(crate) fn read_meta_file(guest_dir: &Path, key: &str) -> Result<String, GuestError> {
    validate_meta_key(key)?;
    let path = guest_dir.join("meta").join(key);
    read_single_value_file(guest_dir, &path)
}

pub(crate) fn read_all_meta_dir(guest_dir: &Path) -> Result<BTreeMap<String, String>, GuestError> {
    let meta_dir = guest_dir.join("meta");
    let entries = fs::read_dir(&meta_dir)
        .map_err(|e| GuestError::from_guest_io(guest_dir, meta_dir.clone(), e))?;

    let mut map = BTreeMap::new();
    for entry_res in entries {
        let entry =
            entry_res.map_err(|e| GuestError::from_guest_io(guest_dir, meta_dir.clone(), e))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| GuestError::from_guest_io(guest_dir, path.clone(), e))?;
        if file_type.is_dir() {
            continue;
        }
        // Follow symlinks only if they point to regular files (skip directory symlinks).
        if file_type.is_symlink() {
            let meta = fs::metadata(&path)
                .map_err(|e| GuestError::from_guest_io(guest_dir, path.clone(), e))?;
            if meta.is_dir() {
                continue;
            }
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(GuestError::parse(
                path,
                None,
                "metadata filename is not valid UTF-8",
            ));
        };
        let value = read_single_value_file(guest_dir, &path)?;
        map.insert(name, value);
    }

    Ok(map)
}

pub(crate) fn read_single_value_file(guest_dir: &Path, path: &Path) -> Result<String, GuestError> {
    let mut file = File::open(path)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;
    if let Err(err) = file.seek(SeekFrom::Start(0))
        && err.kind() != std::io::ErrorKind::NotSeekable
    {
        return Err(GuestError::from_guest_io(
            guest_dir,
            path.to_path_buf(),
            err,
        ));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;
    Ok(content.trim().to_owned())
}
