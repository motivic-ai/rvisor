//! VFS and socket syscall seam plugging [`NetStack`], [`UnixTable`],
//! [`NetlinkSocket`], and `/proc/net` + `/proc/sys/net` into `rvisor-kernel-fs`
//! (`Vfs`, `FdTable`, `FileOps`, `AttrOps`, `ReadinessListener`).
//!
//! # Lock Discipline (Hazard O:D6.2 & Issue #13)
//! - `ReadinessListener::on_ready` callbacks, `tx_waker` notifications, and
//!   `Vfs` / `FileDescriptionTable` teardown (`remove_inflight` / `finish_release`)
//!   are **never** invoked while holding any `NetSubsystem`, `NetStack`, `UnixTable`,
//!   `NetlinkTable`, or kernel `GlobalLock` (`held_lock_count() == 0`).
//! - `NetSubsystem` holds only a `Weak<Vfs>` back-reference (installed by
//!   [`NetSubsystem::register_with_vfs`]), preventing `Arc` reference cycles while
//!   allowing `FileOps::release` and `FIONBIO` to update `FileDescriptionTable`
//!   cleanly.

mod cmsg;
mod file_ops;
mod netlink_table;
mod proc_attrs;
mod syscalls_io;
mod syscalls_lifecycle;
mod waiters;

pub use cmsg::{RecvMsgOutput, SendMsgControl};
pub use netlink_table::{NetlinkSocketId, NetlinkTable};
pub use proc_attrs::{ProcNetAttrs, register_proc_net_attrs, register_proc_net_into_procfs};

use file_ops::{InetSocketFileOps, NetlinkSocketFileOps, UnixGcCandidateHook, UnixSocketFileOps};
use netlink_table::encode_netlink_aux;
use waiters::WaiterRegistry;

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_core::kind::{FileDescription, FsContext, WaitQueue};
use rvisor_kernel_fs::{
    AttrOps, AttrReadMode, AttrTree, EpollRegistry, FdTable, FileDescDropAction, FileKind,
    FileOpContext, FileOps, GcCandidateHook, GuestMemoryIo, IoctlFileContext, MountFlags,
    O_NONBLOCK, OpenFlags, PinnedFile, PollEvents, ReadOnlyAttr, ReadWriteAttr, ReadinessListener,
    S_IFMT, S_IFSOCK, Stat, Vfs,
};
use rvisor_kernel_table::{DeferredList, Handle, RegisteredThread, held_lock_count};
use rvisor_kernel_task::TaskTables;

use crate::abi::{
    AF_INET, AF_INET6, AF_NETLINK, AF_UNIX, DeferredActions, EndpointId, Errno, FdHandle,
    IPPROTO_TCP, IPPROTO_UDP, MsgFlags, PeerCredentials, Readiness, SCM_MAX_FD, SOCK_DGRAM,
    SOCK_RAW, SOCK_STREAM, ShutdownHow, WaitToken,
};
use crate::addr::JobId;
use crate::icmp::{IPPROTO_ICMP, IPPROTO_ICMPV6, IcmpSocketId};
use crate::netlink::{NetlinkAddr, NetlinkPortTable, NetlinkRecvResult, NetlinkSocket};
use crate::sockabi::{
    FIONBIO, FIONREAD, IFNAMSIZ, IFREQ_LEN, LinuxCmsg, LinuxSockAddr, SIOCGIFADDR, SIOCGIFFLAGS,
    SIOCGIFHWADDR, SIOCGIFINDEX, SIOCGIFMTU, SIOCGIFNETMASK, TIOCOUTQ, decode_accept4_flags,
    decode_sock_type, encode_sockaddr,
};
use crate::sockopt;
use crate::stack::NetStack;
use crate::tcp::{ConnHandle, SocketAddr, TcpSocketId, TcpState};
use crate::udp::{UdpSendOverrides, UdpSocketId};
use crate::unix::types::{RecvControlLimit, SendControl, UnixAddr, UnixSockType};
use crate::unix::{GcStats, UnixGcCounters, UnixTable};
use crate::wire::icmp::ICMP_HDR_LEN;
use crate::wire::ip::IpAddrBytes;
use crate::wire::nic::{NicFrameMeta, TxFrameSink};

// Compile-time verification that `Readiness` and `PollEvents` share identical Linux bit values.
const _: () = {
    assert!(Readiness::IN.bits() == PollEvents::IN.bits());
    assert!(Readiness::PRI.bits() == PollEvents::PRI.bits());
    assert!(Readiness::OUT.bits() == PollEvents::OUT.bits());
    assert!(Readiness::ERR.bits() == PollEvents::ERR.bits());
    assert!(Readiness::HUP.bits() == PollEvents::HUP.bits());
    assert!(Readiness::NVAL.bits() == PollEvents::NVAL.bits());
    assert!(Readiness::RDHUP.bits() == PollEvents::RDHUP.bits());
};

