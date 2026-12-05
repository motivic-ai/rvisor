//! Typed request, response, and stream event models for unified `ExecHandle` (`#2894`).

use std::collections::BTreeMap;
use std::fmt;

use crate::error::{Error, Result};
use crate::json::{JsonObject, JsonValue, parse_json};

/// Maximum per-stream output ring buffer size accepted by `exec/start` (`16 MiB`).
pub const MAX_EXEC_BUFFER_BYTES: u32 = rvisor_protocol::runtime_exec_handle::MAX_EXEC_BUFFER_BYTES;

/// Validate a POSIX signal number (`1..=64`).
pub fn validate_exec_signal(signal: i32) -> Result<i32> {
    if !(1..=64).contains(&signal) {
        return Err(Error::InvalidInput(format!(
            "signal must be in 1..=64, got {signal}"
        )));
    }
    Ok(signal)
}

/// Lifecycle state of a managed exec session.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExecStateKind {
    Running,
    Exited,
    Failed,
}

impl ExecStateKind {
    /// Canonical wire string for this exec state.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Failed => "failed",
        }
    }

    /// Parse a wire string into [`ExecStateKind`].
    pub fn from_wire_str(raw: &str) -> Result<Self> {
        match raw {
            "running" => Ok(Self::Running),
            "exited" => Ok(Self::Exited),
            "failed" => Ok(Self::Failed),
            other => Err(Error::Protocol(format!("unknown exec state `{other}`"))),
        }
    }

    /// Returns `true` when the exec session has reached a terminal state.
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

impl fmt::Display for ExecStateKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Output stream identifier for streaming exec events.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ExecStreamKind {
    Stdout,
    Stderr,
}

impl ExecStreamKind {
    /// Canonical wire string for this output stream.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    /// Parse a wire string into [`ExecStreamKind`].
    pub fn from_wire_str(raw: &str) -> Result<Self> {
        match raw {
            "stdout" => Ok(Self::Stdout),
            "stderr" => Ok(Self::Stderr),
            other => Err(Error::Protocol(format!(
                "unknown exec stream kind `{other}`"
            ))),
        }
    }
}

impl fmt::Display for ExecStreamKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Request body for `POST /v1/sandboxes/{job_id}/exec/start`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExecStartRequest {
    pub command: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub timeout_ms: Option<u64>,
    pub stdin: Option<String>,
    pub detached: bool,
    pub stream: bool,
    pub max_output_buffer_bytes: Option<u32>,
}

