//! Typed BuildKit `RUN --mount=...` parser, validator, and canonicalizer.

use std::collections::HashSet;
use std::fmt;

use crate::error::ImageError;

/// Concurrency/sharing mode for a BuildKit `type=cache` mount.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum CacheSharing {
    /// Multiple concurrent builds share the same cache namespace (BuildKit default).
    #[default]
    Shared,
    /// Each concurrent build receives an isolated copy/lease of the cache namespace.
    Private,
    /// Concurrent builds serialize exclusively on the cache namespace.
    Locked,
}

impl CacheSharing {
    /// Return the canonical BuildKit string representation (`"shared"`, `"private"`, `"locked"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Private => "private",
            Self::Locked => "locked",
        }
    }

    /// Parse a BuildKit `sharing=` value.
    pub fn parse(raw: &str) -> Result<Self, ImageError> {
        match raw {
            "shared" => Ok(Self::Shared),
            "private" => Ok(Self::Private),
            "locked" => Ok(Self::Locked),
            other => Err(ImageError::BuildPlan(format!(
                "invalid cache mount sharing mode {other:?}: expected \"shared\", \"private\", or \"locked\""
            ))),
        }
    }
}

impl fmt::Display for CacheSharing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed specification for `RUN --mount=type=cache,...`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct CacheMountSpec {
    /// Logical cache identifier (defaults to normalized `target` when omitted).
    pub id: String,
    /// Normalized absolute mount target path inside the build sandbox.
    pub target: String,
    /// Concurrency sharing mode (`shared`, `private`, or `locked`).
    pub sharing: CacheSharing,
    /// Mount cache read-only (`ro` / `readonly`).
    pub read_only: bool,
    /// Optional numeric owner UID for newly created cache root directory.
    pub uid: Option<u32>,
    /// Optional numeric owner GID for newly created cache root directory.
    pub gid: Option<u32>,
    /// Optional POSIX permission bits (`0o0000..=0o7777`) for newly created cache root directory.
    pub mode: Option<u32>,
    /// Optional seed stage or external image (`from=...`).
    pub from: Option<String>,
    /// Optional subpath within `from` (`source=...`).
    pub source: Option<String>,
}

impl CacheMountSpec {
    /// Create a new [`CacheMountSpec`] with default `Shared` sharing and read-write access.
    pub fn new(id: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            target: target.into(),
            sharing: CacheSharing::Shared,
            read_only: false,
            uid: None,
            gid: None,
            mode: None,
            from: None,
            source: None,
        }
    }

    /// Set the cache concurrency sharing mode.
    pub fn with_sharing(mut self, sharing: CacheSharing) -> Self {
        self.sharing = sharing;
        self
    }

    /// Mark the cache mount as read-only (`true`) or read-write (`false`).
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Set the numeric owner UID.
    pub fn with_uid(mut self, uid: u32) -> Self {
        self.uid = Some(uid);
        self
    }

    /// Set the numeric owner GID.
    pub fn with_gid(mut self, gid: u32) -> Self {
        self.gid = Some(gid);
        self
    }

    /// Set the POSIX mode bits (`0o0000..=0o7777`).
    pub fn with_mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Set the optional seed `from` stage or external image.
    pub fn with_from(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Set the optional seed `source` path.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Validate all fields of this cache mount specification.
    pub fn validate(&self) -> Result<(), ImageError> {
        let _ = normalize_abs_mount_path(&self.target, "target")?;
        validate_mount_token(&self.id, "id")?;
        if let Some(mode) = self.mode
            && mode > 0o7777
        {
            return Err(ImageError::BuildPlan(format!(
                "cache mount mode {mode:#o} exceeds maximum 0o7777"
            )));
        }
        if let Some(ref from) = self.from {
            validate_mount_token(from, "from")?;
        }
        if let Some(ref source) = self.source {
            let _ = normalize_source_path(source)?;
        }
        Ok(())
    }

    /// Emit the canonical Dockerfile `--mount=type=cache,...` flag string.
    pub fn to_mount_flag(&self) -> String {
        format!("--mount={}", canonical_cache_mount(self))
    }
}

/// Typed specification for `RUN --mount=type=bind,...`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BindMountSpec {
    /// Normalized absolute mount target path inside the build sandbox.
    pub target: String,
    /// Source path in the build context or `from` stage/image (defaults to `"/"`).
    pub source: String,
    /// Optional stage name/index or external image (`None` means the build context).
    pub from: Option<String>,
    /// Allow writes to the bind mount (`rw` / `readwrite`; defaults to `false` / read-only).
    pub read_write: bool,
}

