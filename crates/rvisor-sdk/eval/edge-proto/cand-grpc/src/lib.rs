#![forbid(unsafe_code)]
#![allow(clippy::result_large_err)]

//! Candidate 1: standard Rust gRPC over HTTP/2 + Protobuf (`tonic` + `prost`),
//! supporting both plaintext and TLS 1.3, graceful GOAWAY drain, configurable HTTP/2
//! flow-control windows, and server-side cancellation accounting.

#[allow(clippy::all, rust_2018_idioms)]
pub mod proto {
    tonic::include_proto!("rvisor.edge.v1");
}

pub use proto::edge_service_client::EdgeServiceClient;
pub use proto::edge_service_server::{EdgeService, EdgeServiceServer};
pub use proto::{
    CreateSandboxRequest, CreateSandboxResponse, ExecStreamChunk, ExecStreamRequest,
    GetSandboxRequest, JobTier, ListSandboxesRequest, ListSandboxesResponse, PreemptionOutcome,
    SandboxRecord, SandboxState, TerminateSandboxRequest, TerminateSandboxResponse,
};

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use edge_proto_common::{
    BackendSandbox, DEFAULT_MAX_MSG_BYTES, EVAL_AUTH_TOKEN, MockBackend, TestTlsCerts,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tokio_stream::{Stream, StreamExt as _};
use tonic::metadata::MetadataValue;
use tonic::transport::{
    Certificate, Channel, ClientTlsConfig, Endpoint, Identity, Server, ServerTlsConfig,
};
use tonic::{Request, Response, Status, Streaming};

/// Default per-stream HTTP/2 receive window (64 KiB).
pub const DEFAULT_STREAM_WINDOW: u32 = 65_535;
/// Default connection-level HTTP/2 receive window (4 MiB, 64x per-stream window so a
/// single stalled stream cannot exhaust the connection window).
pub const DEFAULT_CONN_WINDOW: u32 = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ServerTlsPem {
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

/// Configuration for [`GrpcServer`].
#[derive(Clone, Debug)]
pub struct GrpcServerConfig {
    pub listen: String,
    pub max_msg_bytes: usize,
    pub initial_stream_window_size: Option<u32>,
    pub initial_connection_window_size: Option<u32>,
    pub tls: Option<ServerTlsPem>,
    pub tcp_nodelay: bool,
}

impl Default for GrpcServerConfig {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:0".to_owned(),
            max_msg_bytes: DEFAULT_MAX_MSG_BYTES,
            initial_stream_window_size: Some(DEFAULT_STREAM_WINDOW),
            initial_connection_window_size: Some(DEFAULT_CONN_WINDOW),
            tls: None,
            tcp_nodelay: true,
        }
    }
}

impl GrpcServerConfig {
    pub fn plaintext() -> Self {
        Self::default()
    }

    pub fn with_tls_certs(mut self, certs: &TestTlsCerts) -> Self {
        self.tls = Some(ServerTlsPem {
            cert_pem: certs.cert_pem.clone(),
            key_pem: certs.key_pem.clone(),
        });
        self
    }

    pub fn with_max_msg_bytes(mut self, bytes: usize) -> Self {
        self.max_msg_bytes = bytes;
        self
    }

    pub fn with_windows(mut self, stream_window: u32, conn_window: u32) -> Self {
        self.initial_stream_window_size = Some(stream_window);
        self.initial_connection_window_size = Some(conn_window);
        self
    }
}

struct CancelGuard {
    backend: Arc<MockBackend>,
    completed: bool,
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.backend.record_cancellation();
        }
    }
}

#[derive(Clone)]
struct EdgeServiceImpl {
    backend: Arc<MockBackend>,
}

impl EdgeServiceImpl {
    fn check_auth<T>(&self, req: &Request<T>) -> Result<(), Status> {
        let auth = req
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        if MockBackend::verify_auth(auth) {
            Ok(())
        } else {
            Err(Status::unauthenticated(
                "missing or invalid authorization token",
            ))
        }
    }
}

