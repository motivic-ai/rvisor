//! `AF_NETLINK` / `NETLINK_ROUTE` socket implementation.
//!
//! Designed without cyclic references between sockets, port tables, and
//! interface tables (avoiding the multicast/namespace cycle pitfalls in
//! conventional netlink implementations).

pub mod route;
pub mod wire;

use std::collections::{BTreeSet, VecDeque};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{
    AF_NETLINK, DeferredActions, MsgFlags, PeerCredentials, Readiness, SOCK_DGRAM, SOCK_RAW,
    WaitToken, net_errno,
};
use crate::iface::InterfaceTable;
use crate::netlink::route::{build_error_msg, dispatch_route_message_with_broadcasts};
use crate::netlink::wire::{
    NETLINK_KOBJECT_UEVENT, NETLINK_ROUTE, NlMsgHeader, parse_netlink_messages,
};
use crate::sockopt::{SocketOptions, SockoptTarget};

/// Netlink socket address (`struct sockaddr_nl`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct NetlinkAddr {
    pub port_id: u32,
    pub groups: u32,
}

/// Namespace-scoped port-ID allocator for netlink sockets.
///
/// Stores only allocated integer port IDs with zero back-pointers to sockets.
#[derive(Clone, Debug)]
pub struct NetlinkPortTable {
    used: BTreeSet<u32>,
    next_auto: u32,
}

impl Default for NetlinkPortTable {
    fn default() -> Self {
        Self::new()
    }
}

impl NetlinkPortTable {
    pub fn new() -> Self {
        Self {
            used: BTreeSet::new(),
            next_auto: 1,
        }
    }

    /// Bind an explicit port ID (`!= 0`), or auto-allocate a unique port ID when `requested == 0`.
    pub fn allocate(&mut self, requested: u32) -> Result<u32, Errno> {
        self.allocate_with_hint(requested, 0)
    }

    /// Bind an explicit port ID (`!= 0`), or auto-allocate a unique port ID when `requested == 0`,
    /// preferring `hint_pid` (the caller's PID, per Linux `netlink_autobind`) when unused, and
    /// falling back to a negative (`>= 0x8000_0001`) port ID if `hint_pid` is already taken.
    pub fn allocate_with_hint(&mut self, requested: u32, hint_pid: u32) -> Result<u32, Errno> {
        if requested != 0 {
            if self.used.insert(requested) {
                return Ok(requested);
            }
            return Err(net_errno::EADDRINUSE);
        }

        if hint_pid != 0 {
            if self.used.insert(hint_pid) {
                return Ok(hint_pid);
            }
            // Linux falls back to negative port IDs (high bit set) when the PID is already bound.
            for _ in 0..0x7fff_ffffu32 {
                let candidate = 0x8000_0000u32 | (self.next_auto & 0x7fff_ffff);
                self.next_auto = if self.next_auto >= 0x7fff_ffff {
                    1
                } else {
                    self.next_auto + 1
                };
                if candidate != 0 && self.used.insert(candidate) {
                    return Ok(candidate);
                }
            }
            return Err(net_errno::EADDRNOTAVAIL);
        }

        // Auto-assign a free non-zero port ID.
        for _ in 0..u32::MAX {
            let candidate = self.next_auto;
            self.next_auto = if self.next_auto == u32::MAX {
                1
            } else {
                self.next_auto + 1
            };
            if candidate != 0 && self.used.insert(candidate) {
                return Ok(candidate);
            }
        }
        Err(net_errno::EADDRNOTAVAIL)
    }

    /// Release a previously allocated port ID.
    pub fn release(&mut self, port_id: u32) {
        if port_id != 0 {
            self.used.remove(&port_id);
        }
    }

    pub fn is_allocated(&self, port_id: u32) -> bool {
        self.used.contains(&port_id)
    }
}

/// A multicast netlink notification `(group_mask, encoded_msg)`.
pub type NetlinkBroadcast = (u32, Vec<u8>);

/// Result of [`NetlinkSocket::recv`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct NetlinkRecvResult {
    pub bytes: usize,
    pub flags: MsgFlags,
    pub src: NetlinkAddr,
}

#[derive(Clone, Debug)]
struct QueuedNetlinkMsg {
    src: NetlinkAddr,
    data: Vec<u8>,
}

/// Maximum queued netlink messages per socket (prevents OOM from repeated
/// small unread responses even when `SO_RCVBUF` is large).
pub const MAX_NETLINK_RECV_MSGS: usize = 4096;

/// A `NETLINK_ROUTE` socket with plain-data receive queue and options.
#[derive(Clone, Debug)]
pub struct NetlinkSocket {
    sock_type: i32,
    protocol: i32,
    owner_pid: u32,
    bound: bool,
    addr: NetlinkAddr,
    peer_addr: NetlinkAddr,
    recv_queue: VecDeque<QueuedNetlinkMsg>,
    recv_bytes: usize,
    enobufs_pending: bool,
    wait_token: WaitToken,
    options: SocketOptions,
}

