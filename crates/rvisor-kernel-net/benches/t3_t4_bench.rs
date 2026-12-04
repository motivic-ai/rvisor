#![forbid(unsafe_code)]

//! T3/T4 performance benchmarks: Unix `SOCK_STREAM` throughput, 10,000-socket
//! cycle-collection pause, and `NETLINK_ROUTE` dump latency.
//!
//! Run optimised:
//! `cargo bench -p rvisor-kernel-net --bench t3_t4_bench`

use std::time::Instant;

use rvisor_kernel_net::abi::{
    AF_UNSPEC, DeferredActions, FdHandle, MsgFlags, PeerCredentials, SOCK_RAW, WaitToken,
};
use rvisor_kernel_net::addr::{JobId, SandboxNetworkIdentity};
use rvisor_kernel_net::iface::{DEFAULT_ETH0_MTU, InterfaceTable};
use rvisor_kernel_net::netlink::wire::{
    NETLINK_ROUTE, NLM_F_DUMP, NLM_F_REQUEST, NetlinkMsgBuilder, RTM_GETADDR, RTM_GETLINK,
    RTM_GETROUTE,
};
use rvisor_kernel_net::netlink::{NetlinkAddr, NetlinkPortTable, NetlinkSocket};
use rvisor_kernel_net::unix::UnixTable;
use rvisor_kernel_net::unix::types::{SendControl, UnixSockType};

fn main() {
    let creds = PeerCredentials::new(1, 0, 0);
    let mut deferred = DeferredActions::new();

    // 1) Unix SOCK_STREAM throughput (32 MiB in 64 KiB chunks).
    let table = UnixTable::new();
    let (a, b) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    let chunk = vec![0x5Au8; 64 * 1024];
    let mut recv_buf = vec![0u8; 64 * 1024];
    let iterations = 512usize; // 32 MiB total
    let total_bytes = iterations * chunk.len();

    let t0 = Instant::now();
    for _ in 0..iterations {
        let s = table
            .send(a, &chunk, MsgFlags::EMPTY, creds, &mut deferred)
            .unwrap();
        assert_eq!(s, chunk.len());
        let r = table
            .recv(b, &mut recv_buf, MsgFlags::EMPTY, &mut deferred)
            .unwrap();
        assert_eq!(r.bytes, chunk.len());
        deferred.clear();
    }
    let stream_elapsed = t0.elapsed();
    let mib_per_sec =
        (total_bytes as f64 / (1024.0 * 1024.0)) / stream_elapsed.as_secs_f64().max(1e-9);
    table.close(a, &mut deferred).unwrap();
    table.close(b, &mut deferred).unwrap();

    // 2) 10,000-socket cycle collection pause (8,000 live + 2,000 sockets in 1,000 2-node cycles).
    let gc_table = UnixTable::new();
    let mut live_socks = Vec::with_capacity(8_000);
    for _ in 0..8_000 {
        live_socks.push(gc_table.socket(UnixSockType::Dgram, creds).unwrap());
    }
    for _ in 0..1_000 {
        let (x, y) = gc_table.socketpair(UnixSockType::Stream, creds).unwrap();
        gc_table
            .sendmsg(
                x,
                b"x",
                None,
                SendControl {
                    rights: vec![FdHandle::unix(x)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();
        gc_table
            .sendmsg(
                y,
                b"y",
                None,
                SendControl {
                    rights: vec![FdHandle::unix(y)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                creds,
                &mut deferred,
            )
            .unwrap();
        gc_table.close(x, &mut deferred).unwrap();
        gc_table.close(y, &mut deferred).unwrap();
        deferred.clear();
    }
    assert_eq!(gc_table.live_count(), 10_000);

    let t_gc = Instant::now();
    let gc_stats = gc_table.collect_garbage(&mut deferred);
    let gc_elapsed = t_gc.elapsed();
    assert_eq!(gc_stats.scanned, 10_000);
    assert_eq!(gc_stats.candidates, 2_000);
    assert_eq!(gc_stats.collected, 2_000);
    assert_eq!(gc_table.live_count(), 8_000);
    for s in live_socks {
        gc_table.close(s, &mut deferred).unwrap();
    }

    // 3) Netlink dump latency (RTM_GETLINK + RTM_GETADDR + RTM_GETROUTE).
    let ident = SandboxNetworkIdentity::new_default(JobId::new(1, 100));
    let ifaces = InterfaceTable::new_sandbox_default(ident, DEFAULT_ETH0_MTU);
    let mut ports = NetlinkPortTable::new();
    let mut nl = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(1)).unwrap();
    nl.bind(NetlinkAddr::default(), &mut ports).unwrap();

    let mut req_link = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 1, 0);
    req_link.push_payload(&[AF_UNSPEC as u8]);
    let req_link = req_link.finish();

    let mut req_addr = NetlinkMsgBuilder::new(RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, 2, 0);
    req_addr.push_payload(&[AF_UNSPEC as u8]);
    let req_addr = req_addr.finish();

    let mut req_route = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST | NLM_F_DUMP, 3, 0);
    req_route.push_payload(&[AF_UNSPEC as u8]);
    let req_route = req_route.finish();

    let nl_iters = 2_000usize;
    let mut nl_rx = vec![0u8; 16 * 1024];
    let t_nl = Instant::now();
    for _ in 0..nl_iters {
        nl.send(&req_link, &mut ports, &ifaces, &mut deferred)
            .unwrap();
        let _ = nl.recv(&mut nl_rx, MsgFlags::EMPTY).unwrap();
        while nl.recv(&mut nl_rx, MsgFlags::EMPTY).is_ok() {}
        nl.send(&req_addr, &mut ports, &ifaces, &mut deferred)
            .unwrap();
        let _ = nl.recv(&mut nl_rx, MsgFlags::EMPTY).unwrap();
        while nl.recv(&mut nl_rx, MsgFlags::EMPTY).is_ok() {}
        nl.send(&req_route, &mut ports, &ifaces, &mut deferred)
            .unwrap();
        let _ = nl.recv(&mut nl_rx, MsgFlags::EMPTY).unwrap();
        while nl.recv(&mut nl_rx, MsgFlags::EMPTY).is_ok() {}
        deferred.clear();
    }
    let nl_elapsed = t_nl.elapsed();
    let nl_us_per_triple_dump = (nl_elapsed.as_secs_f64() * 1e6) / nl_iters as f64;
    let nl_us_per_dump = nl_us_per_triple_dump / 3.0;

    println!(
        "\n=== T3/T4 Measured Benchmarks ===\n\
         Unix SOCK_STREAM throughput (32 MiB, 64 KiB chunks): {:.1} MiB/s ({:.2} ms)\n\
         10,000-socket GC pause (8k live + 2k cycles):        {:.3} ms ({} us)\n\
         Netlink dump latency (avg per GETLINK/ADDR/ROUTE):   {:.2} us/dump ({:.2} us per 3-dump set)\n",
        mib_per_sec,
        stream_elapsed.as_secs_f64() * 1e3,
        gc_elapsed.as_secs_f64() * 1e3,
        gc_elapsed.as_micros(),
        nl_us_per_dump,
        nl_us_per_triple_dump,
    );
}
