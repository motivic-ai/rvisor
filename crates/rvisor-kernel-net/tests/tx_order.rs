#![forbid(unsafe_code)]

//! Regression: a guest thread in `tcp_send` and a NIC thread in `process_rx_batch` emitting
//! segments of one flow at the same time must leave them in `tx_queue` in sequence order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::IPPROTO_TCP;
use rvisor_kernel_net::stack::{NetStack, PeerConnState, TestNet};
use rvisor_kernel_net::tcp::{TcpConfig, TcpSocketId};
use rvisor_kernel_net::wire::nic::{
    CapturedFrame, ChecksumMode, NicFrameMeta, TxFrameSink, VecTxSink,
};
use rvisor_kernel_net::wire::tcp::{
    TCP_ACK, TcpOptions, TcpTxParams, build_ip_tcp_vec, parse_ip_tcp,
};

const FLOWS: usize = 160;
const FLOW_BYTES: usize = 4 << 20;
const CHUNK: usize = 16 << 10;

/// Fresh flows exercise slow start, where ACK-clocked segments from the RX path and
/// segments from `tcp_send` are both emitted. Probabilistic: it needs the two threads to
/// interleave inside one shard-lock window, so it can pass on the pre-fix stack on a 1-2 CPU
/// machine. On 32 threads the pre-fix stack failed every run, anywhere from flow 0 to flow 94.
#[test]
fn concurrent_send_and_ack_processing_keep_tx_queue_in_sequence_order() {
    for flow in 0..FLOWS {
        if let Err(e) = run_flow() {
            panic!("flow {flow}: {e}");
        }
    }
}

fn run_flow() -> Result<(), String> {
    let config = TcpConfig {
        enable_timestamps: false,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    };
    let csum = config.checksum;
    let mut net = TestNet::with_config(config);
    let peer_opts = TcpOptions {
        mss: Some(1460),
        window_scale: Some(7),
        ..Default::default()
    };
    let (sock, peer) = net.create_active_established_v4(9000, 0x1000_0000, peer_opts);
    let stack = &net.stack;
    let t0 = Instant::now();
    let now = move || 2_000_000 + t0.elapsed().as_micros() as u64;
    let done = AtomicBool::new(false);

    thread::scope(|s| {
        let sender = s.spawn(|| {
            let chunk = [0xA5u8; CHUNK];
            let mut sent = 0usize;
            while sent < FLOW_BYTES && !done.load(Ordering::Acquire) {
                match stack.tcp_send(sock, &chunk[..CHUNK.min(FLOW_BYTES - sent)], now()) {
                    Ok((n, _)) => sent += n,
                    Err(e) if e == Errno::EAGAIN => thread::yield_now(),
                    Err(e) => panic!("tcp_send failed: {e:?}"),
                }
            }
        });

        let result = (|| {
            let mut next_seq = peer.peer_ack;
            let mut acked = next_seq;
            let mut received = 0usize;
            let mut sink = VecTxSink::new();
            while received < FLOW_BYTES {
                // Read before the drain, so everything a finished sender queued is in it.
                let sender_done = sender.is_finished();
                sink.clear();
                stack.drain_tx_batch(&mut sink, now());
                for f in &sink.frames {
                    let Some(seg) = parse_ip_tcp(&f.bytes, csum) else {
                        continue;
                    };
                    if seg.payload.is_empty() {
                        continue;
                    }
                    if seg.seq != next_seq {
                        return Err(format!(
                            "tx_queue out of order after {received} B: expected seq {next_seq}, got {}",
                            seg.seq
                        ));
                    }
                    next_seq = next_seq.wrapping_add(seg.payload.len() as u32);
                    received += seg.payload.len();
                }
                if next_seq != acked {
                    acked = next_seq;
                    let ack = build_ack(&peer, acked, csum);
                    let meta = NicFrameMeta::new(0, 0, ack.len() as u32);
                    stack.process_rx_batch(&[(meta, &ack)], now());
                } else if !sender_done {
                    thread::yield_now();
                } else {
                    return Err(format!(
                        "stalled after {received} of {FLOW_BYTES} B with the sender finished, \
                         everything received acknowledged and nothing left to drain; {}",
                        stall_report(stack, sock, now())
                    ));
                }
            }
            Ok(())
        })();
        done.store(true, Ordering::Release);
        result
    })
}

/// What the stack thinks it still owes: segments in flight that never reached the queue
/// (dropped at its cap, or lost before it), or data it holds with nothing in flight.
fn stall_report(stack: &NetStack, sock: TcpSocketId, now_us: u64) -> String {
    const TCP_INFO: i32 = 11;
    let mut info = [0u8; 104];
    let read = stack.tcp_getsockopt(sock, IPPROTO_TCP, TCP_INFO, &mut info, now_us);
    let word = |at: usize| u32::from_le_bytes(info[at..at + 4].try_into().unwrap());
    let tcp = match read {
        Ok(len) if len >= 84 => format!(
            "tcp_info unacked {} segments, cwnd {}, ca_state {}, retransmits {}",
            word(24),
            word(80),
            info[1],
            info[2]
        ),
        other => format!("TCP_INFO unavailable ({other:?})"),
    };
    let dev = stack.proc_net_dev();
    let eth0: Vec<&str> = dev
        .lines()
        .find(|l| l.contains("eth0"))
        .unwrap_or("")
        .split_whitespace()
        .collect();
    format!(
        "{tcp}; eth0 sent {} frames, dropped {}",
        eth0.get(10).unwrap_or(&"?"),
        eth0.get(12).unwrap_or(&"?"),
    )
}