/// Convert `rvisor-kernel-net` [`Readiness`] bits into `rvisor-kernel-fs` [`PollEvents`].
#[inline]
pub const fn readiness_to_poll_events(r: Readiness) -> PollEvents {
    PollEvents(r.bits())
}

/// Convert `rvisor-kernel-fs` [`PollEvents`] into `rvisor-kernel-net` [`Readiness`].
#[inline]
pub const fn poll_events_to_readiness(ev: PollEvents) -> Readiness {
    Readiness(ev.bits())
}

// ============================================================================
// Socket Handle Encoding into `FileDescMeta::{backend_id, backend_aux}`
// ============================================================================

const INET_TRANSPORT_TCP_CONTROL: u8 = 1;
const INET_TRANSPORT_TCP_CONN: u8 = 2;
const INET_TRANSPORT_UDP: u8 = 3;
const INET_TRANSPORT_ICMP: u8 = 4;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum InetSocketKey {
    TcpControl { id: u32, domain: u8 },
    TcpConn { handle: ConnHandle, domain: u8 },
    Udp { id: UdpSocketId, domain: u8 },
    Icmp { id: IcmpSocketId, domain: u8 },
}

impl InetSocketKey {
    #[inline]
    const fn encode(self) -> (u64, u64) {
        match self {
            Self::TcpControl { id, domain } => {
                let aux = (INET_TRANSPORT_TCP_CONTROL as u64)
                    | ((domain as u64) << 8)
                    | ((IPPROTO_TCP as u16 as u64) << 32);
                (id as u64, aux)
            }
            Self::TcpConn { handle, domain } => {
                let backend_id = ((handle.generation as u64) << 32) | (handle.index as u64);
                let aux = (INET_TRANSPORT_TCP_CONN as u64)
                    | ((domain as u64) << 8)
                    | ((handle.shard as u64) << 16)
                    | ((IPPROTO_TCP as u16 as u64) << 32);
                (backend_id, aux)
            }
            Self::Udp { id, domain } => {
                let backend_id = ((id.generation as u64) << 32) | (id.index as u64);
                let aux = (INET_TRANSPORT_UDP as u64)
                    | ((domain as u64) << 8)
                    | ((IPPROTO_UDP as u16 as u64) << 32);
                (backend_id, aux)
            }
            Self::Icmp { id, domain } => {
                let proto = if domain == AF_INET as u8 {
                    IPPROTO_ICMP as u16
                } else {
                    IPPROTO_ICMPV6 as u16
                };
                let backend_id = ((id.generation as u64) << 32) | (id.index as u64);
                let aux =
                    (INET_TRANSPORT_ICMP as u64) | ((domain as u64) << 8) | ((proto as u64) << 32);
                (backend_id, aux)
            }
        }
    }

    #[inline]
    const fn decode(backend_id: u64, backend_aux: u64) -> Result<Self, Errno> {
        let transport = (backend_aux & 0xff) as u8;
        let domain = ((backend_aux >> 8) & 0xff) as u8;
        match transport {
            INET_TRANSPORT_TCP_CONTROL => Ok(Self::TcpControl {
                id: backend_id as u32,
                domain,
            }),
            INET_TRANSPORT_TCP_CONN => {
                let shard = ((backend_aux >> 16) & 0xffff) as u16;
                let index = backend_id as u32;
                let generation = (backend_id >> 32) as u32;
                Ok(Self::TcpConn {
                    handle: ConnHandle::new(shard, index, generation),
                    domain,
                })
            }
            INET_TRANSPORT_UDP => Ok(Self::Udp {
                id: UdpSocketId::new(backend_id as u32, (backend_id >> 32) as u32),
                domain,
            }),
            INET_TRANSPORT_ICMP => Ok(Self::Icmp {
                id: IcmpSocketId::new(backend_id as u32, (backend_id >> 32) as u32),
                domain,
            }),
            _ => Err(Errno::EBADF),
        }
    }

    #[inline]
    const fn wait_token(self) -> WaitToken {
        match self {
            Self::TcpControl { id, .. } => TcpSocketId::Control(id).wait_token(),
            Self::TcpConn { handle, .. } => handle.wait_token(),
            Self::Udp { id, .. } => id.wait_token(),
            Self::Icmp { id, .. } => id.wait_token(),
        }
    }
}

#[inline]
const fn encode_unix_endpoint(ep: EndpointId) -> u64 {
    ((ep.generation as u64) << 32) | (ep.index as u64)
}

#[inline]
const fn decode_unix_endpoint(backend_id: u64) -> EndpointId {
    EndpointId::new(backend_id as u32, (backend_id >> 32) as u32)
}

thread_local! {
    static DRAINING_DEFERRED_FDS: Cell<bool> = const { Cell::new(false) };
    static PENDING_DEFERRED_FDS: RefCell<VecDeque<Handle<FileDescription>>> = const { RefCell::new(VecDeque::new()) };
}

