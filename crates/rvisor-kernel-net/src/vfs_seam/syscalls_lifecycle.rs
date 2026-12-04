use super::*;

impl NetSubsystem {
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
        let domain_u16 = u16::try_from(domain).map_err(|_| Errno::EAFNOSUPPORT)?;

        match domain_u16 {
            AF_INET | AF_INET6 => match decoded.sock_type {
                SOCK_STREAM => {
                    if protocol != 0 && protocol != IPPROTO_TCP {
                        return Err(Errno::EPROTONOSUPPORT);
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
                        Err(Errno::EPROTONOSUPPORT)
                    }
                }
                SOCK_RAW => Err(Errno::EPERM),
                _ => Err(Errno::ESOCKTNOSUPPORT),
            },
            AF_UNIX => {
                if protocol != 0 && protocol != i32::from(AF_UNIX) {
                    return Err(Errno::EPROTONOSUPPORT);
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
            _ => Err(Errno::EAFNOSUPPORT),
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
        let domain_u16 = u16::try_from(domain).map_err(|_| Errno::EAFNOSUPPORT)?;
        match domain_u16 {
            AF_UNIX => {}
            AF_INET | AF_INET6 => {
                if !matches!(decoded.sock_type, SOCK_STREAM | SOCK_DGRAM | SOCK_RAW) {
                    return Err(Errno::ESOCKTNOSUPPORT);
                }
                return Err(Errno::EOPNOTSUPP);
            }
            AF_NETLINK => return Err(Errno::EOPNOTSUPP),
            _ => return Err(Errno::EAFNOSUPPORT),
        }
        if protocol != 0 && protocol != i32::from(AF_UNIX) {
            return Err(Errno::EPROTONOSUPPORT);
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
                            Err(Errno::EEXIST) => Err(Errno::EADDRINUSE),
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
                InetSocketKey::Udp { .. } | InetSocketKey::Icmp { .. } => Err(Errno::EOPNOTSUPP),
            },
            ResolvedSocket::Unix(ep) => self.unix.listen(ep, backlog, creds),
            ResolvedSocket::Netlink(_) => Err(Errno::EOPNOTSUPP),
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
                InetSocketKey::Udp { .. } | InetSocketKey::Icmp { .. } => Err(Errno::EOPNOTSUPP),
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
            ResolvedSocket::Netlink(_) => Err(Errno::EOPNOTSUPP),
        }
    }

    pub(super) fn validate_unix_pathname_target(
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
            return Err(Errno::ECONNREFUSED);
        }
        self.unix.verify_pathname_vfs_ino(path, st.ino)
    }

    /// Connect socket `fd` to `addr` (`connect(2)`).
    ///
    /// For loopback TCP connections, the 3-way handshake completes synchronously and
    /// returns `Ok(())`. For external TCP connections still in `SYN_SENT`, returns
    /// `Err(Errno::EINPROGRESS)` so non-blocking callers return immediately and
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
                                    Err(Errno::EALREADY)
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
                                        Err(Errno::ECONNABORTED)
                                    }
                                }
                                _ => {
                                    self.connect_in_progress.write().unwrap().remove(&id);
                                    Ok(())
                                }
                            };
                        }
                        return match state {
                            Some(TcpState::SynSent) => Err(Errno::EALREADY),
                            Some(TcpState::Established)
                            | Some(TcpState::CloseWait)
                            | Some(TcpState::FinWait1)
                            | Some(TcpState::FinWait2) => Err(Errno::EISCONN),
                            _ => Err(Errno::EISCONN),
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
                        return Err(Errno::EINPROGRESS);
                    }
                    match self.stack.tcp_state(TcpSocketId::Conn(h)) {
                        Some(TcpState::Established) | Some(TcpState::CloseWait) => Ok(()),
                        Some(TcpState::SynSent) | Some(TcpState::SynReceived) => {
                            Err(Errno::EINPROGRESS)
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
                                        Errno::ECONNREFUSED
                                    }
                                }
                                _ => Errno::ECONNREFUSED,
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
                InetSocketKey::TcpConn { .. } => Err(Errno::EISCONN),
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
}
