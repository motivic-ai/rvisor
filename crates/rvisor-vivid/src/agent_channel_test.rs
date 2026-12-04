use super::*;
use core::sync::atomic::AtomicUsize;

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

use crate::mem::GuestAddress;
use crate::mmio::{
    MmioTransport, REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH,
    REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH,
    REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL,
    REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
};
use crate::queue::VIRTQ_DESC_F_WRITE;

const RAM_BASE: u64 = 0x1000_0000;
const RX_DESC: u64 = RAM_BASE + 0x1000;
const RX_AVAIL: u64 = RAM_BASE + 0x2000;
const RX_USED: u64 = RAM_BASE + 0x3000;
const TX_DESC: u64 = RAM_BASE + 0x4000;
const TX_AVAIL: u64 = RAM_BASE + 0x5000;
const TX_USED: u64 = RAM_BASE + 0x6000;
const DATA_BASE: u64 = RAM_BASE + 0x8000;

struct CountIrq {
    used: AtomicUsize,
    config: AtomicUsize,
}

impl CountIrq {
    fn new() -> Self {
        Self {
            used: AtomicUsize::new(0),
            config: AtomicUsize::new(0),
        }
    }
}

impl Interrupt for CountIrq {
    fn signal_used_queue(&self) {
        self.used.fetch_add(1, Ordering::AcqRel);
    }
    fn signal_config_change(&self) {
        self.config.fetch_add(1, Ordering::AcqRel);
    }
}

fn make_mem(bytes: usize) -> GuestMemory {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(bytes).expect("alloc");
    let ram = GuestRam::map(&registry, region.id).expect("map");
    host.release_region(region.id).expect("release");
    GuestMemory::new([(GuestAddress(RAM_BASE), Arc::new(ram))]).expect("mem")
}

fn write_u32(t: &mut MmioTransport, off: u64, v: u32, mem: &GuestMemory, irq: &dyn Interrupt) {
    t.write(off, &v.to_le_bytes(), mem, irq);
}

fn write_desc(mem: &GuestMemory, base: u64, idx: u16, addr: u64, len: u32, flags: u16) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    raw[12..14].copy_from_slice(&flags.to_le_bytes());
    mem.write(GuestAddress(base + u64::from(idx) * 16), &raw)
        .expect("desc");
}

fn setup_transport(t: &mut MmioTransport, mem: &GuestMemory, irq: &dyn Interrupt, q_size: u16) {
    write_u32(t, REG_STATUS, 0, mem, irq);
    write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE, mem, irq);
    write_u32(t, REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER, mem, irq);
    write_u32(t, REG_DRIVER_FEATURES_SEL, 1, mem, irq);
    write_u32(t, REG_DRIVER_FEATURES, 1, mem, irq);
    write_u32(
        t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        mem,
        irq,
    );
    for (q_idx, desc, avail, used) in [
        (RX_QUEUE as u32, RX_DESC, RX_AVAIL, RX_USED),
        (TX_QUEUE as u32, TX_DESC, TX_AVAIL, TX_USED),
    ] {
        mem.write(GuestAddress(avail), &[0u8; 128]).expect("avail");
        mem.write(GuestAddress(used), &[0u8; 256]).expect("used");
        write_u32(t, REG_QUEUE_SEL, q_idx, mem, irq);
        write_u32(t, REG_QUEUE_NUM, u32::from(q_size), mem, irq);
        write_u32(t, REG_QUEUE_DESC_LOW, desc as u32, mem, irq);
        write_u32(t, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32, mem, irq);
        write_u32(t, REG_QUEUE_DRIVER_LOW, avail as u32, mem, irq);
        write_u32(t, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32, mem, irq);
        write_u32(t, REG_QUEUE_DEVICE_LOW, used as u32, mem, irq);
        write_u32(t, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32, mem, irq);
        write_u32(t, REG_QUEUE_READY, 1, mem, irq);
    }
    write_u32(
        t,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        mem,
        irq,
    );
    assert!(t.is_active());
}

#[test]
fn config_rejects_invalid_input_queue_sizes() {
    for bad in [0u16, 1, 3, 5, 17, 255, 257, 512, u16::MAX] {
        assert!(AgentChannel::pair(bad).is_err());
    }
    for good in [2u16, 4, 8, 16, 32, 64, 128, 256] {
        let (dev, _peer) = AgentChannel::pair(good).expect("valid size");
        assert_eq!(dev.queue_max_sizes(), &[good, QUEUE_MAX_SIZE]);
    }
}

