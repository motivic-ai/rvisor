use super::*;

impl TcpEngine {
    // ========================================================================
    // Socket Lifecycle: socket, bind, listen, accept, connect, send, recv, close
    // ========================================================================

    pub fn socket(&self, domain: u16) -> Result<TcpSocketId, Errno> {
        if domain != AF_INET && domain != AF_INET6 {
            return Err(Errno::EAFNOSUPPORT);
        }
        let mut ctrl = self.control.write().unwrap();
        let id = ctrl.next_id;
        ctrl.next_id = ctrl.next_id.checked_add(1).ok_or(Errno::ENOSPC)?;
        let sockopts = SocketOptions {
            rcvbuf: self.config.default_rcvbuf,
            sndbuf: self.config.default_sndbuf,
            ..Default::default()
        };
        ctrl.sockets.insert(
            id,
            ControlSocketState {
                id,
                domain: domain as u8,
                bound_ip: None,
                bound_port: 0,
                listening: false,
                any_destination: false,
                shutdown_rd: false,
                backlog: 0,
                syn_backlog: 128,
                accept_queue: VecDeque::new(),
                syn_children: Vec::new(),
                sockopts,
                quickack: false,
                linger2: DEFAULT_TCP_LINGER2_SECS,
                cc_algo: self.config.default_cc,
                defer_accept_secs: 0,
                syn_retries: 6,
                force_syn_cookies: false,
                sandbox_epoch: self.sandbox_epoch.load(Ordering::Acquire),
                promoted: None,
                inode: 0,
            },
        );
        Ok(TcpSocketId::Control(id))
    }

    /// Record the VFS socket inode (`FileDescription` handle) for `/proc/net/tcp{,6}`.
    pub fn set_inode(&self, sock: TcpSocketId, inode: u64) {
        match sock {
            TcpSocketId::Control(id) => {
                let promoted = {
                    let mut ctrl = self.control.write().unwrap();
                    let Some(s) = ctrl.sockets.get_mut(&id) else {
                        return;
                    };
                    s.inode = inode;
                    s.promoted
                };
                if let Some(h) = promoted {
                    self.lock_shard(h.shard as usize).set_inode(h, inode);
                }
            }
            TcpSocketId::Conn(h) => {
                self.lock_shard(h.shard as usize).set_inode(h, inode);
            }
        }
    }

    pub fn bind(&self, sock: TcpSocketId, addr: SocketAddr) -> Result<SocketAddr, Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        // Step 1: Validate socket state & family under control read lock, then drop lock so
        // shard checks never nest with `self.control`.
        let (reuse_addr, reuse_port, v6only) = {
            let ctrl = self.control.read().unwrap();
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.bound_port != 0 || s.any_destination {
                return Err(Errno::EINVAL);
            }
            if s.domain == AF_INET as u8 && addr.ip.version != 4 {
                return Err(Errno::EINVAL);
            }
            if s.domain == AF_INET6 as u8 && addr.ip.version != 6 {
                return Err(Errno::EINVAL);
            }
            if s.domain == AF_INET6 as u8
                && s.sockopts.ipv6_v6only
                && addr.ip.to_v4_mapped().is_some()
            {
                return Err(Errno::EADDRNOTAVAIL);
            }
            (
                s.sockopts.reuse_addr,
                s.sockopts.reuse_port,
                s.sockopts.ipv6_v6only,
            )
        };

        // Step 2: Check live shard connections (TIME_WAIT, FIN_WAIT2, ESTABLISHED, etc.)
        // without holding `self.control`.
        let shard_ports = if addr.port == 0 {
            self.collect_shard_local_ports()
        } else {
            if self.has_shard_port_conflict(&addr.ip, addr.port, reuse_addr, reuse_port, v6only) {
                return Err(Errno::EADDRINUSE);
            }
            Vec::new()
        };

        // Step 3: Commit binding under `self.control` write lock.
        let mut ctrl = self.control.write().unwrap();
        let (reuse_addr, reuse_port) = {
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.bound_port != 0 || s.any_destination {
                return Err(Errno::EINVAL);
            }
            (s.sockopts.reuse_addr, s.sockopts.reuse_port)
        };

