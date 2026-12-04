use super::*;
use crate::sockopt;

#[inline]
fn write_trunc_i32(out: &mut [u8], value: i32) -> usize {
    let bytes = value.to_ne_bytes();
    let n = out.len().min(bytes.len());
    out[..n].copy_from_slice(&bytes[..n]);
    n
}

/// Returns true for `IPPROTO_TCP` integer socket options whose Linux `do_tcp_getsockopt`
/// truncates the 4-byte integer result to `min(optlen, sizeof(int))` instead of failing
/// with `EINVAL` on sub-4-byte buffers.
#[inline]
const fn is_tcp_int_sockopt(optname: i32) -> bool {
    matches!(optname, 1..=10 | 12 | 18 | 36)
}

impl TcpEngine {
    // ========================================================================
    // Socket Options (`setsockopt` / `getsockopt` bridging `crate::sockopt`)
    // ========================================================================

    pub fn setsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        val: &[u8],
        now_us: u64,
        sink: &mut impl TxFrameSink,
    ) -> Result<(), Errno> {
        // Extended TCP options beyond the 27-entry core `sockopt/` registry:
        if level == IPPROTO_TCP {
            match optname {
                TCP_QUICKACK => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let on = i32::from_ne_bytes(val[..4].try_into().unwrap()) != 0;
                    if let Some(h) = self.resolve_conn(sock) {
                        let mut shard = self.lock_shard(h.shard as usize);
                        let mut o = shard.opts_row(h).ok_or(Errno::EBADF)?;
                        if on {
                            o.opt_flags |= OPT_FLAG_QUICKACK;
                        } else {
                            o.opt_flags &= !OPT_FLAG_QUICKACK;
                        }
                        return shard.set_opts_row(h, o, now_us, sink);
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?.quickack = on;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_LINGER2 => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let raw = i32::from_ne_bytes(val[..4].try_into().unwrap());
                    let stored = if raw < 0 {
                        -1
                    } else if raw == 0 || raw > DEFAULT_TCP_LINGER2_SECS {
                        DEFAULT_TCP_LINGER2_SECS
                    } else {
                        raw
                    };
                    if let Some(h) = self.resolve_conn(sock) {
                        {
                            let shard = self.lock_shard(h.shard as usize);
                            shard.opts_row(h).ok_or(Errno::EBADF)?;
                        }
                        let mut ctrl = self.control.write().unwrap();
                        let entry = ctrl.conn_extra_opts.entry(h).or_default();
                        entry.tcp_linger2 = stored;
                        if entry.is_default() {
                            ctrl.conn_extra_opts.remove(&h);
                        }
                        return Ok(());
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?.linger2 = stored;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_CONGESTION => {
                    let s = core::str::from_utf8(val).map_err(|_| Errno::EINVAL)?;
                    let algo = CongestionAlgo::parse_name(s).ok_or(Errno::ENOENT)?;
                    if let Some(h) = self.resolve_conn(sock) {
                        return self
                            .lock_shard(h.shard as usize)
                            .set_congestion_algo(h, algo);
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?.cc_algo = algo;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_DEFER_ACCEPT => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let secs = i32::from_ne_bytes(val[..4].try_into().unwrap()).max(0) as u32;
                    if let Some(h) = self.resolve_conn(sock) {
                        {
                            let shard = self.lock_shard(h.shard as usize);
                            shard.opts_row(h).ok_or(Errno::EBADF)?;
                        }
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.conn_extra_opts.entry(h).or_default().tcp_defer_accept = secs;
                        if let TcpSocketId::Control(id) = sock
                            && let Some(s) = ctrl.sockets.get_mut(&id)
                        {
                            s.defer_accept_secs = secs;
                            s.sockopts.tcp_defer_accept = secs;
                        }
                        return Ok(());
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
                        s.defer_accept_secs = secs;
                        s.sockopts.tcp_defer_accept = secs;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                TCP_SYNCNT => {
                    if val.len() < 4 {
                        return Err(Errno::EINVAL);
                    }
                    let cnt = i32::from_ne_bytes(val[..4].try_into().unwrap());
                    if !(1..=127).contains(&cnt) {
                        return Err(Errno::EINVAL);
                    }
                    if let Some(h) = self.resolve_conn(sock) {
                        {
                            let mut shard = self.lock_shard(h.shard as usize);
                            let mut o = shard.opts_row(h).ok_or(Errno::EBADF)?;
                            o.syn_retries = cnt as u8;
                            shard.set_opts_row(h, o, now_us, sink)?;
                        }
                        let mut ctrl = self.control.write().unwrap();
                        ctrl.conn_extra_opts.entry(h).or_default().tcp_syncnt = cnt as u8;
                        if let TcpSocketId::Control(id) = sock
                            && let Some(s) = ctrl.sockets.get_mut(&id)
                        {
                            s.syn_retries = cnt as u8;
                            s.sockopts.tcp_syncnt = cnt as u8;
                        }
                        return Ok(());
                    }
                    if let TcpSocketId::Control(id) = sock {
                        let mut ctrl = self.control.write().unwrap();
                        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
                        s.syn_retries = cnt as u8;
                        s.sockopts.tcp_syncnt = cnt as u8;
                        return Ok(());
                    }
                    return Err(Errno::EBADF);
                }
                _ => {}
            }
        }

        if let Some(h) = self.resolve_conn(sock) {
            let prev_extra = self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .copied()
                .unwrap_or_default();
            let new_extra = {
                let mut shard = self.lock_shard(h.shard as usize);
                let tuple = shard.tuple(h).ok_or(Errno::EBADF)?;
                let o_row = shard.opts_row(h).ok_or(Errno::EBADF)?;
                let meta = shard.buf_meta_row(h).ok_or(Errno::EBADF)?;
                let mut adapter = ConnSockoptAdapter::from_rows(
                    &tuple,
                    &o_row,
                    &meta,
                    &prev_extra,
                    shard.tcp_info(h, now_us),
                );
                sockopt::setsockopt(&mut adapter, level, optname, val)?;
                let new_row = adapter.to_opts_row(o_row);
                shard.set_opts_row(h, new_row, now_us, sink)?;
                if adapter.sndbuf_changed {
                    shard.set_sndbuf(h, adapter.opts.sndbuf)?;
                }
                if adapter.rcvbuf_changed {
                    shard.set_rcvbuf(h, adapter.opts.rcvbuf, now_us, sink)?;
                }
                let new_ttl = if tuple.ip_version == 4 {
                    adapter.opts.ip_ttl.clamp(1, 255) as u8
                } else {
                    adapter.opts.ipv6_unicast_hops.clamp(1, 255) as u8
                };
                if new_ttl != tuple.ttl {
                    shard.set_ttl(h, new_ttl)?;
                }
                let mut extra = TcpConnExtraOpts::from_options(&adapter.opts);
                extra.tcp_linger2 = prev_extra.tcp_linger2;
                extra
            };
            if new_extra != prev_extra {
                let mut ctrl = self.control.write().unwrap();
                if new_extra.is_default() {
                    ctrl.conn_extra_opts.remove(&h);
                } else {
                    ctrl.conn_extra_opts.insert(h, new_extra);
                }
            }
            return Ok(());
        }

        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        let mut adapter = ControlSockoptAdapter { state: s };
        sockopt::setsockopt(&mut adapter, level, optname, val)
    }

    pub fn getsockopt(
        &self,
        sock: TcpSocketId,
        level: i32,
        optname: i32,
        out: &mut [u8],
        now_us: u64,
    ) -> Result<usize, Errno> {
        if level == IPPROTO_TCP {
            match optname {
                TCP_QUICKACK => {
                    let on = if let Some(h) = self.resolve_conn(sock) {
                        let o = self
                            .lock_shard(h.shard as usize)
                            .opts_row(h)
                            .ok_or(Errno::EBADF)?;
                        (o.opt_flags & OPT_FLAG_QUICKACK) != 0
                    } else if let TcpSocketId::Control(id) = sock {
                        self.control
                            .read()
                            .unwrap()
                            .sockets
                            .get(&id)
                            .ok_or(Errno::EBADF)?
                            .quickack
                    } else {
                        return Err(Errno::EBADF);
                    };
                    return Ok(write_trunc_i32(out, i32::from(on)));
                }
                TCP_LINGER2 => {
                    let linger2 = if let Some(h) = self.resolve_conn(sock) {
                        {
                            let shard = self.lock_shard(h.shard as usize);
                            shard.opts_row(h).ok_or(Errno::EBADF)?;
                        }
                        self.control
                            .read()
                            .unwrap()
                            .conn_extra_opts
                            .get(&h)
                            .map_or(DEFAULT_TCP_LINGER2_SECS, |e| e.tcp_linger2)
                    } else if let TcpSocketId::Control(id) = sock {
                        self.control
                            .read()
                            .unwrap()
                            .sockets
                            .get(&id)
                            .ok_or(Errno::EBADF)?
                            .linger2
                    } else {
                        return Err(Errno::EBADF);
                    };
                    return Ok(write_trunc_i32(out, linger2));
                }
                TCP_CONGESTION => {
                    let algo = if let Some(h) = self.resolve_conn(sock) {
                        let t = self
                            .lock_shard(h.shard as usize)
                            .tuple(h)
                            .ok_or(Errno::EBADF)?;
                        CongestionAlgo::from_u8(t.cc_algo)
                    } else if let TcpSocketId::Control(id) = sock {
                        self.control
                            .read()
                            .unwrap()
                            .sockets
                            .get(&id)
                            .ok_or(Errno::EBADF)?
                            .cc_algo
                    } else {
                        return Err(Errno::EBADF);
                    };
                    let bytes = algo.as_str().as_bytes();
                    const TCP_CA_NAME_MAX: usize = 16;
                    let mut buf = [0u8; TCP_CA_NAME_MAX];
                    let copy_n = bytes.len().min(TCP_CA_NAME_MAX - 1);
                    buf[..copy_n].copy_from_slice(&bytes[..copy_n]);
                    let n = out.len().min(TCP_CA_NAME_MAX);
                    out[..n].copy_from_slice(&buf[..n]);
                    return Ok(n);
                }
                _ => {}
            }
        }

        if let Some(h) = self.resolve_conn(sock) {
            let extra = self
                .control
                .read()
                .unwrap()
                .conn_extra_opts
                .get(&h)
                .copied()
                .unwrap_or_default();
            let mut shard = self.lock_shard(h.shard as usize);
            let tuple = shard.tuple(h).ok_or(Errno::EBADF)?;
            let o_row = shard.opts_row(h).ok_or(Errno::EBADF)?;
            let meta = shard.buf_meta_row(h).ok_or(Errno::EBADF)?;
            let info = shard.tcp_info(h, now_us);
            let mut adapter = ConnSockoptAdapter::from_rows(&tuple, &o_row, &meta, &extra, info);
            if level == crate::abi::SOL_SOCKET && optname == 4
            /* SO_ERROR */
            {
                adapter.opts.last_error = shard.take_last_error(h);
            }
            if level == IPPROTO_TCP && optname == 2
            /* TCP_MAXSEG */
            && let Some(ti) = info
                && ti.tcpi_snd_mss > 0
            {
                adapter.opts.tcp_maxseg = ti.tcpi_snd_mss as i32;
            }
            if level == IPPROTO_TCP && is_tcp_int_sockopt(optname) && out.len() < 4 {
                let mut tmp = [0u8; 4];
                let got = sockopt::getsockopt(&mut adapter, level, optname, &mut tmp)?;
                let n = out.len().min(got);
                out[..n].copy_from_slice(&tmp[..n]);
                return Ok(n);
            }
            return sockopt::getsockopt(&mut adapter, level, optname, out);
        }

        let TcpSocketId::Control(id) = sock else {
            return Err(Errno::EBADF);
        };
        let mut ctrl = self.control.write().unwrap();
        let s = ctrl.sockets.get_mut(&id).ok_or(Errno::EBADF)?;
        let mut adapter = ControlSockoptAdapter { state: s };
        if level == IPPROTO_TCP && is_tcp_int_sockopt(optname) && out.len() < 4 {
            let mut tmp = [0u8; 4];
            let got = sockopt::getsockopt(&mut adapter, level, optname, &mut tmp)?;
            let n = out.len().min(got);
            out[..n].copy_from_slice(&tmp[..n]);
            return Ok(n);
        }
        sockopt::getsockopt(&mut adapter, level, optname, out)
    }

    // ========================================================================
}

// ============================================================================
// SockoptTarget Adapters for `crate::sockopt::setsockopt` / `getsockopt`
// ============================================================================

struct ControlSockoptAdapter<'a> {
    state: &'a mut ControlSocketState,
}

impl SockoptTarget for ControlSockoptAdapter<'_> {
    fn domain(&self) -> i32 {
        self.state.domain as i32
    }
    fn sock_type(&self) -> i32 {
        SOCK_STREAM
    }
    fn protocol(&self) -> i32 {
        IPPROTO_TCP
    }
    fn is_listening(&self) -> bool {
        self.state.listening && !self.state.shutdown_rd
    }
    fn peer_credentials(&self) -> Option<PeerCredentials> {
        None
    }
    fn options(&self) -> &SocketOptions {
        &self.state.sockopts
    }
    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.state.sockopts
    }
    fn supports_tcp_opts(&self) -> bool {
        true
    }
    fn supports_ip_opts(&self) -> bool {
        true
    }
    fn supports_ipv6_opts(&self) -> bool {
        self.state.domain == AF_INET6 as u8
    }
    fn tcp_info(&self) -> Option<TcpInfo> {
        Some(TcpInfo {
            tcpi_state: if self.state.listening && !self.state.shutdown_rd {
                10 // TCP_LISTEN
            } else {
                7 // TCP_CLOSE
            },
            ..TcpInfo::default()
        })
    }
}

struct ConnSockoptAdapter {
    domain: i32,
    opts: SocketOptions,
    info: Option<TcpInfo>,
    sndbuf_changed: bool,
    rcvbuf_changed: bool,
}

impl ConnSockoptAdapter {
    pub(super) fn from_rows(
        tuple: &ConnTupleRow,
        row: &TcpOptsRow,
        meta: &BufMetaRow,
        extra: &TcpConnExtraOpts,
        info: Option<TcpInfo>,
    ) -> Self {
        let mut opts = SocketOptions {
            sndbuf: meta.tx_cap,
            rcvbuf: meta.rx_cap,
            sndbuf_locked: (row.opt_flags & OPT_FLAG_SNDBUF_LOCK) != 0,
            rcvbuf_locked: (row.opt_flags & OPT_FLAG_RCVBUF_LOCK) != 0,
            tcp_nodelay: (row.opt_flags & OPT_FLAG_NODELAY) != 0,
            tcp_cork: (row.opt_flags & OPT_FLAG_CORK) != 0,
            keepalive: (row.opt_flags & OPT_FLAG_KEEPALIVE) != 0,
            reuse_addr: (row.opt_flags & OPT_FLAG_REUSEADDR) != 0,
            reuse_port: (row.opt_flags & OPT_FLAG_REUSEPORT) != 0,
            ipv6_v6only: (row.opt_flags & OPT_FLAG_V6ONLY) != 0,
            tcp_keepidle: row.keepidle_secs as i32,
            tcp_keepintvl: row.keepintvl_secs as i32,
            tcp_keepcnt: row.keepcnt as i32,
            tcp_user_timeout: row.user_timeout_ms,
            ip_ttl: tuple.ttl as i32,
            ipv6_unicast_hops: tuple.ttl as i32,
            ..SocketOptions::default()
        };
        extra.apply_to(&mut opts);
        opts.linger.onoff = (row.opt_flags & OPT_FLAG_LINGER_ON) != 0;
        opts.linger.linger_secs = row.linger_secs as i32;
        if row.maxseg_override > 0 {
            opts.tcp_maxseg = row.maxseg_override as i32;
        }
        Self {
            domain: tuple.domain as i32,
            opts,
            info,
            sndbuf_changed: false,
            rcvbuf_changed: false,
        }
    }

    pub(super) fn to_opts_row(&self, mut prev: TcpOptsRow) -> TcpOptsRow {
        let set_bit = |flags: &mut u16, bit: u16, on: bool| {
            if on {
                *flags |= bit;
            } else {
                *flags &= !bit;
            }
        };
        set_bit(&mut prev.opt_flags, OPT_FLAG_NODELAY, self.opts.tcp_nodelay);
        set_bit(&mut prev.opt_flags, OPT_FLAG_CORK, self.opts.tcp_cork);
        set_bit(&mut prev.opt_flags, OPT_FLAG_KEEPALIVE, self.opts.keepalive);
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_REUSEADDR,
            self.opts.reuse_addr,
        );
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_REUSEPORT,
            self.opts.reuse_port,
        );
        set_bit(&mut prev.opt_flags, OPT_FLAG_V6ONLY, self.opts.ipv6_v6only);
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_SNDBUF_LOCK,
            self.opts.sndbuf_locked,
        );
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_RCVBUF_LOCK,
            self.opts.rcvbuf_locked,
        );
        set_bit(
            &mut prev.opt_flags,
            OPT_FLAG_LINGER_ON,
            self.opts.linger.onoff,
        );
        prev.linger_secs = self.opts.linger.linger_secs.clamp(0, 65535) as u16;
        prev.keepidle_secs = self.opts.tcp_keepidle.clamp(1, 65535) as u16;
        prev.keepintvl_secs = self.opts.tcp_keepintvl.clamp(1, 65535) as u16;
        prev.keepcnt = self.opts.tcp_keepcnt.clamp(1, 127) as u8;
        prev.user_timeout_ms = self.opts.tcp_user_timeout;
        if self.opts.tcp_maxseg != sockopt::DEFAULT_TCP_MAXSEG {
            prev.maxseg_override = self.opts.tcp_maxseg.clamp(88, 65535) as u16;
        }
        prev
    }
}

impl SockoptTarget for ConnSockoptAdapter {
    fn domain(&self) -> i32 {
        self.domain
    }
    fn sock_type(&self) -> i32 {
        SOCK_STREAM
    }
    fn protocol(&self) -> i32 {
        IPPROTO_TCP
    }
    fn is_listening(&self) -> bool {
        false
    }
    fn peer_credentials(&self) -> Option<PeerCredentials> {
        None
    }
    fn options(&self) -> &SocketOptions {
        &self.opts
    }
    fn options_mut(&mut self) -> &mut SocketOptions {
        &mut self.opts
    }
    fn supports_tcp_opts(&self) -> bool {
        true
    }
    fn supports_ip_opts(&self) -> bool {
        true
    }
    fn supports_ipv6_opts(&self) -> bool {
        self.domain == AF_INET6 as i32
    }
    fn tcp_info(&self) -> Option<TcpInfo> {
        self.info
    }
    fn on_set_sndbuf(&mut self, _size: u32) {
        self.sndbuf_changed = true;
    }
    fn on_set_rcvbuf(&mut self, _size: u32) {
        self.rcvbuf_changed = true;
    }
}
