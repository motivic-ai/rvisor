#![forbid(unsafe_code)]

//! Live unprivileged `unshare -Urn` Linux TUN uplink end-to-end tests:
//!
//! 1. `guest_reaches_linux_kernel_tcp_server_via_stateless_tun_edge`:
//!    Real 3-node `ReplicatedPortBlockGroup` allocates an egress port block ->
//!    `NetStack` (`ChecksumMode::Software` + NAT) -> `SharedMemNicPort` -> `Switch` (Worker A) ->
//!    RVTN v2 HMAC -> `EdgeTunNode` (`tun0`) -> REAL Linux kernel `TcpListener`!
//!    Exchanges echo messages + 512 KiB bulk transfer + clean FIN teardown with ZERO per-flow
//!    state outside the sandbox.
//! 2. `m6_demo3_live_move_continues_open_tcp_to_linux_kernel_server`:
//!    M6 Demo 3 — guest opens a TCP connection to the REAL Linux kernel `TcpListener` through
//!    Worker A -> `EdgeTunNode` (`tun0`), exchanges `"before-move"`, then live-moves the sandbox
//!    from Worker A to Worker B (`begin_move_out`, `NetStack::snapshot_transient`,
//!    `prepare_move_in`, `attach_moved_sandbox`, bumped `PlacementEpoch`), and continues the
//!    EXACT SAME OPEN TCP CONNECTION with `"after-move"` + 512 KiB bulk transfer + clean close!
//! 3. `spoofed_egress_port_block_dropped_before_tun`:
//!    Verifies packets claiming unallocated or foreign `(src_ip, src_port)` are dropped before
//!    injection into `tun0`, while legitimate owned packets are delivered to the Linux kernel.

