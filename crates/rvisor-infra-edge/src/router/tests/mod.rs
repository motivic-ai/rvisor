mod relay;
mod routing;

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch};

use crate::router::udp_node::{bind_reuseport_udp, loopback_wakeup_addr, send_coalesced};
use crate::router::*;
use crate::tunnel::{TunnelFlags, TunnelHeader, encode_intra_region_frame_into};

#[test]
fn loopback_wakeup_addr_rewrites_unspecified_to_localhost() {
    assert_eq!(
        loopback_wakeup_addr("0.0.0.0:4500".parse().unwrap()),
        "127.0.0.1:4500".parse().unwrap()
    );
    assert_eq!(
        loopback_wakeup_addr("[::]:4500".parse().unwrap()),
        "[::1]:4500".parse().unwrap()
    );
    assert_eq!(
        loopback_wakeup_addr("127.0.0.1:4500".parse().unwrap()),
        "127.0.0.1:4500".parse().unwrap()
    );
}

#[test]
fn edge_udp_node_shuts_down_promptly_when_idle_and_with_active_holds() {
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let job_id = JobId::new(1, 77);
    let dst_ip = Ipv4Addr::new(198, 51, 100, 77);
    dir.set_dedicated_ip(IpAddr::V4(dst_ip), LookupResult::Found(job_id));
    dir.set_location(job_id, LookupResult::Pending);

    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: 1,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir.clone(),
    );
    let mut node = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .expect("spawn EdgeUdpNode");

    // Trigger a cold-lookup hold so the condvar-parked hold timer thread wakes up.
    let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut pkt = [0u8; 28];
    pkt[0] = 0x45;
    pkt[2..4].copy_from_slice(&28u16.to_be_bytes());
    pkt[9] = 17; // UDP
    pkt[12..16].copy_from_slice(&[203, 0, 113, 1]);
    pkt[16..20].copy_from_slice(&dst_ip.octets());
    sender.send_to(&pkt, node.internet_addr()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(1);
    while node.metrics().packets_held == 0 {
        assert!(Instant::now() < deadline, "expected packet to be held");
        thread::sleep(Duration::from_millis(1));
    }

    // Verify shutdown wakes all 4 reactor threads promptly via self-wakeup datagrams + condvar.
    let t0 = Instant::now();
    node.shutdown();
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "EdgeUdpNode::shutdown took too long: {:?}",
        t0.elapsed()
    );
}

#[cfg(target_os = "linux")]
fn read_linux_sysctl_usize(path: &str) -> Option<usize> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[test]
fn edge_udp_node_scales_all_three_socket_buffers_to_4mib_default() {
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let router = EdgeRouter::new(EdgeRouterConfig::default(), dir.clone(), dir.clone(), dir);
    let mut node = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .expect("spawn EdgeUdpNode");

    let (eff_recv, eff_send) = node.effective_socket_buffer_sizes();
    assert!(eff_recv > 0, "expected non-zero effective SO_RCVBUF");
    assert!(eff_send > 0, "expected non-zero effective SO_SNDBUF");

    let per_sock = node.effective_socket_buffer_sizes_by_socket();
    for (idx, &(r, s)) in per_sock.iter().enumerate() {
        assert!(r >= eff_recv, "socket {idx} recv {r} < min {eff_recv}");
        assert!(s >= eff_send, "socket {idx} send {s} < min {eff_send}");
    }

    #[cfg(target_os = "linux")]
    {
        const DEFAULT_212K: usize = 212 * 1024;
        if let Some(rmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/rmem_max") {
            let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(rmem_max);
            for (idx, &(r, _)) in per_sock.iter().enumerate() {
                assert!(
                    r >= expected_min,
                    "socket {idx} effective SO_RCVBUF ({r}) < min(4 MiB, rmem_max={rmem_max}) = {expected_min}"
                );
                if rmem_max > DEFAULT_212K {
                    assert!(
                        r > DEFAULT_212K,
                        "socket {idx} effective SO_RCVBUF ({r}) did not exceed 212 KiB default"
                    );
                }
            }
        }
        if let Some(wmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/wmem_max") {
            let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(wmem_max);
            for (idx, &(_, s)) in per_sock.iter().enumerate() {
                assert!(
                    s >= expected_min,
                    "socket {idx} effective SO_SNDBUF ({s}) < min(4 MiB, wmem_max={wmem_max}) = {expected_min}"
                );
                if wmem_max > DEFAULT_212K {
                    assert!(
                        s > DEFAULT_212K,
                        "socket {idx} effective SO_SNDBUF ({s}) did not exceed 212 KiB default"
                    );
                }
            }
        }
    }

    node.shutdown();
}

