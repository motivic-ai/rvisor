use super::*;

impl NetStack {
    // TCP Socket API
    // ========================================================================

    pub fn tcp_socket(&self, domain: u16) -> Result<TcpSocketId, Errno> {
        self.tcp.socket(domain)
    }

    pub fn tcp_set_inode(&self, sock: TcpSocketId, inode: u64) {
        self.tcp.set_inode(sock, inode);
    }

    pub fn tcp_bind(&self, sock: TcpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        self.tcp.bind(sock, addr)
    }

    pub fn tcp_listen(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        self.tcp.listen(sock, backlog)
    }

    /// [`TcpEngine::listen_any_destination`]. Not reachable from guest syscalls.
    pub fn tcp_listen_any_destination(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        self.tcp.listen_any_destination(sock, backlog)
    }

    pub fn tcp_accept(&self, sock: TcpSocketId) -> Result<(TcpSocketId, SocketAddr), Errno> {
        self.tcp.accept(sock)
    }

    pub fn tcp_connect(
        &self,
        sock: TcpSocketId,
        remote: SocketAddr,
        now_us: u64,
    ) -> Result<(ConnHandle, DeferredActions), Errno> {
        self.require_route(remote.ip)?;
        let (v4, v6) = self.default_local_addrs();
        let (h, actions) = self.with_tx(now_us, |tx| {
            self.tcp.connect(sock, remote, v4, v6, now_us, tx)
        });
        Ok((h?, actions))
    }

    pub fn tcp_disconnect_failed_connect(&self, sock: TcpSocketId) -> Option<ConnHandle> {
        let h = self.tcp.disconnect_failed_connect(sock);
        if let Some(h) = h {
            self.guardrail.lock().unwrap().remove_flow(h);
        }
        h
    }

