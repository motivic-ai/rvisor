//! Typed request, option, and response models for direct sandbox filesystem APIs (`#2893`).

use std::fmt;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};

/// Maximum UTF-8 byte length of a guest filesystem path (`4096` bytes).
pub const MAX_FS_PATH_BYTES: usize = rvisor_protocol::runtime_fs::MAX_FS_PATH_BYTES;

/// Validate a non-empty guest filesystem path (`1..=MAX_FS_PATH_BYTES`, no interior NUL).
pub fn validate_fs_path(path: &str, field: &str) -> Result<()> {
    if path.is_empty() {
        return Err(Error::InvalidInput(format!("{field} must not be empty")));
    }
    if path.len() > MAX_FS_PATH_BYTES {
        return Err(Error::InvalidInput(format!(
            "{field} exceeds maximum length of {MAX_FS_PATH_BYTES} bytes (got {})",
            path.len()
        )));
    }
    if path.as_bytes().contains(&0) {
        return Err(Error::InvalidInput(format!(
            "{field} must not contain NUL bytes"
        )));
    }
    rvisor_protocol::runtime_fs::validate_fs_path(path, "path")
        .map_err(|_| Error::InvalidInput(format!("invalid {field}")))
}

/// Guest filesystem object kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FsFileKind {
    Regular,
    Directory,
    Symlink,
    Fifo,
    CharDev,
    BlockDev,
    Socket,
    Other,
}

impl FsFileKind {
    /// Canonical wire string for this file kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Regular => "regular",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Fifo => "fifo",
            Self::CharDev => "char_dev",
            Self::BlockDev => "block_dev",
            Self::Socket => "socket",
            Self::Other => "other",
        }
    }

    /// Parse a wire string into [`FsFileKind`].
    pub fn from_wire_str(raw: &str) -> Result<Self> {
        match raw {
            "regular" => Ok(Self::Regular),
            "directory" => Ok(Self::Directory),
            "symlink" => Ok(Self::Symlink),
            "fifo" => Ok(Self::Fifo),
            "char_dev" => Ok(Self::CharDev),
            "block_dev" => Ok(Self::BlockDev),
            "socket" => Ok(Self::Socket),
            "other" => Ok(Self::Other),
            other => Err(Error::Protocol(format!("unknown fs file kind `{other}`"))),
        }
    }
}

impl fmt::Display for FsFileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Metadata returned by `GET /v1/sandboxes/{job_id}/fs/stat`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsStat {
    pub kind: FsFileKind,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub ino: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub symlink_target: Option<String>,
}

impl FsStat {
    /// Serialize this stat response to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("kind".into(), JsonValue::from(self.kind.as_str()));
        obj.insert("size".into(), JsonValue::from(self.size));
        obj.insert("mode".into(), JsonValue::from(self.mode));
        obj.insert("uid".into(), JsonValue::from(self.uid));
        obj.insert("gid".into(), JsonValue::from(self.gid));
        obj.insert("nlink".into(), JsonValue::from(self.nlink));
        obj.insert("ino".into(), JsonValue::from(self.ino));
        obj.insert("atime_ns".into(), JsonValue::from(self.atime_ns));
        obj.insert("mtime_ns".into(), JsonValue::from(self.mtime_ns));
        obj.insert("ctime_ns".into(), JsonValue::from(self.ctime_ns));
        if let Some(ref target) = self.symlink_target {
            obj.insert("symlink_target".into(), JsonValue::from(target.as_str()));
        }
        JsonValue::Object(obj)
    }

    /// Parse [`FsStat`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for FsStat".into()))?;
        let kind = FsFileKind::from_wire_str(req_str(obj, "kind", "FsStat")?)?;
        let size = req_u64(obj, "size", "FsStat")?;
        let mode = req_u32(obj, "mode", "FsStat")?;
        let uid = req_u32(obj, "uid", "FsStat")?;
        let gid = req_u32(obj, "gid", "FsStat")?;
        let nlink = req_u64(obj, "nlink", "FsStat")?;
        let ino = req_u64(obj, "ino", "FsStat")?;
        let atime_ns = req_i64(obj, "atime_ns", "FsStat")?;
        let mtime_ns = req_i64(obj, "mtime_ns", "FsStat")?;
        let ctime_ns = req_i64(obj, "ctime_ns", "FsStat")?;
        let symlink_target = opt_str(obj, "symlink_target", "FsStat")?;
        Ok(Self {
            kind,
            size,
            mode,
            uid,
            gid,
            nlink,
            ino,
            atime_ns,
            mtime_ns,
            ctime_ns,
            symlink_target,
        })
    }
}

/// Directory entry returned inside [`FsLsResponse`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsDirEntry {
    pub name: String,
    pub kind: FsFileKind,
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
}

