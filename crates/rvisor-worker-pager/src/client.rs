//! Ergonomic safe client (`PagerClient`) for communicating with `rvisor-worker-pager` over
//! [`rvisor_ring::RingPair`].
//!
//! Tracks locally held blob pins so that after a pager daemon restart,
//! [`PagerClient::reconnect_and_redeclare`] (or [`PagerClient::reconnect_endpoint_and_redeclare`])
//! re-establishes the ring pair, negotiates the wire version, and sends `RedeclarePins` in one
//! call.

use std::collections::HashSet;
use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rvisor_blob::{BlobClass, BlobId, BlobMeta, ExternalPin};
use rvisor_protocol::JobId;
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, MemfdRegion, RingConfig, RingEndpoint, RingPair, RingPairConfig, SpinPolicy,
};

use crate::error::PagerError;
use crate::proto::{
    DEFAULT_PAGER_MAX_MSG_LEN, DEFAULT_PAGER_RING_CAPACITY, MIN_PAGER_PROTO_VERSION,
    PAGER_PROTO_VERSION, PagerRequest, PagerResponse, PrefetchRange, decode_response,
    encode_request, is_supported_proto_version,
};

/// Default per-RPC timeout on [`PagerClient`].
const DEFAULT_CLIENT_TIMEOUT: Duration = Duration::from_secs(30);

/// Pre-sleep spin budget applied to both ring halves of [`PagerClient`] for cacheable and local
/// daemon calls.
pub const PAGER_CLIENT_SPIN_BUDGET: Duration = Duration::from_micros(20);

fn apply_client_spin_budget(endpoint: &mut RingEndpoint) {
    let policy = SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET);
    endpoint.tx_mut().set_spin_policy(policy);
    endpoint.rx_mut().set_spin_policy(policy);
}

/// Returns `true` for request kinds that can be answered from the local pager cache or directly
/// by the daemon in memory, and `false` for requests that always wait on the network, a backing
/// store write, or an uncached peer copy.
const fn request_uses_spin_budget(req: &PagerRequest) -> bool {
    match req {
        PagerRequest::Hello { .. }
        | PagerRequest::ResolveBlob { .. }
        | PagerRequest::QueryBlobPresence { .. }
        | PagerRequest::ResolveExternal { .. }
        | PagerRequest::UnpinBlob { .. }
        | PagerRequest::RedeclarePins { .. }
        | PagerRequest::Prefetch { .. }
        | PagerRequest::PeerServe { .. }
        | PagerRequest::PeerRelease { .. } => true,
        PagerRequest::PutMemfd { .. }
        | PagerRequest::PeerPull { .. }
        | PagerRequest::VolumeRelay { .. } => false,
    }
}

struct SpinPolicyGuard<'a> {
    endpoint: &'a mut RingEndpoint,
    saved: (SpinPolicy, SpinPolicy),
}

impl<'a> SpinPolicyGuard<'a> {
    fn override_both(endpoint: &'a mut RingEndpoint, policy: SpinPolicy) -> Self {
        let saved = (endpoint.tx().spin_policy(), endpoint.rx().spin_policy());
        endpoint.tx_mut().set_spin_policy(policy);
        endpoint.rx_mut().set_spin_policy(policy);
        Self { endpoint, saved }
    }
}

impl Drop for SpinPolicyGuard<'_> {
    fn drop(&mut self) {
        self.endpoint.tx_mut().set_spin_policy(self.saved.0);
        self.endpoint.rx_mut().set_spin_policy(self.saved.1);
    }
}

fn with_call_spin_policy<R>(
    endpoint: &mut RingEndpoint,
    req: &PagerRequest,
    f: impl FnOnce(&mut RingEndpoint) -> R,
) -> R {
    if request_uses_spin_budget(req) {
        return f(endpoint);
    }
    let guard = SpinPolicyGuard::override_both(endpoint, SpinPolicy::Iters(DEFAULT_SPIN_ITERS));
    f(guard.endpoint)
}

