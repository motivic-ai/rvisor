//! Transaction files (`/run/rvisor/snapshot` and `/run/rvisor/fork`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::str::FromStr;

use crate::error::GuestError;
use crate::hold::validate_single_token;
use crate::json::JsonValue;

/// Identity returned by a snapshot or fork transaction file.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum Role {
    /// Reader is the original sandbox that initiated the transaction.
    Parent,
    /// Reader is a newly cloned sandbox resumed from the transaction.
    Clone,
}

impl Role {
    /// Canonical lowercase representation (`"parent"` or `"clone"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::Clone => "clone",
        }
    }

    /// Returns `true` if this role is [`Role::Parent`].
    pub const fn is_parent(self) -> bool {
        matches!(self, Self::Parent)
    }

    /// Returns `true` if this role is [`Role::Clone`].
    pub const fn is_clone(self) -> bool {
        matches!(self, Self::Clone)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "parent" => Ok(Self::Parent),
            "clone" => Ok(Self::Clone),
            other => Err(format!(
                "invalid transaction role `{other}` (expected `parent` or `clone`)"
            )),
        }
    }
}

/// Request written to `<guest_dir>/snapshot`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SnapshotRequest {
    /// Optional snapshot mode (for example `"durable"`, `"stop"`, `"fork"`, `"pass"`).
    pub mode: Option<String>,
    /// Additional key-value options sent with the transaction request.
    pub options: BTreeMap<String, String>,
}

impl SnapshotRequest {
    /// Construct a default snapshot request with no explicit mode or options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Construct a snapshot request with an explicit mode.
    pub fn with_mode(mode: impl Into<String>) -> Self {
        Self {
            mode: Some(mode.into()),
            options: BTreeMap::new(),
        }
    }

    /// Attach an additional key-value option to this snapshot request.
    pub fn option(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.insert(key.into(), value.into());
        self
    }

    /// Validate and encode the request into flat `<key> <value>` wire lines.
    pub fn format_wire(&self) -> Result<String, GuestError> {
        let mut out = String::from("action snapshot\n");
        if let Some(mode) = &self.mode {
            validate_single_token(mode, "snapshot mode")?;
            out.push_str("mode ");
            out.push_str(mode);
            out.push('\n');
        }
        format_extra_options(&self.options, &["action", "mode"], &mut out)?;
        Ok(out)
    }
}

/// Request written to `<guest_dir>/fork`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ForkRequest {
    /// Additional key-value options sent with the fork request.
    pub options: BTreeMap<String, String>,
}

impl ForkRequest {
    /// Construct a default fork request.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach an additional key-value option to this fork request.
    pub fn option(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.insert(key.into(), value.into());
        self
    }

    /// Validate and encode the request into flat `<key> <value>` wire lines.
    pub fn format_wire(&self) -> Result<String, GuestError> {
        let mut out = String::from("action fork\n");
        format_extra_options(&self.options, &["action"], &mut out)?;
        Ok(out)
    }
}

fn format_extra_options(
    options: &BTreeMap<String, String>,
    reserved_keys: &[&str],
    out: &mut String,
) -> Result<(), GuestError> {
    for (k, v) in options {
        validate_single_token(k, "transaction option key")?;
        if k.contains('=') {
            return Err(GuestError::invalid_input(format!(
                "transaction option key `{k}` must not contain `=`"
            )));
        }
        if reserved_keys.contains(&k.as_str()) {
            return Err(GuestError::invalid_input(format!(
                "transaction option key `{k}` is reserved"
            )));
        }
        validate_single_token(v, "transaction option value")?;
        out.push_str(k);
        out.push(' ');
        out.push_str(v);
        out.push('\n');
    }
    Ok(())
}

/// Structured result read back from a `<guest_dir>/snapshot` or `<guest_dir>/fork`
/// transaction file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransactionResult {
    /// Whether this reader resumed as the parent or as a clone.
    pub role: Role,
    /// Optional snapshot identifier assigned by the warden/control plane.
    pub snapshot_id: Option<String>,
    /// Optional manifest content digest associated with the snapshot or fork.
    pub manifest_digest: Option<String>,
    /// Any additional key-value fields returned by the transaction.
    pub extra: BTreeMap<String, String>,
}

impl TransactionResult {
    /// Returns `true` if the reader is [`Role::Parent`].
    pub const fn is_parent(&self) -> bool {
        self.role.is_parent()
    }

    /// Returns `true` if the reader is [`Role::Clone`].
    pub const fn is_clone(&self) -> bool {
        self.role.is_clone()
    }

    /// Return the `job_id` field from `extra`, if present.
    pub fn job_id(&self) -> Option<&str> {
        self.extra.get("job_id").map(String::as_str)
    }

