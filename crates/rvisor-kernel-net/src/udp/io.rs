use super::*;

impl UdpTable {
    #[allow(clippy::too_many_arguments)]
    pub fn sendto(
        &mut self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        self.sendto_with_overrides(
            id,
            payload,
            dest,
            UdpSendOverrides::default(),
            default_local_v4,
            default_local_v6,
            sink,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sendto_with_overrides(
        &mut self,
        id: UdpSocketId,
        payload: &[u8],
        dest: Option<SocketAddr>,
        overrides: UdpSendOverrides,
        default_local_v4: Ipv4Addr,
        default_local_v6: [u8; 16],
        sink: &mut impl TxFrameSink,
    ) -> Result<usize, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));

        if row.last_error != 0 {
            let err = row.last_error;
            row.last_error = 0;
            row.encode(self.rows.row_bytes_mut(idx));
            return Err(Errno(err));
        }

        let target = match dest {
            Some(d) => d,
            None => {
                if (row.flags & UDP_FLAG_CONNECTED) == 0 {
                    return Err(Errno::EDESTADDRREQ);
                }
                SocketAddr::new(row.remote_addr(), row.remote_port)
            }
        };

        if target.port == 0 {
            return Err(Errno::EINVAL);
        }

        let (wire_dst, default_src) =
            self.resolve_dual_stack_pair(&row, &target.ip, default_local_v4, default_local_v6)?;

        if payload.len() > 65_507 {
            // Linux reports IPv6 oversized UDP payloads as a local error on `MSG_ERRQUEUE`
            // when `IPV6_RECVERR` is enabled (IPv4 / IPv4-mapped does not enqueue).
            if wire_dst.version == 6
                && self.sockopts[idx].ipv6_recverr
                && self.err_queues[idx].len() < MAX_UDP_ERR_QUEUE
            {
                self.err_queues[idx].push_back(UdpQueuedError {
                    payload: Vec::new(),
                    dst: SocketAddr::new(wire_dst, target.port),
                    offender: IpAddrBytes::UNSPEC_V6,
                    ee_errno: Errno::EMSGSIZE.0 as u32,
                    ee_origin: 1, // SO_EE_ORIGIN_LOCAL
                    ee_type: 0,
                    ee_code: 0,
                    ee_info: 65_536, // loopback MTU (0x10000)
                    ee_data: 0,
                    ip_ver: 6,
                });
            }
            return Err(Errno::EMSGSIZE);
        }

        let is_v4_multicast = wire_dst.version == 4 && (wire_dst.v4_octets()[0] & 0xf0) == 0xe0;
        let is_v4_broadcast = wire_dst.version == 4 && wire_dst.v4_octets() == [255, 255, 255, 255];
        let is_v6_multicast = wire_dst.version == 6 && wire_dst.bytes[0] == 0xff;

        if is_v4_broadcast && (row.flags & UDP_FLAG_BROADCAST) == 0 {
            return Err(Errno::EACCES);
        }

        let mcast_if_v4 = self.sockopts[idx].ip_multicast_if;
        let mcast_ifindex = self.sockopts[idx].ip_multicast_ifindex;
        let mcast_if_v6 = self.sockopts[idx].ipv6_multicast_if;