impl BindMountSpec {
    /// Create a new read-only [`BindMountSpec`] from the build context.
    pub fn new(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            source: source.into(),
            from: None,
            read_write: false,
        }
    }

    /// Bind from an earlier stage or external image instead of the build context.
    pub fn with_from(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Enable or disable read-write access.
    pub fn with_read_write(mut self, read_write: bool) -> Self {
        self.read_write = read_write;
        self
    }

    /// Validate all fields of this bind mount specification.
    pub fn validate(&self) -> Result<(), ImageError> {
        let _ = normalize_abs_mount_path(&self.target, "target")?;
        let _ = normalize_source_path(&self.source)?;
        if let Some(ref from) = self.from {
            validate_mount_token(from, "from")?;
        }
        Ok(())
    }

    /// Emit the canonical Dockerfile `--mount=type=bind,...` flag string.
    pub fn to_mount_flag(&self) -> String {
        format!("--mount={}", canonical_bind_mount(self))
    }
}

/// Typed specification for `RUN --mount=type=tmpfs,...`.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TmpfsMountSpec {
    /// Normalized absolute mount target path inside the build sandbox.
    pub target: String,
    /// Optional tmpfs size limit in bytes.
    pub size: Option<u64>,
}

impl TmpfsMountSpec {
    /// Create a new [`TmpfsMountSpec`] at `target` with no explicit size limit.
    pub fn new(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            size: None,
        }
    }

    /// Set the tmpfs size limit in bytes.
    pub fn with_size(mut self, bytes: u64) -> Self {
        self.size = Some(bytes);
        self
    }

    /// Validate all fields of this tmpfs mount specification.
    pub fn validate(&self) -> Result<(), ImageError> {
        let _ = normalize_abs_mount_path(&self.target, "target")?;
        Ok(())
    }

    /// Emit the canonical Dockerfile `--mount=type=tmpfs,...` flag string.
    pub fn to_mount_flag(&self) -> String {
        format!("--mount={}", canonical_tmpfs_mount(self))
    }
}

/// Parsed BuildKit `RUN --mount=...` specification.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum RunMount {
    /// Persistent named build cache mount (`type=cache`).
    Cache(CacheMountSpec),
    /// Read-only or read-write bind mount from build context or stage (`type=bind`).
    Bind(BindMountSpec),
    /// Ephemeral in-memory tmpfs mount (`type=tmpfs`).
    Tmpfs(TmpfsMountSpec),
}

impl RunMount {
    /// Return the normalized target mount path.
    pub fn target(&self) -> &str {
        match self {
            Self::Cache(c) => &c.target,
            Self::Bind(b) => &b.target,
            Self::Tmpfs(t) => &t.target,
        }
    }

    /// Return the canonical comma-separated mount spec string (without `--mount=`).
    pub fn canonical_string(&self) -> String {
        canonical_mount_string(self)
    }

    /// Emit the canonical Dockerfile `--mount=...` flag string.
    pub fn to_mount_flag(&self) -> String {
        format!("--mount={}", canonical_mount_string(self))
    }
}

