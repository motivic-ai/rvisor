//! Thread-safe client library (`BrokerClient`) for wardens communicating with a GPU device broker.
//!
//! Uses a leader-follower multiplexed UDS channel for control operations and `SCM_RIGHTS`
//! FD passing, plus the per-epoch lock-free Vyukov SHM futex ring for hot-path `Ioctl` calls.

use std::collections::HashMap;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::arena::{ArenaLease, SharedArena};
use crate::error::{BrokerError, Result};
use crate::protocol::{
    AttachRole, BrokerFd, BrokerStateSnapshot, IOCTL_FLAG_PATCHED, IoctlPatch, IoctlResult,
    MAX_IOCTL_PATCHES, PollLatchResult, Request, Response, TransientMapInfo, TransientMappingId,
    TransientScatterRun, WardenRole,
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
    stream: UnixStream,
    writer: Mutex<()>,
    demux: Mutex<DemuxState>,
    demux_cv: Condvar,
    next_corr: AtomicU64,
    arena: SharedArena,
    ring: OnceLock<Arc<IoctlRing>>,
    max_ioctl_param_len: u32,
    epoch: AtomicU64,
    role: AtomicU8,
}

impl BrokerClient {
    /// Connects to a broker at `socket_path` and attaches as the `Active` warden.
    pub fn connect(socket_path: impl AsRef<Path>) -> Result<Self> {
        Self::attach(socket_path, AttachRole::Active)
    }

    /// Connects to a broker at `socket_path` and attaches as the `Standby` warden for
    /// two-phase zero-downtime upgrade.
    pub fn attach_standby(socket_path: impl AsRef<Path>) -> Result<Self> {
        Self::attach(socket_path, AttachRole::Standby)
    }

