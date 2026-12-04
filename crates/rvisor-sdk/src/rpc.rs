//! `rvisor-rpc` (`RVRP` v2) transport for the sandbox lifecycle calls served by
//! `rvisor-infra-api --rpc-listen`.
//!
//! Plaintext unary calls use a pool of blocking `SyncClientConn` sockets (no I/O thread hop);
//! TLS, `PING`, and `StreamExec` use one shared multiplexed `ClientConn`. See `BENCHMARKS.md`.

use std::fs;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

use rvisor_protocol::{Attempt, ExitReason, JobId, JobTier, PlacementEpoch, PreemptionOutcome};
use rvisor_rpc::edge::{
    self, CreateSandboxResponse, ExecStreamChunk, ExecStreamRequest, METHOD_STREAM_EXEC,
    SandboxRecord, SandboxState,
};
use rvisor_rpc::{
    CallOptions, ClientConn, ClientConnectConfig, ClientStream, RecvItem, RpcError, StatusCode,
    SyncClientConn, build_client_tls_config,
};

use crate::error::{Error, Result};
use crate::types::{SandboxExit, SandboxInfo, SnapshotMode, TerminateOutcome, parse_job_id};

const MAX_POOL_SIZE: usize = 16;

/// Parsed `rvrp://host:port` / `rvrps://host:port` URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RpcUrl {
    pub raw: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

/// Returns `true` when `url` uses the `rvrp://` or `rvrps://` scheme.
pub fn is_rpc_url(url: &str) -> bool {
    let t = url.trim();
    t.starts_with("rvrp://") || t.starts_with("rvrps://")
}

impl RpcUrl {
    pub(crate) fn parse(input: &str) -> Result<Self> {
        let raw = input.trim().trim_end_matches('/');
        let (rest, tls) = if let Some(r) = raw.strip_prefix("rvrps://") {
            (r, true)
        } else if let Some(r) = raw.strip_prefix("rvrp://") {
            (r, false)
        } else {
            return Err(Error::InvalidConfig(format!(
                "unsupported RPC URL `{raw}` (expected `rvrp://host:port` or `rvrps://host:port`)"
            )));
        };
        let bad = || Error::InvalidConfig(format!("RPC URL `{raw}` must be `host:port`"));
        if rest.contains(['/', '@', '?', '#']) {
            return Err(bad());
        }
        let (host, port) = rest.rsplit_once(':').ok_or_else(bad)?;
        let host = if host.starts_with('[') || host.ends_with(']') {
            let inner = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or_else(bad)?;
            if inner.is_empty() || inner.contains(['[', ']']) || !inner.contains(':') {
                return Err(bad());
            }
            inner
        } else {
            if host.contains(['[', ']', ':']) {
                return Err(bad());
            }
            host
        };
        let port: u16 = port.parse().map_err(|_| bad())?;
        if host.is_empty() || port == 0 {
            return Err(bad());
        }
        Ok(Self {
            raw: raw.to_owned(),
            host: host.to_owned(),
            port,
            tls,
        })
    }
}

/// TLS and connection settings for [`RpcTransport`].
pub(crate) struct RpcSettings<'a> {
    pub url: &'a str,
    pub ca_cert_path: Option<&'a str>,
    pub server_name: Option<&'a str>,
    pub api_key: Option<&'a str>,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

pub(crate) struct RpcTransport {
    url: String,
    host: String,
    port: u16,
    connect_cfg: ClientConnectConfig,
    opts: CallOptions,
    tls: bool,
    pool: Mutex<Vec<SyncClientConn>>,
    mux: Mutex<Option<ClientConn>>,
}