impl NetlinkSocket {
    /// Create a new `AF_NETLINK` socket (supports `SOCK_DGRAM` and `SOCK_RAW`,
    /// `NETLINK_ROUTE` and `NETLINK_KOBJECT_UEVENT`).
    pub fn new(sock_type: i32, protocol: i32, wait_token: WaitToken) -> Result<Self, Errno> {
        if sock_type != SOCK_DGRAM && sock_type != SOCK_RAW {
            return Err(net_errno::ESOCKTNOSUPPORT);
        }
        if protocol != NETLINK_ROUTE && protocol != NETLINK_KOBJECT_UEVENT {
            return Err(net_errno::EPROTONOSUPPORT);
        }
        Ok(Self {
            sock_type,
            protocol,
            owner_pid: 0,
            bound: false,
            addr: NetlinkAddr::default(),
            peer_addr: NetlinkAddr::default(),
            recv_queue: VecDeque::new(),
            recv_bytes: 0,
            enobufs_pending: false,
            wait_token,
            options: SocketOptions::default(),
        })
    }

    /// Record the owning process PID so auto-bind prefers it per Linux `netlink_autobind`.
    pub fn set_owner_pid(&mut self, pid: u32) {
        self.owner_pid = pid;
    }

    pub fn protocol(&self) -> i32 {
        self.protocol
    }

    pub fn wait_token(&self) -> WaitToken {
        self.wait_token
    }

    pub fn getsockname(&self) -> NetlinkAddr {
        self.addr
    }

    pub fn peer_addr(&self) -> NetlinkAddr {
        self.peer_addr
    }

    pub fn set_peer_addr(&mut self, addr: NetlinkAddr) {
        self.peer_addr = addr;
    }

    pub fn is_bound(&self) -> bool {
        self.bound
    }

    /// Auto-bind this socket if unbound, preserving any existing multicast group subscriptions.
    pub fn ensure_bound(&mut self, ports: &mut NetlinkPortTable) -> Result<u32, Errno> {
        if !self.bound {
            let assigned = ports.allocate_with_hint(0, self.owner_pid)?;
            self.addr.port_id = assigned;
            self.bound = true;
        }
        Ok(self.addr.port_id)
    }

    /// Bind this netlink socket to `addr.port_id` (auto-assigning if 0) and multicast `groups`.
    pub fn bind(
        &mut self,
        addr: NetlinkAddr,
        ports: &mut NetlinkPortTable,
    ) -> Result<NetlinkAddr, Errno> {
        if self.bound {
            if addr.port_id != 0 && addr.port_id != self.addr.port_id {
                return Err(Errno::EINVAL);
            }
            self.addr.groups = addr.groups;
            return Ok(self.addr);
        }
        let assigned = ports.allocate_with_hint(addr.port_id, self.owner_pid)?;
        self.addr = NetlinkAddr {
            port_id: assigned,
            groups: addr.groups,
        };
        self.bound = true;
        Ok(self.addr)
    }

    /// Release any bound port ID when closing this socket.
    pub fn close(&mut self, ports: &mut NetlinkPortTable) {
        if self.bound {
            ports.release(self.addr.port_id);
            self.bound = false;
            self.addr = NetlinkAddr::default();
        }
        self.peer_addr = NetlinkAddr::default();
        self.recv_queue.clear();
        self.recv_bytes = 0;
    }

    /// Send one or more packed netlink request messages to the kernel (`NETLINK_ROUTE`).
    ///
    /// Auto-binds the socket to a fresh port ID if unbound. Queues responses into the
    /// socket's receive queue and records a deferred `POLLIN` wake in `deferred`.
    pub fn send(
        &mut self,
        data: &[u8],
        ports: &mut NetlinkPortTable,
        ifaces: &InterfaceTable,
        deferred: &mut DeferredActions,
    ) -> Result<usize, Errno> {
        let (written, _broadcasts) = self.send_with_broadcasts(data, ports, ifaces, deferred)?;
        Ok(written)
    }