    fn attach(socket_path: impl AsRef<Path>, attach_role: AttachRole) -> Result<Self> {
        let stream = UnixStream::connect(socket_path.as_ref())?;
        let sock_fd = stream.as_raw_fd();
        let (hdr, payload) = Request::Attach { role: attach_role }.encode(1)?;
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
            stream,
            writer: Mutex::new(()),
            demux: Mutex::new(DemuxState {
                reader: Some(reader),
                completed: HashMap::new(),
                closed_err: None,
            }),
            demux_cv: Condvar::new(),
            next_corr: AtomicU64::new(2),
            arena,
            ring,
            max_ioctl_param_len: attach.max_ioctl_param_len,
            epoch: AtomicU64::new(attach.epoch),
            role: AtomicU8::new(attach.role as u8),
        })
    }

    /// Ends control-call and ring-ioctl waits on this attached client and permanently
    /// closes it. It cannot interrupt connect or attach before a client exists. The poll
    /// waker can remain blocked on its separate pipe until the broker closes the writer,
    /// and sandbox teardown does not join it. An interrupted ioctl has an unknown outcome.
    /// The driver may still use guest memory whose pins are released. The caller must
    /// neither continue running the sandbox nor reuse its memory.
    pub fn abandon(&self) {
        self.arena.retire();
        if let Some(ring) = self.ring.get() {
            ring.close_client();
        }
        // A sender can hold the writer lock indefinitely on a full socket.
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn check_abandoned(&self) -> Result<()> {
        if self.arena.is_retired() {
            Err(BrokerError::Closed)
        } else {
            Ok(())
        }
    }

    /// Returns a reference to the fixed-address shared parameter arena.
    pub fn arena(&self) -> &SharedArena {
        &self.arena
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
        self.submit_ioctl(IoctlJobRequest::plain(fd, request, arena_offset, arena_len))
    }

    /// Like [`Self::ioctl`], but the broker runs the ioctl on a private copy of the block with
    /// `patches` applied (broker descriptors and self-referencing pointers).
    pub fn ioctl_patched(
        &self,
        fd: BrokerFd,
        request: u64,
        arena_offset: u64,
        arena_len: u32,
        patches: [IoctlPatch; MAX_IOCTL_PATCHES],
    ) -> Result<IoctlResult> {
        self.submit_ioctl(patched_request(
            fd,
            request,
            arena_offset,
            arena_len,
            patches,
        ))
    }

    fn submit_ioctl(&self, req: IoctlJobRequest) -> Result<IoctlResult> {
        if let Some(ring) = self.ring.get() {
            self.check_abandoned()?;
            let res = ring.submit_and_wait_while(req, || self.broker_connected());
            self.check_abandoned()?;
            return res;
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
        self.uds_ioctl(patched_request(
            fd,
            request,
            arena_offset,
            arena_len,
            patches,
        ))
    }

    /// Whether this client still accepts replies and the broker holds its end of the socket.
    fn broker_connected(&self) -> bool {
        let gone = libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP;
        !self.arena.is_retired()
            && !sys::poll_once_nonblocking(self.stream.as_raw_fd(), libc::POLLRDHUP)
                .is_ok_and(|revents| revents & gone != 0)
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
    pub fn map_transient_scatter(
        &self,
        runs: &[TransientScatterRun],
        prot: u32,
    ) -> Result<TransientMapInfo> {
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
    /// connection ends. A second call on one connection fails with
    /// [`BrokerError::InvalidArgument`].
    pub fn poll_notifier(&self) -> Result<OwnedFd> {
        let (resp, mut rfds) = self.call_uds(&Request::PollNotifier, &[])?;
        match resp {
            Response::PollNotifier => rfds.pop().ok_or_else(|| {
                BrokerError::Protocol("PollNotifier reply missing SCM_RIGHTS fd".into())
            }),
            other => Err(BrokerError::Protocol(format!(
                "unexpected response to PollNotifier: {other:?}"
            ))),
        }
    }

    /// Demotes any previous active warden. The broker has no active while it waits for
    /// running ioctls. On success it advances the epoch and grants this standby the new
    /// ring. On [`BrokerError::CommitDrainTimeout`] the standby can retry or detach.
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
        self.check_abandoned()?;
        let corr = self.next_corr.fetch_add(1, Ordering::Relaxed);
        let (hdr, payload) = req.encode(corr)?;
        {
            let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            send_frame(self.stream.as_raw_fd(), &hdr, &payload, fds)?;
        }

        let mut st = self.demux.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(res) = st.completed.remove(&corr) {
                self.check_abandoned()?;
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
                match self.check_abandoned().and(frame_res) {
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

fn patched_request(
    fd: BrokerFd,
    request: u64,
    arena_offset: u64,
    arena_len: u32,
    patches: [IoctlPatch; MAX_IOCTL_PATCHES],
) -> IoctlJobRequest {
    IoctlJobRequest {
        flags: IOCTL_FLAG_PATCHED,
        patches,
        ..IoctlJobRequest::plain(fd, request, arena_offset, arena_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::MIN_ARENA_SIZE;
    use crate::protocol::{AttachReply, DEFAULT_MAX_IOCTL_PARAM_LEN, PROTOCOL_VERSION};
    use std::fs;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rvisor-gpuio-client-{label}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn client_rejects_wrong_version_mid_session() {
        let dir = TempDir::new("mid-session-version");
        for (i, bad) in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1]
            .into_iter()
            .enumerate()
        {
            let sock = dir.0.join(format!("scripted-v{bad}.sock"));
            let arena_base = 0x0000_3200_0000_0000 + (i as u64) * 0x1000_0000;
            let listener = UnixListener::bind(&sock).unwrap();

            let server = thread::spawn(move || {
                let (conn, _) = listener.accept().unwrap();
                let mut reader = UdsFrameReader::new(conn.as_raw_fd());

                let (hdr, payload, _) = reader.recv_frame().unwrap();
                assert!(matches!(
                    Request::decode(&hdr, &payload).unwrap(),
                    Request::Attach {
                        role: AttachRole::Active
                    }
                ));
                let arena_fd = sys::create_memfd("client-test-arena", MIN_ARENA_SIZE).unwrap();
                let reply = Response::Attach(AttachReply {
                    epoch: 1,
                    role: WardenRole::Active,
                    arena_base,
                    arena_size: MIN_ARENA_SIZE as u64,
                    max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
                    has_ring: false,
                });
                let (rhdr, rpayload) = reply.encode(hdr.correlation_id, 1).unwrap();
                send_frame(conn.as_raw_fd(), &rhdr, &rpayload, &[arena_fd.as_raw_fd()]).unwrap();

                let (phdr, ppayload, _) = reader.recv_frame().unwrap();
                let nonce = match Request::decode(&phdr, &ppayload).unwrap() {
                    Request::Ping { nonce } => nonce,
                    other => panic!("expected Ping, got {other:?}"),
                };
                let (mut pong_hdr, pong_payload) = Response::Pong { nonce, epoch: 1 }
                    .encode(phdr.correlation_id, 0)
                    .unwrap();
                pong_hdr.version = bad;
                send_frame(conn.as_raw_fd(), &pong_hdr, &pong_payload, &[]).unwrap();
            });

            let client = BrokerClient::connect(&sock).unwrap();
            let (tx, rx) = mpsc::channel();
            let caller = thread::spawn(move || {
                let res = client.ping(42);
                let _ = tx.send(res);
            });
            let res = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("mid-session wrong-version response must not hang client");
            assert_eq!(
                res,
                Err(BrokerError::UnsupportedVersion {
                    found: bad,
                    expected: PROTOCOL_VERSION,
                })
            );
            caller.join().unwrap();
            server.join().unwrap();
        }
    }
}