impl RpcTransport {
    pub(crate) fn new(s: &RpcSettings<'_>) -> Result<Self> {
        let url = RpcUrl::parse(s.url)?;
        let mut connect_cfg = ClientConnectConfig {
            connect_timeout: s.connect_timeout,
            ..ClientConnectConfig::default()
        };
        if url.tls {
            let path = s.ca_cert_path.ok_or_else(|| {
                Error::InvalidConfig(format!(
                    "`{}` needs a CA certificate (set {} or ClientConfig::with_rpc_ca_cert)",
                    url.raw,
                    crate::types::ENV_RPC_CA_CERT
                ))
            })?;
            let pem = fs::read(path)
                .map_err(|e| Error::InvalidConfig(format!("read RPC CA cert `{path}`: {e}")))?;
            connect_cfg.tls = Some(
                build_client_tls_config(&pem)
                    .map_err(|e| Error::InvalidConfig(format!("RPC CA cert `{path}`: {e}")))?,
            );
            connect_cfg.tls_server_name = s.server_name.unwrap_or(&url.host).to_owned();
        }
        let mut opts = CallOptions::default().with_deadline(s.request_timeout);
        opts.auth_token = s.api_key.map(ToOwned::to_owned);
        Ok(Self {
            url: url.raw,
            host: url.host,
            port: url.port,
            connect_cfg,
            opts,
            tls: url.tls,
            pool: Mutex::new(Vec::new()),
            mux: Mutex::new(None),
        })
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// Unary call; retries once on a fresh connection when a reused one turns out dead.
    pub(crate) fn call(&self, method: u16, body: &[u8], what: &str) -> Result<Vec<u8>> {
        let res = if self.tls {
            self.with_mux(|c| c.call_unary(method, body, &self.opts))
        } else {
            self.call_pooled(method, body)
        };
        res.map_err(|e| map_rpc_error(e, what))
    }

    /// Resolves on every connect and tries each address, like the HTTP client.
    fn connect<T>(
        &self,
        f: impl Fn(SocketAddr, ClientConnectConfig) -> std::result::Result<T, RpcError>,
    ) -> std::result::Result<T, RpcError> {
        let unavailable = |m: String| RpcError::new(StatusCode::Unavailable, m);
        let addrs = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|e| unavailable(format!("connect {}: resolve: {e}", self.url)))?;
        let mut last = unavailable(format!("connect {}: no addresses", self.url));
        for addr in addrs {
            match f(addr, self.connect_cfg.clone()) {
                Ok(c) => return Ok(c),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn call_pooled(&self, method: u16, body: &[u8]) -> std::result::Result<Vec<u8>, RpcError> {
        let pooled = self.pool.lock().unwrap_or_else(|e| e.into_inner()).pop();
        if let Some(mut conn) = pooled {
            let res = conn
                .call_unary_slice(method, body, &self.opts)
                .map(<[u8]>::to_vec);
            let dead =
                matches!(&res, Err(e) if e.code == StatusCode::Unavailable) && !conn.is_healthy();
            if !dead {
                self.return_pooled(conn);
                return res;
            }
        }
        let mut conn = self.connect(SyncClientConn::connect)?;
        let res = conn
            .call_unary_slice(method, body, &self.opts)
            .map(<[u8]>::to_vec);
        self.return_pooled(conn);
        res
    }

    fn return_pooled(&self, conn: SyncClientConn) {
        if !conn.is_healthy() {
            return;
        }
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < MAX_POOL_SIZE {
            pool.push(conn);
        }
    }

    fn mux_conn(&self, fresh: bool) -> std::result::Result<ClientConn, RpcError> {
        let mut slot = self.mux.lock().unwrap_or_else(|e| e.into_inner());
        if !fresh
            && let Some(c) = slot.as_ref()
            && !c.is_draining()
        {
            return Ok(c.clone());
        }
        let c = self.connect(ClientConn::connect)?;
        *slot = Some(c.clone());
        Ok(c)
    }

    /// Runs `f` on the shared connection, and once more on a fresh one only when the
    /// shared one is dead (`Unavailable` sent by the server is returned as is).
    fn with_mux<T>(
        &self,
        f: impl Fn(&ClientConn) -> std::result::Result<T, RpcError>,
    ) -> std::result::Result<T, RpcError> {
        let conn = self.mux_conn(false)?;
        match f(&conn) {
            Err(e)
                if e.code == StatusCode::Unavailable
                    && (conn.is_draining() || conn.ping(self.opts.deadline).is_err()) =>
            {
                f(&self.mux_conn(true)?)
            }
            other => other,
        }
    }

    pub(crate) fn ping(&self) -> Result<Duration> {
        self.with_mux(|c| c.ping(self.opts.deadline))
            .map_err(|e| map_rpc_error(e, "PING"))
    }

    /// Run one `StreamExec` request to completion and collect every output chunk.
    pub(crate) fn stream_exec(&self, req: &ExecStreamRequest) -> Result<Vec<ExecStreamChunk>> {
        let what = "StreamExec";
        let run = |mut stream: ClientStream| -> std::result::Result<_, RpcError> {
            stream.send(&req.encode())?;
            stream.close_send()?;
            let mut chunks = Vec::new();
            loop {
                match stream.recv_next()? {
                    RecvItem::Data(b) => chunks.push(ExecStreamChunk::decode(&b)?),
                    RecvItem::DataAndEndOk(b) => {
                        if !b.is_empty() {
                            chunks.push(ExecStreamChunk::decode(&b)?);
                        }
                        return Ok(chunks);
                    }
                    RecvItem::EndOk => return Ok(chunks),
                }
            }
        };
        let stream = self
            .with_mux(|c| c.open_stream(METHOD_STREAM_EXEC, &self.opts))
            .map_err(|e| map_rpc_error(e, what))?;
        run(stream).map_err(|e| map_rpc_error(e, what))
    }
}

/// Map an `RVRP` status onto the SDK's HTTP-shaped errors so callers stay transport-agnostic.
pub(crate) fn map_rpc_error(err: RpcError, what: &str) -> Error {
    let path = format!("rvrp:{what}");
    let message = err.message;
    let (status, code) = match err.code {
        StatusCode::NotFound => return Error::NotFound { path, message },
        StatusCode::Unimplemented => return Error::NotImplemented { path, message },
        StatusCode::DeadlineExceeded => return Error::Timeout(format!("{path}: {message}")),
        StatusCode::InvalidArgument | StatusCode::OutOfRange => (400, "invalid_argument"),
        StatusCode::Unauthenticated => (401, "unauthenticated"),
        StatusCode::PermissionDenied => (403, "permission_denied"),
        StatusCode::AlreadyExists => (409, "already_exists"),
        StatusCode::FailedPrecondition => (409, "failed_precondition"),
        StatusCode::Aborted => (409, "aborted"),
        StatusCode::ResourceExhausted => (429, "resource_exhausted"),
        StatusCode::Cancelled => (499, "cancelled"),
        StatusCode::Unavailable | StatusCode::Draining => {
            if message.starts_with("connect ") {
                return Error::Transport(io::Error::new(io::ErrorKind::ConnectionRefused, message));
            }
            (503, "unavailable")
        }
        _ => (500, "internal"),
    };
    Error::HttpStatus {
        status,
        error: Some(code.to_owned()),
        body: String::new(),
        message,
    }
}

pub(crate) fn proto_error(e: RpcError) -> Error {
    Error::Protocol(format!("RVRP decode: {e}"))
}

pub(crate) const fn to_rpc_tier(t: JobTier) -> edge::JobTier {
    match t {
        JobTier::OnDemand => edge::JobTier::OnDemand,
        JobTier::Spot => edge::JobTier::Spot,
        JobTier::Batch => edge::JobTier::Batch,
    }
}

pub(crate) const fn to_rpc_preemption(p: PreemptionOutcome) -> edge::PreemptionOutcome {
    match p {
        PreemptionOutcome::Move => edge::PreemptionOutcome::Move,
        PreemptionOutcome::Stop => edge::PreemptionOutcome::Stop,
        PreemptionOutcome::Terminate => edge::PreemptionOutcome::Terminate,
    }
}

pub(crate) const fn to_rpc_snapshot_mode(m: SnapshotMode) -> Option<edge::SnapshotMode> {
    match m {
        SnapshotMode::Fork => Some(edge::SnapshotMode::Fork),
        SnapshotMode::Stop => Some(edge::SnapshotMode::Stop),
        SnapshotMode::Template | SnapshotMode::Pass => None,
    }
}

const fn from_rpc_tier(t: edge::JobTier) -> JobTier {
    match t {
        edge::JobTier::OnDemand => JobTier::OnDemand,
        edge::JobTier::Spot => JobTier::Spot,
        edge::JobTier::Batch => JobTier::Batch,
    }
}

const fn from_rpc_preemption(p: edge::PreemptionOutcome) -> PreemptionOutcome {
    match p {
        edge::PreemptionOutcome::Move => PreemptionOutcome::Move,
        edge::PreemptionOutcome::Stop => PreemptionOutcome::Stop,
        edge::PreemptionOutcome::Terminate => PreemptionOutcome::Terminate,
    }
}

const fn state_str(s: SandboxState) -> &'static str {
    match s {
        SandboxState::Pending => "pending",
        SandboxState::Running => "running",
        SandboxState::Exited => "exited",
        SandboxState::Stopped => "stopped",
    }
}

/// `TerminateStatus` byte from `rvisor-protocol` (`0` delivered, `1` already exited).
pub(crate) fn terminate_outcome(status: u8) -> Result<TerminateOutcome> {
    match status {
        0 => Ok(TerminateOutcome::Delivered),
        1 => Ok(TerminateOutcome::AlreadyExited),
        other => Err(Error::Protocol(format!(
            "unknown RVRP TerminateSandbox status byte {other}"
        ))),
    }
}

fn placement(worker_id: u64, attempt: u32, epoch: u64) -> SandboxInfo {
    let placed = worker_id != 0;
    SandboxInfo {
        job_id: JobId::ZERO,
        state: String::new(),
        runtime: None,
        worker_id: placed.then_some(worker_id),
        attempt: placed.then_some(Attempt(attempt)),
        epoch: placed.then_some(PlacementEpoch(epoch)),
        control_endpoint: None,
        tier: None,
        batch_start_deadline_unix_ms: None,
        preemption_outcome: None,
        image: None,
        region: None,
        spec_digest: None,
        last_snapshot_id: None,
        exit: None,
    }
}

pub(crate) fn info_from_create(
    r: &CreateSandboxResponse,
    tier: JobTier,
    preemption: PreemptionOutcome,
) -> Result<SandboxInfo> {
    Ok(SandboxInfo {
        job_id: parse_job_id(&r.job_id)?,
        state: state_str(r.state).to_owned(),
        tier: Some(tier),
        preemption_outcome: Some(preemption),
        ..placement(r.worker_id, r.attempt, r.epoch)
    })
}

/// `RVRP` records carry no exit timestamp.
pub(crate) fn info_from_record(r: &SandboxRecord) -> Result<SandboxInfo> {
    let stopped = r.state == SandboxState::Stopped;
    let exited = stopped
        || r.state == SandboxState::Exited
        || r.exit_reason != edge::SandboxExitReason::None;
    let exit = exited.then(|| SandboxExit {
        reason: match r.exit_reason {
            edge::SandboxExitReason::None if stopped => ExitReason::Moved,
            edge::SandboxExitReason::None | edge::SandboxExitReason::Exited => ExitReason::Exited,
            edge::SandboxExitReason::Signaled => ExitReason::Signaled,
            edge::SandboxExitReason::Moved => ExitReason::Moved,
            edge::SandboxExitReason::Killed => ExitReason::Killed,
            edge::SandboxExitReason::Failed => ExitReason::Failed,
        },
        exit_code: r.exit_code,
        exited_at_unix_ms: 0,
        exit_count: r.exit_count.max(1),
    });
    Ok(SandboxInfo {
        job_id: parse_job_id(&r.job_id)?,
        state: state_str(r.state).to_owned(),
        tier: Some(from_rpc_tier(r.tier)),
        preemption_outcome: Some(from_rpc_preemption(r.preemption)),
        exit,
        last_snapshot_id: (r.last_snapshot != [0; 32]).then(|| {
            let mut bytes = [0u8; 16];
            bytes.copy_from_slice(&r.last_snapshot[..16]);
            rvisor_common::id::format_opaque_id_from_bytes(
                rvisor_common::id::ID_PREFIX_SNAP,
                &bytes,
            )
        }),
        ..placement(r.worker_id, r.attempt, r.epoch)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rpc_urls() {
        let u = RpcUrl::parse("rvrp://127.0.0.1:7443/").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.tls), ("127.0.0.1", 7443, false));
        assert_eq!(u.raw, "rvrp://127.0.0.1:7443");
        let u = RpcUrl::parse("rvrps://[::1]:9").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.tls), ("::1", 9, true));
        for bad in [
            "http://x:1",
            "rvrp://x",
            "rvrp://:1",
            "rvrp://x:0",
            "rvrp://x:1/p",
            "rvrp://u@x:1",
        ] {
            assert!(RpcUrl::parse(bad).is_err(), "{bad}");
        }
        assert!(is_rpc_url(" rvrps://h:1") && !is_rpc_url("http://h:1"));
    }

