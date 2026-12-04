//! HTTP client methods and `ExecHandle` for background & streaming exec sessions (`#2894`).

use std::fmt::Write as _;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use crate::client::Client;
use crate::client::errors::ensure_exec_success;
use crate::error::{Error, Result};
use crate::exec_handle::types::{
    ExecKillResponse, ExecOutputRequest, ExecOutputResponse, ExecStartRequest, ExecStartedResponse,
    ExecStateKind, ExecStatusResponse, ExecStreamEvent, validate_exec_signal,
};
use crate::http::HttpStreamReader;
use crate::json::{JsonObject, JsonValue, parse_json};
use crate::types::validate_path_segment;

/// Iterator over [`ExecStreamEvent`] items from `GET /v1/sandboxes/{job_id}/exec/{exec_id}/stream`.
pub struct ExecEventStream {
    reader: HttpStreamReader,
}

impl ExecEventStream {
    fn new(reader: HttpStreamReader) -> Self {
        Self { reader }
    }
}

impl Iterator for ExecEventStream {
    type Item = Result<ExecStreamEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.reader.next_event_line() {
            Ok(Some(line)) => {
                Some(parse_json(&line).and_then(|v| ExecStreamEvent::from_json_value(&v)))
            }
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        }
    }
}

/// Handle to a managed background or streaming exec session inside a sandbox.
#[derive(Clone)]
pub struct ExecHandle<'a> {
    client: &'a Client,
    job_id: JobId,
    exec_id: String,
    pid: Option<u32>,
    initial_state: Option<ExecStateKind>,
}

impl<'a> ExecHandle<'a> {
    /// Return the target sandbox [`JobId`].
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Return the server-assigned `exec_id`.
    pub fn exec_id(&self) -> &str {
        &self.exec_id
    }

    /// Return the guest PID reported at start time, if available.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Return the state reported by `exec/start`, if this handle was created via `exec_start`.
    pub fn initial_state(&self) -> Option<ExecStateKind> {
        self.initial_state
    }

    /// `GET /v1/sandboxes/{job_id}/exec/{exec_id}` — poll current exec state and counters.
    pub fn poll(&self) -> Result<ExecStatusResponse> {
        let url = format!("/v1/sandboxes/{}/exec/{}", self.job_id, self.exec_id);
        let resp = self.client.http()?.request("GET", &url, &[], None)?;
        ensure_exec_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ExecStatusResponse::from_json_value(&val)
    }

    /// Poll `GET /v1/sandboxes/{job_id}/exec/{exec_id}` until the exec reaches a terminal state
    /// (`exited` or `failed`), or `timeout` elapses.
    pub fn wait(
        &self,
        poll_interval: Duration,
        timeout: Option<Duration>,
    ) -> Result<ExecStatusResponse> {
        let deadline = timeout.map(|d| Instant::now() + d);
        let interval = if poll_interval.is_zero() {
            Duration::from_millis(10)
        } else {
            poll_interval
        };
        loop {
            let status = self.poll()?;
            if status.is_done() {
                return Ok(status);
            }
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Err(Error::Timeout(format!(
                        "exec `{}` on sandbox {} did not finish within {:?}",
                        self.exec_id,
                        self.job_id,
                        timeout.unwrap_or_default()
                    )));
                }
                let remaining = dl.saturating_duration_since(now);
                thread::sleep(interval.min(remaining));
            } else {
                thread::sleep(interval);
            }
        }
    }

    /// `GET /v1/sandboxes/{job_id}/exec/{exec_id}/output?stdout_offset=...&stderr_offset=...&max_bytes=...`
    pub fn output(&self, req: &ExecOutputRequest) -> Result<ExecOutputResponse> {
        let mut url = format!("/v1/sandboxes/{}/exec/{}/output", self.job_id, self.exec_id);
        let mut sep = '?';
        if let Some(off) = req.stdout_offset {
            let _ = write!(url, "{sep}stdout_offset={off}");
            sep = '&';
        }
        if let Some(off) = req.stderr_offset {
            let _ = write!(url, "{sep}stderr_offset={off}");
            sep = '&';
        }
        if let Some(max) = req.max_bytes {
            let _ = write!(url, "{sep}max_bytes={max}");
        }
        let resp = self.client.http()?.request("GET", &url, &[], None)?;
        ensure_exec_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ExecOutputResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/{job_id}/exec/{exec_id}/kill` — send a signal (`1..=64`, default SIGTERM on server).
    pub fn kill(&self, signal: Option<i32>) -> Result<ExecKillResponse> {
        let mut obj = JsonObject::new();
        if let Some(sig) = signal {
            let valid = validate_exec_signal(sig)?;
            obj.insert("signal".into(), JsonValue::from(valid));
        }
        let payload = JsonValue::Object(obj).to_json_string();
        let url = format!("/v1/sandboxes/{}/exec/{}/kill", self.job_id, self.exec_id);
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .client
            .http()?
            .request("POST", &url, &headers, Some(payload.as_bytes()))?;
        ensure_exec_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        ExecKillResponse::from_json_value(&val)
    }

    /// `GET /v1/sandboxes/{job_id}/exec/{exec_id}/stream` — subscribe to live NDJSON/SSE output events.
    pub fn stream(&self) -> Result<ExecEventStream> {
        let url = format!("/v1/sandboxes/{}/exec/{}/stream", self.job_id, self.exec_id);
        let headers = [("Accept", "application/x-ndjson, text/event-stream")];
        match self
            .client
            .http()?
            .request_stream("GET", &url, &headers, None)?
        {
            Ok(reader) => Ok(ExecEventStream::new(reader)),
            Err(resp) => {
                ensure_exec_success(&url, &resp, &[200])?;
                Err(Error::Protocol(format!(
                    "unexpected non-200 HTTP {} on exec stream",
                    resp.status
                )))
            }
        }
    }
}

impl Client {
    /// `POST /v1/sandboxes/{job_id}/exec/start` — start a managed background or streaming exec.
    pub fn exec_start(&self, job_id: JobId, req: &ExecStartRequest) -> Result<ExecHandle<'_>> {
        let payload = req.to_json_value()?.to_json_string();
        let url = format!("/v1/sandboxes/{job_id}/exec/start");
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .http()?
            .request("POST", &url, &headers, Some(payload.as_bytes()))?;
        ensure_exec_success(&url, &resp, &[200, 201, 202])?;
        let val = parse_json(resp.body_str()?.trim())?;
        let started = ExecStartedResponse::from_json_value(&val)?;
        let exec_id = validate_path_segment(&started.exec_id, "exec_id")?;
        Ok(ExecHandle {
            client: self,
            job_id,
            exec_id,
            pid: started.pid,
            initial_state: Some(started.state),
        })
    }

    /// Attach an [`ExecHandle`] to an existing `exec_id` on `job_id`.
    pub fn exec_handle(&self, job_id: JobId, exec_id: impl Into<String>) -> Result<ExecHandle<'_>> {
        let raw = exec_id.into();
        let validated = validate_path_segment(&raw, "exec_id")?;
        Ok(ExecHandle {
            client: self,
            job_id,
            exec_id: validated,
            pid: None,
            initial_state: None,
        })
    }
}