/// Default [`RingPairConfig`] sized for pager IPC sessions (256 KiB rings, 128 KiB max frame).
pub fn default_pager_ring_config() -> RingPairConfig {
    let cfg = RingConfig::new(DEFAULT_PAGER_RING_CAPACITY, DEFAULT_PAGER_MAX_MSG_LEN)
        .expect("default pager ring constants are valid");
    RingPairConfig::symmetric(cfg)
}

/// Resolved byte range and read-only host cache file descriptor returned by
/// [`PagerClient::resolve_blob`] and [`PagerClient::resolve_external`].
#[derive(Debug)]
pub struct ResolvedRange {
    /// Read-only open file descriptor referring to the shared host cache file.
    pub file: File,
    /// Starting byte offset of the contiguous present fetch-unit span.
    pub present_offset: u64,
    /// Byte length of the contiguous present fetch-unit span.
    pub present_len: u64,
    /// Total byte length of the resolved blob or external object.
    pub total_len: u64,
}

/// Warden-side IPC client for `rvisor-worker-pager`.
#[derive(Debug)]
pub struct PagerClient {
    job_id: JobId,
    endpoint: RingEndpoint,
    negotiated_version: u16,
    next_req_id: u64,
    socket_path: Option<PathBuf>,
    ring_cfg: RingPairConfig,
    held_pins: HashSet<BlobId>,
    io_timeout: Option<Duration>,
    rx_buf: Vec<u8>,
}

impl PagerClient {
    /// Connect to a `PagerDaemon` listening on `socket_path` using the default pager ring config.
    pub fn connect_unix(job_id: JobId, socket_path: impl AsRef<Path>) -> Result<Self, PagerError> {
        Self::connect_unix_with_config(job_id, socket_path, default_pager_ring_config())
    }

    /// Connect to a `PagerDaemon` listening on `socket_path` with an explicit [`RingPairConfig`].
    pub fn connect_unix_with_config(
        job_id: JobId,
        socket_path: impl AsRef<Path>,
        ring_cfg: RingPairConfig,
    ) -> Result<Self, PagerError> {
        let path = socket_path.as_ref().to_path_buf();
        let stream = UnixStream::connect(&path)?;
        let endpoint = RingPair::send_to_peer(&stream, ring_cfg)?;
        let mut client = Self::from_endpoint_inner(job_id, endpoint, Some(path), ring_cfg)?;
        client.perform_hello()?;
        Ok(client)
    }

    /// Wrap an already-established [`RingEndpoint`] (e.g. from [`RingPair::create`]) and run the
    /// version-negotiation `Hello` handshake.
    pub fn connect_endpoint(job_id: JobId, endpoint: RingEndpoint) -> Result<Self, PagerError> {
        let mut client =
            Self::from_endpoint_inner(job_id, endpoint, None, default_pager_ring_config())?;
        client.perform_hello()?;
        Ok(client)
    }