    /// Send one or more packed netlink request messages to the kernel (`NETLINK_ROUTE`),
    /// returning `(bytes_written, multicast_broadcasts)` where each broadcast is `(group_mask, msg)`.
    pub fn send_with_broadcasts(
        &mut self,
        data: &[u8],
        ports: &mut NetlinkPortTable,
        ifaces: &InterfaceTable,
        deferred: &mut DeferredActions,
    ) -> Result<(usize, Vec<NetlinkBroadcast>), Errno> {
        if !self.bound {
            let assigned = ports.allocate_with_hint(0, self.owner_pid)?;
            self.addr.port_id = assigned;
            self.bound = true;
        }

        if self.protocol == NETLINK_KOBJECT_UEVENT {
            return Err(net_errno::ECONNREFUSED);
        }

        let messages = match parse_netlink_messages(data) {
            Ok(msgs) => msgs,
            Err(err) => {
                // If a full header was present, emit NLMSG_ERROR; otherwise return EINVAL.
                if data.len() >= NlMsgHeader::LEN
                    && let Ok(hdr) = NlMsgHeader::from_bytes(data)
                {
                    let err_msg = build_error_msg(hdr, self.addr.port_id, -err.raw());
                    self.enqueue_response(err_msg, deferred);
                    return Ok((data.len(), Vec::new()));
                }
                return Err(err);
            }
        };

        let mut produced = Vec::new();
        let mut broadcasts = Vec::new();
        for req in &messages {
            dispatch_route_message_with_broadcasts(
                req,
                self.addr.port_id,
                ifaces,
                &mut produced,
                &mut broadcasts,
            );
        }

        for msg in produced {
            self.enqueue_response(msg, deferred);
        }

        Ok((data.len(), broadcasts))
    }

    fn enqueue_response(&mut self, msg: Vec<u8>, deferred: &mut DeferredActions) {
        let limit = self.options.rcvbuf.max(1) as usize;
        if self.recv_queue.len() >= MAX_NETLINK_RECV_MSGS
            || (!self.recv_queue.is_empty() && self.recv_bytes.saturating_add(msg.len()) > limit)
        {
            self.enobufs_pending = true;
            deferred.push_wake(self.wait_token, Readiness::IN | Readiness::ERR);
            return;
        }
        self.enqueue_from(NetlinkAddr::default(), msg, deferred);
    }

    fn enqueue_from(&mut self, src: NetlinkAddr, data: Vec<u8>, deferred: &mut DeferredActions) {
        self.recv_bytes += data.len();
        self.recv_queue.push_back(QueuedNetlinkMsg { src, data });
        deferred.push_wake(self.wait_token, Readiness::IN);
    }

    /// Deliver a kernel multicast notification if this socket is subscribed to `group_mask`.
    ///
    /// Sets the sticky `ENOBUFS` overflow flag when queueing `msg` would exceed `SO_RCVBUF`.
    pub fn enqueue_multicast(
        &mut self,
        group_mask: u32,
        msg: &[u8],
        deferred: &mut DeferredActions,
    ) {
        self.enqueue_multicast_from(
            NetlinkAddr {
                port_id: 0,
                groups: group_mask,
            },
            group_mask,
            msg,
            deferred,
        );
    }

    /// Deliver a multicast message from `src` if this socket is subscribed to `group_mask`.
    ///
    /// Sets the sticky `ENOBUFS` overflow flag when queueing `msg` would exceed `SO_RCVBUF`.
    pub fn enqueue_multicast_from(
        &mut self,
        src: NetlinkAddr,
        group_mask: u32,
        msg: &[u8],
        deferred: &mut DeferredActions,
    ) {
        if (self.addr.groups & group_mask) == 0 {
            return;
        }
        let limit = self.options.rcvbuf.max(1) as usize;
        if self.recv_queue.len() >= MAX_NETLINK_RECV_MSGS
            || self.recv_bytes.saturating_add(msg.len()) > limit
        {
            self.enobufs_pending = true;
            deferred.push_wake(self.wait_token, Readiness::IN | Readiness::ERR);
            return;
        }
        self.enqueue_from(src, msg.to_vec(), deferred);
    }

    /// Deliver a user-to-user unicast message from `src`.
    ///
    /// Returns `EAGAIN` if queueing `msg` would exceed `SO_RCVBUF`.
    pub fn enqueue_unicast_from(
        &mut self,
        src: NetlinkAddr,
        msg: &[u8],
        deferred: &mut DeferredActions,
    ) -> Result<(), Errno> {
        let limit = self.options.rcvbuf.max(1) as usize;
        if self.recv_queue.len() >= MAX_NETLINK_RECV_MSGS
            || self.recv_bytes.saturating_add(msg.len()) > limit
        {
            return Err(Errno::EAGAIN);
        }
        self.enqueue_from(src, msg.to_vec(), deferred);
        Ok(())
    }

    /// Whether `SO_PASSCRED` is enabled on this netlink socket.
    pub fn passcred_enabled(&self) -> bool {
        self.options.passcred
    }

