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
    SOCK_RAW, SOCK_STREAM, ShutdownHow, WaitToken, net_errno,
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

/// Unique identifier for an `AF_NETLINK` socket managed by [`NetlinkTable`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct NetlinkSocketId(pub u64);

impl NetlinkSocketId {
    /// Derive a globally unique [`WaitToken`] (domain tag `0x4E` = `'N'` in high byte).
    #[inline]
    pub const fn wait_token(self) -> WaitToken {
        WaitToken((0x4Eu64 << 56) | (self.0 & 0x00ff_ffff_ffff_ffff))
    }
}

#[inline]
const fn encode_netlink_aux(sock_type: i32, protocol: i32) -> u64 {
    (((sock_type as u32) as u64) << 32) | ((protocol as u32) as u64)
}

// ============================================================================
// Netlink Socket Table
// ============================================================================

/// Per-sandbox table of active `AF_NETLINK` sockets and their port-ID allocator.
#[derive(Default)]
pub struct NetlinkTable {
    ports: NetlinkPortTable,
    sockets: HashMap<u64, NetlinkSocket>,
    next_id: u64,
}

impl NetlinkTable {
    pub fn new() -> Self {
        Self {
            ports: NetlinkPortTable::new(),
            sockets: HashMap::new(),
            next_id: 1,
        }
    }

    pub fn create(&mut self, sock_type: i32, protocol: i32) -> Result<NetlinkSocketId, Errno> {
        self.create_with_pid(sock_type, protocol, 0)
    }

    pub fn create_with_pid(
        &mut self,
        sock_type: i32,
        protocol: i32,
        owner_pid: u32,
    ) -> Result<NetlinkSocketId, Errno> {
        let id = NetlinkSocketId(self.next_id);
        let mut sock = NetlinkSocket::new(sock_type, protocol, id.wait_token())?;
        sock.set_owner_pid(owner_pid);
        self.next_id = self.next_id.checked_add(1).ok_or(Errno::ENOSPC)?;
        self.sockets.insert(id.0, sock);
        Ok(id)
    }

    pub fn bind(&mut self, id: NetlinkSocketId, addr: NetlinkAddr) -> Result<NetlinkAddr, Errno> {
        let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
        sock.bind(addr, &mut self.ports)
    }

    pub fn getsockname(&self, id: NetlinkSocketId) -> Result<NetlinkAddr, Errno> {
        let sock = self.sockets.get(&id.0).ok_or(Errno::EBADF)?;
        Ok(sock.getsockname())
    }

    pub fn connect(&mut self, id: NetlinkSocketId, peer: NetlinkAddr) -> Result<(), Errno> {
        let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
        let _ = sock.ensure_bound(&mut self.ports)?;
        sock.set_peer_addr(peer);
        Ok(())
    }

    pub fn getpeername(&self, id: NetlinkSocketId) -> Result<NetlinkAddr, Errno> {
        let sock = self.sockets.get(&id.0).ok_or(Errno::EBADF)?;
        Ok(sock.peer_addr())
    }

    pub fn send(
        &mut self,
        id: NetlinkSocketId,
        data: &[u8],
        ifaces: &crate::iface::InterfaceTable,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        self.sendto(id, data, None, ifaces, deferred)
    }

    pub fn sendto(
        &mut self,
        id: NetlinkSocketId,
        data: &[u8],
        dest: Option<NetlinkAddr>,
        ifaces: &crate::iface::InterfaceTable,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        let (dst, sender_pid, sender_proto) = {
            let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
            let dst = dest.unwrap_or_else(|| sock.peer_addr());
            let sender_pid = sock.ensure_bound(&mut self.ports)?;
            (dst, sender_pid, sock.protocol())
        };

        // Kernel request (`dst.port_id == 0 && dst.groups == 0`).
        if dst.port_id == 0 && dst.groups == 0 {
            let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
            let (written, broadcasts) =
                sock.send_with_broadcasts(data, &mut self.ports, ifaces, deferred)?;
            for (group_mask, msg) in broadcasts {
                for sub in self.sockets.values_mut() {
                    if sub.protocol() == sender_proto {
                        sub.enqueue_multicast(group_mask, &msg, deferred);
                    }
                }
            }
            return Ok(written);
        }

        // User-to-user multicast fanout (`dst.groups != 0`): per Linux
        // `netlink_broadcast_filtered`, excludes only `dst.port_id` so a combined
        // unicast+multicast target does not receive a duplicate while `dst.port_id == 0`
        // delivers to every subscribed socket in the same protocol (including the sender).
        if dst.groups != 0 {
            let src = NetlinkAddr {
                port_id: sender_pid,
                groups: dst.groups,
            };
            for sub in self.sockets.values_mut() {
                if sub.protocol() != sender_proto {
                    continue;
                }
                if dst.port_id != 0 && sub.is_bound() && sub.getsockname().port_id == dst.port_id {
                    continue;
                }
                sub.enqueue_multicast_from(src, dst.groups, data, deferred);
            }
        }

        // User-to-user unicast (`dst.port_id != 0`).
        if dst.port_id != 0 {
            let target_key = self
                .sockets
                .iter()
                .find(|(_, s)| {
                    s.protocol() == sender_proto
                        && s.is_bound()
                        && s.getsockname().port_id == dst.port_id
                })
                .map(|(&k, _)| k);
            let Some(target_key) = target_key else {
                return Err(net_errno::ECONNREFUSED);
            };
            let src = NetlinkAddr {
                port_id: sender_pid,
                groups: dst.groups,
            };
            let target = self
                .sockets
                .get_mut(&target_key)
                .ok_or(net_errno::ECONNREFUSED)?;
            target.enqueue_unicast_from(src, data, deferred)?;
        }

        Ok(data.len())
    }

    pub fn passcred_enabled(&self, id: NetlinkSocketId) -> bool {
        self.sockets
            .get(&id.0)
            .is_some_and(NetlinkSocket::passcred_enabled)
    }

    pub fn recv(
        &mut self,
        id: NetlinkSocketId,
        out: &mut [u8],
        flags: MsgFlags,
    ) -> Result<NetlinkRecvResult, Errno> {
        let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
        sock.recv(out, flags)
    }

    pub fn poll_readiness(&self, id: NetlinkSocketId) -> Readiness {
        self.sockets
            .get(&id.0)
            .map_or(Readiness::NVAL, NetlinkSocket::poll_readiness)
    }

    pub fn unread_bytes(&self, id: NetlinkSocketId) -> Result<usize, Errno> {
        let sock = self.sockets.get(&id.0).ok_or(Errno::EBADF)?;
        Ok(sock.unread_bytes())
    }

    pub fn getsockopt(
        &mut self,
        id: NetlinkSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
        sockopt::getsockopt(sock, level, optname, out)
    }

    pub fn setsockopt(
        &mut self,
        id: NetlinkSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        let sock = self.sockets.get_mut(&id.0).ok_or(Errno::EBADF)?;
        sockopt::setsockopt(sock, level, optname, val)
    }

    pub fn close(&mut self, id: NetlinkSocketId) {
        if let Some(mut sock) = self.sockets.remove(&id.0) {
            sock.close(&mut self.ports);
        }
    }

    pub fn live_count(&self) -> usize {
        self.sockets.len()
    }
}

// ============================================================================
// Ancillary Control Types for `sendmsg` / `recvmsg`
// ============================================================================

/// Ancillary control data input to [`NetSubsystem::sendmsg`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SendMsgControl {
    /// Guest file descriptors passed via `SCM_RIGHTS`.
    pub rights_fds: Vec<i32>,
    /// Optional explicit `SCM_CREDENTIALS` (`None` uses caller's credentials).
    pub creds: Option<PeerCredentials>,
    /// Optional per-packet `IP_TOS` override (`IPPROTO_IP`, type 1).
    pub ip_tos: Option<u8>,
    /// Optional per-packet `IP_TTL` override (`IPPROTO_IP`, type 2).
    pub ip_ttl: Option<u8>,
    /// Optional per-packet `IPV6_TCLASS` override (`IPPROTO_IPV6`, type 67).
    pub ipv6_tclass: Option<u8>,
    /// Optional per-packet `IPV6_HOPLIMIT` override (`IPPROTO_IPV6`, type 52).
    pub ipv6_hoplimit: Option<u8>,
    /// Optional per-packet `IP_PKTINFO` (`IPPROTO_IP`, type 8): `(ipi_ifindex, ipi_spec_dst, ipi_addr)`.
    pub ip_pktinfo: Option<(i32, [u8; 4], [u8; 4])>,
    /// Optional per-packet `IPV6_PKTINFO` (`IPPROTO_IPV6`, type 50): `(ipi6_addr, ipi6_ifindex)`.
    pub ipv6_pktinfo: Option<([u8; 16], u32)>,
}