    /// Accept an incoming pager connection on a warden-bound [`UnixListener`] (supporting jailed
    /// wardens that bind one listening socket before entering their jail) and complete the
    /// `RingPair` + `Hello` handshakes.
    pub fn accept_from_unix_listener(
        job_id: JobId,
        listener: &UnixListener,
    ) -> Result<Self, PagerError> {
        let (stream, _) = listener.accept()?;
        let endpoint = RingPair::attach_from_peer(&stream, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))?;
        let mut client =
            Self::from_endpoint_inner(job_id, endpoint, None, default_pager_ring_config())?;
        client.perform_hello()?;
        Ok(client)
    }

    fn from_endpoint_inner(
        job_id: JobId,
        mut endpoint: RingEndpoint,
        socket_path: Option<PathBuf>,
        ring_cfg: RingPairConfig,
    ) -> Result<Self, PagerError> {
        apply_client_spin_budget(&mut endpoint);
        Ok(Self {
            job_id,
            endpoint,
            negotiated_version: MIN_PAGER_PROTO_VERSION,
            next_req_id: 1,
            socket_path,
            ring_cfg,
            held_pins: HashSet::new(),
            io_timeout: Some(DEFAULT_CLIENT_TIMEOUT),
            rx_buf: Vec::with_capacity(4096),
        })
    }

    /// Override the blocking I/O timeout for ring requests and responses.
    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.io_timeout = timeout;
        self
    }

    /// Return the active pre-sleep [`SpinPolicy`] on this client's `(tx, rx)` ring halves.
    pub fn spin_policy(&self) -> (SpinPolicy, SpinPolicy) {
        (
            self.endpoint.tx().spin_policy(),
            self.endpoint.rx().spin_policy(),
        )
    }

    /// Override the pre-sleep [`SpinPolicy`] on both halves of this client's ring endpoint for
    /// calls that use the client spin budget.
    ///
    /// Calls that always wait on the network, a store write, or an uncached peer copy
    /// ([`Self::volume_relay_call`], [`Self::put_fd`], [`Self::put_memfd`], [`Self::peer_pull`])
    /// use [`SpinPolicy::Iters`]`(`[`DEFAULT_SPIN_ITERS`]`)` for the duration of the call and
    /// restore this policy afterwards. Reconnecting resets the new endpoint back to
    /// [`PAGER_CLIENT_SPIN_BUDGET`].
    pub fn set_spin_policy(&mut self, policy: SpinPolicy) {
        self.endpoint.tx_mut().set_spin_policy(policy);
        self.endpoint.rx_mut().set_spin_policy(policy);
    }

    /// Return the negotiated pager IPC wire protocol version.
    pub const fn negotiated_version(&self) -> u16 {
        self.negotiated_version
    }

    /// Return this client's sandbox [`JobId`].
    pub const fn job_id(&self) -> JobId {
        self.job_id
    }

    /// Borrow the set of [`BlobId`]s currently tracked as pinned by this client.
    pub fn held_pins(&self) -> &HashSet<BlobId> {
        &self.held_pins
    }

    /// Resolve and pin `[offset, offset + len)` of a content-addressed blob.
    pub fn resolve_blob(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        let req = PagerRequest::ResolveBlob {
            blob_id,
            offset,
            len,
        };
        let (resp, fd_opt) = self.call(&req, None)?;
        match resp {
            PagerResponse::Resolved {
                present_offset,
                present_len,
                total_len,
            } => {
                let fd = fd_opt.ok_or_else(|| {
                    PagerError::Protocol("Resolved response missing cache file descriptor".into())
                })?;
                self.held_pins.insert(blob_id);
                Ok(ResolvedRange {
                    file: File::from(fd),
                    present_offset,
                    present_len,
                    total_len,
                })
            }
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to ResolveBlob: {other:?}"
            ))),
        }
    }

    /// Query what of `[offset, offset + len)` of a content-addressed blob is already cached
    /// without triggering any upstream fetch.
    ///
    /// Returns `Ok(Some(range))` with the first contiguous present span intersecting
    /// `[offset, offset + len)`, or `Ok(None)` if no unit in the range is cached.
    ///
    /// # Pinning and budget accounting
    ///
    /// A cache miss (`Ok(None)`) neither pins the blob nor charges job/tenant budgets. A hit
    /// (`Ok(Some(_))`) pins `blob_id` for this job (recording it in [`Self::held_pins`]) and
    /// charges the job and tenant cache budgets under the daemon's configured
    /// [`crate::CacheAccountingMode`] (full blob size by default). If a caller plans a warm
    /// image across many blobs and hits [`PagerError::QuotaExceeded`] partway through, blobs
    /// pinned by earlier hits stay in [`Self::held_pins`] and charged until unpinned or the
    /// job's last registered session closes (releasing pins) and the sandbox is unregistered
    /// (releasing job charges).
    pub fn query_blob_presence(
        &mut self,
        blob_id: BlobId,
        offset: u64,
        len: u64,
    ) -> Result<Option<ResolvedRange>, PagerError> {
        let req = PagerRequest::QueryBlobPresence {
            blob_id,
            offset,
            len,
        };
        let (resp, fd_opt) = self.call(&req, None)?;
        match resp {
            PagerResponse::Resolved {
                present_offset,
                present_len,
                total_len,
            } => {
                let fd = fd_opt.ok_or_else(|| {
                    PagerError::Protocol(
                        "QueryBlobPresence Resolved response missing cache file descriptor".into(),
                    )
                })?;
                self.held_pins.insert(blob_id);
                Ok(Some(ResolvedRange {
                    file: File::from(fd),
                    present_offset,
                    present_len,
                    total_len,
                }))
            }
            PagerResponse::NotPresent => Ok(None),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to QueryBlobPresence: {other:?}"
            ))),
        }
    }

    /// Resolve `[offset, offset + len)` of a worker-authorized external bucket object pinned by
    /// `VersionId` or `ETag`.
    pub fn resolve_external(
        &mut self,
        grant_id: u32,
        key: impl Into<String>,
        pin: ExternalPin,
        offset: u64,
        len: u64,
    ) -> Result<ResolvedRange, PagerError> {
        let req = PagerRequest::ResolveExternal {
            grant_id,
            key: key.into(),
            pin,
            offset,
            len,
        };
        let (resp, fd_opt) = self.call(&req, None)?;
        match resp {
            PagerResponse::Resolved {
                present_offset,
                present_len,
                total_len,
            } => {
                let fd = fd_opt.ok_or_else(|| {
                    PagerError::Protocol(
                        "ResolveExternal response missing cache file descriptor".into(),
                    )
                })?;
                Ok(ResolvedRange {
                    file: File::from(fd),
                    present_offset,
                    present_len,
                    total_len,
                })
            }
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to ResolveExternal: {other:?}"
            ))),
        }
    }

    /// Unpin `blob_id` for this sandbox.
    pub fn unpin_blob(&mut self, blob_id: BlobId) -> Result<(), PagerError> {
        let req = PagerRequest::UnpinBlob { blob_id };
        let (resp, _) = self.call(&req, None)?;
        match resp {
            PagerResponse::Ok => {
                self.held_pins.remove(&blob_id);
                Ok(())
            }
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to UnpinBlob: {other:?}"
            ))),
        }
    }

    /// Explicitly re-declare the full set of pinned blobs held by this sandbox (used after pager
    /// daemon restarts).
    pub fn redeclare_pins(&mut self, blobs: &[BlobId]) -> Result<(), PagerError> {
        let req = PagerRequest::RedeclarePins {
            blobs: blobs.to_vec(),
        };
        let (resp, _) = self.call(&req, None)?;
        match resp {
            PagerResponse::Ok => {
                self.held_pins.clear();
                self.held_pins.extend(blobs.iter().copied());
                Ok(())
            }
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to RedeclarePins: {other:?}"
            ))),
        }
    }

    /// Request asynchronous background prefetch of `targets` into the pager cache.
    pub fn prefetch(&mut self, targets: &[PrefetchRange]) -> Result<(), PagerError> {
        let req = PagerRequest::Prefetch {
            targets: targets.to_vec(),
        };
        let (resp, _) = self.call(&req, None)?;
        match resp {
            PagerResponse::Ok => Ok(()),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to Prefetch: {other:?}"
            ))),
        }
    }

    /// Upload `[offset, offset + len)` from `memfd` via `SCM_RIGHTS`.
    ///
    /// The pager takes a private kernel copy via `pread(2)` before hashing and uploading, and
    /// returns `(BlobId, BlobMeta)` only once durable storage succeeds.
    pub fn put_memfd(
        &mut self,
        class: BlobClass,
        memfd: &MemfdRegion,
        offset: u64,
        len: u64,
    ) -> Result<(BlobId, BlobMeta), PagerError> {
        self.put_fd(class, memfd.as_fd(), offset, len)
    }

    /// Upload `[offset, offset + len)` from a raw borrowed file descriptor via `SCM_RIGHTS`.
    pub fn put_fd(
        &mut self,
        class: BlobClass,
        fd: BorrowedFd<'_>,
        offset: u64,
        len: u64,
    ) -> Result<(BlobId, BlobMeta), PagerError> {
        let req = PagerRequest::PutMemfd { class, offset, len };
        let (resp, _) = self.call(&req, Some(fd))?;
        match resp {
            PagerResponse::PutComplete { blob_id, meta } => Ok((blob_id, meta)),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to PutMemfd: {other:?}"
            ))),
        }
    }

    /// Serve `memfd` (`0..total_len`) as an uncached live-migration peer transfer under
    /// `transfer_key`.
    pub fn peer_serve(
        &mut self,
        transfer_key: impl Into<String>,
        memfd: &MemfdRegion,
        total_len: u64,
    ) -> Result<(), PagerError> {
        let req = PagerRequest::PeerServe {
            transfer_key: transfer_key.into(),
            total_len,
        };
        let (resp, _) = self.call(&req, Some(memfd.as_fd()))?;
        match resp {
            PagerResponse::Ok => Ok(()),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to PeerServe: {other:?}"
            ))),
        }
    }

    /// Pull `len` bytes from peer transfer `transfer_key` at `src_offset` directly into
    /// `dst_memfd` at `dst_offset` (uncached).
    pub fn peer_pull(
        &mut self,
        transfer_key: impl Into<String>,
        src_offset: u64,
        dst_memfd: &MemfdRegion,
        dst_offset: u64,
        len: u64,
    ) -> Result<(), PagerError> {
        let req = PagerRequest::PeerPull {
            transfer_key: transfer_key.into(),
            src_offset,
            dst_offset,
            len,
        };
        let (resp, _) = self.call(&req, Some(dst_memfd.as_fd()))?;
        match resp {
            PagerResponse::Ok => Ok(()),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to PeerPull: {other:?}"
            ))),
        }
    }

    /// Release a previously served live-migration peer transfer.
    pub fn peer_release(&mut self, transfer_key: impl Into<String>) -> Result<(), PagerError> {
        let req = PagerRequest::PeerRelease {
            transfer_key: transfer_key.into(),
        };
        let (resp, _) = self.call(&req, None)?;
        match resp {
            PagerResponse::Ok => Ok(()),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to PeerRelease: {other:?}"
            ))),
        }
    }

    /// Send a shared-volume RPC payload through the worker-authenticated volume relay (M9 V8).
    pub fn volume_relay_call(
        &mut self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, PagerError> {
        let req = PagerRequest::VolumeRelay {
            volume_id,
            seq,
            payload: payload.to_vec(),
        };
        let (resp, _) = self.call(&req, None)?;
        match resp {
            PagerResponse::VolumeRelayReply { payload } => Ok(payload),
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to VolumeRelay: {other:?}"
            ))),
        }
    }

    /// Reconnect to the restarted pager daemon on the previously connected Unix socket path,
    /// negotiate protocol version, and immediately re-declare all locally held pins.
    pub fn reconnect_and_redeclare(&mut self) -> Result<(), PagerError> {
        let path = self.socket_path.clone().ok_or_else(|| {
            PagerError::InvalidConfig(
                "client was not connected via Unix socket; use reconnect_endpoint_and_redeclare"
                    .into(),
            )
        })?;
        let stream = UnixStream::connect(&path)?;
        let new_endpoint = RingPair::send_to_peer(&stream, self.ring_cfg)?;
        self.reconnect_endpoint_and_redeclare(new_endpoint)
    }

    /// Replace the underlying [`RingEndpoint`] (after a pager restart), run `Hello`, and
    /// immediately send `RedeclarePins` for all locally held pins.
    pub fn reconnect_endpoint_and_redeclare(
        &mut self,
        mut new_endpoint: RingEndpoint,
    ) -> Result<(), PagerError> {
        self.endpoint.close();
        apply_client_spin_budget(&mut new_endpoint);
        self.endpoint = new_endpoint;
        self.negotiated_version = MIN_PAGER_PROTO_VERSION;
        self.perform_hello()?;
        let pins: Vec<BlobId> = self.held_pins.iter().copied().collect();
        self.redeclare_pins(&pins)?;
        Ok(())
    }

    /// Close the underlying shared-memory rings cleanly.
    pub fn close(&mut self) {
        self.endpoint.close();
    }

    fn perform_hello(&mut self) -> Result<(), PagerError> {
        let req = PagerRequest::Hello {
            min_version: MIN_PAGER_PROTO_VERSION,
            max_version: PAGER_PROTO_VERSION,
            job_id: self.job_id,
        };
        let (resp, _) = self.call(&req, None)?;
        match resp {
            PagerResponse::HelloAck { negotiated_version } => {
                if !is_supported_proto_version(negotiated_version) {
                    return Err(PagerError::UnsupportedVersion {
                        found: negotiated_version,
                        min: MIN_PAGER_PROTO_VERSION,
                        max: PAGER_PROTO_VERSION,
                    });
                }
                self.negotiated_version = negotiated_version;
                Ok(())
            }
            PagerResponse::Error { code, message } => Err(PagerError::from_wire(code, message)),
            other => Err(PagerError::Protocol(format!(
                "unexpected response to Hello: {other:?}"
            ))),
        }
    }

    fn call(
        &mut self,
        req: &PagerRequest,
        send_fd: Option<BorrowedFd<'_>>,
    ) -> Result<(PagerResponse, Option<OwnedFd>), PagerError> {
        let expected_send_fds = req.expected_fd_count();
        if (expected_send_fds == 1) != send_fd.is_some() {
            return Err(PagerError::InvalidRequest(
                "request file descriptor presence does not match message type".into(),
            ));
        }

        let req_id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);

        let encoded = encode_request(self.negotiated_version, req_id, req)?;
        let io_timeout = self.io_timeout;
        let rx_buf = &mut self.rx_buf;

        with_call_spin_policy(&mut self.endpoint, req, |endpoint| {
            if let Some(fd) = send_fd {
                endpoint.send_all_fds(&req_id.to_le_bytes(), &[fd])?;
            }
            endpoint.send_blocking(&encoded, io_timeout)?;

            rx_buf.clear();
            let _ = endpoint.recv_blocking(rx_buf, io_timeout)?;
            let frame = decode_response(rx_buf)?;
            if frame.req_id != req_id {
                return Err(PagerError::Protocol(format!(
                    "mismatched response req_id: expected {req_id}, got {}",
                    frame.req_id
                )));
            }

            let recv_fd = if frame.response.expected_fd_count() > 0 {
                let (tag, mut fds) = endpoint.recv_all_fds(8, 1)?;
                if tag.as_slice() != req_id.to_le_bytes() {
                    return Err(PagerError::Protocol(
                        "SCM_RIGHTS response correlation tag does not match req_id".into(),
                    ));
                }
                if fds.len() != 1 {
                    return Err(PagerError::Protocol(format!(
                        "expected 1 SCM_RIGHTS fd, received {}",
                        fds.len()
                    )));
                }
                fds.pop()
            } else {
                None
            };

            Ok((frame.response, recv_fd))
        })
    }
}