        let src_ip = if (row.flags & UDP_FLAG_BOUND) != 0 {
            let bound = row.local_addr();
            if is_v4_multicast && mcast_if_v4 != [0; 4] {
                IpAddrBytes::from_v4(Ipv4Addr::from(mcast_if_v4))
            } else if is_v4_multicast && mcast_ifindex == 1 {
                IpAddrBytes::LOOPBACK_V4
            } else if is_v6_multicast && mcast_if_v6 == 1 {
                IpAddrBytes::LOOPBACK_V6
            } else if wire_dst.version == 4 {
                if let Some(v4) = bound.to_v4() {
                    if v4.is_unspecified() {
                        if is_v4_broadcast {
                            IpAddrBytes::LOOPBACK_V4
                        } else {
                            default_src
                        }
                    } else {
                        IpAddrBytes::from_v4(v4)
                    }
                } else {
                    default_src
                }
            } else if bound.is_unspecified() {
                default_src
            } else {
                bound
            }
        } else {
            let eff_src = if is_v4_multicast && mcast_if_v4 != [0; 4] {
                IpAddrBytes::from_v4(Ipv4Addr::from(mcast_if_v4))
            } else if (is_v4_multicast && mcast_ifindex == 1) || is_v4_broadcast {
                IpAddrBytes::LOOPBACK_V4
            } else if is_v6_multicast && mcast_if_v6 == 1 {
                IpAddrBytes::LOOPBACK_V6
            } else {
                default_src
            };
            let port = self.alloc_ephemeral_port(&eff_src)?;
            if row.domain == AF_INET as u8 {
                row.local_ip_ver = eff_src.version;
                row.local_ip = eff_src.bytes;
                row.flags |= UDP_FLAG_BOUND;
            } else {
                row.local_ip_ver = IpAddrBytes::UNSPEC_V6.version;
                row.local_ip = IpAddrBytes::UNSPEC_V6.bytes;
                row.flags |= UDP_FLAG_BOUND | UDP_FLAG_BOUND_UNSPEC;
            }
            row.local_port = port;
            row.encode(self.rows.row_bytes_mut(idx));
            eff_src
        };

        // On Linux, multicast packets sent out the loopback interface (`lo`, 127.0.0.1 / ::1)
        // always loop back to local receivers even when `IP_MULTICAST_LOOP`/`IPV6_MULTICAST_LOOP` == 0.
        // Only non-loopback interfaces suppress the local loopback copy when disabled.
        let total_len = udp_packet_len(wire_dst.version, payload.len());
        let mut nic_flags = 0u16;
        if self.checksum == ChecksumMode::Offloaded {
            nic_flags |= NIC_FLAG_TX_CSUM;
        }
        let o = self.sockopts[idx];
        let is_local = (src_ip.is_loopback() && wire_dst.is_loopback())
            || ((is_v4_multicast || is_v4_broadcast) && src_ip.is_loopback())
            || (is_v6_multicast && (src_ip.is_loopback() || o.ipv6_multicast_loop));
        if !is_local {
            nic_flags |= NIC_FLAG_EGRESS;
        }
        let frame_meta = NicFrameMeta::new(nic_flags, 0, total_len as u32);
        let ipv4_id = self.ipv4_id;
        self.ipv4_id = self.ipv4_id.wrapping_add(1);
        let (ttl, tos) = if wire_dst.version == 4 {
            let ttl = overrides.ip_ttl.unwrap_or_else(|| {
                if is_v4_multicast {
                    o.ip_multicast_ttl
                } else {
                    o.ip_ttl.clamp(1, 255) as u8
                }
            });
            let tos = overrides.ip_tos.unwrap_or(o.ip_tos);
            (ttl, tos)
        } else {
            let ttl = overrides.ipv6_hoplimit.unwrap_or_else(|| {
                if is_v6_multicast {
                    o.ipv6_multicast_hops.clamp(0, 255) as u8
                } else {
                    o.ipv6_unicast_hops.clamp(1, 255) as u8
                }
            });
            let tos = overrides.ipv6_tclass.unwrap_or(o.ipv6_tclass);
            (ttl, tos)
        };
        let csum = self.checksum;