impl SendMsgControl {
    /// Extract `SCM_RIGHTS`, `SCM_CREDENTIALS`, and IP/IPv6 per-packet control overrides
    /// from decoded [`LinuxCmsg`] entries.
    pub fn from_cmsgs(cmsgs: &[LinuxCmsg]) -> Result<Self, Errno> {
        let mut out = Self::default();
        for cmsg in cmsgs {
            match cmsg {
                LinuxCmsg::Rights(fds) => {
                    if out.rights_fds.len().saturating_add(fds.len()) > SCM_MAX_FD {
                        return Err(Errno::EINVAL);
                    }
                    out.rights_fds.extend_from_slice(fds);
                }
                LinuxCmsg::Credentials(c) => {
                    out.creds = Some(*c);
                }
                LinuxCmsg::Raw {
                    level: 0,     /* IPPROTO_IP */
                    cmsg_type: 1, /* IP_TOS */
                    data,
                } => {
                    if data.len() == 1 {
                        out.ip_tos = Some(data[0]);
                    } else if data.len() == 4 {
                        let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                        out.ip_tos = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw {
                    level: 0,     /* IPPROTO_IP */
                    cmsg_type: 2, /* IP_TTL */
                    data,
                } => {
                    if data.len() != 4 {
                        return Err(Errno::EINVAL);
                    }
                    let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                    if (1..=255).contains(&v) {
                        out.ip_ttl = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw {
                    level: 0,     /* IPPROTO_IP */
                    cmsg_type: 8, /* IP_PKTINFO */
                    data,
                } => {
                    if data.len() != 12 {
                        return Err(Errno::EINVAL);
                    }
                    let ifindex = i32::from_ne_bytes(data[0..4].try_into().unwrap());
                    if ifindex < 0 || (ifindex > 0 && ifindex != 1 && ifindex != 2) {
                        return Err(Errno::ENODEV);
                    }
                    let spec_dst = [data[4], data[5], data[6], data[7]];
                    let addr = [data[8], data[9], data[10], data[11]];
                    out.ip_pktinfo = Some((ifindex, spec_dst, addr));
                }
                LinuxCmsg::Raw {
                    level: 41,     /* IPPROTO_IPV6 */
                    cmsg_type: 50, /* IPV6_PKTINFO */
                    data,
                } => {
                    if data.len() != 20 {
                        return Err(Errno::EINVAL);
                    }
                    let mut addr = [0u8; 16];
                    addr.copy_from_slice(&data[0..16]);
                    let ifindex = u32::from_ne_bytes(data[16..20].try_into().unwrap());
                    if ifindex > 0 && ifindex != 1 && ifindex != 2 {
                        return Err(Errno::ENODEV);
                    }
                    out.ipv6_pktinfo = Some((addr, ifindex));
                }
                LinuxCmsg::Raw {
                    level: 41,     /* IPPROTO_IPV6 */
                    cmsg_type: 52, /* IPV6_HOPLIMIT */
                    data,
                } => {
                    if data.len() != 4 {
                        return Err(Errno::EINVAL);
                    }
                    let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                    if v == -1 {
                        out.ipv6_hoplimit = None;
                    } else if (0..=255).contains(&v) {
                        out.ipv6_hoplimit = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw {
                    level: 41,     /* IPPROTO_IPV6 */
                    cmsg_type: 67, /* IPV6_TCLASS */
                    data,
                } => {
                    if data.len() != 4 {
                        return Err(Errno::EINVAL);
                    }
                    let v = i32::from_ne_bytes(data[..4].try_into().unwrap());
                    if v == -1 {
                        out.ipv6_tclass = Some(0);
                    } else if (0..=255).contains(&v) {
                        out.ipv6_tclass = Some(v as u8);
                    } else {
                        return Err(Errno::EINVAL);
                    }
                }
                LinuxCmsg::Raw { .. } => {
                    return Err(Errno::EINVAL);
                }
            }
        }
        Ok(out)
    }

    pub fn has_ip_overrides(&self) -> bool {
        self.ip_tos.is_some()
            || self.ip_ttl.is_some()
            || self.ipv6_tclass.is_some()
            || self.ipv6_hoplimit.is_some()
            || self.ip_pktinfo.is_some()
            || self.ipv6_pktinfo.is_some()
    }
}

/// Output of [`NetSubsystem::recvmsg`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecvMsgOutput {
    pub bytes: usize,
    pub flags: MsgFlags,
    pub src_addr: Option<LinuxSockAddr>,
    /// Guest file descriptors newly installed into the receiver's `FdTable` via `SCM_RIGHTS`.
    pub rights_fds: Vec<i32>,
    /// Received `SCM_CREDENTIALS` (populated when `SO_PASSCRED` is enabled).
    pub creds: Option<PeerCredentials>,
    /// Additional socket-level ancillary control messages (e.g. `IPV6_PKTINFO`, `IPV6_ORIGDSTADDR`,
    /// `IP_ORIGDSTADDR`).
    pub extra_cmsgs: Vec<LinuxCmsg>,
}

impl RecvMsgOutput {
    /// Convert received ancillary data into [`LinuxCmsg`] entries ready for `sockabi::encode_cmsgs`.
    pub fn to_cmsgs(&self) -> Vec<LinuxCmsg> {
        let mut out = Vec::new();
        if let Some(creds) = self.creds {
            out.push(LinuxCmsg::Credentials(creds));
        }
        if !self.rights_fds.is_empty() {
            out.push(LinuxCmsg::Rights(self.rights_fds.clone()));
        }
        out.extend(self.extra_cmsgs.iter().cloned());
        out
    }
}

// ============================================================================
// Readiness Listener Registry & Iterative Deferred FD Teardown
// ============================================================================

type ListenerEntry = (u64, Arc<dyn ReadinessListener>);
type ListenerNotification = (Arc<dyn ReadinessListener>, PollEvents);
type WaitQueueNotification = (Handle<WaitQueue>, PollEvents);

#[derive(Default)]
struct WaiterRegistry {
    by_token: HashMap<WaitToken, Vec<ListenerEntry>>,
    token_owner: HashMap<u64, WaitToken>,
}

impl WaiterRegistry {
    fn register(&mut self, token: WaitToken, id: u64, listener: Arc<dyn ReadinessListener>) {
        self.by_token.entry(token).or_default().push((id, listener));
        self.token_owner.insert(id, token);
    }

    fn unregister(&mut self, id: u64) {
        if let Some(wt) = self.token_owner.remove(&id)
            && let Some(list) = self.by_token.get_mut(&wt)
        {
            list.retain(|(reg_id, _)| *reg_id != id);
            if list.is_empty() {
                self.by_token.remove(&wt);
            }
        }
    }

    fn remove_token(&mut self, token: WaitToken) {
        if let Some(list) = self.by_token.remove(&token) {
            for (reg_id, _) in list {
                self.token_owner.remove(&reg_id);
            }
        }
    }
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
    // Deferred Wake Delivery, TX Waker & Waiter Management (Zero Locks Held!)
    // ------------------------------------------------------------------------

    fn maybe_wake_tx(&self) {
        let parked = self.timers_parked_until.load(Ordering::SeqCst);
        if parked != 0
            && self.stack.earliest_timer_armed() < parked
            && self
                .timers_parked_until
                .compare_exchange(parked, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let waker = self.timer_waker.read().unwrap().clone();
            if let Some(w) = waker {
                w();
            }
        }
        if !self.stack.has_pending_tx() {
            return;
        }
        let waker = self.tx_waker.read().unwrap().clone();
        if let Some(w) = waker {
            assert_eq!(
                held_lock_count(),
                0,
                "tx_waker must run with zero kernel locks held"
            );
            w();
        }
    }

    fn resolve_tasks(&self) -> Option<Arc<TaskTables>> {
        if let Some(t) = self.tasks.read().unwrap().as_ref().and_then(Weak::upgrade) {
            return Some(t);
        }
        self.vfs
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|v| Arc::clone(v.tasks()))
    }

    /// Validate explicit `SCM_CREDENTIALS` on `AF_UNIX` `sendmsg(2)` (Linux `scm_check_creds`).
    ///
    /// - Negative PIDs always fail with `ESRCH`.
    /// - Naming a PID other than the caller's own requires `CAP_SYS_ADMIN` (`EPERM` if lacking),
    ///   and the target PID must refer to a currently live task (`ESRCH` if absent or reaped).
    fn validate_scm_credentials(
        &self,
        thread: &RegisteredThread,
        caller: PeerCredentials,
        req: PeerCredentials,
    ) -> Result<(), Errno> {
        const CAP_SYS_ADMIN_BIT: u64 = 1u64 << 21;
        if req.pid < 0 {
            return Err(Errno::ESRCH);
        }
        if req.pid == 0 || req.pid == caller.pid {
            return Ok(());
        }
        let Some(tasks) = self.resolve_tasks() else {
            return Ok(());
        };
        let caller_pid = caller.pid as u32;
        let target_pid = req.pid as u32;
        let mut caller_seen = false;
        let mut caller_has_sys_admin = false;
        let mut target_alive = false;
        for task_handle in tasks.alive_tasks() {
            let Some(meta) = tasks.task_meta(thread, task_handle) else {
                continue;
            };
            if meta.tgid == caller_pid {
                caller_seen = true;
                if (tasks.caps(task_handle).effective & CAP_SYS_ADMIN_BIT) != 0 {
                    caller_has_sys_admin = true;
                }
            }
            if meta.tgid == target_pid || meta.tid == target_pid {
                target_alive = true;
            }
        }
        if caller_seen && !caller_has_sys_admin {
            return Err(Errno::EPERM);
        }
        if !target_alive {
            return Err(Errno::ESRCH);
        }
        Ok(())
    }

    fn resolve_epoll(&self) -> Option<Arc<EpollRegistry>> {
        self.vfs
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|v| Arc::clone(v.epoll_registry()))
    }

    fn get_or_create_wait_queue(
        &self,
        token: WaitToken,
        thread: &RegisteredThread,
    ) -> Option<Handle<WaitQueue>> {
        if let Some(&wq) = self.wait_queues.read().unwrap().get(&token) {
            return Some(wq);
        }
        let tasks = self.resolve_tasks()?;
        let new_wq = tasks.wait_table().create_queue(thread).ok()?;
        let mut duplicate = None;
        let chosen = {
            let mut map = self.wait_queues.write().unwrap();
            if let Some(&existing) = map.get(&token) {
                duplicate = Some(new_wq);
                existing
            } else {
                map.insert(token, new_wq);
                new_wq
            }
        };
        if let Some(dup) = duplicate {
            tasks.wait_table().destroy_queue(dup, thread);
        }
        Some(chosen)
    }

    fn destroy_wait_queue(&self, token: WaitToken, thread: &RegisteredThread) {
        let removed = self.wait_queues.write().unwrap().remove(&token);
        if let Some(wq) = removed
            && let Some(tasks) = self.resolve_tasks()
        {
            tasks.wait_table().destroy_queue(wq, thread);
        }
    }

    fn execute_deferred(
        &self,
        mut deferred: DeferredActions,
        vfs_opt: Option<&Vfs>,
        thread_opt: Option<&RegisteredThread>,
    ) {
        if deferred.is_empty() {
            return;
        }
        assert_eq!(
            held_lock_count(),
            0,
            "NetSubsystem::execute_deferred must be called with zero kernel locks held (holding {})",
            held_lock_count()
        );

        // Step 1: Collect & coalesce listener callbacks AND WaitQueue targets under brief read
        // locks, then drop ALL locks before delivering any notifications!
        let (to_notify_listeners, to_notify_wqs): (
            Vec<ListenerNotification>,
            Vec<WaitQueueNotification>,
        ) = if deferred.wakes.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let mut merged_listeners: Vec<(u64, Arc<dyn ReadinessListener>, PollEvents)> =
                Vec::new();
            let mut idx_by_id: HashMap<u64, usize> = HashMap::new();
            let mut merged_wqs: Vec<(Handle<WaitQueue>, PollEvents)> = Vec::new();
            let mut idx_by_wq: HashMap<Handle<WaitQueue>, usize> = HashMap::new();
            {
                let promoted = self.promoted_tokens.read().unwrap();
                let waiters = self.waiters.read().unwrap();
                let wait_queues = self.wait_queues.read().unwrap();

                let mut push_for_token = |tok: WaitToken, ev: PollEvents| {
                    if let Some(list) = waiters.by_token.get(&tok) {
                        for (reg_id, listener) in list {
                            if let Some(&pos) = idx_by_id.get(reg_id) {
                                merged_listeners[pos].2 |= ev;
                            } else {
                                let pos = merged_listeners.len();
                                idx_by_id.insert(*reg_id, pos);
                                merged_listeners.push((*reg_id, Arc::clone(listener), ev));
                            }
                        }
                    }
                    if let Some(&wq) = wait_queues.get(&tok) {
                        if let Some(&pos) = idx_by_wq.get(&wq) {
                            merged_wqs[pos].1 |= ev;
                        } else {
                            let pos = merged_wqs.len();
                            idx_by_wq.insert(wq, pos);
                            merged_wqs.push((wq, ev));
                        }
                    }
                };

                for wake in deferred.wakes.drain(..) {
                    let ev = readiness_to_poll_events(wake.readiness);
                    if ev.is_empty() {
                        continue;
                    }
                    push_for_token(wake.token, ev);
                    if let Some(&alias) = promoted.get(&wake.token) {
                        push_for_token(alias, ev);
                    }
                }
            }
            (
                merged_listeners
                    .into_iter()
                    .map(|(_, l, ev)| (l, ev))
                    .collect(),
                merged_wqs,
            )
        };

        // Deliver all `ReadinessListener::on_ready` callbacks with ZERO locks held!
        for (listener, ev) in to_notify_listeners {
            listener.on_ready(ev);
        }

        // Notify `TaskTables` `WaitQueue`s and drain deferred `EpollRegistry` wakes strictly
        // with `held_lock_count() == 0` (lock order: none -> WaitQueue(150) -> none -> EpollReady(130)).
        if !to_notify_wqs.is_empty()
            && let Some(tasks) = self.resolve_tasks()
        {
            let tmp_thread;
            let thread: &RegisteredThread = match thread_opt {
                Some(t) => t,
                None => {
                    tmp_thread = tasks.quiescence().register();
                    &tmp_thread
                }
            };
            let mut epoll_deferred = DeferredList::new();
            for (wq, ev) in to_notify_wqs {
                let _ = tasks
                    .wait_table()
                    .notify(wq, ev.bits(), thread, &mut epoll_deferred);
            }
            if !epoll_deferred.is_empty() {
                if let Some(vfs) = vfs_opt {
                    vfs.epoll_registry()
                        .drain_deferred(thread, &mut epoll_deferred);
                } else if let Some(epoll) = self.resolve_epoll() {
                    epoll.drain_deferred(thread, &mut epoll_deferred);
                } else {
                    let _ = tasks
                        .wait_table()
                        .drain_deferred(&mut epoll_deferred, thread, |_| {});
                }
            }
        }

        // Step 2: Release deferred foreign FileDescriptions iteratively with ZERO locks held!
        if !deferred.released_fds.is_empty() {
            let handles: Vec<Handle<FileDescription>> = deferred
                .released_fds
                .drain(..)
                .map(|fd| Handle::<FileDescription>::from_raw_parts(fd.index, fd.generation))
                .collect();
            if let Some(thread) = thread_opt {
                if let Some(vfs) = vfs_opt {
                    self.release_inflight_file_descs(vfs, thread, handles);
                } else {
                    let upgraded = self.vfs.read().unwrap().as_ref().and_then(Weak::upgrade);
                    if let Some(vfs_arc) = upgraded {
                        self.release_inflight_file_descs(&vfs_arc, thread, handles);
                    }
                }
            }
        }
    }

    fn register_waiter_token(&self, token: WaitToken, listener: Arc<dyn ReadinessListener>) -> u64 {
        let reg_id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        self.waiters
            .write()
            .unwrap()
            .register(token, reg_id, listener);
        reg_id
    }

    fn unregister_waiter_id(&self, reg_id: u64) {
        self.waiters.write().unwrap().unregister(reg_id);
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
            _ => return Err(net_errno::ENOTSOCK),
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

    /// Create a new socket and install it into `fd_table` (`socket(2)`).
    pub fn socket(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        domain: i32,
        sock_type_and_flags: i32,
        protocol: i32,
    ) -> Result<u32, Errno> {
        self.socket_with_creds(
            vfs,
            thread,
            fd_table,
            domain,
            sock_type_and_flags,
            protocol,
            PeerCredentials::default(),
        )
    }

    /// Create a new socket with explicit creator [`PeerCredentials`] (`socket(2)`).
    #[allow(clippy::too_many_arguments)]
    pub fn socket_with_creds(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        domain: i32,
        sock_type_and_flags: i32,
        protocol: i32,
        creds: PeerCredentials,
    ) -> Result<u32, Errno> {
        let decoded = decode_sock_type(sock_type_and_flags)?;
        let open_flags = make_socket_open_flags(decoded.nonblock, decoded.cloexec);
        let domain_u16 = u16::try_from(domain).map_err(|_| net_errno::EAFNOSUPPORT)?;

        match domain_u16 {
            AF_INET | AF_INET6 => match decoded.sock_type {
                SOCK_STREAM => {
                    if protocol != 0 && protocol != IPPROTO_TCP {
                        return Err(net_errno::EPROTONOSUPPORT);
                    }
                    let sock = self.stack.tcp_socket(domain_u16)?;
                    let TcpSocketId::Control(id) = sock else {
                        return Err(Errno::EINVAL);
                    };
                    let (bid, baux) = InetSocketKey::TcpControl {
                        id,
                        domain: domain_u16 as u8,
                    }
                    .encode();
                    let file = match vfs.create_anon_file(
                        thread,
                        FileKind::INET_SOCKET,
                        open_flags,
                        bid,
                        baux,
                    ) {
                        Ok(f) => f,
                        Err(e) => {
                            let _ = self.stack.tcp_close(sock, self.now_us());
                            return Err(e);
                        }
                    };
                    let fh = file.handle();
                    self.stack.tcp_set_inode(sock, fh.to_u64().max(1));
                    match fd_table.alloc_fd(fh, decoded.cloexec) {
                        Ok(fd) => Ok(fd),
                        Err(e) => {
                            // `unpin_file` invokes `InetSocketFileOps::release`, which closes
                            // `sock` in `TcpEngine`.
                            vfs.unpin_file(thread, file);
                            Err(e)
                        }
                    }
                }
                SOCK_DGRAM => {
                    if protocol == 0 || protocol == IPPROTO_UDP {
                        let id = self.stack.udp_socket(domain_u16)?;
                        let (bid, baux) = InetSocketKey::Udp {
                            id,
                            domain: domain_u16 as u8,
                        }
                        .encode();
                        let file = match vfs.create_anon_file(
                            thread,
                            FileKind::INET_SOCKET,
                            open_flags,
                            bid,
                            baux,
                        ) {
                            Ok(f) => f,
                            Err(e) => {
                                let _ = self.stack.udp_close(id);
                                return Err(e);
                            }
                        };
                        let fh = file.handle();
                        self.stack.udp_set_inode(id, fh.to_u64().max(1));
                        match fd_table.alloc_fd(fh, decoded.cloexec) {
                            Ok(fd) => Ok(fd),
                            Err(e) => {
                                // `unpin_file` invokes `InetSocketFileOps::release`, which closes
                                // `id` in `UdpTable`.
                                vfs.unpin_file(thread, file);
                                Err(e)
                            }
                        }
                    } else if (domain_u16 == AF_INET && protocol == IPPROTO_ICMP)
                        || (domain_u16 == AF_INET6 && protocol == IPPROTO_ICMPV6)
                    {
                        let id = self.stack.icmp_socket(domain_u16)?;
                        let (bid, baux) = InetSocketKey::Icmp {
                            id,
                            domain: domain_u16 as u8,
                        }
                        .encode();
                        match vfs.create_anon_fd(
                            thread,
                            fd_table,
                            FileKind::INET_SOCKET,
                            open_flags,
                            bid,
                            baux,
                        ) {
                            Ok(fd) => Ok(fd),
                            Err(e) => {
                                let _ = self.stack.icmp_close(id);
                                Err(e)
                            }
                        }
                    } else {
                        Err(net_errno::EPROTONOSUPPORT)
                    }
                }
                SOCK_RAW => Err(Errno::EPERM),
                _ => Err(net_errno::ESOCKTNOSUPPORT),
            },
            AF_UNIX => {
                if protocol != 0 && protocol != i32::from(AF_UNIX) {
                    return Err(net_errno::EPROTONOSUPPORT);
                }
                // Linux `af_unix.c`: `SOCK_RAW` is silently treated as `SOCK_DGRAM`.
                let effective_type = if decoded.sock_type == SOCK_RAW {
                    SOCK_DGRAM
                } else {
                    decoded.sock_type
                };
                let utype = UnixSockType::from_raw(effective_type)?;
                let ep = self.unix.socket(utype, creds)?;
                self.alloc_unix_fd(
                    vfs,
                    thread,
                    fd_table,
                    ep,
                    utype,
                    (open_flags, decoded.cloexec),
                )
            }
            AF_NETLINK => {
                let owner_pid = u32::try_from(creds.pid).unwrap_or(0);
                let id = self.netlink.lock().unwrap().create_with_pid(
                    decoded.sock_type,
                    protocol,
                    owner_pid,
                )?;
                match vfs.create_anon_fd(
                    thread,
                    fd_table,
                    FileKind::NETLINK_SOCKET,
                    open_flags,
                    id.0,
                    encode_netlink_aux(decoded.sock_type, protocol),
                ) {
                    Ok(fd) => Ok(fd),
                    Err(e) => {
                        self.netlink.lock().unwrap().close(id);
                        Err(e)
                    }
                }
            }
            _ => Err(net_errno::EAFNOSUPPORT),
        }
    }

    /// Create a connected pair of sockets (`socketpair(2)`, `AF_UNIX`).
    pub fn socketpair(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        domain: i32,
        sock_type_and_flags: i32,
        protocol: i32,
    ) -> Result<(u32, u32), Errno> {
        self.socketpair_with_creds(
            vfs,
            thread,
            fd_table,
            domain,
            sock_type_and_flags,
            protocol,
            PeerCredentials::default(),
        )
    }

    /// Create a connected pair of sockets with explicit [`PeerCredentials`].
    #[allow(clippy::too_many_arguments)]
    pub fn socketpair_with_creds(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        domain: i32,
        sock_type_and_flags: i32,
        protocol: i32,
        creds: PeerCredentials,
    ) -> Result<(u32, u32), Errno> {
        let decoded = decode_sock_type(sock_type_and_flags)?;
        let domain_u16 = u16::try_from(domain).map_err(|_| net_errno::EAFNOSUPPORT)?;
        match domain_u16 {
            AF_UNIX => {}
            AF_INET | AF_INET6 => {
                if !matches!(decoded.sock_type, SOCK_STREAM | SOCK_DGRAM | SOCK_RAW) {
                    return Err(net_errno::ESOCKTNOSUPPORT);
                }
                return Err(net_errno::EOPNOTSUPP);
            }
            AF_NETLINK => return Err(net_errno::EOPNOTSUPP),
            _ => return Err(net_errno::EAFNOSUPPORT),
        }
        if protocol != 0 && protocol != i32::from(AF_UNIX) {
            return Err(net_errno::EPROTONOSUPPORT);
        }
        let effective_type = if decoded.sock_type == SOCK_RAW {
            SOCK_DGRAM
        } else {
            decoded.sock_type
        };
        let utype = UnixSockType::from_raw(effective_type)?;
        let open_flags = make_socket_open_flags(decoded.nonblock, decoded.cloexec);
        let (ep_a, ep_b) = self.unix.socketpair(utype, creds)?;

        let file_a = match vfs.create_anon_file(
            thread,
            FileKind::UNIX_SOCKET,
            open_flags,
            encode_unix_endpoint(ep_a),
            utype.to_raw() as u64,
        ) {
            Ok(f) => f,
            Err(e) => {
                let mut deferred = DeferredActions::new();
                let _ = self.unix.close(ep_a, &mut deferred);
                let _ = self.unix.close(ep_b, &mut deferred);
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                return Err(e);
            }
        };

        let fh_a = file_a.handle();
        self.unix.set_file_desc(ep_a, (fh_a.index, fh_a.generation));

        let file_b = match vfs.create_anon_file(
            thread,
            FileKind::UNIX_SOCKET,
            open_flags,
            encode_unix_endpoint(ep_b),
            utype.to_raw() as u64,
        ) {
            Ok(f) => f,
            Err(e) => {
                vfs.unpin_file(thread, file_a);
                let mut deferred = DeferredActions::new();
                let _ = self.unix.close(ep_b, &mut deferred);
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                return Err(e);
            }
        };
        let fh_b = file_b.handle();
        self.unix.set_file_desc(ep_b, (fh_b.index, fh_b.generation));

        let fd_a = match fd_table.alloc_fd(fh_a, decoded.cloexec) {
            Ok(fd) => fd,
            Err(e) => {
                vfs.unpin_file(thread, file_a);
                vfs.unpin_file(thread, file_b);
                return Err(e);
            }
        };
        let fd_b = match fd_table.alloc_fd(fh_b, decoded.cloexec) {
            Ok(fd) => fd,
            Err(e) => {
                let _ = vfs.close(thread, fd_table, fd_a);
                vfs.unpin_file(thread, file_b);
                return Err(e);
            }
        };

        Ok((fd_a, fd_b))
    }

    /// Bind socket `fd` to `addr` (`bind(2)`).
    pub fn bind(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        addr: &LinuxSockAddr,
    ) -> Result<(), Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, domain } => {
                    let sa = linux_to_inet_addr(domain, addr)?;
                    let _ = self.stack.tcp_bind(TcpSocketId::Control(id), sa)?;
                    Ok(())
                }
                InetSocketKey::TcpConn { .. } => Err(Errno::EINVAL),
                InetSocketKey::Udp { id, domain } => {
                    // Linux allows `bind(AF_UNSPEC)` on an unbound `AF_INET` socket
                    // with `0.0.0.0:0` as a compatibility quirk without locking the
                    // local address/port (so a subsequent `connect` + `AF_UNSPEC`
                    // disconnect resets `getsockname` back to `0.0.0.0:0`).
                    if domain == AF_INET as u8 && matches!(addr, LinuxSockAddr::Unspec) {
                        let local = self.stack.udp_getsockname(id)?;
                        if local.port != 0 {
                            return Err(Errno::EINVAL);
                        }
                        return Ok(());
                    }
                    if domain == AF_INET6 as u8 && matches!(addr, LinuxSockAddr::Inet(..)) {
                        return Err(Errno::EINVAL);
                    }
                    let sa = linux_to_inet_addr(domain, addr)?;
                    let _ = self.stack.udp_bind(id, sa)?;
                    Ok(())
                }
                InetSocketKey::Icmp { id, domain } => {
                    if domain == AF_INET6 as u8 && matches!(addr, LinuxSockAddr::Inet(..)) {
                        return Err(Errno::EINVAL);
                    }
                    let sa = linux_to_inet_addr(domain, addr)?;
                    let _ = self.stack.icmp_bind(id, sa.ip, sa.port)?;
                    Ok(())
                }
            },
            ResolvedSocket::Unix(ep) => {
                let LinuxSockAddr::Unix(uaddr) = addr else {
                    return Err(Errno::EINVAL);
                };
                if let UnixAddr::Pathname(path) = uaddr {
                    // Validate endpoint state and path length/NUL before creating any VFS node.
                    self.unix.validate_pathname_bind(ep, path)?;
                    if path.starts_with(b"/")
                        && let Ok(fs_ctx) = vfs.create_root_fs_context(thread, 0)
                    {
                        let mknod_res = vfs.mknod(thread, fs_ctx, path, S_IFSOCK | 0o777, 0);
                        let res = match mknod_res {
                            Ok(()) => {
                                let bound_ino =
                                    vfs.lstat(thread, fs_ctx, path).ok().map(|st| st.ino);
                                match self.unix.bind_pathname_vfs(ep, path.clone(), bound_ino) {
                                    Ok(()) => Ok(()),
                                    Err(e) => {
                                        let _ = vfs.unlink(thread, fs_ctx, path);
                                        Err(e)
                                    }
                                }
                            }
                            Err(Errno::EEXIST) => Err(net_errno::EADDRINUSE),
                            Err(e) => Err(e),
                        };
                        vfs.unpin_fs_context(thread, fs_ctx);
                        return res;
                    }
                }
                self.unix.bind(ep, uaddr.clone())
            }
            ResolvedSocket::Netlink(id) => {
                let LinuxSockAddr::Netlink { pid, groups } = *addr else {
                    return Err(Errno::EINVAL);
                };
                let _ = self.netlink.lock().unwrap().bind(
                    id,
                    NetlinkAddr {
                        port_id: pid,
                        groups,
                    },
                )?;
                Ok(())
            }
        }
    }

    /// Put a connection-oriented socket into listening mode (`listen(2)`).
    pub fn listen(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        backlog: i32,
    ) -> Result<(), Errno> {
        self.listen_with_creds(
            vfs,
            thread,
            fd_table,
            fd,
            backlog,
            PeerCredentials::default(),
        )
    }

    /// Put a socket into listening mode with explicit [`PeerCredentials`].
    pub fn listen_with_creds(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        backlog: i32,
        creds: PeerCredentials,
    ) -> Result<(), Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, .. } => {
                    let bl = if backlog <= 0 {
                        1
                    } else {
                        (backlog as u32).saturating_add(1)
                    };
                    self.stack.tcp_listen(TcpSocketId::Control(id), bl)
                }
                InetSocketKey::TcpConn { .. } => Err(Errno::EINVAL),
                InetSocketKey::Udp { .. } | InetSocketKey::Icmp { .. } => {
                    Err(net_errno::EOPNOTSUPP)
                }
            },
            ResolvedSocket::Unix(ep) => self.unix.listen(ep, backlog, creds),
            ResolvedSocket::Netlink(_) => Err(net_errno::EOPNOTSUPP),
        }
    }

    /// Accept the next pending connection from listening socket `fd` (`accept4(2)`).
    pub fn accept4(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        flags: i32,
    ) -> Result<(u32, LinuxSockAddr), Errno> {
        let (nonblock, cloexec) = decode_accept4_flags(flags)?;
        let open_flags = make_socket_open_flags(nonblock, cloexec);
        let (_guard, sock, _fd_flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;

        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, domain } => {
                    let (child_sock, peer) = self.stack.tcp_accept(TcpSocketId::Control(id))?;
                    let TcpSocketId::Conn(handle) = child_sock else {
                        return Err(Errno::EINVAL);
                    };
                    let (bid, baux) = InetSocketKey::TcpConn { handle, domain }.encode();
                    let file = match vfs.create_anon_file(
                        thread,
                        FileKind::INET_SOCKET,
                        open_flags,
                        bid,
                        baux,
                    ) {
                        Ok(f) => f,
                        Err(e) => {
                            let actions = self
                                .stack
                                .tcp_close(child_sock, self.now_us())
                                .unwrap_or_default();
                            self.execute_deferred(actions, Some(vfs), Some(thread));
                            self.maybe_wake_tx();
                            return Err(e);
                        }
                    };
                    let fh = file.handle();
                    self.stack.tcp_set_inode(child_sock, fh.to_u64().max(1));
                    let child_fd = match fd_table.alloc_fd(fh, cloexec) {
                        Ok(f) => f,
                        Err(e) => {
                            // `unpin_file` invokes `InetSocketFileOps::release`, which closes
                            // `child_sock` in `TcpEngine`.
                            vfs.unpin_file(thread, file);
                            return Err(e);
                        }
                    };
                    Ok((child_fd, inet_addr_to_linux(domain, peer)))
                }
                InetSocketKey::TcpConn { .. } => Err(Errno::EINVAL),
                InetSocketKey::Udp { .. } | InetSocketKey::Icmp { .. } => {
                    Err(net_errno::EOPNOTSUPP)
                }
            },
            ResolvedSocket::Unix(ep) => {
                let mut deferred = DeferredActions::new();
                let (child_ep, peer_addr) = self.unix.accept(ep, &mut deferred)?;
                let child_type = {
                    let mut out = [0u8; 4];
                    match self.unix.getsockopt(
                        child_ep,
                        crate::abi::SOL_SOCKET,
                        3, /* SO_TYPE */
                        &mut out,
                    ) {
                        Ok(4) => UnixSockType::from_raw(i32::from_ne_bytes(out))
                            .unwrap_or(UnixSockType::Stream),
                        _ => UnixSockType::Stream,
                    }
                };
                let child_fd = match self.alloc_unix_fd(
                    vfs,
                    thread,
                    fd_table,
                    child_ep,
                    child_type,
                    (open_flags, cloexec),
                ) {
                    Ok(f) => f,
                    Err(e) => {
                        self.execute_deferred(deferred, Some(vfs), Some(thread));
                        return Err(e);
                    }
                };
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                Ok((child_fd, LinuxSockAddr::Unix(peer_addr)))
            }
            ResolvedSocket::Netlink(_) => Err(net_errno::EOPNOTSUPP),
        }
    }

    fn validate_unix_pathname_target(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        path: &[u8],
    ) -> Result<(), Errno> {
        if !path.starts_with(b"/") || path.contains(&0) {
            return Ok(());
        }
        let Ok(fs_ctx) = vfs.create_root_fs_context(thread, 0) else {
            return Ok(());
        };
        let stat_res = vfs.stat(thread, fs_ctx, path);
        vfs.unpin_fs_context(thread, fs_ctx);
        let st = stat_res?;
        if (st.mode & S_IFMT) != S_IFSOCK {
            return Err(net_errno::ECONNREFUSED);
        }
        self.unix.verify_pathname_vfs_ino(path, st.ino)
    }

    /// Connect socket `fd` to `addr` (`connect(2)`).
    ///
    /// For loopback TCP connections, the 3-way handshake completes synchronously and
    /// returns `Ok(())`. For external TCP connections still in `SYN_SENT`, returns
    /// `Err(net_errno::EINPROGRESS)` so non-blocking callers return immediately and
    /// blocking syscall layers can wait on `POLLOUT`.
    pub fn connect(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        addr: &LinuxSockAddr,
    ) -> Result<(), Errno> {
        self.connect_with_creds(vfs, thread, fd_table, fd, addr, PeerCredentials::default())
    }

    /// Connect socket `fd` to `addr` with explicit caller [`PeerCredentials`].
    pub fn connect_with_creds(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        addr: &LinuxSockAddr,
        creds: PeerCredentials,
    ) -> Result<(), Errno> {
        let (_guard, sock, flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        let nonblock = flags.contains(OpenFlags::NONBLOCK);
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, domain } => {
                    let tcp_id = TcpSocketId::Control(id);
                    if let Some(existing) = self.stack.tcp_engine().resolve_conn(tcp_id) {
                        let in_progress = self.connect_in_progress.read().unwrap().contains(&id);
                        let state = self.stack.tcp_state(TcpSocketId::Conn(existing));
                        if in_progress {
                            return match state {
                                Some(TcpState::SynSent) | Some(TcpState::SynReceived) => {
                                    Err(net_errno::EALREADY)
                                }
                                Some(TcpState::Closed) | None => {
                                    let mut err_buf = [0u8; 4];
                                    let err_code = match self.stack.tcp_getsockopt(
                                        TcpSocketId::Conn(existing),
                                        crate::abi::SOL_SOCKET,
                                        4, // SO_ERROR
                                        &mut err_buf,
                                        self.now_us(),
                                    ) {
                                        Ok(n) if n >= 4 => i32::from_le_bytes(err_buf),
                                        _ => 0,
                                    };
                                    self.connect_in_progress.write().unwrap().remove(&id);
                                    if let Some(fh) =
                                        self.stack.tcp_disconnect_failed_connect(tcp_id)
                                    {
                                        self.promoted_tokens
                                            .write()
                                            .unwrap()
                                            .remove(&fh.wait_token());
                                    }
                                    if err_code != 0 {
                                        Err(Errno(err_code))
                                    } else {
                                        Err(net_errno::ECONNABORTED)
                                    }
                                }
                                _ => {
                                    self.connect_in_progress.write().unwrap().remove(&id);
                                    Ok(())
                                }
                            };
                        }
                        return match state {
                            Some(TcpState::SynSent) => Err(net_errno::EALREADY),
                            Some(TcpState::Established)
                            | Some(TcpState::CloseWait)
                            | Some(TcpState::FinWait1)
                            | Some(TcpState::FinWait2) => Err(net_errno::EISCONN),
                            _ => Err(net_errno::EISCONN),
                        };
                    }
                    let sa = linux_to_inet_addr(domain, addr)?;
                    let now_us = self.now_us();
                    let (h, actions) = self.stack.tcp_connect(tcp_id, sa, now_us)?;
                    self.promoted_tokens
                        .write()
                        .unwrap()
                        .insert(h.wait_token(), tcp_id.wait_token());
                    if nonblock {
                        self.connect_in_progress.write().unwrap().insert(id);
                    }
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    if nonblock {
                        return Err(net_errno::EINPROGRESS);
                    }
                    match self.stack.tcp_state(TcpSocketId::Conn(h)) {
                        Some(TcpState::Established) | Some(TcpState::CloseWait) => Ok(()),
                        Some(TcpState::SynSent) | Some(TcpState::SynReceived) => {
                            Err(net_errno::EINPROGRESS)
                        }
                        Some(TcpState::Closed) | None => {
                            let mut err_buf = [0u8; 4];
                            let err = match self.stack.tcp_getsockopt(
                                TcpSocketId::Conn(h),
                                crate::abi::SOL_SOCKET,
                                4, // SO_ERROR
                                &mut err_buf,
                                self.now_us(),
                            ) {
                                Ok(n) if n >= 4 => {
                                    let code = i32::from_le_bytes(err_buf);
                                    if code != 0 {
                                        Errno(code)
                                    } else {
                                        net_errno::ECONNREFUSED
                                    }
                                }
                                _ => net_errno::ECONNREFUSED,
                            };
                            if let Some(fh) = self.stack.tcp_disconnect_failed_connect(tcp_id) {
                                self.promoted_tokens
                                    .write()
                                    .unwrap()
                                    .remove(&fh.wait_token());
                            }
                            Err(err)
                        }
                        _ => Ok(()),
                    }
                }
                InetSocketKey::TcpConn { .. } => Err(net_errno::EISCONN),
                InetSocketKey::Udp { id, domain } => {
                    if matches!(addr, LinuxSockAddr::Unspec) {
                        let unspec = SocketAddr::new(
                            IpAddrBytes {
                                version: 0,
                                bytes: [0; 16],
                            },
                            0,
                        );
                        return self.stack.udp_connect(id, unspec);
                    }
                    let sa = match (domain as u16, addr) {
                        (AF_INET6, LinuxSockAddr::Inet(v4, port)) => {
                            SocketAddr::new(IpAddrBytes::to_ipv6_mapped(*v4), *port)
                        }
                        _ => linux_to_inet_addr(domain, addr)?,
                    };
                    self.stack.udp_connect(id, sa)
                }
                InetSocketKey::Icmp { id, domain } => {
                    if matches!(addr, LinuxSockAddr::Unspec) {
                        return self.stack.icmp_connect(id, IpAddrBytes::default());
                    }
                    let sa = linux_to_inet_addr(domain, addr)?;
                    self.stack.icmp_connect(id, sa.ip)
                }
            },
            ResolvedSocket::Unix(ep) => {
                let uaddr = match addr {
                    LinuxSockAddr::Unix(u) => u.clone(),
                    LinuxSockAddr::Unspec => UnixAddr::Unbound,
                    _ => return Err(Errno::EINVAL),
                };
                if let UnixAddr::Pathname(path) = &uaddr {
                    self.validate_unix_pathname_target(vfs, thread, path)?;
                }
                let mut deferred = DeferredActions::new();
                self.unix.connect(ep, &uaddr, creds, &mut deferred)?;
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                Ok(())
            }
            ResolvedSocket::Netlink(id) => {
                let LinuxSockAddr::Netlink { pid, groups } = *addr else {
                    return Err(Errno::EINVAL);
                };
                self.netlink.lock().unwrap().connect(
                    id,
                    NetlinkAddr {
                        port_id: pid,
                        groups,
                    },
                )
            }
        }
    }

    /// Return the local address of socket `fd` (`getsockname(2)`).
    pub fn getsockname(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<LinuxSockAddr, Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, domain } => {
                    let sa = self.stack.tcp_getsockname(TcpSocketId::Control(id))?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
                InetSocketKey::TcpConn { handle, domain } => {
                    let sa = self.stack.tcp_getsockname(TcpSocketId::Conn(handle))?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
                InetSocketKey::Udp { id, domain } => {
                    let sa = self.stack.udp_getsockname(id)?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
                InetSocketKey::Icmp { id, domain } => {
                    let sa = self.stack.icmp_getsockname(id)?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
            },
            ResolvedSocket::Unix(ep) => Ok(LinuxSockAddr::Unix(self.unix.getsockname(ep)?)),
            ResolvedSocket::Netlink(id) => {
                let addr = self.netlink.lock().unwrap().getsockname(id)?;
                Ok(LinuxSockAddr::Netlink {
                    pid: addr.port_id,
                    groups: addr.groups,
                })
            }
        }
    }

    /// Return the remote peer address of socket `fd` (`getpeername(2)`).
    pub fn getpeername(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
    ) -> Result<LinuxSockAddr, Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, domain } => {
                    let sa = self.stack.tcp_getpeername(TcpSocketId::Control(id))?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
                InetSocketKey::TcpConn { handle, domain } => {
                    let sa = self.stack.tcp_getpeername(TcpSocketId::Conn(handle))?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
                InetSocketKey::Udp { id, domain } => {
                    let sa = self.stack.udp_getpeername(id)?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
                InetSocketKey::Icmp { id, domain } => {
                    let sa = self.stack.icmp_getpeername(id)?;
                    Ok(inet_addr_to_linux(domain, sa))
                }
            },
            ResolvedSocket::Unix(ep) => Ok(LinuxSockAddr::Unix(self.unix.getpeername(ep)?)),
            ResolvedSocket::Netlink(id) => {
                let peer = self.netlink.lock().unwrap().getpeername(id)?;
                Ok(LinuxSockAddr::Netlink {
                    pid: peer.port_id,
                    groups: peer.groups,
                })
            }
        }
    }

    /// Send `data` on socket `fd`, optionally addressing `dest` (`sendto(2)`).
    #[allow(clippy::too_many_arguments)]
    pub fn sendto(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
        flags: MsgFlags,
        dest: Option<&LinuxSockAddr>,
    ) -> Result<usize, Errno> {
        self.sendto_with_creds(
            vfs,
            thread,
            fd_table,
            fd,
            data,
            flags,
            dest,
            PeerCredentials::default(),
        )
    }

    /// Send `data` on socket `fd` with explicit caller [`PeerCredentials`].
    #[allow(clippy::too_many_arguments)]
    pub fn sendto_with_creds(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
        flags: MsgFlags,
        dest: Option<&LinuxSockAddr>,
        creds: PeerCredentials,
    ) -> Result<usize, Errno> {
        let (_guard, sock, _fd_flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        self.sendto_resolved(vfs, thread, sock, data, flags, dest, creds)
    }

    #[allow(clippy::too_many_arguments)]
    fn sendto_resolved(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        sock: ResolvedSocket,
        data: &[u8],
        flags: MsgFlags,
        dest: Option<&LinuxSockAddr>,
        creds: PeerCredentials,
    ) -> Result<usize, Errno> {
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, .. } => {
                    let (n, actions) =
                        self.stack
                            .tcp_send(TcpSocketId::Control(id), data, self.now_us())?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(n)
                }
                InetSocketKey::TcpConn { handle, .. } => {
                    let (n, actions) =
                        self.stack
                            .tcp_send(TcpSocketId::Conn(handle), data, self.now_us())?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(n)
                }
                InetSocketKey::Udp { id, domain } => {
                    if self.udp_is_wr_shutdown(id) {
                        return Err(Errno::EPIPE);
                    }
                    let dest_sa = match dest {
                        Some(d) => Some(match (domain as u16, d) {
                            (AF_INET6, LinuxSockAddr::Inet(v4, port)) => {
                                SocketAddr::new(IpAddrBytes::to_ipv6_mapped(*v4), *port)
                            }
                            _ => linux_to_inet_addr(domain, d)?,
                        }),
                        None => None,
                    };
                    let (n, actions) = self.stack.udp_sendto(id, data, dest_sa, self.now_us())?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(n)
                }
                InetSocketKey::Icmp { id, domain } => {
                    let dst_ip = match dest {
                        Some(d) => Some(linux_to_inet_addr(domain, d)?.ip),
                        None => None,
                    };
                    if data.len() < ICMP_HDR_LEN {
                        return Err(Errno::EINVAL);
                    }
                    let seq = u16::from_be_bytes([data[6], data[7]]);
                    let payload = &data[ICMP_HDR_LEN..];
                    let (n, actions) =
                        self.stack
                            .icmp_send_echo_opt(id, dst_ip, seq, payload, self.now_us())?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(n)
                }
            },
            ResolvedSocket::Unix(ep) => {
                let udest = match dest {
                    None => None,
                    Some(LinuxSockAddr::Unix(u)) => Some(u),
                    Some(_) => return Err(Errno::EINVAL),
                };
                if let Some(UnixAddr::Pathname(path)) = udest
                    && self.unix.is_dgram(ep)
                {
                    self.validate_unix_pathname_target(vfs, thread, path)?;
                }
                let mut deferred = DeferredActions::new();
                let n = self.unix.sendmsg(
                    ep,
                    data,
                    udest,
                    SendControl::default(),
                    flags,
                    creds,
                    &mut deferred,
                )?;
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                Ok(n)
            }
            ResolvedSocket::Netlink(id) => {
                let nl_dest = match dest {
                    None => None,
                    Some(LinuxSockAddr::Netlink { pid, groups }) => Some(NetlinkAddr {
                        port_id: *pid,
                        groups: *groups,
                    }),
                    Some(_) => return Err(Errno::EINVAL),
                };
                let mut deferred = DeferredActions::new();
                let res = {
                    let mut nl = self.netlink.lock().unwrap();
                    let ifaces = self.stack.iface_table().read().unwrap();
                    nl.sendto(id, data, nl_dest, &ifaces, &mut deferred)
                };
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                res
            }
        }
    }

    /// Receive bytes from socket `fd` along with optional source address and output flags (`recvfrom(2)`).
    pub fn recvfrom(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, Option<LinuxSockAddr>, MsgFlags), Errno> {
        let (_guard, sock, fd_flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        self.recvfrom_resolved(vfs, thread, sock, buf, flags, fd_flags)
    }

    fn recvfrom_resolved(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        sock: ResolvedSocket,
        buf: &mut [u8],
        flags: MsgFlags,
        fd_flags: OpenFlags,
    ) -> Result<(usize, Option<LinuxSockAddr>, MsgFlags), Errno> {
        const MSG_ERRQUEUE_BIT: u32 = 0x2000;
        if (flags.bits() & MSG_ERRQUEUE_BIT) != 0 {
            return match sock {
                ResolvedSocket::Inet(InetSocketKey::Udp { id, domain }) => {
                    let (n, err, out_flags) = self.stack.udp_recv_errqueue(id, buf, flags)?;
                    Ok((n, Some(inet_addr_to_linux(domain, err.dst)), out_flags))
                }
                _ => Err(Errno::EAGAIN),
            };
        }
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, .. } => {
                    let tcp_id = TcpSocketId::Control(id);
                    let peek = flags.contains(MsgFlags::PEEK);
                    let (n, actions) = if flags.contains(MsgFlags::TRUNC) {
                        let mut discard = vec![0u8; buf.len()];
                        self.stack
                            .tcp_recv(tcp_id, &mut discard, peek, self.now_us())?
                    } else {
                        self.stack.tcp_recv(tcp_id, buf, peek, self.now_us())?
                    };
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    // Linux `tcp_recvmsg` does not populate `msg_name` / `src_addr` for stream sockets.
                    Ok((n, None, MsgFlags::EMPTY))
                }
                InetSocketKey::TcpConn { handle, .. } => {
                    let tcp_id = TcpSocketId::Conn(handle);
                    let peek = flags.contains(MsgFlags::PEEK);
                    let (n, actions) = if flags.contains(MsgFlags::TRUNC) {
                        let mut discard = vec![0u8; buf.len()];
                        self.stack
                            .tcp_recv(tcp_id, &mut discard, peek, self.now_us())?
                    } else {
                        self.stack.tcp_recv(tcp_id, buf, peek, self.now_us())?
                    };
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok((n, None, MsgFlags::EMPTY))
                }
                InetSocketKey::Udp { id, domain } => {
                    match self.stack.udp_recvfrom(id, buf, flags) {
                        Ok((n, src, out_flags)) => {
                            Ok((n, Some(inet_addr_to_linux(domain, src)), out_flags))
                        }
                        Err(Errno::EAGAIN)
                            if self.udp_is_rd_shutdown(id)
                                && !fd_flags.contains(OpenFlags::NONBLOCK)
                                && !flags.contains(MsgFlags::DONTWAIT) =>
                        {
                            Ok((0, None, MsgFlags::EMPTY))
                        }
                        Err(e) => Err(e),
                    }
                }
                InetSocketKey::Icmp { id, domain } => {
                    let msg = self
                        .stack
                        .icmp_recv_echo_peek(id, flags.contains(MsgFlags::PEEK))?;
                    let (n, out_flags) = serialize_icmp_reply(&msg, buf, flags);
                    let src = inet_addr_to_linux(domain, SocketAddr::new(msg.src_ip, msg.echo_id));
                    Ok((n, Some(src), out_flags))
                }
            },
            ResolvedSocket::Unix(ep) => {
                let mut deferred = DeferredActions::new();
                let out = self.unix.recvmsg(
                    ep,
                    buf,
                    flags,
                    RecvControlLimit { max_rights: 0 },
                    &mut deferred,
                )?;
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                let src = if out.src_addr.is_unbound() {
                    None
                } else {
                    Some(LinuxSockAddr::Unix(out.src_addr))
                };
                // Linux `af_unix.c` does not emit `MSG_EOR` in `msg_flags` to userspace.
                let out_flags = MsgFlags::from_bits(out.flags.bits() & !MsgFlags::EOR.bits());
                Ok((out.bytes, src, out_flags))
            }
            ResolvedSocket::Netlink(id) => {
                let res = self.netlink.lock().unwrap().recv(id, buf, flags)?;
                Ok((
                    res.bytes,
                    Some(LinuxSockAddr::Netlink {
                        pid: res.src.port_id,
                        groups: res.src.groups,
                    }),
                    res.flags,
                ))
            }
        }
    }

    /// Send data and optional ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) on socket `fd` (`sendmsg(2)`).
    ///
    /// For `AF_UNIX` `SCM_RIGHTS`, pins every guest FD via `fd_table.get_and_pin`, increments
    /// `vfs.file_table().add_inflight`, and rolls back cleanly outside all locks on any error.
    #[allow(clippy::too_many_arguments)]
    pub fn sendmsg(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        data: &[u8],
        dest: Option<&LinuxSockAddr>,
        control: &SendMsgControl,
        flags: MsgFlags,
        caller_creds: PeerCredentials,
    ) -> Result<usize, Errno> {
        let (_guard, sock, _fd_flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;

        let ResolvedSocket::Unix(ep) = sock else {
            if !control.rights_fds.is_empty() || control.creds.is_some() {
                return Err(net_errno::EOPNOTSUPP);
            }
            if let ResolvedSocket::Inet(InetSocketKey::Udp { id, domain }) = sock
                && control.has_ip_overrides()
            {
                if self.udp_is_wr_shutdown(id) {
                    return Err(Errno::EPIPE);
                }
                let dest_sa = match dest {
                    Some(d) => Some(match (domain as u16, d) {
                        (AF_INET6, LinuxSockAddr::Inet(v4, port)) => {
                            SocketAddr::new(IpAddrBytes::to_ipv6_mapped(*v4), *port)
                        }
                        _ => linux_to_inet_addr(domain, d)?,
                    }),
                    None => None,
                };
                let overrides = UdpSendOverrides {
                    ip_ttl: control.ip_ttl,
                    ip_tos: control.ip_tos,
                    ipv6_hoplimit: control.ipv6_hoplimit,
                    ipv6_tclass: control.ipv6_tclass,
                };
                let (n, actions) = self.stack.udp_sendto_with_overrides(
                    id,
                    data,
                    dest_sa,
                    overrides,
                    self.now_us(),
                )?;
                self.execute_deferred(actions, Some(vfs), Some(thread));
                self.maybe_wake_tx();
                return Ok(n);
            }
            return self.sendto_resolved(vfs, thread, sock, data, flags, dest, caller_creds);
        };
        if control.has_ip_overrides() {
            return Err(Errno::EINVAL);
        }

        if control.rights_fds.len() > SCM_MAX_FD {
            return Err(Errno::EINVAL);
        }

        // Validate explicit `SCM_CREDENTIALS` against caller credentials & live tasks
        // (Linux `scm_check_creds` in `net/core/scm.c`).
        if let Some(req_creds) = control.creds {
            self.validate_scm_credentials(thread, caller_creds, req_creds)?;
        }

        let udest = match dest {
            None => None,
            Some(LinuxSockAddr::Unix(u)) => Some(u),
            Some(_) => return Err(Errno::EINVAL),
        };
        if let Some(UnixAddr::Pathname(path)) = udest
            && self.unix.is_dgram(ep)
        {
            self.validate_unix_pathname_target(vfs, thread, path)?;
        }

        // Step 1: Resolve & pin every guest FD in `SCM_RIGHTS`.
        let mut pinned_rights: Vec<PinnedFile> = Vec::with_capacity(control.rights_fds.len());
        for &rfd in &control.rights_fds {
            let Ok(rfd_u32) = u32::try_from(rfd) else {
                for p in pinned_rights {
                    vfs.unpin_file(thread, p);
                }
                return Err(Errno::EBADF);
            };
            match fd_table.get_and_pin(thread, vfs.file_table(), rfd_u32) {
                Ok(p) => pinned_rights.push(p),
                Err(e) => {
                    for p in pinned_rights {
                        vfs.unpin_file(thread, p);
                    }
                    return Err(e);
                }
            }
        }

        // Step 2: Increment `inflight_count` on every `FileDescription` while keeping
        // `pinned_rights` alive across `self.unix.sendmsg` so a concurrent `close` cannot
        // fire `BecameGcCandidate` before the rights land in the target queue.
        let mut inflight_handles: Vec<Handle<FileDescription>> =
            Vec::with_capacity(pinned_rights.len());
        let mut rights_handles: Vec<FdHandle> = Vec::with_capacity(pinned_rights.len());
        let mut add_err = None;
        {
            let pin = thread.pin();
            for p in &pinned_rights {
                let h = p.handle();
                if vfs.file_table().add_inflight(&pin, h) {
                    inflight_handles.push(h);
                    rights_handles.push(FdHandle::foreign(h.index, h.generation));
                } else {
                    add_err = Some(Errno::EBADF);
                    break;
                }
            }
        }
        if let Some(e) = add_err {
            self.release_inflight_file_descs(vfs, thread, inflight_handles);
            for p in pinned_rights {
                vfs.unpin_file(thread, p);
            }
            return Err(e);
        }

        // Step 3: Enqueue message + rights into UnixTable.
        let mut deferred = DeferredActions::new();
        let res = self.unix.sendmsg(
            ep,
            data,
            udest,
            SendControl {
                rights: rights_handles,
                creds: control.creds,
            },
            flags,
            caller_creds,
            &mut deferred,
        );

        match res {
            Ok(n) => {
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                for p in pinned_rights {
                    vfs.unpin_file(thread, p);
                }
                Ok(n)
            }
            Err(e) => {
                self.release_inflight_file_descs(vfs, thread, inflight_handles);
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                for p in pinned_rights {
                    vfs.unpin_file(thread, p);
                }
                Err(e)
            }
        }
    }

    /// Receive data and ancillary data (`SCM_RIGHTS`, `SCM_CREDENTIALS`) from socket `fd` (`recvmsg(2)`).
    ///
    /// Atomically transfers received `SCM_RIGHTS` handles via
    /// `vfs.file_table().transfer_inflight_to_external` (or `try_pin_external` on `MSG_PEEK`)
    /// and installs them into `fd_table` (honoring `MSG_CMSG_CLOEXEC`).
    #[allow(clippy::too_many_arguments)]
    pub fn recvmsg(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        buf: &mut [u8],
        flags: MsgFlags,
        max_rights: usize,
    ) -> Result<RecvMsgOutput, Errno> {
        let (_guard, sock, fd_flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;

        const MSG_ERRQUEUE_BIT: u32 = 0x2000;
        if (flags.bits() & MSG_ERRQUEUE_BIT) != 0 {
            return match sock {
                ResolvedSocket::Inet(InetSocketKey::Udp { id, domain }) => {
                    let (bytes, err, out_flags) = self.stack.udp_recv_errqueue(id, buf, flags)?;
                    let mut cmsg_data = Vec::with_capacity(if err.ip_ver == 4 { 32 } else { 44 });
                    // struct sock_extended_err (16 bytes)
                    cmsg_data.extend_from_slice(&err.ee_errno.to_ne_bytes());
                    cmsg_data.push(err.ee_origin);
                    cmsg_data.push(err.ee_type);
                    cmsg_data.push(err.ee_code);
                    cmsg_data.push(0); // ee_pad
                    cmsg_data.extend_from_slice(&err.ee_info.to_ne_bytes());
                    cmsg_data.extend_from_slice(&err.ee_data.to_ne_bytes());
                    // Followed immediately by offender sockaddr_in (16B) or sockaddr_in6 (28B).
                    let (level, cmsg_type) = if err.ip_ver == 4 {
                        let v4 = err.offender.to_v4().unwrap_or(Ipv4Addr::UNSPECIFIED);
                        cmsg_data.extend_from_slice(&AF_INET.to_ne_bytes());
                        cmsg_data.extend_from_slice(&0u16.to_be_bytes());
                        cmsg_data.extend_from_slice(&v4.octets());
                        cmsg_data.extend_from_slice(&[0u8; 8]);
                        (0i32, 11i32) // SOL_IP, IP_RECVERR
                    } else {
                        let v6 = if err.offender.version == 6 {
                            err.offender.bytes
                        } else {
                            [0u8; 16]
                        };
                        cmsg_data.extend_from_slice(&AF_INET6.to_ne_bytes());
                        cmsg_data.extend_from_slice(&0u16.to_be_bytes());
                        cmsg_data.extend_from_slice(&0u32.to_ne_bytes());
                        cmsg_data.extend_from_slice(&v6);
                        cmsg_data.extend_from_slice(&0u32.to_ne_bytes());
                        (41i32, 25i32) // SOL_IPV6, IPV6_RECVERR
                    };
                    Ok(RecvMsgOutput {
                        bytes,
                        src_addr: Some(inet_addr_to_linux(domain, err.dst)),
                        flags: out_flags,
                        rights_fds: Vec::new(),
                        creds: None,
                        extra_cmsgs: vec![LinuxCmsg::Raw {
                            level,
                            cmsg_type,
                            data: cmsg_data,
                        }],
                    })
                }
                _ => Err(Errno::EAGAIN),
            };
        }

        let ResolvedSocket::Unix(ep) = sock else {
            if let ResolvedSocket::Inet(InetSocketKey::Udp { id, domain }) = sock {
                return match self.stack.udp_recvfrom_with_meta(id, buf, flags) {
                    Ok((bytes, src, out_flags, meta)) => {
                        let dst = meta.orig_dst;
                        let o = meta.opts;
                        let mut extra_cmsgs = Vec::new();
                        if o.timestamp {
                            let tv_sec = (meta.rx_timestamp_us / 1_000_000) as i64;
                            let tv_usec = (meta.rx_timestamp_us % 1_000_000) as i64;
                            let mut data = Vec::with_capacity(16);
                            data.extend_from_slice(&tv_sec.to_ne_bytes());
                            data.extend_from_slice(&tv_usec.to_ne_bytes());
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 1,      // SOL_SOCKET
                                cmsg_type: 29, // SO_TIMESTAMP
                                data,
                            });
                        }
                        if o.ip_pktinfo
                            && meta.ip_ver == 4
                            && let Some(v4) = dst.ip.to_v4()
                        {
                            let ifindex: i32 = if v4.is_loopback() { 1 } else { 2 };
                            let mut data = Vec::with_capacity(12);
                            data.extend_from_slice(&ifindex.to_ne_bytes());
                            data.extend_from_slice(&v4.octets());
                            data.extend_from_slice(&v4.octets());
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 0,     // IPPROTO_IP
                                cmsg_type: 8, // IP_PKTINFO
                                data,
                            });
                        }
                        if o.ip_recvttl && meta.ip_ver == 4 {
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 0,     // IPPROTO_IP
                                cmsg_type: 2, // IP_TTL
                                data: i32::from(meta.ttl).to_ne_bytes().to_vec(),
                            });
                        }
                        if o.ip_recvtos && meta.ip_ver == 4 {
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 0,     // IPPROTO_IP
                                cmsg_type: 1, // IP_TOS (1-byte u8 on Linux)
                                data: vec![meta.tos],
                            });
                        }
                        if o.ipv6_recvpktinfo && domain == AF_INET6 as u8 {
                            let ip6_bytes = if dst.ip.version == 6 {
                                dst.ip.bytes
                            } else {
                                IpAddrBytes::to_ipv6_mapped(
                                    dst.ip.to_v4().unwrap_or(Ipv4Addr::UNSPECIFIED),
                                )
                                .bytes
                            };
                            let ifindex: u32 = if dst.ip.is_loopback()
                                || dst.ip.to_v4_mapped().is_some_and(|v4| v4.is_loopback())
                            {
                                1
                            } else {
                                2
                            };
                            let mut data = Vec::with_capacity(20);
                            data.extend_from_slice(&ip6_bytes);
                            data.extend_from_slice(&ifindex.to_le_bytes());
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 41,     // IPPROTO_IPV6
                                cmsg_type: 50, // IPV6_PKTINFO
                                data,
                            });
                        }
                        if o.ipv6_recvhoplimit && meta.ip_ver == 6 && domain == AF_INET6 as u8 {
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 41,     // IPPROTO_IPV6
                                cmsg_type: 52, // IPV6_HOPLIMIT
                                data: i32::from(meta.ttl).to_ne_bytes().to_vec(),
                            });
                        }
                        if o.ipv6_recvtclass && meta.ip_ver == 6 && domain == AF_INET6 as u8 {
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 41,     // IPPROTO_IPV6
                                cmsg_type: 67, // IPV6_TCLASS
                                data: i32::from(meta.tos).to_ne_bytes().to_vec(),
                            });
                        }
                        if o.ipv6_recvorigdstaddr && domain == AF_INET6 as u8 {
                            let (data, _) =
                                encode_sockaddr(&inet_addr_to_linux(AF_INET6 as u8, dst), 28);
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 41,     // IPPROTO_IPV6
                                cmsg_type: 74, // IPV6_ORIGDSTADDR
                                data,
                            });
                        }
                        if o.ip_recvorigdstaddr
                            && meta.ip_ver == 4
                            && let Some(v4) = dst.ip.to_v4()
                        {
                            let (data, _) = encode_sockaddr(&LinuxSockAddr::Inet(v4, dst.port), 16);
                            extra_cmsgs.push(LinuxCmsg::Raw {
                                level: 0,      // IPPROTO_IP
                                cmsg_type: 20, // IP_ORIGDSTADDR
                                data,
                            });
                        }
                        Ok(RecvMsgOutput {
                            bytes,
                            flags: out_flags,
                            src_addr: Some(inet_addr_to_linux(domain, src)),
                            rights_fds: Vec::new(),
                            creds: None,
                            extra_cmsgs,
                        })
                    }
                    Err(Errno::EAGAIN)
                        if self.udp_is_rd_shutdown(id)
                            && !fd_flags.contains(OpenFlags::NONBLOCK)
                            && !flags.contains(MsgFlags::DONTWAIT) =>
                    {
                        Ok(RecvMsgOutput {
                            bytes: 0,
                            flags: MsgFlags::EMPTY,
                            src_addr: None,
                            rights_fds: Vec::new(),
                            creds: None,
                            extra_cmsgs: Vec::new(),
                        })
                    }
                    Err(e) => Err(e),
                };
            }
            if let ResolvedSocket::Inet(InetSocketKey::Icmp { id, domain }) = sock {
                let msg = self
                    .stack
                    .icmp_recv_echo_peek(id, flags.contains(MsgFlags::PEEK))?;
                let (bytes, out_flags) = serialize_icmp_reply(&msg, buf, flags);
                let mut extra_cmsgs = Vec::new();
                if let Ok(o) = self.stack.icmp_socket_options(id) {
                    if o.ip_pktinfo
                        && msg.dst_ip.version == 4
                        && let Some(v4) = msg.dst_ip.to_v4()
                    {
                        let ifindex: i32 = if msg.ifindex != 0 {
                            msg.ifindex as i32
                        } else if v4.is_loopback() {
                            1
                        } else {
                            2
                        };
                        let mut data = Vec::with_capacity(12);
                        data.extend_from_slice(&ifindex.to_ne_bytes());
                        data.extend_from_slice(&v4.octets());
                        data.extend_from_slice(&v4.octets());
                        extra_cmsgs.push(LinuxCmsg::Raw {
                            level: 0,     // IPPROTO_IP
                            cmsg_type: 8, // IP_PKTINFO
                            data,
                        });
                    }
                    if o.ip_recvttl && msg.dst_ip.version == 4 {
                        extra_cmsgs.push(LinuxCmsg::Raw {
                            level: 0,     // IPPROTO_IP
                            cmsg_type: 2, // IP_TTL
                            data: i32::from(msg.ttl).to_ne_bytes().to_vec(),
                        });
                    }
                    if o.ip_recvtos && msg.dst_ip.version == 4 {
                        extra_cmsgs.push(LinuxCmsg::Raw {
                            level: 0,     // IPPROTO_IP
                            cmsg_type: 1, // IP_TOS (1-byte u8)
                            data: vec![msg.tos],
                        });
                    }
                    if o.ipv6_recvpktinfo && domain == AF_INET6 as u8 {
                        let ifindex: u32 = if msg.ifindex != 0 {
                            msg.ifindex
                        } else if msg.dst_ip.is_loopback() {
                            1
                        } else {
                            2
                        };
                        let mut data = Vec::with_capacity(20);
                        data.extend_from_slice(&msg.dst_ip.bytes);
                        data.extend_from_slice(&ifindex.to_ne_bytes());
                        extra_cmsgs.push(LinuxCmsg::Raw {
                            level: 41,     // IPPROTO_IPV6
                            cmsg_type: 50, // IPV6_PKTINFO
                            data,
                        });
                    }
                    if o.ipv6_recvhoplimit && domain == AF_INET6 as u8 {
                        extra_cmsgs.push(LinuxCmsg::Raw {
                            level: 41,     // IPPROTO_IPV6
                            cmsg_type: 52, // IPV6_HOPLIMIT
                            data: i32::from(msg.ttl).to_ne_bytes().to_vec(),
                        });
                    }
                    if o.ipv6_recvtclass && domain == AF_INET6 as u8 {
                        extra_cmsgs.push(LinuxCmsg::Raw {
                            level: 41,     // IPPROTO_IPV6
                            cmsg_type: 67, // IPV6_TCLASS
                            data: i32::from(msg.tos).to_ne_bytes().to_vec(),
                        });
                    }
                }
                return Ok(RecvMsgOutput {
                    bytes,
                    flags: out_flags,
                    src_addr: Some(inet_addr_to_linux(domain, SocketAddr::new(msg.src_ip, 0))),
                    rights_fds: Vec::new(),
                    creds: None,
                    extra_cmsgs,
                });
            }
            let tcp_id = match &sock {
                ResolvedSocket::Inet(InetSocketKey::TcpControl { id, .. }) => {
                    Some(TcpSocketId::Control(*id))
                }
                ResolvedSocket::Inet(InetSocketKey::TcpConn { handle, .. }) => {
                    Some(TcpSocketId::Conn(*handle))
                }
                _ => None,
            };
            let netlink_id = match &sock {
                ResolvedSocket::Netlink(id) => Some(*id),
                _ => None,
            };
            let (bytes, src_addr, out_flags) =
                self.recvfrom_resolved(vfs, thread, sock, buf, flags, fd_flags)?;
            let creds = if let Some(nl_id) = netlink_id
                && self.netlink.lock().unwrap().passcred_enabled(nl_id)
            {
                Some(PeerCredentials {
                    pid: 0,
                    uid: 0,
                    gid: 0,
                })
            } else {
                None
            };
            let mut extra_cmsgs = Vec::new();
            if let Some(tcp_id) = tcp_id {
                // Linux orders `SOL_SOCKET / SO_TIMESTAMP` ahead of `SOL_TCP / TCP_CM_INQ`.
                if bytes > 0 && self.stack.tcp_timestamp_enabled(tcp_id) {
                    let now_ns = rvisor_kernel_core::try_host().map_or(0, |h| h.realtime_nanos());
                    let now_us = (now_ns / 1_000).max(self.now_us()).max(1);
                    let tv_sec = (now_us / 1_000_000) as i64;
                    let tv_usec = (now_us % 1_000_000) as i64;
                    let mut data = Vec::with_capacity(16);
                    data.extend_from_slice(&tv_sec.to_ne_bytes());
                    data.extend_from_slice(&tv_usec.to_ne_bytes());
                    extra_cmsgs.push(LinuxCmsg::Raw {
                        level: 1,      // SOL_SOCKET
                        cmsg_type: 29, // SO_TIMESTAMP
                        data,
                    });
                }
                if self.stack.tcp_inq_enabled(tcp_id) {
                    let unread = self.stack.tcp_unread_bytes(tcp_id).unwrap_or(0);
                    let inq = unread.min(i32::MAX as usize) as i32;
                    extra_cmsgs.push(LinuxCmsg::Raw {
                        level: 6,      // IPPROTO_TCP
                        cmsg_type: 36, // TCP_CM_INQ
                        data: inq.to_ne_bytes().to_vec(),
                    });
                }
            }
            return Ok(RecvMsgOutput {
                bytes,
                flags: out_flags,
                src_addr,
                rights_fds: Vec::new(),
                creds,
                extra_cmsgs,
            });
        };

        let mut deferred = DeferredActions::new();
        let out = self.unix.recvmsg_taking_rights(
            ep,
            buf,
            flags,
            RecvControlLimit {
                max_rights: max_rights.min(SCM_MAX_FD),
            },
            &mut deferred,
            |fd_h, peek| {
                let file_h = Handle::<FileDescription>::from_raw_parts(fd_h.index, fd_h.generation);
                let pin = thread.pin();
                if peek {
                    vfs.file_table().try_pin_external(&pin, file_h)
                } else {
                    vfs.file_table().transfer_inflight_to_external(&pin, file_h)
                }
            },
        )?;

        let cloexec = flags.contains(MsgFlags::CMSG_CLOEXEC);
        // Linux `af_unix.c` does not emit `MSG_EOR` in `msg_flags` to userspace.
        let mut out_flags = MsgFlags::from_bits(out.flags.bits() & !MsgFlags::EOR.bits());
        let mut installed_fds = Vec::with_capacity(out.rights.len());

        for fd_h in out.rights {
            let file_h = Handle::<FileDescription>::from_raw_parts(fd_h.index, fd_h.generation);
            match fd_table.alloc_fd(file_h, cloexec) {
                Ok(new_fd) => installed_fds.push(new_fd as i32),
                Err(_) => {
                    vfs.unpin_file(thread, PinnedFile(file_h));
                    out_flags |= MsgFlags::CTRUNC;
                }
            }
        }

        self.execute_deferred(deferred, Some(vfs), Some(thread));

        let src_addr = if out.src_addr.is_unbound() {
            None
        } else {
            Some(LinuxSockAddr::Unix(out.src_addr))
        };

        Ok(RecvMsgOutput {
            bytes: out.bytes,
            flags: out_flags,
            src_addr,
            rights_fds: installed_fds,
            creds: out.creds,
            extra_cmsgs: Vec::new(),
        })
    }

    /// Shut down read, write, or both halves of socket `fd` (`shutdown(2)`).
    pub fn shutdown(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        how: ShutdownHow,
    ) -> Result<(), Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, .. } => {
                    let actions = self.stack.tcp_shutdown(
                        TcpSocketId::Control(id),
                        how.shuts_read(),
                        how.shuts_write(),
                        self.now_us(),
                    )?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(())
                }
                InetSocketKey::TcpConn { handle, .. } => {
                    let actions = self.stack.tcp_shutdown(
                        TcpSocketId::Conn(handle),
                        how.shuts_read(),
                        how.shuts_write(),
                        self.now_us(),
                    )?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(())
                }
                InetSocketKey::Udp { id, .. } => {
                    let _ = self.stack.udp_getpeername(id)?;
                    let (rd, wr) = {
                        let mut map = self.udp_shutdown.write().unwrap();
                        let entry = map.entry(id).or_insert((false, false));
                        entry.0 |= how.shuts_read();
                        entry.1 |= how.shuts_write();
                        *entry
                    };
                    let mut wake = Readiness::EMPTY;
                    if how.shuts_read() {
                        wake |= Readiness::IN | Readiness::RDHUP;
                    }
                    if how.shuts_write() {
                        wake |= Readiness::OUT;
                    }
                    if rd && wr {
                        wake |= Readiness::HUP;
                    }
                    if !wake.is_empty() {
                        let mut deferred = DeferredActions::new();
                        deferred.push_wake(id.wait_token(), wake);
                        self.execute_deferred(deferred, Some(vfs), Some(thread));
                    }
                    Ok(())
                }
                InetSocketKey::Icmp { .. } => Err(net_errno::ENOTCONN),
            },
            ResolvedSocket::Unix(ep) => {
                let mut deferred = DeferredActions::new();
                self.unix.shutdown(ep, how, &mut deferred)?;
                self.execute_deferred(deferred, Some(vfs), Some(thread));
                Ok(())
            }
            ResolvedSocket::Netlink(_) => Ok(()),
        }
    }

    /// Apply a socket option on socket `fd` (`setsockopt(2)`).
    #[allow(clippy::too_many_arguments)]
    pub fn setsockopt(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, .. } => {
                    let actions = self.stack.tcp_setsockopt(
                        TcpSocketId::Control(id),
                        level,
                        optname,
                        val,
                        self.now_us(),
                    )?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(())
                }
                InetSocketKey::TcpConn { handle, .. } => {
                    let actions = self.stack.tcp_setsockopt(
                        TcpSocketId::Conn(handle),
                        level,
                        optname,
                        val,
                        self.now_us(),
                    )?;
                    self.execute_deferred(actions, Some(vfs), Some(thread));
                    self.maybe_wake_tx();
                    Ok(())
                }
                InetSocketKey::Udp { id, .. } => self.stack.udp_setsockopt(id, level, optname, val),
                InetSocketKey::Icmp { id, .. } => {
                    self.stack.icmp_setsockopt(id, level, optname, val)
                }
            },
            ResolvedSocket::Unix(ep) => self.unix.setsockopt(ep, level, optname, val),
            ResolvedSocket::Netlink(id) => self
                .netlink
                .lock()
                .unwrap()
                .setsockopt(id, level, optname, val),
        }
    }

    /// Query a socket option on socket `fd` (`getsockopt(2)`).
    #[allow(clippy::too_many_arguments)]
    pub fn getsockopt(
        &self,
        vfs: &Vfs,
        thread: &RegisteredThread,
        fd_table: &FdTable,
        fd: u32,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        let (_guard, sock, _flags) = Self::resolve_fd(vfs, thread, fd_table, fd)?;
        match sock {
            ResolvedSocket::Inet(key) => match key {
                InetSocketKey::TcpControl { id, .. } => self.stack.tcp_getsockopt(
                    TcpSocketId::Control(id),
                    level,
                    optname,
                    out,
                    self.now_us(),
                ),
                InetSocketKey::TcpConn { handle, .. } => self.stack.tcp_getsockopt(
                    TcpSocketId::Conn(handle),
                    level,
                    optname,
                    out,
                    self.now_us(),
                ),
                InetSocketKey::Udp { id, .. } => self.stack.udp_getsockopt(id, level, optname, out),
                InetSocketKey::Icmp { id, .. } => {
                    self.stack.icmp_getsockopt(id, level, optname, out)
                }
            },
            ResolvedSocket::Unix(ep) => self.unix.getsockopt(ep, level, optname, out),
            ResolvedSocket::Netlink(id) => self
                .netlink
                .lock()
                .unwrap()
                .getsockopt(id, level, optname, out),
        }
    }

    /// Handle standard Linux `struct ifreq` (40-byte) interface queries (`SIOCGIFINDEX`,
    /// `SIOCGIFFLAGS`, `SIOCGIFADDR`, `SIOCGIFNETMASK`, `SIOCGIFMTU`, `SIOCGIFHWADDR`).
    pub fn socket_ifreq_ioctl(&self, cmd: u64, ifreq: &mut [u8; IFREQ_LEN]) -> Result<(), Errno> {
        let name_end = ifreq[..IFNAMSIZ]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(IFNAMSIZ);
        let name = core::str::from_utf8(&ifreq[..name_end]).map_err(|_| Errno::EINVAL)?;

        let tbl = self.stack.iface_table().read().unwrap();
        let iface = tbl.get_by_name(name).ok_or(Errno::ENODEV)?;

        // Clear the 24-byte union payload before populating the requested field.
        ifreq[IFNAMSIZ..].fill(0);

        match cmd {
            SIOCGIFINDEX => {
                ifreq[16..20].copy_from_slice(&(iface.index as i32).to_le_bytes());
                Ok(())
            }
            SIOCGIFFLAGS => {
                ifreq[16..18].copy_from_slice(&(iface.flags as u16).to_le_bytes());
                Ok(())
            }
            SIOCGIFMTU => {
                ifreq[16..20].copy_from_slice(&(iface.mtu as i32).to_le_bytes());
                Ok(())
            }
            SIOCGIFADDR => {
                let v4 = iface
                    .addrs
                    .iter()
                    .find_map(|a| match a.addr {
                        IpAddr::V4(ip) => Some(ip),
                        IpAddr::V6(_) => None,
                    })
                    .ok_or(net_errno::EADDRNOTAVAIL)?;
                let (encoded, _) = encode_sockaddr(&LinuxSockAddr::Inet(v4, 0), 16);
                ifreq[16..32].copy_from_slice(&encoded);
                Ok(())
            }
            SIOCGIFNETMASK => {
                let prefix_len = iface
                    .addrs
                    .iter()
                    .find_map(|a| match a.addr {
                        IpAddr::V4(_) => Some(a.prefix_len),
                        IpAddr::V6(_) => None,
                    })
                    .ok_or(net_errno::EADDRNOTAVAIL)?;
                let mask_bits: u32 = if prefix_len == 0 {
                    0
                } else if prefix_len >= 32 {
                    u32::MAX
                } else {
                    !0u32 << (32 - prefix_len)
                };
                let mask = Ipv4Addr::from(mask_bits);
                let (encoded, _) = encode_sockaddr(&LinuxSockAddr::Inet(mask, 0), 16);
                ifreq[16..32].copy_from_slice(&encoded);
                Ok(())
            }
            SIOCGIFHWADDR => {
                ifreq[16..18].copy_from_slice(&iface.arp_type.to_le_bytes());
                ifreq[18..24].copy_from_slice(&iface.mac);
                Ok(())
            }
            _ => Err(Errno::ENOTTY),
        }
    }

    // ------------------------------------------------------------------------
    // Internal helpers invoked by `FileOps` implementations
    // ------------------------------------------------------------------------

    fn apply_fionbio(&self, ctx: &FileOpContext<'_>, arg: u64) -> Result<u64, Errno> {
        let upgraded = self.vfs.read().unwrap().as_ref().and_then(Weak::upgrade);
        let Some(vfs) = upgraded else {
            return Err(Errno::ENOTTY);
        };
        let next_flags = if arg != 0 {
            ctx.flags | OpenFlags::NONBLOCK
        } else {
            OpenFlags::from_bits(ctx.flags.bits() & !O_NONBLOCK)
        };
        let pin = ctx.thread.pin();
        vfs.file_table()
            .set_status_flags(&pin, ctx.file, next_flags)?;
        Ok(0)
    }

    fn socket_stat(&self, ctx: &FileOpContext<'_>) -> Stat {
        let now_ns = rvisor_kernel_core::try_host().map_or(0, |h| h.realtime_nanos());
        Stat {
            dev: 0,
            ino: ctx.file.to_u64().max(1),
            mode: S_IFSOCK | 0o777,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: now_ns,
            mtime_ns: now_ns,
            ctime_ns: now_ns,
        }
    }
}