#[cfg(test)]
mod tests {
    use rvisor_blob::hash_data;

    use super::*;

    #[test]
    fn slow_requests_use_default_spin_and_restore_policy() {
        let (mut ep, _peer) = RingPair::create(default_pager_ring_config()).unwrap();
        apply_client_spin_budget(&mut ep);

        let budget = (
            SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET),
            SpinPolicy::Duration(PAGER_CLIENT_SPIN_BUDGET),
        );
        let default_spin = (
            SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
            SpinPolicy::Iters(DEFAULT_SPIN_ITERS),
        );
        let blob_id = hash_data(b"spin-policy-unit-test");

        let budgeted_reqs = [
            PagerRequest::Hello {
                min_version: MIN_PAGER_PROTO_VERSION,
                max_version: PAGER_PROTO_VERSION,
                job_id: JobId::new(1, 1),
            },
            PagerRequest::ResolveBlob {
                blob_id,
                offset: 0,
                len: 4096,
            },
            PagerRequest::QueryBlobPresence {
                blob_id,
                offset: 0,
                len: 4096,
            },
            PagerRequest::ResolveExternal {
                grant_id: 1,
                key: "k".into(),
                pin: ExternalPin::Etag("e".into()),
                offset: 0,
                len: 4096,
            },
            PagerRequest::UnpinBlob { blob_id },
            PagerRequest::RedeclarePins {
                blobs: vec![blob_id],
            },
            PagerRequest::Prefetch {
                targets: vec![PrefetchRange {
                    blob_id,
                    offset: 0,
                    len: 4096,
                }],
            },
            PagerRequest::PeerServe {
                transfer_key: "t".into(),
                total_len: 4096,
            },
            PagerRequest::PeerRelease {
                transfer_key: "t".into(),
            },
        ];