impl ExecStartRequest {
    /// Create a new managed exec request with the given argv.
    pub fn new<I, S>(command: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            command: command.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// Add one environment variable (`KEY=VALUE`).
    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    /// Set the working directory inside the sandbox.
    pub fn with_workdir(mut self, workdir: impl Into<String>) -> Self {
        self.workdir = Some(workdir.into());
        self
    }

    /// Set the exec timeout in milliseconds (`1..=MAX_EXEC_TIMEOUT_MS`).
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// Provide optional UTF-8 stdin payload.
    pub fn with_stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    /// Run detached in the background.
    pub fn with_detached(mut self, detached: bool) -> Self {
        self.detached = detached;
        self
    }

    /// Enable live output streaming.
    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    /// Set the per-stream output ring buffer cap (`<= 16 MiB`).
    pub fn with_max_output_buffer_bytes(mut self, bytes: u32) -> Self {
        self.max_output_buffer_bytes = Some(bytes);
        self
    }

    /// Validate all bounded request fields before sending.
    pub fn validate(&self) -> Result<()> {
        if self.command.is_empty() {
            return Err(Error::InvalidInput("exec command must not be empty".into()));
        }
        if self.command[0].is_empty() {
            return Err(Error::InvalidInput(
                "exec command executable must not be empty".into(),
            ));
        }
        for arg in &self.command {
            if arg.as_bytes().contains(&0) {
                return Err(Error::InvalidInput(
                    "exec command argument must not contain NUL bytes".into(),
                ));
            }
        }
        for (k, v) in &self.env {
            if k.is_empty() || k.contains('=') || k.as_bytes().contains(&0) {
                return Err(Error::InvalidInput(format!("invalid exec env key `{k}`")));
            }
            if v.as_bytes().contains(&0) {
                return Err(Error::InvalidInput(format!(
                    "exec env value for `{k}` must not contain NUL bytes"
                )));
            }
        }
        if let Some(ref wd) = self.workdir
            && (wd.is_empty() || wd.as_bytes().contains(&0))
        {
            return Err(Error::InvalidInput(
                "exec workdir must be non-empty and contain no NUL bytes".into(),
            ));
        }
        if let Some(ms) = self.timeout_ms
            && (ms == 0 || ms > rvisor_protocol::MAX_EXEC_TIMEOUT_MS)
        {
            return Err(Error::InvalidInput(format!(
                "exec timeout_ms must be in 1..={}, got {ms}",
                rvisor_protocol::MAX_EXEC_TIMEOUT_MS
            )));
        }
        if let Some(max_buf) = self.max_output_buffer_bytes
            && max_buf > MAX_EXEC_BUFFER_BYTES
        {
            return Err(Error::InvalidInput(format!(
                "max_output_buffer_bytes must be <= {MAX_EXEC_BUFFER_BYTES}, got {max_buf}"
            )));
        }
        Ok(())
    }

    pub(crate) fn to_json_value(&self) -> Result<JsonValue> {
        self.validate()?;
        let mut obj = JsonObject::new();
        obj.insert(
            "command".into(),
            JsonValue::Array(
                self.command
                    .iter()
                    .map(|s| JsonValue::from(s.as_str()))
                    .collect(),
            ),
        );
        if !self.env.is_empty() {
            let mut env_obj = JsonObject::new();
            for (k, v) in &self.env {
                env_obj.insert(k.clone(), JsonValue::from(v.as_str()));
            }
            obj.insert("env".into(), JsonValue::Object(env_obj));
        }
        if let Some(ref wd) = self.workdir {
            obj.insert("workdir".into(), JsonValue::from(wd.as_str()));
        }
        if let Some(ms) = self.timeout_ms {
            obj.insert("timeout_ms".into(), JsonValue::from(ms));
        }
        if let Some(ref stdin) = self.stdin {
            obj.insert("stdin".into(), JsonValue::from(stdin.as_str()));
        }
        if self.detached {
            obj.insert("detached".into(), JsonValue::from(true));
        }
        if self.stream {
            obj.insert("stream".into(), JsonValue::from(true));
        }
        if let Some(max_buf) = self.max_output_buffer_bytes {
            obj.insert("max_output_buffer_bytes".into(), JsonValue::from(max_buf));
        }
        Ok(JsonValue::Object(obj))
    }
}

/// Response returned by `POST /v1/sandboxes/{job_id}/exec/start`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecStartedResponse {
    pub exec_id: String,
    pub pid: Option<u32>,
    pub state: ExecStateKind,
}

impl ExecStartedResponse {
    /// Serialize this response to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("exec_id".into(), JsonValue::from(self.exec_id.as_str()));
        if let Some(pid) = self.pid {
            obj.insert("pid".into(), JsonValue::from(pid));
        }
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        JsonValue::Object(obj)
    }

    /// Parse [`ExecStartedResponse`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val.as_object().ok_or_else(|| {
            Error::Protocol("expected JSON object for ExecStartedResponse".into())
        })?;
        let exec_id = req_non_empty_str(obj, "exec_id", "ExecStartedResponse")?.to_owned();
        let pid = opt_u32(obj, "pid", "ExecStartedResponse")?;
        let state = ExecStateKind::from_wire_str(req_str(obj, "state", "ExecStartedResponse")?)?;
        Ok(Self {
            exec_id,
            pid,
            state,
        })
    }
}

/// Response returned by `GET /v1/sandboxes/{job_id}/exec/{exec_id}`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecStatusResponse {
    pub exec_id: String,
    pub state: ExecStateKind,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub error_code: Option<i32>,
    pub error_message: Option<String>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_dropped_bytes: u64,
    pub stderr_dropped_bytes: u64,
}