    #[test]
    fn maps_status_codes_to_sdk_errors() {
        let e = |c| map_rpc_error(RpcError::new(c, "m"), "Get");
        assert!(e(StatusCode::NotFound).is_not_found());
        assert!(e(StatusCode::Unimplemented).is_not_implemented());
        assert!(e(StatusCode::DeadlineExceeded).is_timeout());
        assert_eq!(e(StatusCode::Unauthenticated).status_code(), Some(401));
        assert_eq!(e(StatusCode::PermissionDenied).status_code(), Some(403));
        assert_eq!(e(StatusCode::ResourceExhausted).status_code(), Some(429));
        assert_eq!(e(StatusCode::Unavailable).status_code(), Some(503));
        assert!(
            map_rpc_error(
                RpcError::new(StatusCode::Unavailable, "connect x: refused"),
                "x"
            )
            .is_transport()
        );
    }

    #[test]
    fn maps_all_job_tiers_to_and_from_rvrp() {
        for (proto, rpc) in [
            (JobTier::OnDemand, edge::JobTier::OnDemand),
            (JobTier::Spot, edge::JobTier::Spot),
            (JobTier::Batch, edge::JobTier::Batch),
        ] {
            assert_eq!(to_rpc_tier(proto), rpc);
            assert_eq!(from_rpc_tier(rpc), proto);
        }
    }

