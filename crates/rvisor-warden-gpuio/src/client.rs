//! Thread-safe client library (`BrokerClient`) for wardens communicating with a GPU device broker.
//!
//! Uses a leader-follower multiplexed UDS channel for control operations and `SCM_RIGHTS`
//! FD passing, plus the per-epoch lock-free Vyukov SHM futex ring for hot-path `Ioctl` calls.

use std::collections::HashMap;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::arena::{ArenaLease, SharedArena};
use crate::error::{BrokerError, Result};
use crate::protocol::{
    AttachRole, BrokerFd, BrokerStateSnapshot, IOCTL_FLAG_PATCHED, IoctlPatch, IoctlResult,
    MAP_TRANSIENT_SCATTER_MIN_VERSION, MAX_IOCTL_PATCHES, MIN_SUPPORTED_PROTOCOL_VERSION,
    PATCHES_PROTOCOL_VERSION, POLL_NOTIFIER_MIN_VERSION, PROTOCOL_VERSION, PollLatchResult,
    Request, Response, TransientMapInfo, TransientMappingId, TransientScatterRun, WardenRole,
};
use crate::ring::{IoctlJobRequest, IoctlRing};
use crate::sys;
use crate::uds::{UdsFrameReader, send_frame};

struct DemuxState {
    reader: Option<UdsFrameReader>,
    completed: HashMap<u64, Result<(Response, Vec<OwnedFd>)>>,
    closed_err: Option<BrokerError>,
}

/// Safe, `Send + Sync` client handle to a running [`crate::BrokerServer`].
pub struct BrokerClient {
    writer: Mutex<UnixStream>,
    /// `writer`'s descriptor, polled without its lock (valid while `writer` lives).
    sock_fd: RawFd,
    demux: Mutex<DemuxState>,
    demux_cv: Condvar,
    next_corr: AtomicU64,
    arena: SharedArena,
    ring: OnceLock<Arc<IoctlRing>>,
    protocol_version: u16,
    max_ioctl_param_len: u32,
    epoch: AtomicU64,
    role: AtomicU8,
}

impl BrokerClient {
    /// Connects to a broker at `socket_path` and attaches as the `Active` warden.
    pub fn connect(socket_path: impl AsRef<Path>) -> Result<Self> {
        Self::connect_with_versions(
            socket_path,
            AttachRole::Active,
            MIN_SUPPORTED_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
        )
    }

    /// Connects to a broker at `socket_path` and attaches as the `Standby` warden for
    /// two-phase zero-downtime upgrade.
    pub fn attach_standby(socket_path: impl AsRef<Path>) -> Result<Self> {
        Self::connect_with_versions(
            socket_path,
            AttachRole::Standby,
            MIN_SUPPORTED_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
        )
    }

