use super::*;

impl NetSubsystem {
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
                    .ok_or(Errno::EADDRNOTAVAIL)?;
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
                    .ok_or(Errno::EADDRNOTAVAIL)?;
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

    pub(super) fn apply_fionbio(&self, ctx: &FileOpContext<'_>, arg: u64) -> Result<u64, Errno> {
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

    pub(super) fn socket_stat(&self, ctx: &FileOpContext<'_>) -> Stat {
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

pub(super) struct InetSocketFileOps {
    pub(super) net: Arc<NetSubsystem>,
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
                    return Err(Errno::EOPNOTSUPP);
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

pub(super) struct UnixGcCandidateHook {
    pub(super) net: Arc<NetSubsystem>,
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

pub(super) struct UnixSocketFileOps {
    pub(super) net: Arc<NetSubsystem>,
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

pub(super) struct NetlinkSocketFileOps {
    pub(super) net: Arc<NetSubsystem>,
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
