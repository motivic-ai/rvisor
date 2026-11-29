#![forbid(unsafe_code)]

//! Regression: a guest thread in `tcp_send` and a NIC thread in `process_rx_batch` emitting
//! segments of one flow at the same time must leave them in `tx_queue` in sequence order.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::stack::{PeerConnState, TestNet};
use rvisor_kernel_net::tcp::TcpConfig;
use rvisor_kernel_net::wire::nic::{ChecksumMode, NicFrameMeta, VecTxSink};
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
                } else if stack.has_pending_tx() || !sender.is_finished() {
                    thread::yield_now();
                } else {
                    return Err(format!("stalled after {received} of {FLOW_BYTES} B"));
                }
            }
            Ok(())
        })();
        done.store(true, Ordering::Release);
        result
    })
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