    /// Receive the next queued netlink response datagram (`MSG_PEEK` and `MSG_TRUNC` supported).
    pub fn recv(&mut self, out: &mut [u8], flags: MsgFlags) -> Result<NetlinkRecvResult, Errno> {
        if self.enobufs_pending {
            self.enobufs_pending = false;
            return Err(net_errno::ENOBUFS);
        }
        let Some(front) = self.recv_queue.front() else {
            return Err(Errno::EAGAIN);
        };

        let orig_len = front.data.len();
        let src = front.src;
        let copy_len = out.len().min(orig_len);
        out[..copy_len].copy_from_slice(&front.data[..copy_len]);

        let mut out_flags = MsgFlags::empty();
        if copy_len < orig_len {
            out_flags |= MsgFlags::TRUNC;
        }

        if !flags.contains(MsgFlags::PEEK) {
            let popped = self.recv_queue.pop_front().expect("checked non-empty");
            self.recv_bytes -= popped.data.len();
        }

        let returned_bytes = if flags.contains(MsgFlags::TRUNC) {
            orig_len
        } else {
            copy_len
        };

        Ok(NetlinkRecvResult {
            bytes: returned_bytes,
            flags: out_flags,
            src,
        })
    }

    /// Query current Linux `POLL*` readiness flags.
    pub fn poll_readiness(&self) -> Readiness {
        let mut mask = Readiness::OUT;
        if !self.recv_queue.is_empty() {
            mask |= Readiness::IN;
        }
        if self.options.last_error != 0 || self.enobufs_pending {
            mask |= Readiness::ERR;
        }
        if self.enobufs_pending {
            mask |= Readiness::IN;
        }
        mask
    }

    pub fn queued_messages(&self) -> usize {
        self.recv_queue.len()
    }

    pub fn queued_bytes(&self) -> usize {
        self.recv_bytes
    }

    /// Size in bytes of the next queued netlink message (`FIONREAD`/`SIOCINQ`).
    pub fn unread_bytes(&self) -> usize {
        self.recv_queue.front().map_or(0, |m| m.data.len())
    }
}

impl SockoptTarget for NetlinkSocket {
    fn domain(&self) -> i32 {
        AF_NETLINK as i32
    }

    fn sock_type(&self) -> i32 {
        self.sock_type
    }

    fn protocol(&self) -> i32 {
        self.protocol
    }

    fn is_listening(&self) -> bool {
        false
    }

    fn peer_credentials(&self) -> Option<PeerCredentials> {
        None
    }

    fn options(&self) -> &SocketOptions {
        &self.options
    }

    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.options
    }

    fn netlink_groups(&self) -> u32 {
        self.addr.groups
    }

    fn set_netlink_group(&mut self, group: i32, add: bool) {
        if (1..=32).contains(&group) {
            let bit = 1u32 << ((group - 1) as u32);
            if add {
                self.addr.groups |= bit;
            } else {
                self.addr.groups &= !bit;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::{JobId, SandboxNetworkIdentity};
    use crate::netlink::wire::{NLM_F_DUMP, NLM_F_REQUEST, RTM_GETLINK};

    #[test]
    fn repeated_unread_rtm_getlink_responses_are_bounded_by_rcvbuf() {
        let mut ports = NetlinkPortTable::new();
        let ifaces = InterfaceTable::new_sandbox_default(
            SandboxNetworkIdentity::new_default(JobId::new(1, 1)),
            1500,
        );
        let mut deferred = DeferredActions::new();
        let mut sock = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(1)).unwrap();

        // Build a valid RTM_GETLINK dump request (header + 16-byte ifinfomsg).
        let mut req = vec![0u8; NlMsgHeader::LEN + 16];
        let hdr = NlMsgHeader {
            nlmsg_len: req.len() as u32,
            nlmsg_type: RTM_GETLINK,
            nlmsg_flags: NLM_F_REQUEST | NLM_F_DUMP,
            nlmsg_seq: 1,
            nlmsg_pid: 0,
        };
        req[..NlMsgHeader::LEN].copy_from_slice(&hdr.to_bytes());

        // First legitimate single RTM_GETLINK dump succeeds and can be read without ENOBUFS.
        sock.send(&req, &mut ports, &ifaces, &mut deferred).unwrap();
        assert!(!sock.enobufs_pending);
        let mut buf = [0u8; 4096];
        while sock.recv(&mut buf, MsgFlags::EMPTY).is_ok() {}

        // Repeated unread RTM_GETLINK requests must stay bounded by SO_RCVBUF and set ENOBUFS.
        let rcvbuf_limit = sock.options.rcvbuf as usize;
        for _ in 0..2000 {
            sock.send(&req, &mut ports, &ifaces, &mut deferred).unwrap();
        }
        assert!(
            sock.recv_bytes <= rcvbuf_limit,
            "recv_bytes {} exceeded SO_RCVBUF {}",
            sock.recv_bytes,
            rcvbuf_limit
        );
        assert!(sock.recv_queue.len() <= MAX_NETLINK_RECV_MSGS);
        assert!(sock.enobufs_pending);
        assert_eq!(
            sock.recv(&mut buf, MsgFlags::EMPTY).unwrap_err(),
            net_errno::ENOBUFS
        );
    }
}
