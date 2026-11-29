//! Worker-authenticated shared-volume call relay (M9 Package V8).
//!
//! Volume RPC calls from a sandbox travel over the sandbox's pager ring instead of the guest
//! network stack (so deny-all egress policies never sever volume access). The pager verifies
//! `volume_id` against the sandbox's worker-registered `volume_allowlist` and stamps the
//! authoritative `(job_id, tenant_id, placement_epoch)` from [`SandboxRegistration`] before
//! forwarding to the pluggable [`VolumeRelayBackend`].

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_protocol::{JobId, PlacementEpoch, TenantId};

use crate::error::PagerError;
use crate::external::SandboxRegistration;

/// Fixed 4-byte wire frame magic for `rvisor-infra-volume` RPCs (`"RVVM"`).
const VOLUME_FRAME_MAGIC: [u8; 4] = *b"RVVM";

/// Fixed 20-byte `VolumeFrameHeader` size (`magic(4) + version(2) + msg_type(2) + len(4) + corr(8)`).
const VOLUME_FRAME_HEADER_LEN: usize = 20;

/// Maximum permitted `RVVM` frame payload length (16 MiB, matching `rvisor-infra-volume`).
const MAX_VOLUME_FRAME_LEN: usize = 16 * 1024 * 1024;

const RELAY_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Pluggable backend forwarding authenticated shared-volume RPC payloads to `rvisor-infra-volume`.
pub trait VolumeRelayBackend: Send + Sync {
    /// Forward one volume RPC payload stamped with worker-authenticated sandbox identity.
    fn forward(
        &self,
        job_id: JobId,
        tenant_id: TenantId,
        epoch: PlacementEpoch,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError>;
}

/// Authorizing wrapper around a [`VolumeRelayBackend`].
pub struct VolumeRelay {
    backend: Arc<dyn VolumeRelayBackend>,
}

impl fmt::Debug for VolumeRelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VolumeRelay").finish_non_exhaustive()
    }
}

impl VolumeRelay {
    /// Construct a [`VolumeRelay`] delegating authorized calls to `backend`.
    pub fn new(backend: Arc<dyn VolumeRelayBackend>) -> Self {
        Self { backend }
    }

    /// Verify `volume_id` is in `reg.volume_allowlist`, stamp authoritative `(job_id, tenant_id,
    /// placement_epoch)`, and forward `payload`.
    pub fn forward_authorized(
        &self,
        reg: &SandboxRegistration,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        if !reg.is_volume_allowed(volume_id) {
            return Err(PagerError::Unauthorized(format!(
                "sandbox {:?} (tenant {}) is not allowed to access volume {volume_id}",
                reg.job_id, reg.tenant_id
            )));
        }
        self.backend.forward(
            reg.job_id,
            reg.tenant_id,
            reg.placement_epoch,
            volume_id,
            seq,
            payload,
        )
    }
}

/// Target endpoint for [`SocketVolumeRelayBackend`] pointing at a running `rvisor-infra-volume`
/// daemon over TCP or Unix domain sockets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VolumeRelayEndpoint {
    Tcp(String),
    Unix(PathBuf),
}

impl VolumeRelayEndpoint {
    /// Parse a `--volume-addr` endpoint (`unix:///path`, `unix:/path`, `/path`, `./path`, or
    /// TCP `host:port`), matching `rvisor-infra-volume::ListenEndpoint::parse`.
    pub fn parse(spec: &str) -> Result<Self, PagerError> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(PagerError::InvalidConfig(
                "--volume-addr endpoint cannot be empty".into(),
            ));
        }
        if let Some(path) = trimmed.strip_prefix("unix://") {
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if let Some(path) = trimmed.strip_prefix("unix:") {
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        if trimmed.starts_with('/') || trimmed.starts_with("./") {
            return Ok(Self::Unix(PathBuf::from(trimmed)));
        }
        Ok(Self::Tcp(trimmed.to_owned()))
    }
}

enum RelayStream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl RelayStream {
    fn connect(endpoint: &VolumeRelayEndpoint, timeout: Duration) -> io::Result<Self> {
        match endpoint {
            VolumeRelayEndpoint::Tcp(addr) => {
                let s = TcpStream::connect(addr)?;
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
                Ok(Self::Tcp(s))
            }
            VolumeRelayEndpoint::Unix(path) => {
                let s = UnixStream::connect(path)?;
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
                Ok(Self::Unix(s))
            }
        }
    }
}

impl Read for RelayStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for RelayStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Unix(s) => s.flush(),
        }
    }
}

