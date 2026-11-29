//! Real `netstack3-core 0.1.0` (portable Fuchsia Netstack3 core) evaluation harness
//! for Kill Criteria 2, 5, and 6.
//!
//! Uses `netstack3-core` with `features = ["testutils"]` because the published
//! `netstack3-ip 0.1.0` crate does not export `EntryAndGeneration` needed by
//! `RoutesApi::set_routes` (confirmed in `netstack3 0.1.0` crate docs).

use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Instant;

use net_types::ZonedAddr;
use net_types::ip::{AddrSubnet, Ipv4, Ipv4Addr, Mtu, Subnet};
use netstack3_base::WorkQueueReport;
use netstack3_core::device::{DeviceId, LoopbackCreationProperties, LoopbackDevice};
use netstack3_core::routes::{AddableEntryEither, AddableMetric, RawMetric};
use netstack3_core::testutil::{CtxPairExt as _, FakeBindingsCtx, FakeCtx};
use netstack3_tcp::testutil::{ClientBuffers, ProvidedBuffers, WriteBackClientBuffers};
use netstack3_tcp::{Buffer as _, TcpSocketId};

use crate::smoltcp_harness::{
    LoopbackThroughputResult, MultiCoreResult, RttResult, SnapshotBenchResult, current_rss_kib,
};

type V4SockId =
    TcpSocketId<Ipv4, netstack3_core::device::WeakDeviceId<FakeBindingsCtx>, FakeBindingsCtx>;

fn build_loopback_ctx(mtu: u32, extra_ips: usize) -> (FakeCtx, DeviceId<FakeBindingsCtx>) {
    let mut ctx = FakeCtx::default();
    let loopback = ctx
        .core_api()
        .device::<LoopbackDevice>()
        .add_device_with_default_state(
            LoopbackCreationProperties { mtu: Mtu::new(mtu) },
            RawMetric(100),
        );
    let dev_id: DeviceId<FakeBindingsCtx> = loopback.into();
    ctx.test_api().enable_device(&dev_id);

    for i in 0..=extra_ips {
        let addr = Ipv4Addr::new([127, 0, (i / 250) as u8, 1 + (i % 250) as u8]);
        ctx.core_api()
            .device_ip::<Ipv4>()
            .add_ip_addr_subnet(&dev_id, AddrSubnet::new(addr, 8).unwrap())
            .unwrap();
    }

    let subnet = Subnet::new(Ipv4Addr::new([127, 0, 0, 0]), 8).unwrap();
    ctx.test_api()
        .add_route(AddableEntryEither::without_gateway(
            subnet.into(),
            dev_id.clone(),
            AddableMetric::MetricTracksInterface,
        ))
        .unwrap();

    (ctx, dev_id)
}

fn connect_pair_with_client_bind(
    ctx: &mut FakeCtx,
    listener: &V4SockId,
    client_ip: Ipv4Addr,
    client_port: Option<u16>,
    server_ip: Ipv4Addr,
    server_port: u16,
    buf_cap: usize,
) -> (V4SockId, ClientBuffers, V4SockId, ClientBuffers) {
    let wb = WriteBackClientBuffers::default();
    let client_id = ctx
        .core_api()
        .tcp::<Ipv4>()
        .create(ProvidedBuffers::Buffers(wb.clone()));
    ctx.core_api()
        .tcp::<Ipv4>()
        .set_send_buffer_size(&client_id, buf_cap);
    ctx.core_api()
        .tcp::<Ipv4>()
        .set_receive_buffer_size(&client_id, buf_cap);
    if let Some(cp) = client_port {
        ctx.core_api()
            .tcp::<Ipv4>()
            .bind(
                &client_id,
                Some(ZonedAddr::Unzoned(
                    net_types::SpecifiedAddr::new(client_ip).unwrap(),
                )),
                NonZeroU16::new(cp),
            )
            .unwrap();
    }

    let remote_ip = ZonedAddr::Unzoned(net_types::SpecifiedAddr::new(server_ip).unwrap());
    ctx.core_api()
        .tcp::<Ipv4>()
        .connect(
            &client_id,
            Some(remote_ip),
            NonZeroU16::new(server_port).unwrap(),
        )
        .unwrap();

    // Pump loopback RX queue until 3-way handshake completes.
    for _ in 0..8 {
        if !ctx.test_api().handle_queued_rx_packets() {
            break;
        }
    }

    let (server_id, _remote, server_bufs) = ctx
        .core_api()
        .tcp::<Ipv4>()
        .accept(listener)
        .expect("handshake should complete on loopback");

    let client_bufs =
        wb.0.lock()
            .clone()
            .expect("client buffers initialized on connect");

    (client_id, client_bufs, server_id, server_bufs)
}