impl ExecStatusResponse {
    /// Returns `true` if the exec session is no longer running.
    pub const fn is_done(&self) -> bool {
        self.state.is_terminal()
    }

    /// Serialize this status response to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("exec_id".into(), JsonValue::from(self.exec_id.as_str()));
        obj.insert("state".into(), JsonValue::from(self.state.as_str()));
        if let Some(pid) = self.pid {
            obj.insert("pid".into(), JsonValue::from(pid));
        }
        if let Some(exit_code) = self.exit_code {
            obj.insert("exit_code".into(), JsonValue::from(exit_code));
        }
        if let Some(signal) = self.signal {
            obj.insert("signal".into(), JsonValue::from(signal));
        }
        if let Some(error_code) = self.error_code {
            obj.insert("error_code".into(), JsonValue::from(error_code));
        }
        if let Some(ref error_message) = self.error_message {
            obj.insert(
                "error_message".into(),
                JsonValue::from(error_message.as_str()),
            );
        }
        obj.insert("stdout_bytes".into(), JsonValue::from(self.stdout_bytes));
        obj.insert("stderr_bytes".into(), JsonValue::from(self.stderr_bytes));
        obj.insert(
            "stdout_dropped_bytes".into(),
            JsonValue::from(self.stdout_dropped_bytes),
        );
        obj.insert(
            "stderr_dropped_bytes".into(),
            JsonValue::from(self.stderr_dropped_bytes),
        );
        JsonValue::Object(obj)
    }

    /// Parse [`ExecStatusResponse`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ExecStatusResponse".into()))?;
        Ok(Self {
            exec_id: req_non_empty_str(obj, "exec_id", "ExecStatusResponse")?.to_owned(),
            state: ExecStateKind::from_wire_str(req_str(obj, "state", "ExecStatusResponse")?)?,
            pid: opt_u32(obj, "pid", "ExecStatusResponse")?,
            exit_code: opt_i32(obj, "exit_code", "ExecStatusResponse")?,
            signal: opt_i32(obj, "signal", "ExecStatusResponse")?,
            error_code: opt_i32(obj, "error_code", "ExecStatusResponse")?,
            error_message: opt_str(obj, "error_message", "ExecStatusResponse")?,
            stdout_bytes: req_u64(obj, "stdout_bytes", "ExecStatusResponse")?,
            stderr_bytes: req_u64(obj, "stderr_bytes", "ExecStatusResponse")?,
            stdout_dropped_bytes: req_u64(obj, "stdout_dropped_bytes", "ExecStatusResponse")?,
            stderr_dropped_bytes: req_u64(obj, "stderr_dropped_bytes", "ExecStatusResponse")?,
        })
    }
}

/// Query parameters for `GET /v1/sandboxes/{job_id}/exec/{exec_id}/output`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExecOutputRequest {
    pub stdout_offset: Option<u64>,
    pub stderr_offset: Option<u64>,
    pub max_bytes: Option<u64>,
}

/// Response returned by `GET /v1/sandboxes/{job_id}/exec/{exec_id}/output`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecOutputResponse {
    pub exec_id: String,
    pub stdout: String,
    pub stdout_offset: u64,
    pub stdout_next_offset: u64,
    pub stderr: String,
    pub stderr_offset: u64,
    pub stderr_next_offset: u64,
    pub done: bool,
}