// ============================================================================
// `FileOps` Implementations: `INET_SOCKET`, `UNIX_SOCKET`, `NETLINK_SOCKET`
// ============================================================================

struct InetSocketFileOps {
    net: Arc<NetSubsystem>,
}

impl FileOps for InetSocketFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let key = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux)?;
        match key {
            InetSocketKey::TcpControl { id, .. } => {
                let (n, actions) = self.net.stack.tcp_recv(
                    TcpSocketId::Control(id),
                    buf,
                    false,
                    self.net.now_us(),
                )?;
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                Ok(n)
            }
            InetSocketKey::TcpConn { handle, .. } => {
                let (n, actions) = self.net.stack.tcp_recv(
                    TcpSocketId::Conn(handle),
                    buf,
                    false,
                    self.net.now_us(),
                )?;
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                Ok(n)
            }
            InetSocketKey::Udp { id, .. } => {
                match self.net.stack.udp_recvfrom(id, buf, MsgFlags::EMPTY) {
                    Ok((n, _, _)) => Ok(n),
                    Err(Errno::EAGAIN)
                        if self.net.udp_is_rd_shutdown(id)
                            && !ctx.flags.contains(OpenFlags::NONBLOCK) =>
                    {
                        Ok(0)
                    }
                    Err(e) => Err(e),
                }
            }
            InetSocketKey::Icmp { id, .. } => {
                let msg = self.net.stack.icmp_recv_echo(id)?;
                let (n, _) = serialize_icmp_reply(&msg, buf, MsgFlags::EMPTY);
                Ok(n)
            }
        }
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        let key = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux)?;
        match key {
            InetSocketKey::TcpControl { id, .. } => {
                let (n, actions) =
                    self.net
                        .stack
                        .tcp_send(TcpSocketId::Control(id), data, self.net.now_us())?;
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                Ok(n)
            }
            InetSocketKey::TcpConn { handle, .. } => {
                let (n, actions) =
                    self.net
                        .stack
                        .tcp_send(TcpSocketId::Conn(handle), data, self.net.now_us())?;
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                Ok(n)
            }
            InetSocketKey::Udp { id, .. } => {
                if self.net.udp_is_wr_shutdown(id) {
                    return Err(Errno::EPIPE);
                }
                let (n, actions) = self
                    .net
                    .stack
                    .udp_sendto(id, data, None, self.net.now_us())?;
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                Ok(n)
            }
            InetSocketKey::Icmp { id, .. } => {
                if data.len() < ICMP_HDR_LEN {
                    return Err(Errno::EINVAL);
                }
                let seq = u16::from_be_bytes([data[6], data[7]]);
                let payload = &data[ICMP_HDR_LEN..];
                let (n, actions) =
                    self.net
                        .stack
                        .icmp_send_echo_opt(id, None, seq, payload, self.net.now_us())?;
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                Ok(n)
            }
        }
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        let Ok(key) = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux) else {
            return PollEvents::NVAL;
        };
        let r = match key {
            InetSocketKey::TcpControl { id, .. } => {
                self.net.stack.tcp_poll_readiness(TcpSocketId::Control(id))
            }
            InetSocketKey::TcpConn { handle, .. } => {
                self.net.stack.tcp_poll_readiness(TcpSocketId::Conn(handle))
            }
            InetSocketKey::Udp { id, .. } => {
                let mut r = self.net.stack.udp_poll_readiness(id);
                let (rd, wr) = self.net.udp_shutdown_flags(id);
                if rd {
                    r |= Readiness::IN | Readiness::RDHUP;
                }
                if rd && wr {
                    r |= Readiness::HUP;
                }
                r
            }
            InetSocketKey::Icmp { id, .. } => self.net.stack.icmp_poll_readiness(id),
        };
        readiness_to_poll_events(r)
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        match cmd {
            FIONREAD => {
                let key = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux)?;
                let n = match key {
                    InetSocketKey::TcpControl { id, .. } => {
                        self.net.stack.tcp_unread_bytes(TcpSocketId::Control(id))?
                    }
                    InetSocketKey::TcpConn { handle, .. } => {
                        self.net.stack.tcp_unread_bytes(TcpSocketId::Conn(handle))?
                    }
                    InetSocketKey::Udp { id, .. } => self.net.stack.udp_unread_bytes(id)?,
                    InetSocketKey::Icmp { id, .. } => self.net.stack.icmp_unread_bytes(id)?,
                };
                Ok(n as u64)
            }
            FIONBIO => self.net.apply_fionbio(ctx, arg),
            0x8906 /* SIOCGSTAMP_OLD */ => {
                let key = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux)?;
                match key {
                    InetSocketKey::Udp { id, .. } => {
                        if self.net.stack.udp_last_rx_timestamp_us(id)?.is_none() {
                            return Err(Errno::ENOENT);
                        }
                        // Non-empty timestamp requires `GuestMemoryIo` copy-out; handled in
                        // `ioctl_with_memory` once `Vfs::ioctl_with_memory` dispatches socket kinds.
                        Err(Errno::ENOTTY)
                    }
                    _ => Err(Errno::ENOENT),
                }
            }
            _ => Err(Errno::ENOTTY),
        }
    }

    fn ioctl_with_memory(
        &self,
        ctx: &IoctlFileContext<'_>,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        const SIOCGSTAMP_OLD: u64 = 0x8906;
        const SIOCGIFNAME: u64 = 0x8910;
        const SIOCGIFTXQLEN: u64 = 0x8942;
        const SIOCETHTOOL: u64 = 0x8946;
        const ETHTOOL_GET_TS_INFO: u32 = 0x0000_0029;
        match cmd {
            SIOCGSTAMP_OLD => {
                let key = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux)?;
                match key {
                    InetSocketKey::Udp { id, .. } => {
                        let Some(ts_us) = self.net.stack.udp_last_rx_timestamp_us(id)? else {
                            return Err(Errno::ENOENT);
                        };
                        let tv_sec = (ts_us / 1_000_000) as i64;
                        let tv_usec = (ts_us % 1_000_000) as i64;
                        let mut buf = [0u8; 16];
                        buf[..8].copy_from_slice(&tv_sec.to_ne_bytes());
                        buf[8..16].copy_from_slice(&tv_usec.to_ne_bytes());
                        mem.copy_out(arg, &buf)?;
                        Ok(0)
                    }
                    _ => Err(Errno::ENOENT),
                }
            }
            SIOCGIFNAME => {
                let mut ifreq = [0u8; IFREQ_LEN];
                mem.copy_in(arg, &mut ifreq)?;
                let ifindex = i32::from_ne_bytes(ifreq[16..20].try_into().unwrap());
                let idx = u32::try_from(ifindex).map_err(|_| Errno::ENODEV)?;
                let tbl = self.net.stack.iface_table().read().unwrap();
                let iface = tbl.get_by_index(idx).ok_or(Errno::ENODEV)?;
                ifreq[..IFNAMSIZ].fill(0);
                let name_bytes = iface.name.as_bytes();
                let copy_len = name_bytes.len().min(IFNAMSIZ - 1);
                ifreq[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
                mem.copy_out(arg, &ifreq)?;
                Ok(0)
            }
            SIOCGIFTXQLEN => {
                let mut ifreq = [0u8; IFREQ_LEN];
                mem.copy_in(arg, &mut ifreq)?;
                let name_end = ifreq[..IFNAMSIZ]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(IFNAMSIZ);
                let name = core::str::from_utf8(&ifreq[..name_end]).map_err(|_| Errno::EINVAL)?;
                let tbl = self.net.stack.iface_table().read().unwrap();
                let _iface = tbl.get_by_name(name).ok_or(Errno::ENODEV)?;
                ifreq[16..20].copy_from_slice(&1000i32.to_ne_bytes());
                mem.copy_out(arg, &ifreq)?;
                Ok(0)
            }
            SIOCETHTOOL => {
                let mut ifreq = [0u8; IFREQ_LEN];
                mem.copy_in(arg, &mut ifreq)?;
                let name_end = ifreq[..IFNAMSIZ]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(IFNAMSIZ);
                let name = core::str::from_utf8(&ifreq[..name_end]).map_err(|_| Errno::EINVAL)?;
                let tbl = self.net.stack.iface_table().read().unwrap();
                let _iface = tbl.get_by_name(name).ok_or(Errno::ENODEV)?;
                drop(tbl);
                let data_ptr = u64::from_ne_bytes(ifreq[16..24].try_into().unwrap());
                if data_ptr == 0 {
                    return Err(Errno::EFAULT);
                }
                let mut cmd_buf = [0u8; 4];
                mem.copy_in(data_ptr, &mut cmd_buf)?;
                let ethtool_cmd = u32::from_ne_bytes(cmd_buf);
                if ethtool_cmd != ETHTOOL_GET_TS_INFO {
                    return Err(net_errno::EOPNOTSUPP);
                }
                // `struct ethtool_ts_info` (44 bytes on Linux: 11 x 4-byte fields):
                // cmd (u32), so_timestamping (u32), phc_index (i32), tx_types (u32),
                // tx_reserved[3] (12), rx_filters (u32), rx_reserved[3] (12).
                let mut tsi = [0u8; 44];
                tsi[0..4].copy_from_slice(&ETHTOOL_GET_TS_INFO.to_ne_bytes());
                // SOF_TIMESTAMPING_SOFTWARE | RX_SOFTWARE | TX_SOFTWARE
                tsi[4..8].copy_from_slice(&0x1au32.to_ne_bytes());
                tsi[8..12].copy_from_slice(&(-1i32).to_ne_bytes());
                mem.copy_out(data_ptr, &tsi)?;
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }

    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        Ok(())
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        let Ok(key) = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux) else {
            return;
        };
        let wt = key.wait_token();
        match key {
            InetSocketKey::TcpControl { id, .. } => {
                self.net.connect_in_progress.write().unwrap().remove(&id);
                let tcp_id = TcpSocketId::Control(id);
                let promoted = self.net.stack.tcp_engine().resolve_conn(tcp_id);
                let actions = self
                    .net
                    .stack
                    .tcp_close(tcp_id, self.net.now_us())
                    .unwrap_or_default();
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                if let Some(h) = promoted {
                    self.net
                        .promoted_tokens
                        .write()
                        .unwrap()
                        .remove(&h.wait_token());
                    self.net
                        .waiters
                        .write()
                        .unwrap()
                        .remove_token(h.wait_token());
                    self.net.destroy_wait_queue(h.wait_token(), ctx.thread);
                }
                self.net.waiters.write().unwrap().remove_token(wt);
                self.net.destroy_wait_queue(wt, ctx.thread);
            }
            InetSocketKey::TcpConn { handle, .. } => {
                let actions = self
                    .net
                    .stack
                    .tcp_close(TcpSocketId::Conn(handle), self.net.now_us())
                    .unwrap_or_default();
                self.net.execute_deferred(actions, None, Some(ctx.thread));
                self.net.maybe_wake_tx();
                self.net.waiters.write().unwrap().remove_token(wt);
                self.net.destroy_wait_queue(wt, ctx.thread);
            }
            InetSocketKey::Udp { id, .. } => {
                self.net.udp_shutdown.write().unwrap().remove(&id);
                let _ = self.net.stack.udp_close(id);
                self.net.waiters.write().unwrap().remove_token(wt);
                self.net.destroy_wait_queue(wt, ctx.thread);
            }
            InetSocketKey::Icmp { id, .. } => {
                let _ = self.net.stack.icmp_close(id);
                self.net.waiters.write().unwrap().remove_token(wt);
                self.net.destroy_wait_queue(wt, ctx.thread);
            }
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(self.net.socket_stat(ctx))
    }

    fn register_waiter(
        &self,
        ctx: &FileOpContext<'_>,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        let key = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux)?;
        Ok(self.net.register_waiter_token(key.wait_token(), listener))
    }

    fn unregister_waiter(&self, _ctx: &FileOpContext<'_>, token: u64) {
        self.net.unregister_waiter_id(token);
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        let Ok(key) = InetSocketKey::decode(ctx.backend_id, ctx.backend_aux) else {
            return Vec::new();
        };
        self.net
            .get_or_create_wait_queue(key.wait_token(), ctx.thread)
            .into_iter()
            .collect()
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}

struct UnixGcCandidateHook {
    net: Arc<NetSubsystem>,
}

impl GcCandidateHook for UnixGcCandidateHook {
    fn on_gc_candidate(&self, thread: &RegisteredThread, file: Handle<FileDescription>) {
        let Some(vfs) = self
            .net
            .vfs
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
        else {
            return;
        };
        let _ = self.net.maybe_collect_for_candidate(&vfs, thread, file);
    }
}

struct UnixSocketFileOps {
    net: Arc<NetSubsystem>,
}

impl FileOps for UnixSocketFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let ep = decode_unix_endpoint(ctx.backend_id);
        let mut deferred = DeferredActions::new();
        let out = self.net.unix.recvmsg(
            ep,
            buf,
            MsgFlags::EMPTY,
            RecvControlLimit { max_rights: 0 },
            &mut deferred,
        )?;
        self.net.execute_deferred(deferred, None, Some(ctx.thread));
        Ok(out.bytes)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        let ep = decode_unix_endpoint(ctx.backend_id);
        let mut deferred = DeferredActions::new();
        let n = self.net.unix.send(
            ep,
            data,
            MsgFlags::EMPTY,
            PeerCredentials::default(),
            &mut deferred,
        )?;
        self.net.execute_deferred(deferred, None, Some(ctx.thread));
        Ok(n)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        let ep = decode_unix_endpoint(ctx.backend_id);
        self.net
            .unix
            .poll_readiness(ep)
            .map(readiness_to_poll_events)
            .unwrap_or(PollEvents::NVAL)
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        match cmd {
            FIONREAD => {
                let ep = decode_unix_endpoint(ctx.backend_id);
                Ok(self.net.unix.unread_bytes(ep)? as u64)
            }
            TIOCOUTQ => {
                let ep = decode_unix_endpoint(ctx.backend_id);
                Ok(self.net.unix.outq_bytes(ep)? as u64)
            }
            FIONBIO => self.net.apply_fionbio(ctx, arg),
            _ => Err(Errno::ENOTTY),
        }
    }

    fn ioctl_with_memory(
        &self,
        ctx: &IoctlFileContext<'_>,
        cmd: u64,
        arg: u64,
        mem: &dyn GuestMemoryIo,
    ) -> Result<u64, Errno> {
        match cmd {
            TIOCOUTQ => {
                let ep = decode_unix_endpoint(ctx.backend_id);
                let n = self.net.unix.outq_bytes(ep)?.min(i32::MAX as usize) as i32;
                mem.copy_out(arg, &n.to_ne_bytes())?;
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }

    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        Ok(())
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        let ep = decode_unix_endpoint(ctx.backend_id);
        let mut deferred = DeferredActions::new();
        let _ = self.net.unix.close(ep, &mut deferred);
        self.net.execute_deferred(deferred, None, Some(ctx.thread));
        self.net
            .waiters
            .write()
            .unwrap()
            .remove_token(ep.wait_token());
        self.net.destroy_wait_queue(ep.wait_token(), ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(self.net.socket_stat(ctx))
    }

    fn register_waiter(
        &self,
        ctx: &FileOpContext<'_>,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        let ep = decode_unix_endpoint(ctx.backend_id);
        Ok(self.net.register_waiter_token(ep.wait_token(), listener))
    }

    fn unregister_waiter(&self, _ctx: &FileOpContext<'_>, token: u64) {
        self.net.unregister_waiter_id(token);
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        let ep = decode_unix_endpoint(ctx.backend_id);
        self.net
            .get_or_create_wait_queue(ep.wait_token(), ctx.thread)
            .into_iter()
            .collect()
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }

    fn snapshot_capture(&self, backend_id: u64, _backend_aux: u64) -> Result<Vec<u8>, String> {
        let ep = decode_unix_endpoint(backend_id);
        self.net.unix.capture_listening_abstract_snapshot(ep)
    }

    fn snapshot_restore(
        &self,
        _thread: &RegisteredThread,
        bytes: &[u8],
    ) -> Result<(u64, u64), String> {
        let (ep, sock_type) = self.net.unix.restore_listening_abstract_snapshot(bytes)?;
        Ok((encode_unix_endpoint(ep), sock_type.to_raw() as u64))
    }

    fn snapshot_restored(
        &self,
        _thread: &RegisteredThread,
        file: Handle<FileDescription>,
        backend_id: u64,
        _backend_aux: u64,
    ) {
        let ep = decode_unix_endpoint(backend_id);
        self.net
            .unix
            .set_file_desc(ep, (file.index, file.generation));
    }

    fn abort_open(&self, thread: &RegisteredThread, backend_id: u64, _backend_aux: u64) {
        let ep = decode_unix_endpoint(backend_id);
        let mut deferred = DeferredActions::new();
        let _ = self.net.unix.close(ep, &mut deferred);
        self.net.execute_deferred(deferred, None, Some(thread));
    }
}

struct NetlinkSocketFileOps {
    net: Arc<NetSubsystem>,
}

impl FileOps for NetlinkSocketFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        let id = NetlinkSocketId(ctx.backend_id);
        let res = self
            .net
            .netlink
            .lock()
            .unwrap()
            .recv(id, buf, MsgFlags::EMPTY)?;
        Ok(res.bytes)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        let id = NetlinkSocketId(ctx.backend_id);
        let mut deferred = DeferredActions::new();
        let n = {
            let mut nl = self.net.netlink.lock().unwrap();
            let ifaces = self.net.stack.iface_table().read().unwrap();
            nl.send(id, data, &ifaces, &mut deferred)?
        };
        self.net.execute_deferred(deferred, None, Some(ctx.thread));
        Ok(n)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        let id = NetlinkSocketId(ctx.backend_id);
        readiness_to_poll_events(self.net.netlink.lock().unwrap().poll_readiness(id))
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        match cmd {
            FIONREAD => {
                let id = NetlinkSocketId(ctx.backend_id);
                Ok(self.net.netlink.lock().unwrap().unread_bytes(id)? as u64)
            }
            FIONBIO => self.net.apply_fionbio(ctx, arg),
            _ => Err(Errno::ENOTTY),
        }
    }

    fn flush(&self, _ctx: &FileOpContext<'_>) -> Result<(), Errno> {
        Ok(())
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        let id = NetlinkSocketId(ctx.backend_id);
        self.net.netlink.lock().unwrap().close(id);
        self.net
            .waiters
            .write()
            .unwrap()
            .remove_token(id.wait_token());
        self.net.destroy_wait_queue(id.wait_token(), ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(self.net.socket_stat(ctx))
    }

    fn register_waiter(
        &self,
        ctx: &FileOpContext<'_>,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        let id = NetlinkSocketId(ctx.backend_id);
        Ok(self.net.register_waiter_token(id.wait_token(), listener))
    }

    fn unregister_waiter(&self, _ctx: &FileOpContext<'_>, token: u64) {
        self.net.unregister_waiter_id(token);
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        let id = NetlinkSocketId(ctx.backend_id);
        self.net
            .get_or_create_wait_queue(id.wait_token(), ctx.thread)
            .into_iter()
            .collect()
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}

// ============================================================================
// `/proc/net/*` and `/proc/sys/net/*` `AttrOps` Integration
// ============================================================================

/// Collection of `rvisor-kernel-fs` [`AttrOps`] nodes exposing `/proc/net/*` and
/// `/proc/sys/net/*` directly over a [`NetSubsystem`].
pub struct ProcNetAttrs {
    /// Relative path under `/proc/net` (e.g. `"tcp"`, `"unix"`) -> read-only [`AttrOps`].
    pub proc_net: Vec<(&'static str, Arc<dyn AttrOps>)>,
    /// Relative path under `/proc/sys/net` (e.g. `"core/somaxconn"`, `"ipv4/tcp_rmem"`) -> [`AttrOps`].
    pub proc_sys_net: Vec<(&'static str, Arc<dyn AttrOps>)>,
}

impl ProcNetAttrs {
    /// Build all `/proc/net/*` and `/proc/sys/net/*` [`AttrOps`] nodes backed by `net`
    /// using [`AttrReadMode::FreshOnOffsetZero`].
    pub fn build(net: &Arc<NetSubsystem>) -> Self {
        let ro_net = |f: fn(&NetSubsystem) -> String| -> Arc<dyn AttrOps> {
            let n = Arc::clone(net);
            ReadOnlyAttr::with_mode(0o444, AttrReadMode::FreshOnOffsetZero, move |_ctx, out| {
                out.extend_from_slice(f(&n).as_bytes());
                Ok(())
            })
        };

        let proc_net: Vec<(&'static str, Arc<dyn AttrOps>)> = vec![
            ("tcp", ro_net(|n| n.stack.proc_net_tcp())),
            ("tcp6", ro_net(|n| n.stack.proc_net_tcp6())),
            ("udp", ro_net(|n| n.stack.proc_net_udp())),
            ("udp6", ro_net(|n| n.stack.proc_net_udp6())),
            ("unix", ro_net(|n| n.unix.proc_net_unix())),
            ("dev", ro_net(|n| n.stack.proc_net_dev())),
            ("route", ro_net(|n| n.stack.proc_net_route())),
        ];

        let rw_sysctl =
            |rel_path: &'static str, key: &'static str| -> (&'static str, Arc<dyn AttrOps>) {
                let n_show = Arc::clone(net);
                let n_store = Arc::clone(net);
                let attr: Arc<dyn AttrOps> = ReadWriteAttr::new(
                    0o644,
                    move |_ctx, out| {
                        let s = n_show.stack.get_sysctl(key).ok_or(Errno::ENOENT)?;
                        out.extend_from_slice(s.as_bytes());
                        Ok(())
                    },
                    move |_ctx, data| {
                        let s = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
                        n_store.stack.set_sysctl(key, s)?;
                        Ok(data.len())
                    },
                );
                (rel_path, attr)
            };

        let ro_sysctl =
            |rel_path: &'static str, key: &'static str| -> (&'static str, Arc<dyn AttrOps>) {
                let n_show = Arc::clone(net);
                let attr: Arc<dyn AttrOps> = ReadOnlyAttr::with_mode(
                    0o444,
                    AttrReadMode::FreshOnOffsetZero,
                    move |_ctx, out| {
                        let s = n_show.stack.get_sysctl(key).ok_or(Errno::ENOENT)?;
                        out.extend_from_slice(s.as_bytes());
                        Ok(())
                    },
                );
                (rel_path, attr)
            };

        let proc_sys_net: Vec<(&'static str, Arc<dyn AttrOps>)> = vec![
            rw_sysctl("core/rmem_max", "net/core/rmem_max"),
            rw_sysctl("core/wmem_max", "net/core/wmem_max"),
            rw_sysctl("core/somaxconn", "net/core/somaxconn"),
            rw_sysctl("ipv4/ip_local_port_range", "net/ipv4/ip_local_port_range"),
            rw_sysctl(
                "ipv4/tcp_congestion_control",
                "net/ipv4/tcp_congestion_control",
            ),
            ro_sysctl(
                "ipv4/tcp_available_congestion_control",
                "net/ipv4/tcp_available_congestion_control",
            ),
            rw_sysctl("ipv4/tcp_rmem", "net/ipv4/tcp_rmem"),
            rw_sysctl("ipv4/tcp_wmem", "net/ipv4/tcp_wmem"),
            rw_sysctl("ipv4/tcp_timestamps", "net/ipv4/tcp_timestamps"),
            rw_sysctl("ipv4/tcp_sack", "net/ipv4/tcp_sack"),
            rw_sysctl("ipv4/tcp_window_scaling", "net/ipv4/tcp_window_scaling"),
            rw_sysctl("ipv4/tcp_syncookies", "net/ipv4/tcp_syncookies"),
            rw_sysctl("ipv4/tcp_ecn", "net/ipv4/tcp_ecn"),
        ];

        Self {
            proc_net,
            proc_sys_net,
        }
    }
}

/// Register all `/proc/net/*` and `/proc/sys/net/*` attribute files onto two dedicated
/// [`AttrTree`] filesystems (`proc_net_tree` mounted at `/proc/net`, `proc_sys_net_tree`
/// mounted at `/proc/sys/net`).
pub fn register_proc_net_attrs(
    net: &Arc<NetSubsystem>,
    thread: &RegisteredThread,
    proc_net_tree: &AttrTree,
    proc_sys_net_tree: &AttrTree,
) -> Result<(), Errno> {
    let attrs = ProcNetAttrs::build(net);
    for (path, attr) in attrs.proc_net {
        let _ = proc_net_tree.add_file(thread, path.as_bytes(), attr)?;
    }
    for (path, attr) in attrs.proc_sys_net {
        let _ = proc_sys_net_tree.add_file(thread, path.as_bytes(), attr)?;
    }
    Ok(())
}

/// Register all `/proc/net/*` and `/proc/sys/net/*` attribute files into a single unified
/// `procfs` [`AttrTree`] mounted at `/proc`.
pub fn register_proc_net_into_procfs(
    net: &Arc<NetSubsystem>,
    thread: &RegisteredThread,
    proc_tree: &AttrTree,
) -> Result<(), Errno> {
    let attrs = ProcNetAttrs::build(net);
    for (path, attr) in attrs.proc_net {
        let full = format!("net/{path}");
        let _ = proc_tree.add_file(thread, full.as_bytes(), attr)?;
    }
    for (path, attr) in attrs.proc_sys_net {
        let full = format!("sys/net/{path}");
        let _ = proc_tree.add_file(thread, full.as_bytes(), attr)?;
    }
    Ok(())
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
        _ => Err(net_errno::EAFNOSUPPORT),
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