impl FsDirEntry {
    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(self.name.as_str()));
        obj.insert("kind".into(), JsonValue::from(self.kind.as_str()));
        obj.insert("ino".into(), JsonValue::from(self.ino));
        obj.insert("size".into(), JsonValue::from(self.size));
        obj.insert("mode".into(), JsonValue::from(self.mode));
        obj.insert("mtime_ns".into(), JsonValue::from(self.mtime_ns));
        JsonValue::Object(obj)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for FsDirEntry".into()))?;
        Ok(Self {
            name: req_str(obj, "name", "FsDirEntry")?.to_owned(),
            kind: FsFileKind::from_wire_str(req_str(obj, "kind", "FsDirEntry")?)?,
            ino: req_u64(obj, "ino", "FsDirEntry")?,
            size: req_u64(obj, "size", "FsDirEntry")?,
            mode: req_u32(obj, "mode", "FsDirEntry")?,
            mtime_ns: req_i64(obj, "mtime_ns", "FsDirEntry")?,
        })
    }
}

/// Response returned by `GET /v1/sandboxes/{job_id}/fs/ls`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsLsResponse {
    pub path: String,
    pub entries: Vec<FsDirEntry>,
}

impl FsLsResponse {
    /// Serialize this listing to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("path".into(), JsonValue::from(self.path.as_str()));
        obj.insert(
            "entries".into(),
            JsonValue::Array(self.entries.iter().map(FsDirEntry::to_json_value).collect()),
        );
        JsonValue::Object(obj)
    }

    /// Parse [`FsLsResponse`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for FsLsResponse".into()))?;
        let path = req_str(obj, "path", "FsLsResponse")?.to_owned();
        let raw_entries = obj
            .get("entries")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| Error::Protocol("missing `entries` array in FsLsResponse".into()))?;
        let mut entries = Vec::with_capacity(raw_entries.len());
        for item in raw_entries {
            entries.push(FsDirEntry::from_json_value(item)?);
        }
        Ok(Self { path, entries })
    }
}

/// Request body for `POST /v1/sandboxes/{job_id}/fs/mkdir`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsMkdirRequest {
    pub path: String,
    pub mode: Option<u32>,
    pub parents: bool,
    pub as_root: bool,
}

impl FsMkdirRequest {
    /// Create a new `mkdir` request for `path`.
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            mode: None,
            parents: false,
            as_root: false,
        }
    }

    /// Set the POSIX permission mode bits (e.g. `0o755`).
    pub fn with_mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Create missing parent directories (`mkdir -p`).
    pub fn with_parents(mut self, parents: bool) -> Self {
        self.parents = parents;
        self
    }

    /// Execute the operation with root credentials in the guest.
    pub fn with_as_root(mut self, as_root: bool) -> Self {
        self.as_root = as_root;
        self
    }

    /// Validate all fields before sending.
    pub fn validate(&self) -> Result<()> {
        validate_fs_path(&self.path, "path")
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = JsonObject::new();
        obj.insert("path".into(), JsonValue::from(self.path.as_str()));
        if let Some(mode) = self.mode {
            obj.insert("mode".into(), JsonValue::from(mode));
        }
        if self.parents {
            obj.insert("parents".into(), JsonValue::from(true));
        }
        if self.as_root {
            obj.insert("as_root".into(), JsonValue::from(true));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Request body for `POST /v1/sandboxes/{job_id}/fs/mv`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsMvRequest {
    pub src: String,
    pub dst: String,
    pub replace: bool,
    pub as_root: bool,
}

impl FsMvRequest {
    /// Create a new rename/move request from `src` to `dst`.
    pub fn new(src: impl Into<String>, dst: impl Into<String>) -> Self {
        Self {
            src: src.into(),
            dst: dst.into(),
            replace: false,
            as_root: false,
        }
    }

    /// Allow replacing an existing destination entry.
    pub fn with_replace(mut self, replace: bool) -> Self {
        self.replace = replace;
        self
    }

    /// Execute the operation with root credentials in the guest.
    pub fn with_as_root(mut self, as_root: bool) -> Self {
        self.as_root = as_root;
        self
    }

    /// Validate both paths before sending.
    pub fn validate(&self) -> Result<()> {
        validate_fs_path(&self.src, "src")?;
        validate_fs_path(&self.dst, "dst")
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = JsonObject::new();
        obj.insert("src".into(), JsonValue::from(self.src.as_str()));
        obj.insert("dst".into(), JsonValue::from(self.dst.as_str()));
        if self.replace {
            obj.insert("replace".into(), JsonValue::from(true));
        }
        if self.as_root {
            obj.insert("as_root".into(), JsonValue::from(true));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Response returned by `mkdir`, `mv`, and `write` filesystem endpoints.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsOpResponse {
    pub ok: bool,
    pub path: String,
}

impl FsOpResponse {
    /// Serialize this response to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("ok".into(), JsonValue::from(self.ok));
        obj.insert("path".into(), JsonValue::from(self.path.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse [`FsOpResponse`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for FsOpResponse".into()))?;
        let ok = obj
            .get("ok")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `ok` boolean in FsOpResponse".into()))?;
        let path = req_str(obj, "path", "FsOpResponse")?.to_owned();
        Ok(Self { ok, path })
    }
}

/// Filesystem watch event kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FsWatchEventKind {
    Created,
    Modified,
    Deleted,
    Renamed,
    AttrChanged,
    Overflow,
}

impl FsWatchEventKind {
    /// Canonical wire string for this watch event kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::AttrChanged => "attr_changed",
            Self::Overflow => "overflow",
        }
    }

    /// Parse a wire string into [`FsWatchEventKind`].
    pub fn from_wire_str(raw: &str) -> Result<Self> {
        match raw {
            "created" => Ok(Self::Created),
            "modified" => Ok(Self::Modified),
            "deleted" => Ok(Self::Deleted),
            "renamed" => Ok(Self::Renamed),
            "attr_changed" => Ok(Self::AttrChanged),
            "overflow" => Ok(Self::Overflow),
            other => Err(Error::Protocol(format!(
                "unknown fs watch event kind `{other}`"
            ))),
        }
    }
}

impl fmt::Display for FsWatchEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One event yielded by `GET /v1/sandboxes/{job_id}/fs/watch`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsWatchEvent {
    pub watch_id: u64,
    pub seq: u64,
    pub kind: FsWatchEventKind,
    pub path: String,
    pub old_path: Option<String>,
    pub is_dir: bool,
}

impl FsWatchEvent {
    /// Serialize this watch event to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("watch_id".into(), JsonValue::from(self.watch_id));
        obj.insert("seq".into(), JsonValue::from(self.seq));
        obj.insert("kind".into(), JsonValue::from(self.kind.as_str()));
        obj.insert("path".into(), JsonValue::from(self.path.as_str()));
        if let Some(ref old) = self.old_path {
            obj.insert("old_path".into(), JsonValue::from(old.as_str()));
        }
        obj.insert("is_dir".into(), JsonValue::from(self.is_dir));
        JsonValue::Object(obj)
    }

    /// Parse [`FsWatchEvent`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for FsWatchEvent".into()))?;
        let watch_id = req_u64(obj, "watch_id", "FsWatchEvent")?;
        let seq = req_u64(obj, "seq", "FsWatchEvent")?;
        let kind = FsWatchEventKind::from_wire_str(req_str(obj, "kind", "FsWatchEvent")?)?;
        let path = req_str(obj, "path", "FsWatchEvent")?.to_owned();
        let old_path = opt_str(obj, "old_path", "FsWatchEvent")?;
        let is_dir = obj
            .get("is_dir")
            .and_then(JsonValue::as_bool)
            .ok_or_else(|| Error::Protocol("missing `is_dir` boolean in FsWatchEvent".into()))?;
        Ok(Self {
            watch_id,
            seq,
            kind,
            path,
            old_path,
            is_dir,
        })
    }
}

/// Options for `SandboxFs::stat`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsStatOptions {
    pub follow_symlinks: bool,
    pub as_root: bool,
}

/// Options for `SandboxFs::ls`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsLsOptions {
    pub as_root: bool,
}