struct DrainGuard;
impl Drop for DrainGuard {
    fn drop(&mut self) {
        DRAINING_DEFERRED_FDS.with(|c| c.set(false));
        // A normal exit leaves the list empty. After an unwind it may not be: drop what is
        // left, so a later drain on this thread never releases handles from this one.
        PENDING_DEFERRED_FDS.with(|q| q.borrow_mut().clear());
    }
}

// ============================================================================
// Unified `NetSubsystem`
// ============================================================================

/// Per-sandbox networking subsystem connecting [`NetStack`], [`UnixTable`],
/// [`NetlinkTable`], readiness notifications, and `/proc/net` attributes to [`Vfs`].
///
/// Designed to be held as `Arc<NetSubsystem>` by `SyscallCtx` and `rvisor-warden`.
pub struct NetSubsystem {
    stack: Arc<NetStack>,
    unix: Arc<UnixTable>,
    netlink: Mutex<NetlinkTable>,
    waiters: RwLock<WaiterRegistry>,
    /// Lazily-allocated `TaskTables` [`WaitQueue`] handles per socket [`WaitToken`]
    /// for `poll` / `select` / `epoll` integration (`FileOps::wait_queues`).
    wait_queues: RwLock<HashMap<WaitToken, Handle<WaitQueue>>>,
    /// Maps a promoted sharded TCP `ConnHandle::wait_token()` back to the original
    /// `TcpSocketId::Control(id).wait_token()` so listeners and wait queues registered
    /// before or after `connect()` receive all RX/TX/close/`on_clone` wakes uniformly.
    promoted_tokens: RwLock<HashMap<WaitToken, WaitToken>>,
    /// Control socket IDs with a non-blocking `connect(2)` still in Linux `SS_CONNECTING` state
    /// (returned `EINPROGRESS` and not yet completed by a second `connect(2)` call).
    connect_in_progress: RwLock<HashSet<u32>>,
    tx_waker: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    timer_waker: RwLock<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Deadline (in `now_us` microseconds) a parked timer thread is sleeping until, or `u64::MAX`
    /// when parked indefinitely, or `0` when not parked. Socket operations wake `timer_waker` only
    /// when a deadline strictly earlier than this value has been armed.
    timers_parked_until: AtomicU64,
    clock: RwLock<Option<Arc<dyn Fn() -> u64 + Send + Sync>>>,
    vfs: RwLock<Option<Weak<Vfs>>>,
    /// Optional explicit [`TaskTables`] handle (when attached independently of [`Vfs`]).
    tasks: RwLock<Option<Weak<TaskTables>>>,
    /// Per-UDP-socket `(shut_rd, shut_wr)` flags tracked across `shutdown(2)` and `close(2)`.
    udp_shutdown: RwLock<HashMap<UdpSocketId, (bool, bool)>>,
    next_waiter_id: AtomicU64,
}

/// RAII guard ensuring a pinned `FileDescription` is always unpinned on every return path.
struct UnpinFileGuard<'a> {
    vfs: &'a Vfs,
    thread: &'a RegisteredThread,
    pinned: Option<PinnedFile>,
}

impl Drop for UnpinFileGuard<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.pinned.take() {
            self.vfs.unpin_file(self.thread, p);
        }
    }
}

enum ResolvedSocket {
    Inet(InetSocketKey),
    Unix(EndpointId),
    Netlink(NetlinkSocketId),
}

impl NetSubsystem {
    /// Construct a new [`NetSubsystem`] wrapping `stack` with fresh [`UnixTable`] and [`NetlinkTable`].
    pub fn new(stack: Arc<NetStack>) -> Arc<Self> {
        Self::with_unix_table(stack, Arc::new(UnixTable::new()))
    }

    /// Construct a new [`NetSubsystem`] with default [`NetStack`] for `job_id`.
    pub fn new_default(job_id: JobId) -> Arc<Self> {
        Self::new(Arc::new(NetStack::new_default(job_id)))
    }

    /// Construct a new [`NetSubsystem`] with an explicit [`UnixTable`] (e.g., with a custom `UnixPathHook`).
    pub fn with_unix_table(stack: Arc<NetStack>, unix: Arc<UnixTable>) -> Arc<Self> {
        Arc::new(Self {
            stack,
            unix,
            netlink: Mutex::new(NetlinkTable::new()),
            waiters: RwLock::new(WaiterRegistry::default()),
            wait_queues: RwLock::new(HashMap::new()),
            promoted_tokens: RwLock::new(HashMap::new()),
            connect_in_progress: RwLock::new(HashSet::new()),
            tx_waker: RwLock::new(None),
            timer_waker: RwLock::new(None),
            timers_parked_until: AtomicU64::new(0),
            clock: RwLock::new(None),
            vfs: RwLock::new(None),
            tasks: RwLock::new(None),
            udp_shutdown: RwLock::new(HashMap::new()),
            next_waiter_id: AtomicU64::new(1),
        })
    }

    #[inline]
    pub fn stack(&self) -> &Arc<NetStack> {
        &self.stack
    }

