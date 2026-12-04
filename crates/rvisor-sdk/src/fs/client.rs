//! HTTP client methods for direct sandbox filesystem CRUD, streaming I/O, and watch (`#2893`).

use std::fmt::Write as _;

use rvisor_protocol::JobId;

use crate::client::{Client, ensure_success};
use crate::error::{Error, Result};
use crate::fs::types::{
    FsLsOptions, FsLsResponse, FsMkdirRequest, FsMvRequest, FsOpResponse, FsReadOptions,
    FsRmOptions, FsStat, FsStatOptions, FsWatchEvent, FsWatchOptions, FsWriteOptions,
    validate_fs_path,
};
use crate::http::HttpStreamReader;
use crate::json::parse_json;
use crate::types::DeleteResponse;

/// Percent-encode a query parameter value according to RFC 3986 unreserved characters.
fn encode_query_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// Iterator over [`FsWatchEvent`] items streamed from `GET /v1/sandboxes/{job_id}/fs/watch`.
pub struct FsWatchStream {
    reader: HttpStreamReader,
}

impl FsWatchStream {
    fn new(reader: HttpStreamReader) -> Self {
        Self { reader }
    }
}

impl Iterator for FsWatchStream {
    type Item = Result<FsWatchEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.reader.next_event_line() {
            Ok(Some(line)) => {
                Some(parse_json(&line).and_then(|v| FsWatchEvent::from_json_value(&v)))
            }
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        }
    }
}

/// Direct filesystem handle bound to a single sandbox [`JobId`].
#[derive(Clone, Copy)]
pub struct SandboxFs<'a> {
    client: &'a Client,
    job_id: JobId,
}

impl<'a> SandboxFs<'a> {
    /// Construct a filesystem handle for `job_id` using `client`.
    pub fn new(client: &'a Client, job_id: JobId) -> Self {
        Self { client, job_id }
    }

    /// Return the target sandbox [`JobId`].
    pub fn job_id(&self) -> JobId {
        self.job_id
    }

    /// `GET /v1/sandboxes/{job_id}/fs/stat?path=...&follow_symlinks=...&as_root=...`
    pub fn stat(&self, path: &str, opts: &FsStatOptions) -> Result<FsStat> {
        validate_fs_path(path, "path")?;
        let mut url = format!(
            "/v1/sandboxes/{}/fs/stat?path={}",
            self.job_id,
            encode_query_value(path)
        );
        if opts.follow_symlinks {
            url.push_str("&follow_symlinks=true");
        }
        if opts.as_root {
            url.push_str("&as_root=true");
        }
        let resp = self.client.http()?.request("GET", &url, &[], None)?;
        ensure_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FsStat::from_json_value(&val)
    }