fn connect_pair_on_ctx(
    ctx: &mut FakeCtx,
    listener: &V4SockId,
    server_ip: Ipv4Addr,
    server_port: u16,
    buf_cap: usize,
) -> (V4SockId, ClientBuffers, V4SockId, ClientBuffers) {
    connect_pair_with_client_bind(
        ctx,
        listener,
        server_ip,
        None,
        server_ip,
        server_port,
        buf_cap,
    )
}

fn disable_nagle_and_delack(ctx: &mut FakeCtx, id: &V4SockId) {
    ctx.core_api()
        .tcp::<Ipv4>()
        .with_socket_options_mut(id, |opts| {
            opts.nagle_enabled = false;
            opts.delayed_ack = false;
        });
}

/// Measure single-flow loopback bulk TCP throughput on `netstack3-core 0.1.0`.
pub fn bench_ns3_bulk(mtu: u32, buf_cap: usize, total_bytes: usize) -> LoopbackThroughputResult {
    let (mut ctx, _dev) = build_loopback_ctx(mtu, 0);
    let server_ip = Ipv4Addr::new([127, 0, 0, 1]);
    let port = 8080u16;

    let listener = ctx
        .core_api()
        .tcp::<Ipv4>()
        .create(ProvidedBuffers::NoBuffers);
    ctx.core_api()
        .tcp::<Ipv4>()
        .bind(
            &listener,
            Some(ZonedAddr::Unzoned(
                net_types::SpecifiedAddr::new(server_ip).unwrap(),
            )),
            NonZeroU16::new(port),
        )
        .unwrap();
    ctx.core_api()
        .tcp::<Ipv4>()
        .set_send_buffer_size(&listener, buf_cap);
    ctx.core_api()
        .tcp::<Ipv4>()
        .set_receive_buffer_size(&listener, buf_cap);
    ctx.core_api()
        .tcp::<Ipv4>()
        .listen(&listener, NonZeroUsize::new(128).unwrap())
        .unwrap();

    let (client_id, client_bufs, server_id, server_bufs) =
        connect_pair_on_ctx(&mut ctx, &listener, server_ip, port, buf_cap);
    disable_nagle_and_delack(&mut ctx, &client_id);
    disable_nagle_and_delack(&mut ctx, &server_id);

    let write_chunk = vec![0xA5u8; 32768];
    let mut read_buf = vec![0u8; 65536];
    let mut sent = 0usize;
    let mut recvd = 0usize;
    // TestSendBuffer's internal RingBuffer::default() has WindowSize::DEFAULT (65535 B).
    let max_inflight = buf_cap.min(60_000);

    let segs_before = ctx
        .core_api()
        .tcp::<Ipv4>()
        .get_tcp_info(&client_id)
        .segs_out
        + ctx
            .core_api()
            .tcp::<Ipv4>()
            .get_tcp_info(&server_id)
            .segs_out;

    let start = Instant::now();
    while recvd < total_bytes {
        let inflight = sent - recvd;
        if sent < total_bytes && inflight < max_inflight {
            let allow = (max_inflight - inflight)
                .min(total_bytes - sent)
                .min(write_chunk.len());
            if allow > 0 {
                client_bufs
                    .send
                    .lock()
                    .extend_from_slice(&write_chunk[..allow]);
                sent += allow;
                ctx.core_api().tcp::<Ipv4>().do_send(&client_id);
            }
        }

        ctx.test_api().handle_queued_rx_packets();

        let mut drained = 0usize;
        {
            let mut rb = server_bufs.receive.lock();
            while rb.limits().len > 0 {
                let n = rb.read_with(|slices| {
                    let mut copied = 0;
                    for s in slices {
                        let space = read_buf.len() - copied;
                        let take = s.len().min(space);
                        read_buf[copied..copied + take].copy_from_slice(&s[..take]);
                        copied += take;
                        if copied == read_buf.len() {
                            break;
                        }
                    }
                    copied
                });
                if n == 0 {
                    break;
                }
                drained += n;
                recvd += n;
            }
        }
        if drained > 0 {
            ctx.core_api()
                .tcp::<Ipv4>()
                .on_receive_buffer_read(&server_id);
            ctx.test_api().handle_queued_rx_packets();
        }
        // Kick client if data remains buffered in TestSendBuffer after ACKs freed space.
        if recvd < sent {
            ctx.core_api().tcp::<Ipv4>().do_send(&client_id);
            ctx.test_api().handle_queued_rx_packets();
        }
    }
    let elapsed = start.elapsed().as_secs_f64();

    let segs_after = ctx
        .core_api()
        .tcp::<Ipv4>()
        .get_tcp_info(&client_id)
        .segs_out
        + ctx
            .core_api()
            .tcp::<Ipv4>()
            .get_tcp_info(&server_id)
            .segs_out;
    let packets = (segs_after - segs_before) as usize;

    LoopbackThroughputResult {
        bytes_transferred: recvd,
        packets_exchanged: packets,
        elapsed_secs: elapsed,
        gbps: (recvd as f64 * 8.0) / elapsed / 1e9,
        mpps: (packets as f64) / elapsed / 1e6,
    }
}