fn build_ack(peer: &PeerConnState, ack: u32, csum: ChecksumMode) -> Vec<u8> {
    let options = TcpOptions::default();
    build_ip_tcp_vec(
        &TcpTxParams {
            src_ip: &peer.peer_ip,
            dst_ip: &peer.local_ip,
            src_port: peer.peer_port,
            dst_port: peer.local_port,
            seq: peer.peer_seq,
            ack,
            flags: TCP_ACK,
            window: u16::MAX,
            ipv4_id: 1,
            ttl: 64,
            dscp_ecn: 0,
            options: &options,
            csum,
        },
        &[],
    )
}

#[test]
fn drain_tx_batch_releases_tx_queue_lock_and_preserves_fifo_on_backpressure() {
    let config = TcpConfig {
        enable_timestamps: false,
        enable_delayed_ack: false,
        ..TcpConfig::default()
    };
    let csum = config.checksum;
    let mut net = TestNet::with_config(config);
    let peer_opts = TcpOptions {
        mss: Some(1460),
        window_scale: Some(7),
        ..Default::default()
    };
    let (sock, peer) = net.create_active_established_v4(9001, 0x2000_0000, peer_opts);
    // Queue 3 full MSS segments (4380 B) into tx_queue.
    let initial = vec![0x11u8; 1460 * 3];
    let (n, _) = net.stack.tcp_send(sock, &initial, 1_000_000).unwrap();
    assert_eq!(n, initial.len());

    // A sink that accepts 1 frame, then enqueues a 4th segment while `drain_tx_batch` is active
    // (which would deadlock if `tx_queue` were still locked), and refuses the 2nd frame.
    struct ReentrantBackpressureSink<'a> {
        stack: &'a rvisor_kernel_net::stack::NetStack,
        sock: rvisor_kernel_net::tcp::TcpSocketId,
        emitted: Vec<Vec<u8>>,
        enqueued_more: bool,
    }
    impl TxFrameSink for ReentrantBackpressureSink<'_> {
        fn emit_in_place<F: FnOnce(&mut [u8])>(
            &mut self,
            _meta: NicFrameMeta,
            len: usize,
            writer: F,
        ) -> bool {
            let mut buf = vec![0u8; len];
            writer(&mut buf);
            if self.emitted.is_empty() {
                self.emitted.push(buf);
                true
            } else {
                if !self.enqueued_more {
                    self.enqueued_more = true;
                    let extra = vec![0x22u8; 1460];
                    let (m, _) = self.stack.tcp_send(self.sock, &extra, 1_000_010).unwrap();
                    assert_eq!(m, extra.len());
                }
                false
            }
        }
    }

    let mut bp_sink = ReentrantBackpressureSink {
        stack: &net.stack,
        sock,
        emitted: Vec::new(),
        enqueued_more: false,
    };
    let (drained, _) = net.stack.drain_tx_batch(&mut bp_sink, 1_000_005);
    assert_eq!(drained, 1);
    assert!(bp_sink.enqueued_more);

    // Remaining 3 frames (2 unsent older + 1 newer) must drain in exact sequence order.
    let mut rest = VecDeque::<CapturedFrame>::new();
    let (moved, _) = net.stack.drain_tx_frames(&mut rest, 1_000_020);
    assert_eq!(moved, 3);
    assert!(!net.stack.has_pending_tx());

    let mut all_bytes = Vec::new();
    all_bytes.extend(bp_sink.emitted);
    all_bytes.extend(rest.into_iter().map(|f| f.bytes));
    assert_eq!(all_bytes.len(), 4);

    let mut expected_seq = peer.peer_ack;
    for frame in &all_bytes {
        let seg = parse_ip_tcp(frame, csum).expect("valid tcp segment");
        assert_eq!(seg.seq, expected_seq, "FIFO sequence order violated");
        expected_seq = expected_seq.wrapping_add(seg.payload.len() as u32);
    }
}

#[test]
fn shard_active_tracks_connection_lifecycle_and_snapshot_restore() {
    use rvisor_kernel_net::addr::{JobId, SandboxNetworkIdentity};
    use rvisor_kernel_net::stack::NetStack;
    use rvisor_kernel_net::tcp::DEFAULT_TCP_SHARDS;

    let config = TcpConfig::default();
    let ident = SandboxNetworkIdentity::new_default(JobId::new(1, 77));
    let stack = NetStack::new(ident, DEFAULT_TCP_SHARDS, config);

    // Initially all 16 shards are idle: no timers pending.
    assert_eq!(stack.next_timer_deadline_us(), None);

    // Establish a connection and send data so a retransmit timer is armed on its shard.
    let mut net = TestNet::with_config(config);
    let peer_opts = TcpOptions {
        mss: Some(1460),
        window_scale: Some(7),
        ..Default::default()
    };
    let (sock, _peer) = net.create_active_established_v4(9002, 0x3000_0000, peer_opts);
    let (n, _) = net.stack.tcp_send(sock, &[0xAB; 512], 1_000_000).unwrap();
    assert_eq!(n, 512);
    let deadline = net.stack.next_timer_deadline_us();
    assert!(
        deadline.is_some(),
        "active shard must report armed RTO deadline"
    );

    // Snapshot & restore must preserve active-shard tracking so timers still fire.
    let snap = net.stack.snapshot_transient();
    let restored = NetStack::restore_snapshot(&snap, config).expect("restore snapshot");
    assert_eq!(restored.next_timer_deadline_us(), deadline);
}