        for req in &budgeted_reqs {
            let observed = with_call_spin_policy(&mut ep, req, |ep| {
                (ep.tx().spin_policy(), ep.rx().spin_policy())
            });
            assert_eq!(observed, budget, "expected budget during {req:?}");
            assert_eq!((ep.tx().spin_policy(), ep.rx().spin_policy()), budget);
        }

        let slow_reqs = [
            PagerRequest::PutMemfd {
                class: BlobClass::Data,
                offset: 0,
                len: 4096,
            },
            PagerRequest::PeerPull {
                transfer_key: "t".into(),
                src_offset: 0,
                dst_offset: 0,
                len: 4096,
            },
            PagerRequest::VolumeRelay {
                volume_id: 1,
                seq: 1,
                payload: vec![1, 2, 3],
            },
        ];

        for req in &slow_reqs {
            let observed = with_call_spin_policy(&mut ep, req, |ep| {
                (ep.tx().spin_policy(), ep.rx().spin_policy())
            });
            assert_eq!(
                observed, default_spin,
                "expected ring default spin during {req:?}"
            );
            assert_eq!(
                (ep.tx().spin_policy(), ep.rx().spin_policy()),
                budget,
                "expected budget restored after Ok {req:?}"
            );

            let res: Result<(), PagerError> = with_call_spin_policy(&mut ep, req, |ep| {
                assert_eq!((ep.tx().spin_policy(), ep.rx().spin_policy()), default_spin);
                Err(PagerError::Protocol("simulated error".into()))
            });
            assert!(res.is_err());
            assert_eq!(
                (ep.tx().spin_policy(), ep.rx().spin_policy()),
                budget,
                "expected budget restored after Err {req:?}"
            );
        }

        // Restores a caller-overridden policy (not hardcoded to PAGER_CLIENT_SPIN_BUDGET).
        let custom = SpinPolicy::Duration(Duration::from_micros(5));
        ep.tx_mut().set_spin_policy(custom);
        ep.rx_mut().set_spin_policy(custom);
        let err: Result<(), PagerError> = with_call_spin_policy(&mut ep, &slow_reqs[2], |ep| {
            assert_eq!((ep.tx().spin_policy(), ep.rx().spin_policy()), default_spin);
            Err(PagerError::Protocol("simulated error".into()))
        });
        assert!(err.is_err());
        assert_eq!(
            (ep.tx().spin_policy(), ep.rx().spin_policy()),
            (custom, custom)
        );
    }
}