/// Measure single-flow loopback 64-byte ping-pong RTT latency on `netstack3-core 0.1.0`.
pub fn bench_ns3_rtt(mtu: u32, buf_cap: usize, iterations: usize) -> RttResult {
    let (mut ctx, _dev) = build_loopback_ctx(mtu, 0);
    let server_ip = Ipv4Addr::new([127, 0, 0, 1]);
    let port = 8081u16;

    let listener = ctx
        .core_api()
        .tcp::<Ipv4>()
        .create(ProvidedBuffers::NoBuffers);
    ctx.core_api()
        .tcp::<Ipv4>()
        .bind(
            &listener,
            Some(ZonedAddr::Unzoned(
                net_types::SpecifiedAddr::new(server_ip).unwrap(),
            )),
            NonZeroU16::new(port),
        )
        .unwrap();
    ctx.core_api()
        .tcp::<Ipv4>()
        .listen(&listener, NonZeroUsize::new(64).unwrap())
        .unwrap();

    let (client_id, client_bufs, server_id, server_bufs) =
        connect_pair_on_ctx(&mut ctx, &listener, server_ip, port, buf_cap);
    disable_nagle_and_delack(&mut ctx, &client_id);
    disable_nagle_and_delack(&mut ctx, &server_id);

    let payload = [0x5Au8; 64];
    let mut recv_buf = [0u8; 64];

    let mut do_round = |ctx: &mut FakeCtx| {
        client_bufs.send.lock().extend_from_slice(&payload);
        ctx.core_api().tcp::<Ipv4>().do_send(&client_id);
        ctx.test_api().handle_queued_rx_packets();

        let n = server_bufs.receive.lock().read_with(|slices| {
            let mut copied = 0;
            for s in slices {
                let take = s.len().min(recv_buf.len() - copied);
                recv_buf[copied..copied + take].copy_from_slice(&s[..take]);
                copied += take;
            }
            copied
        });
        assert_eq!(n, payload.len());
        ctx.core_api()
            .tcp::<Ipv4>()
            .on_receive_buffer_read(&server_id);

        server_bufs.send.lock().extend_from_slice(&recv_buf[..n]);
        ctx.core_api().tcp::<Ipv4>().do_send(&server_id);
        ctx.test_api().handle_queued_rx_packets();

        let m = client_bufs.receive.lock().read_with(|slices| {
            let mut copied = 0;
            for s in slices {
                let take = s.len().min(recv_buf.len() - copied);
                recv_buf[copied..copied + take].copy_from_slice(&s[..take]);
                copied += take;
            }
            copied
        });
        assert_eq!(m, payload.len());
        ctx.core_api()
            .tcp::<Ipv4>()
            .on_receive_buffer_read(&client_id);
        ctx.test_api().handle_queued_rx_packets();
    };

    for _ in 0..200 {
        do_round(&mut ctx);
    }

    let mut samples_ns = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let t0 = Instant::now();
        do_round(&mut ctx);
        samples_ns.push(t0.elapsed().as_nanos() as u64);
    }
    samples_ns.sort_unstable();
    RttResult {
        iterations,
        p50_us: samples_ns[samples_ns.len() / 2] as f64 / 1000.0,
        p99_us: samples_ns[(samples_ns.len() * 99) / 100] as f64 / 1000.0,
        max_us: *samples_ns.last().unwrap() as f64 / 1000.0,
    }
}