/// Parse a single raw BuildKit `--mount=` value (without the leading `--mount=` prefix).
pub fn parse_run_mount(raw: &str) -> Result<RunMount, ImageError> {
    if raw.is_empty() {
        return Err(ImageError::BuildPlan(
            "RUN --mount specification cannot be empty".into(),
        ));
    }
    if raw.as_bytes().contains(&0) {
        return Err(ImageError::BuildPlan(
            "RUN --mount specification must not contain NUL bytes".into(),
        ));
    }

    let mut seen_keys: HashSet<&'static str> = HashSet::new();
    let mut mount_type: Option<&str> = None;
    let mut id: Option<String> = None;
    let mut target: Option<String> = None;
    let mut source: Option<String> = None;
    let mut from: Option<String> = None;
    let mut sharing: Option<CacheSharing> = None;
    let mut rw_flag: Option<bool> = None;
    let mut uid: Option<u32> = None;
    let mut gid: Option<u32> = None;
    let mut mode: Option<u32> = None;
    let mut size: Option<u64> = None;

    for part in raw.split(',') {
        if part.is_empty() {
            return Err(ImageError::BuildPlan(format!(
                "RUN --mount specification {raw:?} contains an empty option"
            )));
        }
        let (key, val_opt) = match part.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (part, None),
        };

        match key {
            "type" => {
                mark_unique(&mut seen_keys, "type", raw)?;
                let v = require_val("type", val_opt, raw)?;
                mount_type = Some(v);
            }
            "id" => {
                mark_unique(&mut seen_keys, "id", raw)?;
                let v = require_val("id", val_opt, raw)?;
                validate_mount_token(v, "id")?;
                id = Some(v.to_owned());
            }
            "target" | "dst" | "destination" => {
                mark_unique(&mut seen_keys, "target", raw)?;
                let v = require_val(key, val_opt, raw)?;
                target = Some(normalize_abs_mount_path(v, "target")?);
            }
            "source" | "src" => {
                mark_unique(&mut seen_keys, "source", raw)?;
                let v = require_val(key, val_opt, raw)?;
                source = Some(normalize_source_path(v)?);
            }
            "from" => {
                mark_unique(&mut seen_keys, "from", raw)?;
                let v = require_val("from", val_opt, raw)?;
                validate_mount_token(v, "from")?;
                from = Some(v.to_owned());
            }
            "sharing" => {
                mark_unique(&mut seen_keys, "sharing", raw)?;
                let v = require_val("sharing", val_opt, raw)?;
                sharing = Some(CacheSharing::parse(v)?);
            }
            "ro" | "readonly" => {
                mark_unique(&mut seen_keys, "ro_rw", raw)?;
                let is_ro = parse_mount_bool(key, val_opt)?;
                rw_flag = Some(!is_ro);
            }
            "rw" | "readwrite" => {
                mark_unique(&mut seen_keys, "ro_rw", raw)?;
                let is_rw = parse_mount_bool(key, val_opt)?;
                rw_flag = Some(is_rw);
            }
            "uid" => {
                mark_unique(&mut seen_keys, "uid", raw)?;
                let v = require_val("uid", val_opt, raw)?;
                uid = Some(parse_u32_decimal("uid", v)?);
            }
            "gid" => {
                mark_unique(&mut seen_keys, "gid", raw)?;
                let v = require_val("gid", val_opt, raw)?;
                gid = Some(parse_u32_decimal("gid", v)?);
            }
            "mode" => {
                mark_unique(&mut seen_keys, "mode", raw)?;
                let v = require_val("mode", val_opt, raw)?;
                mode = Some(parse_octal_mode(v)?);
            }
            "size" => {
                mark_unique(&mut seen_keys, "size", raw)?;
                let v = require_val("size", val_opt, raw)?;
                size = Some(parse_byte_size(v)?);
            }
            unknown => {
                return Err(ImageError::BuildPlan(format!(
                    "unknown RUN --mount option {unknown:?} in {raw:?}"
                )));
            }
        }
    }

    let target = target.ok_or_else(|| {
        ImageError::BuildPlan(format!(
            "RUN --mount specification {raw:?} is missing required `target` option"
        ))
    })?;

    match mount_type.unwrap_or("bind") {
        "cache" => {
            if size.is_some() {
                return Err(ImageError::BuildPlan(format!(
                    "RUN --mount=type=cache does not support `size` option in {raw:?}"
                )));
            }
            let resolved_id = id.unwrap_or_else(|| target.clone());
            Ok(RunMount::Cache(CacheMountSpec {
                id: resolved_id,
                target,
                sharing: sharing.unwrap_or(CacheSharing::Shared),
                read_only: !rw_flag.unwrap_or(true),
                uid,
                gid,
                mode,
                from,
                source,
            }))
        }
        "bind" => {
            for (present, name) in [
                (id.is_some(), "id"),
                (sharing.is_some(), "sharing"),
                (uid.is_some(), "uid"),
                (gid.is_some(), "gid"),
                (mode.is_some(), "mode"),
                (size.is_some(), "size"),
            ] {
                if present {
                    return Err(ImageError::BuildPlan(format!(
                        "RUN --mount=type=bind does not support `{name}` option in {raw:?}"
                    )));
                }
            }
            Ok(RunMount::Bind(BindMountSpec {
                target,
                source: source.unwrap_or_else(|| "/".to_owned()),
                from,
                read_write: rw_flag.unwrap_or(false),
            }))
        }
        "tmpfs" => {
            for (present, name) in [
                (id.is_some(), "id"),
                (sharing.is_some(), "sharing"),
                (rw_flag.is_some(), "ro/rw"),
                (uid.is_some(), "uid"),
                (gid.is_some(), "gid"),
                (mode.is_some(), "mode"),
                (from.is_some(), "from"),
                (source.is_some(), "source"),
            ] {
                if present {
                    return Err(ImageError::BuildPlan(format!(
                        "RUN --mount=type=tmpfs does not support `{name}` option in {raw:?}"
                    )));
                }
            }
            Ok(RunMount::Tmpfs(TmpfsMountSpec { target, size }))
        }
        other => Err(ImageError::BuildPlan(format!(
            "unsupported RUN --mount type {other:?} in {raw:?}: expected \"cache\", \"bind\", or \"tmpfs\""
        ))),
    }
}