    #[inline]
    pub fn unix(&self) -> &Arc<UnixTable> {
        &self.unix
    }

    #[inline]
    fn udp_shutdown_flags(&self, id: UdpSocketId) -> (bool, bool) {
        self.udp_shutdown
            .read()
            .unwrap()
            .get(&id)
            .copied()
            .unwrap_or((false, false))
    }

    #[inline]
    fn udp_is_rd_shutdown(&self, id: UdpSocketId) -> bool {
        self.udp_shutdown_flags(id).0
    }

    #[inline]
    fn udp_is_wr_shutdown(&self, id: UdpSocketId) -> bool {
        self.udp_shutdown_flags(id).1
    }

    /// Install or clear a callback invoked (with zero locks held) whenever outbound
    /// external frames are queued onto [`NetStack`]'s TX queue.
    pub fn set_tx_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.tx_waker.write().unwrap() = waker;
    }

    /// Replace the TX waker callback, returning the previously installed waker if any.
    pub fn swap_tx_waker(
        &self,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<Arc<dyn Fn() + Send + Sync>> {
        core::mem::replace(&mut *self.tx_waker.write().unwrap(), waker)
    }

    /// Install or clear the callback that wakes a parked timer thread (see [`Self::park_timers`]).
    pub fn set_timer_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.timer_waker.write().unwrap() = waker;
    }

    /// Replace the timer waker callback, returning the previously installed waker if any.
    pub fn swap_timer_waker(
        &self,
        waker: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<Arc<dyn Fn() + Send + Sync>> {
        core::mem::replace(&mut *self.timer_waker.write().unwrap(), waker)
    }

    /// Earliest armed TCP timer, in [`Self::now_us`] time, or `None` when none is armed.
    pub fn next_timer_deadline_us(&self) -> Option<u64> {
        self.stack.next_timer_deadline_us()
    }

    /// For a timer thread about to sleep until the earliest armed deadline: publishes that
    /// deadline so socket operations wake `timer_waker` only when they arm a strictly earlier
    /// deadline. Returns the deadline to sleep until (`None` means no timer is armed).
    pub fn park_timers(&self) -> Option<u64> {
        for _ in 0..4 {
            self.stack.reset_timer_armed();
            let d = self.stack.next_timer_deadline_us();
            let target = d.unwrap_or(u64::MAX);
            self.timers_parked_until.store(target, Ordering::SeqCst);
            if self.stack.earliest_timer_armed() >= target {
                return d;
            }
            self.timers_parked_until.store(0, Ordering::SeqCst);
        }
        // Contended: earlier timers kept being armed during the scan; poll immediately.
        Some(0)
    }

    /// Clear [`Self::park_timers`] without waking anyone.
    pub fn unpark_timers(&self) {
        self.timers_parked_until.store(0, Ordering::SeqCst);
    }

    /// Install or clear an optional deterministic microsecond clock override (for tests).
    ///
    /// When unset, [`Self::now_us`] reads `rvisor_kernel_core::try_host()?.monotonic_nanos() / 1_000`
    /// (Rule H1 compliant), falling back to `0` if no `Host` is installed.
    pub fn set_clock(&self, clock: Option<Arc<dyn Fn() -> u64 + Send + Sync>>) {
        *self.clock.write().unwrap() = clock;
    }

    /// Monotonic timestamp in microseconds via injectable clock override or Rule H1 [`rvisor_kernel_core::Host`].
    #[inline]
    pub fn now_us(&self) -> u64 {
        if let Some(clock) = self.clock.read().unwrap().as_ref() {
            return clock();
        }
        if let Some(h) = rvisor_kernel_core::try_host() {
            return h.monotonic_nanos() / 1_000;
        }
        0
    }

    /// Attach an explicit [`TaskTables`] handle (non-owning `Weak`) for `WaitQueue`
    /// allocation when not already bound via [`Self::register_with_vfs`].
    pub fn attach_tasks(&self, tasks: &Arc<TaskTables>) {
        *self.tasks.write().unwrap() = Some(Arc::downgrade(tasks));
    }

    /// Register `FileOps` implementations for `INET_SOCKET`, `UNIX_SOCKET`, and `NETLINK_SOCKET`
    /// in `vfs`, storing non-owning `Weak<Vfs>` and `Weak<TaskTables>` back-references for
    /// `FileOps::release`, `FileOps::wait_queues`, `EpollRegistry` wakeups, and `FIONBIO`.
    pub fn register_with_vfs(self: &Arc<Self>, vfs: &Arc<Vfs>) {
        *self.vfs.write().unwrap() = Some(Arc::downgrade(vfs));
        *self.tasks.write().unwrap() = Some(Arc::downgrade(vfs.tasks()));
        vfs.register_file_ops(
            FileKind::INET_SOCKET,
            Arc::new(InetSocketFileOps {
                net: Arc::clone(self),
            }),
        );
        vfs.register_file_ops(
            FileKind::UNIX_SOCKET,
            Arc::new(UnixSocketFileOps {
                net: Arc::clone(self),
            }),
        );
        vfs.register_file_ops(
            FileKind::NETLINK_SOCKET,
            Arc::new(NetlinkSocketFileOps {
                net: Arc::clone(self),
            }),
        );
        vfs.file_table()
            .register_gc_candidate_hook(Arc::new(UnixGcCandidateHook {
                net: Arc::clone(self),
            }));
    }

    /// Mount `/proc/net` and `/proc/sys/net` synthetic [`AttrTree`] filesystems into `vfs`
    /// (creating `/proc`, `/proc/net`, `/proc/sys`, `/proc/sys/net` directories if absent).
    pub fn mount_proc_net(
        self: &Arc<Self>,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fs_ctx: Handle<FsContext>,
    ) -> Result<(AttrTree, AttrTree), Errno> {
        ensure_dir(vfs, thread, fs_ctx, b"/proc")?;
        ensure_dir(vfs, thread, fs_ctx, b"/proc/net")?;
        ensure_dir(vfs, thread, fs_ctx, b"/proc/sys")?;
        ensure_dir(vfs, thread, fs_ctx, b"/proc/sys/net")?;

        let proc_net = AttrTree::new(
            Arc::clone(vfs.quiescence()),
            thread,
            "proc_net",
            Arc::clone(vfs.attr_store()),
        )?;
        let proc_sys_net = AttrTree::new(
            Arc::clone(vfs.quiescence()),
            thread,
            "proc_sys_net",
            Arc::clone(vfs.attr_store()),
        )?;

        register_proc_net_attrs(self, thread, &proc_net, &proc_sys_net)?;

        vfs.mount_at(
            thread,
            fs_ctx,
            b"/proc/net",
            proc_net.filesystem(),
            MountFlags::EMPTY,
        )?;
        vfs.mount_at(
            thread,
            fs_ctx,
            b"/proc/sys/net",
            proc_sys_net.filesystem(),
            MountFlags::EMPTY,
        )?;

        Ok((proc_net, proc_sys_net))
    }

    /// Number of currently live `AF_NETLINK` sockets.
    pub fn live_netlink_count(&self) -> usize {
        self.netlink.lock().unwrap().live_count()
    }

    /// Cumulative Unix domain socket `SCM_RIGHTS` cycle-collector counters.
    pub fn unix_gc_counters(&self) -> UnixGcCounters {
        self.unix.gc_counters()
    }

    /// Run one Unix domain socket `SCM_RIGHTS` cycle-collection pass and return its
    /// [`GcStats`].
    ///
    /// Only tests and the `unix_gc` benchmark call this method directly. Guest activity
    /// reaches the same pass through `maybe_collect_for_candidate` when the last external pin
    /// drops with rights still in flight or when a rights drain leaves a candidate.
    ///
    /// The warden does not call this pass during stop-the-world snapshot capture. File
    /// operations run by the pass can send signals. For example, releasing the last reference
    /// to a controlling terminal's master sends `SIGHUP` followed by `SIGCONT` to its
    /// foreground process group, if set. A caller under a stop must account for the
    /// possibility that `SIGCONT` ends a job-control stop before capture, as well as for the
    /// locks below.
    ///
    /// # Caller Guarantees
    /// - `thread` must be registered with the same [`rvisor_kernel_table::QuiescenceDomain`]
    ///   as the [`Vfs`] passed to [`Self::register_with_vfs`] (asserted at runtime).
    /// - The caller must hold no `rvisor-kernel-table` levelled lock. With a live registered
    ///   `Vfs`, the pass asserts `held_lock_count() == 0`. The caller must also leave free
    ///   every lock the pass or any of its callees may acquire, including during readiness
    ///   callbacks, wait-queue and `epoll` wakes, file-release hooks, file operations of any
    ///   kind, filesystem teardown, and any further collection they trigger. A caller may
    ///   hold another lock only if the call can complete without waiting, directly or through
    ///   other threads, for the caller to release it.
    /// - May be called with guest tasks stopped or running:
    ///   - Under a stop-the-world pause, one scan moves the rights-bearing messages of every
    ///     unreachable group to the hitlist, including groups reachable only from another
    ///     unreachable group. The outermost release drain completes the queued releases and
    ///     their peer wakes.
    ///   - With guest tasks running, it never takes anything from a reachable socket. An
    ///     `epoll` readiness check holds a poll pin. The scan still empties an unreachable
    ///     group's rights-bearing messages, and a dead member with outstanding poll pins is
    ///     released when the last poll pin drops.
    /// - If the calling thread is already draining releases, this pass delivers its
    ///   scan-generated peer wakes and leaves its queued releases and the wakes they trigger
    ///   to that thread's outermost drain.
    /// - Returns [`GcStats::default()`] without running if [`Self::register_with_vfs`]
    ///   has not been called or the `Vfs` has already been dropped.
    pub fn collect_unix_garbage(&self, thread: &RegisteredThread) -> GcStats {
        let Some(vfs) = self.vfs.read().unwrap().as_ref().and_then(Weak::upgrade) else {
            return GcStats::default();
        };
        self.collect_unix_garbage_with_vfs(&vfs, thread)
    }

    fn collect_unix_garbage_with_vfs(&self, vfs: &Vfs, thread: &RegisteredThread) -> GcStats {
        assert!(
            Arc::ptr_eq(thread.domain(), vfs.quiescence()),
            "NetSubsystem::collect_unix_garbage thread must belong to the Vfs's QuiescenceDomain"
        );
        assert_eq!(
            held_lock_count(),
            0,
            "NetSubsystem::collect_unix_garbage must be called with zero table-levelled locks held (holding {})",
            held_lock_count()
        );
        let mut deferred = DeferredActions::new();
        let stats = self.unix.collect_garbage_vfs(
            |idx, generation| {
                let fh = Handle::<FileDescription>::from_raw_parts(idx, generation);
                let pin = thread.pin();
                vfs.file_table()
                    .pin_counts(&pin, fh)
                    .map(|p| (p.external_pins, p.inflight_count, p.dead))
            },
            &mut deferred,
        );

        // Deliver peer wakeups and drop the hitlist's in-flight references after dropping the
        // scan's locks, subject to the caller's lock preconditions.
        // Unreachable sockets reach zero references by ordinary counting and run `finish_release`.
        self.execute_deferred(deferred, Some(vfs), Some(thread));

        stats
    }

    /// Cheap trigger filter for candidate description `file` of endpoint `E`.
    ///
    /// No trigger is lost by skipping when `E`'s rescue stamp equals `(latest_id, current_gen)`:
    /// - `E` was reachable at `(latest_id, current_gen)` and had `ext == 0` during that scan.
    /// - Any edge added (`sendmsg`), popped (non-peek `recvmsg`), or dropped
    ///   (`release_inflight_file_descs`) bumps `current_gen`, invalidating prior stamps.
    /// - Otherwise `E` can become unreachable only when an external pin drops on some
    ///   description `X` that had `ext > 0` during `latest_id`; `X` was not stamped in that
    ///   pass, so `X`'s hook runs a new collection (bumping `latest_id`).
    /// - An `epoll` readiness check holds a poll pin, which a collection does not read and
    ///   whose release runs no trigger: it changes nothing here.
    fn maybe_collect_for_candidate(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        file: Handle<FileDescription>,
    ) -> bool {
        let ep = {
            let pin = thread.pin();
            let Some(pins) = vfs.file_table().pin_counts(&pin, file) else {
                return false;
            };
            if !pins.is_gc_candidate() {
                return false;
            }
            let Some(meta) = vfs.file_table().meta_lockfree(&pin, file) else {
                return false;
            };
            if FileKind::from_raw(meta.kind) != FileKind::UNIX_SOCKET {
                return false;
            }
            let Some(flags) = vfs.file_table().status_flags(&pin, file) else {
                return false;
            };
            if flags.contains(OpenFlags::PATH) {
                return false;
            }
            decode_unix_endpoint(meta.backend_id)
        };

        if !self.unix.should_collect_candidate(ep) {
            return false;
        }

        let _ = self.collect_unix_garbage_with_vfs(vfs, thread);
        true
    }

    /// Release in-flight `FileDescription` handles iteratively with O(1) stack depth and
    /// zero table-levelled locks held.
    ///
    /// Keeps `DrainGuard` active across post-drain candidate triggers so any hitlist
    /// produced by a triggered collection appends to the same thread-local queue instead
    /// of recursing. Every queued `FileDescription` is always drained. At most
    /// `MAX_GC_PASSES_PER_DRAIN` follow-up collections are started by one drain; candidates
    /// left over at that bound are not collected here (counted in
    /// `UnixGcCounters::drain_pass_limit_hits`) and wait for the next trigger or an explicit
    /// [`Self::collect_unix_garbage`].
    fn release_inflight_file_descs(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        handles: impl IntoIterator<Item = Handle<FileDescription>>,
    ) {
        let mut pushed_any = false;
        PENDING_DEFERRED_FDS.with(|q| {
            let mut q = q.borrow_mut();
            let before = q.len();
            q.extend(handles);
            pushed_any = q.len() > before;
        });
        if pushed_any {
            self.unix.bump_gc_graph_gen();
        }
        let already_draining = DRAINING_DEFERRED_FDS.with(|c| {
            if c.get() {
                true
            } else {
                c.set(true);
                false
            }
        });
        if already_draining {
            return;
        }
        const MAX_GC_PASSES_PER_DRAIN: usize = 64;
        let _guard = DrainGuard;
        let mut remaining_candidates: VecDeque<Handle<FileDescription>> = VecDeque::new();
        let mut gc_passes = 0usize;
        loop {
            let mut drained_any = false;
            while let Some(file_h) = PENDING_DEFERRED_FDS.with(|q| q.borrow_mut().pop_front()) {
                drained_any = true;
                let action = {
                    let pin = thread.pin();
                    vfs.file_table().remove_inflight(&pin, file_h)
                };
                if action == FileDescDropAction::ReleaseNow {
                    vfs.file_table().finish_release(
                        thread,
                        vfs.mounts(),
                        vfs.ops_registry(),
                        file_h,
                    );
                } else {
                    // Dropping an in-flight edge (e.g. closing an open carrier socket or
                    // MSG_CTRUNC) can remove the last external path into an already-closed cycle
                    // without firing `unpin_external`. Record any description that remained
                    // `is_gc_candidate()` so the cheap trigger checks it once the drain finishes.
                    let is_cand = {
                        let pin = thread.pin();
                        vfs.file_table()
                            .pin_counts(&pin, file_h)
                            .is_some_and(|p| p.is_gc_candidate())
                    };
                    if is_cand {
                        remaining_candidates.push_back(file_h);
                    }
                }
            }
            if drained_any {
                // Bump again after `remove_inflight` completes so a collection that ran
                // concurrently before the decrement cannot stamp with the final generation.
                self.unix.bump_gc_graph_gen();
            }
            let mut ran_gc = false;
            if gc_passes < MAX_GC_PASSES_PER_DRAIN {
                while let Some(file_h) = remaining_candidates.pop_front() {
                    if self.maybe_collect_for_candidate(vfs, thread, file_h) {
                        gc_passes += 1;
                        ran_gc = true;
                        break;
                    }
                }
            } else if !remaining_candidates.is_empty() {
                remaining_candidates.clear();
                self.unix.note_gc_drain_limit_hit();
            }
            let has_more_pending = PENDING_DEFERRED_FDS.with(|q| !q.borrow().is_empty());
            if !has_more_pending && !ran_gc {
                break;
            }
        }
    }

    // ------------------------------------------------------------------------
    // Data-Plane & Sandbox Lifecycle Hooks
    // ------------------------------------------------------------------------

    /// Ingest a batch of virtual NIC RX frames, delivering deferred readiness wakes outside locks.
    pub fn process_nic_rx(&self, frames: &[(NicFrameMeta, &[u8])]) -> usize {
        let (n, actions) = self.stack.process_rx_batch(frames, self.now_us());
        self.execute_deferred(actions, None, None);
        self.maybe_wake_tx();
        n
    }

    /// Drain queued outbound external NIC TX frames into `sink`, delivering any deferred wakes.
    pub fn drain_nic_tx(&self, sink: &mut impl TxFrameSink) -> usize {
        let (n, actions) = self.stack.drain_tx_batch(sink, self.now_us());
        self.execute_deferred(actions, None, None);
        n
    }

    /// Move queued outbound external NIC TX frames into `out` without copying payloads (`O(1)`
    /// swap when `out` is empty), delivering any deferred wakes.
    pub fn drain_nic_tx_frames(
        &self,
        out: &mut std::collections::VecDeque<crate::wire::nic::CapturedFrame>,
    ) -> usize {
        let (n, actions) = self.stack.drain_tx_frames(out, self.now_us());
        self.execute_deferred(actions, None, None);
        n
    }

    /// Advance network stack timers (TCP RTO/delack/keepalive/TIME_WAIT and IPv4 reassembly).
    pub fn poll_timers(&self) {
        let actions = self.stack.poll_timers(self.now_us());
        self.execute_deferred(actions, None, None);
        self.maybe_wake_tx();
    }

    /// Handle sandbox clone (Hazards A:F9.3 & B:F5.4): renumber `eth0`, bump both network
    /// and `TaskTables`/`WaitTable` `sandbox_epoch` (triggering `EpollRegistry` rescan),
    /// eagerly reset inherited active TCP connections, and deliver `EPOLLERR | EPOLLHUP`
    /// wakes to all registered `ReadinessListener`s and `WaitQueue`s outside locks.
    pub fn on_clone(&self, new_job_id: JobId) -> usize {
        let (reset_count, actions) = self.stack.on_clone(new_job_id);
        if let Some(tasks) = self.resolve_tasks() {
            tasks.bump_sandbox_epoch();
        }
        self.execute_deferred(actions, None, None);
        reset_count
    }

    // ------------------------------------------------------------------------
    // Socket Syscall-Facing API
    // ------------------------------------------------------------------------

    fn resolve_fd<'a>(
        vfs: &'a Vfs,
        thread: &'a RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<(UnpinFileGuard<'a>, ResolvedSocket, OpenFlags), Errno> {
        let pinned = fd_table.get_and_pin(thread, vfs.file_table(), fd)?;
        let handle = pinned.handle();
        let guard = UnpinFileGuard {
            vfs,
            thread,
            pinned: Some(pinned),
        };
        let (meta, flags) = {
            let pin = thread.pin();
            let m = vfs
                .file_table()
                .meta_lockfree(&pin, handle)
                .ok_or(Errno::EBADF)?;
            let f = vfs
                .file_table()
                .status_flags(&pin, handle)
                .ok_or(Errno::EBADF)?;
            (m, f)
        };
        let resolved = match FileKind::from_raw(meta.kind) {
            FileKind::INET_SOCKET => {
                ResolvedSocket::Inet(InetSocketKey::decode(meta.backend_id, meta.backend_aux)?)
            }
            FileKind::UNIX_SOCKET => ResolvedSocket::Unix(decode_unix_endpoint(meta.backend_id)),
            FileKind::NETLINK_SOCKET => ResolvedSocket::Netlink(NetlinkSocketId(meta.backend_id)),
            _ => return Err(Errno::ENOTSOCK),
        };
        Ok((guard, resolved, flags))
    }

    fn alloc_unix_fd(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        ep: EndpointId,
        sock_type: UnixSockType,
        (open_flags, cloexec): (OpenFlags, bool),
    ) -> Result<u32, Errno> {
        let file = match vfs.create_anon_file(
            thread,
            FileKind::UNIX_SOCKET,
            open_flags,
            encode_unix_endpoint(ep),
            sock_type.to_raw() as u64,
        ) {
            Ok(f) => f,
            Err(e) => {
                let mut deferred = DeferredActions::new();
                let _ = self.unix.close(ep, &mut deferred);
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                return Err(e);
            }
        };
        let fh = file.handle();
        self.unix.set_file_desc(ep, (fh.index, fh.generation));
        match fd_table.alloc_fd(fh, cloexec) {
            Ok(fd) => Ok(fd),
            Err(e) => {
                // `unpin_file` invokes `UnixSocketFileOps::release`, which closes `ep` in
                // `UnixTable`.
                vfs.unpin_file(thread, file);
                Err(e)
            }
        }
    }
}