#[test]
fn edge_udp_node_custom_and_oversized_socket_buffers_never_fail() {
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            udp_recv_buf_bytes: 512 * 1024 * 1024,
            udp_send_buf_bytes: 512 * 1024 * 1024,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    let mut node = EdgeUdpNode::spawn(
        router,
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:0".parse().unwrap(),
        None,
    )
    .expect("oversized SO_RCVBUF/SO_SNDBUF request must degrade gracefully");
    let (eff_recv, eff_send) = node.effective_socket_buffer_sizes();
    assert!(eff_recv > 0);
    assert!(eff_send > 0);
    node.shutdown();
}

#[test]
fn edge_udp_node_tunnel_reactors_deliver_every_worker_flow_in_order() {
    const KEY: [u8; 32] = [0x7A; 32];
    const WORKERS: u16 = 16;
    const ROUNDS: u16 = 10;
    const PER_ROUND: u16 = 8;
    // What a 4 MiB request gets on a host left at the default `rmem_max` (212,992 B).
    const DEFAULT_RMEM_MAX: usize = 212_992;
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            intra_region_key: Some(KEY),
            tunnel_rx_threads: 4,
            udp_recv_buf_bytes: DEFAULT_RMEM_MAX,
            udp_send_buf_bytes: DEFAULT_RMEM_MAX,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        dir.clone(),
        dir,
    );
    let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
    configure_udp_socket_buffers(&peer, DEFAULT_RMEM_MAX, 0);
    peer.set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut node = EdgeUdpNode::spawn(router, lo, lo, lo, Some(peer.local_addr().unwrap()))
        .expect("spawn EdgeUdpNode");

    let workers: Vec<UdpSocket> = (0..WORKERS)
        .map(|_| UdpSocket::bind("127.0.0.1:0").unwrap())
        .collect();
    let hdr = TunnelHeader::data(
        JobId::new(1, 9),
        7,
        PlacementEpoch(1),
        1,
        1,
        TunnelFlags::NONE,
        0,
    );
    let mut frame = Vec::new();
    let mut next = [0u16; WORKERS as usize];
    let mut received = [0u16; WORKERS as usize];
    let mut reordered = 0u32;
    let mut buf = [0u8; 2048];
    for round in 0..ROUNDS {
        for seq in round * PER_ROUND..(round + 1) * PER_ROUND {
            for (w, sock) in (0..WORKERS).zip(&workers) {
                let inner = crate::packet::build_ipv4_udp_packet(
                    Ipv4Addr::new(198, 51, 100, 9),
                    Ipv4Addr::new(203, 0, 113, 9),
                    2000 + w,
                    4000,
                    &seq.to_be_bytes(),
                );
                encode_intra_region_frame_into(&hdr, &inner, Some(&KEY), &mut frame).unwrap();
                sock.send_to(&frame, node.tunnel_addr()).unwrap();
            }
        }
        // 8 frames per flow in flight can reorder; 128 per round stay far below the
        // clamped buffers (about 440 of these datagrams fit).
        let want = (round + 1) * PER_ROUND;
        let deadline = Instant::now() + Duration::from_secs(2);
        while received.iter().any(|&n| n < want) && Instant::now() < deadline {
            let Ok(n) = peer.recv(&mut buf) else {
                continue;
            };
            assert_eq!(n, 30);
            let w = (u16::from_be_bytes([buf[20], buf[21]]) - 2000) as usize;
            let got = u16::from_be_bytes([buf[28], buf[29]]);
            received[w] += 1;
            if got < next[w] {
                reordered += 1;
            } else {
                next[w] = got + 1;
            }
        }
    }
    let lost: u32 = received
        .iter()
        .map(|&n| u32::from(ROUNDS * PER_ROUND - n))
        .sum();
    assert_eq!((lost, reordered), (0, 0), "lost and reordered frames");

    let t0 = Instant::now();
    node.shutdown();
    assert!(t0.elapsed() < Duration::from_secs(1));
}

