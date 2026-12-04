use super::*;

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
pub(super) const fn encode_netlink_aux(sock_type: i32, protocol: i32) -> u64 {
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
                return Err(Errno::ECONNREFUSED);
            };
            let src = NetlinkAddr {
                port_id: sender_pid,
                groups: dst.groups,
            };
            let target = self
                .sockets
                .get_mut(&target_key)
                .ok_or(Errno::ECONNREFUSED)?;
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