        let accepted = sink.emit_in_place(frame_meta, total_len, |dst_buf| {
            write_ip_udp_with_tos_into(
                dst_buf,
                &src_ip,
                &wire_dst,
                row.local_port,
                target.port,
                ipv4_id,
                ttl,
                tos,
                payload,
                csum,
            );
        });
        if !accepted {
            return Err(Errno::EAGAIN);
        }
        Ok(payload.len())
    }

    pub fn recvfrom(
        &mut self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags), Errno> {
        let (n, src, out_flags, _meta) = self.recvfrom_with_meta(id, dst, flags)?;
        Ok((n, src, out_flags))
    }

    /// Receive a UDP datagram along with its full ancillary-cmsg metadata ([`UdpRecvMeta`]).
    pub fn recvfrom_with_meta(
        &mut self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, SocketAddr, MsgFlags, UdpRecvMeta), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));

        if row.last_error != 0 {
            let err = row.last_error;
            row.last_error = 0;
            row.encode(self.rows.row_bytes_mut(idx));
            return Err(Errno(err));
        }

        let peek = flags.contains(MsgFlags::PEEK);
        let dgram = if peek {
            self.rx_queues[idx].front().cloned().ok_or(Errno::EAGAIN)?
        } else {
            let d = self.rx_queues[idx].pop_front().ok_or(Errno::EAGAIN)?;
            row.rx_bytes = row.rx_bytes.saturating_sub(d.payload.len() as u32);
            row.encode(self.rows.row_bytes_mut(idx));
            d
        };

        let copy_len = dst.len().min(dgram.payload.len());
        dst[..copy_len].copy_from_slice(&dgram.payload[..copy_len]);
        let mut out_flags = MsgFlags::EMPTY;
        let ret_len = if dgram.payload.len() > dst.len() {
            out_flags |= MsgFlags::TRUNC;
            if flags.contains(MsgFlags::TRUNC) {
                dgram.payload.len()
            } else {
                copy_len
            }
        } else {
            copy_len
        };

        let ip_ver = dgram.dst.ip.version;
        // Map IPv4 peer address to ::ffff:a.b.c.d for AF_INET6 dual-stack sockets!
        let peer = if row.domain == AF_INET6 as u8 && dgram.src.ip.version == 4 {
            SocketAddr::new(
                IpAddrBytes::to_ipv6_mapped(dgram.src.ip.to_v4().unwrap()),
                dgram.src.port,
            )
        } else {
            dgram.src
        };

        let orig_dst = if row.domain == AF_INET6 as u8 && dgram.dst.ip.version == 4 {
            SocketAddr::new(
                IpAddrBytes::to_ipv6_mapped(dgram.dst.ip.to_v4().unwrap()),
                dgram.dst.port,
            )
        } else {
            dgram.dst
        };

        let o = self.sockopts[idx];
        // Linux `sock_recv_timestamp`: record `sk_stamp` for `SIOCGSTAMP` only when
        // `SO_TIMESTAMP` is NOT enabled (otherwise the timestamp is delivered via cmsg
        // and any prior `sk_stamp` is preserved).
        if !o.timestamp {
            self.last_rx_timestamp_us[idx] = Some(dgram.rx_timestamp_us.max(1));
        }

        let meta = UdpRecvMeta {
            orig_dst,
            ip_ver,
            ttl: dgram.ttl,
            tos: dgram.tos,
            rx_timestamp_us: dgram.rx_timestamp_us.max(1),
            opts: o,
        };

        Ok((ret_len, peer, out_flags, meta))
    }

    /// Return the last received datagram timestamp for `SIOCGSTAMP`, if any.
    pub fn last_rx_timestamp_us(&self, id: UdpSocketId) -> Result<Option<u64>, Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        Ok(self.last_rx_timestamp_us[id.index as usize])
    }

    /// Check whether UDP socket `id` has an explicit IPv4 multicast send interface
    /// (either `IP_MULTICAST_IF` or bound to a specific non-unspecified IPv4 address).
    pub fn has_multicast_send_if(&self, id: UdpSocketId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let idx = id.index as usize;
        let opts = self.sockopts[idx];
        if opts.ip_multicast_if != [0; 4] || opts.ip_multicast_ifindex > 0 {
            return true;
        }
        let row = UdpRow::decode(self.rows.row_bytes(idx));
        (row.flags & UDP_FLAG_BOUND) != 0 && !row.local_addr().is_unspecified()
    }

    /// Check whether UDP socket `id` has an explicit IPv6 multicast send interface
    /// (either `IPV6_MULTICAST_IF` or bound to a specific non-unspecified IPv6 address).
    pub fn has_multicast_send_if_v6(&self, id: UdpSocketId) -> bool {
        if !self.is_live(id) {
            return false;
        }
        let idx = id.index as usize;
        if self.sockopts[idx].ipv6_multicast_if > 0 {
            return true;
        }
        let row = UdpRow::decode(self.rows.row_bytes(idx));
        (row.flags & UDP_FLAG_BOUND) != 0 && !row.local_addr().is_unspecified()
    }

    /// Deliver an incoming UDP datagram to the best-matching socket (connected > exact > wildcard),
    /// or fan out to all matching receivers for IPv4 multicast / broadcast.
    pub fn on_udp_datagram(
        &mut self,
        dgram: &ParsedUdpDatagram<'_>,
        actions: &mut DeferredActions,
    ) -> UdpDeliverOutcome {
        self.on_udp_datagram_at(dgram, 1, actions)
    }

    /// Deliver an incoming UDP datagram with an explicit receive timestamp (`now_us`).
    pub fn on_udp_datagram_at(
        &mut self,
        dgram: &ParsedUdpDatagram<'_>,
        now_us: u64,
        actions: &mut DeferredActions,
    ) -> UdpDeliverOutcome {
        let is_v4_multicast =
            dgram.dst_ip.version == 4 && (dgram.dst_ip.v4_octets()[0] & 0xf0) == 0xe0;
        let is_v4_broadcast =
            dgram.dst_ip.version == 4 && dgram.dst_ip.v4_octets() == [255, 255, 255, 255];
        let is_v6_multicast = dgram.dst_ip.version == 6 && dgram.dst_ip.bytes[0] == 0xff;

        if is_v4_multicast || is_v4_broadcast || is_v6_multicast {
            // Linux `IP_MULTICAST_ALL` / `IPV6_MULTICAST_ALL` defaults to enabled:
            // as long as at least one live socket has joined the multicast group,
            // all matching bound sockets receive packets for that group; once the
            // last membership is dropped, reception stops.
            if is_v4_multicast {
                let group_v4 = dgram.dst_ip.v4_octets();
                let any_member = (0..(self.next_slot as usize)).any(|i| {
                    (self.read_gen(i) & 1) == 1 && self.mcast_groups[i].contains(&group_v4)
                });
                if !any_member {
                    return UdpDeliverOutcome::QueueFull;
                }
            } else if is_v6_multicast {
                let group_v6 = dgram.dst_ip.bytes;
                let any_member = (0..(self.next_slot as usize)).any(|i| {
                    (self.read_gen(i) & 1) == 1
                        && self.mcast_groups_v6[i].iter().any(|(g, _)| *g == group_v6)
                });
                if !any_member {
                    return UdpDeliverOutcome::QueueFull;
                }
            }
            let mut delivered_any: Option<UdpSocketId> = None;
            for idx in 0..(self.next_slot as usize) {
                let slot_gen = self.read_gen(idx);
                if (slot_gen & 1) == 0 {
                    continue;
                }
                let mut row = UdpRow::decode(self.rows.row_bytes(idx));
                if (row.flags & UDP_FLAG_BOUND) == 0 || row.local_port != dgram.dst_port {
                    continue;
                }
                if self.addr_matches_dst(&row, &dgram.dst_ip) == 0 {
                    continue;
                }
                if (row.flags & UDP_FLAG_CONNECTED) != 0
                    && (row.remote_port != dgram.src_port || row.remote_addr() != dgram.src_ip)
                {
                    continue;
                }
                if self.rx_queues[idx].len() >= MAX_UDP_RX_QUEUE_PACKETS
                    || (!self.rx_queues[idx].is_empty()
                        && row.rx_bytes.saturating_add(dgram.payload.len() as u32) > row.rcvbuf)
                {
                    continue;
                }
                let id = UdpSocketId::new(idx as u32, slot_gen);
                self.rx_queues[idx].push_back(UdpRxDatagram {
                    src: SocketAddr::new(dgram.src_ip, dgram.src_port),
                    dst: SocketAddr::new(dgram.dst_ip, dgram.dst_port),
                    ttl: dgram.ttl,
                    tos: dgram.dscp_ecn,
                    rx_timestamp_us: now_us.max(1),
                    payload: dgram.payload.to_vec(),
                });
                row.rx_bytes = row.rx_bytes.saturating_add(dgram.payload.len() as u32);
                row.encode(self.rows.row_bytes_mut(idx));
                actions.push_wake(id.wait_token(), Readiness::IN);
                delivered_any = Some(id);
            }
            return match delivered_any {
                Some(id) => UdpDeliverOutcome::Delivered(id),
                None => UdpDeliverOutcome::QueueFull,
            };
        }

        let mut connected_matches = Vec::new();
        let mut exact_matches = Vec::new();
        let mut wildcard_matches = Vec::new();

        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_gen(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let row = UdpRow::decode(self.rows.row_bytes(idx));
            if (row.flags & UDP_FLAG_BOUND) == 0 || row.local_port != dgram.dst_port {
                continue;
            }
            let id = UdpSocketId::new(idx as u32, slot_gen);

            // Check connected peer match first.
            if (row.flags & UDP_FLAG_CONNECTED) != 0 {
                if row.remote_port != dgram.src_port || row.remote_addr() != dgram.src_ip {
                    continue;
                }
                if self.addr_matches_dst(&row, &dgram.dst_ip) > 0 {
                    connected_matches.push(id);
                }
                continue;
            }

            match self.addr_matches_dst(&row, &dgram.dst_ip) {
                2 => exact_matches.push(id),
                1 => wildcard_matches.push(id),
                _ => {}
            }
        }

        let pool = if !connected_matches.is_empty() {
            connected_matches
        } else if !exact_matches.is_empty() {
            exact_matches
        } else if !wildcard_matches.is_empty() {
            wildcard_matches
        } else {
            return UdpDeliverOutcome::PortUnreachable;
        };

        let chosen = if pool.len() == 1 {
            pool[0]
        } else {
            let reuseport = pool.iter().all(|id| {
                let r = UdpRow::decode(self.rows.row_bytes(id.index as usize));
                (r.flags & UDP_FLAG_REUSEPORT) != 0
            });
            if reuseport {
                let h = flow_hash_from_tuple(
                    &dgram.dst_ip,
                    &dgram.src_ip,
                    dgram.dst_port,
                    dgram.src_port,
                );
                pool[(h as usize) % pool.len()]
            } else {
                // Linux unicast SO_REUSEADDR delivers to the most recently bound socket.
                *pool
                    .iter()
                    .max_by_key(|id| self.bind_seq[id.index as usize])
                    .expect("non-empty pool")
            }
        };
        let idx = chosen.index as usize;
        let mut row = UdpRow::decode(self.rows.row_bytes(idx));
        if self.rx_queues[idx].len() >= MAX_UDP_RX_QUEUE_PACKETS
            || (!self.rx_queues[idx].is_empty()
                && row.rx_bytes.saturating_add(dgram.payload.len() as u32) > row.rcvbuf)
        {
            return UdpDeliverOutcome::QueueFull;
        }

        self.rx_queues[idx].push_back(UdpRxDatagram {
            src: SocketAddr::new(dgram.src_ip, dgram.src_port),
            dst: SocketAddr::new(dgram.dst_ip, dgram.dst_port),
            ttl: dgram.ttl,
            tos: dgram.dscp_ecn,
            rx_timestamp_us: now_us.max(1),
            payload: dgram.payload.to_vec(),
        });
        row.rx_bytes = row.rx_bytes.saturating_add(dgram.payload.len() as u32);
        row.encode(self.rows.row_bytes_mut(idx));
        actions.push_wake(chosen.wait_token(), Readiness::IN);
        UdpDeliverOutcome::Delivered(chosen)
    }

    /// Propagate an ICMP error (`PortUnreachable`, `PacketTooBig`, etc.) to a connected UDP socket.
    #[allow(clippy::too_many_arguments)]
    pub fn on_icmp_error(
        &mut self,
        local_ip: &IpAddrBytes,
        local_port: u16,
        remote_ip: &IpAddrBytes,
        remote_port: u16,
        errno: Errno,
        new_pmtu: Option<u32>,
        offender: &IpAddrBytes,
        icmp_type: u8,
        icmp_code: u8,
        quoted_payload: &[u8],
        actions: &mut DeferredActions,
    ) -> bool {
        for idx in 0..(self.next_slot as usize) {
            let slot_gen = self.read_gen(idx);
            if (slot_gen & 1) == 0 {
                continue;
            }
            let mut row = UdpRow::decode(self.rows.row_bytes(idx));
            if (row.flags & UDP_FLAG_CONNECTED) == 0 {
                continue;
            }
            if row.local_port == local_port
                && row.remote_port == remote_port
                && row.remote_addr() == *remote_ip
                && self.addr_matches_dst(&row, local_ip) > 0
            {
                row.last_error = errno.0;
                if let Some(mtu) = new_pmtu {
                    row.pmtu = mtu.clamp(576, 65535) as u16;
                }
                row.encode(self.rows.row_bytes_mut(idx));
                let recverr = if local_ip.version == 4 {
                    self.sockopts[idx].ip_recverr
                } else {
                    self.sockopts[idx].ipv6_recverr
                };
                if recverr && self.err_queues[idx].len() < MAX_UDP_ERR_QUEUE {
                    self.err_queues[idx].push_back(UdpQueuedError {
                        payload: quoted_payload[..quoted_payload.len().min(1280)].to_vec(),
                        dst: SocketAddr::new(*remote_ip, remote_port),
                        offender: *offender,
                        ee_errno: errno.0 as u32,
                        ee_origin: if local_ip.version == 4 { 2 } else { 3 }, // SO_EE_ORIGIN_ICMP / ICMP6
                        ee_type: icmp_type,
                        ee_code: icmp_code,
                        ee_info: new_pmtu.unwrap_or(0),
                        ee_data: 0,
                        ip_ver: local_ip.version,
                    });
                }
                let id = UdpSocketId::new(idx as u32, slot_gen);
                actions.push_wake(id.wait_token(), Readiness::ERR | Readiness::IN);
                return true;
            }
        }
        false
    }

    /// Dequeue (or peek) one queued extended error for `recvmsg(MSG_ERRQUEUE)`.
    pub fn recv_errqueue(
        &mut self,
        id: UdpSocketId,
        dst: &mut [u8],
        flags: MsgFlags,
    ) -> Result<(usize, UdpQueuedError, MsgFlags), Errno> {
        if !self.is_live(id) {
            return Err(Errno::EBADF);
        }
        let idx = id.index as usize;
        let peek = flags.contains(MsgFlags::PEEK);
        let trunc_req = flags.contains(MsgFlags::TRUNC);

        let err = if peek {
            self.err_queues[idx].front().cloned().ok_or(Errno::EAGAIN)?
        } else {
            self.err_queues[idx].pop_front().ok_or(Errno::EAGAIN)?
        };

        if !peek {
            let mut row = UdpRow::decode(self.rows.row_bytes(idx));
            row.last_error = self.err_queues[idx]
                .front()
                .map_or(0, |next| next.ee_errno as i32);
            row.encode(self.rows.row_bytes_mut(idx));
        }

        let full_len = err.payload.len();
        let copy_len = full_len.min(dst.len());
        dst[..copy_len].copy_from_slice(&err.payload[..copy_len]);
        let mut out_flags = MsgFlags::from_bits(MSG_ERRQUEUE_BIT);
        if copy_len < full_len {
            out_flags |= MsgFlags::TRUNC;
        }
        let ret_len = if trunc_req { full_len } else { copy_len };
        Ok((ret_len, err, out_flags))
    }
}