    /// Flush any guardrail-buffered outbound prefix for an `Allowed` flow `h` through TCP.
    ///
    /// Returns `Ok(true)` if the entire buffered prefix was accepted by TCP, `Ok(false)` if
    /// TCP stopped early (e.g. `EAGAIN`) with the unsent remainder re-queued inside the
    /// guardrail flow state (or another thread is currently flushing `h`), or `Err(e)` on a
    /// fatal TCP error.
    pub(super) fn flush_guardrail_pending(
        &self,
        sock: TcpSocketId,
        h: ConnHandle,
        now_us: u64,
        all_actions: &mut DeferredActions,
    ) -> Result<bool, Errno> {
        let buf = match self.guardrail.lock().unwrap().take_pending_tx(h) {
            PendingTxTake::Empty => return Ok(true),
            PendingTxTake::InProgress => return Ok(false),
            PendingTxTake::Taken(buf) => buf,
        };
        let mut sent = 0usize;
        let mut last_err = None;
        while sent < buf.len() {
            let (res, actions) =
                self.with_tx(now_us, |tx| self.tcp.send(sock, &buf[sent..], now_us, tx));
            all_actions.extend(actions);
            match res {
                Ok(0) => break,
                Ok(n) => sent += n,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
        if sent < buf.len() {
            if let Some(e) = last_err
                && e != Errno::EAGAIN
            {
                self.guardrail.lock().unwrap().remove_flow(h);
                return Err(e);
            }
            self.guardrail
                .lock()
                .unwrap()
                .finish_pending_tx(h, buf[sent..].to_vec());
            return Ok(false);
        }
        self.guardrail
            .lock()
            .unwrap()
            .finish_pending_tx(h, Vec::new());
        Ok(true)
    }

    /// Attempt to flush any guardrail-buffered outbound prefixes for `Allowed` flows whose
    /// initial flush stopped early on TCP `EAGAIN` (e.g. small `SO_SNDBUF`).
    ///
    /// Fast path is `O(1)` when no flow holds pending bytes. Never holds the guardrail lock
    /// across TCP shard locks.
    pub fn flush_all_guardrail_pending(&self, now_us: u64) -> DeferredActions {
        let handles = {
            let g = self.guardrail.lock().unwrap();
            if !g.has_pending_tx() {
                return DeferredActions::new();
            }
            g.pending_tx_handles()
        };
        let mut actions = DeferredActions::new();
        for h in handles {
            let _ = self.flush_guardrail_pending(TcpSocketId::Conn(h), h, now_us, &mut actions);
        }
        actions
    }

    /// Remove guardrail state for TCP flows that have transitioned to `Closed` or been freed
    /// (e.g. via peer RST or timer expiry). Never holds the guardrail lock across TCP shard locks.
    pub(super) fn prune_closed_guardrail_flows(&self) {
        let handles = {
            let g = self.guardrail.lock().unwrap();
            if g.flow_count() == 0 {
                return;
            }
            g.flow_handles()
        };
        let dead: Vec<ConnHandle> = handles
            .into_iter()
            .filter(|&h| {
                matches!(
                    self.tcp.state(TcpSocketId::Conn(h)),
                    None | Some(TcpState::Closed)
                )
            })
            .collect();
        if !dead.is_empty() {
            let mut g = self.guardrail.lock().unwrap();
            for h in dead {
                g.remove_flow(h);
            }
        }
    }

    pub fn tcp_send(
        &self,
        sock: TcpSocketId,
        data: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let mut all_actions = DeferredActions::new();
        let mut data_offset = 0usize;

        // Check in-stack egress domain guardrail for connected non-loopback flows.
        // Bytes are buffered inside the guardrail while `Pending` so zero pre-verdict
        // bytes hit the wire, and flushed in order once `Allowed`.
        if let Some(h) = self.tcp.resolve_conn(sock) {
            let is_connected = matches!(
                self.tcp.state(sock),
                Some(TcpState::Established | TcpState::CloseWait)
            );
            let is_loopback = self
                .tcp
                .tuple_row(sock)
                .map(|t| t.remote_addr().is_loopback())
                .unwrap_or(false);
            if is_connected && !is_loopback {
                let stage = self.guardrail.lock().unwrap().stage_outbound(h, data);
                match stage {
                    GuardrailStage::PassThrough => {}
                    GuardrailStage::BufferedPending(n) => {
                        return Ok((n, all_actions));
                    }
                    GuardrailStage::Denied(_) => {
                        let _ = self.with_tx(now_us, |tx| self.tcp.close(sock, now_us, tx));
                        return Err(Errno::EACCES);
                    }
                    GuardrailStage::AllowedWithBuffered { staged_from_chunk } => {
                        let fully_flushed =
                            self.flush_guardrail_pending(sock, h, now_us, &mut all_actions)?;
                        if !fully_flushed || staged_from_chunk >= data.len() {
                            return Ok((staged_from_chunk, all_actions));
                        }
                        data_offset = staged_from_chunk;
                    }
                    GuardrailStage::FlushPendingBeforeSend => {
                        let fully_flushed =
                            self.flush_guardrail_pending(sock, h, now_us, &mut all_actions)?;
                        if !fully_flushed {
                            if data.is_empty() {
                                return Ok((0, all_actions));
                            }
                            return Err(Errno::EAGAIN);
                        }
                    }
                }
            }
        }

        let mut total = data_offset;
        loop {
            let (res, actions) =
                self.with_tx(now_us, |tx| self.tcp.send(sock, &data[total..], now_us, tx));
            all_actions.extend(actions);
            match res {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if total >= data.len() {
                        break;
                    }
                }
                Err(_) if total > 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok((total, all_actions))
    }

    pub fn tcp_recv(
        &self,
        sock: TcpSocketId,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let (n, actions) = self.with_tx(now_us, |tx| self.tcp.recv(sock, dst, peek, now_us, tx));
        Ok((n?, actions))
    }

    pub fn tcp_shutdown(
        &self,
        sock: TcpSocketId,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
    ) -> Result<DeferredActions, Errno> {
        let mut flush_actions = DeferredActions::new();
        if shut_wr && let Some(h) = self.tcp.resolve_conn(sock) {
            let _ = self.flush_guardrail_pending(sock, h, now_us, &mut flush_actions);
        }
        let (r, tx_actions) = self.with_tx(now_us, |tx| {
            self.tcp.shutdown(sock, shut_rd, shut_wr, now_us, tx)
        });
        let mut actions = r?;
        actions.extend(flush_actions);
        actions.extend(tx_actions);
        Ok(actions)
    }

    pub fn tcp_close(&self, sock: TcpSocketId, now_us: u64) -> Result<DeferredActions, Errno> {
        let mut flush_actions = DeferredActions::new();
        if let Some(h) = self.tcp.resolve_conn(sock) {
            let _ = self.flush_guardrail_pending(sock, h, now_us, &mut flush_actions);
            self.guardrail.lock().unwrap().remove_flow(h);
        }
        let (r, tx_actions) = self.with_tx(now_us, |tx| self.tcp.close(sock, now_us, tx));
        let mut actions = r?;
        actions.extend(flush_actions);
        actions.extend(tx_actions);
        Ok(actions)
    }

    pub fn tcp_setsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
        now_us: u64,
    ) -> Result<DeferredActions, Errno> {
        let (r, mut actions) = self.with_tx(now_us, |tx| {
            self.tcp.setsockopt(sock, level, optname, val, now_us, tx)
        });
        r?;
        // Increasing `SO_SNDBUF` can immediately create TX buffer space and must wake
        // any thread blocked in `send`/`write`/`poll(POLLOUT)`.
        if level == crate::abi::SOL_SOCKET && optname == 7
        /* SO_SNDBUF */
        {
            if let Some(h) = self.tcp.resolve_conn(sock) {
                let _ = self.flush_guardrail_pending(sock, h, now_us, &mut actions);
                actions.push_wake(sock.wait_token(), Readiness::OUT);
                actions.push_wake(TcpSocketId::Conn(h).wait_token(), Readiness::OUT);
            } else {
                actions.push_wake(sock.wait_token(), Readiness::OUT);
            }
        }
        Ok(actions)
    }

    pub fn tcp_getsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
        now_us: u64,
    ) -> Result<usize, Errno> {
        self.tcp.getsockopt(sock, level, optname, out, now_us)
    }

    pub fn tcp_state(&self, sock: TcpSocketId) -> Option<TcpState> {
        self.tcp.state(sock)
    }

    pub fn tcp_poll_readiness(&self, sock: TcpSocketId) -> Readiness {
        self.tcp.poll_readiness(sock)
    }

    pub fn tcp_getsockname(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        self.tcp.getsockname(sock)
    }

    pub fn tcp_getpeername(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        self.tcp.getpeername(sock)
    }

    pub fn tcp_unread_bytes(&self, sock: TcpSocketId) -> Result<usize, Errno> {
        self.tcp.unread_bytes(sock)
    }

    pub fn tcp_inq_enabled(&self, sock: TcpSocketId) -> bool {
        self.tcp.tcp_inq_enabled(sock)
    }

    pub fn tcp_timestamp_enabled(&self, sock: TcpSocketId) -> bool {
        self.tcp.tcp_timestamp_enabled(sock)
    }

    // ========================================================================
    // UDP & ICMP Socket API
    // ========================================================================

    pub fn udp_socket(&self, domain: u16) -> Result<UdpSocketId, Errno> {
        self.udp.lock().unwrap().socket(domain)
    }

    pub fn udp_set_inode(&self, id: UdpSocketId, inode: u64) {
        self.udp.lock().unwrap().set_inode(id, inode);
    }

    pub fn udp_bind(&self, id: UdpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().bind(id, addr)
    }

    pub fn udp_connect(&self, id: UdpSocketId, peer: SocketAddr) -> Result<(), Errno> {
        self.require_udp_route(id, peer.ip)?;
        let (v4, v6) = self.default_local_addrs();
        self.udp.lock().unwrap().connect(id, peer, v4, v6)
    }

    pub fn udp_sendto(
        &self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        self.udp_sendto_with_overrides(id, payload, dest, UdpSendOverrides::default(), now_us)
    }

    pub fn udp_sendto_with_overrides(
        &self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        overrides: UdpSendOverrides,
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        if let Some(dest) = dest {
            self.require_udp_route(id, dest.ip)?;
        }
        let (v4, v6) = self.default_local_addrs();
        let (n, actions) = self.with_tx(now_us, |tx| {
            self.udp
                .lock()
                .unwrap()
                .sendto_with_overrides(id, payload, dest, overrides, v4, v6, tx)
        });
        Ok((n?, actions))
    }

    pub fn udp_recvfrom(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags), Errno> {
        self.udp.lock().unwrap().recvfrom(id, dst, flags)
    }

    pub fn udp_recvfrom_with_meta(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags, UdpRecvMeta), Errno> {
        self.udp.lock().unwrap().recvfrom_with_meta(id, dst, flags)
    }

    pub fn udp_recv_errqueue(
        &self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, UdpQueuedError, MsgFlags), Errno> {
        self.udp.lock().unwrap().recv_errqueue(id, dst, flags)
    }

    pub fn udp_last_rx_timestamp_us(&self, id: UdpSocketId) -> Result<Option<u64>, Errno> {
        self.udp.lock().unwrap().last_rx_timestamp_us(id)
    }

    pub fn udp_setsockopt(
        &self,
        id: UdpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        self.udp.lock().unwrap().setsockopt(id, level, optname, val)
    }

    pub fn udp_getsockopt(
        &self,
        id: UdpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        self.udp.lock().unwrap().getsockopt(id, level, optname, out)
    }

    pub fn udp_poll_readiness(&self, id: UdpSocketId) -> Readiness {
        self.udp.lock().unwrap().poll_readiness(id)
    }

    pub fn udp_getsockname(&self, id: UdpSocketId) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().getsockname(id)
    }