#[test]
fn rx_only_reads_when_buffers_posted_and_stages_small_buffers() {
    let mem = make_mem(64 * 1024);
    let irq = CountIrq::new();
    let (dev, mut peer) = AgentChannel::pair(16).expect("pair");
    let mut t = MmioTransport::new(Box::new(dev)).expect("transport");
    setup_transport(&mut t, &mem, &irq, 8);

    peer.write_all(b"0123456789abcdef").expect("peer write");
    // No RX buffers posted: host_event must not read from the socket.
    t.host_event(&mem, &irq);
    assert!(!t.device().has_in_flight());

    // Post one 6-byte RX buffer: remaining 10 bytes stay staged until more buffers arrive.
    write_desc(&mem, RX_DESC, 0, DATA_BASE, 6, VIRTQ_DESC_F_WRITE);
    mem.store_u16(GuestAddress(RX_AVAIL + 4), 0, Ordering::Relaxed)
        .expect("ring 0");
    mem.store_u16(GuestAddress(RX_AVAIL + 2), 1, Ordering::Release)
        .expect("avail 1");
    t.host_event(&mem, &irq);

    assert_eq!(
        mem.load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
            .expect("used 1"),
        1
    );
    assert!(t.device().has_in_flight());
    assert_eq!(
        t.snapshot(),
        Err(Error::SnapshotMalformed(
            "virtio device has in-flight chain"
        ))
    );
    let mut got = [0u8; 6];
    mem.read(GuestAddress(DATA_BASE), &mut got)
        .expect("read part 1");
    assert_eq!(&got, b"012345");

    // Post a 16-byte buffer to drain the staged remainder.
    write_desc(&mem, RX_DESC, 1, DATA_BASE + 16, 16, VIRTQ_DESC_F_WRITE);
    mem.store_u16(GuestAddress(RX_AVAIL + 6), 1, Ordering::Relaxed)
        .expect("ring 1");
    mem.store_u16(GuestAddress(RX_AVAIL + 2), 2, Ordering::Release)
        .expect("avail 2");
    write_u32(&mut t, REG_QUEUE_NOTIFY, RX_QUEUE as u32, &mem, &irq);

    assert_eq!(
        mem.load_u16(GuestAddress(RX_USED + 2), Ordering::Acquire)
            .expect("used 2"),
        2
    );
    assert!(!t.device().has_in_flight());
    let mut rest = [0u8; 10];
    mem.read(GuestAddress(DATA_BASE + 16), &mut rest)
        .expect("read part 2");
    assert_eq!(&rest, b"6789abcdef");
}

#[test]
fn tx_backpressure_holds_chain_until_socket_drained_and_refuses_snapshot() {
    let mem = make_mem(1024 * 1024);
    let irq = CountIrq::new();
    let (dev, mut peer) = AgentChannel::pair(16).expect("pair");
    let mut t = MmioTransport::new(Box::new(dev)).expect("transport");
    setup_transport(&mut t, &mem, &irq, 16);

    let chunk = vec![0x5au8; 64 * 1024];
    mem.write(GuestAddress(DATA_BASE), &chunk)
        .expect("write tx buf");
    write_desc(&mem, TX_DESC, 0, DATA_BASE, chunk.len() as u32, 0);

    let mut submitted: u16 = 0;
    let mut stalled = false;
    for _ in 0..64 {
        let slot = u64::from(submitted & 15);
        mem.store_u16(GuestAddress(TX_AVAIL + 4 + slot * 2), 0, Ordering::Relaxed)
            .expect("avail ring");
        submitted = submitted.wrapping_add(1);
        mem.store_u16(GuestAddress(TX_AVAIL + 2), submitted, Ordering::Release)
            .expect("avail idx");
        write_u32(&mut t, REG_QUEUE_NOTIFY, TX_QUEUE as u32, &mem, &irq);
        if t.device().has_in_flight() {
            stalled = true;
            break;
        }
    }
    assert!(stalled, "expected TX to stall once socket buffer filled");
    let used_while_stalled = mem
        .load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
        .expect("used stalled");
    assert_eq!(used_while_stalled, submitted - 1);
    assert_eq!(
        t.snapshot(),
        Err(Error::SnapshotMalformed(
            "virtio device has in-flight chain"
        ))
    );

    // Drain all submitted chunks from peer and verify the stalled chain completes cleanly.
    let expected_total = usize::from(submitted) * chunk.len();
    let mut received = 0usize;
    let mut buf = vec![0u8; 32 * 1024];
    peer.set_nonblocking(true).expect("peer nonblocking");
    while received < expected_total {
        match peer.read(&mut buf) {
            Ok(0) => panic!("unexpected EOF"),
            Ok(n) => {
                assert!(buf[..n].iter().all(|&b| b == 0x5a));
                received += n;
                t.host_event(&mem, &irq);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                t.host_event(&mem, &irq);
            }
            Err(e) => panic!("peer read error: {e}"),
        }
    }
    assert!(!t.device().has_in_flight());
    assert_eq!(
        mem.load_u16(GuestAddress(TX_USED + 2), Ordering::Acquire)
            .expect("used final"),
        submitted
    );
}
