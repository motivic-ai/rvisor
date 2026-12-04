use super::*;

impl UdpTable {
    pub fn snapshot(&self) -> UdpTableSnapshot {
        let mut rx_queues = Vec::new();
        for idx in 0..(self.next_slot as usize) {
            if (self.read_gen(idx) & 1) == 1 && !self.rx_queues[idx].is_empty() {
                rx_queues.push((idx as u32, self.rx_queues[idx].iter().cloned().collect()));
            }
        }
        UdpTableSnapshot {
            next_slot: self.next_slot,
            ephemeral_cursor: self.ephemeral_cursor,
            port_range: self.port_range,
            headers: self.headers.snapshot_all_pages(),
            rows: self.rows.snapshot_all_pages(),
            rx_queues,
        }
    }

    pub fn restore(snap: &UdpTableSnapshot, checksum: ChecksumMode) -> Result<Self, SnapshotError> {
        let headers = ColumnStore::restore_from_pages(&snap.headers)?;
        let rows = ColumnStore::restore_from_pages(&snap.rows)?;
        let n = snap.next_slot as usize;
        let mut rx_queues = vec![VecDeque::new(); n];
        let err_queues = vec![VecDeque::new(); n];
        let mut sockopts = Vec::with_capacity(n);
        let mut free_list = Vec::new();
        let mut live_count = 0usize;

        for idx in 0..n {
            let g = u32::from_le_bytes(headers.row_bytes(idx).try_into().unwrap());
            let r = UdpRow::decode(rows.row_bytes(idx));
            let mut o = SocketOptions::default();
            if (g & 1) == 1 {
                live_count += 1;
                o.reuse_addr = (r.flags & UDP_FLAG_REUSEADDR) != 0;
                o.reuse_port = (r.flags & UDP_FLAG_REUSEPORT) != 0;
                o.broadcast = (r.flags & UDP_FLAG_BROADCAST) != 0;
                o.ipv6_v6only = (r.flags & UDP_FLAG_V6ONLY) != 0;
                o.rcvbuf = r.rcvbuf;
                o.sndbuf = r.sndbuf;
                o.ip_ttl = r.ttl as i32;
                o.ipv6_unicast_hops = r.ttl as i32;
            } else {
                free_list.push(idx as u32);
            }
            sockopts.push(o);
        }
        for (slot, q) in &snap.rx_queues {
            if (*slot as usize) < n {
                rx_queues[*slot as usize] = q.iter().cloned().collect();
            }
        }

        let bind_seq: Vec<u64> = (0..n).map(|i| (i as u64) + 1).collect();
        let next_bind_seq = (n as u64) + 1;
        let mcast_groups = vec![Vec::new(); n];
        let mcast_groups_v6 = vec![Vec::new(); n];
        let inodes = vec![0; n];
        let last_rx_timestamp_us = vec![None; n];

        Ok(Self {
            headers,
            rows,
            rx_queues,
            err_queues,
            sockopts,
            mcast_groups,
            mcast_groups_v6,
            inodes,
            bind_seq,
            last_rx_timestamp_us,
            next_bind_seq,
            free_list,
            next_slot: snap.next_slot,
            live_count,
            ephemeral_cursor: snap.ephemeral_cursor,
            port_range: snap.port_range,
            ipv4_id: 1,
            checksum,
        })
    }
}