    /// Connects to a broker specifying explicit `[min_version, max_version]` for protocol
    /// version negotiation (`N` and `N - 1`).
    pub fn connect_with_versions(
        socket_path: impl AsRef<Path>,
        attach_role: AttachRole,
        min_version: u16,
        max_version: u16,
    ) -> Result<Self> {
        let stream = UnixStream::connect(socket_path.as_ref())?;
        let sock_fd = stream.as_raw_fd();
        let req = Request::Attach {
            role: attach_role,
            min_version,
            max_version,
        };
        let (hdr, payload) = req.encode(max_version, 1)?;
        send_frame(sock_fd, &hdr, &payload, &[])?;

        let mut reader = UdsFrameReader::new(sock_fd);
        let (rhdr, rpayload, mut rfds) = reader.recv_frame()?;
        let resp = Response::decode(&rhdr, &rpayload)?;

        let attach = match resp {
            Response::Attach(a) => a,
            Response::Error {
                code,
                errno,
                detail,
            } => return Err(BrokerError::from_wire(code, errno, detail)),
            other => {
                return Err(BrokerError::Protocol(format!(
                    "unexpected response to Attach: {other:?}"
                )));
            }
        };

        let expected_fds = if attach.has_ring { 2 } else { 1 };
        if rfds.len() != expected_fds {
            return Err(BrokerError::Protocol(format!(
                "Attach expected {expected_fds} fd(s), received {}",
                rfds.len()
            )));
        }

        let ring = OnceLock::new();
        let ring_fd = if attach.has_ring {
            Some(rfds.remove(1))
        } else {
            None
        };
        let arena_fd = rfds.remove(0);

        let arena_size = usize::try_from(attach.arena_size)
            .map_err(|_| BrokerError::Protocol("arena_size overflows usize".into()))?;
        let arena = SharedArena::from_fd(arena_fd, attach.arena_base, arena_size)?;

        if let Some(rfd) = ring_fd {
            let ioctl_ring = Arc::new(IoctlRing::from_fd(rfd)?);
            let _ = ring.set(ioctl_ring);
        }

        Ok(Self {
            writer: Mutex::new(stream),
            sock_fd,
            demux: Mutex::new(DemuxState {
                reader: Some(reader),
                completed: HashMap::new(),
                closed_err: None,
            }),
            demux_cv: Condvar::new(),
            next_corr: AtomicU64::new(2),
            arena,
            ring,
            protocol_version: attach.negotiated_version,
            max_ioctl_param_len: attach.max_ioctl_param_len,
            epoch: AtomicU64::new(attach.epoch),
            role: AtomicU8::new(attach.role as u8),
        })
    }

    /// Returns a reference to the fixed-address shared parameter arena.
    pub fn arena(&self) -> &SharedArena {
        &self.arena
    }

    /// Returns the negotiated wire protocol version for this connection.
    pub const fn protocol_version(&self) -> u16 {
        self.protocol_version
    }

    /// Returns the broker's maximum allowed ioctl parameter block length.
    pub const fn max_ioctl_param_len(&self) -> u32 {
        self.max_ioctl_param_len
    }

    /// Returns the last observed active epoch.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Returns the locally tracked [`WardenRole`] of this connection.
    pub fn role(&self) -> WardenRole {
        WardenRole::from_u8(self.role.load(Ordering::Acquire)).unwrap_or(WardenRole::Demoted)
    }

