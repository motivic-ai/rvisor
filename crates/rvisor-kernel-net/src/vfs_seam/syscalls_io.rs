use super::*;

impl NetSubsystem {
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
    pub(super) fn sendto_resolved(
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

    pub(super) fn recvfrom_resolved(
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
                return Err(Errno::EOPNOTSUPP);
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
                InetSocketKey::Icmp { .. } => Err(Errno::ENOTCONN),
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
}
