use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::Duration;

use rvisor_common::http1::{self, HttpError, HttpLimits, HttpRequest};
use rvisor_protocol::JobId;

use crate::router::SandboxLocation;

use super::config::ApiClientConfig;
use super::parsers::{api_error, parse_location};
use super::types::ApiClientError;
use super::watcher::WatcherShared;

/// Maximum HTTP response header section size accepted from the API server (64 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// Maximum HTTP response body size accepted from the API server (4 MiB).
const MAX_HTTP_BODY_BYTES: usize = 4 * 1024 * 1024;

const API_HTTP_LIMITS: HttpLimits = HttpLimits {
    max_start_line_bytes: 8 * 1024,
    max_headers: 128,
    max_header_bytes: MAX_HTTP_HEADER_BYTES,
    max_body_bytes: MAX_HTTP_BODY_BYTES,
};

// ===========================================================================
// 8. Blocking HTTP/1.1 Transport (backed by `rvisor_common::http1`)
// ===========================================================================

pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    pub(super) retry_after_secs: Option<u64>,
}

pub(crate) struct HttpApiClient {
    config: ApiClientConfig,
}

impl HttpApiClient {
    pub(crate) fn new(config: ApiClientConfig) -> Self {
        Self { config }
    }

    pub(crate) fn fetch_location(
        &self,
        job_id: JobId,
        register_stream: impl FnOnce(&TcpStream) -> bool,
    ) -> Result<Option<SandboxLocation>, ApiClientError> {
        let resp = self.request_abortable(
            "GET",
            &format!("/v1/internal/locations/{job_id}"),
            None,
            self.config
                .bearer_token
                .as_deref()
                .or(self.config.signer_token.as_deref()),
            self.config.io_timeout,
            register_stream,
            || (),
        )?;
        match resp.status {
            200 => parse_location(job_id, &resp.body).map(Some),
            404 => Ok(None),
            status => Err(api_error(status, "location_lookup".into(), None)),
        }
    }

    fn build_request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
    ) -> Result<HttpRequest, ApiClientError> {
        if path_and_query
            .bytes()
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(ApiClientError::InvalidInput(
                "request path contains CR/LF/NUL".into(),
            ));
        }
        if let Some(tok) = auth_token
            && tok.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            return Err(ApiClientError::InvalidInput(
                "authorization token contains CR/LF/NUL".into(),
            ));
        }

        let mut req = HttpRequest::new(method, path_and_query);
        req.headers
            .push(("Host".to_owned(), self.config.base_addr.to_string()));
        req.headers
            .push(("Accept".to_owned(), "application/json".to_owned()));
        req.headers
            .push(("Connection".to_owned(), "close".to_owned()));
        if let Some(tok) = auth_token {
            req.headers
                .push(("Authorization".to_owned(), format!("Bearer {tok}")));
        }
        if let Some(b) = body {
            req.headers
                .push(("Content-Type".to_owned(), "application/json".to_owned()));
            req.headers
                .push(("Content-Length".to_owned(), b.len().to_string()));
            req.body = b.to_vec();
        }
        Ok(req)
    }

    pub(super) fn request(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
    ) -> Result<HttpResponse, ApiClientError> {
        let req = self.build_request(method, path_and_query, body, auth_token)?;

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls
                .connect(
                    self.config.base_addr,
                    self.config.connect_timeout,
                    io_timeout,
                )
                .map_err(|e| {
                    ApiClientError::Io(format!("mTLS connect {}: {e}", self.config.base_addr))
                })?;
            write_http_request(&mut tls_stream, &req)?;
            read_http_response(&mut tls_stream)
        } else {
            let mut stream =
                TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                    .map_err(|e| {
                        ApiClientError::Io(format!("connect {}: {e}", self.config.base_addr))
                    })?;
            let _ = stream.set_nodelay(true);
            stream
                .set_read_timeout(Some(io_timeout))
                .map_err(|e| ApiClientError::Io(format!("set_read_timeout: {e}")))?;
            stream
                .set_write_timeout(Some(io_timeout))
                .map_err(|e| ApiClientError::Io(format!("set_write_timeout: {e}")))?;
            write_http_request(&mut stream, &req)?;
            read_http_response(&mut stream)
        }
    }

    pub(super) fn request_cancellable(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
        shared: &WatcherShared,
    ) -> Option<HttpResponse> {
        let req = self
            .build_request(method, path_and_query, body, auth_token)
            .ok()?;
        {
            let st = shared.state.lock().unwrap();
            if st.stopped || st.restart_poll {
                return None;
            }
        }

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout).ok()?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(io_timeout)).ok()?;
        stream.set_write_timeout(Some(io_timeout)).ok()?;

        {
            let mut st = shared.state.lock().unwrap();
            if st.stopped || st.restart_poll {
                let _ = stream.shutdown(Shutdown::Both);
                return None;
            }
            st.active_stream = stream.try_clone().ok();
        }

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls.wrap_stream(stream).ok()?;
            write_http_request(&mut tls_stream, &req).ok()?;
            read_http_response(&mut tls_stream).ok()
        } else {
            write_http_request(&mut stream, &req).ok()?;
            read_http_response(&mut stream).ok()
        }
    }

    /// Execute one HTTP request, letting `register_stream` record a clone of the live socket so
    /// shutdown can abort it immediately; `clear_stream` always runs on return.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_abortable(
        &self,
        method: &str,
        path_and_query: &str,
        body: Option<&[u8]>,
        auth_token: Option<&str>,
        io_timeout: Duration,
        register_stream: impl FnOnce(&TcpStream) -> bool,
        clear_stream: impl FnOnce(),
    ) -> Result<HttpResponse, ApiClientError> {
        let req = self.build_request(method, path_and_query, body, auth_token)?;

        let mut stream =
            TcpStream::connect_timeout(&self.config.base_addr, self.config.connect_timeout)
                .map_err(|e| {
                    ApiClientError::Io(format!("connect {}: {e}", self.config.base_addr))
                })?;
        let _ = stream.set_nodelay(true);
        stream
            .set_read_timeout(Some(io_timeout))
            .map_err(|e| ApiClientError::Io(format!("set_read_timeout: {e}")))?;
        stream
            .set_write_timeout(Some(io_timeout))
            .map_err(|e| ApiClientError::Io(format!("set_write_timeout: {e}")))?;

        if !register_stream(&stream) {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(ApiClientError::Io("request aborted".into()));
        }
        struct ClearGuard<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for ClearGuard<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }
        let _clear = ClearGuard(Some(clear_stream));

        if let Some(mtls) = &self.config.svid_mtls {
            let (mut tls_stream, _peer_svid) = mtls.wrap_stream(stream).map_err(|e| {
                ApiClientError::Io(format!("mTLS handshake {}: {e}", self.config.base_addr))
            })?;
            write_http_request(&mut tls_stream, &req)?;
            read_http_response(&mut tls_stream)
        } else {
            write_http_request(&mut stream, &req)?;
            read_http_response(&mut stream)
        }
    }
}