fn parse_grpc_timeout(val: &str) -> Option<Duration> {
    if val.len() < 2 {
        return None;
    }
    let (num_str, unit) = val.split_at(val.len() - 1);
    let n: u64 = num_str.parse().ok()?;
    match unit {
        "n" => Some(Duration::from_nanos(n)),
        "u" => Some(Duration::from_micros(n)),
        "m" => Some(Duration::from_millis(n)),
        "S" => Some(Duration::from_secs(n)),
        "M" => Some(Duration::from_secs(n.saturating_mul(60))),
        "H" => Some(Duration::from_secs(n.saturating_mul(3600))),
        _ => None,
    }
}

fn sandbox_to_proto(sb: BackendSandbox) -> SandboxRecord {
    SandboxRecord {
        job_shard: u32::from(sb.job_shard),
        job_seq: sb.job_seq,
        state: i32::from(sb.state),
        tier: i32::from(sb.tier),
        preemption: i32::from(sb.preemption),
        worker_id: sb.worker_id,
        attempt: sb.attempt,
        epoch: sb.epoch,
        cpu_millis: sb.cpu_millis,
        memory_mib: sb.memory_mib,
        exit_code: sb.exit_code,
        exit_count: sb.exit_count,
        name: sb.name,
    }
}

#[tonic::async_trait]
impl EdgeService for EdgeServiceImpl {
    type StreamExecStream =
        Pin<Box<dyn Stream<Item = Result<ExecStreamChunk, Status>> + Send + 'static>>;

    async fn create_sandbox(
        &self,
        request: Request<CreateSandboxRequest>,
    ) -> Result<Response<CreateSandboxResponse>, Status> {
        self.check_auth(&request)?;
        let req = request.into_inner();
        let mut req_id = [0u8; 16];
        if req.request_id.len() == 16 {
            req_id.copy_from_slice(&req.request_id);
        } else if !req.request_id.is_empty() {
            return Err(Status::invalid_argument(format!(
                "request_id must be 16 bytes, got {}",
                req.request_id.len()
            )));
        }
        let (sb, dedup) = self.backend.create(
            req_id,
            req.tier as u8,
            req.preemption as u8,
            req.cpu_millis,
            req.memory_mib,
            req.name,
        );
        Ok(Response::new(CreateSandboxResponse {
            job_shard: u32::from(sb.job_shard),
            job_seq: sb.job_seq,
            state: i32::from(sb.state),
            deduplicated: dedup,
            worker_id: sb.worker_id,
            attempt: sb.attempt,
            epoch: sb.epoch,
        }))
    }

    async fn get_sandbox(
        &self,
        request: Request<GetSandboxRequest>,
    ) -> Result<Response<SandboxRecord>, Status> {
        self.check_auth(&request)?;
        let req = request.into_inner();
        match self.backend.get(req.job_seq) {
            Some(sb) => Ok(Response::new(sandbox_to_proto(sb))),
            None => Err(Status::not_found(format!(
                "sandbox {}:{} not found",
                req.job_shard, req.job_seq
            ))),
        }
    }

    async fn list_sandboxes(
        &self,
        request: Request<ListSandboxesRequest>,
    ) -> Result<Response<ListSandboxesResponse>, Status> {
        self.check_auth(&request)?;
        let req = request.into_inner();
        let limit = if req.limit == 0 {
            100usize
        } else {
            req.limit as usize
        };
        let sandboxes = self
            .backend
            .list(limit)
            .into_iter()
            .map(sandbox_to_proto)
            .collect();
        Ok(Response::new(ListSandboxesResponse { sandboxes }))
    }

    async fn terminate_sandbox(
        &self,
        request: Request<TerminateSandboxRequest>,
    ) -> Result<Response<TerminateSandboxResponse>, Status> {
        self.check_auth(&request)?;
        let req = request.into_inner();
        match self.backend.terminate(req.job_seq) {
            Some((status, exit_code)) => Ok(Response::new(TerminateSandboxResponse {
                job_shard: req.job_shard,
                job_seq: req.job_seq,
                status: u32::from(status),
                exit_code,
            })),
            None => Err(Status::not_found(format!(
                "sandbox {}:{} not found",
                req.job_shard, req.job_seq
            ))),
        }
    }