/// Parse a slice of raw `--mount=` values into typed [`RunMount`] entries.
pub fn parse_run_mounts(raw: &[String]) -> Result<Vec<RunMount>, ImageError> {
    raw.iter().map(|s| parse_run_mount(s)).collect()
}

/// Format a [`RunMount`] into its canonical deterministic string form (without `--mount=`).
pub fn canonical_mount_string(m: &RunMount) -> String {
    match m {
        RunMount::Cache(c) => canonical_cache_mount(c),
        RunMount::Bind(b) => canonical_bind_mount(b),
        RunMount::Tmpfs(t) => canonical_tmpfs_mount(t),
    }
}

fn canonical_cache_mount(c: &CacheMountSpec) -> String {
    let target = normalize_abs_mount_path(&c.target, "target").unwrap_or_else(|_| c.target.clone());
    let id = if c.id.is_empty() {
        target.as_str()
    } else {
        c.id.as_str()
    };
    let mut out = format!("type=cache,id={id},target={target}");
    if c.sharing != CacheSharing::Shared {
        out.push_str(",sharing=");
        out.push_str(c.sharing.as_str());
    }
    if c.read_only {
        out.push_str(",ro");
    }
    if let Some(uid) = c.uid {
        out.push_str(&format!(",uid={uid}"));
    }
    if let Some(gid) = c.gid {
        out.push_str(&format!(",gid={gid}"));
    }
    if let Some(mode) = c.mode {
        out.push_str(&format!(",mode={mode:04o}"));
    }
    if let Some(ref from) = c.from {
        out.push_str(",from=");
        out.push_str(from);
    }
    if let Some(ref source) = c.source {
        let norm_src = normalize_source_path(source).unwrap_or_else(|_| source.clone());
        out.push_str(",source=");
        out.push_str(&norm_src);
    }
    out
}

fn canonical_bind_mount(b: &BindMountSpec) -> String {
    let target = normalize_abs_mount_path(&b.target, "target").unwrap_or_else(|_| b.target.clone());
    let source = normalize_source_path(&b.source).unwrap_or_else(|_| b.source.clone());
    let mut out = format!("type=bind,target={target},source={source}");
    if let Some(ref from) = b.from {
        out.push_str(",from=");
        out.push_str(from);
    }
    if b.read_write {
        out.push_str(",rw");
    }
    out
}

fn canonical_tmpfs_mount(t: &TmpfsMountSpec) -> String {
    let target = normalize_abs_mount_path(&t.target, "target").unwrap_or_else(|_| t.target.clone());
    let mut out = format!("type=tmpfs,target={target}");
    if let Some(size) = t.size {
        out.push_str(&format!(",size={size}"));
    }
    out
}

fn mark_unique(
    seen: &mut HashSet<&'static str>,
    canonical_key: &'static str,
    raw: &str,
) -> Result<(), ImageError> {
    if !seen.insert(canonical_key) {
        return Err(ImageError::BuildPlan(format!(
            "duplicate or conflicting `{canonical_key}` option in RUN --mount={raw:?}"
        )));
    }
    Ok(())
}

fn require_val<'a>(key: &str, val_opt: Option<&'a str>, raw: &str) -> Result<&'a str, ImageError> {
    match val_opt {
        Some(v) if !v.is_empty() => Ok(v),
        _ => Err(ImageError::BuildPlan(format!(
            "RUN --mount option `{key}` requires a non-empty value in {raw:?}"
        ))),
    }
}

fn parse_mount_bool(key: &str, val_opt: Option<&str>) -> Result<bool, ImageError> {
    match val_opt {
        None | Some("true") | Some("1") => Ok(true),
        Some("false") | Some("0") => Ok(false),
        Some(other) => Err(ImageError::BuildPlan(format!(
            "invalid boolean value {other:?} for RUN --mount option `{key}`"
        ))),
    }
}