    /// Sends a `Ping` health/latency check and verifies the echoed nonce.
    pub fn ping(&self, nonce: u64) -> Result<u64> {
        let (resp, _) = self.call_uds(&Request::Ping { nonce }, &[])?;
        match resp {
            Response::Pong { nonce: got, epoch } => {
                if got != nonce {
                    return Err(BrokerError::Protocol(format!(
                        "ping nonce mismatch: sent {nonce}, got {got}"
                    )));
                }
                self.epoch.store(epoch, Ordering::Release);
                Ok(got)
            }
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to Ping: {other:?}"
            ))),
        }
    }

    /// Queries the broker's protocol version, epoch, arena metadata, and open FD table.
    pub fn get_state(&self) -> Result<BrokerStateSnapshot> {
        let (resp, _) = self.call_uds(&Request::GetState, &[])?;
        match resp {
            Response::State(snap) => {
                self.epoch.store(snap.epoch, Ordering::Release);
                self.role.store(snap.your_role as u8, Ordering::Release);
                Ok(snap)
            }
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to GetState: {other:?}"
            ))),
        }
    }

    /// Opens a host device or allowed path in the broker process.
    pub fn open_device(&self, path: impl AsRef<Path>, flags: i32) -> Result<BrokerFd> {
        let path_str = path
            .as_ref()
            .to_str()
            .ok_or_else(|| BrokerError::PathNotAllowed("non-UTF-8 path".into()))?
            .to_owned();
        let (resp, _) = self.call_uds(
            &Request::OpenDevice {
                path: path_str,
                flags: flags as u32,
            },
            &[],
        )?;
        match resp {
            Response::Fd(fd) => Ok(fd),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to OpenDevice: {other:?}"
            ))),
        }
    }

    /// Closes a broker-held descriptor.
    pub fn close_fd(&self, fd: BrokerFd) -> Result<()> {
        let (resp, _) = self.call_uds(&Request::CloseFd { fd }, &[])?;
        match resp {
            Response::Ok => Ok(()),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to CloseFd: {other:?}"
            ))),
        }
    }

    /// Issues an ioctl on `fd` using the lock-free SHM futex ring fast path when `Active`,
    /// or over the control UDS when no ring is attached (so the broker authoritatively
    /// enforces `StandbyRestricted` / `NotActive`).
    pub fn ioctl(
        &self,
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
    ) -> Result<IoctlResult> {
        if let Some(ring) = self.ring.get() {
            return ring.submit_and_wait_while(
                IoctlJobRequest::plain(fd, request, arena_offset, arena_len),
                || self.broker_connected(),
            );
        }
        self.ioctl_via_uds(fd, request, arena_offset, arena_len)
    }

    /// Like [`Self::ioctl`], but the broker runs the ioctl on a private copy of the block with
    /// `patches` applied (broker descriptors and self-referencing pointers). Needs a broker
    /// that negotiated [`PATCHES_PROTOCOL_VERSION`].
    pub fn ioctl_patched(
        &self,
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
        patches: [IoctlPatch; MAX_IOCTL_PATCHES],
    ) -> Result<IoctlResult> {
        let req = self.patched_request(fd, request, arena_offset, arena_len, patches)?;
        if let Some(ring) = self.ring.get() {
            return ring.submit_and_wait_while(req, || self.broker_connected());
        }
        self.uds_ioctl(req)
    }

    /// [`Self::ioctl_patched`] forced over the UDS control channel.
    pub fn ioctl_patched_via_uds(
        &self,
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
        patches: [IoctlPatch; MAX_IOCTL_PATCHES],
    ) -> Result<IoctlResult> {
        self.uds_ioctl(self.patched_request(fd, request, arena_offset, arena_len, patches)?)
    }

    /// Whether the broker still holds its end of the control socket (it closes on broker exit).
    fn broker_connected(&self) -> bool {
        let gone = libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP;
        !sys::poll_once_nonblocking(self.sock_fd, libc::POLLRDHUP)
            .is_ok_and(|revents| revents & gone != 0)
    }

    fn patched_request(
        &self,
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
        patches: [IoctlPatch; MAX_IOCTL_PATCHES],
    ) -> Result<IoctlJobRequest> {
        if self.protocol_version < PATCHES_PROTOCOL_VERSION {
            return Err(BrokerError::InvalidArgument(format!(
                "broker negotiated protocol {}; ioctl patches need {PATCHES_PROTOCOL_VERSION}",
                self.protocol_version
            )));
        }
        Ok(IoctlJobRequest {
            flags: IOCTL_FLAG_PATCHED,
            patches,
            ..IoctlJobRequest::plain(fd, request, arena_offset, arena_len)
        })
    }

    /// Issues an ioctl referencing the exact offset and length of `lease`.
    pub fn ioctl_with_lease(
        &self,
        fd: BrokerFd,
        request: u64,
        lease: &ArenaLease<'_>,
    ) -> Result<IoctlResult> {
        let len = u32::try_from(lease.len()).map_err(|_| BrokerError::ParamTooLarge {
            len: u32::MAX,
            max: self.max_ioctl_param_len,
        })?;
        self.ioctl(fd, request, lease.offset() as u64, len)
    }

    /// Issues an ioctl explicitly over the UDS control channel (still dispatched onto the
    /// broker's bounded worker pool).
    pub fn ioctl_via_uds(
        &self,
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
    ) -> Result<IoctlResult> {
        self.uds_ioctl(IoctlJobRequest::plain(fd, request, arena_offset, arena_len))
    }

    fn uds_ioctl(&self, req: IoctlJobRequest) -> Result<IoctlResult> {
        let (resp, _) = self.call_uds(
            &Request::Ioctl {
                fd: req.fd,
                request: req.request,
                arena_offset: req.arena_offset,
                arena_len: req.arena_len,
                flags: req.flags,
                patches: req.patches,
            },
            &[],
        )?;
        match resp {
            Response::Ioctl(res) => Ok(res),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to Ioctl: {other:?}"
            ))),
        }
    }

    /// Transfers an OS file descriptor into the broker's descriptor table via `SCM_RIGHTS`.
    pub fn import_fd(&self, fd: BorrowedFd<'_>) -> Result<BrokerFd> {
        let (resp, _) = self.call_uds(&Request::ImportFd { flags: 0 }, &[fd.as_raw_fd()])?;
        match resp {
            Response::Fd(bfd) => Ok(bfd),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to ImportFd: {other:?}"
            ))),
        }
    }

    /// Duplicates a broker-held file descriptor into this warden process via `SCM_RIGHTS`.
    /// Permitted in both `Active` and `Standby` roles.
    pub fn export_fd(&self, fd: BrokerFd) -> Result<OwnedFd> {
        let (resp, mut rfds) = self.call_uds(&Request::ExportFd { fd }, &[])?;
        match resp {
            Response::FdExported(_) => rfds.pop().ok_or_else(|| {
                BrokerError::Protocol("ExportFd reply missing SCM_RIGHTS fd".into())
            }),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to ExportFd: {other:?}"
            ))),
        }
    }

    /// Maps `[offset, offset + len)` of broker-held `fd` transiently into the broker's
    /// address space (e.g., for DMA pinning ioctls), returning the broker VA and mapping ID.
    pub fn map_transient(
        &self,
        fd: BrokerFd,
        offset: u64,
        len: u64,
        prot: u32,
    ) -> Result<TransientMapInfo> {
        let (resp, _) = self.call_uds(
            &Request::MapTransient {
                fd,
                offset,
                len,
                prot,
            },
            &[],
        )?;
        match resp {
            Response::TransientMapped(info) => Ok(info),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to MapTransient: {other:?}"
            ))),
        }
    }

    /// Maps multiple broker-held backing runs contiguously into one broker VA span.
    ///
    /// Requires a broker that negotiated [`MAP_TRANSIENT_SCATTER_MIN_VERSION`].
    pub fn map_transient_scatter(
        &self,
        runs: &[TransientScatterRun],
        prot: u32,
    ) -> Result<TransientMapInfo> {
        if self.protocol_version < MAP_TRANSIENT_SCATTER_MIN_VERSION {
            return Err(BrokerError::Protocol(format!(
                "broker negotiated protocol {}; MapTransientScatter needs {MAP_TRANSIENT_SCATTER_MIN_VERSION}",
                self.protocol_version
            )));
        }
        let (resp, _) = self.call_uds(
            &Request::MapTransientScatter {
                prot,
                runs: runs.to_vec(),
            },
            &[],
        )?;
        match resp {
            Response::TransientMapped(info) => Ok(info),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to MapTransientScatter: {other:?}"
            ))),
        }
    }

    /// Unmaps a transient broker mapping previously created by [`Self::map_transient`]
    /// or [`Self::map_transient_scatter`].
    pub fn unmap_transient(&self, mapping_id: TransientMappingId) -> Result<()> {
        let (resp, _) = self.call_uds(&Request::UnmapTransient { mapping_id }, &[])?;
        match resp {
            Response::Ok => Ok(()),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to UnmapTransient: {other:?}"
            ))),
        }
    }

    /// Arms edge-triggered poll monitoring on `fd` for POSIX `POLL*` bitmask `events`.
    pub fn arm_poll(&self, fd: BrokerFd, events: u32) -> Result<()> {
        let (resp, _) = self.call_uds(&Request::ArmPoll { fd, events }, &[])?;
        match resp {
            Response::Ok => Ok(()),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to ArmPoll: {other:?}"
            ))),
        }
    }

    /// Atomically retrieves and clears latched edge-triggered readiness events for `fd`.
    pub fn take_poll_latch(&self, fd: BrokerFd) -> Result<PollLatchResult> {
        let (resp, _) = self.call_uds(&Request::TakePollLatch { fd }, &[])?;
        match resp {
            Response::PollLatched(latch) => Ok(latch),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to TakePollLatch: {other:?}"
            ))),
        }
    }

    /// Read end of a pipe that gets a byte whenever the broker latches poll readiness while
    /// this connection is `Active` (once more on promotion), and reaches EOF when the
    /// connection ends. `None` from an `N - 1` broker, which never notifies. A second call
    /// on one connection fails with [`BrokerError::InvalidArgument`].
    pub fn poll_notifier(&self) -> Result<Option<OwnedFd>> {
        if self.protocol_version < POLL_NOTIFIER_MIN_VERSION {
            return Ok(None);
        }
        let (resp, mut rfds) = self.call_uds(&Request::PollNotifier, &[])?;
        match resp {
            Response::PollNotifier => rfds.pop().map(Some).ok_or_else(|| {
                BrokerError::Protocol("PollNotifier reply missing SCM_RIGHTS fd".into())
            }),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to PollNotifier: {other:?}"
            ))),
        }
    }

    /// Atomically promotes this `Standby` warden to `Active`, increments the broker epoch,
    /// demotes any previous active warden, and installs the new epoch's SHM ioctl ring.
    pub fn commit_active(&self) -> Result<u64> {
        let (resp, mut rfds) = self.call_uds(&Request::CommitActive, &[])?;
        match resp {
            Response::Commit(c) => {
                if c.has_ring {
                    let rfd = rfds.pop().ok_or_else(|| {
                        BrokerError::Protocol("CommitActive reply missing SHM ring fd".into())
                    })?;
                    let ring = Arc::new(IoctlRing::from_fd(rfd)?);
                    let _ = self.ring.set(ring);
                }
                self.epoch.store(c.epoch, Ordering::Release);
                self.role.store(WardenRole::Active as u8, Ordering::Release);
                Ok(c.epoch)
            }
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to CommitActive: {other:?}"
            ))),
        }
    }

    /// Cleanly detaches this warden from the broker and closes the connection.
    ///
    /// If this was the last attached warden (`Active` or `Standby`), the broker
    /// tears down all host descriptors and exits cleanly.
    pub fn detach(self) -> Result<()> {
        let (resp, _) = self.call_uds(&Request::Detach, &[])?;
        match resp {
            Response::Ok => Ok(()),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to Detach: {other:?}"
            ))),
        }
    }

    /// Leader-follower multiplexed control RPC over the UDS connection.
    fn call_uds(&self, req: &Request, fds: &[RawFd]) -> Result<(Response, Vec<OwnedFd>)> {
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        let (hdr, payload) = req.encode(self.protocol_version, corr)?;
        {
            let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            send_frame(writer.as_raw_fd(), &hdr, &payload, fds)?;
        }

        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(res) = st.completed.remove(&corr) {
                return Self::unwrap_response(res);
            }
            if let Some(err) = &st.closed_err {
                return Err(err.clone());
            }
            if let Some(mut reader) = st.reader.take() {
                drop(st);
                let frame_res = reader.recv_frame();
                st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
                st.reader = Some(reader);
                match frame_res {
                    Ok((rhdr, rpayload, rfds)) => {
                        let parsed = Response::decode(&rhdr, &rpayload).map(|r| (r, rfds));
                        if rhdr.correlation_id == corr {
                            self.demux_cv.notify_all();
                            return Self::unwrap_response(parsed);
                        }
                        st.completed.insert(rhdr.correlation_id, parsed);
                        self.demux_cv.notify_all();
                    }
                    Err(err) => {
                        st.closed_err = Some(err.clone());
                        self.demux_cv.notify_all();
                        return Err(err);
                    }
                }
            } else {
                st = self.demux_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn unwrap_response(res: Result<(Response, Vec<OwnedFd>)>) -> Result<(Response, Vec<OwnedFd>)> {
        let (resp, rfds) = res?;
        if let Response::Error {
            code,
            errno,
            detail,
        } = resp
        {
            return Err(BrokerError::from_wire(code, errno, detail));
        }
        Ok((resp, rfds))
    }
}