impl ExecOutputResponse {
    /// Serialize this output slice to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("exec_id".into(), JsonValue::from(self.exec_id.as_str()));
        obj.insert("stdout".into(), JsonValue::from(self.stdout.as_str()));
        obj.insert("stdout_offset".into(), JsonValue::from(self.stdout_offset));
        obj.insert(
            "stdout_next_offset".into(),
            JsonValue::from(self.stdout_next_offset),
        );
        obj.insert("stderr".into(), JsonValue::from(self.stderr.as_str()));
        obj.insert("stderr_offset".into(), JsonValue::from(self.stderr_offset));
        obj.insert(
            "stderr_next_offset".into(),
            JsonValue::from(self.stderr_next_offset),
        );
        obj.insert("done".into(), JsonValue::from(self.done));
        JsonValue::Object(obj)
    }

    /// Parse [`ExecOutputResponse`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ExecOutputResponse".into()))?;
        Ok(Self {
            exec_id: req_non_empty_str(obj, "exec_id", "ExecOutputResponse")?.to_owned(),
            stdout: req_str(obj, "stdout", "ExecOutputResponse")?.to_owned(),
            stdout_offset: req_u64(obj, "stdout_offset", "ExecOutputResponse")?,
            stdout_next_offset: req_u64(obj, "stdout_next_offset", "ExecOutputResponse")?,
            stderr: req_str(obj, "stderr", "ExecOutputResponse")?.to_owned(),
            stderr_offset: req_u64(obj, "stderr_offset", "ExecOutputResponse")?,
            stderr_next_offset: req_u64(obj, "stderr_next_offset", "ExecOutputResponse")?,
            done: obj
                .get("done")
                .and_then(JsonValue::as_bool)
                .ok_or_else(|| {
                    Error::Protocol("missing `done` boolean in ExecOutputResponse".into())
                })?,
        })
    }
}

/// Response returned by `POST /v1/sandboxes/{job_id}/exec/{exec_id}/kill`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecKillResponse {
    pub exec_id: String,
    pub signaled: bool,
    pub signal: i32,
}

impl ExecKillResponse {
    /// Serialize this kill response to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("exec_id".into(), JsonValue::from(self.exec_id.as_str()));
        obj.insert("signaled".into(), JsonValue::from(self.signaled));
        obj.insert("signal".into(), JsonValue::from(self.signal));
        JsonValue::Object(obj)
    }

    /// Parse [`ExecKillResponse`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ExecKillResponse".into()))?;
        Ok(Self {
            exec_id: req_non_empty_str(obj, "exec_id", "ExecKillResponse")?.to_owned(),
            signaled: obj
                .get("signaled")
                .and_then(JsonValue::as_bool)
                .ok_or_else(|| {
                    Error::Protocol("missing `signaled` boolean in ExecKillResponse".into())
                })?,
            signal: req_i32(obj, "signal", "ExecKillResponse")?,
        })
    }
}

/// One event yielded by `GET /v1/sandboxes/{job_id}/exec/{exec_id}/stream`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecStreamEvent {
    Chunk {
        exec_id: String,
        stream: ExecStreamKind,
        offset: u64,
        data: String,
    },
    Truncated {
        exec_id: String,
        stream: ExecStreamKind,
        dropped_until: u64,
    },
    Done {
        exec_id: String,
        state: ExecStateKind,
        exit_code: Option<i32>,
        signal: Option<i32>,
        error_code: Option<i32>,
        error_message: Option<String>,
    },
}