/// Measure `netstack3-core 0.1.0` memory footprint (real Linux VmRSS delta) and lower-bound
/// stop-the-world socket-walk + `get_tcp_info` inspection pause at `num_conns` established sockets.
pub fn bench_ns3_snapshot(num_conns: usize, buf_cap: usize, runs: usize) -> SnapshotBenchResult {
    let rss_before = current_rss_kib();
    // Spread across 4 loopback IPs (127.0.0.1..=127.0.0.4) and explicit client ports so
    // 50,000 established sockets (25,000 pairs) never exhaust ephemeral port space.
    let num_ips = 4usize;
    let (mut ctx, _dev) = build_loopback_ctx(1500, num_ips);
    let ips: Vec<Ipv4Addr> = (0..num_ips)
        .map(|i| Ipv4Addr::new([127, 0, 0, 1 + i as u8]))
        .collect();

    let mut listeners = Vec::with_capacity(num_ips);
    for (idx, &ip) in ips.iter().enumerate() {
        let port = 20000 + idx as u16;
        let lid = ctx
            .core_api()
            .tcp::<Ipv4>()
            .create(ProvidedBuffers::NoBuffers);
        ctx.core_api()
            .tcp::<Ipv4>()
            .bind(
                &lid,
                Some(ZonedAddr::Unzoned(
                    net_types::SpecifiedAddr::new(ip).unwrap(),
                )),
                NonZeroU16::new(port),
            )
            .unwrap();
        ctx.core_api()
            .tcp::<Ipv4>()
            .set_send_buffer_size(&lid, buf_cap);
        ctx.core_api()
            .tcp::<Ipv4>()
            .set_receive_buffer_size(&lid, buf_cap);
        ctx.core_api()
            .tcp::<Ipv4>()
            .listen(&lid, NonZeroUsize::new(8192).unwrap())
            .unwrap();
        listeners.push((ip, port, lid));
    }

    let pairs = num_conns / 2;
    let mut all_sockets = Vec::with_capacity(num_conns);
    let mut all_bufs = Vec::with_capacity(num_conns);

    for i in 0..pairs {
        let bucket = i % num_ips;
        let (srv_ip, srv_port, ref lid) = listeners[bucket];
        let cli_port = 25000 + (i / num_ips) as u16;
        let (cid, cbuf, sid, sbuf) = connect_pair_with_client_bind(
            &mut ctx,
            lid,
            srv_ip,
            Some(cli_port),
            srv_ip,
            srv_port,
            buf_cap,
        );
        all_sockets.push(cid);
        all_sockets.push(sid);
        all_bufs.push(cbuf);
        all_bufs.push(sbuf);
    }

    let rss_after = current_rss_kib();
    let rss_delta = (rss_after - rss_before).max(0);

    let mut times_ms = Vec::with_capacity(runs);
    let mut out = Vec::with_capacity(all_sockets.len() * 128);
    let mut last_copied = 0usize;

    for _ in 0..runs {
        out.clear();
        let t0 = Instant::now();
        for id in &all_sockets {
            let info = ctx.core_api().tcp::<Ipv4>().get_tcp_info(id);
            let mut rec = [0u8; 128];
            rec[0] = info.state as u8;
            rec[4..8].copy_from_slice(&info.snd_cwnd.to_le_bytes());
            rec[8..12].copy_from_slice(&info.snd_ssthresh.to_le_bytes());
            rec[16..24].copy_from_slice(&info.segs_in.to_le_bytes());
            rec[24..32].copy_from_slice(&info.segs_out.to_le_bytes());
            rec[32..40].copy_from_slice(&info.retransmits.to_le_bytes());
            if let Some(rtt) = info.rtt {
                rec[40..48].copy_from_slice(&(rtt.as_micros() as u64).to_le_bytes());
            }
            if let Some(rto) = info.rto {
                rec[48..56].copy_from_slice(&(rto.as_micros() as u64).to_le_bytes());
            }
            out.extend_from_slice(&rec);
        }
        times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        last_copied = out.len();
    }

    std::hint::black_box(&all_bufs);

    times_ms.sort_by(|a, b| a.total_cmp(b));
    let struct_bytes = if all_sockets.is_empty() {
        0
    } else {
        ((rss_delta as usize) * 1024) / all_sockets.len()
    };

    SnapshotBenchResult {
        connections: all_sockets.len(),
        rss_delta_kib: rss_delta,
        struct_bytes_per_conn: struct_bytes,
        bytes_copied: last_copied,
        p50_ms: times_ms[times_ms.len() / 2],
        p99_ms: times_ms[(times_ms.len() * 99) / 100],
        max_ms: *times_ms.last().unwrap(),
    }
}