    #[test]
    fn record_conversion_fills_exit_and_placement() {
        let mut r = SandboxRecord {
            job_id: JobId::new(1, 7).to_string(),
            state: SandboxState::Pending,
            tier: edge::JobTier::Spot,
            preemption: edge::PreemptionOutcome::Stop,
            worker_id: 0,
            attempt: 0,
            epoch: 0,
            cpu_millis: 0,
            memory_mib: 0,
            exit_code: 0,
            exit_count: 0,
            name: String::new(),
            last_snapshot: [0; 32],
            exit_reason: edge::SandboxExitReason::None,
        };
        let info = info_from_record(&r).unwrap();
        assert_eq!(info.job_id, JobId::new(1, 7));
        assert_eq!((info.state.as_str(), info.worker_id), ("pending", None));
        assert_eq!(info.tier, Some(JobTier::Spot));
        assert!(info.exit.is_none() && !info.is_exited());

        r.state = SandboxState::Exited;
        r.worker_id = 9;
        r.attempt = 1;
        r.exit_code = 3;
        r.exit_count = 1;
        let info = info_from_record(&r).unwrap();
        assert_eq!(info.worker_id, Some(9));
        assert_eq!(info.attempt, Some(Attempt(1)));
        assert!(info.last_snapshot_id.is_none() && !info.is_stopped());
        let exit = info.exit.unwrap();
        assert_eq!((exit.exit_code, exit.exit_count), (3, 1));
        assert_eq!(exit.reason, ExitReason::Exited);

        for (reason, expected) in [
            (edge::SandboxExitReason::Killed, ExitReason::Killed),
            (edge::SandboxExitReason::Signaled, ExitReason::Signaled),
            (edge::SandboxExitReason::Failed, ExitReason::Failed),
            (edge::SandboxExitReason::Moved, ExitReason::Moved),
            (edge::SandboxExitReason::Exited, ExitReason::Exited),
        ] {
            r.exit_reason = reason;
            assert_eq!(info_from_record(&r).unwrap().exit.unwrap().reason, expected);
        }
        r.exit_reason = edge::SandboxExitReason::None;
        r.state = SandboxState::Running;
        assert!(info_from_record(&r).unwrap().exit.is_none());
        r.state = SandboxState::Stopped;
        r.last_snapshot = [0xab; 32];
        let info = info_from_record(&r).unwrap();
        assert!(info.is_stopped());
        assert_eq!(info.exit.unwrap().reason, ExitReason::Moved);
        assert!(
            info.last_snapshot_id
                .as_deref()
                .is_some_and(|s| s.starts_with("snap-"))
        );
    }
}