// ============================================================================
// Small Conversion Helpers
// ============================================================================

#[inline]
const fn make_socket_open_flags(nonblock: bool, cloexec: bool) -> OpenFlags {
    let mut bits = OpenFlags::RDWR.bits();
    if nonblock {
        bits |= OpenFlags::NONBLOCK.bits();
    }
    if cloexec {
        bits |= OpenFlags::CLOEXEC.bits();
    }
    OpenFlags::from_bits(bits)
}

fn ensure_dir(
    vfs: &Vfs,
    thread: &RegisteredThread,
    fs_ctx: Handle<FsContext>,
    path: &[u8],
) -> Result<(), Errno> {
    if vfs.stat(thread, fs_ctx, path).is_ok() {
        return Ok(());
    }
    match vfs.mkdir(thread, fs_ctx, path, 0o555) {
        Ok(()) | Err(Errno::EEXIST) => Ok(()),
        Err(e) => Err(e),
    }
}

fn linux_to_inet_addr(domain: u8, addr: &LinuxSockAddr) -> Result<SocketAddr, Errno> {
    match (domain as u16, addr) {
        (AF_INET, LinuxSockAddr::Inet(v4, port)) => {
            Ok(SocketAddr::new(IpAddrBytes::from_v4(*v4), *port))
        }
        (AF_INET6, LinuxSockAddr::Inet6(v6, port, _, _)) => {
            Ok(SocketAddr::new(IpAddrBytes::from_v6(*v6), *port))
        }
        _ => Err(Errno::EAFNOSUPPORT),
    }
}