/// Multi-core scaling benchmark on a single shared `Arc<StackState<FakeBindingsCtx>>`.
pub fn bench_ns3_multicore(
    num_threads: usize,
    num_flows: usize,
    ops_per_thread: usize,
    payload_size: usize,
) -> MultiCoreResult {
    let mut ctx = FakeCtx::default();
    let loopback = ctx
        .core_api()
        .device::<LoopbackDevice>()
        .add_device_with_default_state(
            LoopbackCreationProperties {
                mtu: Mtu::new(1500),
            },
            RawMetric(100),
        );
    let dev_id: DeviceId<FakeBindingsCtx> = loopback.clone().into();
    ctx.test_api().enable_device(&dev_id);
    ctx.core_api()
        .device_ip::<Ipv4>()
        .add_ip_addr_subnet(
            &dev_id,
            AddrSubnet::new(Ipv4Addr::new([127, 0, 0, 1]), 8).unwrap(),
        )
        .unwrap();
    let subnet = Subnet::new(Ipv4Addr::new([127, 0, 0, 0]), 8).unwrap();
    ctx.test_api()
        .add_route(AddableEntryEither::without_gateway(
            subnet.into(),
            dev_id.clone(),
            AddableMetric::MetricTracksInterface,
        ))
        .unwrap();

    let server_ip = Ipv4Addr::new([127, 0, 0, 1]);
    let port = 9090u16;
    let listener = ctx
        .core_api()
        .tcp::<Ipv4>()
        .create(ProvidedBuffers::NoBuffers);
    ctx.core_api()
        .tcp::<Ipv4>()
        .bind(
            &listener,
            Some(ZonedAddr::Unzoned(
                net_types::SpecifiedAddr::new(server_ip).unwrap(),
            )),
            NonZeroU16::new(port),
        )
        .unwrap();
    ctx.core_api()
        .tcp::<Ipv4>()
        .listen(&listener, NonZeroUsize::new(2048).unwrap())
        .unwrap();

    struct Ns3Flow {
        client_id: V4SockId,
        client_bufs: ClientBuffers,
        server_id: V4SockId,
        server_bufs: ClientBuffers,
    }

    let mut flows = Vec::with_capacity(num_flows);
    for _ in 0..num_flows {
        let (client_id, client_bufs, server_id, server_bufs) =
            connect_pair_on_ctx(&mut ctx, &listener, server_ip, port, 64 * 1024);
        disable_nagle_and_delack(&mut ctx, &client_id);
        disable_nagle_and_delack(&mut ctx, &server_id);
        flows.push(Ns3Flow {
            client_id,
            client_bufs,
            server_id,
            server_bufs,
        });
    }

    let FakeCtx {
        core_ctx,
        bindings_ctx: setup_bc,
    } = ctx;
    let stack = Arc::new(core_ctx);

    let mut thread_flows: Vec<Vec<Ns3Flow>> = (0..num_threads).map(|_| Vec::new()).collect();
    for (i, fl) in flows.into_iter().enumerate() {
        thread_flows[i % num_threads].push(fl);
    }

    let barrier = Arc::new(Barrier::new(num_threads + 1));
    let mut handles = Vec::with_capacity(num_threads);

    for my_flows in thread_flows {
        let st = Arc::clone(&stack);
        let mut bc = setup_bc.clone();
        let lp = loopback.clone();
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let payload = vec![0x66u8; payload_size];
            let mut drain_buf = vec![0u8; 65536];
            let mut bytes_done = 0u64;
            let segs_before: u64 = my_flows
                .iter()
                .map(|fl| {
                    st.api(&mut bc)
                        .tcp::<Ipv4>()
                        .get_tcp_info(&fl.client_id)
                        .segs_out
                        + st.api(&mut bc)
                            .tcp::<Ipv4>()
                            .get_tcp_info(&fl.server_id)
                            .segs_out
                })
                .sum();

            bar.wait();
            if my_flows.is_empty() {
                return (0u64, 0u64);
            }

            let mut idx = 0usize;
            for _ in 0..ops_per_thread {
                let fl = &my_flows[idx];
                idx = (idx + 1) % my_flows.len();

                {
                    let mut sb = fl.client_bufs.send.lock();
                    if sb.len() < 32 * 1024 {
                        sb.extend_from_slice(&payload);
                    }
                }
                st.api(&mut bc).tcp::<Ipv4>().do_send(&fl.client_id);

                match st.api(&mut bc).receive_queue().handle_queued_frames(&lp) {
                    WorkQueueReport::AllDone | WorkQueueReport::Pending => {}
                }

                let mut drained = 0usize;
                {
                    let mut rb = fl.server_bufs.receive.lock();
                    if rb.limits().len > 0 {
                        drained = rb.read_with(|slices| {
                            let mut copied = 0;
                            for s in slices {
                                let take = s.len().min(drain_buf.len() - copied);
                                drain_buf[copied..copied + take].copy_from_slice(&s[..take]);
                                copied += take;
                            }
                            copied
                        });
                    }
                }
                if drained > 0 {
                    bytes_done += drained as u64;
                    st.api(&mut bc)
                        .tcp::<Ipv4>()
                        .on_receive_buffer_read(&fl.server_id);
                }
            }
            let segs_after: u64 = my_flows
                .iter()
                .map(|fl| {
                    st.api(&mut bc)
                        .tcp::<Ipv4>()
                        .get_tcp_info(&fl.client_id)
                        .segs_out
                        + st.api(&mut bc)
                            .tcp::<Ipv4>()
                            .get_tcp_info(&fl.server_id)
                            .segs_out
                })
                .sum();
            (segs_after.saturating_sub(segs_before), bytes_done)
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut total_pkts = 0u64;
    let mut total_bytes = 0u64;
    for h in handles {
        let (p, b) = h.join().unwrap();
        total_pkts += p;
        total_bytes += b;
    }
    let elapsed = t0.elapsed().as_secs_f64();

    // netstack3 PrimaryRc panics if StrongRc handles (including rx_available / timers
    // held inside FakeBindingsCtx) outlive StackState on drop.
    drop(listener);
    drop(dev_id);
    drop(loopback);
    drop(setup_bc);
    drop(stack);

    MultiCoreResult {
        threads: num_threads,
        flows: num_flows,
        packets_total: total_pkts,
        payload_bytes_total: total_bytes,
        elapsed_secs: elapsed,
        mpps: (total_pkts as f64) / elapsed / 1e6,
        gbps: (total_bytes as f64 * 8.0) / elapsed / 1e9,
    }
}

/// Sharded `netstack3-core` benchmark (one independent `FakeCtx` per shard) to establish
/// the upper-bound scaling ceiling of `netstack3-core` when eliminating shared `FakeBindingsCtx`
/// and shared `LoopbackDevice` queue contention.
pub fn bench_ns3_multicore_sharded(
    num_threads: usize,
    num_flows: usize,
    num_shards: usize,
    ops_per_thread: usize,
    payload_size: usize,
) -> MultiCoreResult {
    struct Ns3Shard {
        flows: Vec<(V4SockId, ClientBuffers, V4SockId, ClientBuffers)>,
        ctx: FakeCtx,
    }

    let server_ip = Ipv4Addr::new([127, 0, 0, 1]);
    let mut shards = Vec::with_capacity(num_shards);
    for _ in 0..num_shards {
        let (mut ctx, _dev) = build_loopback_ctx(1500, 0);
        let lid = ctx
            .core_api()
            .tcp::<Ipv4>()
            .create(ProvidedBuffers::NoBuffers);
        ctx.core_api()
            .tcp::<Ipv4>()
            .bind(
                &lid,
                Some(ZonedAddr::Unzoned(
                    net_types::SpecifiedAddr::new(server_ip).unwrap(),
                )),
                NonZeroU16::new(9090),
            )
            .unwrap();
        ctx.core_api()
            .tcp::<Ipv4>()
            .listen(&lid, NonZeroUsize::new(256).unwrap())
            .unwrap();
        shards.push((ctx, lid, Vec::new()));
    }

    for f in 0..num_flows {
        let s = f % num_shards;
        let (ref mut ctx, ref lid, ref mut vec) = shards[s];
        let (cid, cbuf, sid, sbuf) = connect_pair_on_ctx(ctx, lid, server_ip, 9090, 64 * 1024);
        disable_nagle_and_delack(ctx, &cid);
        disable_nagle_and_delack(ctx, &sid);
        vec.push((cid, cbuf, sid, sbuf));
    }

    #[repr(align(128))]
    struct AlignedNs3Shard(Mutex<Ns3Shard>);

    let mut shared_vec = Vec::with_capacity(num_shards);
    for (ctx, lid, flows) in shards {
        drop(lid);
        shared_vec.push(AlignedNs3Shard(Mutex::new(Ns3Shard { flows, ctx })));
    }
    let shared_shards: Arc<Vec<AlignedNs3Shard>> = Arc::new(shared_vec);

    let barrier = Arc::new(Barrier::new(num_threads + 1));
    let mut handles = Vec::with_capacity(num_threads);

    for t in 0..num_threads {
        let st = Arc::clone(&shared_shards);
        let bar = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let payload = vec![0x66u8; payload_size];
            let mut drain_buf = vec![0u8; 65536];
            let my_shards: Vec<usize> = (0..num_shards).filter(|s| s % num_threads == t).collect();
            let segs_before: u64 = my_shards
                .iter()
                .map(|&s_idx| {
                    let mut shard = st[s_idx].0.lock().unwrap();
                    let shard = &mut *shard;
                    let ids: Vec<(V4SockId, V4SockId)> = shard
                        .flows
                        .iter()
                        .map(|(c, _, s, _)| (c.clone(), s.clone()))
                        .collect();
                    ids.iter()
                        .map(|(c, s)| {
                            shard.ctx.core_api().tcp::<Ipv4>().get_tcp_info(c).segs_out
                                + shard.ctx.core_api().tcp::<Ipv4>().get_tcp_info(s).segs_out
                        })
                        .sum::<u64>()
                })
                .sum();
            let mut bytes_done = 0u64;

            bar.wait();
            if my_shards.is_empty() {
                return (0u64, 0u64);
            }

            let mut step = 0usize;
            for _ in 0..ops_per_thread {
                let s_idx = my_shards[step % my_shards.len()];
                step += 1;
                let mut shard = st[s_idx].0.lock().unwrap();
                let shard = &mut *shard;
                if shard.flows.is_empty() {
                    continue;
                }
                let f_idx = step % shard.flows.len();
                let (ref cid, ref cbuf, ref sid, ref sbuf) = shard.flows[f_idx];
                {
                    let mut sb = cbuf.send.lock();
                    if sb.len() < 32 * 1024 {
                        sb.extend_from_slice(&payload);
                    }
                }
                let cid_c = cid.clone();
                let sid_c = sid.clone();
                shard.ctx.core_api().tcp::<Ipv4>().do_send(&cid_c);
                shard.ctx.test_api().handle_queued_rx_packets();

                let mut drained = 0usize;
                {
                    let mut rb = sbuf.receive.lock();
                    if rb.limits().len > 0 {
                        drained = rb.read_with(|slices| {
                            let mut copied = 0;
                            for s in slices {
                                let take = s.len().min(drain_buf.len() - copied);
                                drain_buf[copied..copied + take].copy_from_slice(&s[..take]);
                                copied += take;
                            }
                            copied
                        });
                    }
                }
                if drained > 0 {
                    bytes_done += drained as u64;
                    shard
                        .ctx
                        .core_api()
                        .tcp::<Ipv4>()
                        .on_receive_buffer_read(&sid_c);
                    shard.ctx.test_api().handle_queued_rx_packets();
                }
            }
            let segs_after: u64 = my_shards
                .iter()
                .map(|&s_idx| {
                    let mut shard = st[s_idx].0.lock().unwrap();
                    let shard = &mut *shard;
                    let ids: Vec<(V4SockId, V4SockId)> = shard
                        .flows
                        .iter()
                        .map(|(c, _, s, _)| (c.clone(), s.clone()))
                        .collect();
                    ids.iter()
                        .map(|(c, s)| {
                            shard.ctx.core_api().tcp::<Ipv4>().get_tcp_info(c).segs_out
                                + shard.ctx.core_api().tcp::<Ipv4>().get_tcp_info(s).segs_out
                        })
                        .sum::<u64>()
                })
                .sum();
            (segs_after.saturating_sub(segs_before), bytes_done)
        }));
    }

    barrier.wait();
    let t0 = Instant::now();
    let mut total_pkts = 0u64;
    let mut total_bytes = 0u64;
    for h in handles {
        let (p, b) = h.join().unwrap();
        total_pkts += p;
        total_bytes += b;
    }
    let elapsed = t0.elapsed().as_secs_f64();

    MultiCoreResult {
        threads: num_threads,
        flows: num_flows,
        packets_total: total_pkts,
        payload_bytes_total: total_bytes,
        elapsed_secs: elapsed,
        mpps: (total_pkts as f64) / elapsed / 1e6,
        gbps: (total_bytes as f64 * 8.0) / elapsed / 1e9,
    }
}