#[cfg(target_os = "linux")]
mod linux_e2e {
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_infra_edge::port_blocks::{
        AllocatorError, PoolConfig, PoolId, PortBlockStateMachine, ReplicatedAllocatorError,
        ReplicatedPortBlockGroup,
    };
    use rvisor_infra_edge::router::{
        EdgeRouter, EdgeRouterConfig, InMemoryDirectory, LookupResult, SandboxLocation,
    };
    use rvisor_infra_edge::tun_uplink::{EdgeTunConfig, EdgeTunNode};
    use rvisor_infra_edge::tunnel::{TunnelFlags, TunnelHeader, encode_intra_region_frame_into};
    use rvisor_infra_log::raft::{
        BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftError, WalDurability,
    };
    use rvisor_kernel_net::abi::AF_INET;
    use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
    use rvisor_kernel_net::nat::EgressPortBlock;
    use rvisor_kernel_net::stack::{NetStack, SnapshotMode};
    use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig, TcpSocketId, TcpState};
    use rvisor_kernel_net::wire::ip::IpAddrBytes;
    use rvisor_kernel_net::wire::nic::{
        CapturedFrame, ChecksumMode, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS,
        NIC_FLAG_RX_CSUM, NicFrameMeta as NetNicMeta, VecTxSink,
    };
    use rvisor_protocol::{JobId, PlacementEpoch, RequestId};
    use rvisor_ring::NicFrameMeta as RingNicMeta;
    use rvisor_worker_switch::{
        AliasDirectory, EgressBlock as SwitchEgressBlock, EgressPolicy, ImportedSandboxState,
        InMemoryAliasDirectory, InMemoryLocationDirectory, IpCidr, LocationEntry, LocationLookup,
        ManualClock, MeshSet, MockUpstreamResolver, MonotonicClock, NicFrame, NicFrameFlags,
        NicPort, RateLimits, SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig,
        UdpTunnelTransport, UpstreamResolver, WardenShmNicHandle,
    };

    const IN_NETNS_ENV: &str = "RVISOR_TUN_TEST_IN_NETNS";
    const TUN_SERVER_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 1);
    const SANDBOX_PUBLIC_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 10);
    const BULK_LEN: usize = 512 * 1024;
    const LINUX_EAGAIN: i32 = 11;

    // =========================================================================
    // Isolation & RAII Guards
    // =========================================================================

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-edge-tun-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create unique temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct ChildGuard {
        child: Option<Child>,
    }

    impl ChildGuard {
        fn spawn(cmd: &mut Command) -> std::io::Result<Self> {
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            Ok(Self { child: Some(child) })
        }

        fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
            let child = self.child.take().expect("child present");
            child.wait_with_output()
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut c) = self.child.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn unshare_available() -> bool {
        let ok = Command::new("unshare")
            .args(["-Urn", "--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        ok && Path::new("/dev/net/tun").exists()
    }

    fn bring_up_loopback() {
        let status = Command::new("ip")
            .args(["link", "set", "lo", "up"])
            .status()
            .expect("run `ip link set lo up` inside netns");
        assert!(status.success(), "`ip link set lo up` failed: {status}");
    }

    fn run_in_isolated_netns(test_name: &str, body: impl FnOnce()) {
        if std::env::var_os(IN_NETNS_ENV).is_some() {
            bring_up_loopback();
            body();
            return;
        }

        if !unshare_available() {
            eprintln!(
                "SKIP {test_name}: unprivileged `unshare -Urn` or `/dev/net/tun` unavailable in this environment"
            );
            return;
        }

        let exe = std::env::current_exe().expect("resolve current test executable");
        let mut cmd = Command::new("unshare");
        cmd.args(["-Urn", "--"])
            .arg(&exe)
            .args(["--exact", test_name, "--nocapture"])
            .env(IN_NETNS_ENV, "1");

        let guard = ChildGuard::spawn(&mut cmd).expect("spawn unshare child");
        let output = guard
            .wait_with_output()
            .expect("wait for unshare child test");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stdout.is_empty() {
            print!("{stdout}");
        }
        if !output.status.success() {
            panic!(
                "unshare -Urn child failed for {test_name} (status={:?}):\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
                output.status
            );
        }
    }

    // =========================================================================
    // 3-Node Real Raft PortBlockCluster
    // =========================================================================

    struct PortBlockCluster {
        nodes: HashMap<NodeId, Arc<ReplicatedPortBlockGroup>>,
        _temp_dir: TempDirGuard,
    }

    impl PortBlockCluster {
        fn start_3node(label: &str, pool_cfg: PoolConfig) -> Self {
            let temp_dir = TempDirGuard::new(label);
            let ids: [NodeId; 3] = [1, 2, 3];
            let mut bounds: Vec<BoundRaftNode<PortBlockStateMachine>> = Vec::with_capacity(3);
            let mut addrs: Vec<(NodeId, SocketAddr)> = Vec::with_capacity(3);
            for &id in &ids {
                let b = ReplicatedPortBlockGroup::bind_ephemeral().expect("bind raft ephemeral");
                addrs.push((id, b.addr));
                bounds.push(b);
            }
            let cluster_cfg = ClusterConfig::voters_only(addrs);
            let mut nodes = HashMap::new();
            for (id, b) in ids.into_iter().zip(bounds) {
                let state_dir = Some(temp_dir.path().join(format!("node-{id}")));
                let raft_cfg =
                    RaftConfig::new(id, cluster_cfg.clone(), WalDurability::InMemory, state_dir);
                let group = ReplicatedPortBlockGroup::spawn(pool_cfg, raft_cfg, Some(b))
                    .expect("spawn ReplicatedPortBlockGroup replica");
                nodes.insert(id, Arc::new(group));
            }
            let cluster = Self {
                nodes,
                _temp_dir: temp_dir,
            };
            cluster
                .wait_for_leader(Duration::from_secs(10))
                .expect("initial 3-node Raft leader elected");
            cluster
        }

        fn wait_for_leader(&self, timeout: Duration) -> Option<Arc<ReplicatedPortBlockGroup>> {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                let candidate = self
                    .nodes
                    .values()
                    .filter(|n| n.is_leader())
                    .max_by_key(|n| n.leader_term())
                    .cloned();
                if let Some(l) = candidate {
                    return Some(l);
                }
                thread::sleep(Duration::from_millis(5));
            }
            None
        }

        fn wait_all_applied(&self, min_index: u64, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.nodes.values().all(|n| n.applied_index() >= min_index) {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("Raft nodes did not apply up to index {min_index}");
        }

        fn with_leader<T>(
            &self,
            mut f: impl FnMut(
                &ReplicatedPortBlockGroup,
                RequestId,
            ) -> Result<T, ReplicatedAllocatorError>,
        ) -> Result<T, AllocatorError> {
            static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);
            let mut request_id: RequestId = [0; 16];
            request_id[..8]
                .copy_from_slice(&NEXT_REQUEST.fetch_add(1, Ordering::Relaxed).to_le_bytes());
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if let Some(leader) = self.wait_for_leader(Duration::from_secs(2)) {
                    match f(&leader, request_id) {
                        Ok(val) => return Ok(val),
                        Err(ReplicatedAllocatorError::Allocator(err)) => return Err(err),
                        Err(ReplicatedAllocatorError::Raft(
                            RaftError::NotLeader { .. }
                            | RaftError::OutcomeUnknown { .. }
                            | RaftError::Timeout,
                        )) => {
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(other) => panic!("unexpected replicated allocator error: {other}"),
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("with_leader timed out");
        }
    }

    impl Drop for PortBlockCluster {
        fn drop(&mut self) {
            for node in self.nodes.values() {
                node.shutdown();
            }
        }
    }

    // =========================================================================
    // WardenNetNode & Switch Helpers
    // =========================================================================

    #[inline]
    const fn to_net_job_id(id: JobId) -> NetJobId {
        NetJobId::new(id.shard, id.sequence)
    }

    #[inline]
    fn net_meta_to_ring_meta(m: NetNicMeta) -> RingNicMeta {
        RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
    }

    #[inline]
    fn switch_frame_to_net_meta(frame: &NicFrame) -> NetNicMeta {
        let mut flags = 0u16;
        if frame.header.flags.contains(NicFrameFlags::CSUM_RX_VERIFIED) {
            flags |= NIC_FLAG_RX_CSUM;
        }
        if frame
            .header
            .flags
            .contains(NicFrameFlags::DEDICATED_INGRESS)
        {
            flags |= NIC_FLAG_DEDICATED_INGRESS;
        }
        if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
            flags |= NIC_FLAG_CONTROL_ENDPOINT;
        }
        NetNicMeta::new(flags, 0, frame.payload.len() as u32)
    }

    struct WardenNetNode {
        stack: NetStack,
        warden_nic: WardenShmNicHandle,
        pending_tx: VecDeque<CapturedFrame>,
        now_us: u64,
    }

    impl WardenNetNode {
        fn new(stack: NetStack, warden_nic: WardenShmNicHandle, start_us: u64) -> Self {
            Self {
                stack,
                warden_nic,
                pending_tx: VecDeque::new(),
                now_us: start_us,
            }
        }

        fn pump_tx(&mut self) -> usize {
            let mut sink = VecTxSink::new();
            let _ = self.stack.drain_tx_batch(&mut sink, self.now_us);
            for frame in sink.frames {
                self.pending_tx.push_back(frame);
            }

            let mut sent = 0usize;
            while let Some(frame) = self.pending_tx.pop_front() {
                let meta = net_meta_to_ring_meta(frame.meta);
                match self.warden_nic.tx_send_meta(meta, &frame.bytes) {
                    Ok(_) => sent += 1,
                    Err(e) if e.is_would_block() => {
                        self.pending_tx.push_front(frame);
                        break;
                    }
                    Err(e) => panic!("warden_nic.tx_send_meta failed: {e}"),
                }
            }
            sent
        }

        fn pump_rx(&mut self, max_frames: usize) -> usize {
            let mut raw_batch = Vec::with_capacity(max_frames.min(64));
            for _ in 0..max_frames {
                match self.warden_nic.try_recv() {
                    Ok(frame) => raw_batch.push(frame),
                    Err(e) if e.is_would_block() => break,
                    Err(e) => panic!("warden_nic.try_recv failed: {e}"),
                }
            }
            if raw_batch.is_empty() {
                return 0;
            }
            let count = raw_batch.len();
            let mut data_frames = Vec::with_capacity(count);
            for frame in raw_batch {
                if frame.header.flags.contains(NicFrameFlags::CONTROL_ENDPOINT) {
                    continue;
                }
                let meta = switch_frame_to_net_meta(&frame);
                data_frames.push((meta, frame.payload));
            }
            if !data_frames.is_empty() {
                let refs: Vec<(NetNicMeta, &[u8])> = data_frames
                    .iter()
                    .map(|(m, b)| (*m, b.as_slice()))
                    .collect();
                let _ = self.stack.process_rx_batch(&refs, self.now_us);
            }
            self.stack
                .set_rx_consumer_idx(self.warden_nic.rx_consumer_idx());
            count
        }

        fn rx_consumer_idx(&self) -> u64 {
            self.warden_nic.rx_consumer_idx()
        }
    }

    fn spawn_switch(
        worker_id: u64,
        region_id: u16,
        edge_tunnel_addr: SocketAddr,
        intra_region_key: [u8; 32],
        locations: Arc<InMemoryLocationDirectory>,
        clock: Arc<ManualClock>,
    ) -> Switch {
        let mut cfg = SwitchConfig::new(worker_id, region_id, [0x5Au8; 32], [0xC3u8; 32]);
        cfg.tunnel_crypto.intra_region_key = Some(intra_region_key);
        cfg.edge_addrs.insert(region_id, edge_tunnel_addr);
        cfg.default_edge_addr = Some(edge_tunnel_addr);
        cfg.authenticated_edges.insert(edge_tunnel_addr);
        let transport = Arc::new(
            UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind switch udp"),
        );
        Switch::new(
            cfg,
            transport,
            locations as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            Arc::new(MockUpstreamResolver::new()) as Arc<dyn UpstreamResolver>,
            clock as Arc<dyn MonotonicClock>,
            None,
        )
        .expect("spawn switch")
    }

    fn pump_once(node: &mut WardenNetNode, switches: &[&Switch]) -> usize {
        let mut work = 0usize;
        work += node.pump_tx();
        for sw in switches {
            work += sw.poll_once();
        }
        work += node.pump_rx(64);
        work += node.pump_tx();
        for sw in switches {
            work += sw.poll_once();
        }
        work
    }

    fn pump_until(
        node: &mut WardenNetNode,
        switches: &[&Switch],
        timeout: Duration,
        mut pred: impl FnMut(&mut WardenNetNode) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        let mut idle = 0u32;
        while !pred(node) {
            let work = pump_once(node, switches);
            if pred(node) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for guest TCP condition after {timeout:?}"
            );
            if work == 0 {
                idle += 1;
                if idle.is_multiple_of(8) {
                    node.now_us += 1_000;
                    let _ = node.stack.poll_timers(node.now_us);
                }
                thread::sleep(Duration::from_micros(250));
            } else {
                idle = 0;
            }
        }
    }

    fn guest_send_all(
        node: &mut WardenNetNode,
        switches: &[&Switch],
        sock: TcpSocketId,
        data: &[u8],
        timeout: Duration,
    ) {
        let mut sent = 0usize;
        pump_until(node, switches, timeout, |n| {
            while sent < data.len() {
                match n.stack.tcp_send(sock, &data[sent..], n.now_us) {
                    Ok((k, _)) if k > 0 => sent += k,
                    Ok(_) => break,
                    Err(e) if e.0 == LINUX_EAGAIN => break,
                    Err(e) => panic!("guest tcp_send failed with errno {e:?}"),
                }
            }
            sent == data.len()
        });
    }

    fn guest_recv_exact(
        node: &mut WardenNetNode,
        switches: &[&Switch],
        sock: TcpSocketId,
        expected_len: usize,
        timeout: Duration,
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(expected_len);
        let mut scratch = [0u8; 16_384];
        pump_until(node, switches, timeout, |n| {
            while out.len() < expected_len {
                let want = (expected_len - out.len()).min(scratch.len());
                match n
                    .stack
                    .tcp_recv(sock, &mut scratch[..want], false, n.now_us)
                {
                    Ok((k, _)) if k > 0 => out.extend_from_slice(&scratch[..k]),
                    Ok(_) => panic!(
                        "unexpected EOF on guest TCP socket after {} / {expected_len} bytes",
                        out.len()
                    ),
                    Err(e) if e.0 == LINUX_EAGAIN => break,
                    Err(e) => panic!("guest tcp_recv failed with errno {e:?}"),
                }
            }
            out.len() == expected_len
        });
        out
    }

    fn guest_exchange_bulk(
        node: &mut WardenNetNode,
        switches: &[&Switch],
        sock: TcpSocketId,
        tx_data: &[u8],
        expected_rx_len: usize,
        timeout: Duration,
    ) -> Vec<u8> {
        let mut sent = 0usize;
        let mut rx = Vec::with_capacity(expected_rx_len);
        let mut scratch = [0u8; 16_384];
        pump_until(node, switches, timeout, |n| {
            while sent < tx_data.len() {
                let chunk = (tx_data.len() - sent).min(16_384);
                match n
                    .stack
                    .tcp_send(sock, &tx_data[sent..sent + chunk], n.now_us)
                {
                    Ok((k, _)) if k > 0 => sent += k,
                    Ok(_) => break,
                    Err(e) if e.0 == LINUX_EAGAIN => break,
                    Err(e) => panic!("guest bulk tcp_send failed with errno {e:?}"),
                }
            }
            while rx.len() < expected_rx_len {
                let want = (expected_rx_len - rx.len()).min(scratch.len());
                match n
                    .stack
                    .tcp_recv(sock, &mut scratch[..want], false, n.now_us)
                {
                    Ok((k, _)) if k > 0 => rx.extend_from_slice(&scratch[..k]),
                    Ok(_) => panic!(
                        "unexpected EOF during bulk transfer ({} / {expected_rx_len})",
                        rx.len()
                    ),
                    Err(e) if e.0 == LINUX_EAGAIN => break,
                    Err(e) => panic!("guest bulk tcp_recv failed with errno {e:?}"),
                }
            }
            sent == tx_data.len() && rx.len() == expected_rx_len
        });
        rx
    }

    fn configure_tun_ipv4(edge: &EdgeTunNode, ip: Ipv4Addr, prefix_len: u8) {
        let mut req = tappers::AddAddressV4::new(ip);
        req.set_netmask(prefix_len);
        edge.tun()
            .add_addr(req)
            .expect("assign IPv4 subnet to tun0");
    }

    fn make_pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)) ^ ((i >> 8) as u8))
            .collect()
    }

    /// Build a raw IPv4 + UDP packet with valid IPv4 header checksum and UDP checksum.
    fn build_valid_ipv4_udp_packet(
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let udp_len = (8 + payload.len()) as u16;
        let total_len = (20 + udp_len as usize) as u16;
        let mut pkt = vec![0u8; total_len as usize];
        pkt[0] = 0x45;
        pkt[2..4].copy_from_slice(&total_len.to_be_bytes());
        pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // DF
        pkt[8] = 64;
        pkt[9] = 17; // UDP
        pkt[12..16].copy_from_slice(&src_ip.octets());
        pkt[16..20].copy_from_slice(&dst_ip.octets());

        // IPv4 header checksum.
        let ip_csum = internet_checksum(&pkt[..20]);
        pkt[10..12].copy_from_slice(&ip_csum.to_be_bytes());

        // UDP header + payload.
        pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
        pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
        pkt[24..26].copy_from_slice(&udp_len.to_be_bytes());
        pkt[28..].copy_from_slice(payload);

        // UDP checksum with IPv4 pseudo-header.
        let mut pseudo = Vec::with_capacity(12 + udp_len as usize);
        pseudo.extend_from_slice(&src_ip.octets());
        pseudo.extend_from_slice(&dst_ip.octets());
        pseudo.push(0);
        pseudo.push(17);
        pseudo.extend_from_slice(&udp_len.to_be_bytes());
        pseudo.extend_from_slice(&pkt[20..]);
        let udp_csum = internet_checksum(&pseudo);
        let udp_csum = if udp_csum == 0 { 0xffff } else { udp_csum };
        pkt[26..28].copy_from_slice(&udp_csum.to_be_bytes());

        pkt
    }

    fn internet_checksum(data: &[u8]) -> u16 {
        let mut sum: u32 = 0;
        let mut i = 0;
        while i + 1 < data.len() {
            sum += u16::from_be_bytes([data[i], data[i + 1]]) as u32;
            i += 2;
        }
        if i < data.len() {
            sum += (data[i] as u32) << 8;
        }
        while (sum >> 16) != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    // =========================================================================
    // TEST 1: Guest -> Switch -> RVTN v2 -> Stateless EdgeTunNode -> Linux TCP
    // =========================================================================

    #[test]
    fn guest_reaches_linux_kernel_tcp_server_via_stateless_tun_edge() {
        run_in_isolated_netns(
            "linux_e2e::guest_reaches_linux_kernel_tcp_server_via_stateless_tun_edge",
            || {
                let region_id = 1u16;
                let tenant_id = 10u64;
                let network_id = 100u64;
                let worker_a = 1u64;
                let job_a = JobId::new(1, 501);
                let intra_key = [0x77u8; 32];

                let pool_cfg = PoolConfig {
                    port_start: 1024,
                    port_end: 1536,
                    block_size: 64,
                    quarantine_ms: 60_000,
                };
                let raft_cluster = PortBlockCluster::start_3node("tun-egress", pool_cfg);

                raft_cluster
                    .with_leader(|l, rid| {
                        l.add_pool(
                            rid,
                            PoolId::shared_region(),
                            &[SANDBOX_PUBLIC_IP],
                            region_id,
                        )
                    })
                    .expect("register shared egress IP");

                let grant = raft_cluster
                    .with_leader(|l, rid| {
                        l.assign_placement(rid, job_a, PoolId::shared_region(), 1_000)
                    })
                    .expect("allocate egress block via 3-node Raft");

                let leader = raft_cluster
                    .wait_for_leader(Duration::from_secs(2))
                    .expect("leader");
                raft_cluster.wait_all_applied(leader.applied_index(), Duration::from_secs(5));

                // Wire EdgeRouter directly to a Raft replica's ReplicatedPortBlockLookup.
                let port_lookup = Arc::new(raft_cluster.nodes[&2].lookup());
                let edge_dir = Arc::new(InMemoryDirectory::new(
                    pool_cfg.port_start,
                    pool_cfg.block_size,
                ));
                let mut shared_ips = HashSet::new();
                shared_ips.insert(SANDBOX_PUBLIC_IP);

                let edge_router = EdgeRouter::new(
                    EdgeRouterConfig {
                        local_region_id: region_id,
                        shared_egress_ips: shared_ips,
                        intra_region_key: Some(intra_key),
                        ..EdgeRouterConfig::default()
                    },
                    edge_dir.clone(),
                    port_lookup.clone(),
                    edge_dir.clone(),
                );

                let mut tun_cfg = EdgeTunConfig::loopback_ephemeral();
                tun_cfg.tun_name = Some("tun0".to_owned());
                tun_cfg.outbound_port_block_lookup = Some(port_lookup);
                let edge = EdgeTunNode::spawn(edge_router, tun_cfg).expect("spawn EdgeTunNode");
                assert_eq!(edge.tun_name(), "tun0");
                configure_tun_ipv4(&edge, TUN_SERVER_IP, 24);

                // Bind a REAL Linux kernel TCP server on 198.51.100.1:0!
                let listener = TcpListener::bind(SocketAddr::from((TUN_SERVER_IP, 0)))
                    .expect("bind real Linux kernel TcpListener on tun0 IP");
                let server_port = listener.local_addr().unwrap().port();

                let client_bulk = make_pattern(BULK_LEN, 0x11);
                let server_bulk = make_pattern(BULK_LEN, 0x99);
                let expected_client_bulk = client_bulk.clone();
                let reply_bulk = server_bulk.clone();

                let server_handle = thread::spawn(move || {
                    let (mut stream, peer_addr) = listener.accept().expect("Linux kernel accept()");
                    let _ = stream.set_nodelay(true);
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(10)))
                        .unwrap();

                    // 1. Echo greeting.
                    let mut greeting = [0u8; 16];
                    stream
                        .read_exact(&mut greeting)
                        .expect("read greeting from guest");
                    assert_eq!(&greeting, b"hello-linux-tun!");
                    stream
                        .write_all(b"echo:hello-linux-tun!")
                        .expect("write echo reply");

                    // 2. 512 KiB bidirectional bulk exchange.
                    let mut got_bulk = vec![0u8; BULK_LEN];
                    let mut read_done = 0usize;
                    let mut write_done = 0usize;
                    stream.set_nonblocking(true).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while read_done < BULK_LEN || write_done < BULK_LEN {
                        let mut progressed = false;
                        if read_done < BULK_LEN {
                            match stream.read(&mut got_bulk[read_done..]) {
                                Ok(0) => panic!("unexpected EOF on server bulk read"),
                                Ok(n) => {
                                    read_done += n;
                                    progressed = true;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                                Err(e) => panic!("server bulk read error: {e}"),
                            }
                        }
                        if write_done < BULK_LEN {
                            match stream.write(&reply_bulk[write_done..]) {
                                Ok(n) => {
                                    write_done += n;
                                    progressed = true;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                                Err(e) => panic!("server bulk write error: {e}"),
                            }
                        }
                        if !progressed {
                            assert!(Instant::now() < deadline, "server bulk exchange timed out");
                            thread::sleep(Duration::from_micros(200));
                        }
                    }
                    assert_eq!(got_bulk, expected_client_bulk);

                    // 3. Clean FIN teardown from guest.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut eof_buf = [0u8; 16];
                    let eof_n = stream.read(&mut eof_buf).expect("wait for guest FIN");
                    assert_eq!(eof_n, 0, "expected clean EOF after bulk transfer");
                    peer_addr
                });

                // Spawn Worker A Switch and attach guest NetStack (ChecksumMode::Software + NAT).
                let sw_locs = Arc::new(InMemoryLocationDirectory::new());
                let sw_clock = Arc::new(ManualClock::new(10_000));
                let sw_a = spawn_switch(
                    worker_a,
                    region_id,
                    edge.tunnel_addr(),
                    intra_key,
                    Arc::clone(&sw_locs),
                    Arc::clone(&sw_clock),
                );

                let (port_a, warden_a) = SharedMemNicPort::pair().expect("shm nic pair");
                let port_a = Arc::new(port_a);
                let sw_egress_block = SwitchEgressBlock {
                    region_id,
                    public_ipv4: grant.public_ip,
                    port_base: grant.first_port(),
                    port_len: grant.port_count,
                };
                sw_a.register_sandbox(SandboxRegistration {
                    job_id: job_a,
                    tenant_id,
                    network_id,
                    epoch: PlacementEpoch(1),
                    lease_deadline_ms: u64::MAX,
                    egress_blocks: vec![sw_egress_block],
                    dedicated_ingress_ips: vec![],
                    egress_policy: EgressPolicy::allow_cidrs([IpCidr::v4(
                        Ipv4Addr::new(198, 51, 100, 0),
                        24,
                    )]),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port_a) as Arc<dyn NicPort>,
                    imported_state: None,
                })
                .expect("register sandbox on Worker A");

                sw_locs.upsert(LocationEntry {
                    job_id: job_a,
                    worker_id: worker_a,
                    worker_addr: sw_a.local_tunnel_addr(),
                    region_id,
                    epoch: PlacementEpoch(1),
                    tenant_id,
                    environment_id: 0,
                    network_id,
                    mesh_ids: MeshSet::EMPTY,
                });
                edge_dir.set_location(
                    job_a,
                    LookupResult::Found(SandboxLocation {
                        job_id: job_a,
                        worker_id: worker_a,
                        worker_addr: sw_a.local_tunnel_addr(),
                        epoch: PlacementEpoch(1),
                        network_id,
                        region_id,
                    }),
                );

                let tcp_cfg = TcpConfig {
                    checksum: ChecksumMode::Software,
                    gso_enabled: false,
                    ..TcpConfig::default()
                };
                let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_a));
                let stack = NetStack::new(ident, 4, tcp_cfg);
                let nat_block = EgressPortBlock::from_placement_u64(
                    grant.to_placement_u64(),
                    region_id,
                    pool_cfg.port_start,
                );
                stack.add_egress_block(nat_block);
                let mut node = WardenNetNode::new(stack, warden_a, 1_000_000);

                // Guest connects to REAL Linux kernel TcpListener on 198.51.100.1:<server_port>.
                let guest_sock = node.stack.tcp_socket(AF_INET).expect("guest tcp_socket");
                node.stack
                    .tcp_connect(
                        guest_sock,
                        NetSocketAddr::new(IpAddrBytes::from_v4(TUN_SERVER_IP), server_port),
                        node.now_us,
                    )
                    .expect("guest tcp_connect");

                pump_until(&mut node, &[&sw_a], Duration::from_secs(10), |n| {
                    n.stack.tcp_state(guest_sock) == Some(TcpState::Established)
                });

                // Exchange greeting.
                guest_send_all(
                    &mut node,
                    &[&sw_a],
                    guest_sock,
                    b"hello-linux-tun!",
                    Duration::from_secs(10),
                );
                let echo = guest_recv_exact(
                    &mut node,
                    &[&sw_a],
                    guest_sock,
                    b"echo:hello-linux-tun!".len(),
                    Duration::from_secs(10),
                );
                assert_eq!(echo, b"echo:hello-linux-tun!");

                // 512 KiB bulk transfer.
                let got_server_bulk = guest_exchange_bulk(
                    &mut node,
                    &[&sw_a],
                    guest_sock,
                    &client_bulk,
                    BULK_LEN,
                    Duration::from_secs(15),
                );
                assert_eq!(got_server_bulk, server_bulk);

                // Clean FIN teardown.
                node.stack
                    .tcp_close(guest_sock, node.now_us)
                    .expect("guest tcp_close");
                let fin_deadline = Instant::now() + Duration::from_secs(3);
                while !server_handle.is_finished() && Instant::now() < fin_deadline {
                    pump_once(&mut node, &[&sw_a]);
                    thread::sleep(Duration::from_micros(250));
                }

                let peer_addr = server_handle
                    .join()
                    .expect("Linux kernel TCP server thread succeeded");
                assert_eq!(peer_addr.ip(), SANDBOX_PUBLIC_IP);
                assert!(
                    grant.contains_port(peer_addr.port()),
                    "peer port {} must fall inside allocated egress block {}..={}",
                    peer_addr.port(),
                    grant.first_port(),
                    grant.last_port()
                );

                let stats = edge.stats();
                assert!(stats.tun_rx_packets > 0, "expected tun_rx_packets > 0");
                assert!(stats.tun_tx_packets > 0, "expected tun_tx_packets > 0");
                assert_eq!(stats.tun_tx_errors, 0, "expected zero tun_tx_errors");
                assert!(
                    stats.tunnel_rx_packets > 0,
                    "expected tunnel_rx_packets > 0"
                );
                assert!(
                    stats.tunnel_tx_packets > 0,
                    "expected tunnel_tx_packets > 0"
                );
                assert_eq!(
                    stats.spoof_or_unowned_drops, 0,
                    "expected zero spoof_or_unowned_drops"
                );
                assert!(
                    edge.router_metrics().egress_returns_routed > 0,
                    "expected EdgeRouter egress_returns_routed > 0"
                );
            },
        );
    }

    // =========================================================================
    // TEST 2: M6 Demo 3 — Live Move Worker A -> Worker B on Open Linux TCP Conn
    // =========================================================================

    #[test]
    fn m6_demo3_live_move_continues_open_tcp_to_linux_kernel_server() {
        run_in_isolated_netns(
            "linux_e2e::m6_demo3_live_move_continues_open_tcp_to_linux_kernel_server",
            || {
                let region_id = 1u16;
                let tenant_id = 10u64;
                let network_id = 100u64;
                let worker_a = 1u64;
                let worker_b = 2u64;
                let job_a = JobId::new(1, 601);
                let intra_key = [0x88u8; 32];

                let pool_cfg = PoolConfig {
                    port_start: 1024,
                    port_end: 1536,
                    block_size: 64,
                    quarantine_ms: 60_000,
                };
                let raft_cluster = PortBlockCluster::start_3node("tun-move", pool_cfg);

                raft_cluster
                    .with_leader(|l, rid| {
                        l.add_pool(
                            rid,
                            PoolId::shared_region(),
                            &[SANDBOX_PUBLIC_IP],
                            region_id,
                        )
                    })
                    .expect("register shared egress IP");

                let grant = raft_cluster
                    .with_leader(|l, rid| {
                        l.assign_placement(rid, job_a, PoolId::shared_region(), 1_000)
                    })
                    .expect("allocate egress block via 3-node Raft");

                let leader = raft_cluster
                    .wait_for_leader(Duration::from_secs(2))
                    .expect("leader");
                raft_cluster.wait_all_applied(leader.applied_index(), Duration::from_secs(5));

                let port_lookup = Arc::new(raft_cluster.nodes[&3].lookup());
                let edge_dir = Arc::new(InMemoryDirectory::new(
                    pool_cfg.port_start,
                    pool_cfg.block_size,
                ));
                let mut shared_ips = HashSet::new();
                shared_ips.insert(SANDBOX_PUBLIC_IP);

                let edge_router = EdgeRouter::new(
                    EdgeRouterConfig {
                        local_region_id: region_id,
                        shared_egress_ips: shared_ips,
                        intra_region_key: Some(intra_key),
                        ..EdgeRouterConfig::default()
                    },
                    edge_dir.clone(),
                    port_lookup.clone(),
                    edge_dir.clone(),
                );

                let mut tun_cfg = EdgeTunConfig::loopback_ephemeral();
                tun_cfg.tun_name = Some("tun0".to_owned());
                tun_cfg.outbound_port_block_lookup = Some(port_lookup);
                let edge = EdgeTunNode::spawn(edge_router, tun_cfg).expect("spawn EdgeTunNode");
                configure_tun_ipv4(&edge, TUN_SERVER_IP, 24);

                // REAL Linux kernel TcpListener expecting ONE single uninterrupted connection
                // carrying "before-move", "after-move", and 512 KiB bulk transfer!
                let listener = TcpListener::bind(SocketAddr::from((TUN_SERVER_IP, 0)))
                    .expect("bind real Linux kernel TcpListener");
                let server_port = listener.local_addr().unwrap().port();

                let client_bulk = make_pattern(BULK_LEN, 0x33);
                let server_bulk = make_pattern(BULK_LEN, 0xCC);
                let expected_client_bulk = client_bulk.clone();
                let reply_bulk = server_bulk.clone();

                let server_handle = thread::spawn(move || {
                    let (mut stream, peer_addr) = listener.accept().expect("Linux kernel accept()");
                    let _ = stream.set_nodelay(true);
                    stream
                        .set_read_timeout(Some(Duration::from_secs(15)))
                        .unwrap();
                    stream
                        .set_write_timeout(Some(Duration::from_secs(15)))
                        .unwrap();

                    // Phase 1: Before live move (Worker A).
                    let mut msg1 = [0u8; 11];
                    stream
                        .read_exact(&mut msg1)
                        .expect("read before-move message");
                    assert_eq!(&msg1, b"before-move");
                    stream
                        .write_all(b"ack-before-move")
                        .expect("write ack-before-move");

                    // Phase 2: After live move (Worker B) — SAME TCP stream!
                    let mut msg2 = [0u8; 10];
                    stream
                        .read_exact(&mut msg2)
                        .expect("read after-move message");
                    assert_eq!(&msg2, b"after-move");
                    stream
                        .write_all(b"ack-after-move")
                        .expect("write ack-after-move");

                    // Phase 3: 512 KiB bidirectional bulk transfer on the SAME moved connection!
                    let mut got_bulk = vec![0u8; BULK_LEN];
                    let mut read_done = 0usize;
                    let mut write_done = 0usize;
                    stream.set_nonblocking(true).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while read_done < BULK_LEN || write_done < BULK_LEN {
                        let mut progressed = false;
                        if read_done < BULK_LEN {
                            match stream.read(&mut got_bulk[read_done..]) {
                                Ok(0) => panic!("unexpected EOF on post-move bulk read"),
                                Ok(n) => {
                                    read_done += n;
                                    progressed = true;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                                Err(e) => panic!("post-move bulk read error: {e}"),
                            }
                        }
                        if write_done < BULK_LEN {
                            match stream.write(&reply_bulk[write_done..]) {
                                Ok(n) => {
                                    write_done += n;
                                    progressed = true;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                                Err(e) => panic!("post-move bulk write error: {e}"),
                            }
                        }
                        if !progressed {
                            assert!(
                                Instant::now() < deadline,
                                "post-move bulk exchange timed out"
                            );
                            thread::sleep(Duration::from_micros(200));
                        }
                    }
                    assert_eq!(got_bulk, expected_client_bulk);

                    // Phase 4: Clean FIN teardown.
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(10)))
                        .unwrap();
                    let mut eof_buf = [0u8; 16];
                    let eof_n = stream.read(&mut eof_buf).expect("wait for guest FIN");
                    assert_eq!(eof_n, 0, "expected clean EOF on moved connection");

                    peer_addr
                });

                // Spawn BOTH Worker A and Worker B switches.
                let sw_locs = Arc::new(InMemoryLocationDirectory::new());
                let sw_clock = Arc::new(ManualClock::new(10_000));
                let sw_a = spawn_switch(
                    worker_a,
                    region_id,
                    edge.tunnel_addr(),
                    intra_key,
                    Arc::clone(&sw_locs),
                    Arc::clone(&sw_clock),
                );
                let sw_b = spawn_switch(
                    worker_b,
                    region_id,
                    edge.tunnel_addr(),
                    intra_key,
                    Arc::clone(&sw_locs),
                    Arc::clone(&sw_clock),
                );

                let sw_egress_block = SwitchEgressBlock {
                    region_id,
                    public_ipv4: grant.public_ip,
                    port_base: grant.first_port(),
                    port_len: grant.port_count,
                };
                let egress_policy =
                    EgressPolicy::allow_cidrs([IpCidr::v4(Ipv4Addr::new(198, 51, 100, 0), 24)]);

                // Attach sandbox on Worker A (epoch 1).
                let (port_a, warden_a) = SharedMemNicPort::pair().expect("shm nic A");
                let port_a = Arc::new(port_a);
                sw_a.register_sandbox(SandboxRegistration {
                    job_id: job_a,
                    tenant_id,
                    network_id,
                    epoch: PlacementEpoch(1),
                    lease_deadline_ms: u64::MAX,
                    egress_blocks: vec![sw_egress_block],
                    dedicated_ingress_ips: vec![],
                    egress_policy: egress_policy.clone(),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port_a) as Arc<dyn NicPort>,
                    imported_state: None,
                })
                .expect("register sandbox on Worker A");

                sw_locs.upsert(LocationEntry {
                    job_id: job_a,
                    worker_id: worker_a,
                    worker_addr: sw_a.local_tunnel_addr(),
                    region_id,
                    epoch: PlacementEpoch(1),
                    tenant_id,
                    environment_id: 0,
                    network_id,
                    mesh_ids: MeshSet::EMPTY,
                });
                edge_dir.set_location(
                    job_a,
                    LookupResult::Found(SandboxLocation {
                        job_id: job_a,
                        worker_id: worker_a,
                        worker_addr: sw_a.local_tunnel_addr(),
                        epoch: PlacementEpoch(1),
                        network_id,
                        region_id,
                    }),
                );

                let tcp_cfg = TcpConfig {
                    checksum: ChecksumMode::Software,
                    gso_enabled: false,
                    ..TcpConfig::default()
                };
                let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_a));
                let stack_a = NetStack::new(ident, 4, tcp_cfg);
                let nat_block = EgressPortBlock::from_placement_u64(
                    grant.to_placement_u64(),
                    region_id,
                    pool_cfg.port_start,
                );
                stack_a.add_egress_block(nat_block);
                let mut node_a = WardenNetNode::new(stack_a, warden_a, 1_000_000);

                // Phase 1: Connect and exchange "before-move" on Worker A!
                let guest_sock = node_a.stack.tcp_socket(AF_INET).expect("guest tcp_socket");
                node_a
                    .stack
                    .tcp_connect(
                        guest_sock,
                        NetSocketAddr::new(IpAddrBytes::from_v4(TUN_SERVER_IP), server_port),
                        node_a.now_us,
                    )
                    .expect("guest tcp_connect");

                pump_until(&mut node_a, &[&sw_a], Duration::from_secs(10), |n| {
                    n.stack.tcp_state(guest_sock) == Some(TcpState::Established)
                });
                guest_send_all(
                    &mut node_a,
                    &[&sw_a],
                    guest_sock,
                    b"before-move",
                    Duration::from_secs(10),
                );
                let ack1 = guest_recv_exact(
                    &mut node_a,
                    &[&sw_a],
                    guest_sock,
                    b"ack-before-move".len(),
                    Duration::from_secs(10),
                );
                assert_eq!(ack1, b"ack-before-move");
                // Flush ACK for server's "ack-before-move" before freezing.
                for _ in 0..8 {
                    pump_once(&mut node_a, &[&sw_a]);
                }

                // =============================================================
                // LIVE MOVE: Worker A (epoch 1) -> Worker B (epoch 2)
                // =============================================================
                let frozen_consumer_idx = node_a.rx_consumer_idx();
                assert_eq!(node_a.stack.rx_consumer_idx(), frozen_consumer_idx);

                let stack_snap = node_a.stack.snapshot_transient();
                assert_eq!(stack_snap.mode, SnapshotMode::Transient);
                assert_eq!(stack_snap.rx_consumer_idx, frozen_consumer_idx);

                // Verify SharedMemNicPort::drain_rx_from_checked (also invoked by begin_move_out).
                let pre_drained = port_a
                    .drain_rx_from_checked(frozen_consumer_idx)
                    .expect("drain_rx_from_checked on Worker A");
                let _ = pre_drained;

                sw_b.prepare_move_in(
                    job_a,
                    PlacementEpoch(2),
                    network_id,
                    0,
                    MeshSet::EMPTY,
                    Some(sw_a.local_tunnel_addr()),
                )
                .expect("prepare_move_in on Worker B");

                let move_out = sw_a
                    .begin_move_out(
                        job_a,
                        frozen_consumer_idx,
                        worker_b,
                        sw_b.local_tunnel_addr(),
                        region_id,
                        PlacementEpoch(2),
                    )
                    .expect("begin_move_out on Worker A");

                // Restore NetStack (preserving exact TCP state + NAT EgressPortBlock!) on Worker B.
                let restored_stack = NetStack::restore_snapshot(&stack_snap, node_a.stack.config())
                    .expect("restore NetStack snapshot on Worker B");
                let resume_now_us = node_a.now_us + 5_000;
                drop(node_a);

                let (port_b, warden_b) = SharedMemNicPort::pair().expect("shm nic B");
                let port_b = Arc::new(port_b);
                sw_b.attach_moved_sandbox(SandboxRegistration {
                    job_id: job_a,
                    tenant_id,
                    network_id,
                    epoch: PlacementEpoch(2),
                    lease_deadline_ms: u64::MAX,
                    egress_blocks: vec![sw_egress_block],
                    dedicated_ingress_ips: vec![],
                    egress_policy,
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port_b) as Arc<dyn NicPort>,
                    imported_state: Some(ImportedSandboxState::SealedToken(
                        move_out.sealed_state_token,
                    )),
                })
                .expect("attach_moved_sandbox on Worker B");

                // Update location directory + EdgeRouter cache to Worker B (epoch 2).
                // EdgeTunNode itself needs ZERO connection migration!
                let new_loc = SandboxLocation {
                    job_id: job_a,
                    worker_id: worker_b,
                    worker_addr: sw_b.local_tunnel_addr(),
                    epoch: PlacementEpoch(2),
                    network_id,
                    region_id,
                };
                sw_locs.upsert(LocationEntry {
                    job_id: job_a,
                    worker_id: worker_b,
                    worker_addr: sw_b.local_tunnel_addr(),
                    region_id,
                    epoch: PlacementEpoch(2),
                    tenant_id,
                    environment_id: 0,
                    network_id,
                    mesh_ids: MeshSet::EMPTY,
                });
                edge_dir.set_location(job_a, LookupResult::Found(new_loc.clone()));
                assert!(edge.update_location_cache(new_loc));

                let mut node_b = WardenNetNode::new(restored_stack, warden_b, resume_now_us);
                assert_eq!(
                    node_b.stack.tcp_state(guest_sock),
                    Some(TcpState::Established)
                );

                // Phase 2: Continue the EXACT SAME OPEN TCP CONNECTION on Worker B!
                guest_send_all(
                    &mut node_b,
                    &[&sw_b, &sw_a],
                    guest_sock,
                    b"after-move",
                    Duration::from_secs(10),
                );
                let ack2 = guest_recv_exact(
                    &mut node_b,
                    &[&sw_b, &sw_a],
                    guest_sock,
                    b"ack-after-move".len(),
                    Duration::from_secs(10),
                );
                assert_eq!(ack2, b"ack-after-move");

                // Phase 3: 512 KiB bulk transfer on the moved connection through Worker B!
                let got_server_bulk = guest_exchange_bulk(
                    &mut node_b,
                    &[&sw_b, &sw_a],
                    guest_sock,
                    &client_bulk,
                    BULK_LEN,
                    Duration::from_secs(15),
                );
                assert_eq!(got_server_bulk, server_bulk);

                // Phase 4: Clean FIN teardown.
                node_b
                    .stack
                    .tcp_close(guest_sock, node_b.now_us)
                    .expect("guest tcp_close on Worker B");
                let fin_deadline = Instant::now() + Duration::from_secs(3);
                while !server_handle.is_finished() && Instant::now() < fin_deadline {
                    pump_once(&mut node_b, &[&sw_b, &sw_a]);
                    thread::sleep(Duration::from_micros(250));
                }

                let peer_addr = server_handle
                    .join()
                    .expect("Linux kernel TCP server saw one uninterrupted connection");
                assert_eq!(peer_addr.ip(), SANDBOX_PUBLIC_IP);
                assert!(grant.contains_port(peer_addr.port()));

                // Prove Worker B actually carried the post-move dataplane traffic!
                assert!(
                    sw_b.stats().egress_forwarded_datagrams > 0,
                    "Worker B must forward post-move outbound traffic"
                );
                assert!(
                    sw_b.stats().tunnel_rx_datagrams > 0,
                    "Worker B must receive post-move return traffic from EdgeTunNode"
                );
                let cached = edge
                    .cached_location(job_a)
                    .expect("EdgeRouter caches Worker B location");
                assert_eq!(cached.worker_id, worker_b);
                assert_eq!(cached.epoch, PlacementEpoch(2));
                assert_eq!(edge.stats().tun_tx_errors, 0);
                assert_eq!(edge.stats().spoof_or_unowned_drops, 0);
            },
        );
    }

    // =========================================================================
    // TEST 3: Spoofed / Unowned Egress Port Block Dropped Before TUN Injection
    // =========================================================================

    #[test]
    fn spoofed_egress_port_block_dropped_before_tun() {
        run_in_isolated_netns(
            "linux_e2e::spoofed_egress_port_block_dropped_before_tun",
            || {
                let region_id = 1u16;
                let network_id = 100u64;
                let job_a = JobId::new(1, 701);
                let job_b = JobId::new(1, 702);
                let intra_key = [0x99u8; 32];

                let pool_cfg = PoolConfig {
                    port_start: 1024,
                    port_end: 1536,
                    block_size: 64,
                    quarantine_ms: 60_000,
                };
                let raft_cluster = PortBlockCluster::start_3node("tun-spoof", pool_cfg);

                raft_cluster
                    .with_leader(|l, rid| {
                        l.add_pool(
                            rid,
                            PoolId::shared_region(),
                            &[SANDBOX_PUBLIC_IP],
                            region_id,
                        )
                    })
                    .expect("register shared egress IP");

                let grant_a = raft_cluster
                    .with_leader(|l, rid| {
                        l.assign_placement(rid, job_a, PoolId::shared_region(), 1_000)
                    })
                    .expect("allocate block for job_a");
                let grant_b = raft_cluster
                    .with_leader(|l, rid| {
                        l.assign_placement(rid, job_b, PoolId::shared_region(), 1_001)
                    })
                    .expect("allocate block for job_b");

                let leader = raft_cluster
                    .wait_for_leader(Duration::from_secs(2))
                    .expect("leader");
                raft_cluster.wait_all_applied(leader.applied_index(), Duration::from_secs(5));

                let port_lookup = Arc::new(raft_cluster.nodes[&2].lookup());
                let edge_dir = Arc::new(InMemoryDirectory::new(
                    pool_cfg.port_start,
                    pool_cfg.block_size,
                ));
                let mut shared_ips = HashSet::new();
                shared_ips.insert(SANDBOX_PUBLIC_IP);

                let edge_router = EdgeRouter::new(
                    EdgeRouterConfig {
                        local_region_id: region_id,
                        shared_egress_ips: shared_ips,
                        intra_region_key: Some(intra_key),
                        ..EdgeRouterConfig::default()
                    },
                    edge_dir.clone(),
                    port_lookup.clone(),
                    edge_dir.clone(),
                );

                let mut tun_cfg = EdgeTunConfig::loopback_ephemeral();
                tun_cfg.tun_name = Some("tun0".to_owned());
                tun_cfg.outbound_port_block_lookup = Some(port_lookup);
                let edge = EdgeTunNode::spawn(edge_router, tun_cfg).expect("spawn EdgeTunNode");
                configure_tun_ipv4(&edge, TUN_SERVER_IP, 24);

                // Bind a real Linux kernel UDP socket on 198.51.100.1:0 to observe packets
                // emerging from tun0.
                let sink_udp = UdpSocket::bind(SocketAddr::from((TUN_SERVER_IP, 0)))
                    .expect("bind Linux kernel UDP sink on tun0 IP");
                let sink_port = sink_udp.local_addr().unwrap().port();
                sink_udp
                    .set_read_timeout(Some(Duration::from_millis(100)))
                    .unwrap();

                let worker_udp = UdpSocket::bind("127.0.0.1:0").expect("bind mock worker udp");

                let send_worker_frame = |job_id: JobId, raw_ip: &[u8]| {
                    let hdr = TunnelHeader::data(
                        job_id,
                        network_id,
                        PlacementEpoch(1),
                        region_id,
                        region_id,
                        TunnelFlags::EGRESS_OUTBOUND,
                        raw_ip.len() as u32,
                    );
                    let mut frame = Vec::new();
                    encode_intra_region_frame_into(&hdr, raw_ip, Some(&intra_key), &mut frame)
                        .expect("encode RVTN v2 frame");
                    worker_udp
                        .send_to(&frame, edge.tunnel_addr())
                        .expect("send RVTN v2 frame to EdgeTunNode");
                };

                // 1. Spoof: unallocated port on SANDBOX_PUBLIC_IP.
                let unalloc_port = grant_b.last_port() + 10;
                let spoof_unalloc_port = build_valid_ipv4_udp_packet(
                    SANDBOX_PUBLIC_IP,
                    TUN_SERVER_IP,
                    unalloc_port,
                    sink_port,
                    b"spoof-unallocated-port",
                );
                send_worker_frame(job_a, &spoof_unalloc_port);

                // 2. Spoof: foreign sandbox's port block (belongs to job_b, sent as job_a).
                let spoof_foreign = build_valid_ipv4_udp_packet(
                    SANDBOX_PUBLIC_IP,
                    TUN_SERVER_IP,
                    grant_b.first_port() + 2,
                    sink_port,
                    b"spoof-foreign-block",
                );
                send_worker_frame(job_a, &spoof_foreign);

                // 3. Spoof: unallocated source IP.
                let spoof_unalloc_ip = build_valid_ipv4_udp_packet(
                    Ipv4Addr::new(198, 51, 100, 99),
                    TUN_SERVER_IP,
                    grant_a.first_port(),
                    sink_port,
                    b"spoof-unallocated-ip",
                );
                send_worker_frame(job_a, &spoof_unalloc_ip);

                // Wait for EdgeTunNode to process all 3 frames.
                let deadline = Instant::now() + Duration::from_secs(3);
                while edge.stats().tunnel_rx_packets < 3 {
                    assert!(Instant::now() < deadline, "timed out waiting for spoof rx");
                    thread::sleep(Duration::from_millis(5));
                }
                // Give a brief window to be sure nothing leaked into tun0.
                let mut rx_buf = [0u8; 256];
                let leaked = sink_udp.recv_from(&mut rx_buf);
                assert!(
                    leaked.is_err(),
                    "spoofed packets MUST NEVER be injected into tun0, got {leaked:?}"
                );
                let st = edge.stats();
                assert_eq!(st.spoof_or_unowned_drops, 3);
                assert_eq!(st.tun_tx_packets, 0);

                // Control check: legitimate packet from job_a's owned port IS injected into tun0
                // and delivered directly to the Linux kernel UDP socket!
                let legit_port = grant_a.first_port() + 3;
                let legit_pkt = build_valid_ipv4_udp_packet(
                    SANDBOX_PUBLIC_IP,
                    TUN_SERVER_IP,
                    legit_port,
                    sink_port,
                    b"legit-owned-egress",
                );
                send_worker_frame(job_a, &legit_pkt);

                sink_udp
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let (n, src_addr) = sink_udp
                    .recv_from(&mut rx_buf)
                    .expect("legitimate packet must arrive from tun0");
                assert_eq!(&rx_buf[..n], b"legit-owned-egress");
                assert_eq!(src_addr, SocketAddr::from((SANDBOX_PUBLIC_IP, legit_port)));
                assert_eq!(edge.stats().tun_tx_packets, 1);
                assert_eq!(edge.stats().spoof_or_unowned_drops, 3);
            },
        );
    }
}
