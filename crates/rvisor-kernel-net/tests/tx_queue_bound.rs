#![forbid(unsafe_code)]

//! `tx_queue` is bounded: frames nobody drains (no NIC, or a NIC whose switch went away) are
//! dropped at the tail and counted, a stack without `eth0` routes refuses off-box destinations,
//! and TCP over a NIC that drains slower than the stack sends still delivers every byte.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{AF_INET, net_errno};
use rvisor_kernel_net::addr::SandboxId;
use rvisor_kernel_net::stack::{NetStack, TX_QUEUE_MAX_FRAMES, TwoNodeLink};
use rvisor_kernel_net::tcp::{SocketAddr, TcpConfig};
use rvisor_kernel_net::wire::ip::IpAddrBytes;
use rvisor_kernel_net::wire::nic::{NicFrameMeta, TxFrameSink, VecTxSink};

/// `eth0`'s TX `drop` column in `/proc/net/dev`.
fn eth0_tx_drops(stack: &NetStack) -> u64 {
    let dev = stack.proc_net_dev();
    let line = dev
        .lines()
        .find(|l| l.trim_start().starts_with("eth0:"))
        .expect("eth0 in /proc/net/dev");
    let fields: Vec<&str> = line.split(':').nth(1).unwrap().split_whitespace().collect();
    fields[11].parse().unwrap()
}

#[test]
fn undrained_frames_stop_at_the_bound_and_count_as_drops() {
    let stack = NetStack::new_default(SandboxId::new(1, 1));
    let sock = stack.udp_socket(AF_INET).unwrap();
    let dest = SocketAddr::v4(10, 1, 2, 3, 53);
    let sends = TX_QUEUE_MAX_FRAMES + 1000;
    for _ in 0..sends {
        stack.udp_sendto(sock, &[7; 1400], Some(dest), 1).unwrap();
    }
    assert_eq!(eth0_tx_drops(&stack), 1000);

    let mut sink = VecTxSink::new();
    stack.drain_tx_batch(&mut sink, 1);
    assert_eq!(sink.frames.len(), TX_QUEUE_MAX_FRAMES);
    let held: usize = sink.frames.iter().map(|f| f.bytes.len()).sum();
    assert!(held <= TX_QUEUE_MAX_FRAMES * 1500, "{held} bytes held");
}

#[test]
fn without_eth0_routes_off_box_destinations_are_unreachable() {
    let stack = NetStack::new_default(SandboxId::new(1, 2));
    stack.remove_eth0_routes();
    let udp = stack.udp_socket(AF_INET).unwrap();
    let off_box = SocketAddr::v4(10, 1, 2, 3, 53);
    assert_eq!(
        stack.udp_sendto(udp, &[1; 8], Some(off_box), 1).map(|_| ()),
        Err(net_errno::ENETUNREACH)
    );
    assert_eq!(stack.udp_connect(udp, off_box), Err(net_errno::ENETUNREACH));
    let tcp = stack.tcp_socket(AF_INET).unwrap();
    assert_eq!(
        stack
            .tcp_connect(tcp, SocketAddr::v4(10, 1, 2, 3, 80), 1)
            .map(|_| ()),
        Err(net_errno::ENETUNREACH)
    );
    let lo = SocketAddr::v4(127, 0, 0, 1, 9);
    assert!(
        stack.udp_sendto(udp, &[1; 8], Some(lo), 1).is_ok(),
        "loopback still routes"
    );
    assert!(!stack.has_pending_tx());
}

/// A NIC that takes `budget` frames per drain and refuses the rest.
struct SlowNic {
    frames: Vec<(NicFrameMeta, Vec<u8>)>,
    budget: usize,
}

impl TxFrameSink for SlowNic {
    fn emit_in_place<F: FnOnce(&mut [u8])>(
        &mut self,
        meta: NicFrameMeta,
        len: usize,
        writer: F,
    ) -> bool {
        if self.frames.len() == self.budget {
            return false;
        }
        let mut buf = vec![0u8; len];
        writer(&mut buf);
        self.frames.push((meta, buf));
        true
    }
}

#[test]
fn tcp_through_a_slow_nic_past_the_bound_still_delivers_every_byte() {
    const TOTAL: usize = 1 << 20;
    let mut link = TwoNodeLink::new(TcpConfig::default());
    link.a.set_tx_queue_limit(8);
    let srv = link.b.tcp_socket(AF_INET).unwrap();
    link.b
        .tcp_bind(srv, SocketAddr::new(IpAddrBytes::UNSPEC_V4, 9600))
        .unwrap();
    link.b.tcp_listen(srv, 4).unwrap();
    let cli = link.a.tcp_socket(AF_INET).unwrap();
    link.a
        .tcp_connect(cli, SocketAddr::v4(10, 0, 0, 2, 9600), link.now_us)
        .unwrap();
    link.pump(32);
    let (conn, _) = link.b.tcp_accept(srv).unwrap();

    let data: Vec<u8> = (0..TOTAL).map(|i| (i % 251) as u8).collect();
    let (mut sent, mut got) = (0usize, Vec::with_capacity(TOTAL));
    let mut buf = vec![0u8; 64 << 10];
    for _ in 0..200_000 {
        while sent < TOTAL {
            match link.a.tcp_send(cli, &data[sent..], link.now_us) {
                Ok((0, _)) | Err(Errno::EAGAIN) => break,
                Ok((n, _)) => sent += n,
                Err(e) => panic!("send: {e:?}"),
            }
        }
        let mut nic = SlowNic {
            frames: Vec::new(),
            budget: 4,
        };
        link.a.drain_tx_batch(&mut nic, link.now_us);
        for (meta, bytes) in &nic.frames {
            let _ = link.b.process_rx_batch(&[(*meta, bytes)], link.now_us);
        }
        let mut back = VecTxSink::new();
        link.b.drain_tx_batch(&mut back, link.now_us);
        for f in &back.frames {
            let _ = link.a.process_rx_batch(&[(f.meta, &f.bytes)], link.now_us);
        }
        while let Ok((n, _)) = link.b.tcp_recv(conn, &mut buf, false, link.now_us) {
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        if got.len() == TOTAL {
            break;
        }
        link.now_us += 1_000;
        let _ = link.a.poll_timers(link.now_us);
        let _ = link.b.poll_timers(link.now_us);
    }
    assert_eq!(got.len(), TOTAL, "transfer stalled");
    assert!(got == data, "bytes arrived corrupted or out of order");
    assert!(
        eth0_tx_drops(&link.a) > 0,
        "the bound was never hit, so the test proved nothing"
    );
}
