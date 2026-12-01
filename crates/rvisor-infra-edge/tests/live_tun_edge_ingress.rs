#![forbid(unsafe_code)]

//! Live unprivileged `unshare -Urn` Linux TUN end-to-end test for edge-initiated TCP ingress:
//!
//! Real Linux kernel `TcpStream::connect([sandbox_ipv6]:port)` -> `tun0` -> `EdgeTunNode` ->
//! RVTN v2 HMAC (`TunnelFlags::EDGE_INGRESS`) -> `Switch` (`authenticated_edges`, sandbox
//! registered with `EgressPolicy::deny_all()`) -> `SharedMemNicPort` -> `NetStack` listening
//! on a TCP port -> echoes 1 MiB back unchanged and closes cleanly.

#[cfg(target_os = "linux")]
mod linux_e2e {
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::{Ipv6Addr, Shutdown, SocketAddr, TcpStream};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_infra_edge::router::{
        EdgeRouter, EdgeRouterConfig, InMemoryDirectory, LookupResult, SandboxLocation,
    };
    use rvisor_infra_edge::tun_uplink::{EdgeTunConfig, EdgeTunNode};
    use rvisor_kernel_net::abi::AF_INET6;
    use rvisor_kernel_net::addr::{JobId as NetJobId, SandboxNetworkIdentity};
    use rvisor_kernel_net::stack::NetStack;
    use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpConfig};
    use rvisor_kernel_net::wire::ip::IpAddrBytes;
    use rvisor_kernel_net::wire::nic::{
        CapturedFrame, ChecksumMode, NIC_FLAG_CONTROL_ENDPOINT, NIC_FLAG_DEDICATED_INGRESS,
        NIC_FLAG_RX_CSUM, NicFrameMeta as NetNicMeta, VecTxSink,
    };
    use rvisor_protocol::{JobId, PlacementEpoch};
    use rvisor_ring::NicFrameMeta as RingNicMeta;
    use rvisor_worker_switch::{
        AliasDirectory, EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory,
        LocationLookup, ManualClock, MockUpstreamResolver, MonotonicClock, NicFrame, NicFrameFlags,
        NicPort, RateLimits, SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig,
        UdpTunnelTransport, UpstreamResolver, WardenShmNicHandle,
    };

    const IN_NETNS_ENV: &str = "RVISOR_EDGE_INGRESS_TEST_IN_NETNS";
    const EDGE_INGRESS_IP: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x7276, 0x0003, 0, 0, 0, 0, 1);
    const PAYLOAD_LEN: usize = 1024 * 1024;
    const SANDBOX_PORT: u16 = 8080;
    const LINUX_EAGAIN: i32 = 11;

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

    struct ThreadGuard<T> {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<T>>,
    }

    impl<T> ThreadGuard<T> {
        fn new(stop: Arc<AtomicBool>, handle: thread::JoinHandle<T>) -> Self {
            Self {
                stop,
                handle: Some(handle),
            }
        }

        fn join(mut self) -> T {
            self.stop.store(true, Ordering::Release);
            self.handle
                .take()
                .expect("handle present")
                .join()
                .expect("background thread panicked")
        }
    }

    impl<T> Drop for ThreadGuard<T> {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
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

    fn run_cmd(prog: &str, args: &[&str]) {
        let status = Command::new(prog)
            .args(args)
            .status()
            .unwrap_or_else(|e| panic!("run `{prog} {}`: {e}", args.join(" ")));
        assert!(
            status.success(),
            "`{prog} {}` failed: {status}",
            args.join(" ")
        );
    }

    fn run_in_isolated_netns(test_name: &str, body: impl FnOnce()) {
        if std::env::var_os(IN_NETNS_ENV).is_some() {
            run_cmd("ip", &["link", "set", "lo", "up"]);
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
    }

    fn make_pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)) ^ ((i >> 8) as u8))
            .collect()
    }

    #[test]
    fn kernel_tcp_client_reaches_deny_all_sandbox_listener_via_tun_edge_ingress() {
        run_in_isolated_netns(
            "linux_e2e::kernel_tcp_client_reaches_deny_all_sandbox_listener_via_tun_edge_ingress",
            || {
                let region_id = 1u16;
                let tenant_id = 42u64;
                let network_id = 700u64;
                let worker_id = 1u64;
                let job_id = JobId::new(1, 888);
                let intra_key = [0x88u8; 32];

                let edge_dir = Arc::new(InMemoryDirectory::new(1024, 64));
                let edge_router = EdgeRouter::new(
                    EdgeRouterConfig {
                        local_region_id: region_id,
                        edge_ingress_addr: Some(EDGE_INGRESS_IP),
                        intra_region_key: Some(intra_key),
                        ..EdgeRouterConfig::default()
                    },
                    edge_dir.clone(),
                    edge_dir.clone(),
                    edge_dir.clone(),
                );

                // Enable outbound ownership check to verify EDGE_INGRESS replies are not rejected.
                let mut tun_cfg = EdgeTunConfig::loopback_ephemeral();
                tun_cfg.tun_name = Some("tun0".to_owned());
                tun_cfg.outbound_port_block_lookup = Some(edge_dir.clone());
                tun_cfg.outbound_dedicated_ip_lookup = Some(edge_dir.clone());
                let edge = EdgeTunNode::spawn(edge_router, tun_cfg).expect("spawn EdgeTunNode");
                assert_eq!(edge.tun_name(), "tun0");

                let ingress_addr_str = EDGE_INGRESS_IP.to_string();
                let ingress_cidr = format!("{ingress_addr_str}/128");
                run_cmd(
                    "ip",
                    &["-6", "addr", "add", &ingress_cidr, "dev", "tun0", "nodad"],
                );
                run_cmd(
                    "ip",
                    &[
                        "-6",
                        "route",
                        "add",
                        "fd00:7276:0000::/48",
                        "dev",
                        "tun0",
                        "src",
                        &ingress_addr_str,
                    ],
                );

                // Spawn real Switch over loopback UDP with edge.tunnel_addr() authenticated.
                let mut sw_cfg =
                    SwitchConfig::new(worker_id, region_id, [0x5Au8; 32], [0xC3u8; 32]);
                sw_cfg.tunnel_crypto.intra_region_key = Some(intra_key);
                sw_cfg.authenticated_edges.insert(edge.tunnel_addr());
                let transport = Arc::new(
                    UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap())
                        .expect("bind switch udp"),
                );
                let sw = Arc::new(
                    Switch::new(
                        sw_cfg,
                        transport,
                        Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
                        Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
                        Arc::new(MockUpstreamResolver::new()) as Arc<dyn UpstreamResolver>,
                        Arc::new(ManualClock::new(10_000)) as Arc<dyn MonotonicClock>,
                        None,
                    )
                    .expect("spawn switch"),
                );

                let (nic_port, warden_nic) = SharedMemNicPort::pair().expect("shm nic pair");
                let sandbox_ip = sw
                    .register_sandbox(SandboxRegistration {
                        job_id,
                        tenant_id,
                        network_id,
                        epoch: PlacementEpoch(1),
                        lease_deadline_ms: u64::MAX,
                        egress_blocks: Vec::new(),
                        dedicated_ingress_ips: Vec::new(),
                        egress_policy: EgressPolicy::deny_all(),
                        rate_limits: RateLimits::UNLIMITED,
                        nic: Arc::new(nic_port) as Arc<dyn NicPort>,
                        imported_state: None,
                    })
                    .expect("register sandbox");

                edge_dir.set_location(
                    job_id,
                    LookupResult::Found(SandboxLocation {
                        job_id,
                        worker_id,
                        worker_addr: sw.local_tunnel_addr(),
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
                let ident = SandboxNetworkIdentity::new_default(to_net_job_id(job_id));
                let stack = NetStack::new(ident, 4, tcp_cfg);
                let listen_sock = stack.tcp_socket(AF_INET6).expect("sandbox tcp_socket");
                stack
                    .tcp_bind(
                        listen_sock,
                        NetSocketAddr::new(IpAddrBytes::from_v6(sandbox_ip), SANDBOX_PORT),
                    )
                    .expect("sandbox tcp_bind");
                stack
                    .tcp_listen(listen_sock, 16)
                    .expect("sandbox tcp_listen");

                let mut node = WardenNetNode::new(stack, warden_nic, 1_000_000);
                let stop_sandbox = Arc::new(AtomicBool::new(false));
                let sw_bg = Arc::clone(&sw);
                let stop_bg = Arc::clone(&stop_sandbox);

                // Sandbox echo server loop: accepts one connection, echoes all bytes until EOF,
                // closes cleanly, and pumps Switch + NetStack until stopped.
                let sandbox_thread = ThreadGuard::new(
                    Arc::clone(&stop_sandbox),
                    thread::spawn(move || {
                        let deadline = Instant::now() + Duration::from_secs(30);
                        let mut conn = None;
                        let mut peer_eof = false;
                        let mut closed = false;
                        let mut pending_echo: VecDeque<u8> = VecDeque::new();
                        let mut scratch = [0u8; 16_384];
                        let mut echoed_total = 0usize;
                        let mut idle = 0u32;

                        while !stop_bg.load(Ordering::Acquire) {
                            let mut work = 0usize;
                            work += node.pump_tx();
                            work += sw_bg.poll_once();
                            work += node.pump_rx(64);

                            if conn.is_none() {
                                match node.stack.tcp_accept(listen_sock) {
                                    Ok((c, peer)) => {
                                        assert_eq!(
                                            peer.ip,
                                            IpAddrBytes::from_v6(EDGE_INGRESS_IP),
                                            "sandbox must observe edge ingress address as peer"
                                        );
                                        conn = Some(c);
                                        work += 1;
                                    }
                                    Err(e) if e.0 == LINUX_EAGAIN => {}
                                    Err(e) => panic!("sandbox tcp_accept failed: {e:?}"),
                                }
                            }

                            if let Some(c) = conn {
                                if !peer_eof && pending_echo.len() < 256 * 1024 {
                                    loop {
                                        match node.stack.tcp_recv(
                                            c,
                                            &mut scratch,
                                            false,
                                            node.now_us,
                                        ) {
                                            Ok((0, _)) => {
                                                peer_eof = true;
                                                work += 1;
                                                break;
                                            }
                                            Ok((n, _)) => {
                                                pending_echo.extend(&scratch[..n]);
                                                work += 1;
                                                if pending_echo.len() >= 256 * 1024 {
                                                    break;
                                                }
                                            }
                                            Err(e) if e.0 == LINUX_EAGAIN => break,
                                            Err(e) => panic!("sandbox tcp_recv failed: {e:?}"),
                                        }
                                    }
                                }

                                while !pending_echo.is_empty() {
                                    let slice = pending_echo.as_slices().0;
                                    let n = slice.len().min(16_384);
                                    match node.stack.tcp_send(c, &slice[..n], node.now_us) {
                                        Ok((k, _)) if k > 0 => {
                                            pending_echo.drain(..k);
                                            echoed_total += k;
                                            work += 1;
                                        }
                                        Ok(_) => break,
                                        Err(e) if e.0 == LINUX_EAGAIN => break,
                                        Err(e) => panic!("sandbox tcp_send failed: {e:?}"),
                                    }
                                }

                                if peer_eof && pending_echo.is_empty() && !closed {
                                    node.stack
                                        .tcp_close(c, node.now_us)
                                        .expect("sandbox tcp_close");
                                    closed = true;
                                    work += 1;
                                }
                            }

                            work += node.pump_tx();
                            work += sw_bg.poll_once();

                            if work == 0 {
                                assert!(
                                    Instant::now() < deadline,
                                    "sandbox echo loop timed out (echoed={echoed_total})"
                                );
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
                        echoed_total
                    }),
                );

                // Plain Linux kernel TcpStream::connect([sandbox_ip]:SANDBOX_PORT).
                let target = SocketAddr::from((sandbox_ip, SANDBOX_PORT));
                let mut stream = TcpStream::connect_timeout(&target, Duration::from_secs(10))
                    .expect("kernel TcpStream::connect to sandbox IPv6");
                assert_eq!(stream.local_addr().unwrap().ip(), EDGE_INGRESS_IP);
                stream
                    .set_read_timeout(Some(Duration::from_secs(20)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(20)))
                    .unwrap();

                let payload = make_pattern(PAYLOAD_LEN, 0x37);
                let mut stream_writer = stream.try_clone().expect("clone TcpStream");
                let payload_to_send = payload.clone();
                let writer = thread::spawn(move || {
                    stream_writer
                        .write_all(&payload_to_send)
                        .expect("write 1 MiB to sandbox");
                    stream_writer
                        .shutdown(Shutdown::Write)
                        .expect("half-close write side");
                });

                let mut echoed = Vec::with_capacity(PAYLOAD_LEN);
                stream
                    .read_to_end(&mut echoed)
                    .expect("read echoed 1 MiB + clean EOF");
                writer.join().expect("writer thread succeeded");
                assert_eq!(echoed.len(), PAYLOAD_LEN, "must read back full 1 MiB");
                assert_eq!(echoed, payload, "echoed 1 MiB must match byte-for-byte");

                let sandbox_echoed = sandbox_thread.join();
                assert_eq!(sandbox_echoed, PAYLOAD_LEN);

                let sw_stats = sw.stats();
                assert!(
                    sw_stats.edge_ingress_delivered > 0,
                    "expected switch edge_ingress_delivered > 0"
                );
                assert!(
                    sw_stats.edge_ingress_reply_forwarded > 0,
                    "expected switch edge_ingress_reply_forwarded > 0"
                );
                assert_eq!(sw_stats.edge_ingress_unauthenticated_drops, 0);
                assert_eq!(sw_stats.edge_ingress_invalid_drops, 0);
                assert_eq!(sw_stats.edge_ingress_reply_syn_drops, 0);
                assert_eq!(sw_stats.edge_ingress_reply_proto_drops, 0);
                assert_eq!(sw_stats.edge_ingress_reply_unknown_peer_drops, 0);
                assert_eq!(sw_stats.egress_policy_drops, 0);
                assert_eq!(sw_stats.spoofed_egress_drops, 0);

                let edge_metrics = edge.router_metrics();
                assert!(
                    edge_metrics.edge_ingress_routed > 0,
                    "expected edge edge_ingress_routed > 0"
                );
                assert!(
                    edge_metrics.edge_ingress_replies_accepted > 0,
                    "expected edge edge_ingress_replies_accepted > 0"
                );
                assert_eq!(edge_metrics.edge_ingress_source_drops, 0);
                assert_eq!(edge_metrics.edge_ingress_reply_drops, 0);

                let tun_stats = edge.stats();
                assert_eq!(tun_stats.spoof_or_unowned_drops, 0);
                assert_eq!(tun_stats.tun_tx_errors, 0);
                println!(
                    "RAN live_tun_edge_ingress: echoed={}B sw_in={} sw_reply={} edge_in={} edge_reply={}",
                    echoed.len(),
                    sw_stats.edge_ingress_delivered,
                    sw_stats.edge_ingress_reply_forwarded,
                    edge_metrics.edge_ingress_routed,
                    edge_metrics.edge_ingress_replies_accepted,
                );
            },
        );
    }
}