#[test]
fn send_coalesced_keeps_order_and_sizes_with_and_without_gso() {
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    configure_udp_socket_buffers(&rx, DEFAULT_UDP_SOCKET_BUF_BYTES, 0);
    rx.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let dst = rx.local_addr().unwrap();
    // Runs longer than one send may carry, size changes, short packets closing runs.
    let lens: Vec<usize> = (0..300)
        .map(|i| match i % 100 {
            0..=69 => 1000,
            70 => 20,
            71..=89 => 500,
            _ => 1 + i % 7,
        })
        .collect();
    let packets: Vec<Vec<u8>> = lens
        .iter()
        .enumerate()
        .map(|(i, &l)| {
            let mut p = vec![0u8; l.max(2)];
            p[..2].copy_from_slice(&(i as u16).to_be_bytes());
            p
        })
        .collect();
    for start_ok in [true, false] {
        let (mut buf, mut ok) = (Vec::new(), start_ok);
        send_coalesced(&tx, dst, &packets, &mut buf, &mut ok);
        let mut got = Vec::new();
        let mut b = [0u8; 2048];
        while let Ok(n) = rx.recv(&mut b) {
            got.push((u16::from_be_bytes([b[0], b[1]]), n));
            if got.len() == packets.len() {
                break;
            }
        }
        let want: Vec<(u16, usize)> = packets
            .iter()
            .enumerate()
            .map(|(i, p)| (i as u16, p.len()))
            .collect();
        assert_eq!(got, want, "gso_ok={start_ok}");
    }
}

#[test]
fn udp_gro_refused_is_reported_not_fatal() {
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let fd = std::os::fd::AsFd::as_fd(&tcp).try_clone_to_owned().unwrap();
    assert!(!enable_udp_gro(&UdpSocket::from(fd)));
}

#[cfg(target_os = "linux")]
mod udp_offload {
    use super::*;

    const GRO_KEY: [u8; 32] = [0x5C; 32];

    fn gro_edge(gro: bool) -> (EdgeUdpNode, UdpSocket) {
        gso_edge(gro, false)
    }

    fn gso_edge(gro: bool, internet_gso: bool) -> (EdgeUdpNode, UdpSocket) {
        let dir = Arc::new(InMemoryDirectory::new(1024, 64));
        let router = EdgeRouter::new(
            EdgeRouterConfig {
                intra_region_key: Some(GRO_KEY),
                tunnel_rx_gro: gro,
                internet_tx_gso: internet_gso,
                ..EdgeRouterConfig::default()
            },
            dir.clone(),
            dir.clone(),
            dir,
        );
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        configure_udp_socket_buffers(&peer, DEFAULT_UDP_SOCKET_BUF_BYTES, 0);
        peer.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let lo: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let node = EdgeUdpNode::spawn(router, lo, lo, lo, Some(peer.local_addr().unwrap()))
            .expect("spawn EdgeUdpNode");
        (node, peer)
    }

    // One RVTN datagram whose inner UDP payload is `seq` padded to `len` bytes.
    fn gro_frame(seq: u16, len: usize) -> Vec<u8> {
        let hdr = TunnelHeader::data(
            JobId::new(1, 9),
            7,
            PlacementEpoch(1),
            1,
            1,
            TunnelFlags::NONE,
            0,
        );
        let mut body = vec![0xA5; len];
        body[..2].copy_from_slice(&seq.to_be_bytes());
        let inner = crate::packet::build_ipv4_udp_packet(
            Ipv4Addr::new(198, 51, 100, 9),
            Ipv4Addr::new(203, 0, 113, 9),
            2000,
            4000,
            &body,
        );
        let mut frame = Vec::new();
        encode_intra_region_frame_into(&hdr, &inner, Some(&GRO_KEY), &mut frame).unwrap();
        frame
    }

    // One UDP_SEGMENT send of `frames` laid end to end, segment size the first frame's.
    fn gso_send(sock: &UdpSocket, dst: SocketAddr, frames: &[Vec<u8>]) {
        use nix::sys::socket::{ControlMessage, MsgFlags, SockaddrStorage, sendmsg};
        use std::os::fd::AsRawFd;
        let seg = frames[0].len() as u16;
        let buf = frames.concat();
        sendmsg(
            sock.as_raw_fd(),
            &[io::IoSlice::new(&buf)],
            &[ControlMessage::UdpGsoSegments(&seg)],
            MsgFlags::empty(),
            Some(&SockaddrStorage::from(dst)),
        )
        .expect("UDP_SEGMENT send");
    }