/// [`VolumeRelayBackend`] that forwards authorized `RVVM`-framed volume RPC payloads directly
/// to a running `rvisor-infra-volume` server over TCP or Unix domain sockets.
pub struct SocketVolumeRelayBackend {
    endpoint: VolumeRelayEndpoint,
    timeout: Duration,
    conn: Mutex<Option<RelayStream>>,
}

impl fmt::Debug for SocketVolumeRelayBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SocketVolumeRelayBackend")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl SocketVolumeRelayBackend {
    /// Construct a relay backend targeting `endpoint` with default 10-second socket timeout.
    pub fn new(endpoint: VolumeRelayEndpoint) -> Self {
        Self::with_timeout(endpoint, RELAY_IO_TIMEOUT)
    }

    /// Parse `spec` via [`VolumeRelayEndpoint::parse`] and construct a [`SocketVolumeRelayBackend`].
    pub fn parse(spec: &str) -> Result<Self, PagerError> {
        Ok(Self::new(VolumeRelayEndpoint::parse(spec)?))
    }

    /// Construct a relay backend with an explicit socket read/write timeout.
    pub fn with_timeout(endpoint: VolumeRelayEndpoint, timeout: Duration) -> Self {
        Self {
            endpoint,
            timeout,
            conn: Mutex::new(None),
        }
    }

    fn round_trip_on(stream: &mut RelayStream, frame: &[u8]) -> Result<Vec<u8>, PagerError> {
        stream.write_all(frame)?;
        stream.flush()?;

        let mut hdr = [0u8; VOLUME_FRAME_HEADER_LEN];
        stream.read_exact(&mut hdr)?;
        if hdr[0..4] != VOLUME_FRAME_MAGIC {
            return Err(PagerError::Protocol(format!(
                "invalid RVVM reply magic from volume server: {:?}",
                &hdr[0..4]
            )));
        }
        let body_len = u32::from_le_bytes(hdr[8..12].try_into().expect("4 bytes")) as usize;
        if body_len > MAX_VOLUME_FRAME_LEN {
            return Err(PagerError::Protocol(format!(
                "RVVM reply payload {body_len} exceeds max {MAX_VOLUME_FRAME_LEN}"
            )));
        }

        let mut reply = Vec::with_capacity(VOLUME_FRAME_HEADER_LEN + body_len);
        reply.extend_from_slice(&hdr);
        reply.resize(VOLUME_FRAME_HEADER_LEN + body_len, 0);
        stream.read_exact(&mut reply[VOLUME_FRAME_HEADER_LEN..])?;
        Ok(reply)
    }
}

fn validate_outbound_rvvm_frame(payload: &[u8]) -> Result<(), PagerError> {
    if payload.len() < VOLUME_FRAME_HEADER_LEN {
        return Err(PagerError::InvalidRequest(format!(
            "volume relay payload too short for RVVM header: {} < {VOLUME_FRAME_HEADER_LEN}",
            payload.len()
        )));
    }
    if payload[0..4] != VOLUME_FRAME_MAGIC {
        return Err(PagerError::InvalidRequest(format!(
            "volume relay payload missing RVVM magic: {:?}",
            &payload[0..4]
        )));
    }
    let body_len = u32::from_le_bytes(payload[8..12].try_into().expect("4 bytes")) as usize;
    if body_len > MAX_VOLUME_FRAME_LEN {
        return Err(PagerError::InvalidRequest(format!(
            "volume relay payload body {body_len} exceeds max {MAX_VOLUME_FRAME_LEN}"
        )));
    }
    let expected = VOLUME_FRAME_HEADER_LEN + body_len;
    if payload.len() != expected {
        return Err(PagerError::InvalidRequest(format!(
            "volume relay payload length mismatch: got {}, header declares {expected}",
            payload.len()
        )));
    }
    Ok(())
}

impl VolumeRelayBackend for SocketVolumeRelayBackend {
    fn forward(
        &self,
        _job_id: JobId,
        _tenant_id: TenantId,
        _epoch: PlacementEpoch,
        _volume_id: u64,
        _seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        validate_outbound_rvvm_frame(payload)?;

        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stream) = guard.as_mut() {
            match Self::round_trip_on(stream, payload) {
                Ok(reply) => return Ok(reply),
                Err(_) => {
                    *guard = None;
                }
            }
        }

        let mut fresh = RelayStream::connect(&self.endpoint, self.timeout)?;
        let reply = Self::round_trip_on(&mut fresh, payload)?;
        *guard = Some(fresh);
        Ok(reply)
    }
}