fn write_http_request<W: Write>(stream: &mut W, req: &HttpRequest) -> Result<(), ApiClientError> {
    http1::write_request(stream, req).map_err(|e| match e {
        HttpError::Io(io_err) => ApiClientError::Io(format!("write request: {io_err}")),
        other => ApiClientError::InvalidInput(other.to_string()),
    })
}

fn read_http_response<R: Read>(stream: &mut R) -> Result<HttpResponse, ApiClientError> {
    let mut reader = BufReader::with_capacity(4096, stream);
    let mut resp = http1::read_response(&mut reader, &API_HTTP_LIMITS).map_err(|e| match e {
        HttpError::Io(io_err) => ApiClientError::Io(format!("read response: {io_err}")),
        other => ApiClientError::InvalidResponse(other.to_string()),
    })?;

    if !(100..=599).contains(&resp.status) {
        return Err(ApiClientError::InvalidResponse(format!(
            "HTTP status code out of range: {}",
            resp.status
        )));
    }

    let retry_after_secs = resp
        .header("retry-after")
        .and_then(|v| v.parse::<u64>().ok());

    // Close-delimited HTTP/1.1 response (no Content-Length or Transfer-Encoding; safe because
    // we always send `Connection: close`).
    if resp.header("content-length").is_none()
        && resp.header("transfer-encoding").is_none()
        && resp.status != 204
        && resp.status != 304
        && !(100..200).contains(&resp.status)
    {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if resp.body.len().saturating_add(n) > MAX_HTTP_BODY_BYTES {
                        return Err(ApiClientError::InvalidResponse(
                            "response body exceeded maximum size".into(),
                        ));
                    }
                    resp.body.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ApiClientError::Io(format!("read response body: {e}"))),
            }
        }
    }

    Ok(HttpResponse {
        status: resp.status,
        body: resp.body,
        retry_after_secs,
    })
}

pub(super) fn percent_encode_query(input: &str) -> String {
    http1::percent_encode(input)
}