    pub fn udp_getpeername(&self, id: UdpSocketId) -> Result<SocketAddr, Errno> {
        self.udp.lock().unwrap().getpeername(id)
    }

    pub fn udp_unread_bytes(&self, id: UdpSocketId) -> Result<usize, Errno> {
        self.udp.lock().unwrap().unread_bytes(id)
    }

    pub fn udp_pmtu(&self, id: UdpSocketId) -> Option<u16> {
        self.udp.lock().unwrap().pmtu(id)
    }

    pub fn udp_close(&self, id: UdpSocketId) -> Result<(), Errno> {
        self.udp.lock().unwrap().close(id)
    }

    pub fn icmp_socket(&self, domain: u16) -> Result<IcmpSocketId, Errno> {
        self.icmp.lock().unwrap().socket(domain)
    }

    pub fn icmp_bind(
        &self,
        id: IcmpSocketId,
        local_ip: IpAddrBytes,
        echo_id: u16,
    ) -> Result<u16, Errno> {
        // Validate that `local_ip` is unspecified or a unicast address configured on a local interface.
        if !local_ip.is_unspecified() {
            if local_ip.version == 6 && local_ip.bytes[0] == 0xff {
                return Err(Errno::EINVAL);
            }
            let target_ip: std::net::IpAddr = if local_ip.version == 4 {
                std::net::IpAddr::V4(Ipv4Addr::from(local_ip.v4_octets()))
            } else {
                std::net::IpAddr::V6(std::net::Ipv6Addr::from(local_ip.bytes))
            };
            let ifaces = self.iface.read().unwrap();
            let has_addr = ifaces
                .iter_addrs(0)
                .into_iter()
                .any(|(_, a)| a.addr == target_ip);
            if !has_addr {
                return Err(Errno::EADDRNOTAVAIL);
            }
        }
        self.icmp.lock().unwrap().bind(id, local_ip, echo_id)
    }