    /// `GET /v1/sandboxes/{job_id}/fs/ls?path=...&as_root=...`
    pub fn ls(&self, path: &str, opts: &FsLsOptions) -> Result<FsLsResponse> {
        validate_fs_path(path, "path")?;
        let mut url = format!(
            "/v1/sandboxes/{}/fs/ls?path={}",
            self.job_id,
            encode_query_value(path)
        );
        if opts.as_root {
            url.push_str("&as_root=true");
        }
        let resp = self.client.http()?.request("GET", &url, &[], None)?;
        ensure_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FsLsResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/{job_id}/fs/mkdir`
    pub fn mkdir(&self, req: &FsMkdirRequest) -> Result<FsOpResponse> {
        let payload = req.to_json_value()?.to_json_string();
        let url = format!("/v1/sandboxes/{}/fs/mkdir", self.job_id);
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .client
            .http()?
            .request("POST", &url, &headers, Some(payload.as_bytes()))?;
        ensure_success(&url, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FsOpResponse::from_json_value(&val)
    }

    /// `DELETE /v1/sandboxes/{job_id}/fs?path=...&recursive=...&force=...&as_root=...`
    pub fn rm(&self, path: &str, opts: &FsRmOptions) -> Result<DeleteResponse> {
        validate_fs_path(path, "path")?;
        let mut url = format!(
            "/v1/sandboxes/{}/fs?path={}",
            self.job_id,
            encode_query_value(path)
        );
        if opts.recursive {
            url.push_str("&recursive=true");
        }
        if opts.force {
            url.push_str("&force=true");
        }
        if opts.as_root {
            url.push_str("&as_root=true");
        }
        let resp = self.client.http()?.request("DELETE", &url, &[], None)?;
        ensure_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        DeleteResponse::from_json_value(&val)
    }

    /// `POST /v1/sandboxes/{job_id}/fs/mv`
    pub fn mv(&self, req: &FsMvRequest) -> Result<FsOpResponse> {
        let payload = req.to_json_value()?.to_json_string();
        let url = format!("/v1/sandboxes/{}/fs/mv", self.job_id);
        let headers = [("Content-Type", "application/json")];
        let resp = self
            .client
            .http()?
            .request("POST", &url, &headers, Some(payload.as_bytes()))?;
        ensure_success(&url, &resp, &[200])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FsOpResponse::from_json_value(&val)
    }

    /// `GET /v1/sandboxes/{job_id}/fs/file?path=...&offset=...&max_bytes=...&as_root=...`
    ///
    /// Returns raw file bytes (`application/octet-stream`, no base64 wrapping).
    pub fn read(&self, path: &str, opts: &FsReadOptions) -> Result<Vec<u8>> {
        validate_fs_path(path, "path")?;
        let mut url = format!(
            "/v1/sandboxes/{}/fs/file?path={}",
            self.job_id,
            encode_query_value(path)
        );
        if let Some(offset) = opts.offset {
            let _ = write!(url, "&offset={offset}");
        }
        if let Some(max_bytes) = opts.max_bytes {
            let _ = write!(url, "&max_bytes={max_bytes}");
        }
        if opts.as_root {
            url.push_str("&as_root=true");
        }
        let headers = [("Accept", "application/octet-stream")];
        let resp = self.client.http()?.request("GET", &url, &headers, None)?;
        ensure_success(&url, &resp, &[200])?;
        Ok(resp.body)
    }

    /// Read a guest file and decode its contents as UTF-8 text.
    pub fn read_text(&self, path: &str, opts: &FsReadOptions) -> Result<String> {
        let bytes = self.read(path, opts)?;
        String::from_utf8(bytes)
            .map_err(|e| Error::Protocol(format!("file `{path}` is not valid UTF-8: {e}")))
    }

    /// `PUT /v1/sandboxes/{job_id}/fs/file?path=...&atomic=...&mode=...&create_parents=...&as_root=...`
    ///
    /// Sends raw `application/octet-stream` bytes (`atomic` defaults to `true`).
    pub fn write(&self, path: &str, data: &[u8], opts: &FsWriteOptions) -> Result<FsOpResponse> {
        validate_fs_path(path, "path")?;
        let mut url = format!(
            "/v1/sandboxes/{}/fs/file?path={}&atomic={}",
            self.job_id,
            encode_query_value(path),
            opts.atomic
        );
        if let Some(mode) = opts.mode {
            let _ = write!(url, "&mode={mode}");
        }
        if opts.create_parents {
            url.push_str("&create_parents=true");
        }
        if opts.as_root {
            url.push_str("&as_root=true");
        }
        let headers = [("Content-Type", "application/octet-stream")];
        let resp = self
            .client
            .http()?
            .request("PUT", &url, &headers, Some(data))?;
        ensure_success(&url, &resp, &[200, 201])?;
        let val = parse_json(resp.body_str()?.trim())?;
        FsOpResponse::from_json_value(&val)
    }

    /// Write UTF-8 text to a guest file (`atomic` defaults to `true`).
    pub fn write_text(
        &self,
        path: &str,
        text: &str,
        opts: &FsWriteOptions,
    ) -> Result<FsOpResponse> {
        self.write(path, text.as_bytes(), opts)
    }

    /// `GET /v1/sandboxes/{job_id}/fs/watch?path=...&recursive=...&as_root=...`
    ///
    /// Returns a streaming iterator over [`FsWatchEvent`] items (NDJSON or SSE `data:` framing).
    pub fn watch(&self, path: &str, opts: &FsWatchOptions) -> Result<FsWatchStream> {
        validate_fs_path(path, "path")?;
        let mut url = format!(
            "/v1/sandboxes/{}/fs/watch?path={}",
            self.job_id,
            encode_query_value(path)
        );
        if opts.recursive {
            url.push_str("&recursive=true");
        }
        if opts.as_root {
            url.push_str("&as_root=true");
        }
        let headers = [("Accept", "application/x-ndjson, text/event-stream")];
        match self
            .client
            .http()?
            .request_stream("GET", &url, &headers, None)?
        {
            Ok(reader) => Ok(FsWatchStream::new(reader)),
            Err(resp) => {
                ensure_success(&url, &resp, &[200])?;
                Err(Error::Protocol(format!(
                    "unexpected non-200 HTTP {} on watch stream",
                    resp.status
                )))
            }
        }
    }
}

impl Client {
    /// Construct a direct filesystem handle ([`SandboxFs`]) bound to `job_id`.
    pub fn fs(&self, job_id: JobId) -> SandboxFs<'_> {
        SandboxFs::new(self, job_id)
    }
}