fn inet_addr_to_linux(domain: u8, sa: SocketAddr) -> LinuxSockAddr {
    if domain == AF_INET6 as u8 {
        let ip = if sa.ip.version == 4 {
            IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(sa.ip.v4_octets()))
        } else {
            sa.ip
        };
        LinuxSockAddr::Inet6(Ipv6Addr::from(ip.bytes), sa.port, 0, 0)
    } else {
        LinuxSockAddr::Inet(Ipv4Addr::from(sa.ip.v4_octets()), sa.port)
    }
}

fn serialize_icmp_reply(
    msg: &crate::icmp::IcmpRxMessage,
    buf: &mut [u8],
    flags: MsgFlags,
) -> (usize, MsgFlags) {
    let total_len = ICMP_HDR_LEN + msg.payload.len();
    let mut full = Vec::with_capacity(total_len);
    full.push(msg.icmp_type);
    full.push(msg.code);
    full.extend_from_slice(&0u16.to_be_bytes());
    full.extend_from_slice(&msg.echo_id.to_be_bytes());
    full.extend_from_slice(&msg.echo_seq.to_be_bytes());
    full.extend_from_slice(&msg.payload);

    let copy_len = buf.len().min(total_len);
    buf[..copy_len].copy_from_slice(&full[..copy_len]);
    let mut out_flags = MsgFlags::EMPTY;
    let ret = if total_len > buf.len() {
        out_flags |= MsgFlags::TRUNC;
        if flags.contains(MsgFlags::TRUNC) {
            total_len
        } else {
            copy_len
        }
    } else {
        copy_len
    };
    (ret, out_flags)
}