fn parse_u32_decimal(key: &str, val: &str) -> Result<u32, ImageError> {
    if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ImageError::BuildPlan(format!(
            "invalid integer value {val:?} for RUN --mount option `{key}`"
        )));
    }
    val.parse::<u32>().map_err(|_| {
        ImageError::BuildPlan(format!(
            "out-of-range integer value {val:?} for RUN --mount option `{key}`"
        ))
    })
}

fn parse_octal_mode(val: &str) -> Result<u32, ImageError> {
    if val.is_empty() || !val.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return Err(ImageError::BuildPlan(format!(
            "invalid octal mode {val:?} in RUN --mount"
        )));
    }
    let parsed = u32::from_str_radix(val, 8).map_err(|_| {
        ImageError::BuildPlan(format!("out-of-range octal mode {val:?} in RUN --mount"))
    })?;
    if parsed > 0o7777 {
        return Err(ImageError::BuildPlan(format!(
            "octal mode {val:?} exceeds maximum 0o7777 in RUN --mount"
        )));
    }
    Ok(parsed)
}

fn parse_byte_size(val: &str) -> Result<u64, ImageError> {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Err(ImageError::BuildPlan(
            "RUN --mount `size` cannot be empty".into(),
        ));
    }
    let digit_end = trimmed
        .bytes()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(trimmed.len());
    if digit_end == 0 {
        return Err(ImageError::BuildPlan(format!(
            "invalid byte size {val:?} in RUN --mount"
        )));
    }
    let num: u64 = trimmed[..digit_end].parse().map_err(|_| {
        ImageError::BuildPlan(format!("out-of-range byte size {val:?} in RUN --mount"))
    })?;
    let suffix = trimmed[digit_end..].to_ascii_lowercase();
    let mult: u64 = match suffix.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        other => {
            return Err(ImageError::BuildPlan(format!(
                "unsupported byte size suffix {other:?} in RUN --mount size {val:?}"
            )));
        }
    };
    num.checked_mul(mult).ok_or_else(|| {
        ImageError::BuildPlan(format!("byte size {val:?} overflows u64 in RUN --mount"))
    })
}

pub(crate) fn normalize_abs_mount_path(raw: &str, field: &str) -> Result<String, ImageError> {
    if raw.is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "RUN --mount `{field}` path cannot be empty"
        )));
    }
    if raw
        .bytes()
        .any(|b| b == 0 || b == b',' || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ImageError::BuildPlan(format!(
            "RUN --mount `{field}` path {raw:?} must not contain NUL, commas, whitespace, or control bytes"
        )));
    }
    if !raw.starts_with('/') {
        return Err(ImageError::BuildPlan(format!(
            "RUN --mount `{field}` path {raw:?} must be absolute"
        )));
    }
    let mut segs: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(ImageError::BuildPlan(format!(
                    "RUN --mount `{field}` path {raw:?} must not contain `..` traversal"
                )));
            }
            _ => segs.push(seg),
        }
    }
    if segs.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", segs.join("/")))
    }
}

pub(crate) fn normalize_source_path(raw: &str) -> Result<String, ImageError> {
    if raw.is_empty() {
        return Err(ImageError::BuildPlan(
            "RUN --mount `source` path cannot be empty".into(),
        ));
    }
    if raw
        .bytes()
        .any(|b| b == 0 || b == b',' || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ImageError::BuildPlan(format!(
            "RUN --mount `source` path {raw:?} must not contain NUL, commas, whitespace, or control bytes"
        )));
    }
    let abs = raw.starts_with('/');
    let mut segs: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(ImageError::BuildPlan(format!(
                    "RUN --mount `source` path {raw:?} must not contain `..` traversal"
                )));
            }
            _ => segs.push(seg),
        }
    }
    if abs {
        if segs.is_empty() {
            Ok("/".to_owned())
        } else {
            Ok(format!("/{}", segs.join("/")))
        }
    } else if segs.is_empty() {
        Ok(".".to_owned())
    } else {
        Ok(segs.join("/"))
    }
}

fn validate_mount_token(val: &str, field: &str) -> Result<(), ImageError> {
    if val.is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "RUN --mount `{field}` cannot be empty"
        )));
    }
    if val
        .bytes()
        .any(|b| b == 0 || b == b',' || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ImageError::BuildPlan(format!(
            "RUN --mount `{field}` value {val:?} must not contain NUL, commas, whitespace, or control bytes"
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "mounts_test.rs"]
mod tests;