    async fn stream_exec(
        &self,
        request: Request<Streaming<ExecStreamRequest>>,
    ) -> Result<Response<Self::StreamExecStream>, Status> {
        self.check_auth(&request)?;
        let deadline = request
            .metadata()
            .get("grpc-timeout")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_grpc_timeout)
            .map(|d| tokio::time::Instant::now() + d);
        let mut inbound = request.into_inner();
        let backend = Arc::clone(&self.backend);
        // Small bounded channel so HTTP/2 per-stream flow control directly backpressures
        // the producer task and client cancellation drops rx immediately.
        let (tx, rx) = mpsc::channel::<Result<ExecStreamChunk, Status>>(2);

        tokio::spawn(async move {
            let mut guard = CancelGuard {
                backend,
                completed: false,
            };

            let mut chunk_count = 0u32;
            let mut chunk_bytes = 0u32;
            let mut delay_ms = 0u32;
            let mut _stdin_chunks = 0usize;
            let mut _stdin_bytes = 0usize;
            let mut saw_first = false;

            // Read all client ExecStreamRequest chunks until client half-closes.
            loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => {
                        // Client cancelled before half-closing.
                        return;
                    }
                    _ = async {
                        match deadline {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        let _ = tx.send(Err(Status::deadline_exceeded("stream deadline exceeded"))).await;
                        guard.completed = true;
                        return;
                    }
                    msg = inbound.message() => {
                        match msg {
                            Ok(Some(req)) => {
                                if !saw_first {
                                    chunk_count = req.chunk_count;
                                    chunk_bytes = req.chunk_bytes;
                                    delay_ms = req.delay_ms;
                                    saw_first = true;
                                } else {
                                    if chunk_count == 0 && req.chunk_count > 0 {
                                        chunk_count = req.chunk_count;
                                    }
                                    if chunk_bytes == 0 && req.chunk_bytes > 0 {
                                        chunk_bytes = req.chunk_bytes;
                                    }
                                    if delay_ms == 0 && req.delay_ms > 0 {
                                        delay_ms = req.delay_ms;
                                    }
                                }
                                _stdin_chunks += 1;
                                _stdin_bytes += req.stdin_chunk.len();
                            }
                            Ok(None) => break,
                            Err(_) => {
                                // Client cancelled / reset stream.
                                return;
                            }
                        }
                    }
                }
            }

            // Stream `chunk_count` ExecStreamChunk messages of `chunk_bytes` each.
            let payload_len = chunk_bytes as usize;
            for seq in 0..chunk_count {
                if let Some(dl) = deadline
                    && tokio::time::Instant::now() >= dl
                {
                    let _ = tx
                        .send(Err(Status::deadline_exceeded("stream deadline exceeded")))
                        .await;
                    guard.completed = true;
                    return;
                }
                if delay_ms > 0 {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        _ = async {
                            match deadline {
                                Some(dl) => tokio::time::sleep_until(dl).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            let _ = tx.send(Err(Status::deadline_exceeded("stream deadline exceeded"))).await;
                            guard.completed = true;
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(u64::from(delay_ms))) => {}
                    }
                }
                let data = vec![(seq as u8).wrapping_add(0x41); payload_len];
                let chunk = ExecStreamChunk { seq, data };
                tokio::select! {
                    biased;
                    _ = tx.closed() => return,
                    _ = async {
                        match deadline {
                            Some(dl) => tokio::time::sleep_until(dl).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        let _ = tx.send(Err(Status::deadline_exceeded("stream deadline exceeded"))).await;
                        guard.completed = true;
                        return;
                    }
                    res = tx.send(Ok(chunk)) => {
                        if res.is_err() {
                            return;
                        }
                    }
                }
            }

            guard.completed = true;
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

/// Running gRPC server handle backed by [`MockBackend`].
pub struct GrpcServer {
    addr: SocketAddr,
    tls: bool,
    backend: Arc<MockBackend>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<JoinHandle<Result<(), tonic::transport::Error>>>,
}

impl GrpcServer {
    pub async fn start(config: GrpcServerConfig) -> Result<Self, String> {
        let listener = TcpListener::bind(&config.listen)
            .await
            .map_err(|e| format!("bind {}: {e}", config.listen))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        let nodelay = config.tcp_nodelay;
        let incoming = TcpListenerStream::new(listener).map(move |res| {
            if let Ok(ref s) = res {
                let _ = s.set_nodelay(nodelay);
            }
            res
        });

        let backend = Arc::new(MockBackend::new());
        let svc = EdgeServiceServer::new(EdgeServiceImpl {
            backend: Arc::clone(&backend),
        })
        .max_decoding_message_size(config.max_msg_bytes)
        .max_encoding_message_size(config.max_msg_bytes);

        let mut builder = Server::builder().tcp_nodelay(config.tcp_nodelay);
        if let Some(w) = config.initial_stream_window_size {
            builder = builder.initial_stream_window_size(w);
        }
        if let Some(w) = config.initial_connection_window_size {
            builder = builder.initial_connection_window_size(w);
        }
        let tls = config.tls.is_some();
        if let Some(tls_pem) = config.tls {
            let identity = Identity::from_pem(tls_pem.cert_pem, tls_pem.key_pem);
            builder = builder
                .tls_config(ServerTlsConfig::new().identity(identity))
                .map_err(|e| format!("configure server tls: {e}"))?;
        }

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let join_handle = tokio::spawn(async move {
            builder
                .add_service(svc)
                .serve_with_incoming_shutdown(incoming, async move {
                    let _ = shutdown_rx.await;
                })
                .await
        });

        Ok(Self {
            addr,
            tls,
            backend,
            shutdown_tx: Some(shutdown_tx),
            join_handle: Some(join_handle),
        })
    }

    pub async fn start_plaintext() -> Result<Self, String> {
        Self::start(GrpcServerConfig::plaintext()).await
    }

    pub async fn start_tls(certs: &TestTlsCerts) -> Result<Self, String> {
        Self::start(GrpcServerConfig::plaintext().with_tls_certs(certs)).await
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn is_tls(&self) -> bool {
        self.tls
    }

    pub fn backend(&self) -> &Arc<MockBackend> {
        &self.backend
    }

    /// Initiate graceful drain (`GOAWAY` on active HTTP/2 connections; stop accepting
    /// new connections; let in-flight RPCs complete).
    pub fn trigger_shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }

    /// Wait for the server task to finish draining after [`Self::trigger_shutdown`].
    pub async fn wait_stopped(&mut self) -> Result<(), String> {
        if let Some(handle) = self.join_handle.take() {
            match handle.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(format!("grpc server error: {e}")),
                Err(e) => Err(format!("grpc server join error: {e}")),
            }
        } else {
            Ok(())
        }
    }

    /// Trigger graceful shutdown and wait until all in-flight RPCs drain.
    pub async fn shutdown(mut self) -> Result<(), String> {
        self.trigger_shutdown();
        self.wait_stopped().await
    }
}

impl Drop for GrpcServer {
    fn drop(&mut self) {
        self.trigger_shutdown();
    }
}

/// Configuration for [`GrpcClient`].
#[derive(Clone, Debug)]
pub struct GrpcClientConfig {
    pub token: Option<String>,
    pub tls_ca_cert_pem: Option<Vec<u8>>,
    pub tls_domain: String,
    pub max_decoding_message_size: usize,
    pub max_encoding_message_size: usize,
    pub initial_stream_window_size: Option<u32>,
    pub initial_connection_window_size: Option<u32>,
    pub tcp_nodelay: bool,
}

impl Default for GrpcClientConfig {
    fn default() -> Self {
        Self {
            token: Some(EVAL_AUTH_TOKEN.to_owned()),
            tls_ca_cert_pem: None,
            tls_domain: "localhost".to_owned(),
            max_decoding_message_size: DEFAULT_MAX_MSG_BYTES,
            // Allow client to send oversized payloads when testing server-side enforcement.
            max_encoding_message_size: usize::MAX,
            initial_stream_window_size: Some(DEFAULT_STREAM_WINDOW),
            initial_connection_window_size: Some(DEFAULT_CONN_WINDOW),
            tcp_nodelay: true,
        }
    }
}

impl GrpcClientConfig {
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    pub fn with_tls_ca_pem(mut self, ca_cert_pem: Vec<u8>) -> Self {
        self.tls_ca_cert_pem = Some(ca_cert_pem);
        self
    }

    pub fn with_windows(mut self, stream_window: u32, conn_window: u32) -> Self {
        self.initial_stream_window_size = Some(stream_window);
        self.initial_connection_window_size = Some(conn_window);
        self
    }
}

fn format_error_chain(prefix: &str, err: &(dyn std::error::Error + 'static)) -> String {
    let mut s = format!("{prefix}: {err}");
    let mut cur = err.source();
    while let Some(src) = cur {
        s.push_str(&format!(" -> {src}"));
        cur = src.source();
    }
    s
}

/// Cloneable gRPC client sharing a single multiplexed HTTP/2 connection (`Channel`).
#[derive(Clone)]
pub struct GrpcClient {
    inner: EdgeServiceClient<Channel>,
    token: Option<String>,
}

impl GrpcClient {
    pub async fn connect(addr: SocketAddr, token: impl Into<String>) -> Result<Self, String> {
        let tok = token.into();
        let cfg = GrpcClientConfig {
            token: if tok.is_empty() { None } else { Some(tok) },
            ..Default::default()
        };
        Self::connect_with_config(addr, cfg).await
    }

    pub async fn connect_tls(
        addr: SocketAddr,
        token: impl Into<String>,
        ca_cert_pem: &[u8],
    ) -> Result<Self, String> {
        let tok = token.into();
        let cfg = GrpcClientConfig {
            token: if tok.is_empty() { None } else { Some(tok) },
            tls_ca_cert_pem: Some(ca_cert_pem.to_vec()),
            ..Default::default()
        };
        Self::connect_with_config(addr, cfg).await
    }

    pub async fn connect_with_config(
        addr: SocketAddr,
        config: GrpcClientConfig,
    ) -> Result<Self, String> {
        let scheme = if config.tls_ca_cert_pem.is_some() {
            "https"
        } else {
            "http"
        };
        let uri = format!("{scheme}://{addr}");
        let mut endpoint = Endpoint::from_shared(uri)
            .map_err(|e| format!("invalid endpoint uri: {e}"))?
            .tcp_nodelay(config.tcp_nodelay);

        if let Some(w) = config.initial_stream_window_size {
            endpoint = endpoint.initial_stream_window_size(w);
        }
        if let Some(w) = config.initial_connection_window_size {
            endpoint = endpoint.initial_connection_window_size(w);
        }
        if let Some(ca_pem) = config.tls_ca_cert_pem {
            let tls = ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(ca_pem))
                .domain_name(config.tls_domain);
            endpoint = endpoint
                .tls_config(tls)
                .map_err(|e| format!("configure client tls: {e}"))?;
        }

        let channel = endpoint
            .connect()
            .await
            .map_err(|e| format_error_chain(&format!("grpc connect to {addr}"), &e))?;

        let inner = EdgeServiceClient::new(channel)
            .max_decoding_message_size(config.max_decoding_message_size)
            .max_encoding_message_size(config.max_encoding_message_size);

        Ok(Self {
            inner,
            token: config.token,
        })
    }

    pub fn set_token(&mut self, token: Option<String>) {
        self.token = token;
    }

    /// Clone this client (reusing the same HTTP/2 channel) with a different auth token.
    pub fn with_token(&self, token: Option<String>) -> Self {
        Self {
            inner: self.inner.clone(),
            token,
        }
    }

    pub fn inner_mut(&mut self) -> &mut EdgeServiceClient<Channel> {
        &mut self.inner
    }

    pub fn make_request<T>(&self, msg: T) -> Result<Request<T>, Status> {
        let mut req = Request::new(msg);
        if let Some(ref tok) = self.token {
            let header_val = format!("Bearer {tok}");
            let meta = MetadataValue::try_from(header_val.as_str())
                .map_err(|e| Status::invalid_argument(format!("invalid auth token: {e}")))?;
            req.metadata_mut().insert("authorization", meta);
        }
        Ok(req)
    }

    pub async fn create(
        &mut self,
        req: CreateSandboxRequest,
    ) -> Result<CreateSandboxResponse, Status> {
        let r = self.make_request(req)?;
        Ok(self.inner.create_sandbox(r).await?.into_inner())
    }

    pub async fn get(&mut self, job_shard: u32, job_seq: u64) -> Result<SandboxRecord, Status> {
        let r = self.make_request(GetSandboxRequest { job_shard, job_seq })?;
        Ok(self.inner.get_sandbox(r).await?.into_inner())
    }

    pub async fn get_with_timeout(
        &mut self,
        job_shard: u32,
        job_seq: u64,
        timeout: Duration,
    ) -> Result<SandboxRecord, Status> {
        let mut r = self.make_request(GetSandboxRequest { job_shard, job_seq })?;
        r.set_timeout(timeout);
        Ok(self.inner.get_sandbox(r).await?.into_inner())
    }

    pub async fn list(&mut self, limit: u32) -> Result<Vec<SandboxRecord>, Status> {
        let r = self.make_request(ListSandboxesRequest { limit })?;
        Ok(self.inner.list_sandboxes(r).await?.into_inner().sandboxes)
    }

    pub async fn terminate(
        &mut self,
        job_shard: u32,
        job_seq: u64,
        grace_ms: u32,
    ) -> Result<TerminateSandboxResponse, Status> {
        let r = self.make_request(TerminateSandboxRequest {
            job_shard,
            job_seq,
            grace_ms,
        })?;
        Ok(self.inner.terminate_sandbox(r).await?.into_inner())
    }

    /// Open a bidi `StreamExec` call sending `requests` then half-closing client side.
    pub async fn stream_exec_open(
        &mut self,
        requests: Vec<ExecStreamRequest>,
    ) -> Result<Streaming<ExecStreamChunk>, Status> {
        let stream = tokio_stream::iter(requests);
        let r = self.make_request(stream)?;
        Ok(self.inner.stream_exec(r).await?.into_inner())
    }

    /// Open a bidi `StreamExec` call with a client-enforced gRPC deadline (`grpc-timeout`).
    pub async fn stream_exec_open_with_timeout(
        &mut self,
        requests: Vec<ExecStreamRequest>,
        timeout: Duration,
    ) -> Result<Streaming<ExecStreamChunk>, Status> {
        let stream = tokio_stream::iter(requests);
        let mut r = self.make_request(stream)?;
        r.set_timeout(timeout);
        Ok(self.inner.stream_exec(r).await?.into_inner())
    }

    /// Open a full interactive bidi `StreamExec` backed by an arbitrary request stream.
    pub async fn stream_exec_bidi<S>(
        &mut self,
        inbound: S,
    ) -> Result<Streaming<ExecStreamChunk>, Status>
    where
        S: Stream<Item = ExecStreamRequest> + Send + 'static,
    {
        let r = self.make_request(inbound)?;
        Ok(self.inner.stream_exec(r).await?.into_inner())
    }

    /// Execute a `StreamExec` call on sandbox `0:1` and collect all returned chunks.
    pub async fn stream_exec(
        &mut self,
        chunk_count: u32,
        chunk_bytes: u32,
    ) -> Result<Vec<ExecStreamChunk>, Status> {
        let req = ExecStreamRequest {
            job_shard: 0,
            job_seq: 1,
            chunk_count,
            chunk_bytes,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        let mut stream = self.stream_exec_open(vec![req]).await?;
        let mut out = Vec::with_capacity(chunk_count as usize);
        while let Some(chunk) = stream.message().await? {
            out.push(chunk);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    fn sample_create_req(id_byte: u8) -> CreateSandboxRequest {
        CreateSandboxRequest {
            request_id: vec![id_byte; 16],
            spec_digest: vec![0x11; 32],
            image_digest: vec![0x22; 32],
            tier: JobTier::Spot as i32,
            preemption: PreemptionOutcome::PreemptionStop as i32,
            cpu_millis: 500,
            memory_mib: 256,
            wait_ready: false,
            name: "grpc-test-sb".to_owned(),
        }
    }

    #[tokio::test]
    async fn unary_crud_auth_and_limits() {
        let server = GrpcServer::start(GrpcServerConfig::plaintext().with_max_msg_bytes(4096))
            .await
            .unwrap();
        let mut client = GrpcClient::connect(server.addr(), EVAL_AUTH_TOKEN)
            .await
            .unwrap();

        // Auth failure when missing or wrong token
        let mut unauth = client.with_token(None);
        assert_eq!(
            unauth.get(0, 1).await.unwrap_err().code(),
            Code::Unauthenticated
        );
        let mut bad = client.with_token(Some("wrong".to_owned()));
        assert_eq!(
            bad.get(0, 1).await.unwrap_err().code(),
            Code::Unauthenticated
        );

        // Pre-seeded get + list + terminate + not found
        let sb = client.get(0, 1).await.unwrap();
        assert_eq!(sb.job_seq, 1);
        assert_eq!(sb.name, "sandbox-001");
        assert_eq!(client.list(1).await.unwrap().len(), 1);
        assert_eq!(client.list(10).await.unwrap().len(), 10);
        assert_eq!(client.list(100).await.unwrap().len(), 100);
        let term = client.terminate(0, 1, 1000).await.unwrap();
        assert_eq!(term.status, 0);
        assert_eq!(
            client.get(0, 999_999).await.unwrap_err().code(),
            Code::NotFound
        );

        // Create + idempotency
        let req = sample_create_req(0x42);
        let r1 = client.create(req.clone()).await.unwrap();
        assert!(!r1.deduplicated);
        let r2 = client.create(req).await.unwrap();
        assert!(r2.deduplicated);
        assert_eq!(r1.job_seq, r2.job_seq);

        // Oversized message rejected by server (> 4096 bytes)
        let mut oversized = sample_create_req(0x43);
        oversized.name = "x".repeat(8192);
        let err = client.create(oversized).await.unwrap_err();
        assert!(
            matches!(err.code(), Code::OutOfRange | Code::ResourceExhausted),
            "unexpected status for oversized message: {err:?}"
        );

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tls_handshake_unary_and_bidi_stream() {
        let certs = TestTlsCerts::generate().unwrap();
        let server = GrpcServer::start_tls(&certs).await.unwrap();
        let mut client = GrpcClient::connect_tls(server.addr(), EVAL_AUTH_TOKEN, &certs.ca_pem)
            .await
            .unwrap();

        let sb = client.get(0, 5).await.unwrap();
        assert_eq!(sb.job_seq, 5);

        // Bidi stream with multiple client stdin chunks
        let reqs = vec![
            ExecStreamRequest {
                job_shard: 0,
                job_seq: 5,
                chunk_count: 8,
                chunk_bytes: 256,
                delay_ms: 0,
                stdin_chunk: b"hello ".to_vec(),
            },
            ExecStreamRequest {
                job_shard: 0,
                job_seq: 5,
                chunk_count: 0,
                chunk_bytes: 0,
                delay_ms: 0,
                stdin_chunk: b"world".to_vec(),
            },
        ];
        let mut stream = client.stream_exec_open(reqs).await.unwrap();
        let mut count = 0u32;
        while let Some(c) = stream.message().await.unwrap() {
            assert_eq!(c.seq, count);
            assert_eq!(c.data.len(), 256);
            count += 1;
        }
        assert_eq!(count, 8);
        assert_eq!(server.backend().cancelled_count(), 0);

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn client_cancel_stops_server_stream() {
        let server = GrpcServer::start_plaintext().await.unwrap();
        let mut client = GrpcClient::connect(server.addr(), EVAL_AUTH_TOKEN)
            .await
            .unwrap();

        let req = ExecStreamRequest {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 1000,
            chunk_bytes: 1024,
            delay_ms: 10,
            stdin_chunk: Vec::new(),
        };
        let mut stream = client.stream_exec_open(vec![req]).await.unwrap();
        let first = stream.message().await.unwrap().expect("first chunk");
        assert_eq!(first.seq, 0);
        // Drop stream early -> triggers HTTP/2 RST_STREAM -> server task exits & records cancellation.
        drop(stream);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while server.backend().cancelled_count() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "server did not record stream cancellation within 2s"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(server.backend().cancelled_count(), 1);

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn per_stream_flow_control_isolation() {
        // Stream window = 64 KiB, connection window = 2 MiB on both ends.
        let server =
            GrpcServer::start(GrpcServerConfig::plaintext().with_windows(65_535, 2 * 1024 * 1024))
                .await
                .unwrap();
        let client_cfg = GrpcClientConfig::default().with_windows(65_535, 2 * 1024 * 1024);
        let mut client_a = GrpcClient::connect_with_config(server.addr(), client_cfg)
            .await
            .unwrap();
        // Share exact same HTTP/2 connection!
        let mut client_b = client_a.clone();

        // Stream A asks for 2 MiB (512 x 4 KiB) and stops reading after 1 chunk.
        let req_a = ExecStreamRequest {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 512,
            chunk_bytes: 4096,
            delay_ms: 0,
            stdin_chunk: Vec::new(),
        };
        let mut stream_a = client_a.stream_exec_open(vec![req_a]).await.unwrap();
        let first_a = stream_a.message().await.unwrap().expect("stream A first");
        assert_eq!(first_a.seq, 0);

        // Give server a moment to fill Stream A's 64 KiB stream window and block on backpressure.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Meanwhile Stream B (full 64 chunks) + unary Get on the SAME HTTP/2 connection
        // must complete promptly without being blocked by stalled Stream A!
        let chunks_b = tokio::time::timeout(Duration::from_secs(2), client_b.stream_exec(64, 1024))
            .await
            .expect("stream B timed out due to head-of-line blocking!")
            .unwrap();
        assert_eq!(chunks_b.len(), 64);

        let sb = tokio::time::timeout(Duration::from_secs(1), client_b.get(0, 1))
            .await
            .expect("unary get timed out")
            .unwrap();
        assert_eq!(sb.job_seq, 1);

        drop(stream_a);
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn graceful_drain_completes_inflight_rpc() {
        let mut server = GrpcServer::start_plaintext().await.unwrap();
        let mut client = GrpcClient::connect(server.addr(), EVAL_AUTH_TOKEN)
            .await
            .unwrap();

        // Start an in-flight stream lasting ~100ms (10 chunks x 10ms).
        let req = ExecStreamRequest {
            job_shard: 0,
            job_seq: 1,
            chunk_count: 10,
            chunk_bytes: 128,
            delay_ms: 10,
            stdin_chunk: Vec::new(),
        };
        let mut stream = client.stream_exec_open(vec![req]).await.unwrap();
        let first = stream.message().await.unwrap().expect("chunk 0");
        assert_eq!(first.seq, 0);

        // Trigger graceful drain (GOAWAY) while stream is in flight.
        server.trigger_shutdown();

        // Remaining 9 chunks must still finish cleanly!
        let mut count = 1u32;
        while let Some(c) = stream.message().await.unwrap() {
            assert_eq!(c.seq, count);
            count += 1;
        }
        assert_eq!(count, 10);

        // Drop client so server finishes shutting down cleanly.
        drop(client);
        tokio::time::timeout(Duration::from_secs(3), server.wait_stopped())
            .await
            .expect("server did not finish draining within 3s")
            .unwrap();
    }
}