    pub fn icmp_connect(&self, id: IcmpSocketId, peer_ip: IpAddrBytes) -> Result<(), Errno> {
        self.icmp.lock().unwrap().connect(id, peer_ip)
    }

    pub fn icmp_getpeername(&self, id: IcmpSocketId) -> Result<SocketAddr, Errno> {
        self.icmp.lock().unwrap().getpeername(id)
    }

    pub fn icmp_getsockopt(
        &self,
        id: IcmpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
    ) -> Result<usize, Errno> {
        self.icmp
            .lock()
            .unwrap()
            .getsockopt(id, level, optname, out)
    }

    pub fn icmp_setsockopt(
        &self,
        id: IcmpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
    ) -> Result<(), Errno> {
        self.icmp
            .lock()
            .unwrap()
            .setsockopt(id, level, optname, val)
    }

    pub fn icmp_socket_options(
        &self,
        id: IcmpSocketId,
    ) -> Result<crate::sockopt::SocketOptions, Errno> {
        self.icmp.lock().unwrap().socket_options(id)
    }

    pub fn icmp_send_echo(
        &self,
        id: IcmpSocketId,
        dst_ip: IpAddrBytes,
        echo_seq: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        self.icmp_send_echo_opt(id, Some(dst_ip), echo_seq, payload, now_us)
    }

    pub fn icmp_send_echo_opt(
        &self,
        id: IcmpSocketId,
        dst_ip: Option<IpAddrBytes>,
        echo_seq: u16,
        payload: &[u8],
        now_us: u64,
    ) -> Result<(usize, DeferredActions), Errno> {
        let (v4, v6) = self.default_local_addrs();
        let (n, actions) = self.with_tx(now_us, |tx| {
            self.icmp
                .lock()
                .unwrap()
                .send_echo_opt(id, dst_ip, echo_seq, payload, v4, v6, tx)
        });
        Ok((n?, actions))
    }

    pub fn icmp_recv_echo(&self, id: IcmpSocketId) -> Result<IcmpRxMessage, Errno> {
        self.icmp.lock().unwrap().recv_echo(id)
    }

    pub fn icmp_recv_echo_peek(
        &self,
        id: IcmpSocketId,
        peek: bool,
    ) -> Result<IcmpRxMessage, Errno> {
        self.icmp.lock().unwrap().recv_echo_peek(id, peek)
    }

    pub fn icmp_getsockname(&self, id: IcmpSocketId) -> Result<SocketAddr, Errno> {
        self.icmp.lock().unwrap().getsockname(id)
    }

    pub fn icmp_poll_readiness(&self, id: IcmpSocketId) -> Readiness {
        self.icmp.lock().unwrap().poll_readiness(id)
    }

    pub fn icmp_unread_bytes(&self, id: IcmpSocketId) -> Result<usize, Errno> {
        self.icmp.lock().unwrap().unread_bytes(id)
    }

    pub fn icmp_close(&self, id: IcmpSocketId) -> Result<(), Errno> {
        self.icmp.lock().unwrap().close(id)
    }
}