    fn gro_seqs(peer: &UdpSocket, want: usize) -> Vec<u16> {
        gro_seqs_and_lens(peer, want)
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    fn gro_seqs_and_lens(peer: &UdpSocket, want: usize) -> Vec<(u16, usize)> {
        let mut buf = [0u8; 2048];
        let mut got = Vec::new();
        while got.len() < want {
            let Ok(n) = peer.recv(&mut buf) else {
                break;
            };
            assert!(n >= 30);
            got.push((u16::from_be_bytes([buf[28], buf[29]]), n));
        }
        got
    }

    #[test]
    fn internet_gso_sends_every_packet_in_order_with_its_size() {
        let (mut node, peer) = gso_edge(true, true);
        let switch = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = node.tunnel_addr();
        let mut frames: Vec<Vec<u8>> = (0..40).map(|i| gro_frame(i, 1264)).collect();
        frames.push(gro_frame(40, 100));
        gso_send(&switch, dst, &frames);
        let sizes = [64usize, 64, 1264, 1264, 300, 300, 300, 10, 1264];
        for (i, &len) in sizes.iter().enumerate() {
            switch
                .send_to(&gro_frame(100 + i as u16, len), dst)
                .unwrap();
        }
        let mut want: Vec<(u16, usize)> = (0..41)
            .map(|i| (i, 28 + if i == 40 { 100 } else { 1264 }))
            .collect();
        want.extend(
            sizes
                .iter()
                .enumerate()
                .map(|(i, &l)| (100 + i as u16, 28 + l)),
        );
        assert_eq!(gro_seqs_and_lens(&peer, want.len()), want);
        node.shutdown();
    }

    #[test]
    fn gro_reactor_verifies_every_coalesced_segment_and_keeps_order() {
        let (mut node, peer) = gro_edge(true);
        assert!(node.tunnel_rx_gro_enabled());
        let switch = UdpSocket::bind("127.0.0.1:0").unwrap();
        let dst = node.tunnel_addr();

        // 40 full segments and a short last one, in one send.
        let mut frames: Vec<Vec<u8>> = (0..40).map(|i| gro_frame(i, 1264)).collect();
        frames.push(gro_frame(40, 100));
        gso_send(&switch, dst, &frames);
        assert_eq!(gro_seqs(&peer, 41), (0..41).collect::<Vec<u16>>());

        // A tampered segment in the middle of a coalesced receive: only it is dropped.
        let mut frames: Vec<Vec<u8>> = (100..120).map(|i| gro_frame(i, 1264)).collect();
        let mid = frames[7].len() / 2;
        frames[7][mid] ^= 0x01;
        gso_send(&switch, dst, &frames);
        let want: Vec<u16> = (100..120).filter(|&s| s != 107).collect();
        assert_eq!(gro_seqs(&peer, want.len()), want);

        // Mixed sizes, sent one datagram at a time, as a switch without UDP_SEGMENT does.
        for (i, len) in [64usize, 1264, 300, 1264, 1264, 10].into_iter().enumerate() {
            switch
                .send_to(&gro_frame(200 + i as u16, len), dst)
                .unwrap();
        }
        assert_eq!(gro_seqs(&peer, 6), (200..206).collect::<Vec<u16>>());
        assert!(gro_seqs(&peer, 1).is_empty(), "nothing extra delivered");
        node.shutdown();
    }

    #[test]
    fn reactor_without_gro_still_takes_a_segmented_send() {
        let (mut node, peer) = gro_edge(false);
        assert!(!node.tunnel_rx_gro_enabled());
        let switch = UdpSocket::bind("127.0.0.1:0").unwrap();
        let frames: Vec<Vec<u8>> = (0..30).map(|i| gro_frame(i, 1264)).collect();
        gso_send(&switch, node.tunnel_addr(), &frames);
        assert_eq!(gro_seqs(&peer, 30), (0..30).collect::<Vec<u16>>());
        node.shutdown();
    }
}

#[test]
fn extra_tunnel_sockets_are_close_on_exec() {
    let first = UdpSocket::bind("127.0.0.1:0").unwrap();
    rustix::net::sockopt::set_socket_reuseport(&first, true).unwrap();
    let extra = bind_reuseport_udp(first.local_addr().unwrap()).unwrap();
    assert_eq!(extra.local_addr().unwrap(), first.local_addr().unwrap());
    let flags = rustix::io::fcntl_getfd(&extra).unwrap();
    assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
}