/// Options for `SandboxFs::rm`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsRmOptions {
    pub recursive: bool,
    pub force: bool,
    pub as_root: bool,
}

/// Options for `SandboxFs::read` / `SandboxFs::read_text`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsReadOptions {
    pub offset: Option<u64>,
    pub max_bytes: Option<u64>,
    pub as_root: bool,
}

/// Options for `SandboxFs::write` / `SandboxFs::write_text`.
///
/// `atomic` defaults to `true`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsWriteOptions {
    pub atomic: bool,
    pub mode: Option<u32>,
    pub create_parents: bool,
    pub as_root: bool,
}

impl Default for FsWriteOptions {
    fn default() -> Self {
        Self {
            atomic: true,
            mode: None,
            create_parents: false,
            as_root: false,
        }
    }
}

/// Options for `SandboxFs::watch`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FsWatchOptions {
    pub recursive: bool,
    pub as_root: bool,
}

fn req_str<'a>(obj: &'a JsonObject, key: &str, ctx: &str) -> Result<&'a str> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol(format!("missing string `{key}` in {ctx}")))
}

fn opt_str(obj: &JsonObject, key: &str, ctx: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => {
            v.as_str().map(ToOwned::to_owned).map(Some).ok_or_else(|| {
                Error::Protocol(format!("invalid `{key}` in {ctx}: expected string"))
            })
        }
    }
}

fn req_u64(obj: &JsonObject, key: &str, ctx: &str) -> Result<u64> {
    obj.get(key)
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::Protocol(format!("missing u64 `{key}` in {ctx}")))
}

fn req_u32(obj: &JsonObject, key: &str, ctx: &str) -> Result<u32> {
    let v = req_u64(obj, key, ctx)?;
    u32::try_from(v).map_err(|_| Error::Protocol(format!("`{key}` in {ctx} overflows u32: {v}")))
}

fn req_i64(obj: &JsonObject, key: &str, ctx: &str) -> Result<i64> {
    obj.get(key)
        .and_then(JsonValue::as_i64)
        .ok_or_else(|| Error::Protocol(format!("missing i64 `{key}` in {ctx}")))
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
