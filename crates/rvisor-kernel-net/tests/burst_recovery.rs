#![forbid(unsafe_code)]

//! A sender allowed a 4 MiB window overshoots, in slow start, a 512 KiB drop-tail queue (the
//! size of the shared-memory NIC ring between the warden and the switch). Recovery from that
//! one overflow must not wait for a retransmission timeout, at any RTT. Nor may recovery from
//! a stretch of lost segments, and after an RTO go-back-N must not trickle.

use rvisor_kernel_net::stack::{BulkRun, PathSpec, TwoNodeLink};
use rvisor_kernel_net::tcp::TcpConfig;
use rvisor_kernel_net::wire::nic::ChecksumMode;

const RING_BYTES: u64 = 512 * 1024;
const RATE_MBPS: u64 = 2_000;
const TOTAL: usize = 32 << 20;
/// `SO_SNDBUF` request; the kernel doubles it to 4 MiB.
const SNDBUF: u32 = 2 << 20;

/// Bulk `TOTAL` bytes at `rtt_us` through a drop-tail queue of `queue_bytes` (0: unbounded);
/// each direction can also lose everything for `[from, to)` ms after the start.
fn bulk_with(
    rtt_us: u64,
    queue_bytes: u64,
    data_outage_ms: Option<(u64, u64)>,
    ack_outage_ms: Option<(u64, u64)>,
) -> BulkRun {
    let link = TwoNodeLink::new(TcpConfig {
        checksum: ChecksumMode::Offloaded,
        ..TcpConfig::default()
    });
    let t0 = link.now_us;
    let path = |queue_bytes, outage: Option<(u64, u64)>| PathSpec {
        delay_us: rtt_us / 2,
        rate_mbps: RATE_MBPS,
        queue_bytes,
        outage_us: outage.map(|(from, to)| (t0 + from * 1_000, t0 + to * 1_000)),
    };
    link.bulk_over_path(
        path(queue_bytes, data_outage_ms),
        path(0, ack_outage_ms),
        Some(SNDBUF),
        TOTAL,
    )
}

fn bulk(rtt_us: u64, queue_bytes: u64) -> BulkRun {
    bulk_with(rtt_us, queue_bytes, None, None)
}

fn report(rtt_us: u64, run: &BulkRun) {
    println!(
        "rtt={rtt_us}us goodput={:.0}Mbps elapsed={}us dropped={} retrans={} {:?}",
        run.goodput_mbps(),
        run.elapsed_us,
        run.dropped,
        run.retransmits,
        run.recovery
    );
    for e in &run.events {
        println!(
            "  {:>10}us {:?} cwnd={} ssthresh={} flight={} sacked={} retrans={}",
            e.at_us, e.kind, e.cwnd, e.ssthresh, e.flight, e.sacked, e.retransmits
        );
    }
}

#[test]
fn slow_start_overshoot_of_a_ring_recovers_without_rto() {
    for rtt_us in [50, 200, 1_000, 5_000, 10_000] {
        let clean = bulk(rtt_us, 0);
        let lossy = bulk(rtt_us, RING_BYTES);
        report(rtt_us, &clean);
        report(rtt_us, &lossy);
        assert_eq!(lossy.received, TOTAL, "rtt {rtt_us} us did not finish");
        assert!(
            lossy.dropped > 0,
            "rtt {rtt_us} us: the queue never overflowed"
        );
        assert_eq!(
            lossy.recovery.rtos, 0,
            "rtt {rtt_us} us: {:?}",
            lossy.recovery
        );
        assert!(
            lossy.goodput_mbps() * 2.0 >= clean.goodput_mbps(),
            "rtt {rtt_us} us: {:.0} Mbps with the ring against {:.0} without",
            lossy.goodput_mbps(),
            clean.goodput_mbps()
        );
    }
}

/// Every segment sent for 10 ms is lost, more than RACK tracks: the holes below a RACK
/// retransmission are left to the SACK rules, not to the RTO.
#[test]
fn a_lost_stretch_of_the_window_is_repaired_without_rto() {
    let clean = bulk(1_000, RING_BYTES);
    let run = bulk_with(1_000, RING_BYTES, Some((60, 70)), None);
    report(1_000, &run);
    assert_eq!(run.received, TOTAL);
    assert_eq!(run.recovery.rtos, 0, "{:?}", run.recovery);
    assert!(
        run.elapsed_us < clean.elapsed_us + 250_000,
        "{} us against {} us without the outage",
        run.elapsed_us,
        clean.elapsed_us
    );
}

/// Every segment sent for 300 ms is lost: the RTO fires (twice), and go-back-N slow starts
/// instead of resending one segment per round trip.
#[test]
fn go_back_n_after_an_rto_slow_starts() {
    let clean = bulk(1_000, RING_BYTES);
    let run = bulk_with(1_000, RING_BYTES, Some((60, 360)), None);
    report(1_000, &run);
    assert_eq!(run.received, TOTAL);
    assert!(run.recovery.rtos > 0, "{:?}", run.recovery);
    assert!(
        run.elapsed_us < clean.elapsed_us + 1_000_000,
        "{} us against {} us without the outage",
        run.elapsed_us,
        clean.elapsed_us
    );
}