    /// Parse a structured transaction response.
    ///
    /// Accepts `<key> <value>` lines, `<key>=<value>` lines, a bare
    /// `parent` / `clone` line, or a structured `error <message>` / `error=<message>`
    /// response (which returns [`GuestError::TransactionError`]). A `role` value is
    /// required for non-error responses.
    pub fn parse(content: &str, path: &Path) -> Result<Self, GuestError> {
        let mut role: Option<Role> = None;
        let mut snapshot_id: Option<String> = None;
        let mut manifest_digest: Option<String> = None;
        let mut extra = BTreeMap::new();

        for (idx, raw_line) in content.lines().enumerate() {
            let line_no = idx + 1;
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(message) = parse_error_line(line) {
                return Err(GuestError::transaction_error(path, message));
            }

            let (key, value) = parse_tx_line(line, path, line_no)?;
            match key {
                "role" => {
                    let parsed = value
                        .parse::<Role>()
                        .map_err(|msg| GuestError::parse(path, Some(line_no), msg))?;
                    if let Some(existing) = role {
                        return Err(GuestError::parse(
                            path,
                            Some(line_no),
                            format!(
                                "duplicate `role` field (previous `{existing}`, found `{parsed}`)"
                            ),
                        ));
                    }
                    role = Some(parsed);
                }
                "snapshot_id" => {
                    snapshot_id = Some(value.to_owned());
                }
                "manifest_digest" => {
                    manifest_digest = Some(value.to_owned());
                }
                "manifest" if manifest_digest.is_none() => {
                    manifest_digest = Some(value.to_owned());
                }
                other => {
                    extra.insert(other.to_owned(), value.to_owned());
                }
            }
        }

        let Some(role) = role else {
            return Err(GuestError::parse(
                path,
                None,
                "missing required `role` field (`parent` or `clone`)",
            ));
        };

        Ok(Self {
            role,
            snapshot_id,
            manifest_digest,
            extra,
        })
    }

    /// Encode this transaction result as a JSON object.
    pub fn to_json(&self) -> JsonValue {
        let extra_entries = self
            .extra
            .iter()
            .map(|(k, v)| (k.clone(), JsonValue::str(v.clone())))
            .collect();
        JsonValue::Object(vec![
            ("role".into(), JsonValue::str(self.role.as_str())),
            (
                "snapshot_id".into(),
                JsonValue::opt_str(self.snapshot_id.as_deref()),
            ),
            (
                "manifest_digest".into(),
                JsonValue::opt_str(self.manifest_digest.as_deref()),
            ),
            ("extra".into(), JsonValue::Object(extra_entries)),
        ])
    }
}

fn parse_error_line(line: &str) -> Option<&str> {
    if let Some(rest) = line.strip_prefix("error=") {
        let msg = rest.trim();
        if !msg.is_empty() {
            return Some(msg);
        }
    }
    if let Some(rest) = line.strip_prefix("error")
        && rest.starts_with(|c: char| c.is_ascii_whitespace())
    {
        let msg = rest.trim();
        if !msg.is_empty() {
            return Some(msg);
        }
    }
    None
}

fn parse_tx_line<'a>(
    line: &'a str,
    path: &Path,
    line_no: usize,
) -> Result<(&'a str, &'a str), GuestError> {
    let mut parts = line.split_ascii_whitespace();
    let Some(first) = parts.next() else {
        return Err(GuestError::parse(path, Some(line_no), "empty line"));
    };

    if let Some(second) = parts.next() {
        if let Some(extra) = parts.next() {
            return Err(GuestError::parse(
                path,
                Some(line_no),
                format!("unexpected trailing token `{extra}`"),
            ));
        }
        return Ok((first, second));
    }

    if let Some((k, v)) = first.split_once('=')
        && !k.is_empty()
        && !v.is_empty()
    {
        return Ok((k, v));
    }

    if first == "parent" || first == "clone" {
        return Ok(("role", first));
    }

    Err(GuestError::parse(
        path,
        Some(line_no),
        format!("expected `<key> <value>`, `<key>=<value>`, or `parent`/`clone`, found `{first}`"),
    ))
}

/// Execute a single-fd read-write (`O_RDWR`) transaction against `path`.
pub(crate) fn run_transaction_file(
    guest_dir: &Path,
    path: &Path,
    request_wire: &str,
) -> Result<TransactionResult, GuestError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;

    execute_transaction_io(&mut file, request_wire, guest_dir, path)
}

/// Core single-handle transaction protocol: write request, flush, seek to 0
/// (tolerating non-seekable special files), read response, and parse.
pub(crate) fn execute_transaction_io<F>(
    stream: &mut F,
    request_wire: &str,
    guest_dir: &Path,
    path: &Path,
) -> Result<TransactionResult, GuestError>
where
    F: Read + Write + Seek,
{
    stream
        .write_all(request_wire.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;

    if let Err(err) = stream.seek(SeekFrom::Start(0))
        && err.kind() != io::ErrorKind::NotSeekable
    {
        return Err(GuestError::from_guest_io(
            guest_dir,
            path.to_path_buf(),
            err,
        ));
    }

    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| GuestError::from_guest_io(guest_dir, path.to_path_buf(), e))?;

    TransactionResult::parse(&response, path)
}