        let port = if addr.port == 0 {
            ctrl.alloc_ephemeral_port(&addr.ip, &shard_ports)
                .map_err(|_| Errno::EADDRINUSE)?
        } else {
            // Check port conflicts against unpromoted control sockets (promoted sockets were
            // checked against their live TCP state in Step 2).
            let key = (addr.ip.version, addr.ip.bytes, addr.port);
            if let Some(holders) = ctrl.bound_ports.get(&key)
                && !holders.is_empty()
            {
                let all_allow_reuse = holders.iter().all(|&hid| {
                    ctrl.sockets
                        .get(&hid)
                        .map(|h| {
                            h.promoted.is_some()
                                || (reuse_port && h.sockopts.reuse_port)
                                || (reuse_addr && h.sockopts.reuse_addr && !h.listening)
                        })
                        .unwrap_or(true)
                });
                if !all_allow_reuse {
                    return Err(Errno::EADDRINUSE);
                }
            }
            addr.port
        };

        ctrl.bound_ports
            .entry((addr.ip.version, addr.ip.bytes, port))
            .or_default()
            .push(id);
        let s = ctrl.sockets.get_mut(&id).unwrap();
        s.bound_ip = Some(addr.ip);
        s.bound_port = port;
        Ok(SocketAddr::new(addr.ip, port))
    }

    pub fn listen(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let max_backlog = self.somaxconn.load(Ordering::Relaxed);
        let eff_backlog = backlog.clamp(1, max_backlog);

        let needs_port_hint = {
            let ctrl = self.control.read().unwrap();
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.any_destination {
                return Err(Errno::EINVAL);
            }
            s.bound_port == 0
        };
        let shard_ports = if needs_port_hint {
            self.collect_shard_local_ports()
        } else {
            Vec::new()
        };

        let mut ctrl = self.control.write().unwrap();

        let (needs_port, ip) = {
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            if s.promoted.is_some() || s.any_destination {
                return Err(Errno::EINVAL);
            }
            let default_ip = if s.domain == AF_INET as u8 {
                IpAddrBytes::UNSPEC_V4
            } else {
                IpAddrBytes::UNSPEC_V6
            };
            (s.bound_port == 0, s.bound_ip.unwrap_or(default_ip))
        };

        if needs_port {
            let port = ctrl.alloc_ephemeral_port(&ip, &shard_ports)?;
            ctrl.bound_ports
                .entry((ip.version, ip.bytes, port))
                .or_default()
                .push(id);
            let s = ctrl.sockets.get_mut(&id).unwrap();
            s.bound_ip = Some(ip);
            s.bound_port = port;
        }

        let s = ctrl.sockets.get_mut(&id).unwrap();
        s.listening = true;
        s.shutdown_rd = false;
        s.backlog = eff_backlog;
        s.syn_backlog = eff_backlog.max(1);
        Ok(())
    }

    /// Listen for connections to any destination address and port, for a gateway that
    /// terminates flows addressed to hosts the stack does not own. A bound listener that matches
    /// a SYN still wins. An accepted connection's local address ([`Self::getsockname`]) is the
    /// destination the peer dialled. `sock` must be unbound; it takes no port.
    pub fn listen_any_destination(&self, sock: TcpSocketId, backlog: u32) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let max_backlog = self.somaxconn.load(Ordering::Relaxed);
        let eff_backlog = backlog.clamp(1, max_backlog);
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        if s.promoted.is_some() || s.listening || s.bound_port != 0 {
            return Err(Errno::EINVAL);
        }
        s.listening = true;
        s.any_destination = true;
        s.shutdown_rd = false;
        s.backlog = eff_backlog;
        s.syn_backlog = eff_backlog;
        Ok(())
    }

    /// Pop the next established child connection from a listener's accept queue.
    pub fn accept(&self, sock: TcpSocketId) -> Result<(TcpSocketId, SocketAddr), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let child = {
            let mut ctrl = self.control.write().unwrap();
            let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
            if !s.listening {
                return Err(Errno::EINVAL);
            }
            if let Some(c) = s.accept_queue.pop_front() {
                c
            } else if s.shutdown_rd {
                return Err(Errno::EINVAL);
            } else {
                return Err(Errno::EAGAIN);
            }
        };
        // Lock ONLY the child's shard after dropping `control` lock!
        let mut shard = self.lock_shard(child.shard as usize);
        shard.mark_accepted(child);
        let tuple = shard.tuple(child).ok_or(Errno::ECONNABORTED)?;
        let peer = SocketAddr::new(tuple.remote_addr(), tuple.remote_port);
        Ok((TcpSocketId::Conn(child), peer))
    }

    /// Active open (`connect`) with RFC 3493 dual-stack resolution and ephemeral port selection.
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        &self,
        sock: TcpSocketId,
        remote: SocketAddr,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<ConnHandle, Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EISCONN);
        };

        // Snapshot live shard local ports before acquiring `self.control` when an ephemeral
        // port will be allocated, preserving the strict control/shard lock non-nesting rule.
        let needs_ephemeral = {
            let ctrl = self.control.read().unwrap();
            let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
            !s.listening && s.promoted.is_none() && s.bound_port == 0
        };
        let shard_ports = if needs_ephemeral {
            self.collect_shard_local_ports()
        } else {
            Vec::new()
        };

        // Step 1: Validate dual-stack addressing & allocate ephemeral port under control lock.
        let (
            local_ip,
            local_port,
            wire_remote_ip,
            domain,
            opts_row,
            rcvbuf,
            sndbuf,
            cc_algo,
            ttl,
            inode,
        ) = {
            let mut ctrl = self.control.write().unwrap();
            let (domain, bound_ip, bound_port, v6only, listening, promoted) = {
                let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
                (
                    s.domain,
                    s.bound_ip,
                    s.bound_port,
                    s.sockopts.ipv6_v6only,
                    s.listening,
                    s.promoted,
                )
            };
            if listening {
                return Err(Errno::EINVAL);
            }
            if let Some(h) = promoted {
                return Ok(h);
            }

            // Resolve wire IP version (RFC 3493 IPv4-mapped IPv6 handling!).
            // On Linux, connecting TCP to an unspecified address (`0.0.0.0`, `::`,
            // or `::ffff:0.0.0.0`) targets loopback (`127.0.0.1` / `::1`).
            let (wire_remote_ip, resolved_local_ip) = if domain == AF_INET as u8 {
                if remote.ip.version != 4 {
                    return Err(Errno::EAFNOSUPPORT);
                }
                let eff_remote = if remote.ip.is_unspecified() {
                    IpAddrBytes::LOOPBACK_V4
                } else {
                    remote.ip
                };
                let lip = match bound_ip {
                    Some(ip) if !ip.is_unspecified() => ip,
                    _ if eff_remote.is_loopback() => IpAddrBytes::LOOPBACK_V4,
                    _ => IpAddrBytes::from_v4(default_local_v4),
                };
                (eff_remote, lip)
            } else {
                // AF_INET6 socket:
                if remote.ip.version == 4 {
                    return Err(Errno::EAFNOSUPPORT);
                }
                if let Some(mapped_v4) = remote.ip.to_v4_mapped() {
                    if v6only {
                        return Err(Errno::ENETUNREACH);
                    }
                    let eff_v4 = if mapped_v4.is_unspecified() {
                        Ipv4Addr::LOCALHOST
                    } else {
                        mapped_v4
                    };
                    // If bound to a pure IPv6 non-wildcard address, cannot connect to IPv4!
                    let lip = match bound_ip {
                        Some(bip) if !bip.is_unspecified() => {
                            let Some(bound_v4) = bip.to_v4_mapped() else {
                                return Err(Errno::ENETUNREACH);
                            };
                            if bound_v4.is_unspecified() {
                                if eff_v4.is_loopback() {
                                    IpAddrBytes::LOOPBACK_V4
                                } else {
                                    IpAddrBytes::from_v4(default_local_v4)
                                }
                            } else {
                                IpAddrBytes::from_v4(bound_v4)
                            }
                        }
                        _ => {
                            if eff_v4.is_loopback() {
                                IpAddrBytes::LOOPBACK_V4
                            } else {
                                IpAddrBytes::from_v4(default_local_v4)
                            }
                        }
                    };
                    (IpAddrBytes::from_v4(eff_v4), lip)
                } else {
                    let eff_remote = if remote.ip.is_unspecified() {
                        IpAddrBytes::LOOPBACK_V6
                    } else {
                        remote.ip
                    };
                    // Pure IPv6 destination: reject if bound to IPv4-mapped address!
                    let lip = match bound_ip {
                        Some(bip) if bip.to_v4_mapped().is_some() => {
                            return Err(Errno::EAFNOSUPPORT);
                        }
                        Some(bip) if !bip.is_unspecified() => bip,
                        _ if eff_remote.is_loopback() => IpAddrBytes::LOOPBACK_V6,
                        _ => IpAddrBytes::v6(default_local_v6),
                    };
                    (eff_remote, lip)
                }
            };

            let local_port = if bound_port != 0 {
                bound_port
            } else {
                let p = ctrl.alloc_ephemeral_port(&resolved_local_ip, &shard_ports)?;
                ctrl.bound_ports
                    .entry((resolved_local_ip.version, resolved_local_ip.bytes, p))
                    .or_default()
                    .push(id);
                let s = ctrl.sockets.get_mut(&id).unwrap();
                s.bound_ip = Some(resolved_local_ip);
                s.bound_port = p;
                p
            };

            let s = ctrl.sockets.get(&id).unwrap();
            let ttl = if wire_remote_ip.version == 4 {
                s.sockopts.ip_ttl.clamp(1, 255) as u8
            } else {
                s.sockopts.ipv6_unicast_hops.clamp(1, 255) as u8
            };
            (
                resolved_local_ip,
                local_port,
                wire_remote_ip,
                domain,
                s.to_tcp_opts_row(),
                s.sockopts.rcvbuf,
                s.sockopts.sndbuf,
                s.cc_algo,
                ttl,
                s.inode,
            )
        };

        // Step 2: Allocate & initiate connect inside target flow-hash shard (control lock dropped!).
        let shard_idx = self.shard_for_tuple(&local_ip, local_port, &wire_remote_ip, remote.port);
        let epoch = self.sandbox_epoch();
        let h = {
            let mut shard = self.lock_shard(shard_idx);
            // Publish `shard_active` with `SeqCst` *before* `initiate_connect` arms any RTO timer
            // so `park_timers` (`reset_timer_armed(SeqCst)` + `next_timer_deadline_us` `SeqCst`
            // load) can never observe `shard_active == false` after `arm_timer` runs.
            self.shard_active[shard_idx].store(true, Ordering::SeqCst);
            let h = shard.alloc_slot(rcvbuf, sndbuf);
            if inode != 0 {
                shard.set_inode(h, inode);
            }
            let _ = shard.set_opts_row(h, opts_row, now_us, sink);
            let _ = shard.set_congestion_algo(h, cc_algo);
            let _ = shard.set_ttl(h, ttl);
            shard.initiate_connect(
                h,
                local_ip,
                local_port,
                wire_remote_ip,
                remote.port,
                domain,
                epoch,
                now_us,
                sink,
            )?;
            h
        };

        // Step 3: Record promotion in control table (shard lock dropped!).
        {
            let mut ctrl = self.control.write().unwrap();
            let extra = if let Some(s) = ctrl.sockets.get_mut(&id) {
                s.promoted = Some(h);
                let mut e = TcpConnExtraOpts::from_options(&s.sockopts);
                e.tcp_linger2 = s.linger2;
                e
            } else {
                TcpConnExtraOpts::default()
            };
            if !extra.is_default() {
                ctrl.conn_extra_opts.insert(h, extra);
            }
        }
        Ok(h)
    }

    pub fn send(
        &self,
        sock: TcpSocketId,
        data: &[u8],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        let Some(h) = self.resolve_conn(sock) else {
            return Err(Errno::EPIPE);
        };
        self.lock_shard(h.shard as usize)
            .send(h, data, now_us, sink)
    }

    pub fn recv(
        &self,
        sock: TcpSocketId,
        dst: &mut [u8],
        peek: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        let Some(h) = self.resolve_conn(sock) else {
            return Err(Errno::ENOTCONN);
        };
        self.lock_shard(h.shard as usize)
            .recv(h, dst, peek, now_us, sink)
    }

    pub fn shutdown(
        &self,
        sock: TcpSocketId,
        shut_rd: bool,
        shut_wr: bool,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<DeferredActions, Errno> {
        let mut actions = DeferredActions::new();
        if let Some(h) = self.resolve_conn(sock) {
            if matches!(self.state(sock), Some(TcpState::TimeWait)) {
                return Err(Errno::ENOTCONN);
            }
            self.lock_shard(h.shard as usize).shutdown(
                h,
                shut_rd,
                shut_wr,
                now_us,
                sink,
                &mut actions,
            )?;
            return Ok(actions);
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        if s.listening {
            if !shut_rd {
                return Ok(actions);
            }
            s.shutdown_rd = true;
            let accept_queue = std::mem::take(&mut s.accept_queue);
            let syn_children = std::mem::take(&mut s.syn_children);
            drop(ctrl);
            for child in accept_queue {
                self.lock_shard(child.shard as usize).abort_with_rst(
                    child,
                    now_us,
                    sink,
                    &mut actions,
                );
            }
            for child in syn_children {
                self.lock_shard(child.shard as usize).abort_with_rst(
                    child,
                    now_us,
                    sink,
                    &mut actions,
                );
            }
            actions.push_wake(sock.wait_token(), Readiness::IN | Readiness::HUP);
            return Ok(actions);
        }
        Err(Errno::ENOTCONN)
    }

    /// Clean up a failed `connect()` on a control socket: free the promoted shard slot,
    /// release any bound local port, and reset the control socket back to unconnected so
    /// subsequent `bind()` / `connect()` calls succeed.
    pub fn disconnect_failed_connect(&self, sock: TcpSocketId) -> Option<ConnHandle> {
        let TcpSocketId::Control(id) = sock else {
            return None;
        };
        let promoted = {
            let mut ctrl = self.control.write().unwrap();
            let (h, bound_ip, bound_port) = {
                let s = ctrl.sockets.get_mut(&id)?;
                let h = s.promoted.take()?;
                let bip = s.bound_ip.take();
                let bp = s.bound_port;
                s.bound_port = 0;
                (h, bip, bp)
            };
            ctrl.conn_extra_opts.remove(&h);
            if bound_port != 0
                && let Some(ip) = bound_ip
                && let Some(vec) = ctrl
                    .bound_ports
                    .get_mut(&(ip.version, ip.bytes, bound_port))
            {
                vec.retain(|&x| x != id);
                if vec.is_empty() {
                    ctrl.bound_ports.remove(&(ip.version, ip.bytes, bound_port));
                }
            }
            h
        };
        self.lock_shard(promoted.shard as usize).free_slot(promoted);
        Some(promoted)
    }

    pub fn close(
        &self,
        sock: TcpSocketId,
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<DeferredActions, Errno> {
        let mut actions = DeferredActions::new();
        match sock {
            TcpSocketId::Conn(h) => {
                self.lock_shard(h.shard as usize)
                    .close(h, now_us, sink, &mut actions)?;
                self.control.write().unwrap().conn_extra_opts.remove(&h);
                Ok(actions)
            }
            TcpSocketId::Control(id) => {
                let removed = {
                    let mut ctrl = self.control.write().unwrap();
                    let s = ctrl.sockets.remove(&id).ok_or(Errno::EBADF)?;
                    if let Some(h) = s.promoted {
                        ctrl.conn_extra_opts.remove(&h);
                    }
                    if s.bound_port != 0
                        && let Some(ip) = s.bound_ip
                        && let Some(vec) =
                            ctrl.bound_ports
                                .get_mut(&(ip.version, ip.bytes, s.bound_port))
                    {
                        vec.retain(|&x| x != id);
                        if vec.is_empty() {
                            ctrl.bound_ports
                                .remove(&(ip.version, ip.bytes, s.bound_port));
                        }
                    }
                    s
                };
                // Close promoted connection or abort any unaccepted / half-open listener children
                // with RST (control lock dropped!).
                if let Some(h) = removed.promoted {
                    let _ = self
                        .lock_shard(h.shard as usize)
                        .close(h, now_us, sink, &mut actions);
                }
                for child in removed.accept_queue {
                    self.lock_shard(child.shard as usize).abort_with_rst(
                        child,
                        now_us,
                        sink,
                        &mut actions,
                    );
                }
                for child in removed.syn_children {
                    self.lock_shard(child.shard as usize).abort_with_rst(
                        child,
                        now_us,
                        sink,
                        &mut actions,
                    );
                }
                actions.push_wake(TcpSocketId::Control(id).wait_token(), Readiness::HUP);
                Ok(actions)
            }
        }
    }

    pub fn state(&self, sock: TcpSocketId) -> Option<TcpState> {
        if let Some(h) = self.resolve_conn(sock) {
            return self.lock_shard(h.shard as usize).state(h);
        }
        let TcpSocketId::Control(id) = sock else {
            return None;
        };
        let ctrl = self.control.read().unwrap();
        ctrl.sockets.get(&id).map(|s| {
            if s.listening && !s.shutdown_rd {
                TcpState::Listen
            } else {
                TcpState::Closed
            }
        })
    }

    pub fn local_addr(&self, sock: TcpSocketId) -> Option<SocketAddr> {
        if let Some(h) = self.resolve_conn(sock) {
            let t = self.lock_shard(h.shard as usize).tuple(h)?;
            return Some(SocketAddr::new(t.local_addr(), t.local_port));
        }
        let TcpSocketId::Control(id) = sock else {
            return None;
        };
        let ctrl = self.control.read().unwrap();
        let s = ctrl.sockets.get(&id)?;
        Some(SocketAddr::new(
            s.bound_ip.unwrap_or(if s.domain == AF_INET as u8 {
                IpAddrBytes::UNSPEC_V4
            } else {
                IpAddrBytes::UNSPEC_V6
            }),
            s.bound_port,
        ))
    }

    pub fn peer_addr(&self, sock: TcpSocketId) -> Option<SocketAddr> {
        let h = self.resolve_conn(sock)?;
        let t = self.lock_shard(h.shard as usize).tuple(h)?;
        if t.remote_port == 0 {
            None
        } else {
            Some(SocketAddr::new(t.remote_addr(), t.remote_port))
        }
    }

    /// Return the local bound address of `sock` (`getsockname(2)`), mapping dual-stack
    /// IPv4 connections on `AF_INET6` sockets to RFC 4291 IPv4-mapped IPv6 addresses.
    pub fn getsockname(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        if let Some(h) = self.resolve_conn(sock) {
            let t = self
                .lock_shard(h.shard as usize)
                .tuple(h)
                .ok_or(Errno::EBADF)?;
            let ip = if t.domain == AF_INET6 as u8 && t.ip_version == 4 {
                IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(t.local_addr().v4_octets()))
            } else {
                t.local_addr()
            };
            return Ok(SocketAddr::new(ip, t.local_port));
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let ctrl = self.control.read().unwrap();
        let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
        let ip = s.bound_ip.unwrap_or(if s.domain == AF_INET as u8 {
            IpAddrBytes::UNSPEC_V4
        } else {
            IpAddrBytes::UNSPEC_V6
        });
        let ip = if s.domain == AF_INET6 as u8 && ip.version == 4 {
            IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(ip.v4_octets()))
        } else {
            ip
        };
        Ok(SocketAddr::new(ip, s.bound_port))
    }

    /// Return the connected peer address of `sock` (`getpeername(2)`), mapping dual-stack
    /// IPv4 peers on `AF_INET6` sockets to RFC 4291 IPv4-mapped IPv6 addresses.
    pub fn getpeername(&self, sock: TcpSocketId) -> Result<SocketAddr, Errno> {
        if let Some(h) = self.resolve_conn(sock) {
            let shard = self.lock_shard(h.shard as usize);
            let state = shard.state(h).ok_or(Errno::EBADF)?;
            let t = shard.tuple(h).ok_or(Errno::EBADF)?;
            if t.remote_port == 0
                || matches!(
                    state,
                    TcpState::Closed | TcpState::Listen | TcpState::SynSent
                )
            {
                return Err(Errno::ENOTCONN);
            }
            let ip = if t.domain == AF_INET6 as u8 && t.ip_version == 4 {
                IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(t.remote_addr().v4_octets()))
            } else {
                t.remote_addr()
            };
            return Ok(SocketAddr::new(ip, t.remote_port));
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let ctrl = self.control.read().unwrap();
        if !ctrl.sockets.contains_key(&id) {
            return Err(Errno::EBADF);
        }
        Err(Errno::ENOTCONN)
    }

    /// Return the number of unread bytes in `sock`'s receive buffer (`FIONREAD`/`SIOCINQ`).
    ///
    /// Matches Linux `tcp_ioctl(SIOCINQ)`: returns `EINVAL` on a listening socket.
    /// Check whether `TCP_INQ` cmsg reporting is enabled on `sock`.
    pub fn tcp_inq_enabled(&self, sock: TcpSocketId) -> bool {
        if let Some(h) = self.resolve_conn(sock) {
            return self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .is_some_and(|e| e.tcp_inq);
        }
        let TcpSocketId::Control(id) = sock else {
            return false;
        };
        self.control
            .read()
            .unwrap()
            .sockets
            .get(&id)
            .is_some_and(|s| s.sockopts.tcp_inq)
    }

    /// Check whether `SO_TIMESTAMP` cmsg reporting is enabled on `sock`.
    pub fn tcp_timestamp_enabled(&self, sock: TcpSocketId) -> bool {
        if let Some(h) = self.resolve_conn(sock) {
            return self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .is_some_and(|e| e.timestamp);
        }
        let TcpSocketId::Control(id) = sock else {
            return false;
        };
        self.control
            .read()
            .unwrap()
            .sockets
            .get(&id)
            .is_some_and(|s| s.sockopts.timestamp)
    }

    pub fn unread_bytes(&self, sock: TcpSocketId) -> Result<usize, Errno> {
        if let Some(h) = self.resolve_conn(sock) {
            return self
                .lock_shard(h.shard as usize)
                .unread_bytes(h)
                .ok_or(Errno::EBADF);
        }
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let ctrl = self.control.read().unwrap();
        let s = ctrl.sockets.get(&id).ok_or(Errno::EBADF)?;
        if s.listening {
            return Err(Errno::EINVAL);
        }
        Ok(0)
    }

    pub fn poll_readiness(&self, sock: TcpSocketId) -> Readiness {
        if let Some(h) = self.resolve_conn(sock) {
            return self.lock_shard(h.shard as usize).poll_readiness(h);
        }
        let TcpSocketId::Control(id) = sock else {
            return Readiness::NVAL;
        };
        let ctrl = self.control.read().unwrap();
        let Some(s) = ctrl.sockets.get(&id) else {
            return Readiness::NVAL;
        };
        if s.listening {
            let mut r = Readiness::EMPTY;
            if !s.accept_queue.is_empty() {
                r |= Readiness::IN;
            }
            if s.shutdown_rd {
                r |= Readiness::IN | Readiness::HUP;
            }
            return r;
        }
        Readiness::OUT | Readiness::HUP
    }

    pub fn tcp_info(&self, sock: TcpSocketId, now_us: u64) -> Option<TcpInfo> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).tcp_info(h, now_us)
    }

    pub fn hot_row(&self, sock: TcpSocketId) -> Option<TcpHotRow> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).hot_row(h)
    }

    pub fn warm_row(&self, sock: TcpSocketId) -> Option<SackCubicRackRow> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).warm_row(h)
    }

    pub fn tuple_row(&self, sock: TcpSocketId) -> Option<ConnTupleRow> {
        let h = self.resolve_conn(sock)?;
        self.lock_shard(h.shard as usize).tuple(h)
    }

    /// Force SYN cookies on a specific listener (for deterministic SYN cookie testing).
    pub fn set_listener_force_syn_cookies(
        &self,
        sock: TcpSocketId,
        enabled: bool,
    ) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        s.force_syn_cookies = enabled;
        Ok(())
    }

    /// Set custom SYN-queue backlog cap on a listener (for testing SYN-queue overflow -> SYN cookies).
    pub fn set_listener_syn_backlog(&self, sock: TcpSocketId, cap: u32) -> Result<(), Errno> {
        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EINVAL);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        s.syn_backlog = cap;
        Ok(())
    }
}