impl ExecStreamEvent {
    /// Serialize this stream event to a compact JSON string.
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_json_string()
    }

    pub(crate) fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        match self {
            Self::Chunk {
                exec_id,
                stream,
                offset,
                data,
            } => {
                obj.insert("type".into(), JsonValue::from("chunk"));
                obj.insert("exec_id".into(), JsonValue::from(exec_id.as_str()));
                obj.insert("stream".into(), JsonValue::from(stream.as_str()));
                obj.insert("offset".into(), JsonValue::from(*offset));
                obj.insert("data".into(), JsonValue::from(data.as_str()));
            }
            Self::Truncated {
                exec_id,
                stream,
                dropped_until,
            } => {
                obj.insert("type".into(), JsonValue::from("truncated"));
                obj.insert("exec_id".into(), JsonValue::from(exec_id.as_str()));
                obj.insert("stream".into(), JsonValue::from(stream.as_str()));
                obj.insert("dropped_until".into(), JsonValue::from(*dropped_until));
            }
            Self::Done {
                exec_id,
                state,
                exit_code,
                signal,
                error_code,
                error_message,
            } => {
                obj.insert("type".into(), JsonValue::from("done"));
                obj.insert("exec_id".into(), JsonValue::from(exec_id.as_str()));
                obj.insert("state".into(), JsonValue::from(state.as_str()));
                if let Some(code) = exit_code {
                    obj.insert("exit_code".into(), JsonValue::from(*code));
                }
                if let Some(sig) = signal {
                    obj.insert("signal".into(), JsonValue::from(*sig));
                }
                if let Some(code) = error_code {
                    obj.insert("error_code".into(), JsonValue::from(*code));
                }
                if let Some(msg) = error_message {
                    obj.insert("error_message".into(), JsonValue::from(msg.as_str()));
                }
            }
        }
        JsonValue::Object(obj)
    }

    /// Parse [`ExecStreamEvent`] from a JSON string.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let val = parse_json(s.trim())?;
        Self::from_json_value(&val)
    }

    pub(crate) fn from_json_value(val: &JsonValue) -> Result<Self> {
        let obj = val
            .as_object()
            .ok_or_else(|| Error::Protocol("expected JSON object for ExecStreamEvent".into()))?;
        let kind = req_str(obj, "type", "ExecStreamEvent")?;
        let exec_id = req_non_empty_str(obj, "exec_id", "ExecStreamEvent")?.to_owned();
        match kind {
            "chunk" => Ok(Self::Chunk {
                exec_id,
                stream: ExecStreamKind::from_wire_str(req_str(obj, "stream", "ExecStreamEvent")?)?,
                offset: req_u64(obj, "offset", "ExecStreamEvent")?,
                data: req_str(obj, "data", "ExecStreamEvent")?.to_owned(),
            }),
            "truncated" => Ok(Self::Truncated {
                exec_id,
                stream: ExecStreamKind::from_wire_str(req_str(obj, "stream", "ExecStreamEvent")?)?,
                dropped_until: req_u64(obj, "dropped_until", "ExecStreamEvent")?,
            }),
            "done" => Ok(Self::Done {
                exec_id,
                state: ExecStateKind::from_wire_str(req_str(obj, "state", "ExecStreamEvent")?)?,
                exit_code: opt_i32(obj, "exit_code", "ExecStreamEvent")?,
                signal: opt_i32(obj, "signal", "ExecStreamEvent")?,
                error_code: opt_i32(obj, "error_code", "ExecStreamEvent")?,
                error_message: opt_str(obj, "error_message", "ExecStreamEvent")?,
            }),
            other => Err(Error::Protocol(format!(
                "unknown exec stream event type `{other}`"
            ))),
        }
    }
}

fn req_str<'a>(obj: &'a JsonObject, key: &str, ctx: &str) -> Result<&'a str> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| Error::Protocol(format!("missing string `{key}` in {ctx}")))
}

fn req_non_empty_str<'a>(obj: &'a JsonObject, key: &str, ctx: &str) -> Result<&'a str> {
    let s = req_str(obj, key, ctx)?;
    if s.is_empty() {
        return Err(Error::Protocol(format!(
            "`{key}` in {ctx} must not be empty"
        )));
    }
    Ok(s)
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

fn opt_u32(obj: &JsonObject, key: &str, ctx: &str) -> Result<Option<u32>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                Error::Protocol(format!("invalid `{key}` in {ctx}: expected u32"))
            })?;
            u32::try_from(n)
                .map(Some)
                .map_err(|_| Error::Protocol(format!("`{key}` in {ctx} overflows u32: {n}")))
        }
    }
}

fn req_i32(obj: &JsonObject, key: &str, ctx: &str) -> Result<i32> {
    let n = obj
        .get(key)
        .and_then(JsonValue::as_i64)
        .ok_or_else(|| Error::Protocol(format!("missing i32 `{key}` in {ctx}")))?;
    i32::try_from(n).map_err(|_| Error::Protocol(format!("`{key}` in {ctx} overflows i32: {n}")))
}

fn opt_i32(obj: &JsonObject, key: &str, ctx: &str) -> Result<Option<i32>> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                Error::Protocol(format!("invalid `{key}` in {ctx}: expected i32"))
            })?;
            i32::try_from(n)
                .map(Some)
                .map_err(|_| Error::Protocol(format!("`{key}` in {ctx} overflows i32: {n}")))
        }
    }
}

#[cfg(test)]
#[path = "types_test.rs"]
mod tests;
